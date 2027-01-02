/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod actor;
mod assessment_memo;
pub mod build;
pub mod build_history;
pub mod build_time_longest_chain;
pub mod buildability;
pub mod cluster;
pub mod connection_failures;
pub mod drained_workers;
pub mod draining;
pub mod early_build_result;
pub mod eval;
pub mod eval_split;
pub mod exec_job;
pub mod exec_secrets;
pub mod fleet_state;
pub mod import_waits;
mod input_fetch_vm_needs;
pub mod input_waits;
pub mod instance;
mod job_refusals;
pub mod jobs;
pub mod log_substitution;
pub mod loops;
pub mod missing_download_paths;
mod pending_jobs;
mod pre_warm;
pub mod probe;
mod proxy_queue_totals;
mod proxy_running_totals;
mod proxy_work_totals;
pub mod reclaim;
pub mod views;
pub mod waiting_state;
pub mod worker_command_apply;

mod assign_mode;
mod count;
mod eval_metrics;
mod full_caches;
mod job_handlers;
mod nix_channel_polling_trigger_firing;
mod realisations;
pub mod requested_worker_dials;
mod scoring;
mod storage_backlog;
mod supersede;
mod transfer_timing;
pub mod trigger_firing;
mod unbuildable;
mod uncommitted_job_assignments;
mod unplaceable_exec_jobs;
mod vm_kinds_to_workers;
mod worker_lifecycle;
mod worker_memory;
mod worker_queued_job_counts;

use std::sync::Arc;

use gradient_core::ServerState;
use gradient_core::upstream::UpstreamQueryLimits;
use gradient_db::DbContext;
use gradient_db::scheduling::assignment_record::find_open_dispatched_job;
use gradient_entity::dispatched_job::Model as MDispatchedJob;
use gradient_entity::ids::{DispatchedJobId, EvaluationId, ProjectId, WorkerConnectionId};
use gradient_graph::Graph;
use gradient_pool::guest_channels::GuestChannels;
use gradient_types::*;
use gradient_util::telemetry::{MinuteStats, STATS};
use ractor::{Actor, ActorCell, ActorRef, RpcReplyPort, SpawnErr};

use actor::{
    CALL_TIMEOUT, CoreActor, CoreArgs, Counts, SchedulerMsg, StartedBuildsAndFinishedBatches,
};
use cluster::ClusterAttempts;
use job_handlers::timeline::TimelineBatchWriter;
use jobs::JobHolderAnswer;
use loops::BuildKick;
use scoring::Scoring;

pub use job_handlers::eval_status::{
    CheckedEvaluationReport, GraphWriterDidNotSaveReportBatchError,
};
pub use job_handlers::guest_channel::{GuestChannelOpened, GuestChannelRefusal};
pub use job_handlers::timeline::ReportedTimeline;
pub use jobs::{AssignDecision, BoardActiveJob, DecisionCandidate, PendingJobInfo};
pub use worker_lifecycle::ConnectionFacts;

/// Linkers drop an unmentioned rlib and with it the `gradient_db::sql!` entries of the plan check.
pub const fn link() {}

#[cfg(test)]
mod cases;
#[cfg(test)]
mod test_jobs;

