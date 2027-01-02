/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow};
use futures::FutureExt as _;
use futures::future::BoxFuture;
use gradient_db::connection::find_sessions_with_transaction_older_than;
use gradient_db::context::TransactionBlockedParents;
use gradient_db::exec_jobs::continuations::increment_finished_result_save_attempt;
use gradient_db::graph::can_start::{ParentWithPendingInputs, find_startable_parent_builds};
use gradient_db::graph::consistency::BuildGraphConsistencyCheckStep;
use gradient_db::graph::repair::{
    RepairReport, RepairScope, RepairStep, log_repair_progress, next_repair_step,
};
use gradient_db::scheduling::build_claim::{WorkerClaims, claim_builds_for_workers};
use gradient_db::scheduling::cluster::claim_cluster;
use gradient_db::status::{
    CompletionCheckBuildSet, building_derivations_for_output_path_hashes, complete_builds,
    find_needed_output_paths_missing_from_store_by_build,
};
use gradient_db::store_path_content_variant_trust::request_unsigned_signature_backfill;
use gradient_db::{DbContext, StepIsolation, is_retryable_connection_failure};
use gradient_entity::StorePath;
use gradient_types::ids::{CacheId, ExecJobId, WorkerConnectionId};
use gradient_types::{DerivationBuildId, DerivationId};
use gradient_util::supervision::SupervisorHealth;
use gradient_util::telemetry::{STATS, metric};
use ractor::{Actor, ActorProcessingErr, ActorRef, RpcReplyPort};
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QuerySelect, TransactionTrait,
};
use std::collections::{HashMap, HashSet, VecDeque};
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, info, warn};

use crate::build_dispatch_writer::{
    BuildDispatchMsg, BuildDispatchWriter, BuildDispatchWriterArgs,
};
use crate::messages::{
    BatchClaimResult, BuildClaim, BuildCompleted, BuildOutputReportReply, BuildSaveResult,
    BuildStart, CachedNarAddedToStore, ClusterClaim, ContinuationOutcome, DemoteReport, Demotion,
    FinishedBuildSave, GcReport, GcRequest, NarCommit, NarCommitted, QueuedBuildOutput,
    RecordBatch, RecordReport, RequeueScope, SubstituteLog, Transition, TransitionReport,
    UpstreamHit,
};
use crate::record;
use crate::record_writer::{
    EvaluationRecordWriter, EvaluationRecordWriterArgs, PendingWork, RecordWriteJob,
    RecordWriterMsg, job_store_path_hashes,
};
use crate::{
    build_output, claims, continuation, demote, finished_builds, gc, nar, requeue, transition,
};

pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// This budget is the only bound on a caller waiting out the queue ahead of its message.
/// A session behind a burst must block its reader through TCP backpressure.
/// Postgres is enforcing the budget per statement as well.
/// The rollback is waiting for the running statement and cannot bound it alone.
pub const GRAPH_TX_BUDGET: Duration = Duration::from_secs(120);
pub const GRAPH_TX_ATTEMPTS: u32 = 5;
pub const DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS: GraphWriterTransactionLimits =
    GraphWriterTransactionLimits {
        message_kind: "message",
        transaction_wall_clock_time_limit: GRAPH_TX_BUDGET,
        statement_lock_wait_timeout: Duration::from_secs(10),
        max_transaction_attempts: GRAPH_TX_ATTEMPTS,
    };
pub const GRAPH_WRITER_SIGNED_DEPENDENCY_OUTPUT_ROW_INSERT_TRANSACTION_LIMITS:
    GraphWriterTransactionLimits = GraphWriterTransactionLimits {
    message_kind: "insert_signed_dependency_output_rows",
    transaction_wall_clock_time_limit: Duration::from_secs(10),
    statement_lock_wait_timeout: Duration::from_secs(2),
    max_transaction_attempts: 1,
};
const GRAPH_TX_RETRY_DELAY: Duration = Duration::from_millis(250);
const RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(30),
];
pub(crate) const FAILED_BATCH_REPORT_BUDGET: Duration = Duration::from_secs(120);
pub(crate) const FAILED_BATCH_SINGLE_REPORT_BUDGET: Duration = Duration::from_secs(30);
/// Half the minimum wait limit for other writers' locks, 2 seconds in `GraphWriterTransactionLimits::for_maintenance_unit`. Longer waits on a record transaction's rows make their statements fail.
pub const RECORD_TRANSACTION_TIME_TARGET: Duration = Duration::from_secs(1);
pub const RECORD_ROW_COUNT_RANGE: std::ops::RangeInclusive<usize> = 100..=5000;
pub const INITIAL_ROW_BUDGET: usize = 250;
const MAX_MAINTENANCE_WAIT: Duration = Duration::from_secs(10);
pub const NAR_COMMIT_BUDGET: usize = 128;
pub const NAR_FLUSH_TIME: Duration = Duration::from_millis(100);
const MAX_UPLOAD_CONFIRM_WAIT: Duration = Duration::from_millis(50);
pub const CLAIM_TRANSACTION_KIND: &str = "claim_transaction_overhead";
pub(crate) const MAX_REPAIR_STEP_RETRIES: u32 = 3;
pub(crate) const MAX_BUILDS_PER_RECHECK: usize = 500;
const GRAPH_WRITER_DATABASE_POOL_CONNECTION_COUNT: u32 = 4;
const BUILD_DISPATCH_WRITER_DATABASE_POOL_CONNECTION_COUNT: u32 = 2;
pub const HEALTH_NAME: &str = "graph";
pub const DEMOTE_COMPLETED_BUILDS_MISSING_NEEDED_STORED_OUTPUT_COPIES_STEP_NAME: &str =
    "demote_completed_builds_missing_needed_stored_output_copies";

pub(crate) type Reply<T> = RpcReplyPort<anyhow::Result<T>>;

#[derive(Debug)]
struct FlushStepFailed {
    step_kind: &'static str,
}

impl std::fmt::Display for FlushStepFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Flush step {} failed without its own savepoint. Retries of the transaction use one savepoint for each step.",
            self.step_kind
        )
    }
}

fn record_metric(metric: &'static str, label: &'static str, value: f64) {
    STATS.record(metric, label, value);
    #[cfg(test)]
    RECORDED_METRICS.with_borrow_mut(|recorded| {
        if let Some(recorded) = recorded {
            recorded.push((metric, label));
        }
    });
}

#[cfg(test)]
thread_local! {
    pub(crate) static COMMITTED_MESSAGE_KINDS: std::cell::RefCell<Option<Vec<&'static str>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static RECORDED_METRICS: std::cell::RefCell<Option<Vec<(&'static str, &'static str)>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static REPAIR_STEP_FAIL_COUNT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    pub(crate) static QUEUE_BUILDS_STEP_FAIL_COUNT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    pub(crate) static MAINTENANCE_WAIT_OVERRIDE: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static RECORD_ROW_BUDGET_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static WAIT_AFTER_LAST_STATEMENT: std::cell::RefCell<Option<(&'static str, Arc<tokio::sync::Notify>)>> =
        const { std::cell::RefCell::new(None) };
}

#[derive(Clone, Copy, Debug)]
pub struct GraphWriterTransactionLimits {
    pub message_kind: &'static str,
    pub transaction_wall_clock_time_limit: Duration,
    pub statement_lock_wait_timeout: Duration,
    pub max_transaction_attempts: u32,
}

impl GraphWriterTransactionLimits {
    pub const fn for_message_kind(message_kind: &'static str) -> Self {
        Self {
            message_kind,
            ..DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS
        }
    }

    pub const fn for_maintenance_unit(message_kind: &'static str) -> Self {
        Self {
            message_kind,
            transaction_wall_clock_time_limit: Duration::from_secs(30),
            statement_lock_wait_timeout: Duration::from_secs(2),
            max_transaction_attempts: 2,
        }
    }

    pub const fn for_consistency_check_step(step: BuildGraphConsistencyCheckStep) -> Self {
        Self::for_consistency_check_message_kind(step.step_name())
    }

    pub const fn for_consistency_check_message_kind(message_kind: &'static str) -> Self {
        Self {
            message_kind,
            transaction_wall_clock_time_limit: GRAPH_TX_BUDGET,
            statement_lock_wait_timeout: Duration::from_secs(2),
            max_transaction_attempts: 1,
        }
    }

    fn effective_statement_lock_wait_timeout(self) -> Duration {
        self.statement_lock_wait_timeout.min(
            self.transaction_wall_clock_time_limit
                .saturating_sub(Duration::from_millis(1)),
        )
    }
}

#[derive(Debug)]
struct GraphWriterTransactionWallClockTimeLimitExceededError {
    transaction_wall_clock_time_limit: Duration,
}

impl std::fmt::Display for GraphWriterTransactionWallClockTimeLimitExceededError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "graph transaction exceeded {}s",
            self.transaction_wall_clock_time_limit.as_secs()
        )
    }
}

impl std::error::Error for GraphWriterTransactionWallClockTimeLimitExceededError {}

#[derive(Debug)]
pub(crate) struct CommitOutcomeUnknown;

impl std::fmt::Display for CommitOutcomeUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "The server got no answer about whether the database saved the transaction. The connection closed during commit.",
        )
    }
}

impl std::error::Error for CommitOutcomeUnknown {}

pub enum GraphMsg {
    Record(RecordBatch, Reply<RecordReport>),
    UpstreamHits(HashMap<String, UpstreamHit>, Reply<()>),
    UpstreamProbed(Vec<DerivationId>, Reply<()>),
    CommitNar(NarCommit, Reply<NarCommitted>),
    CachedNarAddedToStore(CachedNarAddedToStore, Reply<Option<String>>),
    Transition(Transition, Reply<TransitionReport>),
    Requeue(RequeueScope, Reply<u64>),
    Demote(Demotion, Reply<DemoteReport>),
    Gc(GcRequest, Reply<GcReport>),
    ClaimClusterAttempt {
        claim: ClusterClaim,
        reply: Reply<bool>,
    },
    BuildStarted(BuildStart),
    BuildOutput(QueuedBuildOutput, Reply<BuildOutputReportReply>),
    BuildCompleted(BuildCompleted, Reply<Option<SubstituteLog>>),
    FinishedBuilds(Vec<FinishedBuildSave>, Reply<Vec<BuildSaveResult>>),
    Flush,
    RunNextMaintenanceUnit,
    RecordWriterIdle,
    RecordWriterPausedForMaintenance,
    RecheckNeed(Vec<DerivationId>),
    UnblockMoreParents,
}

impl GraphMsg {
    fn metric_label(&self) -> &'static str {
        match self {
            Self::Record(..) => "record",
            Self::UpstreamHits(..) => "upstream_hits",
            Self::UpstreamProbed(..) => "upstream_probed",
            Self::CommitNar(..) => "commit_nar",
            Self::CachedNarAddedToStore(..) => "nar_added_to_store",
            Self::Transition(..) => "transition",
            Self::Requeue(..) => "requeue",
            Self::Demote(..) => "demote",
            Self::Gc(..) => "gc",
            Self::ClaimClusterAttempt { .. } => "claim_cluster",
            Self::BuildStarted(..) => "build_started",
            Self::BuildOutput(..) => "build_output",
            Self::BuildCompleted(..) => "build_completed",
            Self::FinishedBuilds(..) => finished_builds::TRANSACTION_KIND,
            Self::Flush => "flush",
            Self::RunNextMaintenanceUnit => "run_next_maintenance_unit",
            Self::RecordWriterIdle => "record_writer_idle",
            Self::RecordWriterPausedForMaintenance => "record_writer_paused_for_maintenance",
            Self::RecheckNeed(..) => "recheck_need",
            Self::UnblockMoreParents => "unblock_parents",
        }
    }
}

pub struct GraphArgs {
    pub ctx: DbContext,
    pub health: Option<Arc<SupervisorHealth>>,
    pub build_dispatch_writer: watch::Sender<Option<ActorRef<BuildDispatchMsg>>>,
}

