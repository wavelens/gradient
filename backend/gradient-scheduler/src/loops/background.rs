/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::events::worker;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gradient_db::WorkerDb;
use gradient_db::evaluations::watchdog::LostCompletion;
use gradient_db::maintenance::recovery::{FreeLockSince, end_dead_instances};
use gradient_db::planner_statistics::analyze_outdated_tables;
use gradient_entity::dispatched_job::DispatchedJobOutcome;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::exec_job_attempt::AttemptEndReason;
use gradient_graph::{
    ConsistencyCheckErrors, ContinuationOutcome, Graph, RequeueScope, Transition,
};

use gradient_types::{EvaluationId, RuntimeConfig};
use gradient_util::supervision::{Pass, PassError};
use gradient_wire::types::BuildFailureKind;
use tracing::{debug, info, warn};

use crate::Scheduler;
use crate::count::clamp_to_u32;

const LIVENESS_POLLS_PER_DEADLINE: u64 = 3;

/// The grace must stay comfortably above the graph writer's 600 s RPC timeout. A merely slow
/// transition is then never mistaken for a dropped one.
const LOST_COMPLETION_GRACE_SECS: i64 = 900;

const ABORTED_JOB_STOP_GRACE_SECS: i64 = 60;

const FINISHED_CONTINUATION_RESAVE_GRACE_SECS: i64 = 600;

const MAX_COMPLETION_SAVE_ATTEMPTS: i16 = 3;

const MAX_LOST_COMPLETION_REPAIRS_PER_PASS: usize = 100;

const DEAD_INSTANCE_CHECK_INTERVAL: Duration = Duration::from_secs(5);

const ABORT_CONFIRM_GRACE: Duration = Duration::from_secs(300);

const UNRECLAIMED_JOB_SWEEP_PERIOD: Duration = Duration::from_secs(10);

const LONG_WINDOW_FITS_REUSE_PERIOD: Duration = Duration::from_secs(300);

const PLANNER_STATISTICS_CHECK_INTERVAL: Duration = Duration::from_secs(5);

pub(crate) fn liveness_period(config: &RuntimeConfig) -> Option<Duration> {
    let timeout_secs = config.proto.worker_heartbeat_timeout_secs;
    (timeout_secs != 0)
        .then(|| Duration::from_secs((timeout_secs / LIVENESS_POLLS_PER_DEADLINE).max(5)))
}

pub(crate) struct GraphConsistency {
    pub(crate) graph: Arc<Graph>,
    pub(crate) period: Duration,
}

impl Pass for GraphConsistency {
    const NAME: &'static str = "graph-consistency";
    const BUDGET: Duration = super::CONSISTENCY_BUDGET;

    fn period(&self) -> Duration {
        self.period
    }

    async fn run(&self) -> Result<(), PassError> {
        consistency_check_pass(&self.graph)
            .await
            .map_err(Into::into)
    }
}

pub(crate) async fn consistency_check_pass(graph: &Graph) -> anyhow::Result<()> {
    let consistency = graph.run_consistency_checks().await;
    let consistency_report = match &consistency {
        Ok(report) => Some(*report),
        Err(e) => e
            .downcast_ref::<ConsistencyCheckErrors>()
            .map(|failed| failed.report)
            .filter(|report| report.total() > 0),
    };
    if let Some(report) = &consistency_report {
        log_periodic_graph_consistency_report(report);
    }
    consistency.map(drop)
}

fn log_periodic_graph_consistency_report(
    report: &gradient_db::graph::consistency::ConsistencyReport,
) {
    if report.total() > 0 {
        warn!(
            counter_drift = report.counter_drift,
            reference_edge_changes = report.reference_edge_changes,
            walk_drift = report.walk_drift,
            unneeded_output_extension_count = report.unneeded_output_extension_count,
            runtime_drift = report.runtime_drift,
            need_drift = report.need_drift,
            skipped_moves = report.skipped_moves,
            unpromoted_startable = report.unpromoted_startable,
            adopted = report.adopted,
            unbacked_trusted_outputs = report.unbacked_trusted_outputs,
            wedged_building_evals = report.wedged_building_evals,
            eval_counter_drift = report.eval_counter_drift,
            scope = report.repair_scope,
            "graph consistency check found invariant violations"
        );
    } else {
        info!(scope = report.repair_scope, "graph consistency check clean");
    }
}

