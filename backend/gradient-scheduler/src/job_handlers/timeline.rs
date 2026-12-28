/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::time::Duration;

use chrono::{NaiveDateTime, SubsecRound};
use sea_orm::sea_query::OnConflict;
use sea_orm::{DbErr, EntityTrait, IntoActiveModel};
use tokio::sync::{Mutex, mpsc};
use tracing::warn;

use gradient_db::derivation_dependencies::fill_build_metric_row_after_upload;
use gradient_db::scheduling::assignment_record::shared_build_of_key;
use gradient_db::scheduling::job_timeline::{QueuedJobTimeline, write_finished_timelines};
use gradient_db::{WorkerDb, is_retryable_connection_failure};
use gradient_entity::dispatched_job::{
    DispatchedJobKind, DispatchedJobOutcome, Model as MDispatchedJob,
};
use gradient_entity::dispatched_job_phase::Model as MDispatchedJobPhase;
use gradient_entity::ids::{DispatchedJobId, DispatchedJobPhaseId};
use gradient_types::*;
use gradient_util::shutdown::Shutdown;
use gradient_wire::types::{BuildFailureKind, JobPhase, JobPhaseSpan};

use crate::Scheduler;

const MAX_TIMELINES_PER_TRANSACTION: usize = 256;
const WRITE_RETRY_WAITS: [Duration; 7] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
];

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