pub struct GraphState {
    ctx: DbContext,
    health: Option<Arc<SupervisorHealth>>,
    evaluation_record_writer: ActorRef<RecordWriterMsg>,
    build_dispatch_writer: ActorRef<BuildDispatchMsg>,
    pending_work: PendingWork,
    nars: Vec<(NarCommit, Reply<NarCommitted>)>,
    build_starts: Vec<BuildStart>,
    build_outputs: Vec<(QueuedBuildOutput, Reply<BuildOutputReportReply>)>,
    build_completions: Vec<(BuildCompleted, Reply<Option<SubstituteLog>>)>,
    finished_builds: Vec<(Vec<FinishedBuildSave>, Reply<Vec<BuildSaveResult>>)>,
    flush_pending: bool,
    maintenance_work_waiting_behind_foreground_messages: VecDeque<MaintenanceWorkQueueEntry>,
    run_next_maintenance_unit_message_is_queued: bool,
    unblock_more_parents_message_is_queued: Arc<AtomicBool>,
    _unblock_forward_task: AbortOnDropHandle<()>,
}

struct MaintenanceWorkQueueEntry {
    first_queued_at: Instant,
    work: QueuedMaintenanceWork,
}

enum QueuedMaintenanceWork {
    Transition(Box<Transition>, Reply<TransitionReport>),
    Requeue(RequeueScope, Reply<u64>),
    Demote(Demotion, Reply<DemoteReport>),
    Gc(GcRequest, Reply<GcReport>),
    RepairBuildGraphChunk {
        scope: RepairScope,
        step: RepairStep,
        failure_count: u32,
        earlier_repair_report: RepairReport,
        reply: Reply<TransitionReport>,
    },
}

impl GraphState {
    fn record<T>(&self, outcome: &anyhow::Result<T>) {
        record_graph_health(self.health.as_deref(), outcome);
    }
}

pub(crate) fn record_graph_health<T>(
    health: Option<&SupervisorHealth>,
    outcome: &anyhow::Result<T>,
) {
    let Some(health) = health else {
        return;
    };
    health.with(HEALTH_NAME, |h| match outcome {
        Ok(_) => h.last_ok_at = Some(Instant::now()),
        Err(e) => {
            h.pass_errors += 1;
            h.last_error = Some(e.to_string());
        }
    });
}

pub struct GraphWriter;

impl Actor for GraphWriter {
    type Msg = GraphMsg;
    type State = GraphState;
    type Arguments = GraphArgs;

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let mut ctx = args.ctx;
        let mut build_dispatch_writer_ctx = ctx.clone();
        build_dispatch_writer_ctx.worker_db = ctx
            .worker_db
            .new_with_separate_connection_pool_and_session_settings(
                BUILD_DISPATCH_WRITER_DATABASE_POOL_CONNECTION_COUNT,
                &[],
            );
        ctx.worker_db = ctx
            .worker_db
            .new_with_separate_connection_pool_and_session_settings(
                GRAPH_WRITER_DATABASE_POOL_CONNECTION_COUNT,
                &[],
            );
        let (graph_writer_builds, record_writer_builds) =
            gradient_db::context::UnneededBuilds::new_writer_pair();
        build_dispatch_writer_ctx.memory.builds_to_recheck = graph_writer_builds.clone();
        ctx.memory.builds_to_recheck = graph_writer_builds;
        let mut record_writer_ctx = ctx.clone();
        record_writer_ctx.memory.builds_to_recheck = record_writer_builds;
        let pending_work = PendingWork::default();
        let unblock_more_parents_message_is_queued = Arc::new(AtomicBool::new(false));
        send_unblock_more_parents_if_not_queued(&myself, &unblock_more_parents_message_is_queued)?;
        #[expect(
            clippy::disallowed_methods,
            reason = "the state of the graph writer can keep this task in an AbortOnDropHandle and abort it on actor stop, so shutdown tracking isn't needed"
        )]
        let unblock_forward_task = AbortOnDropHandle::new(tokio::spawn(forward_unblock_requests(
            ctx.memory.parents_still_blocked.clone(),
            myself.clone(),
            Arc::clone(&unblock_more_parents_message_is_queued),
        )));
        let (evaluation_record_writer, _) = Actor::spawn_linked(
            None,
            EvaluationRecordWriter,
            EvaluationRecordWriterArgs {
                ctx: record_writer_ctx,
                health: args.health.clone(),
                graph_writer: myself.clone(),
                pending_work: pending_work.clone(),
            },
            myself.get_cell(),
        )
        .await?;
        let (build_dispatch_writer, _) = Actor::spawn_linked(
            None,
            BuildDispatchWriter,
            BuildDispatchWriterArgs {
                ctx: build_dispatch_writer_ctx,
                health: args.health.clone(),
            },
            myself.get_cell(),
        )
        .await?;
        args.build_dispatch_writer
            .send_replace(Some(build_dispatch_writer.clone()));
        Ok(GraphState {
            ctx,
            health: args.health,
            evaluation_record_writer,
            build_dispatch_writer,
            pending_work,
            nars: Vec::new(),
            build_starts: Vec::new(),
            build_outputs: Vec::new(),
            build_completions: Vec::new(),
            finished_builds: Vec::new(),
            flush_pending: false,
            maintenance_work_waiting_behind_foreground_messages: VecDeque::new(),
            run_next_maintenance_unit_message_is_queued: false,
            unblock_more_parents_message_is_queued,
            _unblock_forward_task: unblock_forward_task,
        })
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        st: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        STATS.record(
            metric::GRAPH_WRITER_MESSAGES_RECEIVED,
            msg.metric_label(),
            1.0,
        );
        handle_graph_message(myself, msg, st).await
    }

    async fn post_stop(
        &self,
        _myself: ActorRef<Self::Msg>,
        st: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let _ = tokio::join!(
            st.evaluation_record_writer
                .stop_and_wait(None, Some(GRAPH_TX_BUDGET)),
            st.build_dispatch_writer
                .stop_and_wait(None, Some(GRAPH_TX_BUDGET)),
        );
        Ok(())
    }
}

// No inlining via type erasure. rustc can inline cross-crate functions. Crates that run this
// actor compute the nested future's layout and overflow the query's depth limit.
#[inline(never)]
fn handle_graph_message(
    myself: ActorRef<GraphMsg>,
    msg: GraphMsg,
    st: &mut GraphState,
) -> BoxFuture<'_, Result<(), ActorProcessingErr>> {
    async move {
        match msg {
            GraphMsg::RunNextMaintenanceUnit => {
                st.run_next_maintenance_unit_message_is_queued = false;
                flush(&myself, st).await?;
                run_next_maintenance_work(st).await;
                send_run_next_maintenance_unit_if_not_queued(&myself, st);
            }
            GraphMsg::RecordWriterIdle => send_run_next_maintenance_unit_if_not_queued(&myself, st),
            GraphMsg::RecordWriterPausedForMaintenance => {
                flush(&myself, st).await?;
                run_overdue_maintenance(st).await;
                st.evaluation_record_writer
                    .send_message(RecordWriterMsg::WriteNext)?;
            }
            GraphMsg::Transition(
                t @ (Transition::RunConsistencyCheckStep { .. }
                | Transition::DemoteCompletedBuildsMissingNeededStoredOutputCopies),
                reply,
            ) => queue_maintenance_work(
                &myself,
                st,
                QueuedMaintenanceWork::Transition(Box::new(t), reply),
            ),
            GraphMsg::Requeue(scope, reply) => {
                queue_maintenance_work(&myself, st, QueuedMaintenanceWork::Requeue(scope, reply))
            }
            GraphMsg::Demote(demotion, reply) => {
                queue_maintenance_work(&myself, st, QueuedMaintenanceWork::Demote(demotion, reply))
            }
            GraphMsg::Gc(request, reply) => {
                queue_maintenance_work(&myself, st, QueuedMaintenanceWork::Gc(request, reply))
            }
            GraphMsg::Record(batch, reply) => {
                send_pending_work(st, RecordWriteJob::EvaluationBatch(batch, reply))?;
            }
            GraphMsg::Flush => {
                st.flush_pending = false;
                flush(&myself, st).await?;
            }
            GraphMsg::UpstreamHits(hits, reply) => {
                if hits.keys().any(|hash| st.pending_work.has_hash(hash)) {
                    send_pending_work(st, RecordWriteJob::UpstreamCacheOutputs(hits, reply))?;
                } else {
                    st.pending_work.add_queued_message(&[]);
                    st.evaluation_record_writer
                        .send_message(RecordWriterMsg::HitsBeforeQueue(hits, reply))?;
                }
            }
            GraphMsg::UpstreamProbed(shared_builds, reply) => {
                st.pending_work.add_queued_message(&[]);
                st.evaluation_record_writer
                    .send_message(RecordWriterMsg::UpstreamProbeAnswers(shared_builds, reply))?;
            }
            GraphMsg::CommitNar(commit, reply) => {
                st.nars.push((commit, reply));
                queue_flush(&myself, st).await?;
            }
            GraphMsg::BuildStarted(start) => {
                st.build_starts.push(start);
                queue_flush(&myself, st).await?;
            }
            GraphMsg::BuildOutput(report, reply) => {
                st.build_outputs.push((report, reply));
                queue_flush(&myself, st).await?;
            }
            GraphMsg::BuildCompleted(completed, reply) => {
                st.build_completions.push((completed, reply));
                queue_flush(&myself, st).await?;
            }
            GraphMsg::FinishedBuilds(builds, reply) => {
                st.finished_builds.push((builds, reply));
                queue_flush(&myself, st).await?;
            }
            GraphMsg::CachedNarAddedToStore(added, reply) => {
                if store_path_hash(&added.store_path)
                    .is_some_and(|hash| st.pending_work.has_hash(&hash))
                {
                    send_pending_work(st, RecordWriteJob::CachedNarAdded(added, reply))?;
                } else {
                    flush(&myself, st).await?;
                    let _ = reply
                        .send(record_cached_nar_added(&st.ctx, st.health.as_deref(), &added).await);
                }
            }
            GraphMsg::Transition(Transition::EvalStreamCompleted { evaluation }, reply) => {
                queue_repair_after_builds_were_saved(
                    &myself,
                    st,
                    RepairScope::Eval(evaluation),
                    reply,
                );
            }
            GraphMsg::Transition(
                Transition::BuildRequestDerivationsSaved {
                    evaluation,
                    requested,
                },
                reply,
            ) => {
                let scope = RepairScope::RestartRequested {
                    evaluation,
                    requested,
                };
                queue_repair_after_builds_were_saved(&myself, st, scope, reply);
            }
            GraphMsg::Transition(
                Transition::ContinuationEnded {
                    exec_job,
                    outcome: ContinuationOutcome::Done,
                },
                reply,
            ) => {
                flush(&myself, st).await?;
                commit_save_and_queue_repairs(&myself, st, exec_job, reply).await;
            }
            GraphMsg::Transition(
                t @ (Transition::EvalFailed { .. }
                | Transition::AbortEvaluationSharedBuilds { .. }
                | Transition::AbortEvaluationBuildJobs { .. }
                | Transition::Repair { .. }),
                reply,
            ) => send_pending_work(st, RecordWriteJob::EvaluationTransition(t, reply))?,
            GraphMsg::Transition(t, reply) => {
                flush(&myself, st).await?;
                let _ = reply.send(apply_transition(&st.ctx, st.health.as_deref(), t).await);
            }
            GraphMsg::ClaimClusterAttempt { claim, reply } => {
                flush(&myself, st).await?;
                let claim = &claim;
                let limits = GraphWriterTransactionLimits::for_message_kind("claim_cluster");
                let result = transact(&st.ctx, limits, move |scoped| async move {
                    Ok(claim_cluster(&scoped, claim).await?)
                })
                .await;
                st.record(&result.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));
                let _ = reply.send(result);
            }
            GraphMsg::RecheckNeed(derivations) => {
                let builds_after_limit =
                    compute_builds_needed_again(&st.ctx, st.health.as_deref(), derivations).await;
                if !builds_after_limit.is_empty() {
                    myself.send_message(GraphMsg::RecheckNeed(builds_after_limit))?;
                }
            }
            GraphMsg::UnblockMoreParents => {
                st.unblock_more_parents_message_is_queued
                    .store(false, Ordering::SeqCst);
                match unblock_blocked_parents(st).await {
                    Ok(true) => send_unblock_more_parents_if_not_queued(
                        &myself,
                        &st.unblock_more_parents_message_is_queued,
                    )?,
                    Ok(false) => {}
                    Err(e) => warn!(
                        error = format!("{e:#}"),
                        "The transaction failed to unblock the next parent of the dependency. These parents stay blocked until the next consistency check can start the unblocking again."
                    ),
                }
            }
        }
        move_lost_builds_to_recheck(st)?;

        Ok(())
    }
    .boxed()
}

