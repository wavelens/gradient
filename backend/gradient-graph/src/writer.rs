/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow};
use futures::FutureExt as _;
use futures::future::BoxFuture;
use gradient_db::DbContext;
use gradient_db::connection::find_sessions_with_transaction_older_than;
use gradient_db::graph::can_start::{ParentWithPendingInput, find_startable_parent_builds};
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
use gradient_entity::StorePath;
use gradient_types::ids::WorkerConnectionId;
use gradient_types::{DerivationBuildId, DerivationId, EvaluationId};
use gradient_util::supervision::SupervisorHealth;
use gradient_util::telemetry::{STATS, metric};
use ractor::{Actor, ActorProcessingErr, ActorRef, RpcReplyPort};
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QuerySelect, TransactionTrait,
};
use std::collections::{HashMap, HashSet, VecDeque};
use tracing::{debug, error, info, warn};

use crate::messages::{
    BatchClaimResult, BuildClaim, BuildCompleted, BuildOutputReportReply, BuildStart,
    CachedNarAddedToStore, ClusterClaim, DemoteReport, Demotion, GcReport, GcRequest, NarCommit,
    NarCommitted, QueuedBuildOutput, RecordBatch, RecordReport, RequeueScope, SubstituteLog,
    Transition, TransitionReport, UpstreamHit,
};
use crate::record;
use crate::{build_output, claims, demote, gc, nar, requeue, transition};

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
pub const RECORD_ROW_BUDGET: usize = 5000;
pub const NAR_COMMIT_BUDGET: usize = 128;
pub const NAR_FLUSH_TIME: Duration = Duration::from_millis(100);
pub const FLUSH_CLAIMS_TRANSACTION_KIND: &str = "first_flush";
pub const LAST_TRANSACTION_LABEL: &str = "last_flush";
pub(crate) const MAX_REPAIR_STEP_RETRIES: u32 = 3;
pub const HEALTH_NAME: &str = "graph";
pub const DEMOTE_COMPLETED_BUILDS_MISSING_NEEDED_STORED_OUTPUT_COPIES_STEP_NAME: &str =
    "demote_completed_builds_missing_needed_stored_output_copies";

type Reply<T> = RpcReplyPort<anyhow::Result<T>>;

#[cfg(test)]
thread_local! {
    pub(crate) static COMMITTED_MESSAGE_KINDS: std::cell::RefCell<Option<Vec<&'static str>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static REPAIR_STEP_FAIL_COUNT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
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
    ClaimBuildBatch {
        worker_id: String,
        connection: WorkerConnectionId,
        claims: Vec<BuildClaim>,
        reply: Reply<BatchClaimResult>,
    },
    ClaimClusterAttempt {
        claim: ClusterClaim,
        reply: Reply<bool>,
    },
    BuildStarted(BuildStart),
    MarkReadyBuilds {
        shared_builds: Vec<DerivationBuildId>,
        closure_sizes: Vec<(DerivationId, i64)>,
    },
    BuildOutput(QueuedBuildOutput, Reply<BuildOutputReportReply>),
    BuildCompleted(BuildCompleted, Reply<Option<SubstituteLog>>),
    Flush,
    CommitBuildClaims,
    RunNextMaintenanceUnit,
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
            Self::ClaimBuildBatch { .. } => "claim_build_batch",
            Self::ClaimClusterAttempt { .. } => "claim_cluster",
            Self::BuildStarted(..) => "build_started",
            Self::MarkReadyBuilds { .. } => "mark_ready_builds",
            Self::BuildOutput(..) => "build_output",
            Self::BuildCompleted(..) => "build_completed",
            Self::Flush => "flush",
            Self::CommitBuildClaims => "commit_build_claims",
            Self::RunNextMaintenanceUnit => "run_next_maintenance_unit",
        }
    }
}

pub struct GraphArgs {
    pub ctx: DbContext,
    pub health: Option<Arc<SupervisorHealth>>,
}

pub struct GraphState {
    ctx: DbContext,
    health: Option<Arc<SupervisorHealth>>,
    queued: Vec<(RecordBatch, Reply<RecordReport>)>,
    queued_rows: usize,
    queued_upstream_probe_answers: Vec<(Vec<DerivationId>, Reply<()>)>,
    nars: Vec<(NarCommit, Reply<NarCommitted>)>,
    build_starts: Vec<BuildStart>,
    queued_shared_build_ids: Vec<DerivationBuildId>,
    queued_derivation_closure_sizes: Vec<(DerivationId, i64)>,
    queued_claims: Vec<(QueuedClaim, Reply<BatchClaimResult>)>,
    build_outputs: Vec<(QueuedBuildOutput, Reply<BuildOutputReportReply>)>,
    build_completions: Vec<(BuildCompleted, Reply<Option<SubstituteLog>>)>,
    flush_pending: bool,
    self_message_queued: bool,
    maintenance_work_waiting_behind_foreground_messages: VecDeque<QueuedMaintenanceWork>,
    run_next_maintenance_unit_message_is_queued: bool,
}

enum QueuedMaintenanceWork {
    Transition(Box<Transition>, Reply<TransitionReport>),
    Requeue(RequeueScope, Reply<u64>),
    Demote(Demotion, Reply<DemoteReport>),
    Gc(GcRequest, Reply<GcReport>),
    RepairBuildGraphChunk {
        evaluation: EvaluationId,
        step: RepairStep,
        failure_count: u32,
        earlier_repair_report: RepairReport,
        reply: Reply<TransitionReport>,
    },
}

impl GraphState {
    fn record(&self, outcome: &anyhow::Result<()>) {
        let Some(health) = &self.health else {
            return;
        };
        health.with(HEALTH_NAME, |h| match outcome {
            Ok(()) => h.last_ok_at = Some(Instant::now()),
            Err(e) => {
                h.pass_errors += 1;
                h.last_error = Some(e.to_string());
            }
        });
    }
}

