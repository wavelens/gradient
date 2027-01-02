/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use gradient_types::events::{build, evaluation};
use gradient_types::ids::{
    ClusterAttemptId, DerivationBuildId, DispatchedJobId, EvaluationId, ProjectId, TaskId,
};
use gradient_types::{
    BuildProgress, BuildProgressPhase, EvaluationProgress, StorePath, StorePathMapper,
};
use ractor::ActorRef;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, trace, warn};

use gradient_pool::session_port::SessionSignal;
use gradient_scheduler::actor::{WorkerCapabilities, WorkerMetrics};
use gradient_scheduler::cluster::Failure;
use gradient_scheduler::early_build_result::{
    EarlyBuildResult, OutputSaveState, UnrecordedOutput, WorkerBuildReport,
};
use gradient_scheduler::jobs::{Assignment, PendingJob, Reattached};
use gradient_scheduler::reclaim::JobWaitingForNodes;
use gradient_scheduler::{ReportedTimeline, Scheduler};
use gradient_wire::messages::{
    CACHE_QUERY_BUDGET, ClientMessage, ClusterMembership, JobUpdateKind, RunningAssignment,
    ServerMessage,
};
use gradient_wire::types::{
    BuildProgressPhase as WireBuildProgressPhase, BuildStage, EvalProgress as WireEvalProgress,
    EvalShardOutcome, ExecMetrics, FinishedShard, ImportOutcome, QueryMode, UploadOutcome,
    check_phase,
};
use gradient_wire::worker_store_path_bloom_filter::{
    BloomFilterBitArrayChunk, WorkerStorePathBloomFilterChunkCollector,
};

use super::SessionHandles;
use super::cache::{CacheQueryJob, handle_cache_query};
use super::dialed::DialedSession;
use super::dispatch::{DispatchSession, send_assign_job};
use super::eval_cache::handle_eval_cache_pull;
use super::eval_split::{
    answer_split_member_eval_shard_request, handle_eval_shards_planned, handle_eval_source_ready,
    send_reply,
};
use super::job_events::{JobEvent, JobEvents};
use super::log_lane::{LogLane, LogTarget};
use super::nar_serve::{
    ConnectionLimits, NarStreamResume, ServeSlot, serve_nar_batch_request, serve_nar_request,
};
use super::refusal::{refusal, refuse, refuse_waiting_requests};
use super::session_actor::{CoreRegistration, SessionMsg};
use super::socket::{ProtoWriter, SendJobError, send_error, send_server_msg};
use super::store_paths::{inbound_message, outbound_message, project_mapper, unmapped_project};
use super::upload::{UploadSession, UploadedStorePathDeriverChoice};
use gradient_db::cache_paths::project_read_caches;
use gradient_db::store_path_content_variant_reader_choice::{
    StorePathContentVariantReader, StorePathInputClosureHashes,
};
use gradient_db::upload_reference_check::project_allowed_hashes;
use gradient_wire::session::frame::SendError;

#[derive(Clone)]
pub(crate) struct ActiveJob {
    pub assignment_id: DispatchedJobId,
    pub pending: PendingJob,
    pub cluster: Option<gradient_types::ids::ClusterAttemptId>,
    pub input_closure_set: StorePathInputClosureHashes,
    pub drv_probe_words: Vec<[u64; 2]>,
    pub cache_full_refusal: bool,
    pub early_build_result: Option<Arc<EarlyBuildResult>>,
}

impl ActiveJob {
    fn is_saved_with_build(&self) -> bool {
        self.early_build_result
            .as_ref()
            .is_some_and(|result| result.is_saved_with_build())
    }
}

#[derive(Default)]
pub(crate) struct OutputWatch(Option<(Weak<EarlyBuildResult>, watch::Receiver<OutputSaveState>)>);

impl OutputWatch {
    pub(crate) fn must_wait(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|(_, save_state)| save_state.borrow().is_undecided())
    }

    pub(crate) fn add_stored_outputs(
        &self,
        outputs: Vec<UnrecordedOutput>,
    ) -> Option<Arc<EarlyBuildResult>> {
        let result = self.0.as_ref()?.0.upgrade()?;
        result.add_outputs(outputs).then_some(result)
    }

    pub(crate) async fn wait_until_write_allowed(self) -> Result<OutputSaveState, String> {
        let Some((_, mut save_state)) = self.0 else {
            return Ok(OutputSaveState::RecordedByUpload);
        };
        match save_state.wait_for(|state| !state.is_undecided()).await {
            Ok(decided) => Ok(decided.clone()),
            Err(_) => Err(JOB_ENDED_BEFORE_OUTPUT_REPORT.to_owned()),
        }
    }
}

pub(crate) struct UploadAssignment {
    pub job_id: String,
    pub project: ProjectId,
    pub id: Option<DispatchedJobId>,
    pub outputs_reported: OutputWatch,
}

pub(crate) struct EarlyInputDownload {
    pub pending: PendingJob,
    pub input_closure_set: StorePathInputClosureHashes,
    pub downloaded_probe_words: Vec<[u64; 2]>,
    pub transfer_stoppers: HashMap<String, oneshot::Sender<()>>,
}

const MAX_HELD_WORKER_MESSAGE_BYTES_PER_JOB: usize = 8 * 1024 * 1024;
const OWNERSHIP_ATTEMPTS: u32 = 3;
const TAKEOVER_DEADLINE_FALLBACK_DELAY: Duration = Duration::from_secs(60);
const STOPPED_EARLY_TRANSFER: &str = "The server ended the transfer because the worker canceled it or the early input download ended.";
const UNTRANSLATABLE_STORE_PATH: &str = "failed to translate the store path for the project";
const JOB_ENDED_BEFORE_OUTPUT_REPORT: &str = "The build job ended before the worker reported its outputs. The server does not record the uploaded output.";
pub(super) const UPLOAD_FROM_EARLIER_ASSIGNMENT: &str =
    "This upload was for an earlier assignment of this job. The server does not store it.";
const EARLY_UPLOAD_WITHOUT_ASSIGNMENT: &str = "The server has no record that this build started before the inputs were stored. Send outputs after the report for the build output.";
pub(super) const NODE_JOB_TAKEOVER_WAIT_ENDED_REFUSAL: &str =
    "the node job stopped waiting for its take-over after a server restart";

pub(crate) struct WaitingJob {
    attempt: ClusterAttemptId,
    deadline: Instant,
    pub(super) messages: Vec<ClientMessage>,
    total_message_bytes: usize,
    droppable_bytes: usize,
    dropped_log_bytes: usize,
    messages_over_budget: bool,
}

impl WaitingJob {
    fn into_messages_after_wait(self, job_id: &str) -> Vec<ClientMessage> {
        let mut messages = self.messages;
        if self.dropped_log_bytes > 0 {
            messages.push(ClientMessage::LogChunk {
                job_id: job_id.to_owned(),
                data: format!(
                    "\n[gradient] {} bytes of log dropped while the job waited for its other nodes\n",
                    self.dropped_log_bytes
                )
                .into_bytes()
                .into(),
            });
        }
        messages
    }
}

fn can_drop(msg: &ClientMessage) -> bool {
    matches!(
        msg,
        ClientMessage::LogChunk { .. }
            | ClientMessage::BuildProgress { .. }
            | ClientMessage::EvalProgress { .. }
    )
}

fn log_text_bytes(msg: &ClientMessage) -> usize {
    match msg {
        ClientMessage::LogChunk { data, .. } => data.len(),
        _ => 0,
    }
}

pub(crate) enum TakeOverWaitOffer {
    NotWaiting(Box<ClientMessage>),
    StoredForReplay,
    ByteBudgetExceeded {
        job_id: String,
        attempt: ClusterAttemptId,
        messages: Vec<ClientMessage>,
    },
}

#[derive(Clone, Default)]
pub(crate) struct ActiveJobs(
    Arc<gradient_util::sync::Mutex<HashMap<String, ActiveJob>>>,
    Arc<gradient_util::sync::Mutex<HashMap<String, ProjectId>>>,
    Arc<gradient_util::sync::Mutex<HashMap<String, WaitingJob>>>,
    Arc<gradient_util::sync::Mutex<HashMap<String, DispatchedJobId>>>,
    Arc<gradient_util::sync::Mutex<HashMap<String, EarlyInputDownload>>>,
    Arc<gradient_util::sync::Mutex<HashMap<String, DispatchedJobId>>>,
);

impl ActiveJobs {
    pub(crate) fn mark_waiting_for_takeover(&self, jobs: &[JobWaitingForNodes]) {
        let mut waiting = self.2.lock();
        for job in jobs {
            let deadline = job.deadline + TAKEOVER_DEADLINE_FALLBACK_DELAY;
            let wait = waiting
                .entry(job.job_id.clone())
                .or_insert_with(|| WaitingJob {
                    attempt: job.attempt,
                    deadline,
                    messages: Vec::new(),
                    total_message_bytes: 0,
                    droppable_bytes: 0,
                    dropped_log_bytes: 0,
                    messages_over_budget: false,
                });
            wait.attempt = job.attempt;
            wait.deadline = deadline;
        }
    }

    fn remove_matching_takeover_waits(
        &self,
        ends: impl Fn(&WaitingJob) -> bool,
    ) -> Vec<(String, Vec<ClientMessage>)> {
        let mut waiting = self.2.lock();
        let ended: Vec<String> = waiting
            .iter()
            .filter(|(_, wait)| ends(wait))
            .map(|(job_id, _)| job_id.clone())
            .collect();
        ended
            .into_iter()
            .filter_map(|job_id| {
                let wait = waiting.remove(&job_id)?;
                Some((job_id, wait.messages))
            })
            .collect()
    }

    pub(crate) fn offer_message_to_takeover(
        &self,
        msg: ClientMessage,
        frame_size: usize,
    ) -> TakeOverWaitOffer {
        let Some(job_id) = msg.job_id().map(str::to_owned) else {
            return TakeOverWaitOffer::NotWaiting(Box::new(msg));
        };
        let mut waiting = self.2.lock();
        let Some(wait) = waiting
            .get_mut(&job_id)
            .filter(|wait| !wait.messages_over_budget)
        else {
            return TakeOverWaitOffer::NotWaiting(Box::new(msg));
        };
        let message_bytes = frame_size + size_of::<ClientMessage>();
        let fits =
            wait.total_message_bytes + message_bytes <= MAX_HELD_WORKER_MESSAGE_BYTES_PER_JOB;
        if can_drop(&msg) {
            if !fits {
                wait.dropped_log_bytes += log_text_bytes(&msg);
                return TakeOverWaitOffer::StoredForReplay;
            }
            wait.droppable_bytes += message_bytes;
        } else if !fits {
            wait.dropped_log_bytes += wait.messages.iter().map(log_text_bytes).sum::<usize>();
            wait.messages.retain(|held| !can_drop(held));
            wait.total_message_bytes -= std::mem::take(&mut wait.droppable_bytes);
        }
        wait.messages.push(msg);
        wait.total_message_bytes += message_bytes;
        if wait.total_message_bytes <= MAX_HELD_WORKER_MESSAGE_BYTES_PER_JOB {
            return TakeOverWaitOffer::StoredForReplay;
        }
        wait.messages_over_budget = true;
        wait.total_message_bytes = 0;
        TakeOverWaitOffer::ByteBudgetExceeded {
            job_id,
            attempt: wait.attempt,
            messages: std::mem::take(&mut wait.messages),
        }
    }

    pub(crate) fn stop_takeover_wait(&self, job_id: &str) -> Option<WaitingJob> {
        self.2.lock().remove(job_id)
    }

    fn keeps_messages_for_replay(&self, job_id: &str) -> bool {
        self.2
            .lock()
            .get(job_id)
            .is_some_and(|wait| !wait.messages_over_budget)
    }

    pub(crate) fn insert_fetch(&self, fetch_id: String, project: ProjectId) {
        self.1.lock().insert(fetch_id, project);
    }

    pub(crate) fn fetch_project(&self, fetch_id: &str) -> Option<ProjectId> {
        self.1.lock().get(fetch_id).copied()
    }

    pub(crate) fn remove_fetch(&self, fetch_id: &str) -> Option<ProjectId> {
        self.1.lock().remove(fetch_id)
    }

    pub(crate) fn insert_early_download(&self, download_id: String, download: EarlyInputDownload) {
        self.4.lock().insert(download_id, download);
    }

    pub(crate) fn remove_early_download(&self, download_id: &str) -> bool {
        self.4.lock().remove(download_id).is_some()
    }

    pub(crate) fn remove_early_downloads(&self) -> Vec<String> {
        std::mem::take(&mut *self.4.lock()).into_keys().collect()
    }

    fn take_downloaded_probe_words(&self, download_id: &str) -> Vec<[u64; 2]> {
        self.4
            .lock()
            .get_mut(download_id)
            .map(|download| std::mem::take(&mut download.downloaded_probe_words))
            .unwrap_or_default()
    }

    fn insert_early_archive_transfer(
        &self,
        download_id: &str,
        store_path: String,
    ) -> Option<oneshot::Receiver<()>> {
        let mut downloads = self.4.lock();
        let stoppers = &mut downloads.get_mut(download_id)?.transfer_stoppers;
        stoppers.retain(|_, stopper| !stopper.is_closed());
        let (stopper, stopped) = oneshot::channel();
        stoppers.insert(store_path, stopper);
        Some(stopped)
    }

    fn stop_transfer(&self, download_id: &str, store_path: &str) {
        if let Some(download) = self.4.lock().get_mut(download_id) {
            download.transfer_stoppers.remove(store_path);
        }
    }

    pub(crate) fn read_access_project(&self, job_id: &str) -> Option<ProjectId> {
        self.session_project(job_id)
            .or_else(|| Some(self.4.lock().get(job_id)?.pending.project_id()))
    }

    pub(crate) fn insert(&self, job_id: String, job: ActiveJob) {
        self.0.lock().insert(job_id, job);
    }

    pub(crate) fn remove(&self, job_id: &str) -> Option<ActiveJob> {
        self.0.lock().remove(job_id)
    }

    pub(crate) fn mark_job_aborted(&self, job_id: &str) {
        if let Some(assignment_id) = self.assignment_id(job_id) {
            self.3.lock().insert(job_id.to_owned(), assignment_id);
        }
    }

    pub(crate) async fn remove_aborted_jobs(&self, scheduler: &Scheduler, peer_id: &str) {
        let aborted: Vec<(String, DispatchedJobId)> = self
            .3
            .lock()
            .iter()
            .map(|(job_id, assignment_id)| (job_id.clone(), *assignment_id))
            .collect();
        for (job_id, assignment_id) in aborted {
            if self.assignment_id(&job_id) == Some(assignment_id) {
                match scheduler
                    .owns_dispatch(peer_id, &job_id, assignment_id)
                    .await
                {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(_) => return,
                }
            }
            self.3.lock().remove(&job_id);
            self.remove_if_assignment_id(&job_id, assignment_id);
        }
    }

    pub(crate) fn remove_if_assignment_id(&self, job_id: &str, assignment_id: DispatchedJobId) {
        let mut jobs = self.0.lock();
        if jobs
            .get(job_id)
            .is_some_and(|job| job.assignment_id == assignment_id)
        {
            jobs.remove(job_id);
        }
    }

    pub(crate) fn for_assignment(
        &self,
        job_id: String,
        stated_assignment_id: &str,
        built_before_input_confirmation: bool,
    ) -> Result<UploadAssignment, UploadOutcome> {
        let jobs = self.0.lock();
        let Some(job) = jobs.get(&job_id) else {
            return match self.fetch_project(&job_id) {
                Some(project) if !built_before_input_confirmation => Ok(UploadAssignment {
                    job_id,
                    project,
                    id: None,
                    outputs_reported: OutputWatch::default(),
                }),
                _ => Err(UploadOutcome::Rejected {
                    reason: format!("This session does not run job {job_id}."),
                }),
            };
        };
        let sent_by_older_worker =
            stated_assignment_id.is_empty() && job.early_build_result.is_none();
        if !sent_by_older_worker && stated_assignment_id.parse() != Ok(job.assignment_id) {
            let reason = UPLOAD_FROM_EARLIER_ASSIGNMENT.to_owned();
            return Err(UploadOutcome::Retry { reason });
        }
        if built_before_input_confirmation && job.early_build_result.is_none() {
            let reason = EARLY_UPLOAD_WITHOUT_ASSIGNMENT.to_owned();
            return Err(UploadOutcome::EarlyUploadLimitReached { reason });
        }
        let outputs_reported = job
            .early_build_result
            .as_ref()
            .map(|result| (Arc::downgrade(result), result.subscribe()));
        Ok(UploadAssignment {
            job_id,
            project: job.pending.project_id(),
            id: Some(job.assignment_id),
            outputs_reported: OutputWatch(outputs_reported),
        })
    }

    pub(crate) fn record_waiting_uploads(&self, job_id: &str, assignment_id: DispatchedJobId) {
        if let Some(job) = self.0.lock().get(job_id)
            && job.assignment_id == assignment_id
            && let Some(result) = &job.early_build_result
        {
            result.record_by_upload();
        }
    }

    fn add_early_build_report(
        &self,
        job_id: &str,
        assignment_id: DispatchedJobId,
        report: WorkerBuildReport,
    ) -> Option<Arc<EarlyBuildResult>> {
        let result = self
            .0
            .lock()
            .get(job_id)
            .filter(|job| job.assignment_id == assignment_id)?
            .early_build_result
            .clone()?;
        result.add_report(report).then_some(result)
    }

    fn is_saved_with_build(&self, job_id: &str, stated_assignment_id: &str) -> bool {
        let Ok(stated) = stated_assignment_id.parse() else {
            return false;
        };
        let active = self
            .0
            .lock()
            .get(job_id)
            .is_some_and(|job| job.is_saved_with_build() && job.assignment_id == stated);
        active || self.5.lock().get(job_id) == Some(&stated)
    }

    fn remove_if_saved_with_build(
        &self,
        job_id: &str,
        stated_assignment_id: &str,
    ) -> Option<DispatchedJobId> {
        if !self.is_saved_with_build(job_id, stated_assignment_id) {
            return None;
        }
        let assignment_id = stated_assignment_id.parse().ok()?;
        self.remove_if_assignment_id(job_id, assignment_id);
        let mut saved = self.5.lock();
        if saved.get(job_id) == Some(&assignment_id) {
            saved.remove(job_id);
        }
        Some(assignment_id)
    }

    fn mark_saved_with_build(&self, jobs: Vec<(String, DispatchedJobId)>) {
        self.5.lock().extend(jobs);
    }

    fn build_job_assignment_id(&self, job_id: &str) -> Option<DispatchedJobId> {
        let active = self
            .0
            .lock()
            .get(job_id)
            .filter(|job| job.pending.derivation_build().is_some())
            .map(|job| job.assignment_id);
        active.or_else(|| self.5.lock().get(job_id).copied())
    }

    pub(crate) fn cancel_waiting_uploads(&self) {
        for job in self.0.lock().values_mut() {
            job.early_build_result = None;
        }
    }

    pub(crate) fn mark_cache_full(&self, job_id: &str, assignment_id: DispatchedJobId) {
        if let Some(job) = self.0.lock().get_mut(job_id)
            && job.assignment_id == assignment_id
        {
            job.cache_full_refusal = true;
        }
    }

    pub(crate) fn is_cache_full_refused(&self, job_id: &str) -> bool {
        self.0
            .lock()
            .get(job_id)
            .is_some_and(|job| job.cache_full_refusal)
    }

    pub(crate) fn contains(&self, job_id: &str) -> bool {
        self.0.lock().contains_key(job_id)
    }

    pub(crate) fn assignment_id(&self, job_id: &str) -> Option<DispatchedJobId> {
        self.0.lock().get(job_id).map(|a| a.assignment_id)
    }

    pub(crate) fn sent_with_compile_cache(&self, job_id: &str) -> bool {
        self.0
            .lock()
            .get(job_id)
            .and_then(|active| active.pending.derivation_build_job())
            .is_some_and(|(_, build)| build.job.build.compile_cache.is_some())
    }

    pub(crate) fn project(&self, job_id: &str) -> Option<ProjectId> {
        self.0.lock().get(job_id).map(|a| a.pending.project_id())
    }

    pub(crate) fn allows_project_credentials_and_privileged_actions(&self, job_id: &str) -> bool {
        self.0.lock().get(job_id).is_some_and(|job| {
            job.pending
                .allows_project_credentials_and_privileged_actions()
        })
    }

    pub(crate) fn session_project(&self, job_id: &str) -> Option<ProjectId> {
        self.project(job_id).or_else(|| self.fetch_project(job_id))
    }

    pub(in crate::handler) fn deriver_decision_for_job_upload(
        &self,
        job_id: &str,
        store_path: &str,
    ) -> Result<UploadedStorePathDeriverChoice, String> {
        let dispatched = self
            .0
            .lock()
            .get(job_id)
            .map(|active| match &active.pending {
                PendingJob::Compute(build) if build.derivation_build.is_some() => {
                    let outputs = &build.job.build.outputs;
                    if outputs.iter().any(|output| output.path == store_path) {
                        UploadedStorePathDeriverChoice::DispatchedBuildJobOutputDerivation {
                            dispatched_deriver_path: build.job.build.drv_path.clone(),
                        }
                    } else {
                        UploadedStorePathDeriverChoice::NoRecordedDeriver
                    }
                }
                PendingJob::Eval(_) | PendingJob::Compute(_) | PendingJob::Exec(_) => {
                    UploadedStorePathDeriverChoice::UseWorkerStatedDeriver
                }
            });
        match dispatched {
            Some(decision) => Ok(decision),
            None if self.fetch_project(job_id).is_some() => {
                Ok(UploadedStorePathDeriverChoice::UseWorkerStatedDeriver)
            }
            None => Err(format!("This session does not run job {job_id}.")),
        }
    }

    pub(crate) fn store_path_content_variant_reader_for_job(
        &self,
        job_id: &str,
        isolate_projects: bool,
    ) -> Option<StorePathContentVariantReader> {
        let reader = |pending: &PendingJob, input_closure_set: &StorePathInputClosureHashes| {
            let input_closure_set = input_closure_set.clone();
            match pending {
                PendingJob::Compute(compute) => match compute.derivation_build {
                    Some(shared_build) if !isolate_projects => {
                        StorePathContentVariantReader::SharedBuild(shared_build, input_closure_set)
                    }
                    _ => StorePathContentVariantReader::Project(compute.project_id),
                },
                PendingJob::Exec(exec) => StorePathContentVariantReader::ExecJob(
                    exec.project_id,
                    exec.spec.program.clone(),
                    input_closure_set,
                ),
                PendingJob::Eval(eval) if eval.job.hide_other_evaluations => {
                    StorePathContentVariantReader::UnapprovedForkEvaluation(
                        eval.project_id,
                        eval.evaluation_id,
                        input_closure_set,
                    )
                }
                PendingJob::Eval(eval) => StorePathContentVariantReader::EvaluationJob(
                    eval.project_id,
                    eval.evaluation_id,
                    input_closure_set,
                ),
            }
        };
        let active = self
            .0
            .lock()
            .get(job_id)
            .map(|active| reader(&active.pending, &active.input_closure_set));
        active
            .or_else(|| {
                self.fetch_project(job_id)
                    .map(StorePathContentVariantReader::Project)
            })
            .or_else(|| {
                let downloads = self.4.lock();
                let download = downloads.get(job_id)?;
                Some(reader(&download.pending, &download.input_closure_set))
            })
    }

    fn job_nar_read_target(
        &self,
        job_id: &str,
        isolate_projects: bool,
    ) -> Option<(StorePathContentVariantReader, Option<ProjectId>)> {
        let reader = self.store_path_content_variant_reader_for_job(job_id, isolate_projects)?;
        Some((reader, self.read_access_project(job_id)))
    }

    pub(crate) fn take_drv_probe_words(&self, job_id: &str) -> Vec<[u64; 2]> {
        self.0
            .lock()
            .get_mut(job_id)
            .map(|active| std::mem::take(&mut active.drv_probe_words))
            .unwrap_or_default()
    }

    pub(crate) fn clear_cached_input_closure_set(&self, job_id: &str) {
        if let Some(active) = self.0.lock().get_mut(job_id) {
            active.input_closure_set = StorePathInputClosureHashes::default();
        }
    }

    pub(crate) fn build(&self, job_id: &str) -> Option<DerivationBuildId> {
        self.0.lock().get(job_id)?.pending.derivation_build()
    }

    pub(crate) fn unapproved_fork_evaluation_id(&self, job_id: &str) -> Option<EvaluationId> {
        match &self.0.lock().get(job_id)?.pending {
            PendingJob::Eval(j) if j.job.hide_other_evaluations => Some(j.evaluation_id),
            _ => None,
        }
    }

    pub(crate) fn eval(&self, job_id: &str) -> Option<(EvaluationId, Option<TaskId>)> {
        match &self.0.lock().get(job_id)?.pending {
            PendingJob::Eval(j) => Some((j.evaluation_id, j.task_id)),
            PendingJob::Compute(_) | PendingJob::Exec(_) => None,
        }
    }

    pub(crate) fn exec_attempt(
        &self,
        job_id: &str,
    ) -> Option<gradient_types::ids::ExecJobAttemptId> {
        match &self.0.lock().get(job_id)?.pending {
            PendingJob::Exec(j) => j.assignment.as_ref().map(|a| a.attempt),
            PendingJob::Eval(_) | PendingJob::Compute(_) => None,
        }
    }

    pub(crate) fn attempt(&self, job_id: &str) -> Option<gradient_types::ids::ClusterAttemptId> {
        self.0.lock().get(job_id)?.cluster
    }

    pub(crate) fn remove_attempt(
        &self,
        attempt: gradient_types::ids::ClusterAttemptId,
    ) -> Vec<String> {
        let mut jobs = self.0.lock();
        let members: Vec<String> = jobs
            .iter()
            .filter(|(_, job)| job.cluster == Some(attempt))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &members {
            jobs.remove(id);
        }
        members
    }

    pub(crate) fn reattach(&self, reattached: &[Reattached]) {
        let mut jobs = self.0.lock();
        for job in reattached {
            jobs.insert(
                job.job_id.clone(),
                ActiveJob {
                    assignment_id: job.assignment_id,
                    pending: job.job.clone(),
                    cluster: job.cluster,
                    input_closure_set: Default::default(),
                    drv_probe_words: Vec::new(),
                    cache_full_refusal: false,
                    early_build_result: None,
                },
            );
        }
    }

    pub(crate) fn pending(&self) -> Vec<gradient_scheduler::jobs::Reattached> {
        self.0
            .lock()
            .iter()
            .filter(|(_, job)| !job.is_saved_with_build())
            .map(|(id, job)| gradient_scheduler::jobs::Reattached {
                job_id: id.clone(),
                assignment_id: job.assignment_id,
                job: job.pending.clone(),
                cluster: job.cluster,
            })
            .collect()
    }
}

fn parsed_assignment_ids(peer_id: &str, assignments: &[RunningAssignment]) -> Vec<DispatchedJobId> {
    assignments
        .iter()
        .filter_map(|a| match a.assignment_id.parse() {
            Ok(id) => Some(id),
            Err(_) => {
                warn!(%peer_id, assignment_id = %a.assignment_id, "RunningJobs lists an unparsable assignment id");
                None
            }
        })
        .collect()
}

impl From<HashMap<String, ActiveJob>> for ActiveJobs {
    fn from(jobs: HashMap<String, ActiveJob>) -> Self {
        Self(
            Arc::new(gradient_util::sync::Mutex::new(jobs)),
            Arc::default(),
            Arc::default(),
            Arc::default(),
            Arc::default(),
            Arc::default(),
        )
    }
}

pub(super) struct InboundContext<'a> {
    pub writer: &'a ProtoWriter,
    pub handles: &'a SessionHandles,
    pub scheduler: &'a Arc<Scheduler>,
    pub peer_id: &'a str,
    pub limits: &'a ConnectionLimits,
    pub active: &'a ActiveJobs,
    pub job_events: &'a JobEvents,
    pub logs: &'a LogLane,
    pub dialed: Option<&'a DialedSession>,
    pub registration: Option<&'a CoreRegistration>,
    pub worker_store_path_bloom_filter_chunk_collector:
        &'a mut WorkerStorePathBloomFilterChunkCollector,
}