fn queue_repair_after_builds_were_saved(
    myself: &ActorRef<GraphMsg>,
    st: &mut GraphState,
    scope: RepairScope,
    reply: Reply<TransitionReport>,
) {
    queue_maintenance_work(
        myself,
        st,
        QueuedMaintenanceWork::RepairBuildGraphChunk {
            scope,
            step: RepairStep::RequeueFailedClosureBuilds,
            failure_count: 0,
            earlier_repair_report: RepairReport::default(),
            reply,
        },
    );
}

async fn commit_save_and_queue_repairs(
    myself: &ActorRef<GraphMsg>,
    st: &mut GraphState,
    exec_job: ExecJobId,
    reply: Reply<TransitionReport>,
) {
    let limits = GraphWriterTransactionLimits::for_message_kind("transition");
    let result = transact(&st.ctx, limits, move |scoped| async move {
        Ok(increment_finished_result_save_attempt(&scoped.worker_db, exec_job).await?)
    })
    .await;
    st.record(&result);
    match result {
        Ok(Some(continuation)) => {
            let scope = RepairScope::RepairAfterContinuation {
                evaluation: continuation.evaluation,
                exec_job,
            };
            queue_repair_after_builds_were_saved(myself, st, scope, reply);
        }
        Ok(None) => {
            let _ = reply.send(Ok(TransitionReport::default()));
        }
        Err(e) => {
            let _ = reply.send(Err(e));
        }
    }
}

fn queue_maintenance_work(
    myself: &ActorRef<GraphMsg>,
    st: &mut GraphState,
    work: QueuedMaintenanceWork,
) {
    st.maintenance_work_waiting_behind_foreground_messages
        .push_back(MaintenanceWorkQueueEntry {
            first_queued_at: Instant::now(),
            work,
        });
    update_oldest_wait_start(st);
    send_run_next_maintenance_unit_if_not_queued(myself, st);
}

fn send_run_next_maintenance_unit_if_not_queued(myself: &ActorRef<GraphMsg>, st: &mut GraphState) {
    if first_runnable_maintenance_index(st).is_some()
        && !st.run_next_maintenance_unit_message_is_queued
    {
        st.run_next_maintenance_unit_message_is_queued = myself
            .send_message(GraphMsg::RunNextMaintenanceUnit)
            .is_ok();
    }
}

fn first_runnable_maintenance_index(st: &GraphState) -> Option<usize> {
    let record_writer_idle = st.pending_work.unfinished_work_count() == 0;
    st.maintenance_work_waiting_behind_foreground_messages
        .iter()
        .position(|entry| record_writer_idle || !maintenance_waits_for_record_writer(&entry.work))
}

fn update_oldest_wait_start(st: &GraphState) {
    let oldest = st
        .maintenance_work_waiting_behind_foreground_messages
        .iter()
        .filter(|entry| maintenance_waits_for_record_writer(&entry.work))
        .map(|entry| entry.first_queued_at)
        .min();
    st.pending_work.set_oldest_wait_start(oldest);
}

pub(crate) fn maintenance_wait_overdue(wait_start: Instant) -> bool {
    #[cfg(test)]
    if let Some(max_wait) = MAINTENANCE_WAIT_OVERRIDE.get() {
        return wait_start.elapsed() >= max_wait;
    }
    wait_start.elapsed() >= MAX_MAINTENANCE_WAIT
}

fn maintenance_waits_for_record_writer(work: &QueuedMaintenanceWork) -> bool {
    !matches!(work, QueuedMaintenanceWork::Requeue(..))
}

pub(crate) async fn apply_transition(
    ctx: &DbContext,
    health: Option<&SupervisorHealth>,
    t: Transition,
) -> anyhow::Result<TransitionReport> {
    let limits = graph_writer_transaction_limits_for_transition_message(&t);
    let t = &t;
    let result = transact(ctx, limits, move |scoped| async move {
        Box::pin(transition::apply(&scoped, t.clone())).await
    })
    .await;
    record_graph_health(health, &result);
    result
}

async fn run_next_maintenance_work(st: &mut GraphState) {
    if let Some(index) = first_runnable_maintenance_index(st) {
        run_maintenance_at(st, index).await;
    }
}

async fn run_overdue_maintenance(st: &mut GraphState) {
    let overdue = st
        .maintenance_work_waiting_behind_foreground_messages
        .iter()
        .position(|entry| {
            maintenance_waits_for_record_writer(&entry.work)
                && maintenance_wait_overdue(entry.first_queued_at)
        });
    if let Some(index) = overdue {
        run_maintenance_at(st, index).await;
    }
}

async fn run_maintenance_at(st: &mut GraphState, index: usize) {
    let Some(MaintenanceWorkQueueEntry {
        first_queued_at,
        work,
    }) = st
        .maintenance_work_waiting_behind_foreground_messages
        .remove(index)
    else {
        return;
    };
    let next_step = match work {
        QueuedMaintenanceWork::Transition(t, reply) => {
            let _ = reply.send(apply_transition(&st.ctx, st.health.as_deref(), *t).await);
            None
        }
        QueuedMaintenanceWork::Requeue(scope, reply) => {
            let _ = reply.send(requeue(st, scope).await);
            None
        }
        QueuedMaintenanceWork::Demote(demotion, reply) => {
            let _ = reply.send(demote(st, demotion).await);
            None
        }
        QueuedMaintenanceWork::Gc(request, reply) => {
            let _ = reply.send(collect_garbage(st, request).await);
            None
        }
        QueuedMaintenanceWork::RepairBuildGraphChunk {
            scope,
            step,
            failure_count,
            earlier_repair_report,
            reply,
        } => run_repair_step(st, scope, step, failure_count, earlier_repair_report, reply).await,
    };
    if let Some(work) = next_step {
        st.maintenance_work_waiting_behind_foreground_messages
            .push_back(MaintenanceWorkQueueEntry {
                first_queued_at,
                work,
            });
    }
    update_oldest_wait_start(st);
}

async fn run_repair_step(
    st: &mut GraphState,
    scope: RepairScope,
    step: RepairStep,
    failure_count: u32,
    earlier_repair_report: RepairReport,
    reply: Reply<TransitionReport>,
) -> Option<QueuedMaintenanceWork> {
    let evaluation = scope.evaluation();
    let (current, earlier, repaired) = (&step, &earlier_repair_report, &scope);
    let result = transact(
        &st.ctx,
        GraphWriterTransactionLimits::for_maintenance_unit("repair_build_graph_chunk"),
        move |scoped| async move {
            #[cfg(test)]
            if REPAIR_STEP_FAIL_COUNT.replace(REPAIR_STEP_FAIL_COUNT.get().saturating_sub(1)) > 0 {
                anyhow::bail!("injected repair step failure");
            }
            let mut report = earlier.clone();
            let next = next_repair_step(&scoped, repaired, current.clone(), &mut report).await?;
            match (&next, repaired) {
                (Some(_), _) => {}
                (None, RepairScope::RepairAfterContinuation { exec_job, .. }) => {
                    continuation::continuation_ended(&scoped, *exec_job, ContinuationOutcome::Done)
                        .await?;
                }
                (None, _) => {
                    transition::settle_evaluation_after_repair(&scoped, evaluation).await?;
                }
            }
            Ok((next, report))
        },
    )
    .await;
    st.record(&result.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));
    match result {
        Ok((Some(next), report)) => Some(QueuedMaintenanceWork::RepairBuildGraphChunk {
            scope,
            step: next,
            failure_count,
            earlier_repair_report: report,
            reply,
        }),
        Ok((None, report)) => {
            log_repair_progress(&scope, &report);
            let _ = reply.send(Ok(TransitionReport::default()));
            None
        }
        Err(e) if failure_count < MAX_REPAIR_STEP_RETRIES => {
            warn!(
                %evaluation,
                error = format!("{e:#}"),
                "A repair step failed after the evaluation stream ended. The graph writer put that step back at the end of the queue."
            );
            Some(QueuedMaintenanceWork::RepairBuildGraphChunk {
                scope,
                step,
                failure_count: failure_count + 1,
                earlier_repair_report,
                reply,
            })
        }
        Err(e) if matches!(scope, RepairScope::RepairAfterContinuation { .. }) => {
            warn!(
                %evaluation,
                error = format!("{e:#}"),
                "Failed to save the result of the evaluation requested with continue.json. A later check tries again."
            );
            let _ = reply.send(Err(e));
            None
        }
        Err(e) => {
            warn!(
                %evaluation,
                error = format!("{e:#}"),
                "The repair step failed too many times after the evaluation stream ended. The graph writer can run the whole repair in one transaction instead."
            );
            let retry_in_one_transaction = match scope {
                RepairScope::RestartRequested {
                    evaluation,
                    requested,
                } => Transition::BuildRequestDerivationsSaved {
                    evaluation,
                    requested,
                },
                scope => Transition::EvalStreamCompleted {
                    evaluation: scope.evaluation(),
                },
            };
            let _ = reply.send(
                apply_transition(&st.ctx, st.health.as_deref(), retry_in_one_transaction).await,
            );
            None
        }
    }
}

async fn requeue(st: &mut GraphState, scope: RequeueScope) -> anyhow::Result<u64> {
    let scope = &scope;
    let result = transact(
        &st.ctx,
        GraphWriterTransactionLimits::for_maintenance_unit("requeue"),
        move |scoped| async move { requeue::apply(&scoped, *scope).await },
    )
    .await;
    st.record(&result.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));
    result
}

async fn demote(st: &mut GraphState, demotion: Demotion) -> anyhow::Result<DemoteReport> {
    let object_present =
        demote::check_nar_object_exists_in_object_storage(&st.ctx, &demotion).await;
    let demotion = &demotion;
    let result = transact(
        &st.ctx,
        GraphWriterTransactionLimits::for_maintenance_unit("demote"),
        move |scoped| async move { demote::apply(&scoped, demotion.clone(), object_present).await },
    )
    .await;
    st.record(&result.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));
    Ok(demote::delete_nar_object_from_object_storage_after_demotion_commit(&st.ctx, result?).await)
}

async fn collect_garbage(st: &mut GraphState, request: GcRequest) -> anyhow::Result<GcReport> {
    let request = &request;
    let result = transact(
        &st.ctx,
        GraphWriterTransactionLimits::for_maintenance_unit("gc"),
        move |scoped| async move { gc::apply(&scoped, request.clone()).await },
    )
    .await;
    st.record(&result.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));
    if let Ok(report) = &result {
        gc::delete_gc_removed_and_orphan_nar_objects(&st.ctx, report).await;
    }
    result
}

fn graph_writer_transaction_limits_for_transition_message(
    transition: &Transition,
) -> GraphWriterTransactionLimits {
    match transition {
        Transition::RunConsistencyCheckStep { step, .. } => {
            GraphWriterTransactionLimits::for_consistency_check_step(*step)
        }
        Transition::DemoteCompletedBuildsMissingNeededStoredOutputCopies => {
            GraphWriterTransactionLimits::for_consistency_check_message_kind(
                DEMOTE_COMPLETED_BUILDS_MISSING_NEEDED_STORED_OUTPUT_COPIES_STEP_NAME,
            )
        }
        Transition::SignStoredInputsIntoReadWriteBinaryCache { .. } => {
            GRAPH_WRITER_SIGNED_DEPENDENCY_OUTPUT_ROW_INSERT_TRANSACTION_LIMITS
        }
        _ => GraphWriterTransactionLimits::for_message_kind("transition"),
    }
}

pub(crate) fn ask_probe(
    ctx: &DbContext,
    result: anyhow::Result<Vec<DerivationId>>,
) -> anyhow::Result<()> {
    result.map(|gained| ctx.memory.probe_requests.send(gained))
}

pub(crate) async fn apply_upstream_cache_hits(
    ctx: &DbContext,
    health: Option<&SupervisorHealth>,
    hits: &HashMap<String, UpstreamHit>,
) -> anyhow::Result<()> {
    let limits = GraphWriterTransactionLimits {
        transaction_wall_clock_time_limit: Duration::from_secs(30),
        ..GraphWriterTransactionLimits::for_message_kind("upstream_hits")
    };
    let result = transact(ctx, limits, move |scoped| async move {
        record::apply_upstream_hits(&scoped, hits).await
    })
    .await;
    record_graph_health(health, &result);
    ask_probe(ctx, result)
}