pub struct GraphWriter;

impl Actor for GraphWriter {
    type Msg = GraphMsg;
    type State = GraphState;
    type Arguments = GraphArgs;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(GraphState {
            ctx: args.ctx,
            health: args.health,
            queued: Vec::new(),
            queued_rows: 0,
            queued_upstream_probe_answers: Vec::new(),
            nars: Vec::new(),
            build_starts: Vec::new(),
            queued_shared_build_ids: Vec::new(),
            queued_derivation_closure_sizes: Vec::new(),
            queued_claims: Vec::new(),
            build_outputs: Vec::new(),
            build_completions: Vec::new(),
            flush_pending: false,
            self_message_queued: false,
            maintenance_work_waiting_behind_foreground_messages: VecDeque::new(),
            run_next_maintenance_unit_message_is_queued: false,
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
                flush(&myself, st).await;
                run_next_maintenance_work(st).await;
                send_maintenance_unit_self_message_if_maintenance_queued_and_self_message_not_queued(
                    &myself, st,
                );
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
                st.queued_rows += batch.derivations.len();
                st.queued.push((batch, reply));
                queue_flush(&myself, st).await;
            }
            GraphMsg::Flush => {
                st.flush_pending = false;
                flush(&myself, st).await;
            }
            GraphMsg::CommitBuildClaims => {
                st.self_message_queued = false;
                write_queued_build_work_in_one_transaction_and_reply(st).await;
            }
            GraphMsg::UpstreamHits(hits, reply) => {
                flush(&myself, st).await;
                let hits = &hits;
                let limits = GraphWriterTransactionLimits::for_message_kind("upstream_hits");
                let result = transact(&st.ctx, limits, move |scoped| async move {
                    record::apply_upstream_hits(&scoped, hits).await
                })
                .await;
                st.record(&result.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));
                let _ = reply.send(ask_probe(st, result));
            }
            GraphMsg::UpstreamProbed(shared_builds, reply) => {
                st.queued_upstream_probe_answers
                    .push((shared_builds, reply));
                queue_flush(&myself, st).await;
            }
            GraphMsg::CommitNar(commit, reply) => {
                st.nars.push((commit, reply));
                queue_flush(&myself, st).await;
            }
            GraphMsg::BuildStarted(start) => {
                st.build_starts.push(start);
                queue_flush(&myself, st).await;
            }
            GraphMsg::MarkReadyBuilds {
                shared_builds,
                closure_sizes,
            } => {
                st.queued_shared_build_ids.extend(shared_builds);
                st.queued_derivation_closure_sizes.extend(closure_sizes);
                queue_flush(&myself, st).await;
            }
            GraphMsg::BuildOutput(report, reply) => {
                st.build_outputs.push((report, reply));
                queue_flush(&myself, st).await;
            }
            GraphMsg::BuildCompleted(completed, reply) => {
                st.build_completions.push((completed, reply));
                queue_flush(&myself, st).await;
            }
            GraphMsg::CachedNarAddedToStore(added, reply) => {
                flush(&myself, st).await;
                let added = &added;
                let limits = GraphWriterTransactionLimits::for_message_kind("nar_added_to_store");
                let result = transact(&st.ctx, limits, move |scoped| async move {
                    nar::apply_cached_nar_added_to_store(&scoped, added).await
                })
                .await;
                st.record(&result.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));
                if let Ok(Some(staged_key)) = &result {
                    nar::delete_staged_nar_file(&st.ctx, staged_key).await;
                }
                let _ = reply.send(result);
            }
            GraphMsg::Transition(Transition::EvalStreamCompleted { evaluation }, reply) => {
                queue_maintenance_work(
                    &myself,
                    st,
                    QueuedMaintenanceWork::RepairBuildGraphChunk {
                        evaluation,
                        step: RepairStep::RequeueFailedClosureBuilds,
                        failure_count: 0,
                        earlier_repair_report: RepairReport::default(),
                        reply,
                    },
                );
            }
            GraphMsg::Transition(t, reply) => {
                flush(&myself, st).await;
                let _ = reply.send(apply_transition(st, t).await);
            }
            GraphMsg::ClaimBuildBatch {
                worker_id,
                connection,
                claims,
                reply,
            } => {
                let claim = QueuedClaim {
                    worker_id,
                    connection,
                    claims,
                };
                st.queued_claims.push((claim, reply));
                queue_claims(&myself, st).await;
            }
            GraphMsg::ClaimClusterAttempt { claim, reply } => {
                flush(&myself, st).await;
                let claim = &claim;
                let limits = GraphWriterTransactionLimits::for_message_kind("claim_cluster");
                let result = transact(&st.ctx, limits, move |scoped| async move {
                    Ok(claim_cluster(&scoped, claim).await?)
                })
                .await;
                st.record(&result.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));
                let _ = reply.send(result);
            }
        }

        Ok(())
    }
    .boxed()
}

fn queue_maintenance_work(
    myself: &ActorRef<GraphMsg>,
    st: &mut GraphState,
    work: QueuedMaintenanceWork,
) {
    st.maintenance_work_waiting_behind_foreground_messages
        .push_back(work);
    send_maintenance_unit_self_message_if_maintenance_queued_and_self_message_not_queued(
        myself, st,
    );
}

fn send_maintenance_unit_self_message_if_maintenance_queued_and_self_message_not_queued(
    myself: &ActorRef<GraphMsg>,
    st: &mut GraphState,
) {
    if !st
        .maintenance_work_waiting_behind_foreground_messages
        .is_empty()
        && !st.run_next_maintenance_unit_message_is_queued
    {
        st.run_next_maintenance_unit_message_is_queued = myself
            .send_message(GraphMsg::RunNextMaintenanceUnit)
            .is_ok();
    }
}