impl<'a> InboundContext<'a> {
    pub async fn handle_frame_with_size(
        &mut self,
        msg: ClientMessage,
        frame_size: usize,
        uploads: &mut UploadSession,
    ) -> bool {
        match self.active.offer_message_to_takeover(msg, frame_size) {
            TakeOverWaitOffer::NotWaiting(msg) => {
                let message_size = frame_size + size_of::<ClientMessage>();
                Box::pin(self.handle_message_with_size(*msg, message_size, uploads)).await
            }
            TakeOverWaitOffer::StoredForReplay => true,
            TakeOverWaitOffer::ByteBudgetExceeded {
                job_id,
                attempt,
                messages,
            } => {
                warn!(peer_id = %self.peer_id, %job_id, %attempt, held = messages.len(), "Messages that a worker sent for a node job exceeded the amount that the server can hold during the wait of that job for takeover. The server can abort the node.");
                self.refuse_kept_messages(&job_id, messages).await;
                self.scheduler.abort_reconnecting_attempt(attempt).await;
                true
            }
        }
    }

    pub async fn handle(&mut self, msg: ClientMessage, uploads: &mut UploadSession) -> bool {
        self.handle_message_with_size(msg, size_of::<ClientMessage>(), uploads)
            .await
    }

    async fn handle_message_with_size(
        &mut self,
        msg: ClientMessage,
        message_size: usize,
        uploads: &mut UploadSession,
    ) -> bool {
        trace!(variant = msg.variant_name(), "received client message");
        if let ClientMessage::JobUpdate {
            job_id,
            update_number,
            ..
        } = &msg
            && *update_number != 0
        {
            match self.owns_handed_dispatch(job_id).await {
                Ok(true) => {}
                Ok(false) => return self.stop_job_not_held_by_session(job_id).await,
                Err(error) => {
                    warn!(peer_id = %self.peer_id, %job_id, %error, "The scheduler did not indicate whether the worker can run this job. The session closed so the worker could resend the job update.");
                    return false;
                }
            }
        }
        let Some((msg, mapper)) = self.admit(msg).await else {
            return true;
        };
        match msg {
            unexpected @ (ClientMessage::InitConnection { .. }
            | ClientMessage::ReauthRequest
            | ClientMessage::AuthResponse { .. }
            | ClientMessage::SupportedVmKinds { .. }
            | ClientMessage::AddedWorkers { .. }) => {
                send_error(
                    self.writer,
                    400,
                    format!("unexpected {}", unexpected.variant_name()),
                )
                .await;
                false
            }
            ClientMessage::Reject { code, reason } => {
                info!(peer_id = %self.peer_id, code, %reason, "peer rejected connection");
                false
            }
            ClientMessage::WorkerCapabilities {
                architectures,
                system_features,
                max_concurrent_builds,
                cpu_count,
                ram_total_mb,
                cpu_core_score,
                zone,
                endpoint,
                build_cores,
                exec,
            } => {
                self.on_worker_capabilities(WorkerCapabilities {
                    architectures,
                    system_features,
                    max_concurrent_builds,
                    cpu_count,
                    ram_total_mb,
                    cpu_core_score,
                    zone,
                    endpoint,
                    build_cores,
                    exec: exec.map(|inventory| *inventory),
                })
                .await;
                true
            }
            ClientMessage::WorkerMetrics {
                cpu_usage_pct,
                ram_free_mb,
                disk_speed_mbps,
                upload_speed_mbps,
                download_speed_mbps,
                build_peak_ram_mb,
                lifetime_left_secs,
                exec,
                running_build_cpu_ram_samples,
                disk_space,
            } => {
                self.spawn_worker_metrics(WorkerMetrics {
                    cpu_usage_pct,
                    ram_free_mb,
                    disk_speed_mbps,
                    upload_speed_mbps,
                    download_speed_mbps,
                    build_peak_ram_mb,
                    running_build_cpu_ram_samples,
                    disk_space,
                    exits_at: lifetime_left_secs
                        .map(|secs| Instant::now() + std::time::Duration::from_secs(secs)),
                    exec: exec.map(|inventory| *inventory),
                });
                true
            }
            ClientMessage::RequestJob { kind } => {
                if self.writer.version() < gradient_wire::JOB_LIMITS_SINCE {
                    self.scheduler
                        .record_legacy_request_job(self.peer_id, kind)
                        .await;
                }
                true
            }
            ClientMessage::ClusterSignal {
                attempt,
                to,
                payload,
            } => {
                self.scheduler
                    .forward_cluster_signal(self.peer_id, &attempt, to, payload.into())
                    .await;
                true
            }
            ClientMessage::AssignJobResponse {
                job_id,
                accepted,
                reason,
                endpoint,
                job_limit_exceeded,
            } => {
                self.on_assign_job_response(
                    job_id,
                    accepted,
                    reason,
                    endpoint,
                    job_limit_exceeded,
                    uploads,
                )
                .await;
                true
            }
            ClientMessage::JobUpdate {
                job_id,
                assignment_id,
                update,
                update_number,
            } => {
                if self.active.is_saved_with_build(&job_id, &assignment_id) {
                    return true;
                }
                let (update, finished_result) = match update {
                    JobUpdateKind::EarlyBuildOutput {
                        outputs,
                        metrics,
                        inputs,
                    } => {
                        let report = WorkerBuildReport {
                            outputs,
                            metrics,
                            inputs,
                            received_at: gradient_types::now(),
                        };
                        let result = assignment_id.parse().ok().and_then(|assignment_id| {
                            self.active
                                .add_early_build_report(&job_id, assignment_id, report)
                        });
                        (JobUpdateKind::Stage(BuildStage::Upload), result)
                    }
                    update => (update, None),
                };
                if update_number == 0 {
                    let succeeded = match update {
                        JobUpdateKind::Stage(BuildStage::Upload) => Some(true),
                        JobUpdateKind::EarlyBuildFailed => Some(false),
                        _ => None,
                    };
                    if let Some(succeeded) = succeeded
                        && let Ok(assignment_id) = assignment_id.parse()
                        && self
                            .scheduler
                            .build_ended_before_commit(
                                self.peer_id,
                                &job_id,
                                assignment_id,
                                succeeded,
                            )
                            .await
                    {
                        if let Some(result) = finished_result {
                            self.scheduler
                                .outputs_saved_before_inputs(
                                    self.peer_id,
                                    &job_id,
                                    assignment_id,
                                    result,
                                )
                                .await;
                        }
                        return true;
                    }
                    match self.owned(&job_id, &assignment_id).await {
                        Ok(Some(_)) => {}
                        Ok(None) => return true,
                        Err(_) => return false,
                    }
                }
                trace!(peer_id = %self.peer_id, %job_id, update = update.variant_name(), "JobUpdate");
                let reported_outputs = matches!(update, JobUpdateKind::BuildOutput { .. })
                    .then(|| (job_id.clone(), assignment_id.parse()));
                self.on_job_update(job_id, update, update_number, message_size)
                    .await;
                if let Some((job_id, Ok(assignment_id))) = reported_outputs {
                    self.active.record_waiting_uploads(&job_id, assignment_id);
                }
                true
            }
            ClientMessage::BuildProgress {
                job_id,
                assignment_id,
                build_id,
                phase,
                bytes_done,
                bytes_total,
                paths_done,
                paths_total,
            } => {
                if !self.active.is_saved_with_build(&job_id, &assignment_id)
                    && self.owns(&job_id, &assignment_id).await
                {
                    let progress = BuildProgress {
                        phase: build_progress_phase(phase),
                        bytes_done,
                        bytes_total,
                        paths_done,
                        paths_total,
                    };
                    self.on_build_progress(&job_id, &build_id, progress);
                }
                true
            }
            ClientMessage::EvalProgress {
                job_id,
                assignment_id,
                progress,
            } => {
                if self.owns(&job_id, &assignment_id).await {
                    self.on_eval_progress(&job_id, progress);
                }
                true
            }
            ClientMessage::JobCompleted {
                job_id,
                assignment_id,
                spans,
                elapsed_ms,
            } => {
                let report = ReportedTimeline::received(spans, elapsed_ms);
                self.forget_uploads(&job_id, assignment_id.parse().ok(), uploads)
                    .await;
                let logs_flushed = self.logs.finished(self.log_target(&job_id));
                if let Some(saved) = self
                    .active
                    .remove_if_saved_with_build(&job_id, &assignment_id)
                {
                    self.scheduler.handle_saved_build_completed(saved, report);
                    return true;
                }
                let assignment_id = match self.owned_final_job(&job_id, &assignment_id).await {
                    Ok(Some(assignment_id)) => assignment_id,
                    Ok(None) => return true,
                    Err(_) => return false,
                };
                self.scheduler
                    .release_worker_slot(self.peer_id, &job_id, assignment_id, true)
                    .await;
                let event = JobEvent::Completed {
                    job_id,
                    assignment_id,
                    report,
                };
                self.job_events.push_final_report(event, logs_flushed).await;
                true
            }
            ClientMessage::JobFailed {
                job_id,
                assignment_id,
                error,
                kind,
                missing_paths,
                spans,
                elapsed_ms,
                metrics,
            } => {
                let report = ReportedTimeline::received(spans, elapsed_ms);
                self.forget_uploads(&job_id, assignment_id.parse().ok(), uploads)
                    .await;
                let logs_flushed = self.logs.finished(self.log_target(&job_id));
                if let Some(saved) = self
                    .active
                    .remove_if_saved_with_build(&job_id, &assignment_id)
                {
                    self.scheduler.handle_saved_build_completed(saved, report);
                    return true;
                }
                let assignment_id = match self.owned_final_job(&job_id, &assignment_id).await {
                    Ok(Some(assignment_id)) => assignment_id,
                    Ok(None) => return true,
                    Err(_) => return false,
                };
                let kind = failure_kind_to_act_on(
                    kind,
                    self.active.is_cache_full_refused(&job_id),
                    self.writer.version(),
                );
                if self.scheduler.cluster_member_released(&job_id).await {
                    self.active.remove_if_assignment_id(&job_id, assignment_id);
                    info!(peer_id = %self.peer_id, %job_id, %error, "waiting cluster member released before its start");
                } else {
                    self.scheduler
                        .release_worker_slot(self.peer_id, &job_id, assignment_id, false)
                        .await;
                    warn!(peer_id = %self.peer_id, %job_id, %error, ?kind, phases = report.spans.len(), "job failed");
                    let event = JobEvent::Failed {
                        job_id,
                        assignment_id,
                        failure: Failure {
                            error,
                            kind,
                            missing_paths,
                        },
                        metrics,
                        report,
                    };
                    self.job_events.push_final_report(event, logs_flushed).await;
                }
                true
            }
            ClientMessage::Draining => {
                self.on_draining().await;
                true
            }
            ClientMessage::NarRequest { job_id, paths } => {
                if let Some(mapper) = mapper {
                    let requests = paths.into_iter().map(|path| (path, None)).collect();
                    self.spawn_nar_archive_sends(&job_id, requests, &mapper);
                }
                true
            }
            ClientMessage::NarBatchRequest {
                job_id,
                paths,
                request_id,
            } => {
                if let Some(mapper) = mapper {
                    self.on_nar_batch_request(job_id, paths, request_id, mapper)
                        .await;
                }
                true
            }
            ClientMessage::NarRequestResume {
                job_id,
                store_path,
                received_bytes,
                stream_token,
            } => {
                if let Some(mapper) = mapper {
                    let resume = NarStreamResume {
                        received_bytes,
                        stream_token,
                    };
                    let requests = vec![(store_path, Some(resume))];
                    self.spawn_nar_archive_sends(&job_id, requests, &mapper);
                }
                true
            }
            ClientMessage::EvalCachePull {
                job_id,
                fingerprint,
                applied,
            } => {
                self.spawn_eval_cache_answer(job_id, fingerprint, applied);
                true
            }
            ClientMessage::EvalSourceReady {
                job_id,
                store_path,
                fingerprint,
            } => {
                if self.owns_split_member(&job_id).await.unwrap_or(false) {
                    handle_eval_source_ready(
                        self.scheduler,
                        self.peer_id,
                        job_id,
                        store_path,
                        fingerprint,
                    )
                    .await;
                }
                true
            }
            ClientMessage::EvalShardsPlanned { job_id, shards } => {
                match self.owns_split_member(&job_id).await {
                    Ok(true) => handle_eval_shards_planned(self.scheduler, job_id, shards).await,
                    Ok(false) => {}
                    Err(_) => return false,
                }
                true
            }
            ClientMessage::EvalShardRequest {
                job_id,
                have_source,
                finished,
                held,
            } => {
                let assignment = self.active.assignment_id(&job_id);
                match (self.owns_split_member(&job_id).await, assignment) {
                    (Ok(true), Some(assignment)) => {
                        self.queue_owned_split_member_finished_shard_hold_unapplied_finished_shards_and_spawn_answer_task(
                            job_id, assignment, have_source, finished, held,
                        )
                        .await;
                    }
                    (Ok(_), _) => {
                        send_reply(self.writer, job_id, EvalShardOutcome::Finished).await;
                    }
                    (Err(_), _) => return false,
                }
                true
            }
            msg @ (ClientMessage::CacheQuery { .. }
            | ClientMessage::QueryKnownDerivations { .. }) => {
                self.rpc().spawn_query_answer(msg);
                true
            }
            ClientMessage::ImportRequest {
                job_id,
                request_id,
                drv_paths,
            } => {
                let owned = self.owns_handed_dispatch(&job_id).await.unwrap_or(false);
                match self.active.eval(&job_id) {
                    Some((evaluation, _)) if owned => {
                        self.job_events
                            .push(JobEvent::ImportRequest {
                                job_id,
                                evaluation,
                                request_id,
                                drv_paths,
                            })
                            .await;
                    }
                    _ => {
                        let request = ClientMessage::ImportRequest {
                            job_id,
                            request_id,
                            drv_paths,
                        };
                        refuse(
                            self.writer,
                            &request,
                            "the session does not run the evaluation",
                        )
                        .await;
                    }
                }
                true
            }
            ClientMessage::InputRequest {
                job_id,
                request_id,
                request,
            } => {
                let owned = self.owns_handed_dispatch(&job_id).await.unwrap_or(false);
                if owned && self.active.eval(&job_id).is_some() {
                    self.job_events
                        .push(JobEvent::InputRequest {
                            job_id,
                            request_id,
                            request,
                        })
                        .await;
                } else {
                    let request = ClientMessage::InputRequest {
                        job_id,
                        request_id,
                        request,
                    };
                    refuse(
                        self.writer,
                        &request,
                        "the session does not run the evaluation",
                    )
                    .await;
                }
                true
            }
            ClientMessage::InputFetched { fetch_id, outcome } => {
                if self.active.remove_fetch(&fetch_id).is_some() {
                    self.job_events
                        .push(JobEvent::InputFetched { fetch_id, outcome })
                        .await;
                } else {
                    warn!(peer_id = %self.peer_id, %fetch_id, "answer for an input fetch this session does not run");
                }
                true
            }
            ClientMessage::EarlyInputsDownloaded { download_id } => {
                let present = self.active.take_downloaded_probe_words(&download_id);
                self.scheduler
                    .add_present_paths(self.peer_id, present)
                    .await;
                true
            }
            ClientMessage::CancelNarTransfer { job_id, store_path } => {
                self.active.stop_transfer(&job_id, &store_path);
                true
            }
            ClientMessage::EarlyInputsDropped { download_id } => {
                if self.active.remove_early_download(&download_id) {
                    self.scheduler
                        .drop_early_download(self.peer_id, download_id)
                        .await;
                }
                true
            }
            ClientMessage::InputFetchProgress {
                fetch_id,
                bytes_done,
                bytes_total,
            } => {
                if self.active.fetch_project(&fetch_id).is_some() {
                    let scheduler = Arc::clone(self.scheduler);
                    let peer_id = self.peer_id.to_owned();
                    self.handles.db.shutdown.spawn(async move {
                        scheduler
                            .handle_input_fetch_progress(
                                &peer_id,
                                &fetch_id,
                                bytes_done,
                                bytes_total,
                            )
                            .await;
                    });
                }
                true
            }
            ClientMessage::EvalMessage {
                job_id,
                level,
                source,
                message,
            } => {
                self.on_eval_message(job_id, level, source, message).await;
                true
            }
            ClientMessage::UploadRequest {
                job_id,
                assignment_id,
                built_before_input_confirmation,
                request_id,
                object,
                size,
            } => {
                match self.active.for_assignment(
                    job_id,
                    &assignment_id,
                    built_before_input_confirmation,
                ) {
                    Ok(assignment) => {
                        self.on_assigned_upload_request(
                            assignment, request_id, object, size, uploads,
                        )
                        .await;
                    }
                    Err(refusal) => self.settle(request_id, refusal).await,
                }
                true
            }
            ClientMessage::UploadCancel { request_id } => {
                self.on_upload_cancel(request_id, uploads).await;
                true
            }
            ClientMessage::UploadFinished {
                request_id,
                metadata,
            } => {
                self.on_upload_finished(request_id, metadata, uploads).await;
                true
            }
            ClientMessage::UploadChunk {
                request_id,
                data,
                offset,
                is_final,
            } => {
                self.on_upload_chunk(request_id, offset, &data, is_final, uploads)
                    .await;
                true
            }
            ClientMessage::UploadOutputs {
                job_id,
                assignment_id,
                built_before_input_confirmation,
                request_id,
                nars,
            } => {
                if let Some(mapper) = mapper {
                    let assignment = self.active.for_assignment(
                        job_id,
                        &assignment_id,
                        built_before_input_confirmation,
                    );
                    self.on_upload_outputs(assignment, request_id, nars, mapper, uploads)
                        .await;
                }
                true
            }
            ClientMessage::LogChunk { job_id, data } => {
                self.on_log_chunk(&job_id, &data).await;
                true
            }
            ClientMessage::RunningJobs { assignments } => self.on_running_jobs(assignments).await,
            ClientMessage::JobPhase {
                job_id,
                name,
                payload,
                finish_on_abort,
            } => {
                self.on_job_phase(job_id, name, payload, finish_on_abort)
                    .await;
                true
            }
            ClientMessage::GuestChannelData { channel_id, data } => {
                self.scheduler
                    .guest_channels
                    .deliver(self.peer_id, channel_id, data);
                true
            }
            ClientMessage::CloseGuestChannel {
                channel_id,
                exit_code,
                message,
            } => {
                self.scheduler.guest_channels.closed_by_worker(
                    self.peer_id,
                    channel_id,
                    exit_code,
                    message,
                );
                true
            }
            ClientMessage::VmState { vm, state, job_id } => {
                self.handles
                    .db
                    .events
                    .publish(super::vm_state::vm_state_changed(
                        self.peer_id,
                        vm,
                        state,
                        job_id.as_deref().filter(|job| self.active.contains(job)),
                    ));
                true
            }
            ClientMessage::SshHostKeyObservations {
                assignment,
                observations,
            } => {
                self.on_ssh_host_key_observations(&assignment, &observations)
                    .await;
                true
            }
            ClientMessage::WorkerLocalStoreBloomFilterChunk {
                bit_count,
                probe_count,
                offset,
                bits,
                is_final,
            } => {
                self.add_local_store_bloom_filter_chunk_to_collector_and_send_complete_filter_to_scheduler(
                    BloomFilterBitArrayChunk {
                        bit_count,
                        probe_count,
                        offset,
                        bits,
                        is_final,
                    },
                )
                .await;
                true
            }
            ClientMessage::ExecMetrics { job_id, metrics } => {
                self.on_exec_metrics(job_id, metrics).await;
                true
            }
            ClientMessage::JobLimit { kind, limit } => {
                self.scheduler
                    .update_job_limit(self.peer_id, kind, limit)
                    .await;
                true
            }
        }
    }

    async fn add_local_store_bloom_filter_chunk_to_collector_and_send_complete_filter_to_scheduler(
        &mut self,
        chunk: BloomFilterBitArrayChunk,
    ) {
        match self
            .worker_store_path_bloom_filter_chunk_collector
            .add_chunk_and_return_complete_filter_if_final_chunk(chunk)
        {
            Ok(Some(filter)) => {
                self.scheduler
                    .set_worker_local_store_bloom_filter(self.peer_id, filter)
                    .await;
            }
            Ok(None) => {}
            Err(reason) => {
                warn!(peer_id = %self.peer_id, %reason, "Rejected a chunk of the summary of the worker store. Discarded the chunks received so far.");
            }
        }
    }

    async fn on_job_phase(
        &self,
        job_id: String,
        name: String,
        payload: Vec<u8>,
        finish_on_abort: bool,
    ) {
        if let Err(reason) = check_phase(&name, &payload) {
            warn!(peer_id = %self.peer_id, %job_id, %reason, "phase of the program dropped");
            return;
        }
        if self.active.exec_attempt(&job_id).is_none()
            || !self.owns_handed_dispatch(&job_id).await.unwrap_or(false)
        {
            warn!(peer_id = %self.peer_id, %job_id, "phase for an exec job this session does not run");
            return;
        }
        self.job_events
            .push(JobEvent::Phase {
                job_id,
                name,
                payload,
                finish_on_abort,
            })
            .await;
    }

    async fn on_exec_metrics(&self, job_id: String, metrics: ExecMetrics) {
        if self.active.exec_attempt(&job_id).is_none()
            || !self.owns_handed_dispatch(&job_id).await.unwrap_or(false)
        {
            debug!(peer_id = %self.peer_id, %job_id, "usage window discarded: no exec job for this session");
            return;
        }
        self.job_events
            .push(JobEvent::ExecUsageWindow { job_id, metrics })
            .await;
    }

    fn project_for_reported_assignment(
        &self,
        assignment: &gradient_wire::messages::WorkerReportAssignment,
    ) -> Option<ProjectId> {
        use gradient_wire::messages::WorkerReportAssignment;
        match assignment {
            WorkerReportAssignment::Job { job_id } => self.active.project(job_id),
            WorkerReportAssignment::Fetch { fetch_id } => self.active.fetch_project(fetch_id),
        }
    }

    async fn on_ssh_host_key_observations(
        &self,
        assignment: &gradient_wire::messages::WorkerReportAssignment,
        observations: &[gradient_wire::messages::GitSshHostKeyObservation],
    ) {
        let Some(project) = self.project_for_reported_assignment(assignment) else {
            return;
        };
        if let Err(error) =
            gradient_db::project_ssh_host_keys::apply_project_ssh_host_key_observations(
                &self.handles.db.worker_db,
                project,
                observations,
            )
            .await
        {
            warn!(peer_id = %self.peer_id, %project, %error, "Failed to save the reported host key");
        }
    }

    async fn admit(&self, msg: ClientMessage) -> Option<(ClientMessage, Option<StorePathMapper>)> {
        let project = match &msg {
            ClientMessage::SshHostKeyObservations { assignment, .. } => {
                if self.project_for_reported_assignment(assignment).is_none() {
                    warn!(peer_id = %self.peer_id, ?assignment, "Host key report for an assignment this session does not run. Dropped.");
                    return None;
                }
                None
            }
            ClientMessage::InputFetched { fetch_id, .. } => self.active.fetch_project(fetch_id),
            ClientMessage::JobUpdate { job_id, .. }
            | ClientMessage::JobFailed { job_id, .. }
            | ClientMessage::EvalCachePull { job_id, .. }
            | ClientMessage::EvalSourceReady { job_id, .. }
            | ClientMessage::ImportRequest { job_id, .. }
            | ClientMessage::InputRequest { job_id, .. }
            | ClientMessage::UploadRequest { job_id, .. }
            | ClientMessage::UploadOutputs { job_id, .. } => {
                let project = self.active.session_project(job_id);
                if project.is_none() {
                    refuse(self.writer, &msg, "the job does not resolve to a project").await;
                    return None;
                }
                project
            }
            ClientMessage::NarRequest { job_id, .. }
            | ClientMessage::NarBatchRequest { job_id, .. }
            | ClientMessage::NarRequestResume { job_id, .. } => {
                let project = self.active.read_access_project(job_id);
                if project.is_none() {
                    refuse(self.writer, &msg, "the job does not resolve to a project").await;
                    return None;
                }
                project
            }
            _ => None,
        };
        let Some(project) = project else {
            return Some((msg, None));
        };
        let mapper = match self.handles.db.project_mapper(project).await {
            Ok(mapper) => mapper,
            Err(e) => {
                self.on_refuse(&msg, unmapped_project(&e)).await;
                return None;
            }
        };
        match inbound_message(msg.clone(), &mapper) {
            Ok(mapped) => Some((mapped, Some(mapper))),
            Err(e) => {
                self.on_refuse(&msg, e.to_string()).await;
                None
            }
        }
    }

    async fn on_refuse(&self, msg: &ClientMessage, reason: String) {
        refuse(self.writer, msg, &reason).await;
        let ClientMessage::JobUpdate {
            job_id,
            assignment_id,
            update,
            update_number,
        } = msg
        else {
            return;
        };
        let reason_size = reason.len();
        let rejected = JobEvent::ResultRejected {
            job_id: job_id.clone(),
            reason,
        };
        if *update_number != 0 {
            let applied = self
                .job_events
                .push_budgeted_report(rejected, reason_size)
                .await;
            self.ack_after_save_or_refusal(job_id.clone(), *update_number, applied);
        } else if matches!(
            update,
            JobUpdateKind::EvalResult { .. }
                | JobUpdateKind::SbomEvalReport(_)
                | JobUpdateKind::FetchResult { .. }
        ) && self.owns(job_id, assignment_id).await
        {
            self.job_events.push(rejected).await;
        }
    }

    async fn stop_job_not_held_by_session(&self, job_id: &str) -> bool {
        warn!(peer_id = %self.peer_id, %job_id, "The worker sent an update for a job that the current session doesn't run. The server instructed the worker to abort that job.");
        let abort = ServerMessage::AbortJob {
            job_id: job_id.to_owned(),
            reason: "The worker does not hold this job in the current session.".into(),
        };
        send_server_msg(self.writer, &abort).await.is_ok()
    }

    fn ack_after_save_or_refusal(
        &self,
        job_id: String,
        update_number: u64,
        saved_or_refused: oneshot::Receiver<()>,
    ) {
        let writer = self.writer.clone();
        let port = self
            .registration
            .map(|registration| Arc::clone(&registration.port));
        self.handles.db.shutdown.spawn(async move {
            if saved_or_refused.await.is_err() {
                if let Some(port) = port {
                    port.signal(SessionSignal::Close {
                        reason: "The server did not save the job update. The session closed. The worker can send the update again after reconnect.".into(),
                    });
                }
                return;
            }
            let acknowledged = ServerMessage::JobUpdateAcknowledged {
                job_id,
                update_number,
            };
            while writer.send_msg(&acknowledged).await == Err(SendError::Stalled) {}
        });
    }

    async fn on_job_update(
        &self,
        job_id: String,
        update: JobUpdateKind,
        update_number: u64,
        message_size: usize,
    ) {
        let started_build_log = match update {
            JobUpdateKind::Building { .. } => self.log_target(&job_id),
            _ => None,
        };
        let event = JobEvent::Update {
            job_id: job_id.clone(),
            update,
        };
        if let Some(target) = started_build_log {
            let applied = self.job_events.push_awaited(event).await;
            self.logs.after(target, applied);
        } else if update_number != 0 {
            let applied = self
                .job_events
                .push_budgeted_report(event, message_size)
                .await;
            self.ack_after_save_or_refusal(job_id, update_number, applied);
        } else {
            self.job_events.push(event).await;
        }
    }

    async fn owns_assignment(
        &self,
        job_id: &str,
        assignment_id: DispatchedJobId,
    ) -> anyhow::Result<bool> {
        let mut attempts_left = OWNERSHIP_ATTEMPTS;
        loop {
            attempts_left -= 1;
            if let Some(registration) = self.registration {
                Box::pin(registration.register_if_core_changed(self.active)).await?;
            }
            let asked_core = self.scheduler.published_core_id();
            let answer = self
                .scheduler
                .owns_dispatch(self.peer_id, job_id, assignment_id)
                .await;
            let Some(registration) = self.registration.filter(|_| attempts_left > 0) else {
                return answer;
            };
            match answer {
                Ok(owned) if owned || registration.is_current() => return Ok(owned),
                Ok(_) => {}
                Err(error) => {
                    warn!(peer_id = %self.peer_id, %job_id, %error, "The scheduler did not say whether the worker runs this job. The session asks again when the scheduler is back.");
                    self.scheduler.wait_for_other_core(asked_core).await;
                }
            }
        }
    }

    async fn owned(&self, job_id: &str, reported: &str) -> anyhow::Result<Option<DispatchedJobId>> {
        if let Ok(assignment_id) = reported.parse::<DispatchedJobId>()
            && self
                .owns_assignment(job_id, assignment_id)
                .await
                .inspect_err(|error| {
                    warn!(peer_id = %self.peer_id, %job_id, %error, "The scheduler is not available. The session closes so that the worker can report the job again.");
                })?
        {
            return Ok(Some(assignment_id));
        }

        warn!(peer_id = %self.peer_id, %job_id, reported, "report from another dispatch; dropped");
        Ok(None)
    }