pub(crate) struct TransientRetryRequeue {
    pub(crate) graph: Arc<Graph>,
}

impl Pass for TransientRetryRequeue {
    const NAME: &'static str = "transient-retry-requeue";
    const BUDGET: Duration = super::ASSIGN_BUDGET;

    fn period(&self) -> Duration {
        super::ASSIGN_TICK
    }

    async fn run(&self) -> Result<(), PassError> {
        transient_retry_pass(&self.graph).await.map_err(Into::into)
    }
}

async fn transient_retry_pass(graph: &Graph) -> anyhow::Result<()> {
    graph.requeue(RequeueScope::TransientRetries).await?;
    Ok(())
}

pub(crate) struct NeededOutputRequeue {
    pub(crate) graph: Arc<Graph>,
}

impl Pass for NeededOutputRequeue {
    const NAME: &'static str = "needed-output-requeue";
    const BUDGET: Duration = super::ASSIGN_BUDGET;

    fn period(&self) -> Duration {
        super::ASSIGN_TICK
    }

    async fn run(&self) -> Result<(), PassError> {
        self.graph
            .requeue(RequeueScope::NeededOutputs)
            .await
            .map(|_| ())
            .map_err(Into::into)
    }
}

pub(crate) struct GraphStuckReheal {
    pub(crate) db: WorkerDb,
    pub(crate) graph: Arc<Graph>,
    pub(crate) period: Duration,
}

impl Pass for GraphStuckReheal {
    const NAME: &'static str = "graph-stuck-reheal";
    const BUDGET: Duration = super::CONSISTENCY_BUDGET;

    fn period(&self) -> Duration {
        self.period
    }

    async fn run(&self) -> Result<(), PassError> {
        crate::waiting_state::reheal_graph_stuck_evals(&self.db, &self.graph)
            .await
            .map_err(Into::into)
    }
}

pub(crate) struct RuntimeDepRecheckQueuesClearPass {
    pub(crate) db: WorkerDb,
    pub(crate) graph: Arc<Graph>,
}

impl Pass for RuntimeDepRecheckQueuesClearPass {
    const NAME: &'static str = "missing-runtime-deps-recheck-queue-drain";
    const BUDGET: Duration = super::CONSISTENCY_BUDGET;

    fn period(&self) -> Duration {
        super::RECHECK_QUEUE_AND_STUCK_EVAL_RETRY_PERIOD_WITHOUT_CONSISTENCY_CHECK
    }

    async fn run(&self) -> Result<(), PassError> {
        gradient_db::graph::runtime_can_start::delete_all_pending_missing_runtime_deps_recheck_rows(
            &self.db,
        )
        .await?;
        self.graph
            .recheck_pending_runtime_dependencies()
            .await
            .map_err(Into::into)
    }
}

pub(crate) struct PlannerStatisticsRefresh {
    pub(crate) db: WorkerDb,
}

impl Pass for PlannerStatisticsRefresh {
    const NAME: &'static str = "planner-stats-refresh";
    const BUDGET: Duration = super::METRICS_BUDGET;
    const RUN_AT_START: bool = true;

    fn period(&self) -> Duration {
        PLANNER_STATISTICS_CHECK_INTERVAL
    }

    async fn run(&self) -> Result<(), PassError> {
        let analysed = analyze_outdated_tables(&self.db).await?;
        if !analysed.is_empty() {
            debug!(tables = ?analysed, "planner statistics refreshed");
        }
        Ok(())
    }
}

pub(crate) struct WorkerLiveness {
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) period: Duration,
}

impl Pass for WorkerLiveness {
    const NAME: &'static str = "worker-liveness";
    const BUDGET: Duration = super::METRICS_BUDGET;

    fn period(&self) -> Duration {
        self.period
    }

    async fn run(&self) -> Result<(), PassError> {
        worker_liveness_pass(&self.scheduler)
            .await
            .map_err(Into::into)
    }
}

pub(crate) async fn worker_liveness_pass(scheduler: &Scheduler) -> anyhow::Result<()> {
    let timeout_secs = scheduler.db.config.proto.worker_heartbeat_timeout_secs;
    let timeout_ms = (timeout_secs as i64) * 1000;
    let now_ms = gradient_types::now().and_utc().timestamp_millis();
    for worker_id in scheduler.stale_workers(now_ms, timeout_ms).await {
        warn!(
            %worker_id,
            timeout_secs,
            "worker silent past heartbeat deadline - presumed dead (OOM-kill / frozen \
             host / network partition); unregistering and re-queuing its jobs"
        );
        scheduler.unregister_worker(&worker_id).await;
    }
    Ok(())
}