async fn apply_transition(st: &mut GraphState, t: Transition) -> anyhow::Result<TransitionReport> {
    let limits = graph_writer_transaction_limits_for_transition_message(&t);
    let t = &t;
    let result = transact(&st.ctx, limits, move |scoped| async move {
        transition::apply(&scoped, t.clone()).await
    })
    .await;
    st.record(&result.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));
    result
}

async fn run_next_maintenance_work(st: &mut GraphState) {
    let Some(work) = st
        .maintenance_work_waiting_behind_foreground_messages
        .pop_front()
    else {
        return;
    };
    match work {
        QueuedMaintenanceWork::Transition(t, reply) => {
            let _ = reply.send(apply_transition(st, *t).await);
        }
        QueuedMaintenanceWork::Requeue(scope, reply) => {
            let _ = reply.send(requeue(st, scope).await);
        }
        QueuedMaintenanceWork::Demote(demotion, reply) => {
            let _ = reply.send(demote(st, demotion).await);
        }
        QueuedMaintenanceWork::Gc(request, reply) => {
            let _ = reply.send(collect_garbage(st, request).await);
        }
        QueuedMaintenanceWork::RepairBuildGraphChunk {
            evaluation,
            step,
            failure_count,
            earlier_repair_report,
            reply,
        } => {
            run_repair_step(
                st,
                evaluation,
                step,
                failure_count,
                earlier_repair_report,
                reply,
            )
            .await;
        }
    }
}

