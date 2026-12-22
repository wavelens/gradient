/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The sweep is the only backstop for the moved columns.
//! `GRADIENT_METRICS_GRAPH_CONSISTENCY_INTERVAL_SECS = 0` is leaving them with none.
//! A table-wide recount runs only after its drift check finds a counter its direct inputs contradict.
//! A stalled counter can match its inputs on a cycle.
//! A full recount of the runtime dependencies without the drift check repairs those counters at a slow interval.

use crate::graph::can_start::{SWEEP_CHUNKS_PER_TRANSACTION, SWEEP_LOCK_CHUNK};
use crate::graph::reachability::BUILD_SCAN_BATCH_SIZE;
use crate::{DbContext, WorkerDb};
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_entity::exec_job::ExecJobStatus;
use gradient_entity::exec_job_continuation::ContinuationStatus;
use gradient_types::DerivationId;
use sea_orm::{ConnectionTrait, DbErr, Statement};
use std::ops::Range;

const SWEEP_MAX_LOCK_KEYS: usize = SWEEP_LOCK_CHUNK * SWEEP_CHUNKS_PER_TRANSACTION;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ConsistencyReport {
    pub counter_drift: i64,
    pub walk_drift: i64,
    pub runtime_drift: i64,
    pub need_drift: i64,
    pub skipped_moves: i64,
    pub unpromoted_startable: i64,
    pub adopted: i64,
    pub unbacked_trusted_outputs: i64,
    pub wedged_building_evals: i64,
    pub eval_counter_drift: i64,
    pub repair_scope: i64,
    pub reference_edge_changes: i64,
    pub unneeded_output_extension_count: i64,
}

impl ConsistencyReport {
    pub fn total(&self) -> i64 {
        self.counter_drift
            + self.reference_edge_changes
            + self.unneeded_output_extension_count
            + self.walk_drift
            + self.runtime_drift
            + self.need_drift
            + self.skipped_moves
            + self.unpromoted_startable
            + self.unbacked_trusted_outputs
            + self.wedged_building_evals
            + self.eval_counter_drift
            + self.adopted
    }
}

fn unbacked_trusted_output_count_sql() -> String {
    format!(
        "SELECT count(*) AS n FROM ({}) u",
        crate::caches::demotion::unbacked_trusted_outputs_select()
    )
}

crate::sql_fn! {
    UNBACKED_TRUSTED_OUTPUT_COUNT = unbacked_trusted_output_count_sql,
        params = [],
        tier = Sweep;
}

fn wedged_building_evals_sql() -> String {
    format!(
        "SELECT count(*) AS n FROM evaluation ev \
         WHERE ev.status = {building} AND ev.active_shared_builds = 0 AND ev.kind <> {sbom} \
         AND NOT EXISTS (SELECT 1 FROM exec_job ej \
                         WHERE ej.evaluation = ev.id AND ej.status IN ({open_exec}) \
                         AND NOT {manual}) \
         AND NOT EXISTS (SELECT 1 FROM exec_job_continuation c \
                         WHERE c.evaluation = ev.id AND c.status = {queued})",
        manual = crate::exec_jobs::waits_for_manual_start_sql("ej"),
        building = crate::sql::status::eval(EvaluationStatus::Building),
        sbom = i32::from(EvaluationKind::Sbom),
        open_exec = crate::sql::status::exec_in(&ExecJobStatus::OPEN),
        queued = i16::from(ContinuationStatus::Queued),
    )
}

crate::sql_fn! {
    WEDGED_BUILDING_EVALS = wedged_building_evals_sql,
        params = [],
        tier = Sweep;
}