pub(crate) struct UnreclaimedJobSweep {
    pub(crate) scheduler: Arc<Scheduler>,
}

impl Pass for UnreclaimedJobSweep {
    const NAME: &'static str = "unreclaimed-job-sweep";
    const BUDGET: Duration = super::METRICS_BUDGET;

    fn period(&self) -> Duration {
        UNRECLAIMED_JOB_SWEEP_PERIOD
    }

    async fn run(&self) -> Result<(), PassError> {
        self.scheduler.requeue_unreclaimed(Instant::now()).await;
        self.scheduler
            .reap_overdue_aborts(ABORT_CONFIRM_GRACE)
            .await;
        Ok(())
    }
}

pub(crate) struct InstanceMetrics {
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) period: Duration,
    pub(crate) long_window_fits: tokio::sync::Mutex<crate::instance::LongWindowFits>,
}

impl Pass for InstanceMetrics {
    const NAME: &'static str = "instance-metrics";
    const BUDGET: Duration = super::METRICS_BUDGET;

    fn period(&self) -> Duration {
        self.period
    }

    async fn run(&self) -> Result<(), PassError> {
        instance_metrics_pass(&self.scheduler, &self.long_window_fits)
            .await
            .map_err(Into::into)
    }
}

pub(crate) struct BuildHistoryRefit {
    pub(crate) scheduler: Arc<Scheduler>,
}

impl Pass for BuildHistoryRefit {
    const NAME: &'static str = "build-history-refit";
    const BUDGET: Duration = super::CONSISTENCY_BUDGET;

    fn period(&self) -> Duration {
        super::BUILD_HISTORY_REFIT_PERIOD
    }

    async fn run(&self) -> Result<(), PassError> {
        let scoring = &self.scheduler.scoring;
        scoring
            .refresh_build_history(&self.scheduler.db.worker_db)
            .await
            .map_err(anyhow::Error::from)?;
        scoring.build_history.refit().await;
        Ok(())
    }
}

async fn instance_metrics_pass(
    scheduler: &Scheduler,
    cached_fits: &tokio::sync::Mutex<crate::instance::LongWindowFits>,
) -> anyhow::Result<()> {
    let c = scheduler.counts().await?;
    let counts = crate::instance::InstanceCounts {
        active_builds: c.active_builds,
        pending_builds: c.pending_builds,
        total_workers: clamp_to_u32(c.workers),
        idle_workers: clamp_to_u32(c.idle_workers),
        cpu_core_score_mean: c.cpu_core_score_mean,
        upload_speed_mean_mbps: c.upload_speed_mean_mbps,
        download_speed_mean_mbps: c.download_speed_mean_mbps,
        download_slots: u32::try_from(scheduler.db.config.nar.max_concurrent_downloads.get())
            .unwrap_or(u32::MAX),
        upload_slots: u32::try_from(scheduler.db.config.upload.concurrency.get())
            .unwrap_or(u32::MAX),
        storage_backlog_limit_secs: scheduler.db.config.scheduler.storage_backlog_secs,
    };
    let now = gradient_types::now();
    let mut fits = cached_fits.lock().await;
    fits.refresh_stale_transfer_costs(&scheduler.db.worker_db, now, LONG_WINDOW_FITS_REUSE_PERIOD)
        .await;
    fits.refresh_stale_parallel_slowdown(
        &scheduler.db.worker_db,
        now,
        LONG_WINDOW_FITS_REUSE_PERIOD,
    )
    .await;
    let ctx =
        crate::instance::compute_instance_context(&scheduler.db.worker_db, counts, &fits, now)
            .await;
    let fleet_core_score = ctx.cpu_core_score_mean;
    let ctx = Arc::new(ctx);
    scheduler.scoring.instance.store(Arc::clone(&ctx));
    let _ = scheduler
        .cast(crate::actor::SchedulerMsg::UpdateInstanceContext(ctx))
        .await;

    fits.refresh_stale_eval_history(&scheduler.db.worker_db, now, LONG_WINDOW_FITS_REUSE_PERIOD)
        .await;
    scheduler
        .scoring
        .eval_history
        .store(Arc::new(fits.eval_history(fleet_core_score)));
    Ok(())
}