pub(crate) fn eval_phase_totals(phases: &[MDispatchedJobPhase]) -> EvalPhaseTotals {
    let mut totals = EvalPhaseTotals::default();
    for p in phases {
        let ms = p.end_ms - p.start_ms;
        if p.phase == JobPhase::Fetch.as_i16() {
            totals.fetch_ms += ms;
        } else if p.phase == JobPhase::EvalFlake.as_i16() {
            totals.eval_flake_ms += ms;
        } else if p.phase == JobPhase::EvalDerivations.as_i16() {
            totals.eval_drv_ms += ms;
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

fn top_level_upload_ms(phases: &[MDispatchedJobPhase]) -> Option<i64> {
    phases
        .iter()
        .filter(|p| p.phase == JobPhase::Compress.as_i16() && p.parent_seq.is_none())
        .map(|p| p.end_ms - p.start_ms)
        .reduce(|a, b| a + b)
}

pub(super) fn failed_job_outcome(kind: BuildFailureKind) -> DispatchedJobOutcome {
    match kind {
        BuildFailureKind::Canceled | BuildFailureKind::Aborted => DispatchedJobOutcome::Abandoned,
        _ => DispatchedJobOutcome::Failed,
    }
}

#[derive(Debug, Clone)]
pub struct TimelineBatchWriter {
    sender: mpsc::UnboundedSender<QueuedJobTimeline>,
    pub(crate) receiver: Arc<Mutex<mpsc::UnboundedReceiver<QueuedJobTimeline>>>,
}

impl Default for TimelineBatchWriter {
    fn default() -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        Self {
            sender,
            receiver: Arc::new(Mutex::new(receiver)),
        }
    }
}

impl Scheduler {
    pub(crate) fn enqueue_job_timeline(
        &self,
        assignment_id: DispatchedJobId,
        outcome: DispatchedJobOutcome,
        report: ReportedTimeline,
    ) {
        let writer = &self.timeline_batch_writer;
        let queued = QueuedJobTimeline {
            dispatched_job: assignment_id,
            outcome,
            received_at: report.received_at,
            worker_elapsed_ms: report.worker_elapsed_ms as i64,
            phases: phase_rows(assignment_id, &report.spans),
        };
        if writer.sender.send(queued).is_ok() {
            self.db.shutdown.spawn(write_queued_timelines(
                Arc::clone(&writer.receiver),
                self.db.worker_db.clone(),
                self.db.shutdown.clone(),
            ));
        }
    }

    pub(crate) async fn write_queued_job_timelines(&self) {
        write_queued_timelines(
            Arc::clone(&self.timeline_batch_writer.receiver),
            self.db.worker_db.clone(),
            self.db.shutdown.clone(),
        )
        .await;
    }
}

// Enqueue calls create one task each. Tasks hold the receiver lock during the write. Tasks that find an empty queue have nothing left to do.
async fn write_queued_timelines(
    receiver: Arc<Mutex<mpsc::UnboundedReceiver<QueuedJobTimeline>>>,
    db: WorkerDb,
    shutdown: Shutdown,
) {
    let mut receiver = receiver.lock().await;
    let mut unwritten = receiver.len();
    loop {
        let batch: Vec<QueuedJobTimeline> = std::iter::from_fn(|| receiver.try_recv().ok())
            .take(MAX_TIMELINES_PER_TRANSACTION.min(unwritten))
            .collect();
        if batch.is_empty() {
            return;
        }
        unwritten -= batch.len();
        let failed = write_job_timelines(&db, batch).await;
        if !failed.is_empty() {
            shutdown.spawn(retry_job_timeline_writes(
                db.clone(),
                shutdown.clone(),
                failed,
            ));
        }
    }
}

async fn retry_job_timeline_writes(
    db: WorkerDb,
    shutdown: Shutdown,
    mut unwritten: Vec<QueuedJobTimeline>,
) {
    for wait in WRITE_RETRY_WAITS {
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = shutdown.cancelled() => {}
        }
        unwritten = write_job_timelines(&db, unwritten).await;
        if unwritten.is_empty() {
            return;
        }
        if shutdown.is_cancelled() {
            break;
        }
    }
    warn!(
        timelines = unwritten.len(),
        "Discard job timelines after the last failed attempt."
    );
}

async fn write_job_timelines(
    db: &WorkerDb,
    batch: Vec<QueuedJobTimeline>,
) -> Vec<QueuedJobTimeline> {
    let Err(e) = write_finished_timelines_and_metrics(db, &batch).await else {
        return Vec::new();
    };
    let error = anyhow::Error::new(e);
    if is_retryable_connection_failure(&error) {
        warn!(timelines = batch.len(), %error, "Job timeline write failed. The server retries later.");
        return batch;
    }

    warn!(timelines = batch.len(), %error, "The write of the batch of job timelines failed. Each timeline has its own transaction now.");
    let mut unwritten = Vec::new();
    for timeline in batch {
        let Err(error) =
            write_finished_timelines_and_metrics(db, std::slice::from_ref(&timeline)).await
        else {
            continue;
        };
        let without_phases = QueuedJobTimeline {
            phases: Vec::new(),
            ..timeline.clone()
        };
        match write_finished_timelines_and_metrics(db, &[without_phases]).await {
            Ok(()) => {
                warn!(dispatch = %timeline.dispatched_job, %error, "Writing the phases of the job timeline failed. The server then closed the job without phases.");
            }
            Err(error) => {
                warn!(dispatch = %timeline.dispatched_job, %error, "Job timeline write failed. The server retries later.");
                unwritten.push(timeline);
            }
        }
    }
    unwritten
}

async fn write_finished_timelines_and_metrics(
    db: &WorkerDb,
    timelines: &[QueuedJobTimeline],
) -> Result<(), DbErr> {
    let closed = write_finished_timelines(db, timelines).await?;
    for row in &closed {
        record_closed_job_timeline(db, row, timelines).await;
    }
    Ok(())
}

async fn record_closed_job_timeline(
    db: &WorkerDb,
    row: &MDispatchedJob,
    batch: &[QueuedJobTimeline],
) {
    let Some(timeline) = batch.iter().find(|t| {
        t.dispatched_job == row.id && row.finished_at == Some(t.received_at.trunc_subsecs(6))
    }) else {
        return;
    };

    if row.kind == DispatchedJobKind::Compute
        && row.outcome == Some(DispatchedJobOutcome::Completed)
        && let Some(shared_build) = row.job_id.as_deref().and_then(shared_build_of_key)
        && let Err(e) = fill_build_metric_row_after_upload(
            db,
            shared_build,
            &row.worker_id,
            row.id,
            top_level_upload_ms(&timeline.phases),
        )
        .await
    {
        warn!(dispatch = %row.id, error = %e, "failed to write the output size and upload time into the build history row");
    }

    let totals = eval_phase_totals(&timeline.phases);
    if !totals.is_empty() {
        apply_eval_phase_totals(db, row.evaluation_id, totals).await;
    }
}

async fn apply_eval_phase_totals(db: &WorkerDb, evaluation: EvaluationId, totals: EvalPhaseTotals) {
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
        .exec(db)
        .await
    {
        warn!(%evaluation, error = %e, "failed to fill the eval phase columns");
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

        let totals = eval_phase_totals(&phase_rows(DispatchedJobId::now_v7(), &spans));

        assert_eq!(totals.fetch_ms, 100);
        assert_eq!(totals.eval_flake_ms, 150);
        assert_eq!(totals.eval_drv_ms, 210);
    }

    #[test]
    fn a_build_only_timeline_has_no_eval_totals() {
        let totals = eval_phase_totals(&phase_rows(
            DispatchedJobId::now_v7(),
            &[span(JobPhase::Build, 0, 900, None)],
        ));

        assert!(totals.is_empty());
    }
}