fn move_lost_builds_to_recheck(st: &GraphState) -> Result<(), ActorProcessingErr> {
    let unneeded = st.ctx.memory.builds_to_recheck.take_committed();
    if unneeded.is_empty() {
        return Ok(());
    }
    send_pending_work(st, RecordWriteJob::RecheckNeed(unneeded))
}

fn send_unblock_more_parents_if_not_queued(
    graph_writer: &ActorRef<GraphMsg>,
    queued: &AtomicBool,
) -> Result<(), ActorProcessingErr> {
    if queued.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    graph_writer
        .send_message(GraphMsg::UnblockMoreParents)
        .map_err(|error| {
            queued.store(false, Ordering::SeqCst);
            error.into()
        })
}

async fn forward_unblock_requests(
    parents_still_blocked: TransactionBlockedParents,
    graph_writer: ActorRef<GraphMsg>,
    queued: Arc<AtomicBool>,
) {
    loop {
        parents_still_blocked.wait_for_unblock_needed().await;
        if send_unblock_more_parents_if_not_queued(&graph_writer, &queued).is_err() {
            return;
        }
    }
}

async fn unblock_blocked_parents(st: &GraphState) -> anyhow::Result<bool> {
    let dependencies =
        gradient_db::graph::can_start::find_unblock_dependency_ids(&st.ctx.worker_db).await?;
    if dependencies.is_empty() {
        return Ok(false);
    }
    let limits = GraphWriterTransactionLimits::for_message_kind("unblock_parents");
    let dependencies = &dependencies;
    let result = transact(&st.ctx, limits, move |scoped| async move {
        let unblocked =
            gradient_db::graph::can_start::unblock_parent_builds(&scoped.worker_db, dependencies)
                .await?;
        gradient_db::status::emit_transition_effects(&scoped, &unblocked.changes).await?;
        Ok(())
    })
    .await;
    st.record(&result);
    result.map(|()| true)
}

pub(crate) async fn compute_builds_needed_again(
    ctx: &DbContext,
    health: Option<&SupervisorHealth>,
    mut unneeded: Vec<DerivationId>,
) -> Vec<DerivationId> {
    let builds_after_limit = unneeded.split_off(unneeded.len().min(MAX_BUILDS_PER_RECHECK));
    let limits = GraphWriterTransactionLimits::for_message_kind("need_recheck");
    let unneeded = &unneeded;
    let result = transact(ctx, limits, move |scoped| async move {
        let settled = gradient_db::graph::can_start::gain_and_update_and_settle_need(
            &scoped.worker_db,
            unneeded,
            &[],
        )
        .await?;
        gradient_db::status::emit_transition_effects(&scoped, &settled.changes).await?;
        Ok(())
    })
    .await;
    record_graph_health(health, &result);
    if let Err(e) = result {
        warn!(
            builds = unneeded.len(),
            error = format!("{e:#}"),
            "The transaction that checks again if builds are needed failed. A build that is needed by a new parent can stay without need until the next consistency check."
        );
    }
    builds_after_limit
}

pub(crate) async fn record_cached_nar_added(
    ctx: &DbContext,
    health: Option<&SupervisorHealth>,
    added: &CachedNarAddedToStore,
) -> anyhow::Result<Option<String>> {
    let limits = GraphWriterTransactionLimits::for_message_kind("nar_added_to_store");
    let result = transact(ctx, limits, move |scoped| async move {
        nar::apply_cached_nar_added_to_store(&scoped, added).await
    })
    .await;
    record_graph_health(health, &result);
    if let Ok(Some(staged_key)) = &result {
        nar::delete_staged_nar_file(ctx, staged_key).await;
    }
    result
}

fn send_pending_work(st: &GraphState, job: RecordWriteJob) -> Result<(), ActorProcessingErr> {
    st.pending_work
        .add_queued_message(&job_store_path_hashes(&job));
    st.evaluation_record_writer
        .send_message(RecordWriterMsg::Enqueue(Box::new(job)))?;
    Ok(())
}

async fn queue_flush(
    myself: &ActorRef<GraphMsg>,
    st: &mut GraphState,
) -> Result<(), ActorProcessingErr> {
    let over_budget = st.nars.len() >= NAR_COMMIT_BUDGET
        || st.build_outputs.len() >= NAR_COMMIT_BUDGET
        || st.build_completions.len() >= NAR_COMMIT_BUDGET;
    if over_budget {
        flush(myself, st).await
    } else {
        send_flush_unless_pending(myself, st);
        Ok(())
    }
}

fn send_flush_unless_pending(myself: &ActorRef<GraphMsg>, st: &mut GraphState) {
    if !st.flush_pending {
        st.flush_pending = true;
        let _ = myself.send_message(GraphMsg::Flush);
    }
}

#[tracing::instrument(level = "debug", skip_all, fields(nars = st.nars.len()))]
async fn flush(myself: &ActorRef<GraphMsg>, st: &mut GraphState) -> Result<(), ActorProcessingErr> {
    let build_contexts = TransactionBuildWork {
        build_starts: std::mem::take(&mut st.build_starts),
        ..TransactionBuildWork::default()
    };
    write_queued_build_work_in_one_transaction_and_reply(
        &st.ctx,
        st.health.as_deref(),
        build_contexts,
        Vec::new(),
    )
    .await;
    let build_output_reports = std::mem::take(&mut st.build_outputs);
    let commits = split_pending_record_commits(st)?;
    let job_completed_reports = std::mem::take(&mut st.build_completions);
    if !build_output_reports.is_empty() {
        write_queued_build_reports_and_check_completion(st, build_output_reports).await;
    }
    if !commits.is_empty() {
        let deferred = commit_queued_nar_uploads(&st.ctx, st.health.as_deref(), commits).await;
        if !deferred.is_empty() {
            st.nars.splice(0..0, deferred);
            send_flush_unless_pending(myself, st);
        }
    }
    if !job_completed_reports.is_empty() {
        commit_queued_job_completed_reports(st, job_completed_reports).await;
    }
    save_queued_finished_builds(st).await;
    Ok(())
}

async fn save_queued_finished_builds(st: &mut GraphState) {
    let queued = std::mem::take(&mut st.finished_builds);
    if queued.is_empty() {
        return;
    }

    let (batches, replies): (Vec<_>, Vec<_>) = queued
        .into_iter()
        .map(|(builds, reply)| {
            let count = builds.len();
            (builds, (count, reply))
        })
        .unzip();
    let builds: Vec<FinishedBuildSave> = batches.into_iter().flatten().collect();
    let mut results =
        finished_builds::save_build_batch(&st.ctx, st.health.as_deref(), &st.pending_work, &builds)
            .await
            .into_iter();
    for (count, reply) in replies {
        let _ = reply.send(Ok(results.by_ref().take(count).collect()));
    }
}

fn split_pending_record_commits(
    st: &mut GraphState,
) -> Result<Vec<(NarCommit, Reply<NarCommitted>)>, ActorProcessingErr> {
    let mut writable = Vec::new();
    for (commit, reply) in std::mem::take(&mut st.nars) {
        if store_path_hash(&commit.store_path).is_some_and(|hash| st.pending_work.has_hash(&hash)) {
            send_pending_work(st, RecordWriteJob::NarCommit(commit, reply))?;
        } else {
            writable.push((commit, reply));
        }
    }
    Ok(writable)
}

pub(crate) fn store_path_hash(path: &str) -> Option<String> {
    StorePath::parse_stored(path)
        .ok()
        .map(|path| path.hash().to_owned())
}

pub(crate) struct QueuedClaim {
    pub(crate) worker_id: String,
    pub(crate) connection: WorkerConnectionId,
    pub(crate) claims: Vec<BuildClaim>,
}

#[derive(Default)]
pub(crate) struct TransactionBuildWork {
    pub(crate) build_starts: Vec<BuildStart>,
    pub(crate) shared_build_ids: Vec<DerivationBuildId>,
    pub(crate) derivation_closure_sizes: Vec<(DerivationId, i64)>,
    pub(crate) claims: Vec<QueuedClaim>,
}

struct TransactionStepResults {
    build_contexts: anyhow::Result<()>,
    ready_stamps: anyhow::Result<()>,
    claims: Vec<anyhow::Result<BatchClaimResult>>,
}

impl TransactionBuildWork {
    fn has_ready_stamps_or_closure_sizes(&self) -> bool {
        !self.shared_build_ids.is_empty() || !self.derivation_closure_sizes.is_empty()
    }