pub(crate) struct WorkerSample {
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) period: Duration,
}

impl Pass for WorkerSample {
    const NAME: &'static str = "worker-sample";
    const BUDGET: Duration = super::METRICS_BUDGET;

    fn period(&self) -> Duration {
        self.period
    }

    async fn run(&self) -> Result<(), PassError> {
        worker_sample_pass(&self.scheduler)
            .await
            .map_err(Into::into)
    }
}

pub(crate) async fn worker_sample_pass(scheduler: &Scheduler) -> anyhow::Result<()> {
    let workers = scheduler.board_workers().await?;
    for info in &workers {
        crate::worker_lifecycle::record_worker_sample(&scheduler.db.worker_db, info).await;
    }
    let (workers, pending, active) = scheduler.metrics_snapshot().await?;
    scheduler.db.events.publish(worker::QueueDepth {
        workers,
        pending,
        active,
    });
    Ok(())
}

pub(crate) struct DeadInstanceTermination {
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) free_since: FreeLockSince,
}

impl Pass for DeadInstanceTermination {
    const NAME: &'static str = "dead-instance-termination";
    const BUDGET: Duration = super::METRICS_BUDGET;
    const RUN_AT_START: bool = true;

    fn period(&self) -> Duration {
        DEAD_INSTANCE_CHECK_INTERVAL
    }

    async fn run(&self) -> Result<(), PassError> {
        dead_instance_pass(&self.scheduler, &self.free_since)
            .await
            .map_err(Into::into)
    }
}

pub(crate) async fn dead_instance_pass(
    scheduler: &Scheduler,
    free_since: &FreeLockSince,
) -> anyhow::Result<()> {
    let grace = Duration::from_secs(scheduler.db.config.proto.assignment_reclaim_grace_secs);
    let ended = end_dead_instances(&scheduler.db.worker_db, grace, free_since).await?;
    for process in ended {
        warn!(
            server_instance = ?process.server_instance,
            connections_closed = process.connections_closed,
            cluster_attempts_closed = process.clusters.attempts_closed,
            clusters_requeued = process.clusters.clusters_requeued,
            clusters_aborted = process.clusters.clusters_aborted,
            pending_deliveries_made_due = process.pending_deliveries_made_due,
            evaluation_holds_released = process.evaluation_holds_released,
            "ended a server instance whose process stopped"
        );
        crate::build::requeue_closed_keys(
            &scheduler.db,
            &scheduler.graph,
            &process.clusters.job_keys_to_requeue,
            &Default::default(),
            gradient_graph::OrphanCause::ClusterAttemptEnded,
        )
        .await;
        scheduler.build_kick.kick();
    }
    let expired = gradient_db::scheduling::cluster::close_expired_attempts_and_requeue_cluster(
        &scheduler.db.worker_db,
    )
    .await?;
    if expired.attempts_closed > 0 {
        crate::build::requeue_closed_keys(
            &scheduler.db,
            &scheduler.graph,
            &expired.job_keys_to_requeue,
            &Default::default(),
            gradient_graph::OrphanCause::ClusterAttemptEnded,
        )
        .await;
        scheduler.build_kick.kick();
    }
    scheduler
        .retry_take_overs_abort_expired_nodes(Instant::now())
        .await;
    Ok(())
}

pub(crate) struct ClosedWorkerJobRequeuer {
    pub(crate) scheduler: Arc<Scheduler>,
}

impl Pass for ClosedWorkerJobRequeuer {
    const NAME: &'static str = "closed-worker-job-requeuer";
    const BUDGET: Duration = super::CONSISTENCY_BUDGET;

    fn period(&self) -> Duration {
        UNRECLAIMED_JOB_SWEEP_PERIOD
    }

    async fn run(&self) -> Result<(), PassError> {
        closed_worker_job_pass(&self.scheduler)
            .await
            .map_err(Into::into)
    }
}