    async fn owned_final_job(
        &self,
        job_id: &str,
        reported: &str,
    ) -> anyhow::Result<Option<DispatchedJobId>> {
        let owned = self.owned(job_id, reported).await?;
        if owned.is_some() && self.active.assignment_id(job_id) != owned {
            warn!(peer_id = %self.peer_id, %job_id, reported, "A worker sent a final report for a job that this session doesn't hold. The server ignored that report.");
            return Ok(None);
        }

        Ok(owned)
    }

    async fn owns(&self, job_id: &str, reported: &str) -> bool {
        matches!(self.owned(job_id, reported).await, Ok(Some(_)))
    }

    async fn owns_handed_dispatch(&self, job_id: &str) -> anyhow::Result<bool> {
        match self.active.assignment_id(job_id) {
            Some(assignment_id) => self.owns_assignment(job_id, assignment_id).await,
            None => Ok(false),
        }
    }

    async fn owns_split_member(&self, job_id: &str) -> anyhow::Result<bool> {
        let owned = self.owns_handed_dispatch(job_id).await;
        if !matches!(owned, Ok(true)) {
            warn!(peer_id = %self.peer_id, %job_id, "split evaluation message for a job this session does not run");
        }

        owned
    }

    async fn queue_owned_split_member_finished_shard_hold_unapplied_finished_shards_and_spawn_answer_task(
        &self,
        job_id: String,
        assignment: DispatchedJobId,
        have_source: bool,
        finished: Option<FinishedShard>,
        held: Vec<String>,
    ) -> JoinHandle<()> {
        if let Some(finished) = finished {
            self.job_events
                .queue_finished_shard_report_as_unapplied(job_id.clone(), finished)
                .await;
        }
        let list_unsaved_finished_shards = self
            .job_events
            .finished_shard_ids_with_unsaved_reports(&job_id);
        let (scheduler, writer) = (Arc::clone(self.scheduler), self.writer.clone());
        let (worker_id, active) = (self.peer_id.to_owned(), self.active.clone());
        self.handles.db.shutdown.spawn(async move {
            let outcome = scheduler
                .reply_when_work_ready(
                    &worker_id,
                    &job_id,
                    assignment,
                    have_source,
                    &held,
                    list_unsaved_finished_shards,
                )
                .await;
            if active.assignment_id(&job_id) == Some(assignment) {
                answer_split_member_eval_shard_request(&scheduler, &writer, job_id, outcome).await;
            }
        })
    }

    fn rpc(&self) -> RpcContext {
        RpcContext {
            handles: self.handles.clone(),
            scheduler: Arc::clone(self.scheduler),
            writer: self.writer.clone(),
            peer_id: self.peer_id.to_owned(),
            proxy_worker_id: self
                .registration
                .and_then(CoreRegistration::proxy_id)
                .map(str::to_owned),
            active: self.active.clone(),
            session: None,
        }
    }

    fn spawn_worker_metrics(&self, metrics: WorkerMetrics) {
        let rpc = self.rpc();
        self.handles.db.shutdown.spawn(async move {
            rpc.on_worker_metrics(metrics).await;
        });
    }

    fn spawn_eval_cache_answer(&self, job_id: String, fingerprint: String, applied: Vec<String>) {
        let evaluation_project = self
            .active
            .eval(&job_id)
            .and_then(|_| self.active.project(&job_id));
        let handles = self.handles.clone();
        let writer = self.writer.clone();
        let peer_id = self.peer_id.to_owned();
        let slot = self
            .limits
            .wait_for_eval_slot_and_download_permit(&handles.nar_downloads);
        self.handles.db.shutdown.spawn(async move {
            let Some(_slot) = slot.await else {
                return;
            };
            let readable = match evaluation_project {
                Some(project) => project_read_caches(&handles.db.worker_db, project)
                    .await
                    .unwrap_or_else(|e| {
                        warn!(%peer_id, %job_id, error = %e, "readable caches lookup failed");
                        Vec::new()
                    }),
                None => Vec::new(),
            };
            handle_eval_cache_pull(
                &handles.db.storage.nar_storage,
                &writer,
                &readable,
                evaluation_project,
                job_id,
                fingerprint,
                applied,
            )
            .await;
        });
    }

    async fn on_eval_message(
        &mut self,
        job_id: String,
        level: gradient_wire::types::EvalMessageLevel,
        source: String,
        message: String,
    ) {
        trace!(peer_id = %self.peer_id, %job_id, ?level, %source, "EvalMessage");
        if self.active.eval(&job_id).is_none() {
            warn!(peer_id = %self.peer_id, %job_id, "Evaluation Message for an Evaluation the Session Never Ran");
            return;
        }
        if let Err(e) = self
            .scheduler
            .record_eval_message(self.peer_id, &job_id, level, source, message)
            .await
        {
            warn!(peer_id = %self.peer_id, %job_id, error = %e, "record_eval_message failed");
        }
    }

    async fn on_worker_capabilities(&mut self, caps: WorkerCapabilities) {
        debug!(peer_id = %self.peer_id, ?caps, "WorkerCapabilities");
        self.scheduler
            .update_worker_capabilities(self.peer_id, caps)
            .await;
    }

    pub(super) async fn send_import_result_to_worker_and_clear_cached_input_closure_set_if_completed(
        &self,
        job_id: String,
        request_id: String,
        outcome: ImportOutcome,
    ) -> bool {
        let Some(project) = self.active.project(&job_id) else {
            debug!(peer_id = %self.peer_id, %job_id, "import result for a job this session no longer runs");
            return true;
        };
        if matches!(outcome, ImportOutcome::Completed { .. }) {
            self.active.clear_cached_input_closure_set(&job_id);
        }

        let msg = match project_mapper(&self.handles.db, project).await {
            Some(mapper) => outbound_message(
                ServerMessage::ImportResult {
                    job_id,
                    request_id,
                    outcome,
                },
                &mapper,
            ),
            None => ServerMessage::ImportResult {
                job_id,
                request_id,
                outcome: ImportOutcome::Failed {
                    drv_path: String::new(),
                    build_id: String::new(),
                    status: UNTRANSLATABLE_STORE_PATH.to_owned(),
                },
            },
        };
        send_server_msg(self.writer, &msg).await.is_ok()
    }

    pub(super) async fn hand_out(
        &mut self,
        session: &DispatchSession,
        assignment: Assignment,
        cluster: Option<ClusterMembership>,
        uploads: &mut UploadSession,
    ) -> bool {
        let job_id = assignment.job_id().to_owned();
        match send_assign_job(session, assignment, cluster, Vec::new()).await {
            Ok(sent) => sent,
            Err(error) => {
                self.fail_or_requeue(&job_id, error, uploads).await;
                true
            }
        }
    }

    pub(super) async fn fail_or_requeue(
        &mut self,
        job_id: &str,
        error: SendJobError,
        uploads: &mut UploadSession,
    ) {
        match error {
            SendJobError::JobRefused(message) => self.fail_dispatch(job_id, message, uploads).await,
            SendJobError::DatabaseReadFailed(message) => {
                warn!(peer_id = %self.peer_id, %job_id, %message, "job goes back to the queue at hand-out");
                self.requeue_assigned_job(job_id, false, uploads).await;
            }
        }
    }

    async fn requeue_assigned_job(
        &mut self,
        job_id: &str,
        job_limit_exceeded: bool,
        uploads: &mut UploadSession,
    ) {
        self.withdraw_assignment(job_id, uploads).await;
        if !self.scheduler.cluster_member_rejected(job_id).await {
            self.scheduler
                .job_rejected(self.peer_id, job_id, job_limit_exceeded)
                .await;
        }
    }

    async fn fail_dispatch(&mut self, job_id: &str, message: String, uploads: &mut UploadSession) {
        warn!(peer_id = %self.peer_id, %job_id, %message, "exec job fails at hand-out");
        self.withdraw_assignment(job_id, uploads).await;
        if let Err(e) = self
            .scheduler
            .fail_exec_dispatch(self.peer_id, job_id, message)
            .await
        {
            warn!(peer_id = %self.peer_id, %job_id, error = %e, "failing an exec dispatch failed");
        }
    }

    async fn on_assign_job_response(
        &mut self,
        job_id: String,
        accepted: bool,
        reason: Option<String>,
        endpoint: Option<String>,
        job_limit_exceeded: bool,
        uploads: &mut UploadSession,
    ) {
        if !self.active.contains(&job_id) {
            warn!(peer_id = %self.peer_id, %job_id, "Assignment Response for a Job Not Given to This Session");
            return;
        }
        if accepted {
            info!(peer_id = %self.peer_id, %job_id, ?endpoint, "job accepted");
            self.scheduler
                .cluster_member_accepted(&job_id, endpoint)
                .await;
        } else {
            info!(peer_id = %self.peer_id, %job_id, ?reason, "job rejected by worker");
            self.requeue_assigned_job(&job_id, job_limit_exceeded, uploads)
                .await;
        }
    }

    async fn on_running_jobs(&mut self, assignments: Vec<RunningAssignment>) -> bool {
        if self.dialed.is_some() {
            debug!(peer_id = %self.peer_id, listed = assignments.len(), "RunningJobs of a dialed session ignored");
            return true;
        }
        let listed = parsed_assignment_ids(self.peer_id, &assignments);
        let reclaimed = self
            .scheduler
            .reclaim_assignments(self.peer_id, listed)
            .await;
        info!(peer_id = %self.peer_id, reattached = reclaimed.reattached.len(), unknown = reclaimed.unknown.len(), waiting = reclaimed.jobs_waiting_for_nodes.len(), "RunningJobs");
        self.active.reattach(&reclaimed.reattached);
        self.active
            .mark_saved_with_build(reclaimed.jobs_with_saved_builds);
        self.active
            .mark_waiting_for_takeover(&reclaimed.jobs_waiting_for_nodes);
        self.abort_unknown(reclaimed.unknown).await
    }

    pub(super) async fn attach_taken_over_cluster(
        &mut self,
        job_id: &str,
        taken_over: Option<Reattached>,
        uploads: &mut UploadSession,
    ) -> bool {
        let wait = self.active.stop_takeover_wait(job_id);
        let Some(job) = taken_over else {
            if let Some(wait) = wait {
                self.refuse_kept_messages(job_id, wait.messages).await;
            }
            return true;
        };
        if wait.as_ref().is_some_and(|wait| wait.messages_over_budget) {
            self.scheduler.release_lost_member(self.peer_id, job).await;
            let abort = ServerMessage::AbortJob {
                job_id: job_id.to_owned(),
                reason: "The worker sent more messages for this node job than the server can keep during that job's wait for takeover after a server restart.".into(),
            };
            return send_server_msg(self.writer, &abort).await.is_ok();
        }
        self.active.reattach(&[job]);
        for msg in wait
            .map(|wait| wait.into_messages_after_wait(job_id))
            .unwrap_or_default()
        {
            if !self.handle(msg, uploads).await {
                return false;
            }
        }
        true
    }

    pub(super) async fn end_takeover_wait(&self, job_id: &str) {
        if let Some(wait) = self.active.stop_takeover_wait(job_id) {
            self.refuse_kept_messages(job_id, wait.messages).await;
        }
    }

    pub(super) async fn abort_cluster_attempt(&self, attempt: ClusterAttemptId) {
        for (job_id, kept) in self
            .active
            .remove_matching_takeover_waits(|wait| wait.attempt == attempt)
        {
            self.refuse_kept_messages(&job_id, kept).await;
        }
    }

    pub(super) async fn expire_takeover_waits(&self, now: Instant) {
        for (job_id, kept) in self
            .active
            .remove_matching_takeover_waits(|wait| wait.deadline <= now)
        {
            warn!(peer_id = %self.peer_id, %job_id, held = kept.len(), "The wait for a handoff of a node job hit its deadline. The server rejected the requests that it held and discarded the reports that it held.");
            self.refuse_kept_messages(&job_id, kept).await;
        }
    }

    async fn refuse_kept_messages(&self, job_id: &str, kept: Vec<ClientMessage>) {
        if !kept.is_empty() {
            debug!(peer_id = %self.peer_id, %job_id, kept = kept.len(), "messages of a job no longer waiting for its take-over discarded");
        }
        refuse_waiting_requests(self.writer, &kept, NODE_JOB_TAKEOVER_WAIT_ENDED_REFUSAL).await;
    }

    async fn abort_unknown(&self, unknown: Vec<(DispatchedJobId, Option<String>)>) -> bool {
        for (assignment_id, key) in unknown {
            let Some(job_id) = key else {
                warn!(peer_id = %self.peer_id, %assignment_id, "RunningJobs lists an assignment without a row");
                continue;
            };
            let abort = ServerMessage::AbortJob {
                job_id,
                reason: "the server no longer runs this assignment".into(),
            };
            if send_server_msg(self.writer, &abort).await.is_err() {
                return false;
            }
        }
        true
    }

    async fn withdraw_assignment(&mut self, job_id: &str, uploads: &mut UploadSession) {
        let Some(active) = self.active.remove(job_id) else {
            return;
        };
        self.forget_uploads(job_id, Some(active.assignment_id), uploads)
            .await;

        if active.pending.derivation_build().is_some() && active.cluster.is_none() {
            self.scheduler
                .requeue_unaccepted_assignments(self.peer_id, vec![job_id.to_owned()])
                .await;
            return;
        }
        if let Err(e) = gradient_db::scheduling::assignment_record::abandon_open_assignment(
            &self.handles.db.worker_db,
            active.assignment_id,
        )
        .await
        {
            warn!(peer_id = %self.peer_id, %job_id, dispatch = %active.assignment_id, error = %e, "rejected assignment left its dispatch row open");
        }
    }

    async fn on_draining(&mut self) {
        info!(peer_id = %self.peer_id, "worker draining");
        self.scheduler.mark_worker_draining(self.peer_id).await;
    }

    fn log_target(&self, job_id: &str) -> Option<LogTarget> {
        match (
            self.active.build_job_assignment_id(job_id),
            self.active.exec_attempt(job_id),
        ) {
            (Some(assignment), _) => Some(LogTarget::Build(assignment)),
            (None, Some(attempt)) => Some(LogTarget::ExecAttempt(attempt)),
            (None, None) => None,
        }
    }

    async fn on_log_chunk(&mut self, job_id: &str, data: &[u8]) {
        trace!(peer_id = %self.peer_id, %job_id, bytes = data.len(), "LogChunk");
        let Some(target) = self.log_target(job_id) else {
            debug!(peer_id = %self.peer_id, %job_id, "log chunk dropped: no build or exec job this session runs");
            return;
        };
        self.logs.append(target, job_id, data.to_vec()).await;
    }

    fn on_build_progress(&self, job_id: &str, build_id: &str, progress: BuildProgress) {
        let Some(shared_build) = self
            .active
            .build(job_id)
            .filter(|held| build_id.parse() == Ok(*held))
        else {
            if gradient_db::scheduling::assignment_record::sbom_outputs_job_of_key(job_id).is_none()
            {
                warn!(peer_id = %self.peer_id, %job_id, %build_id, "Progress for a Build Not Run in This Session");
            }
            return;
        };
        self.handles
            .build_progress
            .set(shared_build, progress, Instant::now());
        self.handles.db.events.publish(build::Progress {
            derivation_build: shared_build,
            progress,
        });
    }

    fn on_eval_progress(&self, job_id: &str, progress: WireEvalProgress) {
        let Some((evaluation_id, task)) = self.active.eval(job_id) else {
            return;
        };
        let now = Instant::now();
        let progress = match evaluation_progress(progress) {
            EvaluationProgress::Evaluating { thunks } => EvaluationProgress::Evaluating {
                thunks: self.handles.eval_member_thunks.record(
                    evaluation_id,
                    self.active.attempt(job_id),
                    job_id,
                    thunks,
                    now,
                ),
            },
            fetching => fetching,
        };
        self.handles
            .eval_progress
            .set(evaluation_id, progress.clone(), now);
        self.handles.db.events.publish(evaluation::Activity {
            evaluation_id,
            task,
            progress,
        });
    }

    fn spawn_nar_archive_sends(
        &self,
        job_id: &str,
        requests: Vec<(String, Option<NarStreamResume>)>,
        mapper: &StorePathMapper,
    ) {
        trace!(peer_id = %self.peer_id, %job_id, count = requests.len(), "NAR requests");
        let transfers: Vec<_> = requests
            .into_iter()
            .map(|(store_path, resume)| {
                let original = mapper
                    .outbound_text(&store_path)
                    .unwrap_or_else(|_| store_path.clone());
                let stopped = self
                    .active
                    .insert_early_archive_transfer(job_id, original.clone());
                (store_path, resume, original, stopped)
            })
            .collect();
        let Some((reader, project)) = self
            .active
            .job_nar_read_target(job_id, self.handles.db.config.trust.isolate_projects)
        else {
            return;
        };
        for (store_path, resume, original, stopped) in transfers {
            let handles = self.handles.clone();
            let writer = self.writer.clone();
            let slot = self.limits.wait_for_serve_slot(&handles.nar_downloads);
            let peer_id = self.peer_id.to_owned();
            let job_id = job_id.to_owned();
            let mapper = mapper.clone();
            let reader = reader.clone();
            self.handles.db.shutdown.spawn(async move {
                let send = async {
                    let _slot = slot.await?;
                    Some(
                        serve_nar_request(
                            &handles,
                            &writer,
                            &mapper,
                            reader,
                            &job_id,
                            &store_path,
                            resume,
                        )
                        .await,
                    )
                };
                let stopped = async {
                    match stopped {
                        Some(stopped) => drop(stopped.await),
                        None => std::future::pending().await,
                    }
                };
                let sent = tokio::select! {
                    biased;
                    sent = send => sent,
                    () = stopped => {
                        let abort = ServerMessage::NarAbort {
                            job_id,
                            store_path: original,
                            reason: STOPPED_EARLY_TRANSFER.into(),
                        };
                        let _ = send_server_msg(&writer, &abort).await;
                        return;
                    }
                };
                match sent {
                    Some(Ok(served)) => {
                        if let Some(project) = project {
                            served.record_worker_download(&handles, project);
                        }
                    }
                    Some(Err(e)) => {
                        warn!(%peer_id, %job_id, %store_path, error = %e, "NAR request failed")
                    }
                    None => {}
                }
            });
        }
    }

    async fn on_nar_batch_request(
        &mut self,
        job_id: String,
        paths: Vec<String>,
        request_id: u64,
        mapper: StorePathMapper,
    ) {
        trace!(peer_id = %self.peer_id, %job_id, count = paths.len(), "NarBatchRequest");
        let target = self
            .active
            .job_nar_read_target(&job_id, self.handles.db.config.trust.isolate_projects);
        let handles = self.handles.clone();
        let writer = self.writer.clone();
        let permit = Arc::clone(&self.limits.nar_serve_semaphore);
        let peer_id = self.peer_id.to_owned();
        let shutdown = handles.db.shutdown.clone();
        shutdown.spawn(async move {
            let Some((reader, project)) = target else {
                let empty = ServerMessage::NarBatch {
                    job_id,
                    nars: Vec::new(),
                    request_id,
                };
                let _ = send_server_msg(&writer, &empty).await;
                return;
            };
            let server = Arc::clone(&handles.nar_downloads);
            let Some(slot) = ServeSlot::acquire([permit, server]).await else {
                return;
            };
            let request = (job_id.as_str(), request_id);
            let serve =
                serve_nar_batch_request(&handles, &writer, &mapper, reader, request, &paths, slot);
            match serve.await {
                Ok(served) => {
                    if let Some(project) = project {
                        for nar in &served {
                            nar.record_worker_download(&handles, project);
                        }
                    }
                }
                Err(e) => warn!(%peer_id, %job_id, error = %e, "NarBatchRequest serve failed"),
            }
        });
    }
}

pub(super) const CACHE_REPLY_SEND_RESERVE: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub(super) struct RpcContext {
    handles: SessionHandles,
    scheduler: Arc<Scheduler>,
    writer: ProtoWriter,
    peer_id: String,
    proxy_worker_id: Option<String>,
    active: ActiveJobs,
    session: Option<ActorRef<SessionMsg>>,
}

impl RpcContext {
    pub(super) fn new(
        handles: SessionHandles,
        scheduler: Arc<Scheduler>,
        writer: ProtoWriter,
        peer_id: String,
        proxy_worker_id: Option<String>,
        active: ActiveJobs,
        session: Option<ActorRef<SessionMsg>>,
    ) -> Self {
        Self {
            handles,
            scheduler,
            writer,
            peer_id,
            proxy_worker_id,
            active,
            session,
        }
    }

    pub(super) fn serve(&self, msg: ClientMessage) -> Option<ClientMessage> {
        let is_query = matches!(
            msg,
            ClientMessage::CacheQuery { .. } | ClientMessage::QueryKnownDerivations { .. }
        );
        let job_id = msg.job_id().unwrap_or_default();
        if !is_query
            || self.active.keeps_messages_for_replay(job_id)
            || self.query_project(&msg).is_none()
        {
            return Some(msg);
        }
        self.spawn_query_answer(msg);
        None
    }

    fn query_project(&self, msg: &ClientMessage) -> Option<ProjectId> {
        let job_id = msg.job_id()?;
        match msg {
            ClientMessage::CacheQuery {
                mode: QueryMode::Normal | QueryMode::Pull,
                ..
            } => self.active.read_access_project(job_id),
            _ => self.active.session_project(job_id),
        }
    }

    fn spawn_query_answer(&self, msg: ClientMessage) {
        let rpc = self.clone();
        self.handles
            .db
            .shutdown
            .spawn(async move { rpc.answer(msg).await });
    }

    async fn send_reply_or_close(&self, reply: &ServerMessage, deadline: tokio::time::Instant) {
        let variant = reply.variant_name();
        let mut sent =
            tokio::time::timeout_at(deadline, send_server_msg(&self.writer, reply)).await;
        if let (
            Ok(Err(error @ SendError::MessageTooLarge(_))),
            ServerMessage::CacheStatus { query_id, .. },
        ) = (&sent, reply)
        {
            let refusal = ServerMessage::CacheError {
                query_id: query_id.clone(),
                message: error.to_string(),
                answer_too_large: true,
            };
            sent = tokio::time::timeout_at(deadline, send_server_msg(&self.writer, &refusal)).await;
        }
        if !matches!(sent, Ok(Ok(()))) {
            warn!(
                peer_id = %self.peer_id,
                variant,
                "Failed to send the CacheQuery response within the server budget. Close the session so the worker can reconnect."
            );
            if let Some(session) = &self.session {
                let _ = session.send_message(SessionMsg::Signal(SessionSignal::Close {
                    reason: "CacheQuery reply send timed out or failed within server budget"
                        .to_owned(),
                }));
            }
        }
    }

    async fn reply_budget_exceeded(
        &self,
        msg: &ClientMessage,
        total_deadline: tokio::time::Instant,
    ) {
        let reply = match msg {
            ClientMessage::CacheQuery {
                job_id, query_id, ..
            } => {
                warn!(
                    peer_id = %self.peer_id,
                    %job_id,
                    %query_id,
                    budget_secs = CACHE_QUERY_BUDGET.as_secs(),
                    "The CacheQuery exceeded the time budget of the server. The server replied with a CacheError message."
                );
                ServerMessage::CacheError {
                    query_id: query_id.clone(),
                    message: "cache query exceeded server budget".to_owned(),
                    answer_too_large: false,
                }
            }
            ClientMessage::QueryKnownDerivations {
                job_id, query_id, ..
            } => {
                warn!(
                    peer_id = %self.peer_id,
                    %job_id,
                    %query_id,
                    budget_secs = CACHE_QUERY_BUDGET.as_secs(),
                    "QueryKnownDerivations exceeded the time budget of the server. The server replied with an empty list of known derivations, so the worker cannot skip any derivation."
                );
                ServerMessage::KnownDerivations {
                    query_id: query_id.clone(),
                    known: Vec::new(),
                }
            }
            _ => return,
        };
        self.send_reply_or_close(&reply, total_deadline).await;
    }

    async fn refuse_or_close(
        &self,
        msg: &ClientMessage,
        reason: &str,
        deadline: tokio::time::Instant,
    ) {
        warn!(
            peer_id = %self.peer_id,
            variant = msg.variant_name(),
            job_id = msg.job_id(),
            %reason,
            "message refused"
        );
        for reply in refusal(msg, reason) {
            self.send_reply_or_close(&reply, deadline).await;
        }
    }