async fn run_repair_step(
    st: &mut GraphState,
    evaluation: EvaluationId,
    step: RepairStep,
    failure_count: u32,
    earlier_repair_report: RepairReport,
    reply: Reply<TransitionReport>,
) {
    let (current, earlier) = (&step, &earlier_repair_report);
    let result = transact(
        &st.ctx,
        GraphWriterTransactionLimits::for_maintenance_unit("repair_build_graph_chunk"),
        move |scoped| async move {
            #[cfg(test)]
            if REPAIR_STEP_FAIL_COUNT.replace(REPAIR_STEP_FAIL_COUNT.get().saturating_sub(1)) > 0 {
                anyhow::bail!("injected repair step failure");
            }
            let mut report = earlier.clone();
            let next = next_repair_step(
                &scoped,
                RepairScope::Eval(evaluation),
                current.clone(),
                &mut report,
            )
            .await?;
            if next.is_none() {
                transition::settle_evaluation_after_repair(&scoped, evaluation).await?;
            }
            Ok((next, report))
        },
    )
    .await;
    st.record(&result.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));
    match result {
        Ok((Some(next), report)) => st
            .maintenance_work_waiting_behind_foreground_messages
            .push_back(QueuedMaintenanceWork::RepairBuildGraphChunk {
                evaluation,
                step: next,
                failure_count,
                earlier_repair_report: report,
                reply,
            }),
        Ok((None, report)) => {
            log_repair_progress(RepairScope::Eval(evaluation), &report);
            let _ = reply.send(Ok(TransitionReport::default()));
        }
        Err(e) if failure_count < MAX_REPAIR_STEP_RETRIES => {
            warn!(
                %evaluation,
                error = format!("{e:#}"),
                "A repair step failed after the evaluation stream ended. The graph writer put that step back at the end of the queue."
            );
            st.maintenance_work_waiting_behind_foreground_messages
                .push_back(QueuedMaintenanceWork::RepairBuildGraphChunk {
                    evaluation,
                    step,
                    failure_count: failure_count + 1,
                    earlier_repair_report,
                    reply,
                });
        }
        Err(e) => {
            warn!(
                %evaluation,
                error = format!("{e:#}"),
                "The repair step failed too many times after the evaluation stream ended. The graph writer can run the whole repair in one transaction instead."
            );
            let _ = reply
                .send(apply_transition(st, Transition::EvalStreamCompleted { evaluation }).await);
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

fn ask_probe(st: &GraphState, result: anyhow::Result<Vec<DerivationId>>) -> anyhow::Result<()> {
    result.map(|gained| st.ctx.memory.probe_requests.send(gained))
}

async fn queue_flush(myself: &ActorRef<GraphMsg>, st: &mut GraphState) {
    if st.queued_rows >= RECORD_ROW_BUDGET
        || st.nars.len() >= NAR_COMMIT_BUDGET
        || st.build_outputs.len() >= NAR_COMMIT_BUDGET
        || st.build_completions.len() >= NAR_COMMIT_BUDGET
    {
        flush(myself, st).await;
    } else if !st.flush_pending {
        st.flush_pending = true;
        let _ = myself.send_message(GraphMsg::Flush);
    }
}

async fn queue_claims(myself: &ActorRef<GraphMsg>, st: &mut GraphState) {
    if st.queued_claims.len() >= NAR_COMMIT_BUDGET {
        write_queued_build_work_in_one_transaction_and_reply(st).await;
    } else if !st.self_message_queued {
        st.self_message_queued = true;
        let _ = myself.send_message(GraphMsg::CommitBuildClaims);
    }
}

#[tracing::instrument(level = "debug", skip_all, fields(batches = st.queued.len(), rows = st.queued_rows, nars = st.nars.len(), claims = st.queued_claims.len()))]
async fn flush(myself: &ActorRef<GraphMsg>, st: &mut GraphState) {
    write_queued_build_work_in_one_transaction_and_reply(st).await;
    let groups = merge_queued(std::mem::take(&mut st.queued));
    let probe_answers = std::mem::take(&mut st.queued_upstream_probe_answers);
    st.queued_rows = 0;
    for (group, replies) in groups {
        write_record_batch_group_in_own_transaction(myself, st, group, replies).await;
    }
    if !probe_answers.is_empty() {
        write_queued_probe_answers_in_one_transaction_and_reply(st, probe_answers).await;
    }
    write_queued_build_events(myself, st).await;
}

struct QueuedClaim {
    worker_id: String,
    connection: WorkerConnectionId,
    claims: Vec<BuildClaim>,
}

struct FirstFlushBuildWork {
    build_starts: Vec<BuildStart>,
    shared_build_ids: Vec<DerivationBuildId>,
    derivation_closure_sizes: Vec<(DerivationId, i64)>,
    claims: Vec<QueuedClaim>,
}

struct FirstFlushStepResults {
    build_contexts: anyhow::Result<()>,
    ready_stamps: anyhow::Result<()>,
    claims: Vec<anyhow::Result<BatchClaimResult>>,
}

struct FlushTransaction {
    build_outputs: Vec<QueuedBuildOutput>,
    nars: Vec<NarCommit>,
    build_completions: Vec<BuildCompleted>,
}

struct LastFlushReplyChannels {
    build_outputs: Vec<Reply<BuildOutputReportReply>>,
    nars: Vec<Reply<NarCommitted>>,
    build_completions: Vec<Reply<Option<SubstituteLog>>>,
}

type CommitOutcomesWithLogs = (Vec<anyhow::Result<NarCommitted>>, Vec<Vec<SubstituteLog>>);

struct LastFlushStepResults {
    build_outputs: anyhow::Result<Vec<BuildOutputReportReply>>,
    nars: anyhow::Result<CommitOutcomesWithLogs>,
    build_completions: anyhow::Result<Vec<SubstituteLog>>,
}

impl FirstFlushBuildWork {
    fn take_build_work(st: &mut GraphState) -> (Self, Vec<Reply<BatchClaimResult>>) {
        let (claims, claim_replies) = std::mem::take(&mut st.queued_claims).into_iter().unzip();
        let work = Self {
            build_starts: std::mem::take(&mut st.build_starts),
            shared_build_ids: std::mem::take(&mut st.queued_shared_build_ids),
            derivation_closure_sizes: std::mem::take(&mut st.queued_derivation_closure_sizes),
            claims,
        };
        (work, claim_replies)
    }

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
        flush_steps_time_ns: &AtomicU64,
    ) -> anyhow::Result<FirstFlushStepResults> {
        let build_contexts = run_flush_step_in_savepoint(
            scoped,
            "build_context",
            flush_steps_time_ns,
            !self.build_starts.is_empty(),
            |inner| async move { flush_queued_build_contexts(&inner, &self.build_starts).await },
        )
        .await?;
        let ready_stamps = run_flush_step_in_savepoint(
            scoped,
            "ready_stamp_write",
            flush_steps_time_ns,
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
            flush_steps_time_ns,
            !self.claims.is_empty(),
            |inner| async move { claim_worker_build_batches(&inner, &self.claims).await },
        )
        .await?
        .unwrap_or_else(|e| self.claims.iter().map(|_| Err(anyhow!("{e:#}"))).collect());

        Ok(FirstFlushStepResults {
            build_contexts,
            ready_stamps,
            claims,
        })
    }
}

impl FlushTransaction {
    fn take_build_work(st: &mut GraphState) -> (Self, LastFlushReplyChannels) {
        let (build_outputs, build_output_replies) =
            std::mem::take(&mut st.build_outputs).into_iter().unzip();
        let (nars, nar_replies) = std::mem::take(&mut st.nars).into_iter().unzip();
        let (build_completions, build_completion_replies) =
            std::mem::take(&mut st.build_completions)
                .into_iter()
                .unzip();
        let work = Self {
            build_outputs,
            nars,
            build_completions,
        };
        let replies = LastFlushReplyChannels {
            build_outputs: build_output_replies,
            nars: nar_replies,
            build_completions: build_completion_replies,
        };
        (work, replies)
    }

    fn flush_step_queue_flags(&self) -> [(&'static str, bool); 3] {
        [
            ("build_output", !self.build_outputs.is_empty()),
            ("commit_nar", !self.nars.is_empty()),
            ("build_completed", !self.build_completions.is_empty()),
        ]
    }

    async fn run_flush_steps(
        &self,
        scoped: &DbContext,
        existing_object_keys: &HashSet<String>,
        flush_steps_time_ns: &AtomicU64,
    ) -> anyhow::Result<LastFlushStepResults> {
        let build_outputs = run_flush_step_in_savepoint(
            scoped,
            "build_output",
            flush_steps_time_ns,
            !self.build_outputs.is_empty(),
            |inner| async move {
                write_queued_build_reports_and_check_completion(&inner, &self.build_outputs).await
            },
        )
        .await?;
        let nars = run_flush_step_in_savepoint(
            scoped,
            "commit_nar",
            flush_steps_time_ns,
            !self.nars.is_empty(),
            |inner| async move {
                let committed = commit_nars(&inner, &self.nars, existing_object_keys).await?;
                let substitute_logs = claim_landed_paths(&inner, &self.nars, &committed).await?;
                Ok((committed, substitute_logs))
            },
        )
        .await?;
        let build_completions =
            run_flush_step_in_savepoint(
                scoped,
                "build_completed",
                flush_steps_time_ns,
                !self.build_completions.is_empty(),
                |inner| async move {
                    commit_job_completed_reports(&inner, &self.build_completions).await
                },
            )
            .await?;

        Ok(LastFlushStepResults {
            build_outputs,
            nars,
            build_completions,
        })
    }
}

async fn write_queued_build_work_in_one_transaction_and_reply(st: &mut GraphState) {
    let (work, claim_replies) = FirstFlushBuildWork::take_build_work(st);
    let step_has_work = work.flush_step_queue_flags();
    let flush_steps_time_ns = &AtomicU64::new(0);
    let work_ref = &work;
    let Some(outcome) = run_flush_with_savepoints(
        st,
        FLUSH_CLAIMS_TRANSACTION_KIND,
        &step_has_work,
        flush_steps_time_ns,
        move |scoped| async move { work_ref.run_flush_steps(&scoped, flush_steps_time_ns).await },
    )
    .await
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

async fn write_queued_build_events(myself: &ActorRef<GraphMsg>, st: &mut GraphState) {
    let (work, replies) = FlushTransaction::take_build_work(st);
    let step_has_work = work.flush_step_queue_flags();
    // Demotion and garbage collection remove objects only inside this writer and so do the orphan pass of shard repair and deletion of unused uploads. So objects found here remain when commits write their keys into rows.
    let existing_object_keys =
        &nar::find_object_keys_in_storage_at_batch_start(&st.ctx, &work.nars).await;
    let flush_steps_time_ns = &AtomicU64::new(0);
    let work_ref = &work;
    let Some(outcome) = run_flush_with_savepoints(
        st,
        LAST_TRANSACTION_LABEL,
        &step_has_work,
        flush_steps_time_ns,
        move |scoped| async move {
            work_ref
                .run_flush_steps(&scoped, existing_object_keys, flush_steps_time_ns)
                .await
        },
    )
    .await
    else {
        return;
    };
    match outcome {
        Ok(results) => replies.send_flush_results(myself, st, work, results).await,
        Err(e) => replies.send_transaction_error(&e),
    }
}

async fn run_flush_with_savepoints<T, F, Fut>(
    st: &GraphState,
    transaction_kind: &'static str,
    step_has_work: &[(&'static str, bool)],
    flush_steps_time_ns: &AtomicU64,
    work: F,
) -> Option<anyhow::Result<T>>
where
    F: Fn(DbContext) -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    if step_has_work.iter().all(|(_, has_work)| !has_work) {
        return None;
    }

    let started = Instant::now();
    let limits = GraphWriterTransactionLimits::for_message_kind(transaction_kind);
    let outcome = transact(&st.ctx, limits, work).await;
    let steps_time = Duration::from_nanos(flush_steps_time_ns.load(Ordering::Relaxed));
    STATS.record(
        metric::GRAPH_TRANSACTION_MS,
        transaction_kind,
        started.elapsed().saturating_sub(steps_time).as_secs_f64() * 1000.0,
    );
    st.record(&outcome.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));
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
    flush_steps_time_ns: &AtomicU64,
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
    let outcome = in_savepoint(scoped, work).await;
    let elapsed = started.elapsed();
    STATS.record(
        metric::GRAPH_TRANSACTION_MS,
        step_kind,
        elapsed.as_secs_f64() * 1000.0,
    );
    flush_steps_time_ns.fetch_add(
        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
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
    let together = in_savepoint(scoped, |inner| async move {
        Ok(claim_builds_for_workers(&inner, workers_ref).await?)
    })
    .await;
    match escalate_retryable(together)? {
        Ok(results) => return Ok(results.into_iter().map(Ok).collect()),
        Err(e) => {
            warn!(error = %e, workers = workers.len(), "The claims of several workers failed together. Each worker's claims now run on their own.")
        }
    }

    let mut results = Vec::with_capacity(workers.len());
    for worker in &workers {
        let one = in_savepoint(scoped, |inner| async move {
            let mut claimed =
                claim_builds_for_workers(&inner, std::slice::from_ref(worker)).await?;
            claimed
                .pop()
                .context("A claim for one worker returns exactly one result.")
        })
        .await;
        results.push(escalate_retryable(one)?);
    }
    Ok(results)
}

impl LastFlushReplyChannels {
    async fn send_flush_results(
        self,
        myself: &ActorRef<GraphMsg>,
        st: &mut GraphState,
        work: FlushTransaction,
        results: LastFlushStepResults,
    ) {
        send_results_to_replies(self.build_outputs, results.build_outputs);
        complete_commit_batch(myself, st, work.nars, self.nars, results.nars).await;
        match results.build_completions {
            Ok(logs) => {
                let mut substitute_logs_by_build_id: HashMap<_, _> = logs
                    .into_iter()
                    .map(|log| (log.shared_build, log))
                    .collect();
                for (report, reply) in work.build_completions.iter().zip(self.build_completions) {
                    let _ =
                        reply.send(Ok(substitute_logs_by_build_id.remove(&report.shared_build)));
                }
            }
            Err(e) => send_error_to_replies(self.build_completions, &e),
        }
    }

    fn send_transaction_error(self, e: &anyhow::Error) {
        send_error_to_replies(self.build_outputs, e);
        send_error_to_replies(self.nars, e);
        send_error_to_replies(self.build_completions, e);
    }
}

fn send_results_to_replies<T>(replies: Vec<Reply<T>>, results: anyhow::Result<Vec<T>>) {
    match results {
        Ok(results) => {
            for (reply, result) in replies.into_iter().zip(results) {
                let _ = reply.send(Ok(result));
            }
        }
        Err(e) => send_error_to_replies(replies, &e),
    }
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
        "The graph writer cannot save the ready time of the admitted builds. The builds stay in the scheduler queue."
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

async fn write_record_batch_group_in_own_transaction(
    myself: &ActorRef<GraphMsg>,
    st: &GraphState,
    mut group: RecordBatch,
    replies: Vec<Reply<RecordReport>>,
) {
    group
        .inline_drv_nar_commits
        .sort_unstable_by(|a, b| a.store_path.cmp(&b.store_path));
    group
        .inline_drv_nar_commits
        .dedup_by(|a, b| a.store_path == b.store_path);
    let existing_object_keys =
        &nar::find_object_keys_in_storage_at_batch_start(&st.ctx, &group.inline_drv_nar_commits)
            .await;
    let group_ref = &group;
    let limits = GraphWriterTransactionLimits::for_message_kind("record");
    let outcome = transact(&st.ctx, limits, move |scoped| async move {
        record_one(&scoped, group_ref, existing_object_keys).await
    })
    .await;
    st.record(&outcome.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));

    match outcome {
        Ok((report, committed)) => {
            for (commit, done) in group.inline_drv_nar_commits.iter().zip(&committed) {
                nar::delete_uploaded_object_if_no_row_references_it(&st.ctx, commit, done).await;
            }
            record::after_commit(&st.ctx, myself, &group, &report).await;
            for reply in replies {
                let _ = reply.send(Ok(report.clone()));
            }
        }
        Err(e) => {
            error!(evaluation = %group.evaluation, error = format!("{e:#}"), "Failed to save a batch of derivations. The evaluation status changes to failed.");
            record::fail_evaluation(
                &st.ctx,
                group.evaluation,
                &derivation_save_failure_user_message(&e),
            )
            .await;
            let mut replies = replies.into_iter();
            let first = replies.next();
            for reply in replies {
                let _ = reply.send(Err(anyhow!("{e:#}")));
            }
            if let Some(reply) = first {
                let _ = reply.send(Err(e));
            }
        }
    }
}

async fn write_queued_probe_answers_in_one_transaction_and_reply(
    st: &GraphState,
    queued: Vec<(Vec<DerivationId>, Reply<()>)>,
) {
    let (answers, replies): (Vec<_>, Vec<_>) = queued.into_iter().unzip();
    let mut shared_builds: Vec<DerivationId> = answers.into_iter().flatten().collect();
    shared_builds.sort_unstable();
    shared_builds.dedup();
    let shared_builds = &shared_builds;
    let limits = GraphWriterTransactionLimits::for_message_kind("upstream_probed");
    let result = transact(&st.ctx, limits, move |scoped| async move {
        record::mark_probed(&scoped, shared_builds).await
    })
    .await;
    st.record(&result.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")));
    match ask_probe(st, result) {
        Ok(()) => {
            for reply in replies {
                let _ = reply.send(Ok(()));
            }
        }
        Err(e) => {
            for reply in replies {
                let _ = reply.send(Err(anyhow!("{e:#}")));
            }
        }
    }
}

async fn write_queued_build_reports_and_check_completion(
    scoped: &DbContext,
    reports: &[QueuedBuildOutput],
) -> anyhow::Result<Vec<BuildOutputReportReply>> {
    let written_build_id_pairs = build_output::write_build_outputs(scoped, reports).await?;
    let derivations: Vec<DerivationId> = written_build_id_pairs
        .iter()
        .map(|(_, derivation)| *derivation)
        .collect();
    let parents = find_startable_parent_builds(&scoped.worker_db, &derivations).await?;
    let substitute_logs = complete_reported_builds(
        scoped,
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
}

fn split_batch_result_into_replies(
    reports: &[QueuedBuildOutput],
    written_build_id_pairs: &[(DerivationBuildId, DerivationId)],
    substitute_logs: Vec<SubstituteLog>,
    parents: Vec<ParentWithPendingInput>,
) -> Vec<BuildOutputReportReply> {
    let derivation_id_by_build_id: HashMap<DerivationBuildId, DerivationId> =
        written_build_id_pairs.iter().copied().collect();
    let mut substitute_logs_by_build_id: HashMap<_, _> = substitute_logs
        .into_iter()
        .map(|log| (log.shared_build, log))
        .collect();
    let mut parents_by_pending_input: HashMap<DerivationId, Vec<ParentWithPendingInput>> =
        HashMap::new();
    for parent in parents {
        parents_by_pending_input
            .entry(parent.pending_input)
            .or_default()
            .push(parent);
    }

    reports
        .iter()
        .map(|report| BuildOutputReportReply {
            substitute_logs: substitute_logs_by_build_id
                .remove(&report.shared_build)
                .into_iter()
                .collect(),
            parent_builds_ready_to_assign: derivation_id_by_build_id
                .get(&report.shared_build)
                .and_then(|derivation| parents_by_pending_input.remove(derivation))
                .unwrap_or_default(),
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
}

async fn commit_job_completed_reports(
    scoped: &DbContext,
    reports: &[BuildCompleted],
) -> anyhow::Result<Vec<SubstituteLog>> {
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

    let shared_builds: Vec<DerivationBuildId> =
        reports.iter().map(|report| report.shared_build).collect();
    complete_or_fail_shared_builds(scoped, &shared_builds).await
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

    let still_building: Vec<DerivationBuildId> = scoped
        .worker_db
        .query_all_raw(
            COMMIT_QUEUED_JOB_COMPLETED_REPORTS_STILL_BUILDING.bind([shared_builds.into()]),
        )
        .await?
        .iter()
        .map(|row| Ok(DerivationBuildId::new(row.try_get::<uuid::Uuid>("", "id")?)))
        .collect::<Result<_, sea_orm::DbErr>>()?;
    let missing =
        find_needed_output_paths_missing_from_store_by_build(&scoped.worker_db, &still_building)
            .await?;
    transition::fail_builds_with_missing_outputs(scoped, missing).await?;

    Ok(substitute_logs)
}

async fn complete_commit_batch(
    myself: &ActorRef<GraphMsg>,
    st: &mut GraphState,
    commits: Vec<NarCommit>,
    commit_replies: Vec<Reply<NarCommitted>>,
    committed: anyhow::Result<CommitOutcomesWithLogs>,
) {
    match committed {
        Ok((committed, substitute_logs)) => {
            let mut landed: Vec<_> = commits.into_iter().zip(commit_replies).collect();
            let deferred = landed.split_off(committed.len());
            for (((commit, reply), mut outcome), logs) in
                landed.into_iter().zip(committed).zip(substitute_logs)
            {
                if let Ok(done) = &mut outcome {
                    done.substitute_logs = logs;
                    nar::delete_uploaded_object_if_no_row_references_it(&st.ctx, &commit, done)
                        .await;
                    nar::after_commit(&st.ctx, done, &commit.store_path);
                }
                let _ = reply.send(outcome);
            }
            if !deferred.is_empty() {
                st.nars.splice(0..0, deferred);
                if !st.flush_pending {
                    st.flush_pending = true;
                    let _ = myself.send_message(GraphMsg::Flush);
                }
            }
        }
        Err(e) => {
            for reply in commit_replies {
                let _ = reply.send(Err(anyhow!("{e:#}")));
            }
        }
    }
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

fn merge_queued(
    queued: Vec<(RecordBatch, Reply<RecordReport>)>,
) -> Vec<(RecordBatch, Vec<Reply<RecordReport>>)> {
    let mut groups: Vec<(RecordBatch, Vec<Reply<RecordReport>>)> = Vec::new();
    for (batch, reply) in queued {
        let joinable = groups
            .iter_mut()
            .rev()
            .find(|(group, _)| {
                (group.evaluation, group.task, group.continuation)
                    == (batch.evaluation, batch.task, batch.continuation)
            })
            .filter(|(group, _)| {
                group.derivations.len() + batch.derivations.len() <= RECORD_ROW_BUDGET
            });
        match joinable {
            Some((group, replies)) => {
                group.derivations.extend(batch.derivations);
                group.warnings.extend(batch.warnings);
                group.errors.extend(batch.errors);
                group
                    .inline_drv_nar_commits
                    .extend(batch.inline_drv_nar_commits);
                replies.push(reply);
            }
            None => groups.push((batch, vec![reply])),
        }
    }

    groups
}

fn escalate_retryable<T>(outcome: anyhow::Result<T>) -> anyhow::Result<anyhow::Result<T>> {
    match outcome {
        Err(e) if is_retryable(&e) => Err(e),
        outcome => Ok(outcome),
    }
}

#[tracing::instrument(level = "debug", skip_all)]
async fn record_one(
    scoped: &DbContext,
    batch: &RecordBatch,
    existing_object_keys: &HashSet<String>,
) -> anyhow::Result<(RecordReport, Vec<NarCommitted>)> {
    let committed = if batch.inline_drv_nar_commits.is_empty() {
        Vec::new()
    } else {
        nar::commit_batch(scoped, &batch.inline_drv_nar_commits, existing_object_keys).await?
    };
    let report = record::apply_batch(scoped, batch).await?;
    let hashes: Vec<String> = batch
        .inline_drv_nar_commits
        .iter()
        .filter_map(|commit| StorePath::parse_stored(&commit.store_path).ok())
        .map(|path| path.hash().to_owned())
        .collect();
    if !hashes.is_empty() {
        queue_builds_for_stored_inputs(scoped, &hashes).await?;
    }
    Ok((report, committed))
}

#[tracing::instrument(level = "debug", skip_all, fields(nars = commits.len()))]
async fn commit_nars(
    scoped: &DbContext,
    commits: &[NarCommit],
    existing_object_keys: &HashSet<String>,
) -> anyhow::Result<Vec<anyhow::Result<NarCommitted>>> {
    if commits.is_empty() {
        return Ok(Vec::new());
    }
    match in_savepoint(scoped, |inner| async move {
        nar::commit_batch(&inner, commits, existing_object_keys).await
    })
    .await
    {
        Ok(done) => return Ok(done.into_iter().map(Ok).collect()),
        Err(e) if is_retryable(&e) => return Err(e),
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
            commit_one(scoped, commit, existing_object_keys).await,
        )?);
    }
    Ok(committed)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn claim_landed_paths(
    scoped: &DbContext,
    commits: &[NarCommit],
    committed: &[anyhow::Result<NarCommitted>],
) -> anyhow::Result<Vec<Vec<SubstituteLog>>> {
    let commit_store_path_hashes: Vec<Option<String>> = commits
        .iter()
        .zip(committed)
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
    let claimed = in_savepoint(scoped, |inner| async move {
        claims::claim_committed_paths(&inner, hashes).await
    })
    .await;
    if let Err(e) = escalate_retryable(claimed)? {
        warn!(error = %e, paths = hashes.len(), "committed paths stay unclaimed until their next record or commit");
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

async fn queue_builds_for_stored_inputs(
    scoped: &DbContext,
    hashes: &[String],
) -> anyhow::Result<()> {
    let promoted_builds = in_savepoint(scoped, |inner| async move {
        let changes =
            gradient_db::graph::can_start::queue_builds_for_stored_sources(&inner, hashes).await?;
        gradient_db::status::emit_transition_effects(&inner, &changes).await?;
        Ok(())
    })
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
    existing_object_keys: &HashSet<String>,
) -> anyhow::Result<NarCommitted> {
    in_savepoint(scoped, |inner| async move {
        nar::commit(&inner, commit, existing_object_keys).await
    })
    .await
}

pub(crate) async fn in_savepoint<T, F, Fut>(scoped: &DbContext, work: F) -> anyhow::Result<T>
where
    F: FnOnce(DbContext) -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    let memory_before_savepoint = scoped.memory.staged_memory_copy();
    let savepoint = Arc::new(scoped.worker_db.begin().await.context("savepoint")?);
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
    loop {
        let started = Instant::now();
        match transact_once(ctx, limits, &work).await {
            Err(e) if attempt < limits.max_transaction_attempts && is_retryable(&e) => {
                STATS.record(metric::GRAPH_TRANSACTION_RETRIES, limits.message_kind, 1.0);
                warn!(
                    message_kind = limits.message_kind,
                    attempt,
                    failed_attempt_duration_milliseconds = started.elapsed().as_millis(),
                    error = %e,
                    "graph transaction retried"
                );
                tokio::time::sleep(GRAPH_TX_RETRY_DELAY * attempt).await;
                attempt += 1;
            }
            outcome => return outcome,
        }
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
    STATS.record(metric::GRAPH_TRANSACTION_ATTEMPTS, limits.message_kind, 1.0);
    let is_flush =
        [FLUSH_CLAIMS_TRANSACTION_KIND, LAST_TRANSACTION_LABEL].contains(&limits.message_kind);
    if !is_flush {
        STATS.record(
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
    let outcome = tokio::time::timeout(budget, work(scoped)).await;
    let tx =
        Arc::try_unwrap(tx).map_err(|_| anyhow!("a transaction handle escaped its message"))?;
    match outcome {
        Ok(Ok(value)) => {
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

            tx.commit().await.context("commit")?;
            startable_set.publish();
            derivation_dependencies.publish();
            probe_requests.publish();
            dependency_output_signing_requests.publish(&ctx.wake.run_signature_sweep_now);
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

    fn batch(
        evaluation: gradient_types::EvaluationId,
        task: Option<gradient_types::TaskId>,
        continuation: Option<gradient_types::ExecJobId>,
        paths: &[&str],
    ) -> RecordBatch {
        RecordBatch {
            evaluation,
            task,
            continuation,
            inline_drv_nar_commits: Vec::new(),
            derivations: paths
                .iter()
                .map(|path| {
                    crate::messages::EvaluationBatchDerivation::test_batch_entry_from_discovered_derivation(
                        gradient_wire::types::DiscoveredDerivation {
                            drv_path: (*path).to_owned(),
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            warnings: paths.iter().map(|path| format!("warning {path}")).collect(),
            errors: paths.iter().map(|path| format!("error {path}")).collect(),
        }
    }

    fn queued(batches: Vec<RecordBatch>) -> Vec<(RecordBatch, Reply<RecordReport>)> {
        batches
            .into_iter()
            .map(|batch| (batch, tokio::sync::oneshot::channel().0.into()))
            .collect()
    }

    fn paths(batch: &RecordBatch) -> Vec<&str> {
        batch
            .derivations
            .iter()
            .map(|d| {
                d.store_path_verified_derivation_record
                    .derivation_file_store_path()
            })
            .collect()
    }

    #[test]
    fn batches_of_one_evaluation_merge_in_arrival_order() {
        let (e1, e2) = (
            gradient_types::EvaluationId::now_v7(),
            gradient_types::EvaluationId::now_v7(),
        );

        let groups = merge_queued(queued(vec![
            batch(e1, None, None, &["a"]),
            batch(e2, None, None, &["c"]),
            batch(e1, None, None, &["b"]),
        ]));

        assert_eq!(groups.len(), 2);
        let (first, first_replies) = &groups[0];
        assert_eq!(first.evaluation, e1);
        assert_eq!(paths(first), vec!["a", "b"]);
        assert_eq!(first.warnings, vec!["warning a", "warning b"]);
        assert_eq!(first.errors, vec!["error a", "error b"]);
        assert_eq!(first_replies.len(), 2);
        let (second, second_replies) = &groups[1];
        assert_eq!(second.evaluation, e2);
        assert_eq!(paths(second), vec!["c"]);
        assert_eq!(second_replies.len(), 1);
    }

    #[test]
    fn a_different_task_or_continuation_keeps_its_own_group() {
        let evaluation = gradient_types::EvaluationId::now_v7();
        let task = Some(gradient_types::TaskId::now_v7());
        let continuation = Some(gradient_types::ExecJobId::now_v7());

        let groups = merge_queued(queued(vec![
            batch(evaluation, task, None, &["a"]),
            batch(evaluation, None, None, &["b"]),
            batch(evaluation, None, continuation, &["c"]),
            batch(evaluation, task, None, &["d"]),
        ]));

        let keys: Vec<_> = groups
            .iter()
            .map(|(group, replies)| (group.task, group.continuation, paths(group), replies.len()))
            .collect();
        assert_eq!(
            keys,
            vec![
                (task, None, vec!["a", "d"], 2),
                (None, None, vec!["b"], 1),
                (None, continuation, vec!["c"], 1),
            ]
        );
    }

    #[test]
    fn a_group_stops_at_the_row_budget() {
        let evaluation = gradient_types::EvaluationId::now_v7();
        let full: Vec<String> = (0..RECORD_ROW_BUDGET).map(|i| format!("p{i}")).collect();
        let full: Vec<&str> = full.iter().map(String::as_str).collect();

        let groups = merge_queued(queued(vec![
            batch(evaluation, None, None, &full),
            batch(evaluation, None, None, &full),
        ]));

        assert_eq!(groups.len(), 2);
        assert!(groups.iter().all(|(group, replies)| {
            group.derivations.len() == RECORD_ROW_BUDGET && replies.len() == 1
        }));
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
        let mut fixture = gradient_fixtures::shape::shape().evaluation(EvaluationId::now_v7());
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
        assert_eq!(by_job_completed + by_timeline.len() as u64, 3);
        assert_eq!(
            db.texts(&format!(
                "SELECT count(*)::text FROM dispatched_job \
                 WHERE id IN ('{first}', '{held}', '{last}') AND finished_at IS NULL"
            ))
            .await,
            ["0"]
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