    fn flush_step_queue_flags(&self) -> [(&'static str, bool); 3] {
        [
            ("build_context", !self.build_starts.is_empty()),
            (
                "ready_stamp_write",
                self.has_ready_stamps_or_closure_sizes(),
            ),
            ("claim_build_batch", !self.claims.is_empty()),
        ]
    }

    async fn run_flush_steps(
        &self,
        scoped: &DbContext,
        flush_step_durations: &Mutex<Vec<(&'static str, Duration)>>,
    ) -> anyhow::Result<TransactionStepResults> {
        let build_contexts = run_flush_step_in_savepoint(
            scoped,
            "build_context",
            flush_step_durations,
            !self.build_starts.is_empty(),
            |inner| async move { flush_queued_build_contexts(&inner, &self.build_starts).await },
        )
        .await?;
        let ready_stamps = run_flush_step_in_savepoint(
            scoped,
            "ready_stamp_write",
            flush_step_durations,
            self.has_ready_stamps_or_closure_sizes(),
            |inner| async move {
                transition::ready(
                    &inner,
                    &self.shared_build_ids,
                    &self.derivation_closure_sizes,
                )
                .await
            },
        )
        .await?;
        let claims = run_flush_step_in_savepoint(
            scoped,
            "claim_build_batch",
            flush_step_durations,
            !self.claims.is_empty(),
            |inner| async move { claim_worker_build_batches(&inner, &self.claims).await },
        )
        .await?
        .unwrap_or_else(|e| self.claims.iter().map(|_| Err(anyhow!("{e:#}"))).collect());

        Ok(TransactionStepResults {
            build_contexts,
            ready_stamps,
            claims,
        })
    }
}

pub(crate) async fn write_queued_build_work_in_one_transaction_and_reply(
    ctx: &DbContext,
    health: Option<&SupervisorHealth>,
    work: TransactionBuildWork,
    claim_replies: Vec<Reply<BatchClaimResult>>,
) {
    let step_has_work = work.flush_step_queue_flags();
    let Some(outcome) = run_flush_with_savepoint_retry(ctx, health, &work, &step_has_work).await
    else {
        return;
    };
    let results = match outcome {
        Ok(results) => results,
        Err(e) => {
            if !work.build_starts.is_empty() {
                warn_build_context_save_failure(&e);
            }
            if work.has_ready_stamps_or_closure_sizes() {
                warn_ready_times_not_saved(&e, work.shared_build_ids.len());
            }
            send_error_to_replies(claim_replies, &e);
            return;
        }
    };

    for (reply, result) in claim_replies.into_iter().zip(results.claims) {
        let _ = reply.send(result);
    }
    if let Err(e) = &results.build_contexts {
        warn_build_context_save_failure(e);
    }
    if let Err(e) = &results.ready_stamps {
        warn_ready_times_not_saved(e, work.shared_build_ids.len());
    }
}

async fn run_flush_with_savepoint_retry(
    ctx: &DbContext,
    health: Option<&SupervisorHealth>,
    work: &TransactionBuildWork,
    step_has_work: &[(&'static str, bool)],
) -> Option<anyhow::Result<TransactionStepResults>> {
    if step_has_work.iter().all(|(_, has_work)| !has_work) {
        return None;
    }

    let started = Instant::now();
    let limits = GraphWriterTransactionLimits::for_message_kind(CLAIM_TRANSACTION_KIND);
    let flush_step_durations = &Mutex::new(Vec::new());
    let outcome = run_transaction_with_savepoint_retry(ctx, limits, |scoped| async move {
        flush_step_durations
            .lock()
            .expect("the flush step durations")
            .clear();
        work.run_flush_steps(&scoped, flush_step_durations).await
    })
    .await;
    let flush_step_durations = std::mem::take(
        &mut *flush_step_durations
            .lock()
            .expect("the flush step durations"),
    );
    let mut steps_time = Duration::ZERO;
    for (step_kind, elapsed) in flush_step_durations {
        record_metric(
            metric::GRAPH_TRANSACTION_MS,
            step_kind,
            elapsed.as_secs_f64() * 1000.0,
        );
        steps_time += elapsed;
    }
    record_metric(
        metric::GRAPH_TRANSACTION_MS,
        CLAIM_TRANSACTION_KIND,
        started.elapsed().saturating_sub(steps_time).as_secs_f64() * 1000.0,
    );
    record_graph_health(
        health,
        &outcome.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")),
    );
    #[cfg(test)]
    if outcome.is_ok() {
        COMMITTED_MESSAGE_KINDS.with_borrow_mut(|kinds| {
            if let Some(kinds) = kinds {
                kinds.extend(
                    step_has_work
                        .iter()
                        .filter(|(_, has_work)| *has_work)
                        .map(|(kind, _)| *kind),
                );
            }
        });
    }
    Some(outcome)
}

async fn run_flush_step_in_savepoint<T, F, Fut>(
    scoped: &DbContext,
    step_kind: &'static str,
    flush_step_durations: &Mutex<Vec<(&'static str, Duration)>>,
    has_work: bool,
    work: F,
) -> anyhow::Result<anyhow::Result<T>>
where
    T: Default,
    F: FnOnce(DbContext) -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    if !has_work {
        return Ok(Ok(T::default()));
    }

    let started = Instant::now();
    let outcome = in_savepoint(scoped, step_kind, work).await;
    flush_step_durations
        .lock()
        .expect("the flush step durations")
        .push((step_kind, started.elapsed()));
    escalate_retryable(outcome)
}

async fn claim_worker_build_batches(
    scoped: &DbContext,
    queued: &[QueuedClaim],
) -> anyhow::Result<Vec<anyhow::Result<BatchClaimResult>>> {
    let workers: Vec<WorkerClaims> = queued
        .iter()
        .map(|claim| WorkerClaims {
            worker_id: &claim.worker_id,
            connection: claim.connection,
            claims: &claim.claims,
        })
        .collect();
    let workers_ref = &workers;
    let together = in_savepoint(
        scoped,
        "claim_build_batch_of_all_workers",
        |inner| async move { Ok(claim_builds_for_workers(&inner, workers_ref).await?) },
    )
    .await;
    match escalate_retryable(together)? {
        Ok(results) => return Ok(results.into_iter().map(Ok).collect()),
        Err(e) => {
            warn!(error = %e, workers = workers.len(), "The claims of several workers failed together. Each worker's claims now run on their own.")
        }
    }

    let mut results = Vec::with_capacity(workers.len());
    for worker in &workers {
        let one = in_savepoint(
            scoped,
            "claim_build_batch_of_one_worker",
            |inner| async move {
                let mut claimed =
                    claim_builds_for_workers(&inner, std::slice::from_ref(worker)).await?;
                claimed
                    .pop()
                    .context("A claim for one worker returns exactly one result.")
            },
        )
        .await;
        results.push(escalate_retryable(one)?);
    }
    Ok(results)
}

fn send_error_to_replies<T>(replies: Vec<Reply<T>>, e: &anyhow::Error) {
    for reply in replies {
        let _ = reply.send(Err(anyhow!("{e:#}")));
    }
}

fn warn_build_context_save_failure(e: &anyhow::Error) {
    warn!(
        error = format!("{e:#}"),
        "Failed to save the build context and substitute flag that workers sent with their Building updates. The build attempts keep the values from the claim."
    );
}

fn warn_ready_times_not_saved(e: &anyhow::Error, builds: usize) {
    warn!(
        error = format!("{e:#}"),
        builds,
        "The server cannot save the ready time of the admitted builds. The builds stay in the scheduler queue."
    );
}

gradient_db::sql! {
    FLUSH_QUEUED_BUILD_CONTEXTS = r#"
UPDATE build_attempt a
SET build_context = v.build_context, substitute = v.substitute
FROM unnest($1::uuid[], $2::jsonb[], $3::bool[]) AS v(dispatched_job, build_context, substitute)
WHERE a.dispatched_job = v.dispatched_job AND a.outcome = 0
"#,
        params = [NewUuids(64), Texts("{}", 64), Bools(false, 64)];
}

async fn flush_queued_build_contexts(
    scoped: &DbContext,
    build_starts: &[BuildStart],
) -> anyhow::Result<()> {
    let (dispatched_job_ids, (building_contexts, substitute_flags)): (
        Vec<uuid::Uuid>,
        (Vec<serde_json::Value>, Vec<bool>),
    ) = build_starts
        .iter()
        .map(|start| {
            (
                start.dispatched_job.into_inner(),
                (start.build_context.clone(), start.substitute),
            )
        })
        .unzip();
    scoped
        .worker_db
        .execute_raw(FLUSH_QUEUED_BUILD_CONTEXTS.bind([
            dispatched_job_ids.into(),
            building_contexts.into(),
            substitute_flags.into(),
        ]))
        .await?;
    Ok(())
}

async fn write_queued_build_reports_and_check_completion(
    st: &GraphState,
    queued: Vec<(QueuedBuildOutput, Reply<BuildOutputReportReply>)>,
) {
    let (reports, replies): (Vec<_>, Vec<_>) = queued.into_iter().unzip();
    let limits = GraphWriterTransactionLimits::for_message_kind("build_output");
    match write_report_batch(st, &reports, limits).await {
        Ok(report_replies) => {
            for (reply, report_reply) in replies.into_iter().zip(report_replies) {
                let _ = reply.send(Ok(report_reply));
            }
        }
        Err(e) => {
            write_reports_in_separate_transactions(&reports, replies, limits, &e, |one, limits| {
                write_report_batch(st, one, limits)
            })
            .await;
        }
    }
}

async fn write_reports_in_separate_transactions<'r, R, T, F, Fut>(
    reports: &'r [R],
    replies: Vec<Reply<T>>,
    batch_limits: GraphWriterTransactionLimits,
    batch_error: &anyhow::Error,
    write: F,
) where
    T: Default,
    F: Fn(&'r [R], GraphWriterTransactionLimits) -> Fut,
    Fut: Future<Output = anyhow::Result<Vec<T>>>,
{
    if reports.len() <= 1 || is_retryable_connection_failure(batch_error) {
        return send_error_to_replies(replies, batch_error);
    }

    warn!(
        reports = reports.len(),
        message_kind = batch_limits.message_kind,
        error = format!("{batch_error:#}"),
        "Saving the reports in one batch failed. The reports now each get their own transaction."
    );
    let limits = GraphWriterTransactionLimits {
        transaction_wall_clock_time_limit: FAILED_BATCH_SINGLE_REPORT_BUDGET,
        ..batch_limits
    };
    let started = Instant::now();
    for (report, reply) in reports.iter().zip(replies) {
        let written = if started.elapsed() < FAILED_BATCH_REPORT_BUDGET {
            write(std::slice::from_ref(report), limits).await
        } else {
            Err(anyhow!("{batch_error:#}"))
        };
        let _ = reply.send(written.map(|mut answers| answers.pop().unwrap_or_default()));
    }
}

async fn write_report_batch(
    st: &GraphState,
    reports: &[QueuedBuildOutput],
    limits: GraphWriterTransactionLimits,
) -> anyhow::Result<Vec<BuildOutputReportReply>> {
    let result = transact(&st.ctx, limits, move |scoped| async move {
        let (written_build_id_pairs, filled_path_hashes) =
            build_output::write_build_outputs(&scoped, reports).await?;
        if !filled_path_hashes.is_empty() {
            record_signatures(&scoped, &filled_path_hashes).await?;
        }
        let derivations: Vec<DerivationId> = written_build_id_pairs
            .iter()
            .map(|(_, derivation)| *derivation)
            .collect();
        let on_workers: Vec<DerivationId> = reports
            .iter()
            .flat_map(|report| report.other_derivations_on_worker.iter().copied())
            .collect();
        let parents =
            find_startable_parent_builds(&scoped.worker_db, &derivations, &on_workers).await?;
        let substitute_logs = complete_reported_builds(
            &scoped,
            &derivations,
            CompletionCheckBuildSet::BuildsWithReportedOutputs,
        )
        .await?;
        Ok(split_batch_result_into_replies(
            reports,
            &written_build_id_pairs,
            substitute_logs,
            parents,
        ))
    })
    .await;
    st.record(&result.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));
    result
}

fn split_batch_result_into_replies(
    reports: &[QueuedBuildOutput],
    written_build_id_pairs: &[(DerivationBuildId, DerivationId)],
    substitute_logs: Vec<SubstituteLog>,
    parents: Vec<ParentWithPendingInputs>,
) -> Vec<BuildOutputReportReply> {
    let derivation_id_by_build_id: HashMap<DerivationBuildId, DerivationId> =
        written_build_id_pairs.iter().copied().collect();
    let mut substitute_logs_by_build_id: HashMap<_, _> = substitute_logs
        .into_iter()
        .map(|log| (log.shared_build, log))
        .collect();

    reports
        .iter()
        .map(|report| BuildOutputReportReply {
            substitute_logs: substitute_logs_by_build_id
                .remove(&report.shared_build)
                .into_iter()
                .collect(),
            parent_builds_ready_to_assign: derivation_id_by_build_id
                .get(&report.shared_build)
                .into_iter()
                .flat_map(|derivation| {
                    parents
                        .iter()
                        .filter(|parent| parent.pending_inputs.contains(derivation))
                })
                .cloned()
                .collect(),
        })
        .collect()
}

async fn complete_reported_builds(
    scoped: &DbContext,
    derivations: &[DerivationId],
    set: CompletionCheckBuildSet,
) -> anyhow::Result<Vec<SubstituteLog>> {
    let txn = scoped.worker_db.as_transaction().context(
        "Build completion checks run only inside a transaction of the graph writer. The shared builds that these checks lock stay locked until commit.",
    )?;
    let done = complete_builds(scoped, txn, derivations, set).await?;
    Ok(done.substitute_logs)
}

gradient_db::sql! {
    COMMIT_QUEUED_JOB_COMPLETED_REPORTS_CLOSE_ROWS = concat!(r#"
UPDATE dispatched_job dj SET finished_at = v.received_at, outcome = 0
FROM unnest($1::uuid[], $2::timestamp[]) AS v(id, received_at)
WHERE dj.id = v.id AND dj.finished_at IS NULL AND "#, gradient_db::lock_dispatched_job_in_id_order!()),
        params = [NewUuids(64), Texts("2026-01-01 00:00:00", 64)];

    COMMIT_QUEUED_JOB_COMPLETED_REPORTS_STILL_BUILDING = r#"
SELECT id FROM derivation_build WHERE id = ANY($1::uuid[]) AND status = 2
"#,
        params = [SharedBuildIds(64)];

    OUTPUT_PATH_HASHES_PENDING_SIGNATURES_SQL = r#"
SELECT DISTINCT dout.hash
FROM derivation_build db
JOIN derivation_output dout     ON dout.derivation = db.derivation
JOIN cached_path cp             ON cp.hash = dout.hash
JOIN cached_path_signature cps  ON cps.cached_path = cp.id
WHERE db.id = ANY($1::uuid[])
  AND cps.reference_closure_established_at_cache_deletion_count IS NULL
"#,
        params = [SharedBuildIds(64)];
}

async fn commit_queued_job_completed_reports(
    st: &mut GraphState,
    queued: Vec<(BuildCompleted, Reply<Option<SubstituteLog>>)>,
) {
    let (reports, replies): (Vec<_>, Vec<_>) = queued.into_iter().unzip();
    let limits = GraphWriterTransactionLimits::for_message_kind("build_completed");
    let st = &*st;
    match write_build_completed_report_batch(st, &reports, limits).await {
        Ok(logs) => {
            for (reply, log) in replies.into_iter().zip(logs) {
                let _ = reply.send(Ok(log));
            }
        }
        Err(e) => {
            write_reports_in_separate_transactions(&reports, replies, limits, &e, |one, limits| {
                write_build_completed_report_batch(st, one, limits)
            })
            .await;
        }
    }
}

async fn write_build_completed_report_batch(
    st: &GraphState,
    reports: &[BuildCompleted],
    limits: GraphWriterTransactionLimits,
) -> anyhow::Result<Vec<Option<SubstituteLog>>> {
    let result = transact(&st.ctx, limits, move |scoped| async move {
        commit_job_completed_reports(&scoped, reports).await
    })
    .await;
    st.record(&result.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));
    let mut substitute_logs_by_build_id: HashMap<_, _> = result?
        .into_iter()
        .map(|log| (log.shared_build, log))
        .collect();
    Ok(reports
        .iter()
        .map(|report| substitute_logs_by_build_id.remove(&report.shared_build))
        .collect())
}

async fn commit_job_completed_reports(
    scoped: &DbContext,
    reports: &[BuildCompleted],
) -> anyhow::Result<Vec<SubstituteLog>> {
    close_completed_dispatched_jobs(scoped, reports).await?;
    let shared_builds: Vec<DerivationBuildId> =
        reports.iter().map(|report| report.shared_build).collect();
    sign_completed_outputs_again(scoped, &shared_builds).await?;
    complete_or_fail_shared_builds(scoped, &shared_builds).await
}

pub(crate) async fn close_completed_dispatched_jobs(
    scoped: &DbContext,
    reports: &[BuildCompleted],
) -> anyhow::Result<()> {
    let (dispatched_jobs, received_ats): (Vec<uuid::Uuid>, Vec<chrono::NaiveDateTime>) = reports
        .iter()
        .map(|report| (report.dispatched_job.into_inner(), report.received_at))
        .unzip();
    scoped
        .worker_db
        .execute_raw(
            COMMIT_QUEUED_JOB_COMPLETED_REPORTS_CLOSE_ROWS
                .bind([dispatched_jobs.into(), received_ats.into()]),
        )
        .await?;
    Ok(())
}

async fn sign_completed_outputs_again(
    scoped: &DbContext,
    shared_builds: &[DerivationBuildId],
) -> anyhow::Result<()> {
    let ids: Vec<uuid::Uuid> = shared_builds.iter().map(|b| b.into_inner()).collect();
    let hashes = scoped
        .worker_db
        .query_all_raw(OUTPUT_PATH_HASHES_PENDING_SIGNATURES_SQL.bind([ids.into()]))
        .await?
        .iter()
        .map(|row| row.try_get::<String>("", "hash"))
        .collect::<Result<Vec<_>, sea_orm::DbErr>>()?;
    if !hashes.is_empty() {
        record_signatures(scoped, &hashes).await?;
    }
    Ok(())
}

pub(crate) async fn complete_or_fail_shared_builds(
    scoped: &DbContext,
    shared_builds: &[DerivationBuildId],
) -> anyhow::Result<Vec<SubstituteLog>> {
    let shared_builds: Vec<uuid::Uuid> = shared_builds.iter().map(|b| b.into_inner()).collect();
    let derivations: Vec<DerivationId> = gradient_entity::derivation_build::Entity::find()
        .select_only()
        .column(gradient_entity::derivation_build::Column::Derivation)
        .filter(gradient_entity::derivation_build::Column::Id.is_in(shared_builds.clone()))
        .into_tuple()
        .all(&scoped.worker_db)
        .await?;
    let substitute_logs = complete_reported_builds(
        scoped,
        &derivations,
        CompletionCheckBuildSet::JobReportedCompletion,
    )
    .await?;

    let still_building = query_builds_still_building(
        scoped,
        shared_builds
            .into_iter()
            .map(DerivationBuildId::new)
            .collect(),
    )
    .await?;
    let missing =
        find_needed_output_paths_missing_from_store_by_build(&scoped.worker_db, &still_building)
            .await?;
    transition::fail_builds_with_missing_outputs(scoped, missing).await?;

    Ok(substitute_logs)
}

pub(crate) async fn query_builds_still_building(
    scoped: &DbContext,
    builds: Vec<DerivationBuildId>,
) -> Result<Vec<DerivationBuildId>, sea_orm::DbErr> {
    let builds: Vec<uuid::Uuid> = builds.into_iter().map(|build| build.into_inner()).collect();
    scoped
        .worker_db
        .query_all_raw(COMMIT_QUEUED_JOB_COMPLETED_REPORTS_STILL_BUILDING.bind([builds.into()]))
        .await?
        .iter()
        .map(|row| Ok(DerivationBuildId::new(row.try_get::<uuid::Uuid>("", "id")?)))
        .collect()
}

fn split_at_repeated_path(
    queued: &mut Vec<(NarCommit, Reply<NarCommitted>)>,
) -> Vec<(NarCommit, Reply<NarCommitted>)> {
    let mut paths = HashSet::new();
    let batch_len = queued
        .iter()
        .take_while(|(commit, _)| paths.insert(commit.store_path.as_str()))
        .count();
    queued.split_off(batch_len)
}

#[derive(Debug, thiserror::Error)]
#[error("The object storage did not confirm in time that all uploaded objects exist.")]
struct NarExistenceUnconfirmed;

type WrittenNarBatch = (Vec<anyhow::Result<NarCommitted>>, Vec<Vec<SubstituteLog>>);

async fn write_nar_batch(
    scoped: &DbContext,
    commits: &[NarCommit],
    upload_key_existence: &nar::UploadKeyExistence,
) -> anyhow::Result<WrittenNarBatch> {
    let mut committed = commit_nars(scoped, commits, upload_key_existence).await?;
    let substitute_logs = claim_landed_paths(scoped, commits, &mut committed).await?;
    Ok((committed, substitute_logs))
}

pub(crate) async fn commit_with_object_check<T, F, Fut>(
    ctx: &DbContext,
    limits: GraphWriterTransactionLimits,
    commits: &[NarCommit],
    write: F,
) -> anyhow::Result<T>
where
    F: Fn(DbContext, Arc<nar::UploadKeyExistence>) -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    // Demotion, garbage collection, and the orphan pass of shard repair only run inside the graph writer, and only when the record writer is idle. Only the writer for the commit of a store path can remove the unused uploads of that store path. So the objects found here stay in place until the commit can write their key to a row. Storage can answer while the transaction writes. The transaction can commit only after storage confirms every object.
    let storage_answer = &nar::find_object_keys_in_storage_at_batch_start(ctx, commits)
        .map(Arc::new)
        .shared();
    let all_uploads = &Arc::new(nar::UploadKeyExistence {
        existing_keys: nar::uploaded_nar_storage_keys(commits).collect(),
        ..Default::default()
    });
    let write = &write;
    let first_attempt =
        run_transaction_with_savepoint_retry(ctx, limits, move |scoped| async move {
            let written = write(scoped, Arc::clone(all_uploads)).await?;
            match tokio::time::timeout(MAX_UPLOAD_CONFIRM_WAIT, storage_answer.clone()).await {
                Ok(found) if found.existing_keys == all_uploads.existing_keys => Ok(written),
                _ => Err(NarExistenceUnconfirmed.into()),
            }
        });
    let (found, written) = futures::join!(storage_answer.clone(), first_attempt);
    match written {
        Err(e) if e.is::<NarExistenceUnconfirmed>() => {
            run_transaction_with_savepoint_retry(ctx, limits, |scoped| {
                write(scoped, Arc::clone(&found))
            })
            .await
        }
        written => written,
    }
}

pub(crate) async fn commit_queued_nar_uploads(
    ctx: &DbContext,
    health: Option<&SupervisorHealth>,
    mut queued: Vec<(NarCommit, Reply<NarCommitted>)>,
) -> Vec<(NarCommit, Reply<NarCommitted>)> {
    let repeated_path_commits = split_at_repeated_path(&mut queued);
    let (commits, commit_replies): (Vec<NarCommit>, Vec<Reply<NarCommitted>>) =
        queued.into_iter().unzip();
    let limits = GraphWriterTransactionLimits::for_message_kind("commit_nar");
    let uploads = &commits;
    let committed = commit_with_object_check(ctx, limits, uploads, |scoped, existing| async move {
        write_nar_batch(&scoped, uploads, &existing).await
    })
    .await;
    record_graph_health(health, &committed);

    match committed {
        Ok((committed, substitute_logs)) => {
            let mut landed: Vec<_> = commits.into_iter().zip(commit_replies).collect();
            let mut deferred = landed.split_off(committed.len());
            deferred.extend(repeated_path_commits);
            let saved = landed
                .iter()
                .zip(&committed)
                .filter_map(|((commit, _), outcome)| Some((commit, outcome.as_ref().ok()?)));
            remove_unreferenced_uploads(ctx, saved).await;
            for (((commit, reply), mut outcome), logs) in
                landed.into_iter().zip(committed).zip(substitute_logs)
            {
                if let Ok(done) = &mut outcome {
                    done.substitute_logs = logs;
                    nar::after_commit(ctx, done, &commit.store_path);
                }
                let _ = reply.send(outcome);
            }
            deferred
        }
        Err(e) => {
            send_error_to_replies(commit_replies, &e);
            repeated_path_commits
        }
    }
}

pub(crate) async fn remove_unreferenced_uploads(
    ctx: &DbContext,
    saved: impl Iterator<Item = (&NarCommit, &NarCommitted)>,
) {
    let mut unreferenced = Vec::new();
    for (commit, done) in saved {
        unreferenced.extend(
            nar::uploaded_object_key_if_unreferenced_and_same_content_kept(ctx, commit, done).await,
        );
    }
    nar::delete_unreferenced_objects(ctx, unreferenced).await;
}

pub fn derivation_save_failure_user_message(err: &anyhow::Error) -> String {
    let cause = match err.chain().find_map(|cause| {
        cause.downcast_ref::<GraphWriterTransactionWallClockTimeLimitExceededError>()
    }) {
        Some(exceeded) => format!(
            "database transaction ran longer than the {secs} second limit",
            secs = exceeded.transaction_wall_clock_time_limit.as_secs()
        ),
        None => "the database or storage rejected the write".to_owned(),
    };
    format!(
        "The server failed to save the batch of derivations. Evaluation can't continue: {cause}. Run the evaluation again. The server log records the details."
    )
}

fn escalate_retryable<T>(outcome: anyhow::Result<T>) -> anyhow::Result<anyhow::Result<T>> {
    match outcome {
        Err(e) if must_abort_transaction(&e) => Err(e),
        outcome => Ok(outcome),
    }
}

#[tracing::instrument(level = "debug", skip_all, fields(nars = commits.len()))]
async fn commit_nars(
    scoped: &DbContext,
    commits: &[NarCommit],
    upload_key_existence: &nar::UploadKeyExistence,
) -> anyhow::Result<Vec<anyhow::Result<NarCommitted>>> {
    if commits.is_empty() {
        return Ok(Vec::new());
    }
    match in_savepoint(scoped, "commit_nar", |inner| async move {
        nar::commit_batch(&inner, commits, upload_key_existence).await
    })
    .await
    {
        Ok(done) => return Ok(done.into_iter().map(Ok).collect()),
        Err(e) if must_abort_transaction(&e) => return Err(e),
        Err(e) => {
            warn!(error = %e, nars = commits.len(), "NAR batch failed; committing one by one")
        }
    }

    let started = Instant::now();
    let mut committed = Vec::with_capacity(commits.len());
    for commit in commits {
        if !committed.is_empty() && started.elapsed() >= NAR_FLUSH_TIME {
            break;
        }
        committed.push(escalate_retryable(
            commit_one(scoped, commit, upload_key_existence).await,
        )?);
    }
    Ok(committed)
}

pub(crate) async fn record_signatures(
    scoped: &DbContext,
    hashes: &[String],
) -> anyhow::Result<HashMap<String, Vec<CacheId>>> {
    let claimed = in_savepoint(scoped, "claim_landed_paths", |inner| async move {
        claims::claim_committed_paths(&inner, hashes).await
    })
    .await;
    match escalate_retryable(claimed)? {
        Ok(newly_signed) => Ok(newly_signed),
        Err(e) => {
            warn!(error = %e, paths = hashes.len(), "Signing of stored outputs failed. The signature backfill can sign them later.");
            request_unsigned_signature_backfill(&scoped.worker_db, hashes)
                .await
                .context("queue the signatures of stored outputs for later")?;
            Ok(HashMap::new())
        }
    }
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn claim_landed_paths(
    scoped: &DbContext,
    commits: &[NarCommit],
    committed: &mut [anyhow::Result<NarCommitted>],
) -> anyhow::Result<Vec<Vec<SubstituteLog>>> {
    let commit_store_path_hashes: Vec<Option<String>> = commits
        .iter()
        .zip(committed.iter())
        .map(|(commit, outcome)| {
            outcome.as_ref().ok()?;
            let path = StorePath::parse_stored(&commit.store_path).ok()?;
            Some(path.hash().to_owned())
        })
        .collect();
    let hashes: Vec<String> = commit_store_path_hashes.iter().flatten().cloned().collect();
    if hashes.is_empty() {
        return Ok(vec![Vec::new(); committed.len()]);
    }

    let hashes = &hashes;
    let newly_signed = record_signatures(scoped, hashes).await?;
    for (hash, outcome) in commit_store_path_hashes.iter().zip(committed) {
        if let (Some(hash), Ok(committed)) = (hash, outcome)
            && let Some(caches) = newly_signed.get(hash)
        {
            committed.signed.extend(caches);
        }
    }

    let touched = building_derivations_for_output_path_hashes(&scoped.worker_db, hashes).await?;
    let derivations: Vec<DerivationId> = touched
        .iter()
        .map(|(_, derivation)| *derivation)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let substitute_logs = complete_reported_builds(
        scoped,
        &derivations,
        CompletionCheckBuildSet::BuildsWithReportedOutputs,
    )
    .await?;
    queue_builds_for_stored_inputs(scoped, hashes).await?;
    Ok(substitute_logs_per_commit(
        &commit_store_path_hashes,
        &touched,
        substitute_logs,
    ))
}

fn substitute_logs_per_commit(
    commit_store_path_hashes: &[Option<String>],
    touched: &[(String, DerivationId)],
    substitute_logs: Vec<SubstituteLog>,
) -> Vec<Vec<SubstituteLog>> {
    let mut path_first_commit: HashMap<&str, usize> = HashMap::new();
    for (index, hash) in commit_store_path_hashes.iter().enumerate() {
        if let Some(hash) = hash {
            path_first_commit.entry(hash).or_insert(index);
        }
    }
    let mut first_commit_index_by_derivation: HashMap<DerivationId, usize> = HashMap::new();
    for (hash, derivation) in touched {
        if let Some(&index) = path_first_commit.get(hash.as_str()) {
            first_commit_index_by_derivation
                .entry(*derivation)
                .and_modify(|first| *first = (*first).min(index))
                .or_insert(index);
        }
    }
    let mut substitute_logs_by_commit = vec![Vec::new(); commit_store_path_hashes.len()];
    for log in substitute_logs {
        if let Some(&index) = first_commit_index_by_derivation.get(&log.derivation) {
            substitute_logs_by_commit[index].push(log);
        }
    }
    substitute_logs_by_commit
}

pub(crate) async fn queue_builds_for_stored_inputs(
    scoped: &DbContext,
    hashes: &[String],
) -> anyhow::Result<()> {
    let promoted_builds = in_savepoint(
        scoped,
        "queue_builds_for_stored_inputs",
        |inner| async move {
            #[cfg(test)]
            if QUEUE_BUILDS_STEP_FAIL_COUNT
                .replace(QUEUE_BUILDS_STEP_FAIL_COUNT.get().saturating_sub(1))
                > 0
            {
                anyhow::bail!("injected stored input queue failure");
            }
            let changes =
                gradient_db::graph::can_start::queue_builds_for_stored_sources(&inner, hashes)
                    .await?;
            gradient_db::status::emit_transition_effects(&inner, &changes).await?;
            Ok(())
        },
    )
    .await;
    if let Err(e) = escalate_retryable(promoted_builds)? {
        warn!(error = %e, paths = hashes.len(), "Builds that wait for these input sources stay Created until the next repair of the start gate");
    }

    Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn commit_one(
    scoped: &DbContext,
    commit: &NarCommit,
    upload_key_existence: &nar::UploadKeyExistence,
) -> anyhow::Result<NarCommitted> {
    in_savepoint(scoped, "commit_one_nar", |inner| async move {
        nar::commit(&inner, commit, upload_key_existence).await
    })
    .await
}

pub(crate) async fn in_savepoint<T, F, Fut>(
    scoped: &DbContext,
    step_kind: &'static str,
    work: F,
) -> anyhow::Result<T>
where
    F: FnOnce(DbContext) -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    if scoped.step_isolation == StepIsolation::OnTransaction {
        return work(scoped.clone()).await.map_err(|e| {
            if must_abort_transaction(&e) {
                e
            } else {
                e.context(FlushStepFailed { step_kind })
            }
        });
    }

    let memory_before_savepoint = scoped.memory.staged_memory_copy();
    let savepoint = match scoped.worker_db.as_transaction() {
        Some(transaction) => {
            record_metric(metric::GRAPH_SAVEPOINT_COUNT, step_kind, 1.0);
            transaction.begin().await
        }
        None => scoped.worker_db.begin().await,
    };
    let savepoint = Arc::new(savepoint.context("savepoint")?);
    let outcome = work(scoped.in_transaction(Arc::clone(&savepoint))).await;
    let savepoint =
        Arc::try_unwrap(savepoint).map_err(|_| anyhow!("a savepoint handle escaped its batch"))?;
    match outcome {
        Ok(report) => {
            savepoint.commit().await.context("release savepoint")?;
            Ok(report)
        }
        Err(e) => {
            let _ = savepoint.rollback().await;
            scoped.memory.restore_staged_memory(memory_before_savepoint);
            Err(e)
        }
    }
}

pub(crate) async fn run_transaction_with_savepoint_retry<T, F, Fut>(
    ctx: &DbContext,
    limits: GraphWriterTransactionLimits,
    work: F,
) -> anyhow::Result<T>
where
    F: Fn(DbContext) -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    let on_transaction = DbContext {
        step_isolation: StepIsolation::OnTransaction,
        ..ctx.clone()
    };
    match transact(&on_transaction, limits, &work).await {
        Err(e) if e.downcast_ref::<FlushStepFailed>().is_some() => {
            debug!(error = %e, message_kind = limits.message_kind, "A flush step failed without savepoints. Retry the transaction with a savepoint on each step.");
            let per_step_savepoint = DbContext {
                step_isolation: StepIsolation::PerStepSavepoint,
                ..ctx.clone()
            };
            transact(&per_step_savepoint, limits, work).await
        }
        outcome => outcome,
    }
}

/// The advisory shared build keys are making two graph writers wait on each other.
/// Postgres is breaking the rare resulting cycle by aborting one, and `work` is retried.
/// Board events and probe requests of a failed attempt are not recalled.
/// A retry is sending them again.
pub async fn transact<T, F, Fut>(
    ctx: &DbContext,
    limits: GraphWriterTransactionLimits,
    work: F,
) -> anyhow::Result<T>
where
    F: Fn(DbContext) -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    let mut attempt = 1;
    let mut connection_retry_delays = RETRY_DELAYS.into_iter();
    loop {
        let started = Instant::now();
        let error = match transact_once(ctx, limits, &work).await {
            Ok(value) => return Ok(value),
            Err(e) => e,
        };
        let delay = if limits.max_transaction_attempts <= 1 {
            None
        } else if is_retryable(&error) {
            attempt += 1;
            (attempt <= limits.max_transaction_attempts)
                .then(|| GRAPH_TX_RETRY_DELAY * (attempt - 1))
        } else if is_retryable_connection_failure(&error) && !error.is::<CommitOutcomeUnknown>() {
            connection_retry_delays.next()
        } else {
            None
        };
        let Some(delay) = delay else {
            return Err(error);
        };
        record_metric(metric::GRAPH_TRANSACTION_RETRIES, limits.message_kind, 1.0);
        warn!(
            message_kind = limits.message_kind,
            failed_attempt_duration_milliseconds = started.elapsed().as_millis(),
            retry_delay_milliseconds = delay.as_millis(),
            error = %error,
            "graph transaction retried"
        );
        tokio::time::sleep(delay).await;
    }
}

#[cfg(test)]
async fn wait_after_last_statement(message_kind: &'static str) {
    let release = WAIT_AFTER_LAST_STATEMENT.with_borrow_mut(|wait| {
        if wait.as_ref().is_some_and(|(kind, _)| *kind == message_kind) {
            wait.take().map(|(_, release)| release)
        } else {
            None
        }
    });
    if let Some(release) = release {
        release.notified().await;
    }
}

fn build_graph_writer_transaction_settings_sql(limits: GraphWriterTransactionLimits) -> String {
    format!(
        "SET LOCAL statement_timeout = {}; SET LOCAL lock_timeout = {}; \
         SET LOCAL application_name = 'gradient graph: {}'; \
         SET LOCAL plan_cache_mode = force_generic_plan",
        limits.transaction_wall_clock_time_limit.as_millis(),
        limits.effective_statement_lock_wait_timeout().as_millis(),
        limits.message_kind
    )
}

pub(crate) fn postgres_sqlstate_from_error_chain(err: &anyhow::Error) -> Option<String> {
    gradient_db::database_error_kind_text_and_sqlstate_for_warning_log(err).1
}

fn must_abort_transaction(err: &anyhow::Error) -> bool {
    is_retryable(err) || is_retryable_connection_failure(err) || err.is::<FlushStepFailed>()
}

pub(crate) fn graph_transaction_timed_out(err: &anyhow::Error) -> bool {
    err.is::<GraphWriterTransactionWallClockTimeLimitExceededError>()
        || postgres_sqlstate_from_error_chain(err).as_deref() == Some("57014")
}

fn is_retryable(err: &anyhow::Error) -> bool {
    postgres_sqlstate_from_error_chain(err)
        .is_some_and(|code| ["40P01", "40001", "25P02", "55P03"].contains(&code.as_str()))
}

#[tracing::instrument(level = "debug", skip_all, fields(message_kind = limits.message_kind))]
async fn transact_once<T, F, Fut>(
    ctx: &DbContext,
    limits: GraphWriterTransactionLimits,
    work: &F,
) -> anyhow::Result<T>
where
    F: Fn(DbContext) -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    let started = Instant::now();
    let outcome = write_graph_in_transaction_once(ctx, limits, work).await;
    record_metric(metric::GRAPH_TRANSACTION_ATTEMPTS, limits.message_kind, 1.0);
    let is_flush = limits.message_kind == CLAIM_TRANSACTION_KIND;
    let failed_without_savepoint = outcome
        .as_ref()
        .is_err_and(|e| e.downcast_ref::<FlushStepFailed>().is_some());
    if !is_flush && !failed_without_savepoint {
        record_metric(
            metric::GRAPH_TRANSACTION_MS,
            limits.message_kind,
            started.elapsed().as_secs_f64() * 1000.0,
        );
    }
    #[cfg(test)]
    if outcome.is_ok() && !is_flush {
        COMMITTED_MESSAGE_KINDS.with_borrow_mut(|kinds| {
            if let Some(kinds) = kinds {
                kinds.push(limits.message_kind);
            }
        });
    }
    if let Err(e) = &outcome {
        let sqlstate = postgres_sqlstate_from_error_chain(e);
        if sqlstate.as_deref() == Some("55P03") {
            STATS.record(metric::GRAPH_LOCK_TIMEOUTS, limits.message_kind, 1.0);
        }

        if matches!(sqlstate.as_deref(), Some("55P03" | "57014"))
            || e.is::<GraphWriterTransactionWallClockTimeLimitExceededError>()
        {
            log_sessions_with_transactions_older_than_lock_wait_timeout_after_graph_writer_failure(
                ctx, limits,
            )
            .await;
        }
    }