    async fn answer(&self, msg: ClientMessage) {
        let total_deadline = tokio::time::Instant::now() + CACHE_QUERY_BUDGET;
        let work_deadline = total_deadline
            .checked_sub(CACHE_REPLY_SEND_RESERVE)
            .unwrap_or(total_deadline);
        let job_id = msg.job_id().unwrap_or_default();
        let (Some(project_id), Some(content_variant_reader)) = (
            self.query_project(&msg),
            self.active.store_path_content_variant_reader_for_job(
                job_id,
                self.handles.db.config.trust.isolate_projects,
            ),
        ) else {
            self.refuse_or_close(
                &msg,
                "the job does not resolve to a project",
                total_deadline,
            )
            .await;
            return;
        };
        let permit_wait_started = Instant::now();
        let _permit = match tokio::time::timeout_at(
            work_deadline,
            Arc::clone(&self.handles.cache_query_tasks).acquire_owned(),
        )
        .await
        {
            Ok(Ok(permit)) => permit,
            _ => {
                self.reply_budget_exceeded(&msg, total_deadline).await;
                return;
            }
        };
        record_cache_query_step_ms("permit wait", permit_wait_started);
        let answer_started = Instant::now();
        let mapper = match tokio::time::timeout_at(
            work_deadline,
            self.handles.db.project_mapper(project_id),
        )
        .await
        {
            Ok(Ok(mapper)) => mapper,
            Ok(Err(e)) => {
                self.refuse_or_close(&msg, &unmapped_project(&e), total_deadline)
                    .await;
                return;
            }
            Err(_) => {
                self.reply_budget_exceeded(&msg, total_deadline).await;
                return;
            }
        };
        let derivation_store_paths_from_worker_before_mapping = match &msg {
            ClientMessage::QueryKnownDerivations { drv_paths, .. } => drv_paths.clone(),
            _ => Vec::new(),
        };
        let msg = match inbound_message(msg.clone(), &mapper) {
            Ok(mapped) => mapped,
            Err(e) => {
                self.refuse_or_close(&msg, &e.to_string(), total_deadline)
                    .await;
                return;
            }
        };
        let reply = match msg {
            ClientMessage::CacheQuery {
                job_id,
                query_id,
                paths,
                nar_sizes,
                mode,
                external,
            } => {
                let querying_job = CacheQueryJob {
                    project: project_id,
                    content_variant_reader,
                    mapper: Some(mapper.clone()),
                    upload_never_copy_paths:
                        gradient_db::scheduling::assignment_record::sbom_outputs_job_of_key(&job_id)
                            .is_some(),
                    proxy_worker_id: self.proxy_worker_id.clone(),
                };
                self.on_cache_query(
                    querying_job,
                    job_id,
                    query_id,
                    paths,
                    nar_sizes,
                    mode,
                    external,
                    work_deadline,
                )
                .await
            }
            ClientMessage::QueryKnownDerivations {
                job_id,
                query_id,
                drv_paths,
                entry_point_attributes,
            } => {
                if entry_point_attributes.is_empty() {
                    let drv_paths = filter_stored_paths_equal_to_client_paths(
                        &derivation_store_paths_from_worker_before_mapping,
                        drv_paths,
                    );
                    self.on_query_known_derivations(job_id, query_id, drv_paths, work_deadline)
                        .await
                } else {
                    let asked = if entry_point_attributes.len() == drv_paths.len() {
                        entry_point_attributes.into_iter().zip(drv_paths).collect()
                    } else {
                        Vec::new()
                    };
                    self.on_query_evaluation_entry_points(job_id, query_id, asked, work_deadline)
                        .await
                }
            }
            _ => return,
        };
        record_cache_query_step_ms("answer", answer_started);
        self.send_reply_or_close(&outbound_message(reply, &mapper), total_deadline)
            .await;
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the wire-protocol message fields; refactor tracked in #503"
    )]
    async fn on_cache_query(
        &self,
        querying_job: CacheQueryJob,
        job_id: String,
        query_id: String,
        paths: Vec<String>,
        nar_sizes: Vec<Option<u64>>,
        mode: gradient_wire::types::QueryMode,
        external: bool,
        work_deadline: tokio::time::Instant,
    ) -> ServerMessage {
        trace!(peer_id = %self.peer_id, %job_id, %query_id, count = paths.len(), ?mode, external, "CacheQuery");
        let answer = handle_cache_query(
            &self.handles,
            &self.peer_id,
            querying_job,
            &paths,
            &nar_sizes,
            mode,
            external,
        );

        // A DB error or an over-budget handler is indeterminate, never "absent". `CacheError` is
        // making the worker retry instead of failing the eval with `InputsUnavailable`.
        match tokio::time::timeout_at(work_deadline, answer).await {
            Ok(Ok(cached)) => {
                trace!(peer_id = %self.peer_id, %job_id, %query_id, entries = cached.len(), "CacheStatus");
                ServerMessage::CacheStatus { query_id, cached }
            }
            Ok(Err(e)) => {
                warn!(peer_id = %self.peer_id, %job_id, %query_id, error = %e, "CacheQuery DB error; replying CacheError");
                ServerMessage::CacheError {
                    query_id,
                    message: format!("cache lookup failed: {e}"),
                    answer_too_large: false,
                }
            }
            Err(_) => {
                warn!(peer_id = %self.peer_id, %job_id, %query_id, budget_secs = CACHE_QUERY_BUDGET.as_secs(), "CacheQuery exceeded server budget; replying CacheError");
                ServerMessage::CacheError {
                    query_id,
                    message: "cache query exceeded server budget".to_string(),
                    answer_too_large: false,
                }
            }
        }
    }

    async fn on_query_known_derivations(
        &self,
        job_id: String,
        query_id: String,
        drv_paths: Vec<String>,
        work_deadline: tokio::time::Instant,
    ) -> ServerMessage {
        trace!(peer_id = %self.peer_id, %job_id, %query_id, count = drv_paths.len(), "QueryKnownDerivations");
        let hashes: Vec<String> = drv_paths
            .iter()
            .filter_map(|p| StorePath::parse_stored(p).ok())
            .filter(StorePath::is_derivation)
            .map(|p| p.hash().to_owned())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let lookup = async {
            match self.scheduler.active_or_held_job(&job_id).await {
                Some(job) if job.prunes_walk() => {
                    let known = async {
                        let hashes = if self.handles.db.config.trust.isolate_projects {
                            project_allowed_hashes(
                                &self.handles.db.worker_db,
                                job.project_id(),
                                hashes,
                            )
                            .await?
                            .into_iter()
                            .collect()
                        } else {
                            hashes
                        };
                        self.handles.graph.known_derivations(hashes).await
                    };
                    match known.await {
                        Ok(known) => known,
                        Err(e) => {
                            warn!(peer_id = %self.peer_id, %job_id, error = %e, "QueryKnownDerivations degraded; pruning nothing");
                            vec![]
                        }
                    }
                }
                Some(_) => vec![],
                None => {
                    warn!(peer_id = %self.peer_id, %job_id, "QueryKnownDerivations: no active job");
                    vec![]
                }
            }
        };
        let known = match tokio::time::timeout_at(work_deadline, lookup).await {
            Ok(known) => known,
            Err(_) => {
                warn!(peer_id = %self.peer_id, %job_id, %query_id, budget_secs = CACHE_QUERY_BUDGET.as_secs(), "QueryKnownDerivations exceeded server budget; pruning nothing");
                vec![]
            }
        };
        trace!(peer_id = %self.peer_id, %job_id, %query_id, known = known.len(), "KnownDerivations");
        ServerMessage::KnownDerivations { query_id, known }
    }

    async fn on_query_evaluation_entry_points(
        &self,
        job_id: String,
        query_id: String,
        asked: Vec<(String, String)>,
        work_deadline: tokio::time::Instant,
    ) -> ServerMessage {
        let lookup = async {
            let job = self
                .scheduler
                .active_or_held_job(&job_id)
                .await
                .ok_or_else(|| anyhow::anyhow!("the job is not active"))?;
            self.handles
                .graph
                .paths_with_all_saved_attributes(job.evaluation_id(), asked)
                .await
        };
        let known = tokio::time::timeout_at(work_deadline, lookup)
            .await
            .map_err(anyhow::Error::from)
            .flatten()
            .unwrap_or_else(|error| {
                warn!(peer_id = %self.peer_id, %job_id, %query_id, error = %error, "Failed to look up the saved entry points of the evaluation. The worker reports them again in full.");
                Vec::new()
            });
        ServerMessage::KnownDerivations { query_id, known }
    }

    async fn on_worker_metrics(&self, metrics: WorkerMetrics) {
        debug!(peer_id = %self.peer_id, ?metrics, "WorkerMetrics");
        self.scheduler
            .update_worker_metrics(&self.peer_id, metrics)
            .await;
    }
}

/// Only paths that equal the mapped store path of the project count as known. Only rows where the
/// client path and stored path match get a verified hash modulo from the graph writer. Rows that
/// another project recorded under a different client path can make a worker skip a derivation
/// still in the closure check of this project.
fn filter_stored_paths_equal_to_client_paths(
    client_paths: &[String],
    stored_paths: Vec<String>,
) -> Vec<String> {
    stored_paths
        .into_iter()
        .zip(client_paths)
        .filter(|(stored, client)| stored == *client)
        .map(|(stored, _)| stored)
        .collect()
}

fn build_progress_phase(phase: WireBuildProgressPhase) -> BuildProgressPhase {
    match phase {
        WireBuildProgressPhase::Download => BuildProgressPhase::Download,
        WireBuildProgressPhase::Prefetch => BuildProgressPhase::Prefetch,
        WireBuildProgressPhase::Upload => BuildProgressPhase::Upload,
    }
}

fn evaluation_progress(progress: WireEvalProgress) -> EvaluationProgress {
    use gradient_types::events::evaluation::{InputFetch, InputFetchState};
    use gradient_wire::types::InputFetchState as Wire;
    match progress {
        WireEvalProgress::Evaluating { thunks } => EvaluationProgress::Evaluating { thunks },
        WireEvalProgress::Fetching { inputs } => EvaluationProgress::Fetching {
            inputs: inputs
                .into_iter()
                .map(|i| InputFetch {
                    name: i.name,
                    state: match i.state {
                        Wire::Queued => InputFetchState::Queued,
                        Wire::Fetching => InputFetchState::Fetching,
                        Wire::Done => InputFetchState::Done,
                        Wire::Failed => InputFetchState::Failed,
                    },
                    downloaded_bytes: i.downloaded_bytes,
                    expected_bytes: i.expected_bytes,
                })
                .collect(),
        },
    }
}

/// Workers released before Protocol v74 report an upload rejection from a full cache as a Transient failure.
/// The server retried the build on each report. The server sent that rejection itself and can identify the true cause.
fn failure_kind_to_act_on(
    kind: gradient_wire::types::BuildFailureKind,
    cache_full_refusal: bool,
    worker_version: u16,
) -> gradient_wire::types::BuildFailureKind {
    use gradient_wire::types::BuildFailureKind;
    match kind {
        BuildFailureKind::Transient
            if cache_full_refusal && worker_version < gradient_wire::CACHE_FULL_REPORT_SINCE =>
        {
            BuildFailureKind::CacheFull
        }
        kind => kind,
    }
}

#[cfg(test)]
mod full_cache_refusal_tests {
    use super::fixture::pending_eval;
    use super::*;
    use gradient_wire::types::BuildFailureKind;

    fn active_job() -> ActiveJob {
        ActiveJob {
            assignment_id: DispatchedJobId::now_v7(),
            pending: pending_eval(),
            cluster: None,
            input_closure_set: Default::default(),
            drv_probe_words: Vec::new(),
            cache_full_refusal: false,
            early_build_result: None,
        }
    }

    const OLD_WORKER: u16 = gradient_wire::CACHE_FULL_REPORT_SINCE - 1;

    #[test]
    fn a_transient_failure_after_a_full_cache_refusal_is_cache_full() {
        assert_eq!(
            failure_kind_to_act_on(BuildFailureKind::Transient, true, OLD_WORKER),
            BuildFailureKind::CacheFull
        );
        assert_eq!(
            failure_kind_to_act_on(BuildFailureKind::Transient, false, OLD_WORKER),
            BuildFailureKind::Transient
        );
        assert_eq!(
            failure_kind_to_act_on(
                BuildFailureKind::Transient,
                true,
                gradient_wire::CACHE_FULL_REPORT_SINCE
            ),
            BuildFailureKind::Transient,
            "current workers report the full cache themselves"
        );
        for kind in [
            BuildFailureKind::Permanent,
            BuildFailureKind::Timeout,
            BuildFailureKind::Aborted,
            BuildFailureKind::Canceled,
            BuildFailureKind::CacheFull,
        ] {
            assert_eq!(failure_kind_to_act_on(kind, true, OLD_WORKER), kind);
        }
    }

    #[test]
    fn a_full_cache_refusal_is_kept_on_its_active_job() {
        let job = active_job();
        let current = job.assignment_id;
        let active = ActiveJobs::from(HashMap::from([("build:1".to_owned(), job)]));
        active.mark_cache_full("build:2", current);
        assert!(active.remove("build:2").is_none(), "unknown job");

        active.mark_cache_full("build:1", DispatchedJobId::now_v7());
        assert!(
            !active.0.lock()["build:1"].cache_full_refusal,
            "an upload of an earlier assignment"
        );
        active.mark_cache_full("build:1", current);
        assert!(
            active
                .remove("build:1")
                .is_some_and(|job| job.cache_full_refusal)
        );
    }
}

#[cfg(test)]
pub(in crate::handler) mod fixture {
    use super::*;
    use crate::handler::job_events::SchedulerJobEvents;
    use crate::handler::upload::{UploadSession, UploadTable};
    use bytes::Bytes;
    use gradient_core::ServerState;
    use gradient_scheduler::jobs::{PendingComputeJob, PendingEvalJob};
    use gradient_storage::admission::Admitted;
    use gradient_types::ids::{CommitId, DerivationId, EvaluationId};
    use gradient_wire::types::{BuildJob, BuildSpec, FlakeJob, FlakeSource, FlakeStep};
    use std::time::Duration;
    use tokio::sync::mpsc;

    pub(in crate::handler) const JOB: &str = "j1";

    #[test]
    fn an_aborted_attempt_leaves_only_its_members_session() {
        let attempt = gradient_types::ids::ClusterAttemptId::now_v7();
        let job = |cluster| ActiveJob {
            assignment_id: DispatchedJobId::now_v7(),
            pending: pending_eval(),
            cluster,
            input_closure_set: Default::default(),
            drv_probe_words: Vec::new(),
            cache_full_refusal: false,
            early_build_result: None,
        };
        let active = ActiveJobs::from(HashMap::from([
            ("member".to_owned(), job(Some(attempt))),
            ("single".to_owned(), job(None)),
        ]));

        assert_eq!(active.remove_attempt(attempt), vec!["member".to_owned()]);

        assert!(!active.contains("member"));
        assert!(active.contains("single"));
    }

    #[test]
    fn active_jobs_name_the_build_of_build_jobs_only() {
        let shared_build = DerivationBuildId::now_v7();
        let job = |pending| ActiveJob {
            assignment_id: DispatchedJobId::now_v7(),
            pending,
            cluster: None,
            input_closure_set: Default::default(),
            drv_probe_words: Vec::new(),
            cache_full_refusal: false,
            early_build_result: None,
        };
        let active = ActiveJobs::from(HashMap::from([
            ("build".to_owned(), job(pending_build(shared_build))),
            ("eval".to_owned(), job(pending_eval())),
        ]));

        assert_eq!(active.build("build"), Some(shared_build));
        assert_eq!(active.build("eval"), None);
        assert_eq!(active.build("gone"), None);
    }

    #[test]
    fn active_jobs_input_closure_set_is_not_reused_after_job_or_attempt_removal_or_in_new_session()
    {
        let shared_build = DerivationBuildId::now_v7();
        let attempt = gradient_types::ids::ClusterAttemptId::now_v7();
        let job = |cluster| ActiveJob {
            assignment_id: DispatchedJobId::now_v7(),
            pending: pending_build(shared_build),
            cluster,
            input_closure_set: Default::default(),
            drv_probe_words: Vec::new(),
            cache_full_refusal: false,
            early_build_result: None,
        };
        let input_closure_set_for_job_id = |active: &ActiveJobs, job_id: &str| match active
            .store_path_content_variant_reader_for_job(job_id, false)
        {
            Some(StorePathContentVariantReader::SharedBuild(_, set)) => Some(set),
            _ => None,
        };
        let active = ActiveJobs::default();

        active.insert(JOB.to_owned(), job(None));
        let first_input_closure_set =
            input_closure_set_for_job_id(&active, JOB).unwrap_or_default();
        let second_lookup_input_closure_set =
            input_closure_set_for_job_id(&active, JOB).unwrap_or_default();
        assert!(first_input_closure_set.shares_underlying_set(&second_lookup_input_closure_set));

        active.remove(JOB);
        assert!(input_closure_set_for_job_id(&active, JOB).is_none());

        active.insert(JOB.to_owned(), job(Some(attempt)));
        let reinserted_job_input_closure_set =
            input_closure_set_for_job_id(&active, JOB).unwrap_or_default();
        assert!(!reinserted_job_input_closure_set.shares_underlying_set(&first_input_closure_set));

        active.remove_attempt(attempt);
        assert!(input_closure_set_for_job_id(&active, JOB).is_none());

        active.insert(JOB.to_owned(), job(None));
        let reattached_active_jobs = ActiveJobs::default();
        reattached_active_jobs.reattach(&active.pending());
        let old_session_third_job_input_set =
            input_closure_set_for_job_id(&active, JOB).unwrap_or_default();
        assert!(
            input_closure_set_for_job_id(&reattached_active_jobs, JOB)
                .is_some_and(|set| !set.shares_underlying_set(&old_session_third_job_input_set)),
            "Three job types get a new input-closure set. They are jobs dispatched again after removal, jobs that belong to a removed attempt and jobs in a new session. These jobs never get the old set."
        );
    }

    #[test]
    fn isolated_build_job_reads_as_the_project_it_runs_for() {
        let pending = pending_build(DerivationBuildId::now_v7());
        let project = pending.project_id();
        let active = ActiveJobs::from(HashMap::from([(
            JOB.to_owned(),
            ActiveJob {
                assignment_id: DispatchedJobId::now_v7(),
                pending,
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        )]));

        assert!(matches!(
            active.store_path_content_variant_reader_for_job(JOB, true),
            Some(StorePathContentVariantReader::Project(reader)) if reader == project
        ));
        assert!(matches!(
            active.store_path_content_variant_reader_for_job(JOB, false),
            Some(StorePathContentVariantReader::SharedBuild(..))
        ));
    }

    #[test]
    fn replacing_allowed_hash_set_does_not_share_storage_with_previous_set_and_keeps_other_job_set()
    {
        let job = || ActiveJob {
            assignment_id: DispatchedJobId::now_v7(),
            pending: pending_eval(),
            cluster: None,
            input_closure_set: Default::default(),
            drv_probe_words: Vec::new(),
            cache_full_refusal: false,
            early_build_result: None,
        };
        let active = ActiveJobs::from(HashMap::from([
            (JOB.to_owned(), job()),
            ("other".to_owned(), job()),
        ]));
        let allowed_hash_set_for_job_id =
            |job_id: &str| match active.store_path_content_variant_reader_for_job(job_id, false) {
                Some(StorePathContentVariantReader::EvaluationJob(_, _, set)) => set,
                reader => panic!("{reader:?}"),
            };
        let previous_set = allowed_hash_set_for_job_id(JOB);
        let other_job_previous_set = allowed_hash_set_for_job_id("other");

        active.clear_cached_input_closure_set(JOB);

        assert_eq!(
            (
                allowed_hash_set_for_job_id(JOB).shares_underlying_set(&previous_set),
                allowed_hash_set_for_job_id("other").shares_underlying_set(&other_job_previous_set)
            ),
            (false, true)
        );
    }

    pub(in crate::handler) fn pending_build(derivation_build: DerivationBuildId) -> PendingJob {
        PendingJob::Compute(PendingComputeJob {
            build_ram: None,
            derivation_build: Some(derivation_build),
            derivation: DerivationId::now_v7(),
            evaluation_id: EvaluationId::now_v7(),
            project_id: ProjectId::now_v7(),
            job: BuildJob {
                build: BuildSpec::default(),
                requirement: Default::default(),
            }
            .into(),
            shared_direct_input_store_paths_with_probe_words_and_nar_sizes: Default::default(),
            output_path_bloom_filter_probe_words_after_store_path_mapping: Default::default(),
            dependency_count: 0,
            critical_path_seconds: 0.0,
            chain: gradient_pool::score::ChainRank::default(),
            closure_size: None,
            closure_size_already_stored: false,
            prefer_local_build: false,
            is_fixed_output: false,
            estimate: Default::default(),
            history_key: None,
            queued_at: gradient_types::now(),
            ready_at: gradient_types::now(),
            rescore_count: 0,
            prioritized: false,
            build_request: false,
            ifd: false,
            pname: None,
            substitute: false,
            verifying_keys: Vec::new(),
        })
    }

    pub(in crate::handler) fn pending_build_job_for_project_with_output_store_paths(
        project: ProjectId,
        output_store_paths: &[&str],
    ) -> PendingJob {
        let PendingJob::Compute(mut build) = pending_build(DerivationBuildId::now_v7()) else {
            unreachable!()
        };
        build.project_id = project;
        build.job.build.drv_path = format!("/nix/store/{}-build.drv", "c".repeat(32));
        build.job.build.outputs = output_store_paths
            .iter()
            .enumerate()
            .map(|(index, path)| gradient_wire::types::DerivationOutput {
                name: format!("out{index}"),
                path: (*path).to_owned(),
            })
            .collect();
        PendingJob::Compute(build)
    }

    #[test]
    fn active_jobs_job_derivation_for_each_job_kind() {
        let output = format!("/nix/store/{}-out", "a".repeat(32));
        let other = format!("/nix/store/{}-other", "b".repeat(32));
        let job = |pending| ActiveJob {
            assignment_id: DispatchedJobId::now_v7(),
            pending,
            cluster: None,
            input_closure_set: Default::default(),
            drv_probe_words: Vec::new(),
            cache_full_refusal: false,
            early_build_result: None,
        };
        let project = ProjectId::now_v7();
        let active = ActiveJobs::from(HashMap::from([
            (
                "build".to_owned(),
                job(pending_build_job_for_project_with_output_store_paths(
                    project,
                    &[&output],
                )),
            ),
            ("eval".to_owned(), job(pending_eval())),
            (
                "exec".to_owned(),
                job(pending_exec(gradient_types::ids::ExecJobAttemptId::now_v7())),
            ),
        ]));
        active.insert_fetch("fetch".to_owned(), project);

        let dispatched_deriver_path = match &active.0.lock()["build"].pending {
            PendingJob::Compute(build) => build.job.build.drv_path.clone(),
            _ => unreachable!(),
        };
        let expected_deriver_decision_for_build_job_output_own_derivation_path = Ok(
            UploadedStorePathDeriverChoice::DispatchedBuildJobOutputDerivation {
                dispatched_deriver_path,
            },
        );
        let expected_no_recorded_deriver_choice_for_unlisted_output_upload =
            Ok(UploadedStorePathDeriverChoice::NoRecordedDeriver);
        let expected_uploaded_store_path_deriver_choice_use_worker_stated_deriver =
            Ok(UploadedStorePathDeriverChoice::UseWorkerStatedDeriver);
        assert_eq!(
            active.deriver_decision_for_job_upload("build", &output),
            expected_deriver_decision_for_build_job_output_own_derivation_path
        );
        assert_eq!(
            active.deriver_decision_for_job_upload("build", &other),
            expected_no_recorded_deriver_choice_for_unlisted_output_upload
        );
        assert_eq!(
            active.deriver_decision_for_job_upload("eval", &other),
            expected_uploaded_store_path_deriver_choice_use_worker_stated_deriver
        );
        assert_eq!(
            active.deriver_decision_for_job_upload("fetch", &other),
            expected_uploaded_store_path_deriver_choice_use_worker_stated_deriver
        );
        assert_eq!(
            active.deriver_decision_for_job_upload("exec", &other),
            expected_uploaded_store_path_deriver_choice_use_worker_stated_deriver
        );
        assert_eq!(
            active.deriver_decision_for_job_upload("gone", &other),
            Err("This session does not run job gone.".to_owned())
        );
    }

    pub(in crate::handler) fn pending_eval() -> PendingJob {
        PendingJob::Eval(PendingEvalJob {
            evaluation_id: EvaluationId::now_v7(),
            task_id: None,
            project_id: ProjectId::now_v7(),
            commit_id: CommitId::now_v7(),
            repository: "https://example.com/repo".into(),
            job: FlakeJob {
                steps: vec![FlakeStep::EvaluateDerivations],
                source: FlakeSource::Repository {
                    url: "https://example.com/repo".into(),
                    commit: "abc123".into(),
                    fetch_submodules: false,
                },
                wildcards: vec!["*".into()],
                timeout_secs: None,
                input_overrides: vec![],
                input_update: None,
                flake_dir: None,
                run_overrides: None,
                nix_evaluation_fetch_url_access: Default::default(),
                nix_channels: None,
                hide_other_evaluations: false,
                project_id: None,
            },
            shared_direct_input_store_paths_with_probe_words_and_nar_sizes: Default::default(),
            queued_at: gradient_types::now(),
            ready_at: gradient_types::now(),
            rescore_count: 0,
            estimate: Default::default(),
            walk_mode: Default::default(),
            eval_index: 0,
            prioritized: false,
            build_request: false,
            continuation: None,
            evaluation_kind: gradient_entity::evaluation::EvaluationKind::Normal,
            flake_fetch_needs_secrets: false,
            derivation_batch_save_failure_message: None,
            allows_project_credentials_and_privileged_actions: true,
        })
    }

    pub(in crate::handler) fn pending_exec(
        attempt: gradient_types::ids::ExecJobAttemptId,
    ) -> PendingJob {
        let exec_job = gradient_types::ids::ExecJobId::now_v7();
        PendingJob::Exec(Box::new(gradient_scheduler::jobs::PendingExecJob {
            exec_job,
            node_index: 0,
            evaluation_id: EvaluationId::now_v7(),
            project_id: ProjectId::now_v7(),
            task_id: TaskId::now_v7(),
            project_name: "infra".into(),
            task_name: "master".into(),
            parent_job: None,
            entry_point: "apps.x86_64-linux.train".into(),
            repository: "https://example.com/repo".into(),
            commit: "abc123".into(),
            source_repository_commit: None,
            architecture: "x86_64-linux".into(),
            spec: Default::default(),
            image_path: None,
            retries_left: 0,
            keep_vm_running: false,
            attempts_done: 0,
            last_phase: None,
            shared_direct_input_store_paths_with_probe_words_and_nar_sizes: Default::default(),
            queued_at: gradient_types::now(),
            ready_at: gradient_types::now(),
            rescore_count: 0,
            api_url: "http://127.0.0.1:3000".into(),
            assignment: Some(gradient_scheduler::jobs::ExecAssignment {
                exec_job,
                attempt,
                number: 1,
                retries_cap: 0,
                token_hash: String::new(),
                token_expires_at: gradient_types::now(),
                master_port: None,
            }),
            secrets: Default::default(),
            allows_project_credentials_and_privileged_actions: true,
        }))
    }

    pub(in crate::handler) fn current_assignment(
        active: &ActiveJobs,
        job_id: &str,
    ) -> UploadAssignment {
        let stated = active.assignment_id(job_id).unwrap().to_string();
        active
            .for_assignment(job_id.to_owned(), &stated, false)
            .unwrap_or_else(|refusal| panic!("{refusal:?}"))
    }

    pub(in crate::handler) fn job_waiting_for_output(assignment_id: DispatchedJobId) -> ActiveJobs {
        ActiveJobs::from(HashMap::from([(
            JOB.to_owned(),
            ActiveJob {
                assignment_id,
                pending: pending_eval(),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: Some(Arc::default()),
            },
        )]))
    }

    #[tokio::test]
    async fn only_the_output_report_of_the_same_assignment_releases_waiting_uploads() {
        use gradient_fixtures::mock::empty_db;
        use gradient_test_support::state::test_state;

        let state = test_state(empty_db());
        let (mut session, _sent, _admitted) = TestSession::new(&state).await;
        session.active = job_waiting_for_output(DispatchedJobId::now_v7());
        let assignment_id = session.register_test_worker_with_job().await;
        let report = |assignment_id: String, update| ClientMessage::JobUpdate {
            job_id: JOB.into(),
            assignment_id,
            update,
            update_number: 0,
        };
        let output = || JobUpdateKind::BuildOutput {
            build_id: String::new(),
            outputs: Vec::new(),
            metrics: None,
            substituted: false,
            used_compile_cache: false,
        };
        let waiting = current_assignment(&session.active, JOB).outputs_reported;
        let (mut ctx, uploads) = session.split();

        ctx.handle(
            report(DispatchedJobId::now_v7().to_string(), output()),
            uploads,
        )
        .await;
        assert!(waiting.must_wait(), "another assignment reported");
        ctx.handle(
            report(assignment_id.clone(), JobUpdateKind::Fetching),
            uploads,
        )
        .await;
        assert!(waiting.must_wait(), "no output was reported");
        ctx.handle(report(assignment_id, output()), uploads).await;
        assert!(!waiting.must_wait());
        drop(session.active.remove(JOB));
        assert!(matches!(
            waiting.wait_until_write_allowed().await,
            Ok(OutputSaveState::RecordedByUpload)
        ));
    }

    pub(in crate::handler) fn job_assignment(
        job_id: &str,
        job: gradient_wire::types::Job,
        pending: PendingJob,
    ) -> Assignment {
        let now = gradient_types::now();
        Assignment {
            job,
            ram_need: Default::default(),
            outputs_present: false,
            project_id: ProjectId::now_v7(),
            assignment_record: gradient_scheduler::jobs::AssignmentRecord {
                job_id: job_id.into(),
                assignment_id: DispatchedJobId::now_v7(),
                kind: gradient_entity::dispatched_job::DispatchedJobKind::Exec,
                derivation_build: None,
                evaluation_id: EvaluationId::now_v7(),
                project: ProjectId::now_v7(),
                task: None,
                score: 0.0,
                queued_at: now,
                ready_at: now,
                score_breakdown: serde_json::Value::Null,
                worker_context: serde_json::Value::Null,
                job_context: serde_json::Value::Null,
                instance_context: serde_json::Value::Null,
                substitute: false,
                output_names: vec![],
                choice: None,
                slot_busy_seconds: None,
                exec: None,
                prior_refusals: None,
            },
            pending,
            input_closure_rows: Vec::new(),
            assignment_kind: gradient_scheduler::jobs::DispatchAction::ClaimAndAssign,
        }
    }

    pub(in crate::handler) struct TestSession {
        pub writer: ProtoWriter,
        pub handles: SessionHandles,
        pub scheduler: Arc<Scheduler>,
        pub limits: ConnectionLimits,
        pub job_events: JobEvents,
        pub logs: LogLane,
        pub active: ActiveJobs,
        pub uploads: UploadSession,
        pub worker_store_path_bloom_filter_chunk_collector:
            WorkerStorePathBloomFilterChunkCollector,
    }

    pub(in crate::handler) fn make_empty_upload_session_for_test(
        state: &Arc<ServerState>,
    ) -> (UploadSession, mpsc::UnboundedReceiver<Admitted>) {
        let (admission, admitted) = state.memory.upload_admission.open_session("test");
        let uploads = UploadSession {
            admission,
            table: UploadTable::default(),
            partials: gradient_storage::PartialStore::new(tempfile::TempDir::new().unwrap().keep())
                .unwrap(),
            retain_up_to: 0,
            idle_lease: Duration::from_secs(300),
            upload_storage_by_job_id: Default::default(),
            in_flight_output_bytes_by_job_id: Default::default(),
        };
        (uploads, admitted)
    }

    impl TestSession {
        pub(in crate::handler) async fn new(
            state: &Arc<ServerState>,
        ) -> (
            Self,
            mpsc::Receiver<Bytes>,
            mpsc::UnboundedReceiver<Admitted>,
        ) {
            let scheduler = Arc::new(Scheduler::new(Arc::clone(state)));
            scheduler.spawn_core(None).await.expect("core actor");
            let (writer, sent) = ProtoWriter::spy(Duration::from_secs(5));
            let job_events = JobEvents::spawn(
                &state.shutdown,
                "w1",
                SchedulerJobEvents {
                    scheduler: Arc::clone(&scheduler),
                    peer_id: "w1".into(),
                    active: ActiveJobs::default(),
                },
            );
            let active = ActiveJobs::from(HashMap::from([(
                JOB.to_owned(),
                ActiveJob {
                    assignment_id: DispatchedJobId::now_v7(),
                    pending: pending_eval(),
                    cluster: None,
                    input_closure_set: Default::default(),
                    drv_probe_words: Vec::new(),
                    cache_full_refusal: false,
                    early_build_result: None,
                },
            )]));
            let (uploads, admitted) = make_empty_upload_session_for_test(state);
            let session = Self {
                writer,
                handles: SessionHandles::from_state(state),
                scheduler,
                limits: ConnectionLimits::new(1, 1),
                job_events,
                logs: LogLane::spawn(&state.shutdown, |_, _| async {}),
                active,
                uploads,
                worker_store_path_bloom_filter_chunk_collector: Default::default(),
            };
            (session, sent, admitted)
        }

        pub(in crate::handler) async fn register_test_worker_with_job(&self) -> String {
            use gradient_pool::ProjectAccess;
            use std::collections::HashSet;

            let running = self.active.pending();
            let assignment_id = running[0].assignment_id.to_string();
            let project = running[0].job.project_id();
            let (port, _signals) = tokio::sync::mpsc::unbounded_channel();
            self.scheduler
                .reattach_worker(
                    "w1",
                    gradient_wire::types::GradientCapabilities {
                        eval: true,
                        ..Default::default()
                    },
                    ProjectAccess::OnlyListedProjects(HashSet::from([project])),
                    Arc::new(port),
                    running,
                    gradient_scheduler::ConnectionFacts {
                        reclaims_jobs: true,
                        protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
                        ..Default::default()
                    },
                    tokio::sync::mpsc::unbounded_channel().0,
                )
                .await
                .expect("the worker registers");
            assignment_id
        }

        pub(in crate::handler) fn split(&mut self) -> (InboundContext<'_>, &mut UploadSession) {
            (
                InboundContext {
                    writer: &self.writer,
                    handles: &self.handles,
                    scheduler: &self.scheduler,
                    peer_id: "w1",
                    limits: &self.limits,
                    active: &self.active,
                    job_events: &self.job_events,
                    logs: &self.logs,
                    dialed: None,
                    registration: None,
                    worker_store_path_bloom_filter_chunk_collector: &mut self
                        .worker_store_path_bloom_filter_chunk_collector,
                },
                &mut self.uploads,
            )
        }
    }

    pub(in crate::handler) fn decode(bytes: Bytes) -> ServerMessage {
        gradient_wire::codec::from_bytes::<ServerMessage>(
            bytes,
            *gradient_wire::PROTO_VERSIONS.end(),
        )
        .expect("deserialise ServerMessage")
    }
}

#[cfg(test)]
mod assignment_response_tests {
    use super::fixture::{make_empty_upload_session_for_test, pending_eval};
    use super::*;
    use crate::handler::job_events::SchedulerJobEvents;
    use gradient_fixtures::mock::{empty_db, mock_db};
    use gradient_test_support::prelude::*;
    use gradient_types::events::Event;
    use sea_orm::MockExecResult;
    use std::time::Duration;
    use tokio::sync::Semaphore;