#[derive(Clone)]
pub struct Scheduler {
    pub db: DbContext,
    pub(crate) waiting_refresh_database_pool: DbContext,
    pub(crate) waiting_refresh_state_between_passes:
        Arc<gradient_util::sync::Mutex<waiting_state::WaitingRefreshStateBetweenPasses>>,
    pub(crate) waiting_eval_order: Arc<gradient_util::sync::Mutex<loops::WaitingEvalOrder>>,
    pub graph: Arc<Graph>,
    pub(crate) upstream_query: Arc<UpstreamQueryLimits>,
    pub(crate) job_policy: Arc<dyn gradient_pool::WorkerJobPolicy>,
    core: Arc<tokio::sync::watch::Sender<Option<ActorRef<SchedulerMsg>>>>,
    pub cluster: ClusterAttempts,
    pub(crate) scoring: Scoring,
    pub(crate) pending_build_nodes: Arc<missing_download_paths::PendingBuildNodeMap>,
    pub(crate) build_kick: BuildKick,
    pub draining: draining::Draining,
    pub connection_failures: Arc<connection_failures::ConnectionFailures>,
    pub requested_worker_dials: Arc<requested_worker_dials::RequestedWorkerDials>,
    pub drained_workers: Arc<drained_workers::DrainedWorkerSet>,
    pub(crate) import_waits: import_waits::ImportWaits,
    pub(crate) input_waits: input_waits::InputWaits,
    pub(crate) workers: worker_memory::WorkerMemory,
    pub(crate) split_decisions: eval_split::create::SplitDecisions,
    pub(crate) pre_warm: pre_warm::PreWarmCounts,
    pub(crate) unplaceable_exec_jobs: unplaceable_exec_jobs::UnplaceableExecJobs,
    pub(crate) last_path_filter_skipped_comparison_by_trigger_id:
        trigger_firing::PathFilterSkippedComparisonsByTriggerId,
    pub(crate) worker_connection_ids:
        Arc<gradient_util::sync::Mutex<std::collections::HashMap<String, WorkerConnectionId>>>,
    pub(crate) worker_unapplied_report_watches: Arc<
        gradient_util::sync::Mutex<
            std::collections::HashMap<String, tokio::sync::watch::Receiver<usize>>,
        >,
    >,
    pub(crate) shards_taken_after_drop: eval_split::dropped_results::ShardsTakenAfterDrop,
    pub(crate) waiting_requests_by_job: eval_split::waiting_requests::WaitingRequestsByJob,
    pub guest_channels: Arc<GuestChannels>,
    pub(crate) allowed_uri_prefixes: Arc<[String]>,
    pub(crate) critical_path_cache: Arc<build_time_longest_chain::EvaluationCriticalPathCache>,
    pub(crate) admitted_evaluations:
        Arc<gradient_util::sync::Mutex<std::collections::HashMap<EvaluationId, ProjectId>>>,
    pub(crate) minute_stats: &'static MinuteStats,
    pub(crate) timeline_batch_writer: TimelineBatchWriter,
    pub(crate) maintenance_state: Arc<tokio::sync::Mutex<loops::GraphRefreshState>>,
    pub(crate) critical_path_recompute_state:
        Arc<gradient_util::sync::Mutex<loops::CriticalPathRecomputeState>>,
    pub(crate) searched_running_builds: Arc<tokio::sync::Mutex<loops::SearchedRunningBuilds>>,
    #[cfg(test)]
    pub(crate) critical_path_recompute_count: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    pub(crate) waiting_state_refresh_count: Arc<std::sync::atomic::AtomicUsize>,
}

impl std::fmt::Debug for Scheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scheduler").finish_non_exhaustive()
    }
}

impl Scheduler {
    pub fn current_worker_connection_id(&self, worker_id: &str) -> Option<WorkerConnectionId> {
        self.worker_connection_ids.lock().get(worker_id).copied()
    }

    pub fn new(state: Arc<ServerState>) -> Self {
        let policy = gradient_pool::score::policy_for(state.config.scheduler.scoring_policy);
        let db = state.db();
        Self {
            waiting_refresh_database_pool: waiting_state::waiting_refresh_database_pool(&db),
            waiting_refresh_state_between_passes: Arc::default(),
            waiting_eval_order: Arc::default(),
            db,
            graph: Arc::clone(&state.graph),
            upstream_query: Arc::clone(&state.memory.upstream_query),
            job_policy: Arc::clone(&state.extensions.worker_job_policy),
            core: Arc::new(tokio::sync::watch::channel(None).0),
            cluster: ClusterAttempts::default(),
            scoring: Scoring::new(policy, state.config.server.retention_days),
            pending_build_nodes: Arc::default(),
            build_kick: BuildKick::default(),
            draining: draining::Draining::default(),
            connection_failures: Arc::default(),
            requested_worker_dials: Arc::default(),
            drained_workers: Arc::default(),
            import_waits: import_waits::ImportWaits::default(),
            input_waits: input_waits::InputWaits::default(),
            workers: worker_memory::WorkerMemory::default(),
            split_decisions: Default::default(),
            pre_warm: pre_warm::PreWarmCounts::default(),
            unplaceable_exec_jobs: Default::default(),
            last_path_filter_skipped_comparison_by_trigger_id: Default::default(),
            shards_taken_after_drop: Default::default(),
            waiting_requests_by_job: Default::default(),
            guest_channels: GuestChannels::new(),
            worker_connection_ids: Arc::default(),
            worker_unapplied_report_watches: Arc::default(),
            allowed_uri_prefixes: state.config.eval.allowed_uri_prefixes.clone().into(),
            critical_path_cache: Arc::default(),
            admitted_evaluations: Arc::default(),
            minute_stats: &STATS,
            timeline_batch_writer: TimelineBatchWriter::default(),
            maintenance_state: Arc::default(),
            critical_path_recompute_state: Arc::default(),
            searched_running_builds: Arc::default(),
            #[cfg(test)]
            critical_path_recompute_count: Arc::default(),
            #[cfg(test)]
            waiting_state_refresh_count: Arc::default(),
        }
    }