    outcome
}

async fn log_sessions_with_transactions_older_than_lock_wait_timeout_after_graph_writer_failure(
    ctx: &DbContext,
    limits: GraphWriterTransactionLimits,
) {
    let sessions = find_sessions_with_transaction_older_than(
        &ctx.worker_db.detached(),
        limits.effective_statement_lock_wait_timeout(),
    )
    .await;
    match sessions {
        Ok(sessions) => {
            for session in sessions {
                warn!(
                    message_kind = limits.message_kind,
                    pid = session.pid,
                    application_name = session.application_name.as_deref(),
                    current_transaction_age_milliseconds =
                        session.current_transaction_age_milliseconds,
                    state = session.state.as_deref(),
                    wait_event_type = session.wait_event_type.as_deref(),
                    query = session.query.as_deref(),
                    "another database session left a transaction open past the graph lock wait timeout"
                );
            }
        }
        Err(e) => debug!(error = %e, "failed to list database sessions with old transactions"),
    }
}

async fn write_graph_in_transaction_once<T, F, Fut>(
    ctx: &DbContext,
    limits: GraphWriterTransactionLimits,
    work: &F,
) -> anyhow::Result<T>
where
    F: Fn(DbContext) -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    let budget = limits.transaction_wall_clock_time_limit;
    let transaction_guard = ctx.memory.builds_to_recheck.start_transaction();
    let tx = Arc::new(ctx.worker_db.begin().await.context("begin")?);
    tx.execute_unprepared(
        &build_graph_writer_transaction_settings_sql(limits),
    )
    .await
    .context(
        "Set the statement timeout, the lock timeout, the application name and the plan cache mode.",
    )?;
    let scoped = ctx.in_transaction(Arc::clone(&tx));
    let startable_set = scoped.memory.startable_set.clone();
    let derivation_dependencies = scoped.memory.derivation_dependencies.clone();
    let probe_requests = scoped.memory.probe_requests.clone();
    let dependency_output_signing_requests =
        scoped.memory.dependency_output_publish_requests.clone();
    let parents_still_blocked = scoped.memory.parents_still_blocked.clone();
    let changed_graph_evaluations = scoped.memory.changed_graph_evaluations.clone();
    let (outcome, unneeded) = gradient_db::graph::can_start::run_and_track_lost_need(
        tokio::time::timeout(budget, work(scoped)),
    )
    .await;
    let tx =
        Arc::try_unwrap(tx).map_err(|_| anyhow!("a transaction handle escaped its message"))?;
    match outcome {
        Ok(Ok(value)) => {
            #[cfg(test)]
            wait_after_last_statement(limits.message_kind).await;
            let changed = changed_graph_evaluations.take();
            if let Err(e) =
                gradient_db::task_board::dep_counts::bump_graph_version(&tx, &changed).await
            {
                let _ = tx.rollback().await;
                return Err(anyhow::Error::new(e).context("transaction aborted before commit"));
            }
            let _commit_order = ctx.memory.commit_order_lock.lock().await;
            let named = match gradient_db::store_path_content_variant_trust::list_build_job_derivation_ids_created_in_current_transaction(&tx).await {
                Ok(named) => named,
                Err(e) => {
                    let _ = tx.rollback().await;
                    return Err(anyhow::Error::new(e).context("transaction aborted before commit"));
                }
            };
            dependency_output_signing_requests.request(
                &ctx.wake.run_signature_sweep_now,
                gradient_db::DependencyOutputSigningRequest {
                    parent_build_derivation_ids_to_check_for_dependency_outputs_to_sign: named
                        .into_iter()
                        .collect(),
                    ..Default::default()
                },
            );

            if let Err(e) = tx.commit().await {
                let error = anyhow::Error::new(e).context("commit");
                return Err(if is_retryable_connection_failure(&error) {
                    error.context(CommitOutcomeUnknown)
                } else {
                    error
                });
            }
            startable_set.publish();
            derivation_dependencies.publish();
            probe_requests.publish();
            dependency_output_signing_requests.publish(&ctx.wake.run_signature_sweep_now);
            ctx.memory
                .builds_to_recheck
                .publish(&transaction_guard, unneeded);
            parents_still_blocked.publish();
            Ok(value)
        }
        Ok(Err(e)) => {
            let _ = tx.rollback().await;
            Err(e)
        }
        Err(_) => {
            let _ = tx.rollback().await;
            info!(
                budget_secs = budget.as_secs(),
                "graph transaction rolled back past its budget"
            );
            Err(GraphWriterTransactionWallClockTimeLimitExceededError {
                transaction_wall_clock_time_limit: budget,
            }
            .into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Coded(&'static str);

    impl std::fmt::Display for Coded {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Coded {}

    impl sea_orm::sqlx::error::DatabaseError for Coded {
        fn message(&self) -> &str {
            self.0
        }

        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some(std::borrow::Cow::Borrowed(self.0))
        }

        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }

        fn kind(&self) -> sea_orm::sqlx::error::ErrorKind {
            sea_orm::sqlx::error::ErrorKind::Other
        }
    }

    fn coded(code: &'static str) -> anyhow::Error {
        anyhow::Error::new(sea_orm::DbErr::Exec(sea_orm::RuntimeErr::SqlxError(
            Arc::new(sea_orm::sqlx::Error::Database(Box::new(Coded(code)))),
        )))
    }

    #[test]
    fn a_deadlock_and_a_serialization_failure_retry_through_context() {
        for code in ["40P01", "40001", "25P02", "55P03"] {
            assert!(is_retryable(&coded(code).context("seed")), "{code}");
        }
    }

    #[test]
    fn lock_timeout_never_exceeds_transaction_time_budget() {
        let defaults = build_graph_writer_transaction_settings_sql(
            DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS,
        );
        let short = build_graph_writer_transaction_settings_sql(GraphWriterTransactionLimits {
            transaction_wall_clock_time_limit: Duration::from_millis(50),
            ..GraphWriterTransactionLimits::for_message_kind("record")
        });

        assert_eq!(
            defaults,
            "SET LOCAL statement_timeout = 120000; SET LOCAL lock_timeout = 10000; \
             SET LOCAL application_name = 'gradient graph: message'; \
             SET LOCAL plan_cache_mode = force_generic_plan"
        );
        assert_eq!(
            short,
            "SET LOCAL statement_timeout = 50; SET LOCAL lock_timeout = 49; \
             SET LOCAL application_name = 'gradient graph: record'; \
             SET LOCAL plan_cache_mode = force_generic_plan"
        );
    }

    #[test]
    fn anything_else_does_not_retry() {
        assert!(!is_retryable(&coded("23505")));
        assert!(!is_retryable(
            &GraphWriterTransactionWallClockTimeLimitExceededError {
                transaction_wall_clock_time_limit: GRAPH_TX_BUDGET
            }
            .into()
        ));
    }

    #[test]
    fn failed_save_after_transaction_time_budget_exceeded_shows_seconds_in_user_message() {
        let message = derivation_save_failure_user_message(
            &anyhow::Error::new(GraphWriterTransactionWallClockTimeLimitExceededError {
                transaction_wall_clock_time_limit: Duration::from_secs(120),
            })
            .context("upsert walked derivations"),
        );

        assert_eq!(
            message,
            "The server failed to save the batch of derivations. Evaluation can't continue: database transaction ran longer than the 120 second limit. Run the evaluation again. The server log records the details."
        );
    }

    #[test]
    fn save_failure_with_other_database_error_gives_general_cause_not_raw_database_error_text() {
        let message = derivation_save_failure_user_message(
            &coded("23505").context("upsert walked derivations"),
        );

        assert!(
            message.contains("the database or storage rejected the write")
                && !message.contains("23505")
                && !message.contains("upsert"),
            "{message}"
        );
    }

    #[test]
    fn a_consistency_check_message_uses_2_second_lock_wait_once() {
        let limits = graph_writer_transaction_limits_for_transition_message(
            &Transition::RunConsistencyCheckStep {
                step: BuildGraphConsistencyCheckStep::RecountWanted,
                progress: Default::default(),
            },
        );
        assert_eq!(
            (
                limits.message_kind,
                limits.statement_lock_wait_timeout,
                limits.max_transaction_attempts
            ),
            ("recount_wanted", Duration::from_secs(2), 1)
        );
    }

    #[test]
    fn signed_dependency_output_insert_message_uses_ten_second_statement_timeout_two_second_lock_wait_and_single_attempt()
     {
        let limits = graph_writer_transaction_limits_for_transition_message(
            &Transition::SignStoredInputsIntoReadWriteBinaryCache {
                signed_dependency_output_rows_to_insert: Vec::new(),
            },
        );
        assert_eq!(
            (
                build_graph_writer_transaction_settings_sql(limits),
                limits.max_transaction_attempts
            ),
            (
                "SET LOCAL statement_timeout = 10000; SET LOCAL lock_timeout = 2000; \
                 SET LOCAL application_name = 'gradient graph: insert_signed_dependency_output_rows'; \
                 SET LOCAL plan_cache_mode = force_generic_plan"
                    .to_owned(),
                1
            )
        );
    }

    #[test]
    fn a_batch_that_deadlocked_fails_the_flush_so_it_is_retried() {
        assert!(escalate_retryable::<()>(Err(coded("40P01").context("seed"))).is_err());
    }

    async fn wait_until_sessions_wait_for_locks(
        db: &gradient_fixtures::database::TestDatabase,
        sessions: usize,
    ) {
        for _ in 0..200 {
            let waiting = db
                .texts(
                    "SELECT count(*)::text FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock'",
                )
                .await;
            if waiting[0].parse::<usize>().unwrap() >= sessions {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{sessions} sessions never waited for a row lock");
    }

    #[tokio::test]
    async fn a_job_completed_close_and_a_timeline_close_over_the_same_rows_do_not_deadlock() {
        use gradient_db::scheduling::job_timeline::{QueuedJobTimeline, write_finished_timelines};
        use gradient_entity::build::BuildStatus;
        use gradient_entity::build_attempt::AttemptOutcome;
        use gradient_entity::dispatched_job::DispatchedJobOutcome;

        let paths: Vec<String> = (0..3)
            .map(|i| format!("/nix/store/{i:0>32}-deadlock-{i}.drv"))
            .collect();
        let mut fixture =
            gradient_fixtures::shape::shape().evaluation(gradient_types::EvaluationId::now_v7());
        for path in &paths {
            fixture = fixture
                .derivation(path)
                .build_status(BuildStatus::Building)
                .attempt(AttemptOutcome::Running, None)
                .open_assignment();
        }
        let db = fixture.into_database().await;
        let mut ids = Vec::new();
        for path in &paths {
            ids.push(db.open_assignment(path).await.expect("an open row").id);
        }
        let (first, held, last) = (ids[0], ids[1], ids[2]);
        let completed_at = chrono::NaiveDate::from_ymd_opt(2026, 12, 11)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        let timeline_at = completed_at + chrono::Duration::seconds(1);
        let conn = db.connection();
        // Postgres can scan dispatched_job first with only 3 rows and lock rows in table order.
        // The deadlock can stay hidden. Adding 2000 open rows can make Postgres join from the ID
        // list as in production. Postgres can then lock rows in list order.
        db.execute(&format!(
            "INSERT INTO dispatched_job SELECT (json_populate_record(d, json_build_object(\
             'id', uuidv7(), 'job_id', 'other-' || g))).* \
             FROM dispatched_job d, generate_series(1, 2000) g WHERE d.id = '{first}'; \
             ANALYZE dispatched_job"
        ))
        .await;

        let blocker = conn.begin().await.unwrap();
        blocker
            .execute_unprepared(&format!(
                "SELECT 1 FROM dispatched_job WHERE id = '{held}' FOR NO KEY UPDATE"
            ))
            .await
            .unwrap();

        let job_completed_close = async {
            let txn = conn.begin().await?;
            let closed = txn
                .execute_raw(COMMIT_QUEUED_JOB_COMPLETED_REPORTS_CLOSE_ROWS.bind([
                    vec![first.into_inner(), held.into_inner(), last.into_inner()].into(),
                    vec![completed_at; 3].into(),
                ]))
                .await?
                .rows_affected();
            txn.commit().await?;
            Ok::<_, sea_orm::DbErr>(closed)
        };
        let timeline = |id| QueuedJobTimeline {
            dispatched_job: id,
            outcome: DispatchedJobOutcome::Completed,
            received_at: timeline_at,
            worker_elapsed_ms: 1_000,
            phases: Vec::new(),
        };
        let timelines = [timeline(last), timeline(held), timeline(first)];
        let timeline_close = write_finished_timelines(&conn, &timelines);
        let release_held_row = async {
            wait_until_sessions_wait_for_locks(&db, 2).await;
            blocker.commit().await.unwrap();
        };

        let (by_job_completed, by_timeline, ()) =
            tokio::join!(job_completed_close, timeline_close, release_held_row);

        let by_job_completed = by_job_completed.expect("the job-completed close commits");
        let by_timeline = by_timeline.expect("the timeline close commits");
        assert!(matches!(by_job_completed, 0 | 3), "{by_job_completed}");
        assert_eq!(by_timeline.len(), 3);
        assert_eq!(
            db.texts(&format!(
                "SELECT count(*)::text FROM dispatched_job \
                 WHERE id IN ('{first}', '{held}', '{last}') \
                 AND finished_at = '{timeline_at}' AND worker_elapsed_ms = 1000"
            ))
            .await,
            ["3"]
        );
        db.finish().await;
    }

    #[test]
    fn a_batch_that_failed_for_its_content_fails_only_itself() {
        let outcome = escalate_retryable::<()>(Err(coded("23505"))).expect("stays the batch's own");
        assert!(outcome.is_err());
        assert!(
            escalate_retryable(Ok(RecordReport::default()))
                .unwrap()
                .is_ok()
        );
    }
}
