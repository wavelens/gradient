/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::lookup::by_id;
use std::sync::Arc;

use chrono::NaiveDateTime;
use sea_orm::sea_query::OnConflict;
use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, Set};
use tracing::{debug, warn};

use gradient_entity::dispatched_job::{
    DispatchedJobKind, DispatchedJobOutcome, Entity as EDispatchedJob,
};
use gradient_entity::dispatched_job_phase::Model as MDispatchedJobPhase;
use gradient_entity::ids::{DispatchedJobId, DispatchedJobPhaseId};
use gradient_types::*;
use gradient_wire::types::{BuildFailureKind, JobPhase, JobPhaseSpan};

use crate::Scheduler;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EvalPhaseTotals {
    pub fetch_ms: i64,
    pub eval_flake_ms: i64,
    pub eval_drv_ms: i64,
}

impl EvalPhaseTotals {
    pub(crate) fn is_empty(&self) -> bool {
        self.fetch_ms == 0 && self.eval_flake_ms == 0 && self.eval_drv_ms == 0
    }
}

pub(crate) fn eval_phase_totals(spans: &[JobPhaseSpan]) -> EvalPhaseTotals {
    let mut totals = EvalPhaseTotals::default();
    for s in spans {
        let ms = s.end_ms.saturating_sub(s.start_ms) as i64;
        match s.phase {
            JobPhase::Fetch => totals.fetch_ms += ms,
            JobPhase::EvalFlake => totals.eval_flake_ms += ms,
            JobPhase::EvalDerivations => totals.eval_drv_ms += ms,
            _ => {}
        }
    }

    totals
}