pub(crate) async fn closed_worker_job_pass(scheduler: &Scheduler) -> anyhow::Result<()> {
    let keys =
        gradient_db::scheduling::assignment_record::abandon_open_assignments_for_inactive_workers(
            &scheduler.db.worker_db,
        )
        .await?;
    if keys.is_empty() {
        debug!("closed worker job sweep clean");
        return Ok(());
    }

    warn!(
        rows = keys.len(),
        "closed dispatch rows of workers that did not reconnect in time, re-queuing their jobs"
    );
    crate::build::requeue_closed_keys(
        &scheduler.db,
        &scheduler.graph,
        &keys,
        &Default::default(),
        gradient_graph::OrphanCause::WorkerLost,
    )
    .await;
    scheduler.build_kick.kick();
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EvalRepair {
    Complete,
    Fail,
    RequeueAbandonedDispatch,
    RequeueStuckFetching,
}

const MAX_FAILED_REPAIR_TRIES_PER_EVALUATION: u32 = 5;

fn plan_eval_repairs(lost: &[LostCompletion]) -> Vec<(EvaluationId, EvalRepair)> {
    lost.iter()
        .map(|l| {
            let repair = match l.outcome {
                DispatchedJobOutcome::Completed if l.status == EvaluationStatus::Fetching => {
                    EvalRepair::RequeueStuckFetching
                }
                DispatchedJobOutcome::Completed => EvalRepair::Complete,
                DispatchedJobOutcome::Failed => EvalRepair::Fail,
                DispatchedJobOutcome::Abandoned => EvalRepair::RequeueAbandonedDispatch,
            };
            (l.evaluation, repair)
        })
        .collect()
}

pub(crate) struct EvalCompletionWatchdog {
    pub(crate) scheduler: Arc<Scheduler>,
    pub(crate) failed_repair_count: tokio::sync::Mutex<HashMap<EvaluationId, u32>>,
}

impl Pass for EvalCompletionWatchdog {
    const NAME: &'static str = "eval-completion-watchdog";
    const BUDGET: Duration = super::CONSISTENCY_BUDGET;

    fn period(&self) -> Duration {
        super::EVAL_WATCHDOG_TICK
    }

    async fn run(&self) -> Result<(), PassError> {
        eval_completion_watchdog_pass(&self.scheduler, &mut *self.failed_repair_count.lock().await)
            .await
            .map_err(Into::into)
    }
}

async fn fail_ssh_evaluations_without_process(scheduler: &Scheduler) -> anyhow::Result<()> {
    let stopped = gradient_db::evaluations::watchdog::find_ssh_evaluations_without_process(
        &scheduler.db.worker_db,
        LOST_COMPLETION_GRACE_SECS,
    )
    .await?;
    for evaluation in stopped {
        let failed = scheduler
            .graph
            .transition(Transition::EvalFailed {
                evaluation,
                error: "The server stopped before it added all builds for this request to build over SSH. Start the build again."
                    .to_owned(),
                kind: BuildFailureKind::Permanent,
                missing_paths: Vec::new(),
            })
            .await;
        if let Err(e) = failed {
            warn!(error = %e, evaluation_id = %evaluation, "lost-completion repair failed");
        }
    }
    Ok(())
}

async fn stop_aborted_evaluation_jobs(scheduler: &Scheduler) -> anyhow::Result<()> {
    let unstopped =
        gradient_db::evaluations::watchdog::find_aborted_evaluations_with_unstopped_jobs(
            &scheduler.db.worker_db,
            ABORTED_JOB_STOP_GRACE_SECS,
        )
        .await?;
    for aborted in unstopped {
        scheduler
            .stop_aborted_evaluation(aborted.evaluation, !aborted.superseded)
            .await;
    }
    Ok(())
}

async fn retry_unsaved_continuations(scheduler: &Scheduler) -> anyhow::Result<()> {
    let unsaved = gradient_db::exec_jobs::continuations::list_unsaved_after_grace(
        &scheduler.db.worker_db,
        FINISHED_CONTINUATION_RESAVE_GRACE_SECS,
    )
    .await?;
    for continuation in unsaved {
        let exec_job = continuation.exec_job;
        let attempts = continuation.evaluation_save_attempts;
        let outcome = if attempts >= MAX_COMPLETION_SAVE_ATTEMPTS {
            ContinuationOutcome::Failed {
                error: "The server could not save the result of this evaluation.".to_owned(),
            }
        } else {
            ContinuationOutcome::Done
        };
        warn!(
            %exec_job,
            attempts,
            ?outcome,
            "The result of the evaluation requested with continue.json was not saved in time."
        );
        let ended = scheduler
            .graph
            .transition(Transition::ContinuationEnded { exec_job, outcome })
            .await;
        if let Err(e) = ended {
            warn!(error = format!("{e:#}"), %exec_job, "lost-completion repair failed");
        }
    }
    Ok(())
}

pub(crate) async fn eval_completion_watchdog_pass(
    scheduler: &Scheduler,
    failed_repair_count: &mut HashMap<EvaluationId, u32>,
) -> anyhow::Result<()> {
    stop_aborted_evaluation_jobs(scheduler).await?;
    retry_unsaved_continuations(scheduler).await?;
    fail_ssh_evaluations_without_process(scheduler).await?;
    let lost = gradient_db::evaluations::watchdog::lost_eval_completions(
        &scheduler.db.worker_db,
        LOST_COMPLETION_GRACE_SECS,
    )
    .await?;
    failed_repair_count.retain(|id, _| lost.iter().any(|row| row.evaluation == *id));
    if lost.is_empty() {
        debug!("eval completion watchdog clean");
        return Ok(());
    }

    let mut repaired = 0;
    for (evaluation, repair) in plan_eval_repairs(&lost) {
        warn!(
            evaluation_id = %evaluation,
            ?repair,
            grace_secs = LOST_COMPLETION_GRACE_SECS,
            "evaluation stranded past its job's terminal report - re-driving the lost transition"
        );

        let repaired_one = match repair {
            EvalRepair::Complete => scheduler.complete_eval_stream(evaluation).await,
            EvalRepair::RequeueStuckFetching => {
                scheduler.queue_fetched_evaluation(evaluation).await
            }
            EvalRepair::Fail => scheduler
                .graph
                .transition(Transition::EvalFailed {
                    evaluation,
                    error: "the worker reported this evaluation failed, but the failure was never \
                        recorded; recovered by the completion watchdog"
                        .to_string(),
                    kind: BuildFailureKind::Permanent,
                    missing_paths: Vec::new(),
                })
                .await
                .map(|_| ()),
            EvalRepair::RequeueAbandonedDispatch => {
                crate::build::requeue_closed_keys(
                    &scheduler.db,
                    &scheduler.graph,
                    &[crate::jobs::eval_job_key(evaluation, 0)],
                    &Default::default(),
                    gradient_graph::OrphanCause::WorkerLost,
                )
                .await;
                Ok(())
            }
        };

        match repaired_one {
            Ok(()) => repaired += 1,
            Err(e) => {
                warn!(error = %e, evaluation_id = %evaluation, "lost-completion repair failed");
                let tries = failed_repair_count.entry(evaluation).or_default();
                *tries += 1;
                if *tries >= MAX_FAILED_REPAIR_TRIES_PER_EVALUATION {
                    fail_evaluation_after_failed_repairs(scheduler, evaluation, *tries, &e).await;
                }
            }
        }
    }

    if repaired > 0 {
        scheduler.build_kick.kick();
    }
    Ok(())
}

async fn fail_evaluation_after_failed_repairs(
    scheduler: &Scheduler,
    evaluation: EvaluationId,
    tries: u32,
    error: &anyhow::Error,
) {
    let failed = scheduler
        .graph
        .transition(Transition::EvalFailed {
            evaluation,
            error: format!(
                "The server failed to complete this evaluation after {tries} attempts: {error:#}"
            ),
            kind: BuildFailureKind::Permanent,
            missing_paths: Vec::new(),
        })
        .await;
    if let Err(e) = failed {
        warn!(error = %e, evaluation_id = %evaluation, "failing an evaluation after failed repairs failed");
    }
}

pub(crate) struct OrphanedDispatchRequeue {
    pub(crate) scheduler: Arc<Scheduler>,
}

impl Pass for OrphanedDispatchRequeue {
    const NAME: &'static str = "orphaned-dispatch-requeue";
    const BUDGET: Duration = super::CONSISTENCY_BUDGET;

    fn period(&self) -> Duration {
        super::EVAL_WATCHDOG_TICK
    }

    async fn run(&self) -> Result<(), PassError> {
        orphaned_dispatch_pass(&self.scheduler)
            .await
            .map_err(Into::into)
    }
}

const EXEC_JOB_REPORT_NOT_SAVED: &str = "The worker reported the job as failed, \
    but the server did not store the reason.";

pub(crate) async fn orphaned_dispatch_pass(scheduler: &Scheduler) -> anyhow::Result<()> {
    let db = &scheduler.db.worker_db;
    let lost_builds = gradient_db::scheduling::build_watchdog::lost_build_completions(
        db,
        LOST_COMPLETION_GRACE_SECS,
    )
    .await?;
    let exec_jobs = gradient_db::exec_jobs::attempts::find_jobs_with_stale_open_attempts(
        db,
        LOST_COMPLETION_GRACE_SECS,
    )
    .await?;
    if lost_builds.is_empty() && exec_jobs.is_empty() {
        debug!("orphaned dispatch requeue clean");
        return Ok(());
    }

    warn!(
        shared_builds = lost_builds.len(),
        exec_jobs = exec_jobs.len(),
        grace_secs = LOST_COMPLETION_GRACE_SECS,
        "jobs left running behind a closed dispatch - re-driving the lost transition"
    );
    let (abandoned_exec_jobs, ended_exec_jobs): (Vec<_>, Vec<_>) = exec_jobs
        .into_iter()
        .partition(|stale| stale.outcome == DispatchedJobOutcome::Abandoned);
    let (abandoned, repairs): (Vec<_>, Vec<_>) = lost_builds
        .into_iter()
        .partition(|lost| lost.outcome == DispatchedJobOutcome::Abandoned);
    let keys: Vec<String> = abandoned
        .into_iter()
        .map(|lost| crate::jobs::build_job_key(lost.shared_build))
        .chain(
            abandoned_exec_jobs
                .into_iter()
                .map(|stale| crate::exec_job::exec_job_key(stale.exec_job)),
        )
        .collect();
    crate::build::requeue_closed_keys(
        &scheduler.db,
        &scheduler.graph,
        &keys,
        &Default::default(),
        gradient_graph::OrphanCause::WorkerLost,
    )
    .await;
    for stale in ended_exec_jobs {
        let (reason, message) = match stale.outcome {
            DispatchedJobOutcome::Completed => (AttemptEndReason::Completed, None),
            _ => (
                AttemptEndReason::Failed,
                Some(EXEC_JOB_REPORT_NOT_SAVED.to_owned()),
            ),
        };
        let ended = scheduler
            .graph
            .transition(Transition::ExecAttemptEnded {
                attempt: stale.attempt,
                reason,
                message,
            })
            .await;
        if let Err(e) = ended {
            warn!(error = %e, exec_job = %stale.exec_job, outcome = ?stale.outcome, "exec job end repair failed");
        }
    }
    let mut repaired_builds = 0;
    for lost in repairs {
        if repaired_builds == MAX_LOST_COMPLETION_REPAIRS_PER_PASS {
            break;
        }
        let repaired = scheduler
            .send_transition_and_fetch_substitute_log(Transition::ReapplyClosedDispatchReport {
                shared_build: lost.shared_build,
                closed_dispatch: lost.closed_dispatch,
                outcome: lost.outcome,
            })
            .await;
        match repaired {
            Ok(_) => repaired_builds += 1,
            Err(e) => {
                warn!(error = %e, shared_build = %lost.shared_build, outcome = ?lost.outcome, "lost build completion repair failed");
            }
        }
    }
    scheduler.build_kick.kick();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lost(status: EvaluationStatus, outcome: DispatchedJobOutcome) -> LostCompletion {
        LostCompletion {
            evaluation: EvaluationId::now_v7(),
            status,
            outcome,
        }
    }

    #[test]
    fn eval_repairs_map_each_outcome_to_the_lost_transition_and_requeue_abandoned_rows() {
        let rows = vec![
            lost(
                EvaluationStatus::EvaluatingFlake,
                DispatchedJobOutcome::Completed,
            ),
            lost(
                EvaluationStatus::EvaluatingFlake,
                DispatchedJobOutcome::Failed,
            ),
            lost(EvaluationStatus::Fetching, DispatchedJobOutcome::Abandoned),
            lost(EvaluationStatus::Fetching, DispatchedJobOutcome::Completed),
        ];

        assert_eq!(
            plan_eval_repairs(&rows),
            vec![
                (rows[0].evaluation, EvalRepair::Complete),
                (rows[1].evaluation, EvalRepair::Fail),
                (rows[2].evaluation, EvalRepair::RequeueAbandonedDispatch),
                (rows[3].evaluation, EvalRepair::RequeueStuckFetching),
            ]
        );
    }
}