    fn detached_writer() -> ProtoWriter {
        ProtoWriter::spy(Duration::from_secs(1)).0
    }

    #[tokio::test]
    async fn a_rejected_assignment_closes_its_assignment_row() {
        let db = mock_db()
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let log_db = db.clone();
        let state = test_state(db);
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        scheduler.spawn_core(None).await.expect("core actor");
        let writer = detached_writer();
        let limits = ConnectionLimits::new(1, 1);
        let job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            SchedulerJobEvents {
                scheduler: Arc::clone(&scheduler),
                peer_id: "w1".into(),
                active: ActiveJobs::default(),
            },
        );
        let assignment_id = DispatchedJobId::now_v7();
        let active = ActiveJobs::from(HashMap::from([(
            "j1".to_owned(),
            ActiveJob {
                assignment_id,
                pending: pending_eval(),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        )]));

        let mut ctx = InboundContext {
            writer: &writer,
            handles: &SessionHandles::from_state(&state),
            scheduler: &scheduler,
            peer_id: "w1",
            limits: &limits,
            active: &active,
            job_events: &job_events,
            logs: &LogLane::spawn(&state.shutdown, |_, _| async {}),
            dialed: None,
            registration: None,
            worker_store_path_bloom_filter_chunk_collector: &mut Default::default(),
        };
        let (mut uploads, _admitted) = make_empty_upload_session_for_test(&state);
        ctx.on_assign_job_response(
            "j1".into(),
            false,
            Some("at capacity".into()),
            None,
            false,
            &mut uploads,
        )
        .await;

        assert!(active.pending().is_empty());
        let log = log_db.into_transaction_log();
        let close = log
            .iter()
            .flat_map(|t| t.statements())
            .find(|s| s.sql.starts_with("UPDATE \"dispatched_job\""))
            .expect("the rejection closes the row it was handed");
        assert!(
            format!("{:?}", close.values).contains(&assignment_id.to_string()),
            "{:?}",
            close.values
        );
    }

    #[tokio::test]
    async fn an_accepted_assignment_keeps_its_row_open() {
        let db = empty_db();
        let log_db = db.clone();
        let state = test_state(db);
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        scheduler.spawn_core(None).await.expect("core actor");
        let writer = detached_writer();
        let limits = ConnectionLimits::new(1, 1);
        let job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            SchedulerJobEvents {
                scheduler: Arc::clone(&scheduler),
                peer_id: "w1".into(),
                active: ActiveJobs::default(),
            },
        );
        let active = ActiveJobs::from(HashMap::from([(
            "j1".to_owned(),
            ActiveJob {
                assignment_id: DispatchedJobId::now_v7(),
                pending: pending_eval(),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        )]));

        let mut ctx = InboundContext {
            writer: &writer,
            handles: &SessionHandles::from_state(&state),
            scheduler: &scheduler,
            peer_id: "w1",
            limits: &limits,
            active: &active,
            job_events: &job_events,
            logs: &LogLane::spawn(&state.shutdown, |_, _| async {}),
            dialed: None,
            registration: None,
            worker_store_path_bloom_filter_chunk_collector: &mut Default::default(),
        };
        let (mut uploads, _admitted) = make_empty_upload_session_for_test(&state);
        ctx.on_assign_job_response("j1".into(), true, None, None, false, &mut uploads)
            .await;

        assert!(active.contains("j1"));
        assert!(log_db.into_transaction_log().is_empty());
    }

    #[tokio::test]
    async fn an_answer_for_a_job_this_session_was_not_handed_changes_nothing() {
        let db = empty_db();
        let log_db = db.clone();
        let state = test_state(db);
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        scheduler.spawn_core(None).await.expect("core actor");
        let writer = detached_writer();
        let limits = ConnectionLimits::new(1, 1);
        let job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            SchedulerJobEvents {
                scheduler: Arc::clone(&scheduler),
                peer_id: "w1".into(),
                active: ActiveJobs::default(),
            },
        );
        let active = ActiveJobs::from(HashMap::new());

        let mut ctx = InboundContext {
            writer: &writer,
            handles: &SessionHandles::from_state(&state),
            scheduler: &scheduler,
            peer_id: "w1",
            limits: &limits,
            active: &active,
            job_events: &job_events,
            logs: &LogLane::spawn(&state.shutdown, |_, _| async {}),
            dialed: None,
            registration: None,
            worker_store_path_bloom_filter_chunk_collector: &mut Default::default(),
        };
        let (mut uploads, _admitted) = make_empty_upload_session_for_test(&state);
        ctx.on_assign_job_response(
            "build:foreign".into(),
            false,
            None,
            None,
            false,
            &mut uploads,
        )
        .await;
        ctx.on_assign_job_response(
            "build:foreign".into(),
            true,
            None,
            Some("10.0.0.5:22".into()),
            false,
            &mut uploads,
        )
        .await;
        ctx.on_eval_message(
            "eval:foreign".into(),
            gradient_wire::types::EvalMessageLevel::Error,
            "source".into(),
            "injected".into(),
        )
        .await;

        assert!(log_db.into_transaction_log().is_empty());
    }

    #[tokio::test]
    async fn a_progress_report_is_held_in_memory_and_broadcast() {
        let db = empty_db();
        let log_db = db.clone();
        let state = test_state(db);
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        let writer = detached_writer();
        let limits = ConnectionLimits::new(1, 1);
        let job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            SchedulerJobEvents {
                scheduler: Arc::clone(&scheduler),
                peer_id: "w1".into(),
                active: ActiveJobs::default(),
            },
        );
        let shared_build = DerivationBuildId::now_v7();
        let active = ActiveJobs::from(HashMap::from([(
            "j1".to_owned(),
            ActiveJob {
                assignment_id: DispatchedJobId::now_v7(),
                pending: super::fixture::pending_build(shared_build),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        )]));
        let mut events = state.events.subscribe();
        let progress = BuildProgress {
            phase: BuildProgressPhase::Upload,
            bytes_done: 512,
            bytes_total: Some(2048),
            paths_done: 1,
            paths_total: Some(2),
        };

        let ctx = InboundContext {
            writer: &writer,
            handles: &SessionHandles::from_state(&state),
            scheduler: &scheduler,
            peer_id: "w1",
            limits: &limits,
            active: &active,
            job_events: &job_events,
            logs: &LogLane::spawn(&state.shutdown, |_, _| async {}),
            dialed: None,
            registration: None,
            worker_store_path_bloom_filter_chunk_collector: &mut Default::default(),
        };
        ctx.on_build_progress("j1", &shared_build.to_string(), progress);
        ctx.on_build_progress("j1", "not-a-uuid", progress);
        ctx.on_build_progress("j1", &DerivationBuildId::now_v7().to_string(), progress);
        ctx.on_build_progress("foreign", &shared_build.to_string(), progress);

        assert_eq!(
            state
                .memory
                .build_progress
                .get(&shared_build, Instant::now()),
            Some(progress)
        );
        match events.try_recv().map(|env| env.event.clone()) {
            Ok(Event::BuildProgress(sent)) => {
                assert_eq!(sent.derivation_build, shared_build);
                assert_eq!(sent.progress, progress);
            }
            other => panic!("expected BuildProgress, got {other:?}"),
        }
        assert!(events.try_recv().is_err());
        assert!(log_db.into_transaction_log().is_empty());
    }