pub(crate) fn phase_rows(
    dispatched_job: DispatchedJobId,
    spans: &[JobPhaseSpan],
) -> Vec<MDispatchedJobPhase> {
    let created_at = now();
    spans
        .iter()
        .zip(0i32..)
        .map(|(s, seq)| MDispatchedJobPhase {
            id: DispatchedJobPhaseId::now_v7(),
            dispatched_job,
            seq,
            parent_seq: s.parent.map(|p| p as i32),
            phase: s.phase.as_i16(),
            start_ms: s.start_ms as i64,
            end_ms: s.end_ms.max(s.start_ms) as i64,
            paths: s.paths as i32,
            bytes: s.bytes as i64,
            created_at,
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReportedTimeline {
    pub spans: Vec<JobPhaseSpan>,
    pub worker_elapsed_ms: u64,
    pub received_at: NaiveDateTime,
}

impl ReportedTimeline {
    pub fn received(spans: Vec<JobPhaseSpan>, worker_elapsed_ms: u64) -> Self {
        Self {
            spans,
            worker_elapsed_ms,
            received_at: now(),
        }
    }
}

fn shared_build_of_job_key(job_key: &str) -> Option<DerivationBuildId> {
    job_key
        .strip_prefix("build:")?
        .parse::<uuid::Uuid>()
        .ok()
        .map(DerivationBuildId::new)
}

fn top_level_upload_ms(spans: &[JobPhaseSpan]) -> Option<i64> {
    spans
        .iter()
        .filter(|s| s.phase == JobPhase::Compress && s.parent.is_none())
        .map(|s| s.end_ms.saturating_sub(s.start_ms) as i64)
        .reduce(|a, b| a + b)
}

pub(crate) fn failed_job_outcome(kind: BuildFailureKind) -> DispatchedJobOutcome {
    match kind {
        BuildFailureKind::Canceled | BuildFailureKind::Aborted => DispatchedJobOutcome::Abandoned,
        _ => DispatchedJobOutcome::Failed,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimelineLanding {
    Closed,
    CloseFailed,
    AlreadyClosed,
    NoRow,
    LookupFailed,
}

impl Scheduler {
    pub fn close_failed_job_timeline(
        self: &Arc<Self>,
        assignment_id: DispatchedJobId,
        kind: BuildFailureKind,
        report: ReportedTimeline,
    ) {
        let outcome = failed_job_outcome(kind);
        let scheduler = Arc::clone(self);
        self.db.shutdown.spawn(async move {
            let _ = scheduler
                .persist_job_timeline(assignment_id, outcome, report)
                .await;
        });
    }

    /// Cached follow-ups of fetch jobs claim the same job key and open fetch rows block them.
    pub async fn close_job_timeline(
        &self,
        assignment_id: DispatchedJobId,
        outcome: DispatchedJobOutcome,
        report: ReportedTimeline,
    ) {
        let _ = self
            .persist_job_timeline(assignment_id, outcome, report)
            .await;
    }

    /// An already closed row is routine because several closers can beat a late report. The phase
    /// rows are keyed on the dispatch and always written. The evaluation totals are keyed on the
    /// evaluation and applied only by the report closing the row. A late report for a superseded
    /// dispatch would otherwise overwrite the run that replaced it.
    pub(crate) async fn persist_job_timeline(
        &self,
        assignment_id: DispatchedJobId,
        outcome: DispatchedJobOutcome,
        report: ReportedTimeline,
    ) -> TimelineLanding {
        let row = match by_id::<EDispatchedJob, _>(&self.db.worker_db, assignment_id).await {
            Ok(Some(row)) => row,
            Ok(None) => {
                warn!(dispatch = %assignment_id, ?outcome, "no dispatched_job row for this report; outcome and phase timeline dropped");
                return TimelineLanding::NoRow;
            }
            Err(e) => {
                warn!(dispatch = %assignment_id, error = %e, "dispatched_job lookup for the timeline failed");
                return TimelineLanding::LookupFailed;
            }
        };

        let evaluation_id = row.evaluation_id;
        let completed_build = (row.kind == DispatchedJobKind::Build
            && outcome == DispatchedJobOutcome::Completed)
            .then(|| shared_build_of_job_key(row.job_id.as_deref()?))
            .flatten()
            .map(|shared_build| (shared_build, row.worker_id.clone()));
        let landing = if row.finished_at.is_some() {
            debug!(dispatch = %assignment_id, ?outcome, "dispatched_job row was already closed out; keeping the recorded outcome");
            TimelineLanding::AlreadyClosed
        } else {
            let mut active = row.into_active_model();
            active.finished_at = Set(Some(report.received_at));
            active.outcome = Set(Some(outcome));
            active.worker_elapsed_ms = Set(Some(report.worker_elapsed_ms as i64));
            match active.update(&self.db.worker_db).await {
                Ok(_) => TimelineLanding::Closed,
                Err(e) => {
                    warn!(dispatch = %assignment_id, error = %e, "failed to close the dispatched_job row");
                    TimelineLanding::CloseFailed
                }
            }
        };

        let spans = report.spans;
        let rows = phase_rows(assignment_id, &spans);
        if !rows.is_empty()
            && let Err(e) = gradient_entity::dispatched_job_phase::Entity::insert_many(
                rows.into_iter().map(IntoActiveModel::into_active_model),
            )
            .exec(&self.db.worker_db)
            .await
        {
            warn!(dispatch = %assignment_id, error = %e, "failed to insert dispatched_job_phase rows");
        }

        if landing == TimelineLanding::Closed
            && let Some((shared_build, worker_id)) = completed_build
            && let Err(e) =
                gradient_db::derivation_dependencies::fill_build_metric_row_after_upload(
                    &self.db.worker_db,
                    shared_build,
                    &worker_id,
                    assignment_id,
                    top_level_upload_ms(&spans),
                )
                .await
        {
            warn!(dispatch = %assignment_id, error = %e, "failed to write the output size and upload time into the build history row");
        }

        let totals = eval_phase_totals(&spans);
        if landing != TimelineLanding::AlreadyClosed && !totals.is_empty() {
            self.apply_eval_phase_totals(evaluation_id, totals).await;
        }

        landing
    }

    async fn apply_eval_phase_totals(&self, evaluation: EvaluationId, totals: EvalPhaseTotals) {
        use gradient_entity::evaluation_metric::{
            Column as CEvaluationMetric, Entity as EEvaluationMetric, Model as MEvaluationMetric,
        };

        let measured: Vec<CEvaluationMetric> = [
            (CEvaluationMetric::FetchMs, totals.fetch_ms),
            (CEvaluationMetric::EvalFlakeMs, totals.eval_flake_ms),
            (CEvaluationMetric::EvalDrvMs, totals.eval_drv_ms),
        ]
        .into_iter()
        .filter(|(_, ms)| *ms > 0)
        .map(|(column, _)| column)
        .collect();
        let row = MEvaluationMetric {
            id: gradient_types::ids::EvaluationMetricId::now_v7(),
            evaluation,
            fetch_ms: totals.fetch_ms,
            eval_flake_ms: totals.eval_flake_ms,
            eval_drv_ms: totals.eval_drv_ms,
            created_at: now(),
            ..Default::default()
        };
        if let Err(e) = EEvaluationMetric::insert(row.into_active_model())
            .on_conflict(
                OnConflict::column(CEvaluationMetric::Evaluation)
                    .update_columns(measured)
                    .to_owned(),
            )
            .exec(&self.db.worker_db)
            .await
        {
            warn!(%evaluation, error = %e, "failed to fill the eval phase columns");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(phase: JobPhase, start_ms: u64, end_ms: u64, parent: Option<u32>) -> JobPhaseSpan {
        JobPhaseSpan {
            phase,
            start_ms,
            end_ms,
            parent,
            ..Default::default()
        }
    }

    #[test]
    fn nesting_becomes_parent_seq() {
        let rows = phase_rows(
            DispatchedJobId::now_v7(),
            &[
                span(JobPhase::Compress, 0, 900, None),
                span(JobPhase::NarPush, 10, 800, Some(0)),
            ],
        );

        assert_eq!(rows[0].seq, 0);
        assert_eq!(rows[0].parent_seq, None);
        assert_eq!(rows[1].seq, 1);
        assert_eq!(rows[1].parent_seq, Some(0));
        assert_eq!(rows[1].phase, JobPhase::NarPush.as_i16());
    }

    #[test]
    fn a_backwards_span_is_clamped_not_dropped() {
        let rows = phase_rows(
            DispatchedJobId::now_v7(),
            &[span(JobPhase::Build, 50, 10, None)],
        );

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].start_ms, 50);
        assert_eq!(rows[0].end_ms, 50);
    }

    #[test]
    fn eval_phase_totals_sum_every_matching_span() {
        let spans = [
            span(JobPhase::Fetch, 0, 100, None),
            span(JobPhase::EvalFlake, 100, 250, None),
            span(JobPhase::EvalDerivations, 250, 400, None),
            span(JobPhase::EvalDerivations, 400, 460, None),
        ];

        let totals = eval_phase_totals(&spans);

        assert_eq!(totals.fetch_ms, 100);
        assert_eq!(totals.eval_flake_ms, 150);
        assert_eq!(totals.eval_drv_ms, 210);
    }

    #[test]
    fn a_build_only_timeline_has_no_eval_totals() {
        let totals = eval_phase_totals(&[span(JobPhase::Build, 0, 900, None)]);

        assert!(totals.is_empty());
    }
}