async fn count<C: ConnectionTrait>(db: &C, stmt: Statement) -> Result<i64, DbErr> {
    let row = db.query_one_raw(stmt).await?;
    Ok(row
        .and_then(|r| r.try_get::<i64>("", "n").ok())
        .unwrap_or(0))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildGraphConsistencyCheckStep {
    RepairDerivationReferenceEdges,
    RecountUnrecordedInputClosureCounts,
    ExtendUnneededOutputs,
    RecountMissingRuntimeDeps,
    ReadRepairScope,
    RepairFetchable,
    RecountWanted,
    SettleSkipped,
    RecountBlockingDeps,
    UnpromoteAndPromote,
    AdoptPendingClosures,
    CountAlarms,
}

impl BuildGraphConsistencyCheckStep {
    const ALL_CONSISTENCY_CHECK_STEPS_IN_RUN_ORDER: [Self; 12] = [
        Self::RepairDerivationReferenceEdges,
        Self::RecountUnrecordedInputClosureCounts,
        Self::ExtendUnneededOutputs,
        Self::RecountMissingRuntimeDeps,
        Self::ReadRepairScope,
        Self::RepairFetchable,
        Self::RecountWanted,
        Self::SettleSkipped,
        Self::RecountBlockingDeps,
        Self::UnpromoteAndPromote,
        Self::AdoptPendingClosures,
        Self::CountAlarms,
    ];

    pub const fn step_name(self) -> &'static str {
        match self {
            Self::RepairDerivationReferenceEdges => "repair_derivation_reference_edges",
            Self::RecountUnrecordedInputClosureCounts => "recount_unrecorded_input_closure_counts",
            Self::ExtendUnneededOutputs => "extend_unneeded_outputs",
            Self::RecountMissingRuntimeDeps => "recount_missing_runtime_deps",
            Self::ReadRepairScope => "read_repair_scope",
            Self::RepairFetchable => "repair_fetchable",
            Self::RecountWanted => "recount_wanted",
            Self::SettleSkipped => "settle_skipped",
            Self::RecountBlockingDeps => "recount_blocking_deps",
            Self::UnpromoteAndPromote => "unpromote_and_promote",
            Self::AdoptPendingClosures => "adopt_pending_closures",
            Self::CountAlarms => "count_alarms",
        }
    }

    fn next_step_in_run_order(self) -> Option<Self> {
        Self::ALL_CONSISTENCY_CHECK_STEPS_IN_RUN_ORDER
            .into_iter()
            .skip_while(|step| *step != self)
            .nth(1)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OpenBuildAdoptionPhase {
    ScanOpenBuildsAfterCursorDerivationId {
        cursor: DerivationId,
        adopted: Vec<DerivationId>,
    },
    UpdateWantedFlagOfAdoptedDerivations(Vec<DerivationId>),
}

impl Default for OpenBuildAdoptionPhase {
    fn default() -> Self {
        Self::ScanOpenBuildsAfterCursorDerivationId {
            cursor: DerivationId::nil(),
            adopted: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsistencyCheckRepairScopeChunkProgress {
    pub current_step: BuildGraphConsistencyCheckStep,
    pub recount_missing_runtime_deps: bool,
    covered_derivation_ids: Vec<DerivationId>,
    adopt_unnamed_builds_phase: OpenBuildAdoptionPhase,
    open_builds_scanned_per_transaction: usize,
    derivation_ids_pending_forgotten_probe_rewalk: Vec<DerivationId>,
    derivation_ids_waiting_for_promotion_after_rewalks: Vec<DerivationId>,
    next_transaction_start_index: usize,
    pub repair_derivation_pairs_again: bool,
    report_so_far: ConsistencyReport,
}

impl Default for ConsistencyCheckRepairScopeChunkProgress {
    fn default() -> Self {
        Self::new_with_open_builds_per_transaction(BUILD_SCAN_BATCH_SIZE)
    }
}

impl ConsistencyCheckRepairScopeChunkProgress {
    pub fn new_with_open_builds_per_transaction(
        open_builds_scanned_per_transaction: usize,
    ) -> Self {
        Self {
            current_step: BuildGraphConsistencyCheckStep::ALL_CONSISTENCY_CHECK_STEPS_IN_RUN_ORDER
                [0],
            recount_missing_runtime_deps: false,
            covered_derivation_ids: Vec::new(),
            adopt_unnamed_builds_phase: OpenBuildAdoptionPhase::default(),
            open_builds_scanned_per_transaction,
            derivation_ids_pending_forgotten_probe_rewalk: Vec::new(),
            derivation_ids_waiting_for_promotion_after_rewalks: Vec::new(),
            next_transaction_start_index: 0,
            repair_derivation_pairs_again: false,
            report_so_far: ConsistencyReport::default(),
        }
    }

    fn next_step_after_finished_step(
        &self,
        finished: BuildGraphConsistencyCheckStep,
    ) -> Option<BuildGraphConsistencyCheckStep> {
        if self.chunked_step_needs_another_message(finished) {
            return Some(finished);
        }

        finished.next_step_in_run_order()
    }

    fn reset_chunk_start_index_and_get_next_step_after_failed_step(
        &mut self,
        failed: BuildGraphConsistencyCheckStep,
    ) -> Option<BuildGraphConsistencyCheckStep> {
        self.next_transaction_start_index = 0;
        self.repair_derivation_pairs_again = false;
        failed.next_step_in_run_order()
    }

    fn chunked_step_needs_another_message(&self, step: BuildGraphConsistencyCheckStep) -> bool {
        use BuildGraphConsistencyCheckStep as Step;

        match step {
            Step::RepairDerivationReferenceEdges => self.repair_derivation_pairs_again,
            Step::RepairFetchable | Step::RecountBlockingDeps => {
                self.next_transaction_start_index != 0
            }
            Step::AdoptPendingClosures => match &self.adopt_unnamed_builds_phase {
                OpenBuildAdoptionPhase::ScanOpenBuildsAfterCursorDerivationId { .. } => true,
                OpenBuildAdoptionPhase::UpdateWantedFlagOfAdoptedDerivations(waiting) => {
                    !waiting.is_empty()
                        || !self
                            .derivation_ids_pending_forgotten_probe_rewalk
                            .is_empty()
                }
            },
            _ => false,
        }
    }

    fn take_next_slice_range(&mut self, len: usize) -> Range<usize> {
        let start = self.next_transaction_start_index;
        let end = (start + SWEEP_MAX_LOCK_KEYS).min(len);
        self.next_transaction_start_index = if end < len { end } else { 0 };
        start..end
    }
}

#[derive(Debug)]
pub struct ConsistencyCheckError<E> {
    pub report: ConsistencyReport,
    pub failed_steps: Vec<(BuildGraphConsistencyCheckStep, E)>,
}

pub async fn run_consistency_check_steps<E, F, Fut>(
    starting_progress: ConsistencyCheckRepairScopeChunkProgress,
    is_postgres_lock_timeout_error: impl Fn(&E) -> bool,
    mut run_step: F,
) -> Result<ConsistencyReport, Box<ConsistencyCheckError<E>>>
where
    E: std::fmt::Display,
    F: FnMut(BuildGraphConsistencyCheckStep, ConsistencyCheckRepairScopeChunkProgress) -> Fut,
    Fut: Future<Output = Result<ConsistencyCheckRepairScopeChunkProgress, E>>,
{
    let mut progress = starting_progress;
    let mut failed_steps = Vec::new();
    loop {
        let current = progress.current_step;
        let next_step = match run_step(current, progress.clone()).await {
            Ok(finished) => {
                progress = finished;
                progress.next_step_after_finished_step(current)
            }
            Err(e) => {
                if is_postgres_lock_timeout_error(&e) {
                    tracing::warn!(
                        step = current.step_name(),
                        error = %format_args!("{e:#}"),
                        "consistency check step hit a lock timeout. skipping to the next step"
                    );
                } else {
                    failed_steps.push((current, e));
                }
                progress.reset_chunk_start_index_and_get_next_step_after_failed_step(current)
            }
        };
        let Some(next_step) = next_step else {
            break;
        };
        progress.current_step = next_step;
    }

    let report = progress.report_so_far;
    if failed_steps.is_empty() {
        Ok(report)
    } else {
        Err(Box::new(ConsistencyCheckError {
            report,
            failed_steps,
        }))
    }
}

pub async fn graph_consistency_report(ctx: &DbContext) -> Result<ConsistencyReport, DbErr> {
    run_consistency_check_steps(
        ConsistencyCheckRepairScopeChunkProgress::default(),
        crate::graph::can_start::lock_unavailable,
        |step, progress| run_one_consistency_check_step(ctx, step, progress),
    )
    .await
    .map_err(|mut failed| failed.failed_steps.swap_remove(0).1)
}

pub async fn run_one_consistency_check_step(
    ctx: &DbContext,
    step: BuildGraphConsistencyCheckStep,
    mut progress: ConsistencyCheckRepairScopeChunkProgress,
) -> Result<ConsistencyCheckRepairScopeChunkProgress, DbErr> {
    use BuildGraphConsistencyCheckStep as Step;

    let db = &ctx.worker_db;
    let report = &mut progress.report_so_far;
    match step {
        Step::RepairDerivationReferenceEdges => {
            let batch =
                crate::graph::store_path_references::repair_derivation_reference_edges(db).await?;
            report.reference_edge_changes += batch.derivation_pair_count as i64;
            progress.repair_derivation_pairs_again = batch.batch_was_full;
        }
        Step::RecountUnrecordedInputClosureCounts => {
            report.walk_drift =
                crate::graph::walk_completeness::recount_walk_completeness(db).await? as i64;
        }
        Step::ExtendUnneededOutputs => {
            report.unneeded_output_extension_count =
                crate::graph::needed_outputs::extend_unneeded_outputs(db).await?;
        }
        Step::RecountMissingRuntimeDeps => {
            report.runtime_drift = if progress.recount_missing_runtime_deps {
                crate::graph::runtime_can_start::recount_all_missing_runtime_deps(db).await?
            } else {
                crate::graph::runtime_can_start::recount_missing_runtime_deps(db).await?
            } as i64;
        }
        Step::ReadRepairScope => {
            progress.covered_derivation_ids = crate::graph::can_start::can_start_scope(db).await?;
            report.repair_scope = progress.covered_derivation_ids.len() as i64;
        }
        Step::RepairFetchable => repair_fetchable_flag_for_next_slice(ctx, &mut progress).await?,
        Step::RecountWanted => {
            report.need_drift = crate::graph::can_start::recount_wanted(db).await? as i64;
        }
        Step::SettleSkipped => report.skipped_moves = settle_skipped_status(ctx).await?,
        Step::RecountBlockingDeps => recount_next_blocking_deps_slice(db, &mut progress).await?,
        Step::UnpromoteAndPromote => {
            report.unpromoted_startable = unpromote_and_promote(ctx).await?
        }
        Step::AdoptPendingClosures => adopt_pending_and_promote_slice(ctx, &mut progress).await?,
        Step::CountAlarms => count_alarms(db, report).await?,
    }

    Ok(progress)
}

async fn repair_fetchable_flag_for_next_slice(
    ctx: &DbContext,
    progress: &mut ConsistencyCheckRepairScopeChunkProgress,
) -> Result<(), DbErr> {
    let range = progress.take_next_slice_range(progress.covered_derivation_ids.len());
    let slice = &progress.covered_derivation_ids[range];
    let fetchable = crate::graph::can_start::repair_fetchable(&ctx.worker_db, slice).await?;
    crate::status::emit_transition_effects(ctx, &fetchable.unqueued).await?;
    if crate::graph::can_start::has_fetchable_dependency_awaiting_unblock(&ctx.worker_db, slice)
        .await?
    {
        ctx.memory.parents_still_blocked.mark_unblock_needed();
    }
    progress.report_so_far.counter_drift += fetchable.marked as i64;
    Ok(())
}

async fn settle_skipped_status(ctx: &DbContext) -> Result<i64, DbErr> {
    let settled = crate::graph::can_start::settle_skipped(&ctx.worker_db).await?;
    crate::status::emit_transition_effects(ctx, &settled).await?;
    Ok(settled.len() as i64)
}

async fn recount_next_blocking_deps_slice(
    db: &WorkerDb,
    progress: &mut ConsistencyCheckRepairScopeChunkProgress,
) -> Result<(), DbErr> {
    let range = progress.take_next_slice_range(progress.covered_derivation_ids.len());
    let blocking_deps = crate::graph::can_start::recount_blocking_deps_for_derivation_ids(
        db,
        &progress.covered_derivation_ids[range],
    )
    .await?;
    progress.report_so_far.counter_drift += blocking_deps as i64;
    Ok(())
}

async fn unpromote_and_promote(ctx: &DbContext) -> Result<i64, DbErr> {
    let moved =
        crate::graph::can_start::repair_all_shared_build_start_gate_states(&ctx.worker_db).await?;
    // Fan-out must follow the order the two statements ran in.
    // A row both moved would otherwise end on the board at the earlier status.
    crate::status::emit_transition_effects(ctx, &moved.unpromoted).await?;
    crate::status::emit_transition_effects(ctx, &moved.promoted).await?;
    Ok(moved.promoted.len() as i64)
}

async fn adopt_pending_and_promote_slice(
    ctx: &DbContext,
    progress: &mut ConsistencyCheckRepairScopeChunkProgress,
) -> Result<(), DbErr> {
    if !progress
        .derivation_ids_pending_forgotten_probe_rewalk
        .is_empty()
    {
        return rewalk_next_forgotten_probe_ids_then_promote(ctx, progress).await;
    }

    match &mut progress.adopt_unnamed_builds_phase {
        OpenBuildAdoptionPhase::ScanOpenBuildsAfterCursorDerivationId { .. } => {
            adopt_next_window_unnamed_builds_transaction_bump_graph_versions_advance_cursor_or_start_phase_two(
                &ctx.worker_db,
                progress,
            )
            .await
        }
        OpenBuildAdoptionPhase::UpdateWantedFlagOfAdoptedDerivations(waiting) => {
            let slice: Vec<DerivationId> = waiting
                .drain(..waiting.len().min(SWEEP_MAX_LOCK_KEYS))
                .collect();
            settle_need_and_promote_next_adopted_derivations_slice_in_transaction(
                ctx, progress, &slice,
            )
            .await
        }
    }
}

async fn adopt_next_window_unnamed_builds_transaction_bump_graph_versions_advance_cursor_or_start_phase_two(
    db: &WorkerDb,
    progress: &mut ConsistencyCheckRepairScopeChunkProgress,
) -> Result<(), DbErr> {
    let OpenBuildAdoptionPhase::ScanOpenBuildsAfterCursorDerivationId { cursor, adopted } =
        &mut progress.adopt_unnamed_builds_phase
    else {
        return Ok(());
    };

    let window = crate::graph::reachability::read_open_build_window_without_build_job(
        db,
        *cursor,
        progress.open_builds_scanned_per_transaction,
    )
    .await?;
    let found = crate::graph::reachability::adopt_unnamed_below_for_live_evaluations(
        db,
        &window.derivation_ids_without_build_job,
    )
    .await?;
    crate::task_board::dep_counts::bump_graph_version(db, &found.evaluations()).await?;
    progress.report_so_far.adopted += found.pairs.len() as i64;
    adopted.extend(found.derivations());

    match window.last_derivation_id {
        Some(last)
            if window.open_build_count_in_window
                >= progress.open_builds_scanned_per_transaction =>
        {
            *cursor = last;
        }
        _ => {
            let mut adopted = std::mem::take(adopted);
            adopted.sort_unstable();
            adopted.dedup();
            progress.adopt_unnamed_builds_phase =
                OpenBuildAdoptionPhase::UpdateWantedFlagOfAdoptedDerivations(adopted);
        }
    }

    Ok(())
}

async fn settle_need_and_promote_next_adopted_derivations_slice_in_transaction(
    ctx: &DbContext,
    progress: &mut ConsistencyCheckRepairScopeChunkProgress,
    slice: &[DerivationId],
) -> Result<(), DbErr> {
    if slice.is_empty() {
        return Ok(());
    }

    let db = &ctx.worker_db;
    let need_update = crate::graph::can_start::update_and_settle_need_with_advisory_key_limit(
        db,
        slice,
        SWEEP_MAX_LOCK_KEYS,
    )
    .await?;
    let mut queued = need_update.changes;
    if need_update.deferred_rewalk_derivations.is_empty() {
        queued.extend(crate::graph::can_start::promote(db, slice).await?);
    } else {
        let promotion_waitlist = &mut progress.derivation_ids_waiting_for_promotion_after_rewalks;
        promotion_waitlist
            .extend(need_update.wanted_derivation_ids_to_promote_after_deferred_rewalks);
        promotion_waitlist.extend_from_slice(slice);
        promotion_waitlist.sort_unstable();
        promotion_waitlist.dedup();
        progress.derivation_ids_pending_forgotten_probe_rewalk =
            need_update.deferred_rewalk_derivations;
    }
    crate::status::emit_transition_effects(ctx, &queued).await
}

async fn rewalk_next_forgotten_probe_ids_then_promote(
    ctx: &DbContext,
    progress: &mut ConsistencyCheckRepairScopeChunkProgress,
) -> Result<(), DbErr> {
    let pending_derivation_ids = &mut progress.derivation_ids_pending_forgotten_probe_rewalk;
    let slice: Vec<DerivationId> = pending_derivation_ids
        .drain(..pending_derivation_ids.len().min(SWEEP_MAX_LOCK_KEYS))
        .collect();
    let mut changes =
        crate::graph::can_start::recheck_forgotten_need(&ctx.worker_db, &slice).await?;
    if pending_derivation_ids.is_empty() {
        let promotion_waitlist =
            std::mem::take(&mut progress.derivation_ids_waiting_for_promotion_after_rewalks);
        for chunk in promotion_waitlist.chunks(crate::IN_CHUNK_SIZE) {
            changes.extend(crate::graph::can_start::promote(&ctx.worker_db, chunk).await?);
        }
    }
    crate::status::emit_transition_effects(ctx, &changes).await
}

async fn count_alarms(db: &WorkerDb, report: &mut ConsistencyReport) -> Result<(), DbErr> {
    report.unbacked_trusted_outputs = count(db, UNBACKED_TRUSTED_OUTPUT_COUNT.stmt()).await?;
    report.eval_counter_drift =
        crate::evaluations::counters::recount_eval_shared_build_counters(db).await? as i64;
    report.wedged_building_evals = count(db, WEDGED_BUILDING_EVALS.stmt()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::{mock_db, statements};
    use sea_orm::{MockExecResult, Value};
    use std::collections::BTreeMap;

    fn exec(rows_affected: u64) -> MockExecResult {
        MockExecResult {
            last_insert_id: 0,
            rows_affected,
        }
    }

    fn scripted(hole: bool) -> sea_orm::DatabaseConnection {
        let n = || vec![BTreeMap::from([("n".to_owned(), Value::BigInt(Some(0)))])];
        let locked = || {
            vec![BTreeMap::from([(
                "?column?".to_owned(),
                Value::Int(Some(1)),
            )])]
        };
        let empty = Vec::<BTreeMap<String, Value>>::new();
        let drifted: Vec<BTreeMap<String, Value>> = (0..4)
            .map(|_| {
                BTreeMap::from([
                    ("derivation".to_owned(), Value::from(uuid::Uuid::now_v7())),
                    ("wanted".to_owned(), Value::from(true)),
                ])
            })
            .collect();
        let drift = || {
            vec![BTreeMap::from([(
                "?column?".to_owned(),
                Value::Int(Some(1)),
            )])]
        };
        let mut db = mock_db()
            .append_exec_results([exec(0)])
            .append_query_results([[true, true, true, false]
                .map(|changed| BTreeMap::from([("changed".to_owned(), Value::from(changed))]))
                .to_vec()])
            .append_exec_results([exec(0), exec(7), exec(0), exec(6)])
            .append_query_results([drift(), empty.clone(), drift()])
            .append_query_results([vec![BTreeMap::from([(
                "derivation".to_owned(),
                Value::from(uuid::Uuid::now_v7()),
            )])]])
            .append_exec_results([exec(0)])
            .append_query_results([
                locked(),
                vec![BTreeMap::from([(
                    "derivation".to_owned(),
                    Value::from(uuid::Uuid::now_v7()),
                )])],
                empty.clone(),
                empty.clone(),
                vec![BTreeMap::from([("found".to_owned(), Value::from(false))])],
            ])
            .append_query_results([drifted])
            .append_query_results([empty.clone(), empty.clone()])
            .append_exec_results([exec(5)])
            .append_query_results([locked(), empty.clone(), empty.clone()]);
        db = if hole {
            let unnamed = uuid::Uuid::now_v7();
            db.append_query_results([vec![BTreeMap::from([
                ("last_derivation_id".to_owned(), Value::from(unnamed)),
                (
                    "open_build_count_in_window".to_owned(),
                    Value::BigInt(Some(1)),
                ),
                (
                    "derivation_id_without_build_job".to_owned(),
                    Value::from(unnamed),
                ),
            ])]])
            .append_exec_results([exec(0)])
            .append_query_results([vec![BTreeMap::from([
                ("evaluation".to_owned(), Value::from(uuid::Uuid::now_v7())),
                ("derivation".to_owned(), Value::from(unnamed)),
            ])]])
            .append_exec_results([exec(1), exec(0)])
            .append_query_results([
                vec![BTreeMap::from([
                    ("derivation".to_owned(), Value::from(unnamed)),
                    ("root_build_is_open".to_owned(), Value::from(true)),
                    ("has_open_dependency".to_owned(), Value::from(false)),
                ])],
                empty.clone(),
                empty.clone(),
            ])
            .append_exec_results([exec(0)])
        } else {
            db.append_query_results([empty.clone()])
        };

        db.append_query_results([n()])
            .append_query_results([vec![BTreeMap::from([(
                "id".to_owned(),
                Value::from(uuid::Uuid::now_v7()),
            )])]])
            .append_query_results([vec![
                BTreeMap::from([(
                    "drifted".to_owned(),
                    Value::from(true)
                )]);
                2
            ]])
            .append_query_results([n()])
            .append_exec_results([exec(0)])
            .into_connection()
    }

    #[tokio::test]
    async fn the_report_repairs_both_counters_before_it_counts() {
        let (ctx, pool) = crate::test_ctx::ctx(scripted(false)).await;
        let report = graph_consistency_report(&ctx).await.unwrap();
        drop(ctx);

        assert_eq!(
            report.counter_drift, 6,
            "both can-start recounts are reported, not one of them"
        );
        assert_eq!(
            report.repair_scope, 1,
            "the can-start repair's scope is measured too"
        );
        assert_eq!(
            report.need_drift, 4,
            "every shared build the recount rewrote is reported"
        );
        assert_eq!(
            report.walk_drift, 7,
            "the walk recount comes before the need recount"
        );
        assert_eq!(
            report.runtime_drift, 6,
            "the complete-closure recount comes before the can-start repair that reads it"
        );
        assert_eq!(report.adopted, 0);
        assert_eq!(
            report.eval_counter_drift, 2,
            "the evaluation counters are recounted and their drift reported"
        );

        let log = statements(pool.into_transaction_log());
        assert_eq!(report.reference_edge_changes, 3);
        assert!(
            log[0].contains("SET LOCAL work_mem")
                && log[1].contains("INSERT INTO derivation_runtime_dependency"),
            "the derivation pairs are repaired before the walks that read them: {log:?}"
        );
        assert!(
            log[2].contains("SET LOCAL work_mem")
                && log[3].contains("FROM marked_incomplete i FULL JOIN counts c")
                && log[4].contains("SET unrecorded_input_closure_count = coalesce(c.n, 0)"),
            "the walk recount runs under its own raise, first of all: {log:?}"
        );
        assert!(
            log[5].contains("WITH RECURSIVE unusable(derivation, name, hash)"),
            "outputs referencing an unneeded sibling turn unneeded before the closure recount reads the needed outputs: {log:?}"
        );
        assert!(
            log[6].contains("SET LOCAL work_mem")
                && log[7]
                    .contains("DELETE FROM derivation_build_pending_missing_runtime_deps_recheck")
                && log[8].contains("INSERT INTO path_closure_completeness"),
            "the complete closure is recounted before anything that reads it: {log:?}"
        );
        assert!(
            log[9].contains("SELECT q.derivation FROM derivation_build q")
                && log[9].contains("q.fetchable AND q.missing_runtime_deps > 0"),
            "the repair scope is read once, contradicting flags included: {log:?}"
        );
        assert!(
            log[10].contains("FOR NO KEY UPDATE")
                && log[11].contains("SET fetchable = true")
                && log[12].contains("blocking_deps - c.n")
                && log[13].contains("SET fetchable = false")
                && log[14].contains("last_unblocked_parent_id IS NOT NULL"),
            "the flag is repaired under its own ordered lock, before the need walk \
             that stops at a fetchable shared build: {log:?}"
        );
        assert!(
            log[15].contains("SET LOCAL work_mem") && log[16].contains("SET wanted ="),
            "the table-wide need walk takes place under its own raise, on a repaired flag: {log:?}"
        );
        assert!(
            log[17].contains("db.status IN (5, 10) AND db.wanted")
                && log[18].contains("db.status = 0 AND NOT db.wanted"),
            "both Skipped directions read the need this pass corrected: {log:?}"
        );
        assert!(
            log[19].contains("FOR NO KEY UPDATE") && log[20].contains("SET blocking_deps"),
            "the counter recount follows the need recount, in a second locked pass \
             over the same scope: {log:?}"
        );
        assert!(
            log[21].contains("SET status = 0") && log[22].contains("SET status = 1"),
            "the queue is settled against the repaired counters and the corrected need: {log:?}"
        );
        assert!(
            log[23].contains(
                "NOT EXISTS (SELECT 1 FROM build_job bj WHERE bj.derivation = s.derivation)"
            ) && log[23].contains("ORDER BY db.derivation LIMIT $2"),
            "naming backstop scanned the open build window for builds without a build job: {log:?}"
        );
        assert!(
            log[24].contains("SELECT DISTINCT o.hash"),
            "the unbacked alarm follows the repairs: {log:?}"
        );
        assert!(
            log[25].contains("SELECT id FROM evaluation WHERE status IN")
                && log[26].contains("pg_advisory_xact_lock")
                && log[27].contains("DELETE FROM evaluation_shared_build_delta"),
            "the evaluation counters are recounted under the fold's lock: {log:?}"
        );
        assert!(
            log[28].contains("active_shared_builds = 0"),
            "the wedged alarm reads the counters the recount just corrected: {log:?}"
        );
        assert_eq!(log.len(), 29, "{log:?}");
    }

    #[tokio::test]
    async fn the_consistency_check_reports_no_drift_between_two_steps() {
        use crate::graph::can_start::{
            db_with_unfetchable_cached_derivation, insert_dependent_parent_builds,
            mark_dependency_fetchable_once, parent_blocking_deps,
        };
        let (db, [dependency]) = db_with_unfetchable_cached_derivation(["1"]).await;
        let parents = insert_dependent_parent_builds(&db, dependency, "a0000000", [1, 7, 1]).await;
        let connection = db.connection();
        mark_dependency_fetchable_once(&connection, &[dependency], 3).await;
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _pool) = crate::test_ctx::ctx_at(connection, tmp.path()).await;

        db.execute(&format!(
            "UPDATE derivation_build SET blocking_deps = 0 WHERE derivation = '{}'",
            parents[4]
        ))
        .await;
        let counter_drift = graph_consistency_report(&ctx).await.unwrap().counter_drift;
        drop(ctx);
        let counts = parent_blocking_deps(&db, dependency).await;
        db.finish().await;

        assert_eq!(counter_drift, 1, "only the parent edited by hand drifted");
        assert_eq!(counts, [0, 0, 0, 1, 1, 1, 1]);
    }

    async fn check_unblocks_more_parents(parents: usize) -> bool {
        use crate::graph::can_start::{
            MAX_PARENT_EDGES_PER_UNBLOCK, db_with_unfetchable_cached_derivation,
            insert_dependent_parent_builds,
        };
        let (db, [dependency]) = db_with_unfetchable_cached_derivation(["1"]).await;
        insert_dependent_parent_builds(&db, dependency, "a0000000", [1, parents, 1]).await;
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _pool) = crate::test_ctx::ctx_at(db.connection(), tmp.path()).await;

        graph_consistency_report(&ctx).await.unwrap();
        let requested = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            ctx.memory.parents_still_blocked.wait_for_unblock_needed(),
        )
        .await
        .is_ok();
        let positions_left = crate::test_ctx::count(
            &db.connection(),
            "SELECT count(*) FROM derivation_build WHERE last_unblocked_parent_id IS NOT NULL",
        )
        .await;
        drop(ctx);
        db.finish().await;

        assert_eq!(
            positions_left > 0,
            parents > usize::try_from(MAX_PARENT_EDGES_PER_UNBLOCK).unwrap()
        );
        requested
    }

    #[tokio::test]
    async fn consistency_check_skips_unblock_request_without_blocked_parents() {
        assert!(!check_unblocks_more_parents(3).await);
        assert!(check_unblocks_more_parents(251).await);
    }

    #[tokio::test]
    async fn consistency_check_requests_unblock_for_dependency_with_leftover_marker() {
        use crate::graph::can_start::{
            db_with_unfetchable_cached_derivation, insert_dependent_parent_builds,
        };
        let (db, [dependency]) = db_with_unfetchable_cached_derivation(["1"]).await;
        insert_dependent_parent_builds(&db, dependency, "a0000000", [1, 3, 1]).await;
        db.execute(&format!(
            "UPDATE derivation_build SET fetchable = true, last_unblocked_parent_id = '{}' \
             WHERE derivation = '{dependency}'",
            DerivationId::nil()
        ))
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _pool) = crate::test_ctx::ctx_at(db.connection(), tmp.path()).await;

        let counter_drift = graph_consistency_report(&ctx).await.unwrap().counter_drift;
        let requested = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            ctx.memory.parents_still_blocked.wait_for_unblock_needed(),
        )
        .await
        .is_ok();
        drop(ctx);
        db.finish().await;

        assert_eq!(counter_drift, 0);
        assert!(requested, "a leftover marker must wake the graph writer");
    }

    #[tokio::test]
    async fn the_sweep_adopts_when_a_live_evaluation_reaches_an_unnamed_pending_shared_build() {
        let (ctx, pool) = crate::test_ctx::ctx(scripted(true)).await;
        let report = graph_consistency_report(&ctx).await.unwrap();
        drop(ctx);

        assert_eq!(report.adopted, 1);
        let log = statements(pool.into_transaction_log());
        assert!(
            log[23].contains("ORDER BY db.derivation LIMIT $2")
                && log[24].contains("SET LOCAL work_mem")
                && log[25].contains("INSERT INTO build_job")
                && log[26].contains("graph_version = e.graph_version + 1"),
            "window scan found an unnamed build, walk named it and the naming evaluation updated the graph version in the same transaction: {log:?}"
        );
        assert!(
            log[27].contains("ORDER BY derivation FOR NO KEY UPDATE")
                && log[28].contains("has_open_dependency")
                && log[29].contains("SET LOCAL work_mem")
                && log[30].contains("ON d.derivation = r.derivation ORDER BY r.derivation"),
            "a later transaction in the same run of the consistency check can give the named closure its need flag: {log:?}"
        );
        assert!(
            log[31].contains("SET status = 1"),
            "next, add the named build to the queue: {log:?}"
        );
        assert!(
            log[32].contains("SELECT DISTINCT o.hash")
                && log[36].contains("active_shared_builds = 0"),
            "the alarms still come last: {log:?}"
        );
    }

    #[test]
    fn total_sums_every_dimension() {
        let r = ConsistencyReport {
            counter_drift: 1,
            walk_drift: 9,
            runtime_drift: 10,
            need_drift: 8,
            skipped_moves: 11,
            unpromoted_startable: 3,
            unbacked_trusted_outputs: 4,
            wedged_building_evals: 5,
            eval_counter_drift: 6,
            repair_scope: 2000,
            adopted: 2,
            reference_edge_changes: 7,
            unneeded_output_extension_count: 12,
        };
        assert_eq!(r.total(), 78);
        assert_eq!(ConsistencyReport::default().total(), 0);
    }

    #[test]
    fn chunked_check_advances_slice_then_step_on_cursor_wrap() {
        use BuildGraphConsistencyCheckStep as Step;

        let bound = SWEEP_LOCK_CHUNK * SWEEP_CHUNKS_PER_TRANSACTION;
        let mut progress = ConsistencyCheckRepairScopeChunkProgress::default();

        assert_eq!(progress.take_next_slice_range(bound + 1), 0..bound);
        assert_eq!(
            progress.next_step_after_finished_step(Step::RecountBlockingDeps),
            Some(Step::RecountBlockingDeps)
        );
        assert_eq!(progress.take_next_slice_range(bound + 1), bound..bound + 1);
        assert_eq!(
            progress.next_step_after_finished_step(Step::RecountBlockingDeps),
            Some(Step::UnpromoteAndPromote)
        );
        assert_eq!(
            progress.next_step_after_finished_step(Step::AdoptPendingClosures),
            Some(Step::AdoptPendingClosures)
        );
        progress.adopt_unnamed_builds_phase =
            OpenBuildAdoptionPhase::UpdateWantedFlagOfAdoptedDerivations(Vec::new());
        assert_eq!(
            progress.next_step_after_finished_step(Step::AdoptPendingClosures),
            Some(Step::CountAlarms)
        );
        assert_eq!(
            progress.next_step_after_finished_step(Step::RecountWanted),
            Some(Step::SettleSkipped)
        );
    }
}