    #[tokio::test]
    async fn download_progress_of_a_sbom_outputs_job_logs_no_warning() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let state = test_state(empty_db());
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        let writer = detached_writer();
        let limits = ConnectionLimits::new(1, 1);
        let job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            SchedulerJobEvents {
                scheduler: Arc::clone(&scheduler),
                peer_id: "w1".into(),
                active: ActiveJobs::default(),
            },
        );
        let active = ActiveJobs::default();
        let ctx = InboundContext {
            writer: &writer,
            handles: &SessionHandles::from_state(&state),
            scheduler: &scheduler,
            peer_id: "w1",
            limits: &limits,
            active: &active,
            job_events: &job_events,
            logs: &LogLane::spawn(&state.shutdown, |_, _| async {}),
            dialed: None,
            registration: None,
            worker_store_path_bloom_filter_chunk_collector: &mut Default::default(),
        };
        let key = gradient_scheduler::jobs::sbom_outputs_job_key(
            gradient_types::ids::EvaluationId::now_v7(),
            gradient_types::ids::DerivationId::now_v7(),
            "a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0",
        );
        let progress = BuildProgress {
            phase: BuildProgressPhase::Download,
            bytes_done: 512,
            bytes_total: Some(2048),
            paths_done: 0,
            paths_total: Some(1),
        };
        let warnings = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&warnings);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || {
                counted.fetch_add(1, Ordering::Relaxed);
                std::io::sink()
            })
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            ctx.on_build_progress(&key, &key, progress);
        });

        assert_eq!(warnings.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn an_eval_progress_report_is_held_in_memory_and_broadcast() {
        let db = empty_db();
        let state = test_state(db);
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        let writer = detached_writer();
        let limits = ConnectionLimits::new(1, 1);
        let job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            SchedulerJobEvents {
                scheduler: Arc::clone(&scheduler),
                peer_id: "w1".into(),
                active: ActiveJobs::default(),
            },
        );
        let pending = pending_eval();
        let PendingJob::Eval(job) = &pending else {
            unreachable!()
        };
        let (evaluation_id, task) = (job.evaluation_id, job.task_id);
        let active = ActiveJobs::from(HashMap::from([(
            "job-1".to_owned(),
            ActiveJob {
                assignment_id: DispatchedJobId::now_v7(),
                pending,
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        )]));
        let mut events = state.events.subscribe();

        let ctx = InboundContext {
            writer: &writer,
            handles: &SessionHandles::from_state(&state),
            scheduler: &scheduler,
            peer_id: "w1",
            limits: &limits,
            active: &active,
            job_events: &job_events,
            logs: &LogLane::spawn(&state.shutdown, |_, _| async {}),
            dialed: None,
            registration: None,
            worker_store_path_bloom_filter_chunk_collector: &mut Default::default(),
        };
        ctx.on_eval_progress("job-1", WireEvalProgress::Evaluating { thunks: 42 });
        ctx.on_eval_progress("unknown-job", WireEvalProgress::Evaluating { thunks: 1 });

        let expected = EvaluationProgress::Evaluating { thunks: 42 };
        assert_eq!(
            state
                .memory
                .eval_progress
                .get(&evaluation_id, Instant::now()),
            Some(expected.clone())
        );
        match events.try_recv().map(|env| env.event.clone()) {
            Ok(Event::EvaluationActivity(sent)) => {
                assert_eq!(
                    (sent.evaluation_id, sent.task, sent.progress),
                    (evaluation_id, task, expected)
                );
            }
            other => panic!("expected evaluation.activity, got {other:?}"),
        }
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn the_counter_sums_the_latest_count_of_every_member() {
        let state = test_state(empty_db());
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        let writer = detached_writer();
        let limits = ConnectionLimits::new(1, 1);
        let job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            SchedulerJobEvents {
                scheduler: Arc::clone(&scheduler),
                peer_id: "w1".into(),
                active: ActiveJobs::default(),
            },
        );
        let pending = pending_eval();
        let PendingJob::Eval(job) = &pending else {
            unreachable!()
        };
        let evaluation_id = job.evaluation_id;
        let attempt = Some(gradient_types::ids::ClusterAttemptId::now_v7());
        let member = |pending: PendingJob| ActiveJob {
            assignment_id: DispatchedJobId::now_v7(),
            pending,
            cluster: attempt,
            input_closure_set: Default::default(),
            drv_probe_words: Vec::new(),
            cache_full_refusal: false,
            early_build_result: None,
        };
        let active = ActiveJobs::from(HashMap::from([
            ("member-a".to_owned(), member(pending.clone())),
            ("member-b".to_owned(), member(pending)),
        ]));
        let mut events = state.events.subscribe();
        let ctx = InboundContext {
            writer: &writer,
            handles: &SessionHandles::from_state(&state),
            scheduler: &scheduler,
            peer_id: "w1",
            limits: &limits,
            active: &active,
            job_events: &job_events,
            logs: &LogLane::spawn(&state.shutdown, |_, _| async {}),
            dialed: None,
            registration: None,
            worker_store_path_bloom_filter_chunk_collector: &mut Default::default(),
        };

        ctx.on_eval_progress("member-a", WireEvalProgress::Evaluating { thunks: 10 });
        ctx.on_eval_progress("member-b", WireEvalProgress::Evaluating { thunks: 5 });
        ctx.on_eval_progress("member-a", WireEvalProgress::Evaluating { thunks: 12 });

        let mut published = Vec::new();
        while let Ok(env) = events.try_recv() {
            if let Event::EvaluationActivity(sent) = env.event.clone()
                && let EvaluationProgress::Evaluating { thunks } = sent.progress
            {
                published.push(thunks);
            }
        }
        assert_eq!(published, vec![10, 15, 17]);
        assert_eq!(
            state
                .memory
                .eval_progress
                .get(&evaluation_id, Instant::now()),
            Some(EvaluationProgress::Evaluating { thunks: 17 })
        );
    }

    #[tokio::test]
    async fn a_cache_query_for_an_owned_job_is_answered_without_the_scheduler() {
        let state = test_state(empty_db());
        let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
        let (writer, mut sent) = ProtoWriter::spy(Duration::from_secs(1));
        let limits = ConnectionLimits::new(1, 1);
        let job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            SchedulerJobEvents {
                scheduler: Arc::clone(&scheduler),
                peer_id: "w1".into(),
                active: ActiveJobs::default(),
            },
        );
        let active = ActiveJobs::from(HashMap::from([(
            "j1".to_owned(),
            ActiveJob {
                assignment_id: DispatchedJobId::now_v7(),
                pending: pending_eval(),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        )]));

        let ctx = InboundContext {
            writer: &writer,
            handles: &SessionHandles::from_state(&state),
            scheduler: &scheduler,
            peer_id: "w1",
            limits: &limits,
            active: &active,
            job_events: &job_events,
            logs: &LogLane::spawn(&state.shutdown, |_, _| async {}),
            dialed: None,
            registration: None,
            worker_store_path_bloom_filter_chunk_collector: &mut Default::default(),
        };
        assert!(
            ctx.rpc()
                .serve(ClientMessage::CacheQuery {
                    job_id: "j1".into(),
                    query_id: "q1".into(),
                    paths: vec!["/nix/store/00000000000000000000000000000000-a".into()],
                    nar_sizes: vec![None],
                    mode: gradient_wire::types::QueryMode::Pull,
                    external: false,
                })
                .is_none()
        );

        let reply = tokio::time::timeout(Duration::from_secs(5), sent.recv())
            .await
            .expect("answered before the scheduler's call timeout")
            .expect("reply sent");
        let reply = gradient_wire::codec::from_bytes::<ServerMessage>(
            reply,
            *gradient_wire::PROTO_VERSIONS.end(),
        )
        .expect("deserialise");
        assert!(
            matches!(
                &reply,
                ServerMessage::CacheStatus { query_id, .. } | ServerMessage::CacheError { query_id, .. }
                    if query_id == "q1"
            ),
            "{reply:?}"
        );
    }

    fn empty_mock_rows_for_ifd_reference_closure_store_path_hashes()
    -> Vec<std::collections::BTreeMap<String, sea_orm::Value>> {
        Vec::new()
    }

    #[tokio::test]
    async fn a_cache_query_for_a_job_no_session_runs_is_refused_and_the_next_is_answered() {
        use super::fixture::{JOB, TestSession, decode};
        use gradient_entity::EXAMPLE_ORIGINAL_HASH;

        let cache_db = gradient_fixtures::mock::mock_db()
            .append_query_results([empty_mock_rows_for_ifd_reference_closure_store_path_hashes()])
            .append_query_results([Vec::<gradient_entity::cached_path::Model>::new()])
            .into_connection();
        let state = TestState::new().cache_db(cache_db).build();
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        let query = |job_id: &str, query_id: &str| ClientMessage::CacheQuery {
            job_id: job_id.into(),
            query_id: query_id.into(),
            paths: vec![format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-a")],
            nar_sizes: vec![None],
            mode: gradient_wire::types::QueryMode::Normal,
            external: false,
        };
        let mut reply = async || {
            let bytes = tokio::time::timeout(Duration::from_secs(5), sent.recv())
                .await
                .expect("answered")
                .expect("reply sent");
            decode(bytes)
        };

        let unknown = query("unknown", "q1");
        let unknown = ctx.rpc().serve(unknown).expect("left to the session");
        assert!(ctx.handle(unknown, uploads).await);
        let refused = reply().await;
        assert!(
            matches!(&refused, ServerMessage::CacheError { query_id, .. } if query_id == "q1"),
            "{refused:?}"
        );

        ctx.rpc().serve(query(JOB, "q2"));
        let answered = reply().await;
        assert!(
            matches!(&answered, ServerMessage::CacheStatus { query_id, .. } if query_id == "q2"),
            "{answered:?}"
        );
    }

    #[tokio::test]
    async fn host_key_observations_for_an_unknown_fetch_are_refused() {
        use super::fixture::TestSession;
        use gradient_wire::messages::WorkerReportAssignment;

        let state = test_state(empty_db());
        let (mut session, _sent, _admitted) = TestSession::new(&state).await;
        let (ctx, _uploads) = session.split();

        let admitted = ctx
            .admit(ClientMessage::SshHostKeyObservations {
                assignment: WorkerReportAssignment::Fetch {
                    fetch_id: "gone".into(),
                },
                observations: Vec::new(),
            })
            .await;

        assert!(admitted.is_none());
    }

    #[tokio::test]
    async fn a_malformed_path_refuses_only_its_message() {
        use super::fixture::{TestSession, decode};

        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let assignment_id = session.register_test_worker_with_job().await;
        let (mut ctx, uploads) = session.split();
        let malformed = evaluation_result_message(&assignment_id, Some("abc-a.drv"));

        assert!(ctx.handle(malformed, uploads).await);
        assert!(matches!(
            decode(sent.try_recv().expect("a refusal")),
            ServerMessage::Error { code: 400, .. }
        ));
    }

    const UPDATE_NUMBER: u64 = 7;

    fn evaluation_result_message(assignment_id: &str, drv_path: Option<&str>) -> ClientMessage {
        let derivations = drv_path
            .map(|drv_path| gradient_wire::types::DiscoveredDerivation {
                attr: "a".into(),
                drv_path: drv_path.into(),
                ..Default::default()
            })
            .into_iter()
            .collect();
        ClientMessage::JobUpdate {
            job_id: super::fixture::JOB.into(),
            assignment_id: assignment_id.to_owned(),
            update: JobUpdateKind::EvalResult {
                derivations,
                warnings: vec![],
                errors: vec![],
            },
            update_number: UPDATE_NUMBER,
        }
    }

    #[derive(Clone)]
    struct WaitingReportSaver(Arc<Semaphore>);

    impl crate::handler::job_events::ApplyJobEvent for WaitingReportSaver {
        async fn apply(
            &self,
            _event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            self.0.acquire().await.expect("never closed").forget();
            Ok(())
        }
    }

    async fn wait_for_server_message(
        sent: &mut tokio::sync::mpsc::Receiver<bytes::Bytes>,
    ) -> ServerMessage {
        let bytes = tokio::time::timeout(Duration::from_secs(60), sent.recv())
            .await
            .expect("the server answers")
            .expect("the session is open");
        super::fixture::decode(bytes)
    }

    #[tokio::test]
    async fn store_results_while_save_blocked() {
        use super::fixture::{JOB, TestSession};

        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let assignment_id = session.register_test_worker_with_job().await;
        let saves = Arc::new(Semaphore::new(0));
        session.job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            WaitingReportSaver(Arc::clone(&saves)),
        );
        let (mut ctx, uploads) = session.split();

        for received in 1..=gradient_wire::EVAL_RESULT_WINDOW {
            let handled = ctx.handle(evaluation_result_message(&assignment_id, None), uploads);
            assert!(
                tokio::time::timeout(Duration::from_secs(5), handled)
                    .await
                    .unwrap_or_else(|_| panic!("result {received} waits for the save"))
            );
        }
        assert!(sent.try_recv().is_err(), "nothing is saved yet");

        saves.add_permits(Semaphore::MAX_PERMITS);
        for _ in 0..gradient_wire::EVAL_RESULT_WINDOW {
            assert_eq!(
                wait_for_server_message(&mut sent).await,
                ServerMessage::JobUpdateAcknowledged {
                    job_id: JOB.into(),
                    update_number: UPDATE_NUMBER
                }
            );
        }
    }

    #[tokio::test]
    async fn acknowledges_refused_results_and_results_with_an_old_assignment_after_they_are_applied()
     {
        use super::fixture::{JOB, TestSession};

        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let assignment_id = session.register_test_worker_with_job().await;
        let saves = Arc::new(Semaphore::new(0));
        let saver = WaitingReportSaver(Arc::clone(&saves));
        session.job_events = JobEvents::spawn(&state.shutdown, "w1", saver);
        let (mut ctx, uploads) = session.split();
        let acknowledged = ServerMessage::JobUpdateAcknowledged {
            job_id: JOB.into(),
            update_number: UPDATE_NUMBER,
        };

        let of_old_assignment =
            evaluation_result_message(&DispatchedJobId::now_v7().to_string(), None);
        assert!(ctx.handle(of_old_assignment, uploads).await);
        assert!(sent.try_recv().is_err(), "nothing is saved yet");
        saves.add_permits(1);
        assert_eq!(wait_for_server_message(&mut sent).await, acknowledged);

        let malformed = evaluation_result_message(&assignment_id, Some("abc-a.drv"));
        assert!(ctx.handle(malformed, uploads).await);
        assert!(matches!(
            wait_for_server_message(&mut sent).await,
            ServerMessage::Error { code: 400, .. }
        ));
        assert!(sent.try_recv().is_err(), "the refusal is not applied yet");
        saves.add_permits(1);
        assert_eq!(wait_for_server_message(&mut sent).await, acknowledged);
    }

    #[tokio::test]
    async fn aborts_the_job_of_a_result_that_the_session_does_not_hold() {
        use super::fixture::{JOB, TestSession};

        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let assignment_id = session.active.pending()[0].assignment_id.to_string();
        let (mut ctx, uploads) = session.split();

        let result = evaluation_result_message(&assignment_id, None);
        assert!(ctx.handle(result, uploads).await);
        assert!(matches!(
            wait_for_server_message(&mut sent).await,
            ServerMessage::AbortJob { job_id, .. } if job_id == JOB
        ));
        assert!(
            sent.try_recv().is_err(),
            "an unsaved result has no acknowledgement"
        );
    }

    #[derive(Clone)]
    struct PanickingReportSaver;

    impl crate::handler::job_events::ApplyJobEvent for PanickingReportSaver {
        async fn apply(
            &self,
            event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            if !matches!(event, JobEvent::ResultRejected { .. }) {
                panic!("the save fails");
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn acknowledges_a_result_whose_save_panics_after_the_evaluation_fails() {
        use super::fixture::{JOB, TestSession};

        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let assignment_id = session.register_test_worker_with_job().await;
        session.job_events = JobEvents::spawn(&state.shutdown, "w1", PanickingReportSaver);
        let (mut ctx, uploads) = session.split();

        let result = evaluation_result_message(&assignment_id, None);
        assert!(ctx.handle(result, uploads).await);
        assert_eq!(
            wait_for_server_message(&mut sent).await,
            ServerMessage::JobUpdateAcknowledged {
                job_id: JOB.into(),
                update_number: UPDATE_NUMBER
            }
        );
    }

    #[tokio::test]
    async fn closes_the_session_without_an_acknowledgement_after_a_failed_save() {
        use super::fixture::TestSession;
        use crate::handler::session_actor::tests::registration_and_a_running_job;

        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let assignment_id = session.register_test_worker_with_job().await;
        let (mut registration, _, _assignments) =
            registration_and_a_running_job(empty_db(), DispatchedJobId::now_v7()).await;
        let (port, mut signals) = tokio::sync::mpsc::unbounded_channel();
        registration.port = Arc::new(port);
        tokio::time::pause();
        let scheduler_without_core = SchedulerJobEvents {
            scheduler: Arc::new(Scheduler::new(Arc::clone(&state))),
            peer_id: "w1".into(),
            active: ActiveJobs::default(),
        };
        session.job_events = JobEvents::spawn(&state.shutdown, "w1", scheduler_without_core);
        let (mut ctx, uploads) = session.split();
        ctx.registration = Some(&registration);

        let result = evaluation_result_message(&assignment_id, None);
        assert!(ctx.handle(result, uploads).await);
        let closed =
            async { while !matches!(signals.recv().await, Some(SessionSignal::Close { .. })) {} };
        tokio::time::timeout(Duration::from_secs(600), closed)
            .await
            .expect("the session closes");
        assert!(
            sent.try_recv().is_err(),
            "an unsaved result has no acknowledgement"
        );
    }

    #[tokio::test]
    async fn full_unsaved_budget_pauses_results_ack_and_abort_still_work() {
        use super::fixture::{JOB, TestSession};

        const FRAME_SIZE: usize = 100 * 1024 * 1024;
        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let assignment_id = session.register_test_worker_with_job().await;
        let saves = Arc::new(Semaphore::new(0));
        session.job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            WaitingReportSaver(Arc::clone(&saves)),
        );
        let scheduler = Arc::clone(&session.scheduler);
        let (mut ctx, uploads) = session.split();
        let result = || evaluation_result_message(&assignment_id, None);

        for _ in 0..2 {
            assert!(
                ctx.handle_frame_with_size(result(), FRAME_SIZE, uploads)
                    .await
            );
        }
        let mut over_budget =
            std::pin::pin!(ctx.handle_frame_with_size(result(), FRAME_SIZE, uploads));
        tokio::time::timeout(Duration::from_millis(200), over_budget.as_mut())
            .await
            .expect_err("the third result waits for a save");
        assert!(sent.try_recv().is_err(), "nothing is saved yet");

        let abort = scheduler.abort_job("w1", JOB.into(), "aborted by the test".into());
        assert!(
            tokio::time::timeout(Duration::from_secs(5), abort)
                .await
                .expect("the abort does not wait for the session")
        );

        saves.add_permits(1);
        assert_eq!(
            wait_for_server_message(&mut sent).await,
            ServerMessage::JobUpdateAcknowledged {
                job_id: JOB.into(),
                update_number: UPDATE_NUMBER
            }
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(5), over_budget)
                .await
                .expect("the save frees the budget")
        );
    }

    #[tokio::test]
    async fn result_over_unsaved_budget_accepted() {
        use super::fixture::{JOB, TestSession};
        use gradient_wire::MAX_UNSAVED_EVAL_RESULT_BYTES;

        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let assignment_id = session.register_test_worker_with_job().await;
        let saver = WaitingReportSaver(Arc::new(Semaphore::new(2)));
        session.job_events = JobEvents::spawn(&state.shutdown, "w1", saver);
        let (mut ctx, uploads) = session.split();

        for frame_size in [2 * MAX_UNSAVED_EVAL_RESULT_BYTES, usize::MAX / 2] {
            let result = evaluation_result_message(&assignment_id, None);
            let handled = ctx.handle_frame_with_size(result, frame_size, uploads);
            assert!(
                tokio::time::timeout(Duration::from_secs(5), handled)
                    .await
                    .expect("the result takes the whole budget")
            );
            assert_eq!(
                wait_for_server_message(&mut sent).await,
                ServerMessage::JobUpdateAcknowledged {
                    job_id: JOB.into(),
                    update_number: UPDATE_NUMBER
                }
            );
        }
    }

    #[tokio::test]
    async fn old_protocol_stops_at_64_unsaved_results_until_saved() {
        use super::fixture::TestSession;
        use crate::handler::job_events::JOB_EVENT_QUEUE;
        use crate::handler::session_actor::tests::capped_protocol_pair;
        use futures::StreamExt as _;

        let state = test_state(empty_db());
        let (mut session, _sent, _admitted) = TestSession::new(&state).await;
        let assignment_id = session.register_test_worker_with_job().await;
        let (socket, mut worker) =
            capped_protocol_pair(gradient_wire::NUMBERED_JOB_UPDATE_ACKNOWLEDGED_SINCE - 1).await;
        let (_reader, writer, _) = socket.split(Duration::from_secs(5), None, &state.shutdown);
        session.writer = writer;
        let saves = Arc::new(Semaphore::new(0));
        session.job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            WaitingReportSaver(Arc::clone(&saves)),
        );
        let mut unsaved = session.job_events.unapplied_report_count_receiver();
        let (mut ctx, uploads) = session.split();
        let result = || {
            let mut message = evaluation_result_message(&assignment_id, None);
            if let ClientMessage::JobUpdate { update_number, .. } = &mut message {
                *update_number = 0;
            }
            message
        };

        for _ in 0..JOB_EVENT_QUEUE {
            assert!(ctx.handle(result(), uploads).await);
        }
        let mut next = std::pin::pin!(ctx.handle(result(), uploads));
        tokio::time::timeout(Duration::from_millis(200), next.as_mut())
            .await
            .expect_err("all places are taken");

        saves.add_permits(JOB_EVENT_QUEUE + 1);
        let all_saved = async {
            assert!(next.await);
            unsaved
                .wait_for(|count| *count == 0)
                .await
                .expect("the lane is open");
        };
        tokio::time::timeout(Duration::from_secs(5), all_saved)
            .await
            .expect("a save frees a place");
        tokio::time::timeout(Duration::from_millis(200), worker.next())
            .await
            .expect_err("the older worker gets no message");
    }

    #[tokio::test]
    async fn a_message_whose_project_does_not_resolve_is_refused_in_the_reply_it_waits_for() {
        use super::fixture::{JOB, TestSession, decode};
        use gradient_entity::{EXAMPLE_ORIGINAL_HASH, UnresolvableProjectMapping};
        use gradient_wire::types::ImportOutcome;

        let state = TestState::new()
            .worker_db(empty_db())
            .store_path_mapping(Arc::new(UnresolvableProjectMapping))
            .build();
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        let asked = format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-hello.drv");

        let import = ClientMessage::ImportRequest {
            job_id: JOB.into(),
            request_id: "r1".into(),
            drv_paths: vec![asked.clone()],
        };
        assert!(ctx.handle(import, uploads).await);
        assert!(matches!(
            decode(sent.try_recv().expect("a refusal")),
            ServerMessage::ImportResult {
                request_id,
                outcome: ImportOutcome::Unknown { drv_path },
                ..
            } if request_id == "r1" && drv_path == asked
        ));

        let completed = ImportOutcome::Completed {
            realisations: Vec::new(),
        };
        let relayed = ctx
            .send_import_result_to_worker_and_clear_cached_input_closure_set_if_completed(
                JOB.into(),
                "r2".into(),
                completed,
            )
            .await;
        assert!(relayed);
        assert!(matches!(
            decode(sent.try_recv().expect("an answer")),
            ServerMessage::ImportResult {
                request_id,
                outcome: ImportOutcome::Failed { .. },
                ..
            } if request_id == "r2"
        ));
    }

    #[tokio::test]
    async fn an_import_request_of_an_evaluation_the_session_does_not_run_gets_an_answer() {
        use super::fixture::{TestSession, decode};
        use gradient_wire::types::ImportOutcome;

        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();

        let import = ClientMessage::ImportRequest {
            job_id: "gone".into(),
            request_id: "r1".into(),
            drv_paths: vec!["/nix/store/a.drv".into()],
        };
        assert!(ctx.handle(import, uploads).await);
        assert!(matches!(
            decode(sent.try_recv().expect("an answer")),
            ServerMessage::ImportResult {
                outcome: ImportOutcome::Unknown { .. },
                ..
            }
        ));
    }

    #[tokio::test]
    async fn relaying_import_answer_to_worker_replaces_active_evaluation_job_cached_readable_store_path_hash_set_only_for_completed_answer()
     {
        use super::fixture::{JOB, TestSession};

        let state = test_state(empty_db());
        let (mut session, _sent, _admitted) = TestSession::new(&state).await;
        let (ctx, _uploads) = session.split();
        let cached_allowed_hash_set_for_job_id = || match ctx
            .active
            .store_path_content_variant_reader_for_job(JOB, false)
        {
            Some(StorePathContentVariantReader::EvaluationJob(_, _, set)) => set,
            reader => panic!("{reader:?}"),
        };
        let import_outcomes_for_worker = [
            ImportOutcome::Completed {
                realisations: Vec::new(),
            },
            ImportOutcome::Failed {
                drv_path: "a.drv".into(),
                build_id: "b1".into(),
                status: "failed".into(),
            },
            ImportOutcome::Unknown {
                drv_path: "a.drv".into(),
            },
        ];

        let mut cached_readable_hash_set_still_same_object_for_each_relayed_import_answer =
            Vec::new();
        for outcome in import_outcomes_for_worker {
            let previous_set = cached_allowed_hash_set_for_job_id();
            assert!(
                ctx.send_import_result_to_worker_and_clear_cached_input_closure_set_if_completed(
                    JOB.into(),
                    "r1".into(),
                    outcome,
                )
                .await
            );
            cached_readable_hash_set_still_same_object_for_each_relayed_import_answer
                .push(cached_allowed_hash_set_for_job_id().shares_underlying_set(&previous_set));
        }

        assert_eq!(
            cached_readable_hash_set_still_same_object_for_each_relayed_import_answer,
            [false, true, true]
        );
    }

    #[tokio::test]
    async fn a_cache_status_names_the_paths_the_worker_asked_for() {
        use super::fixture::{JOB, TestSession, decode};
        use gradient_entity::{EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping};

        let stored = gradient_entity::cached_path::Model {
            hash: EXAMPLE_STORED_HASH.into(),
            nar_object_storage_key: EXAMPLE_STORED_HASH.into(),
            file_hash: Some("sha256:f".into()),
            ..Default::default()
        };
        let cache_db = gradient_fixtures::mock::mock_db()
            .append_query_results([empty_mock_rows_for_ifd_reference_closure_store_path_hashes()])
            .append_query_results([vec![stored]])
            .into_connection();
        let state = TestState::new()
            .cache_db(cache_db)
            .store_path_mapping(Arc::new(RotatedHashMapping))
            .build();
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (ctx, _uploads) = session.split();
        let asked = format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-hello");

        ctx.rpc().serve(ClientMessage::CacheQuery {
            job_id: JOB.into(),
            query_id: "q1".into(),
            paths: vec![asked.clone()],
            nar_sizes: vec![None],
            mode: gradient_wire::types::QueryMode::Normal,
            external: false,
        });
        let reply = tokio::time::timeout(Duration::from_secs(5), sent.recv())
            .await
            .expect("answered")
            .expect("reply sent");
        let ServerMessage::CacheStatus { cached, .. } = decode(reply) else {
            panic!("a CacheStatus")
        };
        assert_eq!(cached[0].path, asked);
    }

    #[tokio::test]
    async fn admit_maps_eval_source_ready_store_path_to_stored_form_with_rotated_non_identity_mapping()
     {
        use super::fixture::{JOB, TestSession, decode};
        use gradient_entity::{EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping};

        let state = TestState::new()
            .store_path_mapping(Arc::new(RotatedHashMapping))
            .build();
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (ctx, _uploads) = session.split();
        let source_ready = |job_id: &str| ClientMessage::EvalSourceReady {
            job_id: job_id.into(),
            store_path: format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-source"),
            fingerprint: "f".into(),
        };

        let (admitted, mapper) = ctx.admit(source_ready(JOB)).await.expect("admitted");
        assert!(mapper.is_some());
        assert!(
            matches!(admitted, ClientMessage::EvalSourceReady { store_path, .. }
            if store_path == format!("/nix/store/{EXAMPLE_STORED_HASH}-source"))
        );

        assert!(ctx.admit(source_ready("unknown")).await.is_none());
        let refusal = decode(sent.try_recv().expect("a refusal"));
        assert!(!format!("{refusal:?}").contains("/nix/store/"));
    }

    #[tokio::test]
    async fn a_malformed_cache_query_path_is_answered_as_not_cached() {
        use super::fixture::{JOB, TestSession, decode};
        use gradient_entity::{EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping};

        let stored = gradient_entity::cached_path::Model {
            hash: EXAMPLE_STORED_HASH.into(),
            nar_object_storage_key: EXAMPLE_STORED_HASH.into(),
            file_hash: Some("sha256:f".into()),
            ..Default::default()
        };
        let cache_db = gradient_fixtures::mock::mock_db()
            .append_query_results([empty_mock_rows_for_ifd_reference_closure_store_path_hashes()])
            .append_query_results([vec![stored]])
            .into_connection();
        let state = TestState::new()
            .cache_db(cache_db)
            .store_path_mapping(Arc::new(RotatedHashMapping))
            .build();
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (ctx, _uploads) = session.split();
        let asked = format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-hello");

        ctx.rpc().serve(ClientMessage::CacheQuery {
            job_id: JOB.into(),
            query_id: "q1".into(),
            paths: vec!["/nix/store/abc-malformed".into(), asked.clone()],
            nar_sizes: vec![None, None],
            mode: gradient_wire::types::QueryMode::Normal,
            external: false,
        });
        let reply = tokio::time::timeout(Duration::from_secs(5), sent.recv())
            .await
            .expect("answered")
            .expect("reply sent");
        let ServerMessage::CacheStatus { cached, .. } = decode(reply) else {
            panic!("a CacheStatus")
        };
        let cached: Vec<String> = cached.into_iter().map(|hit| hit.path).collect();
        assert_eq!(cached, vec![asked]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_is_answered_as_saved_entry_point_only_with_all_its_attributes() {
        use super::fixture::{JOB, TestSession, decode, pending_eval};
        use gradient_entity::evaluation::EvaluationStatus;

        let [saved, unsaved] =
            ["1", "2"].map(|digit| format!("/nix/store/{}-a.drv", digit.repeat(32)));
        let evaluation = EvaluationId::now_v7();
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::EvaluatingDerivation)
            .derivation(&saved)
            .inputs_recorded()
            .entry_point("saved")
            .derivation(&unsaved)
            .inputs_recorded()
            .into_database()
            .await;
        let graph = gradient_graph::Graph::new();
        let state = TestState::new()
            .worker_db(db.connection())
            .web_db(db.connection())
            .cache_db(db.connection())
            .graph(Arc::clone(&graph))
            .build();
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        graph
            .spawn(session.handles.db.clone(), None, None)
            .await
            .expect("graph writer");
        let PendingJob::Eval(mut job) = pending_eval() else {
            panic!("an evaluation job")
        };
        job.evaluation_id = evaluation;
        session.active = ActiveJobs::from(HashMap::from([(
            JOB.to_owned(),
            ActiveJob {
                assignment_id: DispatchedJobId::now_v7(),
                pending: PendingJob::Eval(job),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        )]));
        session.register_test_worker_with_job().await;
        let (ctx, _uploads) = session.split();
        let rpc = ctx.rpc();
        let mut ask = async |drv_paths: &[&String], attributes: &[&str]| {
            rpc.serve(ClientMessage::QueryKnownDerivations {
                job_id: JOB.into(),
                query_id: "q1".into(),
                drv_paths: drv_paths.iter().map(ToString::to_string).collect(),
                entry_point_attributes: attributes.iter().map(ToString::to_string).collect(),
            });
            let reply = tokio::time::timeout(Duration::from_secs(5), sent.recv())
                .await
                .expect("answered")
                .expect("reply sent");
            match decode(reply) {
                ServerMessage::KnownDerivations { known, .. } => known,
                other => panic!("unexpected {other:?}"),
            }
        };

        assert_eq!(
            ask(&[&saved, &unsaved], &["saved", "unsaved"]).await,
            std::slice::from_ref(&saved)
        );
        assert!(ask(&[&saved, &saved], &["saved", "other"]).await.is_empty());
        assert!(
            ask(&[&saved, &saved], &["saved"]).await.is_empty(),
            "an attribute is missing"
        );
        db.finish().await;
    }

    #[test]
    fn rotated_hash_mapping_path_is_not_asked_as_known_but_identity_mapping_path_is() {
        use gradient_entity::{EXAMPLE_ORIGINAL_HASH, RotatedHashMapping};
        use gradient_types::ids::CacheId;

        let asked = vec![format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-hello.drv")];
        let map_derivation_paths_to_stored_paths =
            |mapping: Arc<dyn gradient_types::StorePathMapping>| {
                let mapper = StorePathMapper::for_cache(mapping, CacheId::nil());
                let stored = asked
                    .iter()
                    .map(|path| mapper.inbound_text_if_exact_store_path(path).unwrap())
                    .collect();
                filter_stored_paths_equal_to_client_paths(&asked, stored)
            };

        assert!(map_derivation_paths_to_stored_paths(Arc::new(RotatedHashMapping)).is_empty());
        assert_eq!(
            map_derivation_paths_to_stored_paths(Arc::new(gradient_types::IdentityMapping)),
            asked
        );
    }
}

#[cfg(test)]
mod early_input_download_tests {
    use super::fixture::{TestSession, decode, pending_build};
    use super::*;
    use gradient_fixtures::mock::empty_db;
    use gradient_test_support::prelude::*;

    const DOWNLOAD: &str = "early-inputs-1";

    fn early_input_download() -> EarlyInputDownload {
        EarlyInputDownload {
            pending: pending_build(DerivationBuildId::now_v7()),
            input_closure_set: Default::default(),
            downloaded_probe_words: vec![[1, 2]],
            transfer_stoppers: HashMap::new(),
        }
    }

    fn cache_query(mode: QueryMode) -> ClientMessage {
        ClientMessage::CacheQuery {
            job_id: DOWNLOAD.into(),
            query_id: "q".into(),
            paths: Vec::new(),
            mode,
            nar_sizes: Vec::new(),
            external: false,
        }
    }

    #[tokio::test]
    async fn an_early_download_reads_as_its_project_until_its_removal_and_never_uploads() {
        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let download = early_input_download();
        let project = download.pending.project_id();
        session
            .active
            .insert_early_download(DOWNLOAD.to_owned(), download);
        let (ctx, _) = session.split();
        let rpc = ctx.rpc();

        assert_eq!(ctx.active.read_access_project(DOWNLOAD), Some(project));
        assert_eq!(ctx.active.session_project(DOWNLOAD), None);
        for mode in [QueryMode::Normal, QueryMode::Pull] {
            assert_eq!(rpc.query_project(&cache_query(mode)), Some(project));
        }
        assert_eq!(rpc.query_project(&cache_query(QueryMode::Push)), None);
        let upload = ClientMessage::UploadOutputs {
            job_id: DOWNLOAD.into(),
            assignment_id: String::new(),
            built_before_input_confirmation: false,
            request_id: 1,
            nars: Vec::new(),
        };
        assert!(ctx.admit(upload).await.is_none(), "uploads are refused");
        decode(sent.try_recv().expect("the worker gets the refusal"));

        assert!(ctx.active.remove_early_download(DOWNLOAD));

        assert_eq!(ctx.active.read_access_project(DOWNLOAD), None);
        assert!(
            ctx.active
                .store_path_content_variant_reader_for_job(DOWNLOAD, false)
                .is_none()
        );
    }

    #[tokio::test]
    async fn downloaded_inputs_count_as_present_once() {
        let active = ActiveJobs::default();
        active.insert_early_download(DOWNLOAD.to_owned(), early_input_download());

        assert_eq!(active.take_downloaded_probe_words(DOWNLOAD), [[1, 2]]);
        assert!(active.take_downloaded_probe_words(DOWNLOAD).is_empty());
        assert!(active.take_downloaded_probe_words("unknown").is_empty());
    }
}

#[cfg(test)]
mod running_jobs_tests {
    use super::fixture::{TestSession, decode, pending_build};
    use super::*;
    use gradient_entity::dispatched_job::Model as MDispatchedJob;
    use gradient_fixtures::mock::{empty_db, mock_db};
    use gradient_pool::ProjectAccess;
    use gradient_test_support::prelude::*;
    use gradient_wire::messages::JobKind;
    use std::collections::HashSet;
    use std::time::Duration;

    fn running(assignment_id: String) -> ClientMessage {
        ClientMessage::RunningJobs {
            assignments: vec![RunningAssignment {
                assignment_id,
                kind: JobKind::Build,
            }],
        }
    }

    #[tokio::test]
    async fn running_jobs_reattach_the_job_to_the_session() {
        let shared_build = DerivationBuildId::now_v7();
        let key = format!("build:{shared_build}");
        let a1 = DispatchedJobId::now_v7();
        let open = MDispatchedJob {
            id: a1,
            worker_id: "w1".into(),
            job_id: Some(key.clone()),
            ..Default::default()
        };
        let state = test_state(
            mock_db()
                .append_exec_results([gradient_fixtures::mock::exec_ok()])
                .append_query_results([vec![open.clone()]])
                .append_query_results([vec![gradient_entity::worker_connection::Model::default()]])
                .append_query_results([vec![open]])
                .into_connection(),
        );
        let (mut session, _sent, _admitted) = TestSession::new(&state).await;
        let job = pending_build(shared_build);
        let job_project = ProjectAccess::OnlyListedProjects(HashSet::from([job.project_id()]));
        let (port, _signals) = tokio::sync::mpsc::unbounded_channel();
        let builds = gradient_wire::types::GradientCapabilities {
            build: true,
            ..Default::default()
        };
        let port: Arc<dyn gradient_pool::session_port::SessionPort> = Arc::new(port);
        session
            .scheduler
            .reattach_worker(
                "w1",
                builds.clone(),
                job_project.clone(),
                Arc::clone(&port),
                vec![Reattached::single(key.clone(), a1, job)],
                gradient_scheduler::ConnectionFacts {
                    reclaims_jobs: true,
                    protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
                    ..Default::default()
                },
                tokio::sync::mpsc::unbounded_channel().0,
            )
            .await
            .expect("the worker registers");
        session.scheduler.unregister_worker("w1").await;
        session
            .scheduler
            .register_worker(
                "w1",
                builds,
                job_project,
                port,
                gradient_scheduler::ConnectionFacts {
                    reclaims_jobs: true,
                    protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
                    ..Default::default()
                },
                tokio::sync::mpsc::unbounded_channel().0,
            )
            .await
            .expect("the reconnecting worker registers");
        let written = Arc::new(gradient_util::sync::Mutex::new(Vec::new()));
        session.logs = LogLane::spawn(&state.shutdown, {
            let written = Arc::clone(&written);
            move |build, data| {
                let written = Arc::clone(&written);
                async move { written.lock().push((build, data)) }
            }
        });

        let (mut ctx, uploads) = session.split();
        assert!(ctx.handle(running(a1.to_string()), uploads).await);
        let chunk = ClientMessage::LogChunk {
            job_id: key.clone(),
            data: bytes::Bytes::from_static(b"line"),
        };
        assert!(ctx.handle(chunk, uploads).await);

        assert_eq!(session.active.build(&key), Some(shared_build));
        session
            .logs
            .finished(Some(LogTarget::Build(a1)))
            .await
            .unwrap();
        assert_eq!(
            *written.lock(),
            vec![(LogTarget::Build(a1), b"line".to_vec())]
        );
    }

    #[tokio::test]
    async fn an_unknown_assignment_gets_abort_job() {
        let a9 = DispatchedJobId::now_v7();
        let closed = MDispatchedJob {
            id: a9,
            worker_id: "w1".into(),
            job_id: Some("build:x".into()),
            finished_at: Some(gradient_types::now()),
            ..Default::default()
        };
        let state = test_state(
            mock_db()
                .append_query_results([vec![closed]])
                .into_connection(),
        );
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();

        assert!(ctx.handle(running(a9.to_string()), uploads).await);

        let abort = tokio::time::timeout(Duration::from_secs(5), sent.recv())
            .await
            .expect("answered")
            .expect("an abort");
        assert!(matches!(
            decode(abort),
            ServerMessage::AbortJob { job_id, .. } if job_id == "build:x"
        ));
    }

    #[tokio::test]
    async fn an_unparsable_assignment_id_is_dropped() {
        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();

        assert!(ctx.handle(running("nope".into()), uploads).await);

        assert!(sent.try_recv().is_err());
    }
}

#[cfg(test)]
mod exec_report_tests {
    use super::fixture::{TestSession, decode, job_assignment, pending_exec};
    use super::*;
    use crate::handler::job_events::{ApplyJobEvent, JobEvent, SchedulerJobEvents};
    use gradient_fixtures::mock::empty_db;
    use gradient_pool::ProjectAccess;
    use gradient_test_support::prelude::*;
    use gradient_types::ids::ExecJobAttemptId;
    use gradient_wire::types::MAX_PHASE_PAYLOAD;
    use std::collections::HashSet;
    use tokio::sync::Semaphore;

    type Recorded = Arc<gradient_util::sync::Mutex<Vec<(String, usize)>>>;

    #[derive(Clone)]
    struct Phases(Recorded);

    impl ApplyJobEvent for Phases {
        async fn apply(
            &self,
            event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            if let JobEvent::Phase { name, payload, .. } = event {
                self.0.lock().push((name, payload.len()));
            }
            Ok(())
        }
    }

    fn phase(job_id: &str, name: &str, payload: Vec<u8>) -> ClientMessage {
        ClientMessage::JobPhase {
            job_id: job_id.into(),
            name: name.into(),
            payload,
            finish_on_abort: false,
        }
    }

    async fn run_job_in_session(
        session: &TestSession,
        pending: PendingJob,
        cluster: Option<ClusterAttemptId>,
    ) -> DispatchedJobId {
        let assignment_id = DispatchedJobId::now_v7();
        let (port, _signals) = tokio::sync::mpsc::unbounded_channel();
        session
            .scheduler
            .reattach_worker(
                "w1",
                gradient_wire::types::GradientCapabilities {
                    eval: true,
                    exec: true,
                    ..Default::default()
                },
                ProjectAccess::OnlyListedProjects(HashSet::from([pending.project_id()])),
                Arc::new(port),
                vec![Reattached::single(
                    pending.job_key(),
                    assignment_id,
                    pending.clone(),
                )],
                gradient_scheduler::ConnectionFacts {
                    reclaims_jobs: true,
                    protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
                    ..Default::default()
                },
                tokio::sync::mpsc::unbounded_channel().0,
            )
            .await
            .expect("the worker registers");
        session.active.insert(
            pending.job_key(),
            ActiveJob {
                assignment_id,
                pending,
                cluster,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        );

        assignment_id
    }

    #[tokio::test]
    async fn an_oversized_phase_is_dropped() {
        let state = test_state(empty_db());
        let (mut session, _sent, _admitted) = TestSession::new(&state).await;
        let pending = pending_exec(ExecJobAttemptId::now_v7());
        let key = pending.job_key();
        run_job_in_session(&session, pending, None).await;
        let recorded = Recorded::default();
        session.job_events = JobEvents::spawn(&state.shutdown, "w1", Phases(Arc::clone(&recorded)));

        let (mut ctx, uploads) = session.split();
        let oversized = phase(&key, "too-big", vec![0; MAX_PHASE_PAYLOAD + 1]);
        assert!(ctx.handle(oversized, uploads).await);
        let long_name = phase(&key, &"n".repeat(129), Vec::new());
        assert!(ctx.handle(long_name, uploads).await);
        assert!(
            ctx.handle(phase(&key, "bad\nname", Vec::new()), uploads)
                .await
        );
        assert!(
            ctx.handle(phase(&key, "epoch-3", vec![1, 2]), uploads)
                .await
        );
        session.job_events.finish().await;

        assert_eq!(*recorded.lock(), vec![("epoch-3".to_owned(), 2)]);
    }

    type Reports = Arc<gradient_util::sync::Mutex<Vec<String>>>;

    #[derive(Clone)]
    struct ReportRecorder(Reports);

    impl ApplyJobEvent for ReportRecorder {
        async fn apply(
            &self,
            event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            match event {
                JobEvent::Phase { name, .. } => self.0.lock().push(format!("phase {name}")),
                JobEvent::Completed { assignment_id, .. } => {
                    self.0.lock().push(format!("completed {assignment_id}"))
                }
                _ => {}
            }
            Ok(())
        }
    }

    async fn session_with_node_waiting_for_takeover(
        state: &Arc<gradient_core::ServerState>,
    ) -> (
        TestSession,
        Reattached,
        Reports,
        tokio::sync::mpsc::Receiver<bytes::Bytes>,
    ) {
        let (mut session, sent, _admitted) = TestSession::new(state).await;
        let pending = pending_exec(ExecJobAttemptId::now_v7());
        let node = Reattached::single(pending.job_key(), DispatchedJobId::now_v7(), pending);
        session
            .active
            .mark_waiting_for_takeover(&[JobWaitingForNodes {
                job_id: node.job_id.clone(),
                attempt: ClusterAttemptId::now_v7(),
                deadline: Instant::now(),
            }]);
        let reports = Reports::default();
        session.job_events =
            JobEvents::spawn(&state.shutdown, "w1", ReportRecorder(Arc::clone(&reports)));
        (session, node, reports, sent)
    }

    fn waits_for_takeover(active: &ActiveJobs, node: &Reattached) -> bool {
        active.2.lock().contains_key(&node.job_id)
    }

    fn attempt_of_wait(active: &ActiveJobs, node: &Reattached) -> ClusterAttemptId {
        active.2.lock()[&node.job_id].attempt
    }

    async fn move_dispatch_to_session(scheduler: &Scheduler, nodes: &[Reattached]) {
        let (port, _signals) = tokio::sync::mpsc::unbounded_channel();
        scheduler
            .reattach_worker(
                "w1",
                gradient_wire::types::GradientCapabilities {
                    exec: true,
                    ..Default::default()
                },
                ProjectAccess::OnlyListedProjects(
                    nodes.iter().map(|node| node.job.project_id()).collect(),
                ),
                Arc::new(port),
                nodes.to_vec(),
                gradient_scheduler::ConnectionFacts {
                    reclaims_jobs: true,
                    protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
                    ..Default::default()
                },
                tokio::sync::mpsc::unbounded_channel().0,
            )
            .await
            .expect("the worker registers");
    }

    fn completed(node: &Reattached) -> ClientMessage {
        ClientMessage::JobCompleted {
            job_id: node.job_id.clone(),
            assignment_id: node.assignment_id.to_string(),
            spans: Vec::new(),
            elapsed_ms: 1,
        }
    }

    #[derive(Clone)]
    struct FlushedCompletions(Reports);

    impl ApplyJobEvent for FlushedCompletions {
        async fn apply(
            &self,
            event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            if let JobEvent::Completed { job_id, .. } | JobEvent::Failed { job_id, .. } = event {
                self.0.lock().push(job_id);
            }
            Ok(())
        }
    }

    fn failed(node: &Reattached) -> ClientMessage {
        ClientMessage::JobFailed {
            job_id: node.job_id.clone(),
            assignment_id: node.assignment_id.to_string(),
            error: "failed".into(),
            kind: gradient_wire::types::BuildFailureKind::Permanent,
            missing_paths: Vec::new(),
            spans: Vec::new(),
            elapsed_ms: 1,
            metrics: None,
        }
    }

    async fn session_with_running_exec_jobs(
        state: &Arc<gradient_core::ServerState>,
        count: usize,
    ) -> (
        TestSession,
        Vec<Reattached>,
        tokio::sync::mpsc::Receiver<bytes::Bytes>,
    ) {
        let (session, sent, _admitted) = TestSession::new(state).await;
        let jobs: Vec<Reattached> = (0..count)
            .map(|_| {
                let pending = pending_exec(ExecJobAttemptId::now_v7());
                Reattached::single(pending.job_key(), DispatchedJobId::now_v7(), pending)
            })
            .collect();
        move_dispatch_to_session(&session.scheduler, &jobs).await;
        for job in &jobs {
            session.active.insert(
                job.job_id.clone(),
                ActiveJob {
                    assignment_id: job.assignment_id,
                    pending: job.job.clone(),
                    cluster: None,
                    input_closure_set: Default::default(),
                    drv_probe_words: Vec::new(),
                    cache_full_refusal: false,
                    early_build_result: None,
                },
            );
        }
        (session, jobs, sent)
    }

    #[tokio::test]
    async fn final_reports_of_jobs_the_session_does_not_hold_are_refused() {
        let state = test_state(empty_db());
        let (mut session, jobs, _sent) = session_with_running_exec_jobs(&state, 4).await;
        let reports = Reports::default();
        session.job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            FlushedCompletions(Arc::clone(&reports)),
        );
        session.active.remove(&jobs[0].job_id);
        session.active.remove(&jobs[1].job_id);

        let (mut ctx, uploads) = session.split();
        for message in [
            completed(&jobs[0]),
            failed(&jobs[1]),
            completed(&jobs[2]),
            failed(&jobs[3]),
        ] {
            assert!(ctx.handle(message, uploads).await);
        }
        session.job_events.finish().await;

        let mut applied = reports.lock().clone();
        applied.sort();
        let mut held = vec![jobs[2].job_id.clone(), jobs[3].job_id.clone()];
        held.sort();
        assert_eq!(applied, held);
    }

    #[tokio::test]
    async fn session_holds_a_job_until_its_final_report_is_applied() {
        let state = test_state(empty_db());
        let (mut session, jobs, _sent) = session_with_running_exec_jobs(&state, 1).await;
        session.job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            FlushedCompletions(Reports::default()),
        );
        let [job] = jobs.try_into().unwrap();

        let (mut ctx, uploads) = session.split();
        assert!(ctx.handle(completed(&job), uploads).await);
        session.job_events.finish().await;
        assert!(session.active.contains(&job.job_id));

        let events = SchedulerJobEvents {
            scheduler: Arc::clone(&session.scheduler),
            peer_id: "w1".into(),
            active: session.active.clone(),
        };
        let report = ReportedTimeline::received(Vec::new(), 1);
        let event = JobEvent::Completed {
            job_id: job.job_id.clone(),
            assignment_id: job.assignment_id,
            report,
        };
        events.apply(event, false).await.unwrap();
        assert!(!session.active.contains(&job.job_id));
    }

    fn worker_metrics() -> ClientMessage {
        ClientMessage::WorkerMetrics {
            cpu_usage_pct: 1.0,
            ram_free_mb: 1,
            disk_speed_mbps: None,
            upload_speed_mbps: None,
            download_speed_mbps: None,
            build_peak_ram_mb: None,
            lifetime_left_secs: None,
            exec: None,
            running_build_cpu_ram_samples: None,
            disk_space: None,
        }
    }

    #[tokio::test]
    async fn a_full_log_lane_keeps_the_session_handling_control_messages_and_loses_no_line() {
        const LINES: usize = 3000;
        const IN_TIME: Duration = Duration::from_secs(20);
        let state = test_state(empty_db());
        let (mut session, jobs, _sent) = session_with_running_exec_jobs(&state, 2).await;
        let [noisy, fast] = jobs.try_into().unwrap();
        let written = Arc::new(gradient_util::sync::Mutex::new(Vec::new()));
        let storage_slots = Arc::new(Semaphore::new(0));
        session.logs = LogLane::spawn(&state.shutdown, {
            let (written, storage_slots) = (Arc::clone(&written), Arc::clone(&storage_slots));
            move |target, data| {
                let (written, storage_slots) = (Arc::clone(&written), Arc::clone(&storage_slots));
                async move {
                    storage_slots.acquire().await.unwrap().forget();
                    written
                        .lock()
                        .push((target, String::from_utf8(data).unwrap()));
                }
            }
        });
        let reports = Reports::default();
        session.job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            FlushedCompletions(Arc::clone(&reports)),
        );
        let targets = [&noisy, &fast]
            .map(|node| LogTarget::ExecAttempt(session.active.exec_attempt(&node.job_id).unwrap()));
        let line = |node: &Reattached, text: String| ClientMessage::LogChunk {
            job_id: node.job_id.clone(),
            data: text.into_bytes().into(),
        };

        let (mut ctx, uploads) = session.split();
        tokio::time::timeout(IN_TIME, async {
            for i in 0..LINES {
                assert!(ctx.handle(line(&noisy, i.to_string()), uploads).await);
            }
            assert!(ctx.handle(worker_metrics(), uploads).await);
            assert!(ctx.handle(line(&fast, "last".into()), uploads).await);
            assert!(ctx.handle(completed(&fast), uploads).await);
        })
        .await
        .expect("a full log lane stops no message of the session");

        storage_slots.add_permits(2);
        tokio::time::timeout(IN_TIME, async {
            while reports.lock().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a completion waits only for the log of its own job");
        assert_eq!(*reports.lock(), vec![fast.job_id.clone()]);

        storage_slots.add_permits(LINES);
        tokio::time::timeout(IN_TIME, async {
            while written.lock().len() <= LINES {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("every line is written");
        let written = written.lock().clone();
        let lines_of = |target| {
            written
                .iter()
                .filter(|(of, _)| *of == target)
                .map(|(_, text)| text.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            lines_of(targets[0]),
            (0..LINES).map(|i| i.to_string()).collect::<Vec<_>>()
        );
        assert_eq!(lines_of(targets[1]), vec!["last".to_owned()]);
    }

    #[tokio::test]
    async fn a_hanging_log_write_stops_neither_the_session_nor_the_end_of_a_hundred_other_jobs() {
        const ENDED_JOBS: usize = 100;
        const IN_TIME: Duration = Duration::from_secs(20);
        let state = test_state(empty_db());
        let (mut session, jobs, _sent) =
            session_with_running_exec_jobs(&state, ENDED_JOBS + 1).await;
        let hanging = LogTarget::ExecAttempt(
            session
                .active
                .exec_attempt(&jobs[ENDED_JOBS].job_id)
                .unwrap(),
        );
        let storage_slots = Arc::new(Semaphore::new(0));
        session.logs = LogLane::spawn(&state.shutdown, {
            let storage_slots = Arc::clone(&storage_slots);
            move |target, _| {
                let storage_slots = Arc::clone(&storage_slots);
                async move {
                    if target == hanging {
                        std::future::pending::<()>().await;
                    }
                    storage_slots.acquire().await.unwrap().forget();
                }
            }
        });
        let reports = Reports::default();
        session.job_events = JobEvents::spawn(
            &state.shutdown,
            "w1",
            FlushedCompletions(Arc::clone(&reports)),
        );

        let (mut ctx, uploads) = session.split();
        tokio::time::timeout(IN_TIME, async {
            for job in jobs.iter().rev() {
                let line = ClientMessage::LogChunk {
                    job_id: job.job_id.clone(),
                    data: bytes::Bytes::from_static(b"line"),
                };
                assert!(ctx.handle(line, uploads).await);
            }
            for job in &jobs[..ENDED_JOBS] {
                assert!(ctx.handle(completed(job), uploads).await);
            }
            assert!(ctx.handle(worker_metrics(), uploads).await);
        })
        .await
        .expect("job ends that wait for their log stop no message of the session");
        assert!(reports.lock().is_empty());

        storage_slots.add_permits(ENDED_JOBS);
        tokio::time::timeout(IN_TIME, async {
            while reports.lock().len() < ENDED_JOBS {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("every other job ends while one log write hangs");
    }

    #[tokio::test]
    async fn reports_of_a_node_waiting_for_its_take_over_are_replayed_once_taken_over() {
        let state = test_state(empty_db());
        let (mut session, node, reports, _sent) =
            session_with_node_waiting_for_takeover(&state).await;

        let (mut ctx, uploads) = session.split();
        assert!(
            ctx.handle_frame_with_size(phase(&node.job_id, "epoch-1", vec![1]), 0, uploads)
                .await
        );
        assert!(
            ctx.handle_frame_with_size(completed(&node), 0, uploads)
                .await
        );
        move_dispatch_to_session(ctx.scheduler, std::slice::from_ref(&node)).await;
        assert!(
            ctx.attach_taken_over_cluster(&node.job_id, Some(node.clone()), uploads)
                .await
        );
        session.job_events.finish().await;

        assert_eq!(
            *reports.lock(),
            vec![
                "phase epoch-1".to_owned(),
                format!("completed {}", node.assignment_id)
            ]
        );
    }

    #[tokio::test]
    async fn reports_of_a_node_whose_take_over_fails_are_discarded() {
        let state = test_state(empty_db());
        let (mut session, node, reports, _sent) =
            session_with_node_waiting_for_takeover(&state).await;

        let (mut ctx, uploads) = session.split();
        assert!(
            ctx.handle_frame_with_size(completed(&node), 0, uploads)
                .await
        );
        move_dispatch_to_session(ctx.scheduler, std::slice::from_ref(&node)).await;
        assert!(
            ctx.attach_taken_over_cluster(&node.job_id, None, uploads)
                .await
        );
        assert!(
            !waits_for_takeover(ctx.active, &node),
            "the job no longer waits for a take-over"
        );
        session.job_events.finish().await;

        assert!(reports.lock().is_empty(), "{:?}", reports.lock());
    }

    #[tokio::test]
    async fn a_node_stops_waiting_for_its_take_over_once_its_cluster_attempt_is_aborted() {
        let state = test_state(empty_db());
        let (mut session, node, reports, _sent) =
            session_with_node_waiting_for_takeover(&state).await;

        let (mut ctx, uploads) = session.split();
        assert!(
            ctx.handle_frame_with_size(completed(&node), 0, uploads)
                .await
        );
        ctx.abort_cluster_attempt(ClusterAttemptId::now_v7()).await;
        assert!(waits_for_takeover(ctx.active, &node), "another attempt");
        ctx.abort_cluster_attempt(attempt_of_wait(ctx.active, &node))
            .await;
        assert!(!waits_for_takeover(ctx.active, &node));
        session.job_events.finish().await;

        assert!(reports.lock().is_empty(), "{:?}", reports.lock());
    }

    #[tokio::test]
    async fn a_node_stops_waiting_for_its_take_over_after_the_deadline_of_the_scheduler() {
        let state = test_state(empty_db());
        let (mut session, node, _reports, _sent) =
            session_with_node_waiting_for_takeover(&state).await;

        let (ctx, _uploads) = session.split();
        ctx.expire_takeover_waits(Instant::now()).await;
        assert!(
            waits_for_takeover(ctx.active, &node),
            "the scheduler sends the take-over or the abort first"
        );
        ctx.expire_takeover_waits(Instant::now() + TAKEOVER_DEADLINE_FALLBACK_DELAY)
            .await;
        assert!(!waits_for_takeover(ctx.active, &node));
    }

    #[test]
    fn a_waiting_node_with_too_much_log_text_loses_log_text_and_keeps_its_reports() {
        let active = ActiveJobs::default();
        active.mark_waiting_for_takeover(&[JobWaitingForNodes {
            job_id: "node".into(),
            attempt: ClusterAttemptId::now_v7(),
            deadline: Instant::now(),
        }]);
        let chunk_bytes = MAX_HELD_WORKER_MESSAGE_BYTES_PER_JOB / 4;
        let offer = |msg, frame_size| {
            assert!(matches!(
                active.offer_message_to_takeover(msg, frame_size),
                TakeOverWaitOffer::StoredForReplay
            ));
        };

        for _ in 0..6 {
            let chunk = ClientMessage::LogChunk {
                job_id: "node".into(),
                data: vec![b'x'; chunk_bytes].into(),
            };
            offer(chunk, chunk_bytes);
        }
        offer(phase("node", "p", Vec::new()), 3 * chunk_bytes);

        let messages = active
            .stop_takeover_wait("node")
            .expect("the node still waits")
            .into_messages_after_wait("node");
        let [
            ClientMessage::JobPhase { .. },
            ClientMessage::LogChunk { data, .. },
        ] = messages.as_slice()
        else {
            panic!(
                "the report and one log line, got {} messages",
                messages.len()
            );
        };
        let line = String::from_utf8_lossy(data);
        assert!(
            line.contains(&format!("{} bytes of log dropped", 6 * chunk_bytes)),
            "{line}"
        );
    }

    #[test]
    fn empty_frames_of_a_waiting_node_still_use_up_its_message_budget() {
        let active = ActiveJobs::default();
        active.mark_waiting_for_takeover(&[JobWaitingForNodes {
            job_id: "node".into(),
            attempt: ClusterAttemptId::now_v7(),
            deadline: Instant::now(),
        }]);
        let within_budget = MAX_HELD_WORKER_MESSAGE_BYTES_PER_JOB / size_of::<ClientMessage>();

        for _ in 0..within_budget {
            assert!(matches!(
                active.offer_message_to_takeover(phase("node", "p", Vec::new()), 0),
                TakeOverWaitOffer::StoredForReplay
            ));
        }
        assert!(matches!(
            active.offer_message_to_takeover(phase("node", "p", Vec::new()), 0),
            TakeOverWaitOffer::ByteBudgetExceeded { messages, .. } if messages.len() == within_budget + 1
        ));
        assert!(matches!(
            active.offer_message_to_takeover(phase("node", "p", Vec::new()), 0),
            TakeOverWaitOffer::NotWaiting(_)
        ));
    }

    fn upload_request(node: &Reattached) -> ClientMessage {
        ClientMessage::UploadRequest {
            job_id: node.job_id.clone(),
            assignment_id: String::new(),
            built_before_input_confirmation: false,
            request_id: 7,
            object: gradient_wire::types::UploadObject::EvalCache {
                fingerprint: "f".into(),
            },
            size: 1,
        }
    }

    fn cache_query(node: &Reattached) -> ClientMessage {
        ClientMessage::CacheQuery {
            job_id: node.job_id.clone(),
            query_id: "q1".into(),
            paths: Vec::new(),
            nar_sizes: Vec::new(),
            mode: gradient_wire::types::QueryMode::Normal,
            external: false,
        }
    }

    fn upload_rejection(reply: ServerMessage) -> String {
        match reply {
            ServerMessage::UploadCommitted {
                request_id: 7,
                outcome: gradient_wire::types::UploadOutcome::Rejected { reason },
            } => reason,
            other => panic!("expected a rejected upload, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_cache_answer_above_the_message_limit_becomes_a_refusal_that_says_so() {
        let state = test_state(empty_db());
        let (mut session, _node, _reports, mut sent) =
            session_with_node_waiting_for_takeover(&state).await;
        let (ctx, _uploads) = session.split();
        let answer = ServerMessage::CacheStatus {
            query_id: "q1".into(),
            cached: vec![gradient_wire::types::CachedPath {
                path: "x".repeat(gradient_wire::session::frame::MAX_PROTO_MESSAGE_SIZE),
                ..Default::default()
            }],
        };

        ctx.rpc()
            .send_reply_or_close(
                &answer,
                tokio::time::Instant::now() + Duration::from_secs(5),
            )
            .await;

        assert!(matches!(
            decode(sent.try_recv().expect("an answer")),
            ServerMessage::CacheError { query_id, answer_too_large: true, .. } if query_id == "q1"
        ));
    }

    #[tokio::test]
    async fn requests_of_a_node_waiting_for_its_take_over_are_answered_once_taken_over() {
        let state = test_state(empty_db());
        let (mut session, node, _reports, mut sent) =
            session_with_node_waiting_for_takeover(&state).await;

        let (mut ctx, uploads) = session.split();
        assert!(
            ctx.handle_frame_with_size(upload_request(&node), 0, uploads)
                .await
        );
        assert!(
            sent.try_recv().is_err(),
            "the request waits for the take-over"
        );
        move_dispatch_to_session(ctx.scheduler, std::slice::from_ref(&node)).await;
        assert!(
            ctx.attach_taken_over_cluster(&node.job_id, Some(node.clone()), uploads)
                .await
        );

        let reason = upload_rejection(decode(sent.try_recv().expect("an answer")));
        assert!(
            !reason.contains(NODE_JOB_TAKEOVER_WAIT_ENDED_REFUSAL)
                && !reason.contains("does not resolve to a project"),
            "the job's own path answers: {reason}"
        );
    }

    #[tokio::test]
    async fn requests_of_a_node_whose_wait_for_its_take_over_ends_are_refused() {
        let state = test_state(empty_db());
        let (mut session, node, reports, mut sent) =
            session_with_node_waiting_for_takeover(&state).await;

        let (mut ctx, uploads) = session.split();
        let query = cache_query(&node);
        let query = ctx.rpc().serve(query).expect("the session keeps the query");
        assert!(ctx.handle_frame_with_size(query, 0, uploads).await);
        assert!(
            ctx.handle_frame_with_size(upload_request(&node), 0, uploads)
                .await
        );
        assert!(
            ctx.handle_frame_with_size(completed(&node), 0, uploads)
                .await
        );
        assert!(
            sent.try_recv().is_err(),
            "the requests wait for the take-over"
        );
        ctx.abort_cluster_attempt(attempt_of_wait(ctx.active, &node))
            .await;
        session.job_events.finish().await;

        match decode(sent.try_recv().expect("a refused query")) {
            ServerMessage::CacheError {
                query_id, message, ..
            } => {
                assert_eq!(query_id, "q1");
                assert!(message.contains(NODE_JOB_TAKEOVER_WAIT_ENDED_REFUSAL));
            }
            other => panic!("expected a refused query, got {other:?}"),
        }
        let reason = upload_rejection(decode(sent.try_recv().expect("a refused upload")));
        assert!(
            reason.contains(NODE_JOB_TAKEOVER_WAIT_ENDED_REFUSAL),
            "{reason}"
        );
        assert!(sent.try_recv().is_err(), "reports get no reply");
        assert!(reports.lock().is_empty(), "{:?}", reports.lock());
    }

    #[tokio::test]
    async fn a_node_over_its_message_budget_is_aborted_instead_of_taken_over() {
        let state = test_state(empty_db());
        let (mut session, node, reports, mut sent) =
            session_with_node_waiting_for_takeover(&state).await;

        let (mut ctx, uploads) = session.split();
        assert!(
            ctx.handle_frame_with_size(
                completed(&node),
                MAX_HELD_WORKER_MESSAGE_BYTES_PER_JOB,
                uploads
            )
            .await
        );
        assert!(sent.try_recv().is_err(), "the scheduler sends the abort");
        move_dispatch_to_session(ctx.scheduler, std::slice::from_ref(&node)).await;
        assert!(
            ctx.attach_taken_over_cluster(&node.job_id, Some(node.clone()), uploads)
                .await
        );
        assert!(!ctx.active.contains(&node.job_id));
        assert!(!waits_for_takeover(ctx.active, &node));
        session.job_events.finish().await;

        assert!(reports.lock().is_empty(), "{:?}", reports.lock());
        match decode(sent.try_recv().expect("an abort")) {
            ServerMessage::AbortJob { job_id, .. } => assert_eq!(job_id, node.job_id),
            other => panic!("expected an abort, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_new_assignment_of_the_same_job_ends_the_wait_for_its_take_over() {
        let state = test_state(empty_db());
        let (mut session, node, reports, mut sent) =
            session_with_node_waiting_for_takeover(&state).await;

        let (mut ctx, uploads) = session.split();
        let query = ctx
            .rpc()
            .serve(cache_query(&node))
            .expect("the session keeps the query");
        assert!(ctx.handle_frame_with_size(query, 0, uploads).await);
        assert!(
            ctx.handle_frame_with_size(completed(&node), 0, uploads)
                .await
        );
        let job = gradient_wire::types::Job::Build(gradient_wire::types::BuildJob {
            build: Default::default(),
            requirement: Default::default(),
        });
        let (session_actor, _) = ractor::Actor::spawn(
            None,
            crate::handler::session_actor::tests::DecliningSession,
            (),
        )
        .await
        .expect("the session actor starts");
        let dispatch_session = DispatchSession {
            scheduler: Arc::clone(ctx.scheduler),
            writer: ctx.writer.clone(),
            handles: ctx.handles.clone(),
            peer_id: ctx.peer_id.to_owned(),
            active: ctx.active.clone(),
            session_actor,
        };
        ctx.hand_out(
            &dispatch_session,
            job_assignment(&node.job_id, job, node.job.clone()),
            None,
            uploads,
        )
        .await;
        assert!(!waits_for_takeover(ctx.active, &node));
        session.job_events.finish().await;

        match decode(sent.try_recv().expect("a refused query")) {
            ServerMessage::CacheError {
                query_id, message, ..
            } => {
                assert_eq!(query_id, "q1");
                assert!(message.contains(NODE_JOB_TAKEOVER_WAIT_ENDED_REFUSAL));
            }
            other => panic!("expected a refused query, got {other:?}"),
        }
        assert!(reports.lock().is_empty(), "{:?}", reports.lock());
    }
}

#[cfg(test)]
mod eval_shard_request_tests {
    use super::fixture::{TestSession, decode, pending_eval};
    use super::*;
    use crate::handler::job_events::{ApplyJobEvent, JobEvent};
    use gradient_entity::eval_split::Model as MEvalSplit;
    use gradient_fixtures::mock::mock_db;
    use gradient_pool::ProjectAccess;
    use gradient_scheduler::eval_split::reply::RETRY_AFTER_MS;
    use gradient_test_support::prelude::*;
    use gradient_types::ids::ClusterJobId;
    use std::collections::HashSet;
    use std::time::Duration;

    #[derive(Clone)]
    struct NeverFinishingApplyJobEvent;

    impl ApplyJobEvent for NeverFinishingApplyJobEvent {
        async fn apply(
            &self,
            _event: JobEvent,
            _kept_until_acknowledged: bool,
        ) -> anyhow::Result<()> {
            std::future::pending::<()>().await;
            Ok(())
        }
    }

    fn split(source: bool, planned: bool) -> MEvalSplit {
        MEvalSplit {
            evaluation: EvaluationId::now_v7(),
            cluster_job: ClusterJobId::now_v7(),
            source_store_path: source.then(|| "/nix/store/[hash1]-source".into()),
            fingerprint: source.then(|| "fp".into()),
            planned_at: planned.then(gradient_types::now),
            ..Default::default()
        }
    }

    async fn reply_while_job_event_lane_is_blocked(
        split: MEvalSplit,
        member: u16,
        have_source: bool,
    ) -> EvalShardOutcome {
        reply_to_assignment(split, member, have_source, |same| same)
            .await
            .expect("reply sent")
    }

    async fn reply_to_assignment(
        split: MEvalSplit,
        member: u16,
        have_source: bool,
        assignment_at_reply: impl Fn(DispatchedJobId) -> DispatchedJobId,
    ) -> Option<EvalShardOutcome> {
        let assignment = DispatchedJobId::now_v7();
        let active_job = |assignment_id| ActiveJob {
            assignment_id,
            pending: pending_eval(),
            cluster: None,
            input_closure_set: Default::default(),
            drv_probe_words: Vec::new(),
            cache_full_refusal: false,
            early_build_result: None,
        };
        let open_assignment = std::collections::BTreeMap::from([(
            "id",
            sea_orm::Value::Uuid(Some(assignment.into_inner())),
        )]);
        let job_id = format!("eval:{}:{member}", split.evaluation);
        let evaluating = gradient_entity::evaluation::Model {
            id: split.evaluation,
            status: gradient_entity::evaluation::EvaluationStatus::EvaluatingDerivation,
            ..Default::default()
        };
        let db = mock_db()
            .append_exec_results([gradient_fixtures::mock::exec_ok()])
            .append_query_results([vec![gradient_entity::worker_connection::Model::default()]])
            .append_query_results([vec![open_assignment]])
            .append_query_results([vec![split]])
            .append_query_results([vec![evaluating]])
            .into_connection();
        let state = TestState::new().worker_db(db).build();
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let pending = pending_eval();
        let (port, _signals) = tokio::sync::mpsc::unbounded_channel();
        let port: Arc<dyn gradient_pool::session_port::SessionPort> = Arc::new(port);
        let evals = gradient_wire::types::GradientCapabilities {
            eval: true,
            ..Default::default()
        };
        let project = ProjectAccess::OnlyListedProjects(HashSet::from([pending.project_id()]));
        let facts = || gradient_scheduler::ConnectionFacts {
            reclaims_jobs: true,
            protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
            ..Default::default()
        };
        session
            .scheduler
            .register_worker(
                "w1",
                evals.clone(),
                project.clone(),
                Arc::clone(&port),
                facts(),
                tokio::sync::mpsc::unbounded_channel().0,
            )
            .await
            .expect("the worker registers");
        session
            .scheduler
            .reattach_worker(
                "w1",
                evals,
                project,
                port,
                vec![Reattached::single(job_id.clone(), assignment, pending)],
                facts(),
                tokio::sync::mpsc::unbounded_channel().0,
            )
            .await
            .expect("the worker gets its job back");
        session.job_events = JobEvents::spawn(&state.shutdown, "w1", NeverFinishingApplyJobEvent);
        session
            .job_events
            .push(JobEvent::Update {
                job_id: job_id.clone(),
                update: JobUpdateKind::Compressing,
            })
            .await;

        let (ctx, _uploads) = session.split();
        let answer = ctx.queue_owned_split_member_finished_shard_hold_unapplied_finished_shards_and_spawn_answer_task(
            job_id.clone(), assignment, have_source, None, vec!["a shard".to_owned()],
        )
        .await;
        ctx.active
            .insert(job_id, active_job(assignment_at_reply(assignment)));
        tokio::time::timeout(Duration::from_secs(5), answer)
            .await
            .expect("answered while the job event lane is blocked")
            .expect("the answer task ends");
        let reply = sent.try_recv().ok()?;
        let ServerMessage::EvalShardReply { outcome, .. } = decode(reply) else {
            panic!("expected an eval shard reply");
        };
        Some(outcome)
    }

    #[tokio::test]
    async fn reply_for_an_earlier_assignment_of_the_job_is_not_sent() {
        let next_assignment = |_| DispatchedJobId::now_v7();

        assert_eq!(
            reply_to_assignment(split(true, false), 1, false, next_assignment).await,
            None
        );
    }

    #[tokio::test]
    async fn split_member_without_evaluation_source_gets_source_reply_or_wait_while_job_event_lane_blocked()
     {
        assert_eq!(
            reply_while_job_event_lane_is_blocked(split(false, false), 1, false).await,
            EvalShardOutcome::Wait {
                retry_after_ms: RETRY_AFTER_MS
            }
        );
        assert_eq!(
            reply_while_job_event_lane_is_blocked(split(true, false), 1, false).await,
            EvalShardOutcome::Source {
                store_path: "/nix/store/[hash1]-source".into(),
                fingerprint: "fp".into(),
            }
        );
    }

    #[tokio::test]
    async fn plan_reply_arrives_before_plan_is_stored_while_job_event_lane_is_blocked() {
        assert_eq!(
            reply_while_job_event_lane_is_blocked(split(true, false), 0, true).await,
            EvalShardOutcome::Plan
        );
    }
}

#[cfg(test)]
mod eval_cache_pull_tests {
    use super::fixture::{JOB, TestSession, decode, pending_build, pending_exec};
    use super::*;
    use bytes::Bytes;
    use gradient_fixtures::mock::mock_db;
    use gradient_storage::eval_cache_segment::{
        CheckedEvalCacheFingerprint, eval_cache_segment_key,
    };
    use gradient_test_support::state::test_state;
    use gradient_types::ids::CacheId;
    use gradient_wire::types::EvalCachePullOutcome;
    use sea_orm::Value;
    use std::collections::BTreeMap;

    const FINGERPRINT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn mock_rows_for_one_project_readable_cache(
        cache: CacheId,
    ) -> Vec<BTreeMap<&'static str, Value>> {
        vec![BTreeMap::from([(
            "cache",
            Value::Uuid(Some(cache.into_inner())),
        )])]
    }

    fn readable_cache(cache: CacheId) -> sea_orm::DatabaseConnection {
        mock_db()
            .append_query_results([mock_rows_for_one_project_readable_cache(cache)])
            .into_connection()
    }

    async fn put_segment(session: &TestSession, cache: CacheId, project: ProjectId) -> String {
        let fingerprint = CheckedEvalCacheFingerprint::parse(FINGERPRINT).unwrap();
        let key = eval_cache_segment_key(cache, project, &fingerprint, uuid::Uuid::now_v7());
        session
            .handles
            .db
            .storage
            .nar_storage
            .put_eval_cache(&key, b"rows".to_vec())
            .await
            .unwrap();
        key
    }

    fn pull_outcome(bytes: Bytes) -> EvalCachePullOutcome {
        match decode(bytes) {
            ServerMessage::EvalCachePullResult { outcome, .. } => outcome,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_pull_returns_only_segments_of_the_project_of_the_evaluation() {
        let cache = CacheId::now_v7();
        let state = test_state(readable_cache(cache));
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let project = session
            .active
            .project(JOB)
            .expect("the session runs an evaluation");
        let mine = put_segment(&session, cache, project).await;
        put_segment(&session, cache, ProjectId::now_v7()).await;
        let (ctx, _uploads) = session.split();

        ctx.spawn_eval_cache_answer(JOB.into(), FINGERPRINT.into(), Vec::new());

        let EvalCachePullOutcome::Segments { keys, .. } = pull_outcome(sent.recv().await.unwrap())
        else {
            panic!("the evaluation gets the segment of its project")
        };
        assert_eq!(keys, vec![mine]);
    }

    #[tokio::test]
    async fn evaluation_cache_download_answered_while_nar_slots_full() {
        let state = test_state(readable_cache(CacheId::now_v7()));
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        session.limits = ConnectionLimits::from(&state.config.nar);
        let mut held_by_large_nars = Vec::new();
        for limit in [
            &session.limits.storage_download_semaphore,
            &session.limits.nar_serve_semaphore,
        ] {
            while let Ok(permit) = Arc::clone(limit).try_acquire_owned() {
                held_by_large_nars.push(permit);
            }
        }
        let (ctx, _uploads) = session.split();

        ctx.spawn_eval_cache_answer(JOB.into(), FINGERPRINT.into(), Vec::new());

        let answer = tokio::time::timeout(Duration::from_secs(2), sent.recv())
            .await
            .expect("the evaluation cache waits for large NARs");
        assert!(matches!(
            pull_outcome(answer.unwrap()),
            EvalCachePullOutcome::Miss
        ));
    }

    #[tokio::test]
    async fn a_pull_from_a_build_job_is_refused() {
        let cache = CacheId::now_v7();
        let state = test_state(readable_cache(cache));
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let pending = pending_build(DerivationBuildId::now_v7());
        let key = pending.job_key();
        put_segment(&session, cache, pending.project_id()).await;
        session.active.insert(
            key.clone(),
            ActiveJob {
                assignment_id: DispatchedJobId::now_v7(),
                pending,
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        );
        let (ctx, _uploads) = session.split();

        ctx.spawn_eval_cache_answer(key, FINGERPRINT.into(), Vec::new());

        assert!(matches!(
            pull_outcome(sent.recv().await.unwrap()),
            EvalCachePullOutcome::Miss
        ));
    }

    #[tokio::test]
    async fn a_pull_from_an_exec_job_misses_even_when_project_segment_exists() {
        let cache = CacheId::now_v7();
        let state = test_state(readable_cache(cache));
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let pending = pending_exec(gradient_types::ids::ExecJobAttemptId::now_v7());
        let key = pending.job_key();
        put_segment(&session, cache, pending.project_id()).await;
        session.active.insert(
            key.clone(),
            ActiveJob {
                assignment_id: DispatchedJobId::now_v7(),
                pending,
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        );
        let (ctx, _uploads) = session.split();

        ctx.spawn_eval_cache_answer(key, FINGERPRINT.into(), Vec::new());

        assert!(matches!(
            pull_outcome(sent.recv().await.unwrap()),
            EvalCachePullOutcome::Miss
        ));
    }
}

#[cfg(test)]
mod job_limit_tests {
    use std::time::Duration;

    use gradient_entity::derivation_build::BuildStatus;
    use gradient_entity::dispatched_job;
    use gradient_entity::evaluation::EvaluationStatus;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::{Shape, shape};
    use gradient_graph::testing;
    use gradient_scheduler::jobs::eval_job_key;
    use gradient_test_support::derivation_file_from_reported_facts::DerivationFileFromReportedFacts;
    use gradient_types::ids::{CacheId, DispatchedJobId, EvaluationId};
    use gradient_wire::JOB_COMPUTE_SINCE;
    use gradient_wire::codec::to_bytes;
    use gradient_wire::messages::{
        ClientMessage, JobUpdateKind, MAX_PROTO_BATCH_BYTES, ServerMessage,
    };
    use gradient_wire::types::{
        CachedPath, ComputeJob, DerivationMetaReport, DerivationOutput, DiscoveredDerivation,
        InlineDrvFile, Job, JobKind,
    };
    use gradient_wire::worker_store_path_bloom_filter::WorkerStorePathBloomFilter;
    use sea_orm::{ConnectionTrait, DbBackend, Statement, TransactionTrait};
    use tempfile::NamedTempFile;

    use crate::handler::stored_paths::{
        RunningWorkerSessionTestSetup, WAIT, Worker, eventually, hash_part_from_store_path, rotate,
        start_worker_session_with_capabilities_for_test_database,
        start_worker_session_with_max_protocol_version,
        stop_sessions_actor_wait_for_server_shutdown_and_drop_test_database,
        test_database_shape_with_queued_evaluation_repository_signing_cache_and_worker,
    };

    async fn session_with_queued_evaluations(
        evaluations: &[EvaluationId],
    ) -> (NamedTempFile, RunningWorkerSessionTestSetup) {
        let (secret, _) = testing::secret_file();
        let secret_path = secret.path().to_string_lossy().into_owned();
        let cache = CacheId::now_v7();
        let first = test_database_shape_with_queued_evaluation_repository_signing_cache_and_worker(
            evaluations[0],
            cache,
            &secret_path,
        );
        let shape = evaluations[1..].iter().fold(first, |shape, evaluation| {
            shape
                .evaluation(*evaluation)
                .evaluation_status(EvaluationStatus::Queued)
                .repository("https://example.invalid/repo")
                .into_cache(cache)
                .keyed(testing::signing_key(&secret_path))
                .worker_registration("w1")
        });
        let setup = start_worker_session_with_capabilities_for_test_database(
            shape.into_database().await,
            evaluations,
            secret_path,
        )
        .await;
        (secret, setup)
    }

    fn eval_job_limit(limit: u32) -> ClientMessage {
        ClientMessage::JobLimit {
            kind: JobKind::Flake,
            limit,
        }
    }

    async fn assigned(worker: &mut Worker, within: Duration) -> Option<(String, String)> {
        worker
            .next_within(within, |msg| match msg {
                ServerMessage::AssignJob {
                    job_id,
                    assignment_id,
                    ..
                } => Some((job_id.clone(), assignment_id.clone())),
                _ => None,
            })
            .await
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "pg_stat_activity is no table of ours"
    )]
    async fn claims_waiting_on_a_row_lock(db: &TestDatabase) -> i64 {
        let row = db
            .connection()
            .query_one_raw(Statement::from_string(
                DbBackend::Postgres,
                "SELECT count(*) AS waiting FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock' \
                 AND query LIKE 'INSERT INTO \"dispatched_job\"%'",
            ))
            .await
            .unwrap()
            .unwrap();
        row.try_get("", "waiting").unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_job_limit_frame_reaches_the_scheduler_and_the_dispatch_task_sends_assign_job() {
        let e1 = EvaluationId::now_v7();
        let (_secret, mut setup) = session_with_queued_evaluations(&[e1]).await;

        setup.worker.send(eval_job_limit(1)).await;

        let (job_id, _) = assigned(&mut setup.worker, WAIT)
            .await
            .expect("the dispatch task sends AssignJob");
        assert_eq!(job_id, eval_job_key(e1, 0));
        stop_sessions_actor_wait_for_server_shutdown_and_drop_test_database(setup).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_job_frame_is_ignored() {
        let e1 = EvaluationId::now_v7();
        let (_secret, mut setup) = session_with_queued_evaluations(&[e1]).await;

        setup
            .worker
            .send(ClientMessage::RequestJob {
                kind: JobKind::Flake,
            })
            .await;

        assert_eq!(
            assigned(&mut setup.worker, Duration::from_secs(3)).await,
            None,
            "a RequestJob hands out nothing"
        );
        setup.worker.send(eval_job_limit(1)).await;
        let (job_id, _) = assigned(&mut setup.worker, WAIT)
            .await
            .expect("the pending evaluation job goes out on JobLimit");
        assert_eq!(job_id, eval_job_key(e1, 0));
        stop_sessions_actor_wait_for_server_shutdown_and_drop_test_database(setup).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_old_protocol_worker_receives_a_job_on_request_job() {
        let e1 = EvaluationId::now_v7();
        let (secret, _) = testing::secret_file();
        let secret_path = secret.path().to_string_lossy().into_owned();
        let cache = CacheId::now_v7();
        let shape = test_database_shape_with_queued_evaluation_repository_signing_cache_and_worker(
            e1,
            cache,
            &secret_path,
        );
        let mut setup = start_worker_session_with_max_protocol_version(
            shape.into_database().await,
            &[e1],
            secret_path,
            gradient_wire::MIN_WORKER_PROTO_VERSION,
        )
        .await;

        setup
            .worker
            .send(ClientMessage::RequestJob {
                kind: JobKind::Flake,
            })
            .await;

        let (job_id, _) = assigned(&mut setup.worker, WAIT)
            .await
            .expect("the pending evaluation job goes out on RequestJob for a pre-v75 worker");
        assert_eq!(job_id, eval_job_key(e1, 0));
        stop_sessions_actor_wait_for_server_shutdown_and_drop_test_database(setup).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_job_completed_frame_is_handled_while_a_claim_is_blocked() {
        let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let (_secret, mut setup) = session_with_queued_evaluations(&[e1, e2]).await;
        setup.worker.send(eval_job_limit(1)).await;
        let (running, assignment_id) = assigned(&mut setup.worker, WAIT)
            .await
            .expect("one evaluation job goes out");
        setup
            .worker
            .send(ClientMessage::AssignJobResponse {
                job_id: running.clone(),
                accepted: true,
                reason: None,
                endpoint: None,
                job_limit_exceeded: false,
            })
            .await;
        let blocked = [eval_job_key(e1, 0), eval_job_key(e2, 0)]
            .into_iter()
            .find(|key| *key != running)
            .unwrap();
        let open_row_of_another_server = setup.db.connection().begin().await.unwrap();
        open_row_of_another_server
            .execute_unprepared(&format!(
                "INSERT INTO dispatched_job (id, kind, evaluation_id, project, worker_id, \
                 queued_at, dispatched_at, score_breakdown, worker_context, job_context, \
                 created_at, job_id) VALUES (gen_random_uuid(), 0, gen_random_uuid(), \
                 gen_random_uuid(), 'w2', now(), now(), '{{}}', '{{}}', '{{}}', now(), '{blocked}')"
            ))
            .await
            .unwrap();

        setup.worker.send(eval_job_limit(2)).await;
        eventually(&setup.db, async |db| {
            claims_waiting_on_a_row_lock(db).await == 1
        })
        .await;
        setup
            .worker
            .send(ClientMessage::JobCompleted {
                job_id: running.clone(),
                assignment_id: assignment_id.clone(),
                spans: Vec::new(),
                elapsed_ms: 0,
            })
            .await;

        let finished: DispatchedJobId = assignment_id.parse().unwrap();
        eventually(&setup.db, async |db| {
            db.find::<dispatched_job::Entity>(finished)
                .await
                .is_some_and(|row| row.finished_at.is_some())
        })
        .await;
        assert_eq!(
            claims_waiting_on_a_row_lock(&setup.db).await,
            1,
            "the claim still waits"
        );
        open_row_of_another_server.rollback().await.unwrap();
        let (job_id, _) = assigned(&mut setup.worker, WAIT)
            .await
            .expect("the claim goes through once the row is gone");
        assert_eq!(job_id, blocked);
        stop_sessions_actor_wait_for_server_shutdown_and_drop_test_database(setup).await;
    }

    async fn assert_update_fails_the_evaluation(update: JobUpdateKind, reason: &str) {
        let e1 = EvaluationId::now_v7();
        let (_secret, setup) = session_with_queued_evaluations(&[e1]).await;
        let refusal = "The server rejected the evaluation result";
        assert_update_fails_the_queued_evaluation(setup, e1, (update, 0), &[refusal, reason]).await;
    }

    async fn send_evaluation_result(
        setup: &mut RunningWorkerSessionTestSetup,
        (update, update_number): (JobUpdateKind, u64),
    ) {
        setup.worker.send(eval_job_limit(1)).await;
        let (job_id, assignment_id) = assigned(&mut setup.worker, WAIT)
            .await
            .expect("the evaluation job goes out");
        setup
            .worker
            .send(ClientMessage::JobUpdate {
                job_id: job_id.clone(),
                assignment_id: assignment_id.clone(),
                update,
                update_number,
            })
            .await;
        setup
            .worker
            .send(ClientMessage::JobCompleted {
                job_id,
                assignment_id,
                spans: Vec::new(),
                elapsed_ms: 0,
            })
            .await;
    }

    async fn assert_update_fails_the_queued_evaluation(
        mut setup: RunningWorkerSessionTestSetup,
        e1: EvaluationId,
        numbered_update: (JobUpdateKind, u64),
        message_parts: &[&str],
    ) {
        send_evaluation_result(&mut setup, numbered_update).await;

        eventually(&setup.db, async |db| {
            db.find::<gradient_entity::evaluation::Entity>(e1)
                .await
                .is_some_and(|eval| eval.status == EvaluationStatus::Failed)
        })
        .await;
        let messages =
            <gradient_entity::evaluation_message::Entity as sea_orm::EntityTrait>::find()
                .all(&setup.db.connection())
                .await
                .unwrap();
        assert!(
            messages
                .iter()
                .any(|m| message_parts.iter().all(|part| m.message.contains(part))),
            "{messages:?}"
        );
        stop_sessions_actor_wait_for_server_shutdown_and_drop_test_database(setup).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_result_message_fails_the_evaluation_with_the_reason() {
        assert_update_fails_the_evaluation(
            JobUpdateKind::EvalResult {
                derivations: vec![DiscoveredDerivation {
                    attr: "a".into(),
                    drv_path: "abc-a.drv".into(),
                    ..Default::default()
                }],
                warnings: vec![],
                errors: vec![],
            },
            "abc-a.drv",
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_dependency_description_fails_the_evaluation_with_the_reason() {
        assert_update_fails_the_evaluation(
            JobUpdateKind::SbomEvalReport(vec![DerivationMetaReport {
                drv_path: "/nix/store/abc-a.drv".into(),
                ..Default::default()
            }]),
            "abc-a.drv",
        )
        .await;
    }

    fn package_description() -> JobUpdateKind {
        JobUpdateKind::SbomEvalReport(vec![DerivationMetaReport {
            drv_path: format!("/nix/store/{}-hello-2.12.drv", "d0".repeat(16)),
            homepage: Some("https://example.org/hello".into()),
            ..Default::default()
        }])
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reported_package_description_is_stored_for_the_project() {
        let e1 = EvaluationId::now_v7();
        let (_secret, mut setup) = session_with_queued_evaluations(&[e1]).await;
        setup
            .db
            .execute(&format!(
                "INSERT INTO derivation (id, hash, name, architecture, created_at) \
                 VALUES (gen_random_uuid(), '{}', 'hello-2.12', 'x86_64-linux', now())",
                rotate(&"d0".repeat(16))
            ))
            .await;

        send_evaluation_result(&mut setup, (package_description(), 1)).await;

        eventually(&setup.db, async |db| {
            db.texts("SELECT homepage FROM project_derivation_meta")
                .await
                == ["https://example.org/hello"]
        })
        .await;
        stop_sessions_actor_wait_for_server_shutdown_and_drop_test_database(setup).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_package_description_that_cannot_be_stored_fails_the_evaluation() {
        let e1 = EvaluationId::now_v7();
        let (_secret, setup) = session_with_queued_evaluations(&[e1]).await;
        setup.db.execute("DROP TABLE project_derivation_meta").await;
        assert_update_fails_the_queued_evaluation(
            setup,
            e1,
            (package_description(), 1),
            &["The server did not save this update from the worker on two tries"],
        )
        .await;
    }

    struct BuildOfAOnB {
        a: DerivationFileFromReportedFacts,
        b: DerivationFileFromReportedFacts,
    }

    fn derivation_file(
        name: &str,
        dependencies: &[&DerivationFileFromReportedFacts],
    ) -> DerivationFileFromReportedFacts {
        let placeholder = "0".repeat(32);
        DerivationFileFromReportedFacts::from_reported_derivation_facts(&DiscoveredDerivation {
            drv_path: format!("/nix/store/{placeholder}-{name}.drv"),
            outputs: vec![DerivationOutput {
                name: "out".into(),
                path: format!("/nix/store/{placeholder}-{name}"),
            }],
            dependencies: dependencies
                .iter()
                .map(|dependency| dependency.derivation.drv_path.clone())
                .collect(),
            architecture: "x86_64-linux".into(),
            ..Default::default()
        })
    }

    fn stored(original: &str) -> String {
        let name = &original["/nix/store/".len() + 33..];
        format!(
            "/nix/store/{}-{name}",
            rotate(&hash_part_from_store_path(original))
        )
    }

    async fn session_with_build_of_a_on_b(
        extend: impl FnOnce(Shape) -> Shape,
    ) -> (NamedTempFile, RunningWorkerSessionTestSetup, BuildOfAOnB) {
        session_with_build_of_a_on(derivation_file("b", &[]), extend).await
    }

    async fn session_with_build_of_a_on(
        b: DerivationFileFromReportedFacts,
        extend: impl FnOnce(Shape) -> Shape,
    ) -> (NamedTempFile, RunningWorkerSessionTestSetup, BuildOfAOnB) {
        let (secret, _) = testing::secret_file();
        let secret_path = secret.path().to_string_lossy().into_owned();
        let a = derivation_file("a", &[&b]);
        let e1 = EvaluationId::now_v7();
        let (a_drv, b_drv) = (
            stored(&a.derivation.drv_path),
            stored(&b.derivation.drv_path),
        );
        let shape = shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .repository("https://example.invalid/repo")
            .into_cache(CacheId::now_v7())
            .keyed(testing::signing_key(&secret_path))
            .worker_registration("w1")
            .derivation(&a_drv)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .entry_point("packages.x86_64-linux.a")
            .job()
            .output(&rotate(&hash_part_from_store_path(
                &a.derivation.outputs[0].path,
            )))
            .build_status(BuildStatus::Queued)
            .depends_on(&b_drv)
            .derivation(&b_drv)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .output(&rotate(&hash_part_from_store_path(
                &b.derivation.outputs[0].path,
            )))
            .build_status(BuildStatus::Completed)
            .cached_output(&b_drv);
        let setup = start_worker_session_with_capabilities_for_test_database(
            extend(shape).into_database().await,
            &[e1],
            secret_path,
        )
        .await;
        let nar_storage = gradient_storage::NarStore::local(setup.storage.path()).unwrap();
        for file in [&a, &b] {
            let stored_hash = rotate(&hash_part_from_store_path(&file.derivation.drv_path));
            let nar =
                zstd::encode_all(file.uncompressed_nar_archive_bytes().as_slice(), 0).unwrap();
            nar_storage
                .put(&format!("{stored_hash}-abc"), nar)
                .await
                .unwrap();
        }
        (secret, setup, BuildOfAOnB { a, b })
    }

    async fn set_worker_store_paths(worker: &mut Worker, hashes: &[&str]) {
        let filter = WorkerStorePathBloomFilter::from_store_path_hash_parts(hashes);
        for chunk in filter.into_wire_chunks_of_at_most_max_chunk_size_with_last_final() {
            worker
                .send(ClientMessage::WorkerLocalStoreBloomFilterChunk {
                    bit_count: chunk.bit_count,
                    probe_count: chunk.probe_count,
                    offset: chunk.offset,
                    bits: chunk.bits,
                    is_final: chunk.is_final,
                })
                .await;
        }
    }

    async fn assigned_build(worker: &mut Worker) -> ComputeJob {
        worker
            .send(ClientMessage::JobLimit {
                kind: JobKind::Build,
                limit: 1,
            })
            .await;
        worker
            .next_within(WAIT, |msg| match msg {
                ServerMessage::AssignJob {
                    job: Job::Compute(build),
                    ..
                } => Some(build.clone()),
                _ => None,
            })
            .await
            .expect("the dispatch task sends the build of a")
    }

    fn paths(cached: &[CachedPath]) -> Vec<String> {
        cached.iter().map(|entry| entry.path.clone()).collect()
    }

    fn drv_paths(files: &[InlineDrvFile]) -> Vec<String> {
        files.iter().map(|file| file.path.clone()).collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_assign_job_carries_the_derivation_and_the_closure_the_worker_lacks() {
        let c_out = "c0".repeat(16);
        let (_secret, mut setup, build) = session_with_build_of_a_on_b(|shape| {
            shape
                .references(&[(&rotate(&c_out), "c")])
                .cached_path(&rotate(&c_out), "c")
        })
        .await;

        set_worker_store_paths(&mut setup.worker, &[&c_out]).await;
        let job = assigned_build(&mut setup.worker).await;

        assert_eq!(job.build.drv_bytes, Some(build.a.text.clone()));
        assert_eq!(
            paths(&job.build.missing_input_paths),
            vec![build.b.derivation.outputs[0].path.clone()]
        );
        assert!(
            job.build.missing_input_paths[0].cached
                && job.build.missing_input_paths[0].nar_size.is_some()
        );
        assert_eq!(
            drv_paths(&job.build.missing_drv_files),
            vec![build.b.derivation.drv_path.clone()]
        );
        assert_eq!(job.build.missing_drv_files[0].drv_bytes, build.b.text);
        stop_sessions_actor_wait_for_server_shutdown_and_drop_test_database(setup).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn input_drv_files_over_half_the_budget_leave_room_for_the_cached_input_paths() {
        let placeholder = "0".repeat(32);
        let large_b = DerivationFileFromReportedFacts::from_reported_derivation_facts(
            &DiscoveredDerivation {
                drv_path: format!("/nix/store/{placeholder}-b.drv"),
                outputs: vec![DerivationOutput {
                    name: "out".into(),
                    path: format!("/nix/store/{placeholder}-b"),
                }],
                architecture: "x86_64-linux".into(),
                pname: Some("x".repeat(3 * 1024 * 1024)),
                ..Default::default()
            },
        );
        let (_secret, mut setup, build) = session_with_build_of_a_on(large_b, |shape| shape).await;

        let job = assigned_build(&mut setup.worker).await;

        assert_eq!(job.build.drv_bytes, Some(build.a.text.clone()));
        assert!(job.build.missing_drv_files.is_empty());
        assert_eq!(
            paths(&job.build.missing_input_paths),
            vec![build.b.derivation.outputs[0].path.clone()]
        );
        stop_sessions_actor_wait_for_server_shutdown_and_drop_test_database(setup).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_assign_job_with_a_closure_over_the_budget_is_cut_and_stays_under_4_mib() {
        let long_name = |prefix: &str| format!("{prefix}{}", "x".repeat(189));
        let hash = |seed: usize| format!("{seed:0>32}");
        let direct: Vec<String> = (1..=200).map(hash).collect();
        let (_secret, mut setup, _) = session_with_build_of_a_on_b(|shape| {
            let p = long_name("p");
            let q = long_name("q");
            let direct_references: Vec<(&str, &str)> = direct
                .iter()
                .map(|hash| (hash.as_str(), p.as_str()))
                .collect();
            direct.iter().enumerate().fold(
                shape.references(&direct_references),
                |shape, (i, direct_hash)| {
                    let indirect: Vec<String> =
                        (0..200).map(|j| hash(10_000 + i * 200 + j)).collect();
                    let indirect_references: Vec<(&str, &str)> = indirect
                        .iter()
                        .map(|hash| (hash.as_str(), q.as_str()))
                        .collect();
                    shape
                        .cached_path(direct_hash, &p)
                        .references(&indirect_references)
                },
            )
        })
        .await;

        let job = assigned_build(&mut setup.worker).await;

        let encoded = to_bytes(&Job::Compute(job.clone()), JOB_COMPUTE_SINCE).unwrap();
        assert!(encoded.len() <= MAX_PROTO_BATCH_BYTES, "{}", encoded.len());
        assert!(job.build.drv_bytes.is_some());
        assert!(
            (1..=direct.len()).contains(&job.build.missing_input_paths.len()),
            "{}",
            job.build.missing_input_paths.len()
        );
        stop_sessions_actor_wait_for_server_shutdown_and_drop_test_database(setup).await;
    }
}

fn record_cache_query_step_ms(step: &str, started: Instant) {
    gradient_util::telemetry::STATS.record(
        gradient_util::telemetry::metric::CACHE_QUERY_MS,
        step,
        started.elapsed().as_secs_f64() * 1000.0,
    );
}

#[cfg(test)]
mod nar_download_limit_tests {
    use super::fixture::{JOB, TestSession, decode};
    use super::*;
    use gradient_fixtures::mock::mock_db;
    use gradient_test_support::state::TestState;
    use gradient_types::MCachedPath;
    use gradient_wire::messages::ClientMessage;

    const HASH: &str = "0123456789abcdfghijklmnpqrsvwxyz";

    async fn request_nars(session: &mut TestSession, count: usize) {
        let message = ClientMessage::NarRequest {
            job_id: JOB.into(),
            paths: vec![format!("/nix/store/{HASH}-large"); count],
        };
        let (mut ctx, uploads) = session.split();
        assert!(ctx.handle(message, uploads).await);
    }

    #[tokio::test]
    async fn two_slow_workers_leave_nar_downloads_for_other_workers() {
        let row = MCachedPath {
            hash: HASH.into(),
            nar_object_storage_key: "object".into(),
            nar_size: 3,
            created_at: gradient_types::now() - chrono::Duration::days(1),
            ..Default::default()
        };
        let db = mock_db()
            .append_query_results(vec![vec![row]; 200])
            .into_connection();
        let state = TestState::new()
            .worker_db(db)
            .config(|config| {
                config.nar.max_concurrent_downloads = 16.try_into().unwrap();
            })
            .build();
        let nar = b"nar".to_vec();
        state.nar_storage.put("object", nar).await.unwrap();
        let mut slow_workers = Vec::new();
        for _ in 0..2 {
            let mut slow = TestSession::new(&state).await;
            slow.0.limits = ConnectionLimits::from(&state.config.nar);
            for _ in 0..64 {
                let filler = ServerMessage::Draining;
                send_server_msg(&slow.0.writer, &filler).await.unwrap();
            }
            request_nars(&mut slow.0, 32).await;
            slow_workers.push(slow);
        }
        tokio::time::sleep(Duration::from_millis(300)).await;

        let (mut fast, mut sent, _admitted) = TestSession::new(&state).await;
        request_nars(&mut fast, 1).await;
        let first = tokio::time::timeout(Duration::from_secs(2), sent.recv())
            .await
            .expect("slow workers hold every download");

        assert!(
            matches!(
                decode(first.unwrap()),
                ServerMessage::NarStreamHeader { .. }
            ),
            "the worker gets its NAR"
        );
    }
}