    pub async fn spawn_core(
        &self,
        parent: Option<ActorCell>,
    ) -> Result<ActorRef<SchedulerMsg>, SpawnErr> {
        let args = CoreArgs {
            policy: Arc::clone(&self.scoring.policy),
            job_policy: Arc::clone(&self.job_policy),
            minute_stats: self.minute_stats,
            input_waits: self.input_waits.clone(),
            server_draining: self.draining.clone(),
        };
        let (actor, _) = match parent {
            Some(parent) => Actor::spawn_linked(None, CoreActor, args, parent).await?,
            None => Actor::spawn(None, CoreActor, args).await?,
        };
        self.core.send_replace(Some(actor.clone()));
        Ok(actor)
    }

    pub fn core_changes(&self) -> tokio::sync::watch::Receiver<Option<ActorRef<SchedulerMsg>>> {
        self.core.subscribe()
    }

    pub fn published_core_id(&self) -> Option<ractor::ActorId> {
        self.core.borrow().as_ref().map(|core| core.get_id())
    }

    pub async fn wait_for_other_core(&self, than: Option<ractor::ActorId>) -> bool {
        let mut rx = self.core.subscribe();
        let other = rx.wait_for(|core| {
            core.as_ref()
                .is_some_and(|core| Some(core.get_id()) != than)
        });
        matches!(tokio::time::timeout(CALL_TIMEOUT, other).await, Ok(Ok(_)))
    }

    async fn core(&self) -> anyhow::Result<ActorRef<SchedulerMsg>> {
        let mut rx = self.core.subscribe();
        let live = tokio::time::timeout(CALL_TIMEOUT, rx.wait_for(|c| c.is_some()))
            .await
            .map_err(|_| anyhow::anyhow!("scheduler core unavailable"))?
            .map_err(|_| anyhow::anyhow!("scheduler core closed"))?;
        Ok(live.clone().expect("wait_for guarantees Some"))
    }

    pub(crate) async fn call<T: Send + 'static>(
        &self,
        msg: impl FnOnce(RpcReplyPort<T>) -> SchedulerMsg,
    ) -> anyhow::Result<T> {
        use ractor::rpc::CallResult;
        match self.core().await?.call(msg, Some(CALL_TIMEOUT)).await {
            Ok(CallResult::Success(v)) => Ok(v),
            Ok(CallResult::Timeout) => Err(anyhow::anyhow!("scheduler call timed out")),
            Ok(CallResult::SenderError) => Err(anyhow::anyhow!("scheduler core dropped the reply")),
            Err(e) => Err(anyhow::anyhow!("scheduler core unreachable: {e}")),
        }
    }

    pub(crate) async fn cast(&self, msg: SchedulerMsg) -> anyhow::Result<()> {
        self.core()
            .await?
            .send_message(msg)
            .map_err(|e| anyhow::anyhow!("scheduler core unreachable: {e}"))
    }

    pub async fn cancel_evaluation_jobs(
        &self,
        eval_id: EvaluationId,
        shared_build_ids: &[DerivationBuildId],
    ) {
        let split_members = u16::try_from(eval_split::create::MAX_SPLIT_MEMBERS).unwrap_or(1);
        let mut job_ids: Vec<String> = (0..split_members)
            .map(|index| crate::jobs::eval_job_key(eval_id, index))
            .collect();
        job_ids.extend(
            shared_build_ids
                .iter()
                .map(|id| crate::jobs::build_job_key(*id)),
        );
        self.cancel_jobs(eval_id, job_ids).await;
    }

    pub(crate) async fn cancel_jobs(&self, eval_id: EvaluationId, job_ids: Vec<String>) {
        let mut elsewhere: std::collections::HashSet<String> = job_ids.iter().cloned().collect();
        match self
            .call(|reply| SchedulerMsg::CancelJobs { job_ids, reply })
            .await
        {
            Ok(canceled) => {
                for (worker_id, job_id) in canceled.aborted_worker_jobs {
                    elsewhere.remove(&job_id);
                    tracing::info!(%worker_id, %job_id, %eval_id, "sent AbortJob to worker");
                }
                for (job_id, _) in &canceled.removed_member_dispatches {
                    elsewhere.remove(job_id);
                }
                self.abort_dropped_dispatches(&canceled.removed_member_dispatches)
                    .await;
            }
            Err(e) => {
                tracing::warn!(error = %e, %eval_id, "cancelling jobs did not reach the scheduler");
            }
        }
        let elsewhere: Vec<String> = elsewhere.into_iter().collect();
        let requested =
            gradient_db::cross_instance_worker_commands::request_abort_on_other_instances(
                &self.db.worker_db,
                &elsewhere,
                self.db.server_instance_id,
            )
            .await;
        self.notify_requested_aborts(requested).await;
    }

    pub(crate) async fn notify_requested_aborts(&self, requested: Result<u64, sea_orm::DbErr>) {
        match requested {
            Ok(0) => {}
            Ok(rows) => {
                tracing::info!(
                    rows,
                    "Requested an abort from the server instance that held the worker."
                );
                self.notify_worker_control_change().await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "Failed to ask other server instances to abort jobs for the workers that they hold.");
            }
        }
    }

    pub fn start(self: &Arc<Self>) {
        let scheduler = Arc::downgrade(self);
        self.db.memory.startable_set.on_move(move || {
            if let Some(scheduler) = scheduler.upgrade() {
                scheduler.build_kick.kick();
            }
        });
        self.db.shutdown.spawn(loops::apply_remote_build_events(
            self.db.events.subscribe(),
            self.build_kick.clone(),
            self.db.memory.startable_set.clone(),
            self.db.shutdown.clone(),
        ));
        loops::start_assign_loops(Arc::clone(self));
    }

    pub fn loop_health(&self) -> Vec<(&'static str, gradient_util::supervision::LoopHealth)> {
        self.db
            .shutdown
            .supervision_health()
            .map(|h| h.snapshot())
            .unwrap_or_default()
    }

    pub async fn counts(&self) -> anyhow::Result<Counts> {
        self.call(|reply| SchedulerMsg::Counts { reply }).await
    }

    pub async fn pending_jobs_snapshot(&self) -> Vec<jobs::PendingJobInfo> {
        self.call(|reply| SchedulerMsg::PendingSnapshot { reply })
            .await
            .unwrap_or_default()
    }

    pub async fn board_active_jobs(&self) -> Vec<jobs::BoardActiveJob> {
        self.call(|reply| SchedulerMsg::BoardActiveJobs { reply })
            .await
            .unwrap_or_default()
    }

    pub async fn recent_decisions(&self) -> Vec<jobs::AssignDecision> {
        self.call(|reply| SchedulerMsg::RecentDecisions { reply })
            .await
            .unwrap_or_default()
    }

    pub async fn candidate_detail(
        &self,
        id: gradient_types::ids::DispatchedJobId,
    ) -> Option<jobs::CandidateDetail> {
        self.call(|reply| SchedulerMsg::CandidateDetail { id, reply })
            .await
            .ok()
            .flatten()
    }

    /// Return the job held for reclaim too. The worker can still run the job and reattach the job
    /// on reconnect. Reports that the worker sent before disconnect still apply.
    pub async fn active_or_held_job(&self, job_id: &str) -> Option<jobs::PendingJob> {
        let job_id = job_id.to_owned();
        self.call(|reply| SchedulerMsg::GetJobById { job_id, reply })
            .await
            .ok()
            .flatten()
    }

    pub(crate) async fn get_job_for_reporting_worker(
        &self,
        worker_id: &str,
        job_id: &str,
        report: &'static str,
    ) -> Option<jobs::PendingJob> {
        self.get_job_and_assignment_id_for_reporting_worker(worker_id, job_id, report)
            .await
            .ok()
            .flatten()
            .map(|(job, _)| job)
    }

    pub(crate) async fn get_job_and_assignment_id_for_reporting_worker(
        &self,
        worker_id: &str,
        job_id: &str,
        report: &'static str,
    ) -> anyhow::Result<Option<(jobs::PendingJob, DispatchedJobId)>> {
        match self.job_holder(worker_id, job_id).await {
            JobHolderAnswer::AskingWorker { job, assignment_id } => {
                return Ok(Some((*job, assignment_id)));
            }
            JobHolderAnswer::NotHolder => {
                log_report_ignored_worker_not_running_job(worker_id, job_id, report);
                return Ok(None);
            }
            JobHolderAnswer::UnknownHolder => {}
        }
        let Some(assignment) = self
            .find_worker_open_assignment(worker_id, job_id, report)
            .await?
        else {
            return Ok(None);
        };
        let job = loops::rebuild_eval_job(self, &assignment)
            .await
            .inspect_err(|error| {
                tracing::warn!(%worker_id, %job_id, report, error = format!("{error:#}"), "The server ignored the worker's report because loading the evaluation job from the database failed.");
            })?;
        Ok(Some((jobs::PendingJob::Eval(job), assignment.id)))
    }

    pub(crate) async fn reporting_worker_holds_job(
        &self,
        worker_id: &str,
        job_id: &str,
        report: &'static str,
    ) -> Result<bool, sea_orm::DbErr> {
        match self.job_holder(worker_id, job_id).await {
            JobHolderAnswer::AskingWorker { .. } => Ok(true),
            JobHolderAnswer::NotHolder => {
                log_report_ignored_worker_not_running_job(worker_id, job_id, report);
                Ok(false)
            }
            JobHolderAnswer::UnknownHolder => Ok(self
                .find_worker_open_assignment(worker_id, job_id, report)
                .await?
                .is_some()),
        }
    }

    async fn job_holder(&self, worker_id: &str, job_id: &str) -> JobHolderAnswer {
        let (worker, key) = (worker_id.to_owned(), job_id.to_owned());
        self.call(|reply| SchedulerMsg::GetJobHolder {
            worker,
            job_id: key,
            reply,
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%worker_id, %job_id, %error, "The scheduler core did not report which worker had the job. The server checked the open assignment of the job in the database instead.");
            JobHolderAnswer::UnknownHolder
        })
    }

    async fn find_worker_open_assignment(
        &self,
        worker_id: &str,
        job_id: &str,
        report: &'static str,
    ) -> Result<Option<MDispatchedJob>, sea_orm::DbErr> {
        match find_open_dispatched_job(&self.db.worker_db, job_id).await {
            Ok(Some(assignment)) if assignment.worker_id == worker_id => Ok(Some(assignment)),
            Ok(Some(_)) => {
                log_report_ignored_worker_not_running_job(worker_id, job_id, report);
                Ok(None)
            }
            Ok(None) => {
                tracing::debug!(%worker_id, %job_id, report, "The scheduler couldn't tell which worker held the job, and the database had no unfinished assignment for that job either. The scheduler ignored the report.");
                Ok(None)
            }
            Err(error) => {
                tracing::warn!(%worker_id, %job_id, report, %error, "Ignored the report because the database read of the job's incomplete assignments failed.");
                Err(error)
            }
        }
    }

    pub async fn owns_dispatch(
        &self,
        worker: &str,
        job_id: &str,
        assignment_id: gradient_types::ids::DispatchedJobId,
    ) -> anyhow::Result<bool> {
        let (worker, job_id) = (worker.to_owned(), job_id.to_owned());
        self.call(|reply| SchedulerMsg::OwnsDispatch {
            worker,
            job_id,
            assignment_id,
            reply,
        })
        .await
    }

    pub async fn pending_job(&self, job_id: &str) -> Option<jobs::PendingJob> {
        let job_id = job_id.to_owned();
        self.call(|reply| SchedulerMsg::PendingJob { job_id, reply })
            .await
            .ok()
            .flatten()
    }

    /// A core outage is counting every id as tracked. A dispatch pass is then enqueuing nothing
    /// instead of duplicating work. A member whose report is waiting for its attempt's verdict is
    /// in neither map but still owned.
    pub async fn untracked(&self, job_ids: Vec<String>) -> Vec<String> {
        let untracked = self
            .call(|reply| SchedulerMsg::Untracked { job_ids, reply })
            .await
            .unwrap_or_default();

        let mut unowned = Vec::with_capacity(untracked.len());
        for key in untracked {
            if self.cluster.book.attempt_of(&key).await.is_none() {
                unowned.push(key);
            }
        }

        unowned
    }

    pub(crate) async fn builds_with_pending_inputs(
        &self,
    ) -> Vec<(DerivationBuildId, Vec<DerivationId>)> {
        self.call(|reply| SchedulerMsg::BuildsWithPendingInputs { reply })
            .await
            .unwrap_or_default()
    }

    pub async fn drop_early_download(&self, worker_id: &str, download_id: String) {
        let worker = worker_id.to_owned();
        let _ = self
            .cast(SchedulerMsg::DropEarlyDownload {
                worker,
                download_id,
            })
            .await;
    }

    pub async fn add_present_paths(&self, worker_id: &str, probe_words: Vec<[u64; 2]>) {
        let worker = worker_id.to_owned();
        let _ = self
            .cast(SchedulerMsg::AddPresentStorePaths {
                worker,
                probe_words,
            })
            .await;
    }

    pub async fn build_ended_before_commit(
        &self,
        worker_id: &str,
        job_id: &str,
        assignment_id: DispatchedJobId,
        succeeded: bool,
    ) -> bool {
        let (worker, job_id) = (worker_id.to_owned(), job_id.to_owned());
        let (waits_for_commit, output) = self
            .call(|reply| SchedulerMsg::BuildEndedBeforeCommit {
                worker,
                job_id,
                assignment_id,
                succeeded,
                reply,
            })
            .await
            .unwrap_or_default();
        if let Some(output) = output {
            self.assign_next_builds(
                worker_id,
                output.derivation,
                output.output_paths,
                output.worker_builds,
            );
        }
        waits_for_commit
    }

    pub(crate) async fn start_loaded_waiting_jobs(
        &self,
        job_ids: Vec<String>,
    ) -> (Vec<jobs::PendingComputeJob>, Vec<DerivationBuildId>) {
        let StartedBuildsAndFinishedBatches {
            started,
            saving,
            finished,
        } = self
            .call(|reply| SchedulerMsg::StartLoadedWaitingJobs { job_ids, reply })
            .await
            .unwrap_or_default();
        for batch in finished {
            self.save_finished_builds(batch);
        }
        (started, saving)
    }

    pub(crate) async fn abort_waiting_assignment(&self, job_id: &str, reason: &'static str) {
        let job_id = job_id.to_owned();
        let _ = self
            .cast(SchedulerMsg::AbortWaitingAssignment { job_id, reason })
            .await;
    }

    pub(crate) async fn clear_early_assignment(&self, worker_id: &str, job_id: &str) -> bool {
        let (worker, job_id) = (worker_id.to_owned(), job_id.to_owned());
        self.call(|reply| SchedulerMsg::ClearEarlyAssignment {
            worker,
            job_id,
            reply,
        })
        .await
        .unwrap_or(false)
    }

    pub(crate) async fn prune_pending_builds(
        &self,
        stale: impl Fn(&jobs::PendingComputeJob) -> bool + Send + 'static,
    ) -> usize {
        let stale = Box::new(stale);
        self.call(|reply| SchedulerMsg::PrunePendingBuilds { stale, reply })
            .await
            .unwrap_or_default()
    }

    pub(crate) async fn remove_matching_pending_jobs(
        &self,
        kind: gradient_wire::types::JobKind,
        matches: impl Fn(&jobs::PendingJob) -> bool + Send + 'static,
    ) {
        let matches = Box::new(matches);
        let removed = self
            .call(|reply| SchedulerMsg::RemoveMatchingPendingJobs {
                kind,
                matches,
                reply,
            })
            .await
            .unwrap_or_default();
        if removed > 0 {
            tracing::debug!(
                removed,
                "dropped pending jobs the database no longer queues"
            );
        }
    }

    pub(crate) async fn retain_sbom_outputs_jobs_for_active_evaluations(
        &self,
        active: std::collections::HashSet<EvaluationId>,
    ) -> anyhow::Result<std::collections::HashSet<EvaluationId>> {
        self.call(|reply| SchedulerMsg::RetainSbomOutputsJobsForActiveEvaluations { active, reply })
            .await
    }

    pub(crate) async fn remove_pending_builds_for_derivations(
        &self,
        derivations: std::collections::HashSet<DerivationId>,
    ) -> usize {
        self.call(|reply| SchedulerMsg::RemovePendingBuildsForDerivations { derivations, reply })
            .await
            .unwrap_or_default()
    }

    pub(crate) async fn rerank_pending_builds(
        &self,
        update: impl Fn(&mut jobs::PendingComputeJob) + Send + 'static,
    ) {
        let update = Box::new(update);
        self.call(|reply| SchedulerMsg::RerankPendingBuilds { update, reply })
            .await
            .unwrap_or_default()
    }
}

fn log_report_ignored_worker_not_running_job(worker_id: &str, job_id: &str, report: &'static str) {
    tracing::info!(%worker_id, %job_id, report, "Ignored a report because the worker doesn't run its evaluation job");
}
