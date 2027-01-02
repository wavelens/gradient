/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::AtomicI64;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use gradient_db::graph::can_start::ParentWithPendingInputs;
use gradient_entity::build::BuildStatus;
use gradient_graph::BuildSaveResult;
use gradient_pool::estimate::{CoreChoice, scale_usage_phases};
use gradient_pool::score::weights::{MAX_BUSY_WORKER_WAIT_SECONDS, REFERENCE_CORES};
use gradient_pool::score::{
    InstanceContext, ScoringPolicy, WorkerContext, WorkerMetricsView, expected_build_ms,
};
use gradient_types::ids::{
    ClusterAttemptId, DerivationBuildId, DerivationId, DispatchedJobId, EvaluationId, ProjectId,
};
use gradient_util::telemetry::{MinuteStats, metric};
use gradient_wire::types::{
    BuildMetrics, BuildStage, GradientCapabilities, JobKind, JobTotals, ResourceUsageSegment,
    VmKind,
};
use gradient_wire::worker_store_path_bloom_filter::WorkerStorePathBloomFilter;
use ractor::{Actor, ActorProcessingErr, ActorRef, RpcReplyPort};
use tracing::{info, warn};

use crate::draining::Draining;
use crate::early_build_result::{EarlyBuildResult, FinishedEarlyBuild, WorkerEarlyBuilds};
use crate::fleet_state::WorkerLoadAndJobs;
use crate::input_fetch_vm_needs::proxy_startable_fetches;
use crate::input_waits::InputWaits;
use crate::jobs::{
    AssignDecision, Assignment, AssignmentMessage, AssignmentRecord, AwaitingReclaim,
    BoardActiveJob, CandidateDetail, DispatchAction, EarlyBuildInputDownload, HeldReclaim,
    HigherScoringWorker, JobHolderAnswer, JobTracker, LostMember, PendingComputeJob, PendingJob,
    PendingJobInfo, Reattached, RefusedAndRevokedReattachedJobs, RevokedJobs, ScoredCandidate,
    WorkerJobScore, outputs_present, score_worker_job_by_missing_inputs, visible_to,
    worker_capability_flags_allow_job,
};
use crate::loops::caps_of;
use crate::missing_download_paths::{collect_missing_paths, missing_dependency_totals};
use crate::proxy_queue_totals::{ProxyWithVmKinds, expected_fetch_work, expected_work};
use crate::proxy_running_totals::{
    RunningJob, assignment_created_at, running_jobs_with_expected_work,
    sum_running_job_totals_by_worker,
};
use crate::proxy_work_totals::{ProxyWorkTotals, ProxyWorkTotalsLastCalculationAndSend};
use crate::storage_backlog::{AssignedJobTransfers, BuildTransfer};
use crate::uncommitted_job_assignments::{
    HeldBuild, UncommittedJobAssignment, UncommittedJobAssignments, WorkerUncommittedBuilds,
};
use gradient_pool::session_port::{SessionPort, SessionSignal};
use gradient_pool::worker_jobs::JobsWithTotals;
use gradient_pool::worker_pool::{WorkerConnection, WorkerSlotFreeSoon};
use gradient_pool::worker_state::{AssignedJob, BuildSlotUse};
use gradient_pool::{ProjectAccess, WorkerCaps, WorkerInfo, WorkerPool};

pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_JOBS_PER_WORKER_PER_FILL: usize = 8;
const ASSIGN_PENDING_WORK_INTERVAL: Duration = Duration::from_secs(1);

pub(crate) fn should_send_demand(last_sent: u64, ready: u64) -> bool {
    last_sent != ready
        && (last_sent == 0
            || ready == 0
            || ready.abs_diff(last_sent).saturating_mul(4) >= last_sent)
}

fn held_build(job_id: String, job: &AssignedJob) -> HeldBuild {
    HeldBuild::new(job_id, job.stage != Some(BuildStage::Upload))
}

fn estimated_end_instant(slot_busy_seconds: Option<f64>) -> Option<Instant> {
    slot_busy_seconds
        .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
        .map(|duration| Instant::now() + duration)
}

fn attach_local_store_filters<'p>(
    pool: &'p WorkerPool,
    others: Vec<HigherScoringWorker<'static>>,
) -> Vec<HigherScoringWorker<'p>> {
    others
        .into_iter()
        .map(|other| HigherScoringWorker {
            local_store: pool.worker_local_store_bloom_filter(&other.worker_id),
            ..other
        })
        .collect()
}

pub struct Registration {
    pub worker: String,
    pub capabilities: GradientCapabilities,
    pub project_access: ProjectAccess,
    pub session: Arc<dyn SessionPort>,
    pub active: Vec<crate::jobs::Reattached>,
    pub reclaims_jobs: bool,
    pub protocol_version: u16,
    pub held_jobs_wait_deadline: Instant,
    pub is_new_worker_connection: bool,
    pub proxy_worker_id: Option<String>,
    pub manages_workers: bool,
    pub assignment_sender: tokio::sync::mpsc::UnboundedSender<AssignmentMessage>,
}

pub struct Registered {
    pub last_seen: Arc<AtomicI64>,
    pub unreclaimed: Vec<(String, AwaitingReclaim)>,
    pub revoked: RevokedJobs,
}

pub type WorkerCapabilities = gradient_pool::WorkerProfile;

#[derive(Debug, Clone)]
pub struct WorkerMetrics {
    pub cpu_usage_pct: f32,
    pub ram_free_mb: u64,
    pub disk_speed_mbps: Option<f32>,
    pub upload_speed_mbps: Option<f32>,
    pub download_speed_mbps: Option<f32>,
    pub build_peak_ram_mb: Option<Vec<(String, u64)>>,
    pub running_build_cpu_ram_samples: Option<Vec<gradient_wire::types::BuildUsageSample>>,
    pub disk_space: Option<gradient_wire::types::WorkerDiskSpace>,
    pub exits_at: Option<Instant>,
    pub exec: Option<gradient_wire::types::ExecInventory>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnclaimedReason {
    ClaimLost,
    ClaimFailed,
}

pub struct Released {
    pub job: Option<PendingJob>,
    pub worker_idle: bool,
    pub max_memory_mb: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Counts {
    pub workers: usize,
    pub idle_workers: usize,
    pub pending: usize,
    pub active: usize,
    pub pending_builds: u32,
    pub active_builds: u32,
    pub cpu_core_score_mean: Option<f64>,
    pub storage_backlog: crate::jobs::StorageBacklogSnapshot,
}

#[derive(Debug, Default)]
pub struct CanceledJobs {
    pub aborted_worker_jobs: Vec<(String, String)>,
    pub removed_member_dispatches: Vec<(String, DispatchedJobId)>,
}

pub(crate) const WAITING_ASSIGNMENT_ABORT_REASON: &str =
    "The server withdrew the job before the build started on this worker.";
pub(crate) const HIGHER_SCORE_REASON: &str = "The server withdrew the job because a build with a higher score took the build slot on this worker first. The build can go back to the queue once the inputs upload.";
pub(crate) const INSUFFICIENT_CAPACITY_REASON: &str = "The input uploads finished. The worker no longer had capacity for that job, so the server withdrew the job and requeued the build.";
fn job_release_reason(
    job: &PendingJob,
    project_access: &ProjectAccess,
    capabilities: &GradientCapabilities,
) -> Option<&'static str> {
    if !project_access.contains(&job.project_id()) {
        Some("project deactivated worker")
    } else if !worker_capability_flags_allow_job(job, capabilities) {
        Some("worker lost a capability needed by this job")
    } else {
        None
    }
}

const WAITING_BUILD_GONE_REASON: &str =
    "The waiting build no longer needs its inputs on this worker.";
const EARLY_DOWNLOAD_ACCESS_LOST_REASON: &str =
    "The worker lost permission to run the build that these inputs belong to.";
const PROJECT_ACCESS_LOST_REASON: &str = "The input uploads finished. The worker no longer had access to the project of that build, so the server withdrew the job and requeued the build.";
const CLUSTER_JOB_WITHDRAWAL_REASON: &str =
    "The server withdrew the build from this worker because the build was part of a cluster job.";
pub(crate) const BUILD_ALREADY_TAKEN_REASON: &str =
    "Another worker took the build before this worker started it.";
pub(crate) const DATABASE_ERROR_REASON: &str =
    "The server failed to record this worker's job. The build is back in the queue.";
pub(crate) const ABORTED_BUILD_REASON: &str = "Aborted before build start on this worker.";

pub(crate) const INPUTS_NOT_SENT_REASON: &str = "The build did not use exactly the inputs that the server sent to the worker. The build is back in the queue.";
pub(crate) const INPUT_CONTENT_CHANGED_REASON: &str =
    "The contents of the input differ from what this build used. The build went back to the queue.";

#[derive(Default)]
pub struct StartedBuildsAndFinishedBatches {
    pub started: Vec<PendingComputeJob>,
    pub saving: Vec<DerivationBuildId>,
    pub finished: Vec<WorkerEarlyBuilds>,
}

pub struct AcceptedBuildOutput {
    pub dispatched_job: DispatchedJobId,
    pub build: PendingComputeJob,
    pub worker_builds: WorkerUncommittedBuilds,
}

pub struct UncommittedBuildOutput {
    pub derivation: DerivationId,
    pub output_paths: Vec<String>,
    pub worker_builds: WorkerUncommittedBuilds,
}

pub struct BuildBeforeInputStorage {
    pub parent: ParentWithPendingInputs,
    pub build: PendingComputeJob,
}

pub struct EnqueueManyEntry {
    pub key: String,
    pub job: PendingJob,
    pub member_of: Option<gradient_db::scheduling::cluster::MemberOf>,
}

#[allow(
    clippy::large_enum_variant,
    reason = "one message per mailbox send; boxing only relocates the allocation"
)]
pub enum SchedulerMsg {
    Register(Registration, RpcReplyPort<Option<Registered>>),
    Unregister {
        worker: String,
        grace: Duration,
        held_attempts: HashSet<ClusterAttemptId>,
        reply: RpcReplyPort<crate::jobs::Disconnected>,
    },
    TakeUnreclaimed {
        now: Instant,
        reply: RpcReplyPort<Vec<(String, AwaitingReclaim)>>,
    },
    ReturnUnreclaimed {
        unreclaimed: Vec<(String, AwaitingReclaim)>,
        reply: RpcReplyPort<()>,
    },
    PutBackInReclaimHold {
        held: Vec<(String, AwaitingReclaim)>,
        reply: RpcReplyPort<()>,
    },
    Reclaim {
        worker: String,
        listed: Vec<DispatchedJobId>,
        reply: RpcReplyPort<HeldReclaim>,
    },
    RestoreReclaimed {
        worker: String,
        reattached: Vec<Reattached>,
        hold_again: Vec<(String, AwaitingReclaim)>,
        reply: RpcReplyPort<RefusedAndRevokedReattachedJobs>,
    },
    TakeUnlisted {
        worker: String,
        listed: HashSet<DispatchedJobId>,
        reply: RpcReplyPort<Vec<(String, AwaitingReclaim)>>,
    },
    ActiveDispatchIdsForEndedWorker {
        worker: String,
        reply: RpcReplyPort<Vec<DispatchedJobId>>,
    },
    ReturnUnsentAssignments {
        worker: String,
        assignments: HashSet<DispatchedJobId>,
        reply: RpcReplyPort<()>,
    },
    IsConnected {
        worker: String,
        reply: RpcReplyPort<bool>,
    },
    WorkerPort {
        worker: String,
        reply: RpcReplyPort<Option<Arc<dyn SessionPort>>>,
    },
    AuthorizedFor {
        worker: String,
        project: ProjectId,
        reply: RpcReplyPort<bool>,
    },
    ReplaceWorkerAuthorization {
        worker: String,
        project_access: ProjectAccess,
        capabilities: GradientCapabilities,
        reply: RpcReplyPort<RevokedJobs>,
    },
    Reauth {
        worker: String,
    },
    UpdateCapabilities {
        worker: String,
        caps: WorkerCapabilities,
        reply: RpcReplyPort<()>,
    },
    UpdateMetrics {
        worker: String,
        metrics: WorkerMetrics,
        reply: RpcReplyPort<()>,
    },
    UpdateWorkerLocalStoreBloomFilter {
        worker: String,
        filter: WorkerStorePathBloomFilter,
        reply: RpcReplyPort<()>,
    },
    MissingInputClosureRows {
        worker: String,
        probe_words: Vec<[u64; 2]>,
        reply: RpcReplyPort<HashSet<[u64; 2]>>,
    },
    MissingDrvFiles {
        worker: String,
        derivations: Vec<(DerivationId, Option<[u64; 2]>)>,
        reply: RpcReplyPort<Vec<DerivationId>>,
    },
    CancelDraining {
        worker: String,
        reply: RpcReplyPort<bool>,
    },
    MarkDraining {
        worker: String,
        admin_stop_requested: bool,
        reply: RpcReplyPort<()>,
    },
    SetVmKinds {
        proxy_worker_id: String,
        kinds: Vec<VmKind>,
        reply: RpcReplyPort<()>,
    },
    GetConnectedWorkers {
        reply: RpcReplyPort<Vec<WorkerConnection>>,
    },
    GetWorkersToCheck {
        reply: RpcReplyPort<HashSet<String>>,
    },
    BuildEndedBeforeCommit {
        worker: String,
        job_id: String,
        assignment_id: DispatchedJobId,
        succeeded: bool,
        reply: RpcReplyPort<(bool, Option<UncommittedBuildOutput>)>,
    },
    EnterStage {
        worker: String,
        job_id: String,
        stage: BuildStage,
        held_drv_probe_words: Vec<[u64; 2]>,
    },
    Enqueue {
        job_id: String,
        job: PendingJob,
        reply: RpcReplyPort<()>,
    },
    EnqueueMany {
        entries: Vec<EnqueueManyEntry>,
        withdraw_job_ids: Vec<String>,
        reply: RpcReplyPort<()>,
    },
    ClusterSnapshot {
        reply: RpcReplyPort<crate::cluster::ClusterSnapshot>,
    },
    TakePlacement {
        placement: crate::cluster::Placement,
        attempt: ClusterAttemptId,
        instance: Arc<InstanceContext>,
        reply: RpcReplyPort<Option<crate::cluster::Committing>>,
    },
    RestoreCluster {
        cluster: crate::cluster::PendingCluster,
        seats: Vec<(String, String)>,
        reply: RpcReplyPort<()>,
    },
    SignalWorkers {
        signals: Vec<(String, SessionSignal)>,
        reply: RpcReplyPort<()>,
    },
    ClaimInputFetch {
        worker: String,
        fetch_id: String,
        signal: SessionSignal,
        reply: RpcReplyPort<bool>,
    },
    ReleaseInputFetch {
        worker: String,
        fetch_id: String,
        reply: RpcReplyPort<()>,
    },
    DropCluster {
        seats: Vec<(String, String)>,
        reply: RpcReplyPort<()>,
    },
    Reserve {
        reservation: crate::cluster::Reservation,
        reply: RpcReplyPort<bool>,
    },
    ReleaseReservation {
        cluster: gradient_types::ids::ClusterJobId,
    },
    Reservation {
        reply: RpcReplyPort<Option<crate::cluster::Reservation>>,
    },
    DropWaiting {
        cluster: gradient_types::ids::ClusterJobId,
        reply: RpcReplyPort<Option<crate::cluster::PendingCluster>>,
    },
    DropWaitingMembers {
        cluster: gradient_types::ids::ClusterJobId,
        members: Vec<gradient_types::ids::ClusterMemberId>,
        reply: RpcReplyPort<Option<crate::cluster::PendingCluster>>,
    },
    IsAborting {
        job_id: String,
        reply: RpcReplyPort<bool>,
    },
    ReturnMember {
        worker: String,
        key: String,
        assignment_id: DispatchedJobId,
        job: PendingJob,
        attempt: ClusterAttemptId,
        reply: RpcReplyPort<()>,
    },
    Rejected {
        worker: String,
        job_id: String,
        job_limit_exceeded: bool,
        reply: RpcReplyPort<()>,
    },
    RecordFailedWorker {
        worker: String,
        job_id: String,
    },
    ReturnUnclaimedAssignment {
        worker: String,
        job_id: String,
        reason: UnclaimedReason,
        reply: RpcReplyPort<Option<gradient_types::ids::ExecJobAttemptId>>,
    },
    Release {
        worker: String,
        job_id: String,
        reply: RpcReplyPort<Released>,
    },
    JobFinished {
        worker: String,
        job_id: String,
        assignment_id: DispatchedJobId,
        job_succeeded: bool,
    },
    ResetJobForReportResend {
        worker: String,
        job_id: String,
        disconnect_job_hold_duration: Duration,
    },
    AbortJob {
        worker: String,
        job_id: String,
        reason: String,
        reply: RpcReplyPort<bool>,
    },
    ReapOverdueAborts {
        grace: Duration,
        reply: RpcReplyPort<Vec<(String, DispatchedJobId, PendingJob)>>,
    },
    AbortEvaluation {
        evaluation_id: EvaluationId,
        /// A shared build is global. The ones the abort spared are still wanted by a live
        /// evaluation, and their workers must keep building.
        aborted_shared_builds: Vec<DerivationBuildId>,
        reply: RpcReplyPort<CanceledJobs>,
    },
    Prioritize {
        evaluation: Option<EvaluationId>,
        shared_builds: Vec<DerivationBuildId>,
        reply: RpcReplyPort<()>,
    },
    CancelJobs {
        job_ids: Vec<String>,
        reply: RpcReplyPort<CanceledJobs>,
    },
    GetJobById {
        job_id: String,
        reply: RpcReplyPort<Option<PendingJob>>,
    },
    GetJobHolder {
        worker: String,
        job_id: String,
        reply: RpcReplyPort<JobHolderAnswer>,
    },
    MarkEvaluationJobReportBatchLost {
        job_id: String,
        evaluation_id: EvaluationId,
        message: String,
        reply: RpcReplyPort<bool>,
    },
    ActiveBuildDispatch {
        worker: String,
        job_id: String,
        reply: RpcReplyPort<Option<(DispatchedJobId, PendingComputeJob)>>,
    },
    AcceptFirstActiveBuildOutputReport {
        worker: String,
        job_id: String,
        reply: RpcReplyPort<Option<AcceptedBuildOutput>>,
    },
    LimitReportedBuildMetricsToWorkerAdvertisedRamAndCoreCount {
        worker: String,
        job_id: String,
        metrics: BuildMetrics,
        reply: RpcReplyPort<BuildMetrics>,
    },
    UndoBuildOutputReportAcceptanceAfterBuildGraphRecordFailure {
        worker: String,
        job_id: String,
        assignment_id: DispatchedJobId,
    },
    ActiveExecAttempt {
        worker: String,
        job_id: String,
        reply: RpcReplyPort<Option<gradient_types::ids::ExecJobAttemptId>>,
    },
    OwnsDispatch {
        worker: String,
        job_id: String,
        assignment_id: DispatchedJobId,
        reply: RpcReplyPort<bool>,
    },
    CanSendAssignments {
        worker: String,
        assignments: Vec<(String, DispatchedJobId)>,
        reply: RpcReplyPort<Vec<bool>>,
    },
    PendingJob {
        job_id: String,
        reply: RpcReplyPort<Option<PendingJob>>,
    },
    Untracked {
        job_ids: Vec<String>,
        reply: RpcReplyPort<Vec<String>>,
    },
    BuildsWithPendingInputs {
        reply: RpcReplyPort<Vec<(DerivationBuildId, Vec<DerivationId>)>>,
    },
    LocalWorkerStatus {
        min_build_age: Duration,
        reply: RpcReplyPort<LocalWorkerStatusReply>,
    },
    SyncWaitingDownloads {
        status: HashMap<DerivationBuildId, BuildStatus>,
    },
    RequestEarlyDownloads {
        downloads: Vec<(String, EarlyBuildInputDownload)>,
    },
    DropEarlyDownload {
        worker: String,
        download_id: String,
    },
    AddPresentStorePaths {
        worker: String,
        probe_words: Vec<[u64; 2]>,
    },
    PrunePendingBuilds {
        stale: Box<dyn Fn(&PendingComputeJob) -> bool + Send>,
        reply: RpcReplyPort<usize>,
    },
    RemoveMatchingPendingJobs {
        kind: JobKind,
        matches: Box<dyn Fn(&PendingJob) -> bool + Send>,
        reply: RpcReplyPort<usize>,
    },
    RetainSbomOutputsJobsForActiveEvaluations {
        active: HashSet<EvaluationId>,
        reply: RpcReplyPort<HashSet<EvaluationId>>,
    },
    RemovePendingBuildsForDerivations {
        derivations: HashSet<DerivationId>,
        reply: RpcReplyPort<usize>,
    },
    RerankPendingBuilds {
        update: Box<dyn Fn(&mut PendingComputeJob) + Send>,
        reply: RpcReplyPort<()>,
    },
    PendingSharedBuilds {
        reply: RpcReplyPort<Vec<DerivationBuildId>>,
    },
    EstimatesToRefresh {
        changes: crate::build_history::Changes,
        reply: RpcReplyPort<
            Vec<(
                String,
                gradient_pool::estimate::GroupKey,
                DerivationId,
                gradient_types::ids::ProjectId,
            )>,
        >,
    },
    LearnEstimates {
        estimates: Vec<(String, gradient_pool::score::BuildEstimate)>,
    },
    LiftImports {
        checked: HashSet<DerivationBuildId>,
        lifted: HashSet<DerivationBuildId>,
        reply: RpcReplyPort<()>,
    },
    HasIdleEvalOnlyWorker {
        fetch_needs_secrets: bool,
        reply: RpcReplyPort<bool>,
    },
    Workers {
        reply: RpcReplyPort<Vec<WorkerInfo>>,
    },
    WorkerCaps {
        worker: String,
        reply: RpcReplyPort<Option<GradientCapabilities>>,
    },
    StaleWorkers {
        now_ms: i64,
        timeout_ms: i64,
        reply: RpcReplyPort<Vec<String>>,
    },
    Counts {
        reply: RpcReplyPort<Counts>,
    },
    PendingSnapshot {
        reply: RpcReplyPort<Vec<PendingJobInfo>>,
    },
    BoardActiveJobs {
        reply: RpcReplyPort<Vec<BoardActiveJob>>,
    },
    GetRunningJobsPerWorker {
        reply: RpcReplyPort<HashMap<String, Vec<RunningJob>>>,
    },
    SetOtherInstanceStates {
        states: Vec<WorkerLoadAndJobs>,
    },
    AssignDuringUpload {
        reporting_worker: String,
        builds: Vec<BuildBeforeInputStorage>,
        input_job_ids_by_derivation: HashMap<DerivationId, String>,
        reported: DerivationId,
        reported_output_paths: Vec<String>,
    },
    StartLoadedWaitingJobs {
        job_ids: Vec<String>,
        reply: RpcReplyPort<StartedBuildsAndFinishedBatches>,
    },
    OutputsSavedBeforeInputs {
        worker: String,
        job_id: String,
        assignment_id: DispatchedJobId,
        result: Arc<EarlyBuildResult>,
    },
    BatchSaveDone {
        worker: String,
        results: Vec<(FinishedEarlyBuild, BuildSaveResult)>,
        reply: RpcReplyPort<Option<WorkerEarlyBuilds>>,
    },
    CancelInputAssignments {
        input: DerivationId,
    },
    AbortWaitingAssignment {
        job_id: String,
        reason: &'static str,
    },
    ClearEarlyAssignment {
        worker: String,
        job_id: String,
        reply: RpcReplyPort<bool>,
    },
    #[cfg(test)]
    JobWaitsForInputCommit {
        worker: String,
        job_id: String,
        reply: RpcReplyPort<Option<bool>>,
    },
    #[cfg(test)]
    ReserveAllCores {
        worker: String,
        reply: RpcReplyPort<()>,
    },
    #[cfg(test)]
    GetReservedMillicores {
        worker: String,
        reply: RpcReplyPort<u32>,
    },
    #[cfg(test)]
    TrackedKeys {
        reply: RpcReplyPort<crate::jobs::TrackedKeys>,
    },
    #[cfg(test)]
    WorkerJobKindCount {
        worker: String,
        kind: JobKind,
        reply: RpcReplyPort<u32>,
    },
    #[cfg(test)]
    WorkerJobKindRemaining {
        worker: String,
        kind: JobKind,
        reply: RpcReplyPort<u32>,
    },
    #[cfg(test)]
    ActiveWorker {
        job_id: String,
        reply: RpcReplyPort<Option<String>>,
    },
    #[cfg(test)]
    WorkerHasStorePath {
        worker: String,
        store_path_hash: String,
        reply: RpcReplyPort<bool>,
    },
    #[cfg(test)]
    ExpireRejectionHolds {
        reply: RpcReplyPort<()>,
    },
    #[cfg(test)]
    WaitingCluster {
        cluster: gradient_types::ids::ClusterJobId,
        reply: RpcReplyPort<Option<crate::cluster::PendingCluster>>,
    },
    GetPendingBuildsByRequiredMemory {
        reply: RpcReplyPort<HashMap<gradient_types::ids::DerivationBuildId, u64>>,
    },
    RecentDecisions {
        reply: RpcReplyPort<Vec<AssignDecision>>,
    },
    CandidateDetail {
        id: DispatchedJobId,
        reply: RpcReplyPort<Option<CandidateDetail>>,
    },
    BumpRescore {
        reply: RpcReplyPort<()>,
    },
    ReOffer,
    UpdateInstanceContext(Arc<InstanceContext>),
    UpdateJobLimit {
        worker: String,
        kind: JobKind,
        limit: u32,
    },
    RequestJobFromOldWorker {
        worker: String,
        kind: JobKind,
    },
    AssignPendingWork,
    AssignPendingJobs,
}

impl SchedulerMsg {
    pub fn variant_name(&self) -> &'static str {
        match self {
            Self::Register(..) => "Register",
            Self::Unregister { .. } => "Unregister",
            Self::TakeUnreclaimed { .. } => "TakeUnreclaimed",
            Self::ReturnUnreclaimed { .. } => "ReturnUnreclaimed",
            Self::PutBackInReclaimHold { .. } => "PutBackInReclaimHold",
            Self::Reclaim { .. } => "Reclaim",
            Self::RestoreReclaimed { .. } => "RestoreReclaimed",
            Self::TakeUnlisted { .. } => "TakeUnlisted",
            Self::ActiveDispatchIdsForEndedWorker { .. } => "ActiveDispatchIdsForEndedWorker",
            Self::ReturnUnsentAssignments { .. } => "ReturnUnsentAssignments",
            Self::IsConnected { .. } => "IsConnected",
            Self::WorkerPort { .. } => "WorkerPort",
            Self::AuthorizedFor { .. } => "AuthorizedFor",
            Self::ReplaceWorkerAuthorization { .. } => "ReplaceWorkerAuthorization",
            Self::Reauth { .. } => "Reauth",
            Self::UpdateCapabilities { .. } => "UpdateCapabilities",
            Self::UpdateMetrics { .. } => "UpdateMetrics",
            Self::UpdateWorkerLocalStoreBloomFilter { .. } => "UpdateWorkerLocalStoreBloomFilter",
            Self::MissingInputClosureRows { .. } => "MissingInputClosureRows",
            Self::MissingDrvFiles { .. } => "MissingDrvFiles",
            Self::CancelDraining { .. } => "CancelDraining",
            Self::MarkDraining { .. } => "MarkDraining",
            Self::SetVmKinds { .. } => "SetVmKinds",
            Self::GetConnectedWorkers { .. } => "GetConnectedWorkers",
            Self::GetWorkersToCheck { .. } => "GetWorkersToCheck",
            Self::BuildEndedBeforeCommit { .. } => "BuildEndedBeforeCommit",
            Self::EnterStage { .. } => "EnterStage",
            Self::Enqueue { .. } => "Enqueue",
            Self::EnqueueMany { .. } => "EnqueueMany",
            Self::ClusterSnapshot { .. } => "ClusterSnapshot",
            Self::TakePlacement { .. } => "TakePlacement",
            Self::RestoreCluster { .. } => "RestoreCluster",
            Self::SignalWorkers { .. } => "SignalWorkers",
            Self::ClaimInputFetch { .. } => "ClaimInputFetch",
            Self::ReleaseInputFetch { .. } => "ReleaseInputFetch",
            Self::DropCluster { .. } => "DropCluster",
            Self::Reserve { .. } => "Reserve",
            Self::ReleaseReservation { .. } => "ReleaseReservation",
            Self::Reservation { .. } => "Reservation",
            Self::DropWaiting { .. } => "DropWaiting",
            Self::DropWaitingMembers { .. } => "DropWaitingMembers",
            Self::IsAborting { .. } => "IsAborting",
            Self::ReturnMember { .. } => "ReturnMember",
            Self::Rejected { .. } => "Rejected",
            Self::RecordFailedWorker { .. } => "RecordFailedWorker",
            Self::ReturnUnclaimedAssignment { .. } => "ReturnUnclaimedAssignment",
            Self::Release { .. } => "Release",
            Self::JobFinished { .. } => "JobFinished",
            Self::ResetJobForReportResend { .. } => "ResetJobForReportResend",
            Self::AbortJob { .. } => "AbortJob",
            Self::ReapOverdueAborts { .. } => "ReapOverdueAborts",
            Self::AbortEvaluation { .. } => "AbortEvaluation",
            Self::Prioritize { .. } => "Prioritize",
            Self::CancelJobs { .. } => "CancelJobs",
            Self::GetJobById { .. } => "GetJobById",
            Self::GetJobHolder { .. } => "GetJobHolder",
            Self::MarkEvaluationJobReportBatchLost { .. } => "MarkEvaluationJobReportBatchLost",
            Self::ActiveBuildDispatch { .. } => "ActiveBuildDispatch",
            Self::AcceptFirstActiveBuildOutputReport { .. } => "AcceptFirstActiveBuildOutputReport",
            Self::LimitReportedBuildMetricsToWorkerAdvertisedRamAndCoreCount { .. } => {
                "LimitReportedBuildMetricsToWorkerAdvertisedRamAndCoreCount"
            }
            Self::UndoBuildOutputReportAcceptanceAfterBuildGraphRecordFailure { .. } => {
                "UndoBuildOutputReportAcceptanceAfterBuildGraphRecordFailure"
            }
            Self::ActiveExecAttempt { .. } => "ActiveExecAttempt",
            Self::OwnsDispatch { .. } => "OwnsDispatch",
            Self::CanSendAssignments { .. } => "CanSendAssignments",
            Self::PendingJob { .. } => "PendingJob",
            Self::Untracked { .. } => "Untracked",
            Self::BuildsWithPendingInputs { .. } => "BuildsWithPendingInputs",
            Self::LocalWorkerStatus { .. } => "LocalWorkerStatus",
            Self::SyncWaitingDownloads { .. } => "SyncWaitingDownloads",
            Self::RequestEarlyDownloads { .. } => "RequestEarlyDownloads",
            Self::DropEarlyDownload { .. } => "DropEarlyDownload",
            Self::AddPresentStorePaths { .. } => "AddPresentStorePaths",
            Self::PrunePendingBuilds { .. } => "PrunePendingBuilds",
            Self::RemoveMatchingPendingJobs { .. } => "RemoveMatchingPendingJobs",
            Self::RetainSbomOutputsJobsForActiveEvaluations { .. } => {
                "RetainSbomOutputsJobsForActiveEvaluations"
            }
            Self::RemovePendingBuildsForDerivations { .. } => "RemovePendingBuildsForDerivations",
            Self::RerankPendingBuilds { .. } => "RerankPendingBuilds",
            Self::PendingSharedBuilds { .. } => "PendingSharedBuilds",
            Self::EstimatesToRefresh { .. } => "EstimatesToRefresh",
            Self::LearnEstimates { .. } => "LearnEstimates",
            Self::LiftImports { .. } => "LiftImports",
            Self::HasIdleEvalOnlyWorker { .. } => "HasIdleEvalOnlyWorker",
            Self::Workers { .. } => "Workers",
            Self::WorkerCaps { .. } => "WorkerCaps",
            Self::StaleWorkers { .. } => "StaleWorkers",
            Self::Counts { .. } => "Counts",
            Self::PendingSnapshot { .. } => "PendingSnapshot",
            Self::BoardActiveJobs { .. } => "BoardActiveJobs",
            Self::GetRunningJobsPerWorker { .. } => "GetRunningJobsPerWorker",
            Self::SetOtherInstanceStates { .. } => "SetOtherInstanceStates",
            Self::AssignDuringUpload { .. } => "AssignDuringUpload",
            Self::StartLoadedWaitingJobs { .. } => "StartLoadedWaitingJobs",
            Self::OutputsSavedBeforeInputs { .. } => "OutputsSavedBeforeInputs",
            Self::BatchSaveDone { .. } => "BatchSaveDone",
            Self::CancelInputAssignments { .. } => "CancelInputAssignments",
            Self::AbortWaitingAssignment { .. } => "AbortWaitingAssignment",
            Self::ClearEarlyAssignment { .. } => "ClearEarlyAssignment",
            #[cfg(test)]
            Self::JobWaitsForInputCommit { .. } => "JobWaitsForInputCommit",
            #[cfg(test)]
            Self::ReserveAllCores { .. } => "ReserveAllCores",
            #[cfg(test)]
            Self::GetReservedMillicores { .. } => "GetReservedMillicores",
            #[cfg(test)]
            Self::TrackedKeys { .. } => "TrackedKeys",
            #[cfg(test)]
            Self::WorkerJobKindCount { .. } => "WorkerJobKindCount",
            #[cfg(test)]
            Self::WorkerJobKindRemaining { .. } => "WorkerJobKindRemaining",
            #[cfg(test)]
            Self::ActiveWorker { .. } => "ActiveWorker",
            #[cfg(test)]
            Self::WorkerHasStorePath { .. } => "WorkerHasStorePath",
            #[cfg(test)]
            Self::ExpireRejectionHolds { .. } => "ExpireRejectionHolds",
            #[cfg(test)]
            Self::WaitingCluster { .. } => "WaitingCluster",
            Self::GetPendingBuildsByRequiredMemory { .. } => "GetPendingBuildsByRequiredMemory",
            Self::RecentDecisions { .. } => "RecentDecisions",
            Self::CandidateDetail { .. } => "CandidateDetail",
            Self::BumpRescore { .. } => "BumpRescore",
            Self::ReOffer => "ReOffer",
            Self::UpdateInstanceContext(..) => "UpdateInstanceContext",
            Self::UpdateJobLimit { .. } => "UpdateJobLimit",
            Self::RequestJobFromOldWorker { .. } => "RequestJobFromOldWorker",
            Self::AssignPendingWork => "AssignPendingWork",
            Self::AssignPendingJobs => "AssignPendingJobs",
        }
    }
}

struct FillPartTimer {
    minute_stats: &'static MinuteStats,
    lap_started: Instant,
}

impl FillPartTimer {
    fn start(minute_stats: &'static MinuteStats) -> Self {
        Self {
            minute_stats,
            lap_started: Instant::now(),
        }
    }

    fn lap(&mut self, part: &str) {
        let now = Instant::now();
        let ms = now.duration_since(self.lap_started).as_secs_f64() * 1000.0;
        self.minute_stats
            .record(metric::SCHEDULER_FILL_PART_MS, part, ms);
        self.lap_started = now;
    }
}

#[derive(Debug, Default)]
struct NextFillWorkers {
    every_worker: bool,
    workers: BTreeSet<String>,
}

impl NextFillWorkers {
    fn includes(&self, worker: &str) -> bool {
        self.every_worker || self.workers.contains(worker)
    }
}

pub struct CoreArgs {
    pub policy: Arc<dyn ScoringPolicy>,
    pub job_policy: Arc<dyn gradient_pool::WorkerJobPolicy>,
    pub minute_stats: &'static MinuteStats,
    pub input_waits: InputWaits,
    pub server_draining: Draining,
}

pub struct SchedulerCore {
    pool: WorkerPool,
    tracker: JobTracker,
    policy: Arc<dyn ScoringPolicy>,
    reservation: Option<crate::cluster::Reservation>,
    latest_instance_snapshot: Arc<InstanceContext>,
    fill_pending: bool,
    next_fill_workers: NextFillWorkers,
    self_actor_ref: Option<ActorRef<SchedulerMsg>>,
    transfers: AssignedJobTransfers,
    minute_stats: &'static MinuteStats,
    assignment_senders: HashMap<String, tokio::sync::mpsc::UnboundedSender<AssignmentMessage>>,
    sent_early_input_downloads: HashMap<DerivationBuildId, SentEarlyInputDownload>,
    last_sent_ready_counts_by_worker: HashMap<String, HashMap<JobKind, u32>>,
    last_sent_work_totals_by_proxy: HashMap<String, ProxyWorkTotalsLastCalculationAndSend>,
    other_instance_states: Vec<WorkerLoadAndJobs>,
    input_waits: InputWaits,
    uncommitted_assignments: UncommittedJobAssignments,
    server_draining: Draining,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningBuild {
    pub(crate) derivation: DerivationId,
    pub(crate) worker: String,
}

#[derive(Debug, Default)]
pub struct LocalWorkerStatusReply {
    pub(crate) running: Vec<RunningBuild>,
    pub(crate) running_derivation_ids: HashSet<DerivationId>,
    pub(crate) access_and_caps: HashMap<String, (ProjectAccess, Option<WorkerCaps>)>,
    pub(crate) sent_downloads: HashMap<DerivationBuildId, (DerivationId, String)>,
}

struct SentEarlyInputDownload {
    download_id: String,
    worker: String,
    derivation: DerivationId,
    pending: PendingJob,
}

impl SchedulerCore {
    fn request_worker_fill(&mut self) {
        self.next_fill_workers.every_worker = true;
        self.cast_fill_request();
    }

    fn request_one_worker_fill(&mut self, worker: &str) {
        if !self.next_fill_workers.includes(worker) {
            self.next_fill_workers.workers.insert(worker.to_owned());
        }
        self.cast_fill_request();
    }

    fn cast_fill_request(&mut self) {
        if std::mem::replace(&mut self.fill_pending, true) {
            return;
        }
        if let Some(actor) = &self.self_actor_ref {
            let _ = actor.cast(SchedulerMsg::AssignPendingJobs);
        }
    }

    fn fill_requested_workers(&mut self) -> bool {
        if !std::mem::take(&mut self.fill_pending) {
            return false;
        }
        let requested = std::mem::take(&mut self.next_fill_workers);
        let mut timer = FillPartTimer::start(self.minute_stats);
        let mut workers: Vec<String> = self
            .pool
            .non_draining_worker_ids()
            .filter(|worker| {
                requested.includes(worker) && self.assignment_senders.contains_key(*worker)
            })
            .map(str::to_owned)
            .collect();
        workers.sort_unstable();
        self.rebuild_worker_list();
        timer.lap("worker list");
        self.update_worker_job_demand();
        timer.lap("demand");
        if !self.tracker.has_pending() {
            return false;
        }
        let build_limit_hit =
            self.send_pending_jobs(&workers, &[JobKind::Build, JobKind::Exec], &mut timer);
        let workers = self.workers_sorted_by_evaluations(workers);
        let evaluation_limit_hit = self.send_pending_jobs(&workers, &[JobKind::Flake], &mut timer);
        build_limit_hit || evaluation_limit_hit
    }

    fn send_pending_jobs(
        &mut self,
        workers: &[String],
        kinds: &[JobKind],
        timer: &mut FillPartTimer,
    ) -> bool {
        let mut fill_limit_hit = false;
        for worker in workers {
            if !self.has_free_slot_for_any_kind(worker, kinds) {
                continue;
            }
            let instance = Arc::clone(&self.latest_instance_snapshot);
            let picked = self.assign_pending_jobs_for_kinds(worker, kinds, &instance);
            timer.lap("picks");
            let reached_fill_limit = picked.len() == MAX_JOBS_PER_WORKER_PER_FILL;
            if self.send_assignments(worker, picked) && reached_fill_limit {
                self.request_one_worker_fill(worker);
                fill_limit_hit = true;
            }
            timer.lap("send");
        }
        fill_limit_hit
    }

    fn workers_sorted_by_evaluations(&self, mut workers: Vec<String>) -> Vec<String> {
        workers.sort_by_key(|worker| self.pool.assigned_job_count(worker, &JobKind::Flake));
        workers
    }

    async fn sync_proxy_workloads(&mut self, now: Instant) {
        if self.fill_pending {
            return;
        }
        if self.last_sent_work_totals_by_proxy.is_empty() {
            self.tracker.replace_worker_vm_kinds(Vec::new());
            self.set_remote_worker_states(Vec::new());
            return;
        }
        let proxies: Vec<String> = self
            .last_sent_work_totals_by_proxy
            .iter()
            .filter(|(_, last)| last.can_recalculate(now))
            .map(|(proxy, _)| proxy.clone())
            .collect();
        if proxies.is_empty() {
            return;
        }
        self.tracker
            .replace_worker_vm_kinds(self.all_proxies_with_vm_kinds());
        self.update_input_fetch_vm_needs();
        let server_draining = self.server_draining.is_draining().await;
        for proxy in proxies {
            let mut totals = ProxyWorkTotals {
                running: self.proxy_remaining_work_by_worker(&proxy),
                ..ProxyWorkTotals::default()
            };
            if !server_draining {
                totals.queued = self.tracker.proxy_queued_work_by_architecture(&proxy);
                totals.queued_by_job_size = self
                    .tracker
                    .proxy_queued_work_by_architecture_and_job_size(&proxy);
            }
            let to_send = self
                .last_sent_work_totals_by_proxy
                .get_mut(&proxy)
                .and_then(|last| last.update_sent_totals(totals, now));
            if let Some(ProxyWorkTotals {
                queued,
                running,
                queued_by_job_size,
            }) = to_send
            {
                self.pool.signal(
                    &proxy,
                    SessionSignal::WorkTotals {
                        queued,
                        running,
                        queued_by_job_size,
                    },
                );
            }
        }
    }

    fn update_input_fetch_vm_needs(&mut self) {
        let unassigned = self.input_waits.unassigned();
        let startable = if unassigned.is_empty() {
            Vec::new()
        } else {
            proxy_startable_fetches(&unassigned, self.pool.all_workers(), self.pool.job_policy())
        };
        self.tracker.replace_input_fetches(startable);
    }

    fn set_remote_worker_states(&mut self, states: Vec<WorkerLoadAndJobs>) {
        self.tracker.set_other_server_job_ids(
            states
                .iter()
                .flat_map(|state| &state.running_jobs)
                .map(|job| job.job_id.clone())
                .collect(),
        );
        self.other_instance_states = states;
    }

    fn other_instance_worker_states_not_local(&self) -> impl Iterator<Item = &WorkerLoadAndJobs> {
        self.other_instance_states
            .iter()
            .filter(|state| !self.pool.is_connected(&state.worker.id))
    }

    fn all_proxies_with_vm_kinds(&self) -> Vec<ProxyWithVmKinds> {
        let on_other_instances = self
            .other_instance_worker_states_not_local()
            .filter(|state| state.worker.manages_workers)
            .map(|state| state.worker.clone());
        let mut proxies: Vec<ProxyWithVmKinds> = self
            .pool
            .connected_proxy_sessions()
            .chain(on_other_instances)
            .map(|session| ProxyWithVmKinds::new(&session, self.pool.job_policy()))
            .collect();
        proxies.sort_unstable_by(|a, b| a.proxy_worker_id.cmp(&b.proxy_worker_id));
        proxies.dedup_by(|a, b| a.proxy_worker_id == b.proxy_worker_id);
        proxies
    }

    fn proxy_remaining_work_by_worker(&self, proxy: &str) -> Vec<(String, JobTotals)> {
        let on_this_instance = self
            .pool
            .connected_workers()
            .filter(|(_, worker)| worker.proxy_worker_id.as_deref() == Some(proxy))
            .map(|(id, worker)| (id.to_owned(), running_jobs_with_expected_work(worker)));
        let on_other_instances = self
            .other_instance_worker_states_not_local()
            .filter(|state| state.worker.proxy_worker_id.as_deref() == Some(proxy))
            .map(|state| (state.worker.id.clone(), state.running_jobs.clone()));
        sum_running_job_totals_by_worker(
            on_this_instance.chain(on_other_instances),
            gradient_types::now(),
        )
    }

    fn rebuild_worker_list(&mut self) {
        self.tracker.replace_connected_workers(
            self.collect_connected_non_draining_worker_access_and_capabilities(),
        );
        self.tracker
            .forget_draining_workers(|id| self.pool.is_connected(id));
    }

    fn worker_supports_v75(&self, worker: &str) -> bool {
        let version = self.pool.worker_protocol_version(worker);
        version == 0 || version >= gradient_wire::JOB_LIMITS_SINCE
    }

    fn worker_builds_on_uncommitted_inputs(&self, worker: &str) -> bool {
        self.pool.worker_protocol_version(worker)
            >= gradient_wire::messages::UNCOMMITTED_INPUTS_SINCE
    }

    fn can_download_inputs_early(&self, worker: &str) -> bool {
        self.pool.worker_protocol_version(worker)
            >= gradient_wire::messages::EARLY_INPUT_DOWNLOADS_SINCE
            && self.assignment_senders.contains_key(worker)
            && !self.pool.worker_is_draining(worker)
    }

    fn local_worker_status(&self, min_build_age: Duration) -> LocalWorkerStatusReply {
        let mut reply = LocalWorkerStatusReply::default();
        for (job_id, worker, job) in self.tracker.active_jobs() {
            let Some((_, build)) = job.derivation_build_job() else {
                continue;
            };
            reply.running_derivation_ids.insert(build.derivation);
            let runs_long = self
                .pool
                .assigned_jobs(worker)
                .and_then(|jobs| jobs.get(job_id)?.build_started_at)
                .is_some_and(|started| started.elapsed() >= min_build_age);
            if runs_long && self.can_download_inputs_early(worker) {
                reply.running.push(RunningBuild {
                    derivation: build.derivation,
                    worker: worker.to_owned(),
                });
                if !reply.access_and_caps.contains_key(worker) {
                    reply
                        .access_and_caps
                        .insert(worker.to_owned(), self.auth_and_caps(worker));
                }
            }
        }
        reply.sent_downloads = self
            .sent_early_input_downloads
            .iter()
            .map(|(build, sent)| (*build, (sent.derivation, sent.worker.clone())))
            .collect();
        reply
    }

    fn sync_waiting_downloads(&mut self, status: &HashMap<DerivationBuildId, BuildStatus>) {
        self.stop_early_input_downloads(WAITING_BUILD_GONE_REASON, |core, build, sent| {
            let needed = match status.get(&build) {
                Some(BuildStatus::Created | BuildStatus::Queued) => true,
                Some(BuildStatus::Building) => core
                    .tracker
                    .is_active_job_on_worker(&sent.worker, &crate::jobs::build_job_key(build)),
                _ => false,
            };
            !needed || !core.can_download_inputs_early(&sent.worker)
        });
    }

    fn stop_worker_early_input_downloads(&mut self, worker: &str) {
        let (authorized, caps) = self.auth_and_caps(worker);
        self.stop_early_input_downloads(EARLY_DOWNLOAD_ACCESS_LOST_REASON, |_, _, sent| {
            sent.worker == worker && !visible_to(&sent.pending, &authorized, caps.as_ref())
        });
    }

    fn stop_early_input_downloads(
        &mut self,
        reason: &str,
        ended: impl Fn(&Self, DerivationBuildId, &SentEarlyInputDownload) -> bool,
    ) {
        let builds: Vec<DerivationBuildId> = self
            .sent_early_input_downloads
            .iter()
            .filter(|(build, sent)| ended(self, **build, sent))
            .map(|(build, _)| *build)
            .collect();
        for build in builds {
            if let Some(sent) = self.sent_early_input_downloads.remove(&build) {
                self.send_assignment(
                    &sent.worker,
                    AssignmentMessage::CancelUnstartedJob {
                        job_id: sent.download_id,
                        reason: reason.to_owned(),
                    },
                );
            }
        }
    }

    fn forget_early_input_downloads(&mut self, worker: &str) {
        self.sent_early_input_downloads
            .retain(|_, sent| sent.worker != worker);
    }

    fn request_early_downloads(&mut self, downloads: Vec<(String, EarlyBuildInputDownload)>) {
        for (worker, download) in downloads {
            let (authorized, caps) = self.auth_and_caps(&worker);
            let Some((derivation_build, build)) = download.pending.derivation_build_job() else {
                continue;
            };
            if !self.can_download_inputs_early(&worker)
                || !visible_to(&download.pending, &authorized, caps.as_ref())
            {
                continue;
            }
            let sent = SentEarlyInputDownload {
                download_id: download.download_id.clone(),
                worker: worker.clone(),
                derivation: build.derivation,
                pending: download.pending.clone(),
            };
            let message = AssignmentMessage::RequestEarlyInputDownload(Box::new(download));
            if self.send_assignment(&worker, message) {
                self.sent_early_input_downloads
                    .insert(derivation_build, sent);
            }
        }
    }

    fn update_worker_job_demand(&mut self) {
        let core = &*self;
        let ready_counts: Vec<(String, JobKind, u32)> = core
            .tracker
            .schedulable_workers()
            .iter()
            .filter(|(worker, _, _)| core.worker_supports_v75(worker))
            .flat_map(|(worker, authorized, caps)| {
                [JobKind::Build, JobKind::Flake, JobKind::Exec]
                    .into_iter()
                    .filter(|kind| caps.takes_jobs_of(kind))
                    .map(move |kind| {
                        let ready = core.jobs_worker_can_take(worker, authorized, caps, &kind);
                        (worker.clone(), kind, ready)
                    })
            })
            .collect();
        for (worker, kind, ready) in ready_counts {
            let last_sent = self
                .last_sent_ready_counts_by_worker
                .entry(worker.clone())
                .or_default()
                .entry(kind.clone())
                .or_default();
            if should_send_demand((*last_sent).into(), ready.into()) {
                *last_sent = ready;
                self.pool
                    .signal(&worker, SessionSignal::SendJobDemand { kind, ready });
            }
        }
    }

    fn jobs_worker_can_take(
        &self,
        worker: &str,
        authorized: &ProjectAccess,
        caps: &WorkerCaps,
        kind: &JobKind,
    ) -> u32 {
        let ready = self
            .tracker
            .count_eligible_queued_jobs(worker, kind)
            .saturating_add(
                self.tracker
                    .count_ready_cluster_job_members_for_worker(worker, authorized, caps, kind),
            );
        match kind {
            JobKind::Build if ready == 0 => 0,
            JobKind::Build => {
                ready.min(self.cpu_limited_build_slots(worker, &self.latest_instance_snapshot))
            }
            JobKind::Flake | JobKind::Exec => ready,
        }
    }

    fn has_free_slot_for_any_kind(&self, worker: &str, kinds: &[JobKind]) -> bool {
        kinds
            .iter()
            .any(|kind| self.pool.remaining_capacity(worker, kind) > 0)
    }

    fn send_assignments(&mut self, worker: &str, picked: Vec<Assignment>) -> bool {
        let mut failed_assignment_job_ids = Vec::new();
        for assignment in picked {
            let job_id = assignment.job_id().to_owned();
            if !self.send_assignment(worker, AssignmentMessage::JobAssignment(assignment)) {
                failed_assignment_job_ids.push(job_id);
            }
        }
        if failed_assignment_job_ids.is_empty() {
            return true;
        }
        self.request_worker_fill();
        for job_id in failed_assignment_job_ids {
            self.release_job(worker, &job_id);
            if let Some(job) = self.tracker.remove_active(&job_id) {
                self.tracker.add_pending(job_id, job);
            }
        }
        false
    }

    fn enter_stage(&mut self, worker: &str, job_id: &str, stage: BuildStage) {
        if self.pool.enter_stage(worker, job_id, stage) {
            self.transfers.set_job_stage(worker, job_id, stage);
        }
        if stage == BuildStage::Upload {
            self.start_or_withdraw_waiting_builds(worker, job_id);
        }
        self.request_one_worker_fill(worker);
    }

    fn release_job(&mut self, worker: &str, job_id: &str) -> bool {
        self.request_one_worker_fill(worker);
        self.release_job_without_fill(worker, job_id)
    }

    fn release_job_without_fill(&mut self, worker: &str, job_id: &str) -> bool {
        self.transfers.remove_job(worker, job_id);
        self.pool.release_job(worker, job_id)
    }

    fn worker_finished_job(
        &mut self,
        worker: &str,
        job_id: &str,
        assignment_id: DispatchedJobId,
        job_succeeded: bool,
    ) {
        if !self.tracker.owns_dispatch(worker, job_id, assignment_id) {
            return;
        }
        self.tracker.set_end_reported(job_id);
        self.pool.mark_worker_working(worker);
        self.release_job(worker, job_id);
        let finished_build = self
            .tracker
            .active_job(job_id)
            .filter(|job| job_succeeded && matches!(job, PendingJob::Compute(_)))
            .cloned();
        if let Some(build) = finished_build {
            self.add_build_store_paths_to_worker_bloom_filter(worker, &build);
        }
    }

    fn add_build_store_paths_to_worker_bloom_filter(&mut self, worker: &str, build: &PendingJob) {
        if !matches!(build, PendingJob::Compute(_)) {
            return;
        }
        let downloaded = collect_missing_paths(
            self.pool.worker_local_store_bloom_filter(worker),
            build.direct_inputs(),
        );
        let present: Vec<[u64; 2]> = downloaded
            .into_iter()
            .map(|path| path.store_path_bloom_filter_probe_words)
            .chain(
                build
                    .output_path_bloom_filter_probe_words_after_store_path_mapping()
                    .iter()
                    .copied(),
            )
            .flatten()
            .collect();
        self.pool
            .add_store_path_probe_words_to_worker_local_store_bloom_filter(worker, present);
    }

    fn return_rejected_job_to_pending(
        &mut self,
        worker: &str,
        job_id: &str,
        job_limit_exceeded: bool,
    ) {
        if self.discard_waiting_assignment(worker, job_id) {
            return;
        }
        self.release_job(worker, job_id);
        if self.tracker.is_active_job_on_worker(worker, job_id) {
            if !job_limit_exceeded {
                self.tracker
                    .record_rejection(worker, job_id, Instant::now());
            }
            self.return_to_pending(&[job_id.to_owned()]);
            info!(%worker, %job_id, "job rejected; re-queued");
        } else {
            warn!(%worker, %job_id, "Rejection from a worker that doesn't run the job. Ignored.");
        }
    }

    fn can_take_job(&self, worker: &str, kind: &JobKind) -> bool {
        self.pool.has_capacity(worker, kind)
            && (!self.vetoes_all_builds(worker, kind) || self.has_non_build_job(worker))
    }

    fn worker_job_capacity(&self, worker: &str, kind: &JobKind, instance: &InstanceContext) -> u32 {
        match kind {
            JobKind::Build => self.free_build_slots(worker, instance),
            JobKind::Flake if !self.worker_has_no_evaluation(worker) => 0,
            JobKind::Flake | JobKind::Exec => self.pool.remaining_capacity(worker, kind),
        }
    }

    fn free_build_slots(&self, worker: &str, instance: &InstanceContext) -> u32 {
        self.pool
            .remaining_capacity(worker, &JobKind::Build)
            .min(self.cpu_limited_build_slots(worker, instance))
    }

    fn cpu_limited_build_slots(&self, worker: &str, instance: &InstanceContext) -> u32 {
        if !self.policy.uses_free_cpu_cap() {
            return u32::MAX;
        }
        let default_build_millicores = self.default_build_reserved_millicores(worker, instance);
        self.pool.free_build_slots(worker, default_build_millicores)
    }

    fn default_build_reserved_millicores(&self, worker: &str, instance: &InstanceContext) -> u32 {
        let full_cores = self.pool.metrics_for(worker).map_or(0, |m| m.full_cores());
        gradient_pool::estimate::cores::expected_millicores(
            &gradient_pool::score::BuildEstimate::default(),
            instance,
            full_cores,
        )
    }

    fn cancel_worker_drain(&mut self, worker: &str) -> bool {
        self.pool.cancel_draining(worker);
        self.last_sent_ready_counts_by_worker.remove(worker);
        self.request_one_worker_fill(worker);
        self.pool.signal(worker, SessionSignal::DrainCancelled)
    }

    fn build_worker_score_input<'a>(
        &'a self,
        worker: &'a str,
        running_build_phases: &'a [gradient_pool::estimate::BuildResourceTimeline],
    ) -> WorkerContext<'a> {
        WorkerContext {
            worker_id: Some(worker),
            metrics: self.pool.metrics_for(worker),
            running_build_phases,
            ..WorkerContext::default()
        }
    }

    fn worker_can_take_build_ignoring_own_reservation(
        &self,
        worker: &str,
        job_id: &str,
        job: &PendingJob,
        instance: &InstanceContext,
    ) -> bool {
        let phases = self.pool.running_build_phase_timelines_except_job(
            worker,
            Instant::now(),
            Some(job_id),
        );
        let worker_ctx = WorkerContext {
            metrics: self.pool.metrics_without_job(worker, job_id),
            ..self.build_worker_score_input(worker, &phases)
        };
        self.tracker.job_fits_worker(
            job,
            self.pool.worker_local_store_bloom_filter(worker),
            &worker_ctx,
            &*self.policy,
            instance,
        )
    }

    fn reserved_ram_and_cpu(
        &self,
        worker: &str,
        job: &PendingJob,
        ram_need: &gradient_pool::score::RamNeed,
        outputs_present: bool,
        instance: &InstanceContext,
    ) -> (u64, u32) {
        let reserved_cpu_millicores = if job.is_derivation_build(outputs_present) {
            self.expected_millicores_on(worker, job)
        } else {
            0
        };
        (
            ram_need.reserved_mb(instance.unmeasured_build_ram_mb()),
            reserved_cpu_millicores,
        )
    }

    fn assign_pending_jobs_for_kinds(
        &mut self,
        worker: &str,
        kinds: &[JobKind],
        instance: &InstanceContext,
    ) -> Vec<Assignment> {
        let policy = Arc::clone(&self.policy);
        let mut instance = instance.clone();
        self.refresh_instance_context(&mut instance);
        self.latest_instance_snapshot = Arc::new(instance.clone());
        let mut picked = Vec::new();
        for kind in kinds {
            let remaining_job_slots = MAX_JOBS_PER_WORKER_PER_FILL.saturating_sub(picked.len());
            if remaining_job_slots == 0 {
                break;
            }
            let slot = crate::cluster::SlotKind::from(kind);
            if self
                .reservation
                .as_ref()
                .is_some_and(|r| r.holds(worker, slot))
                || !self.pool.has_capacity(worker, kind)
                || (self.vetoes_all_builds(worker, kind) && !self.record_full_cpu_refusals(worker))
            {
                continue;
            }
            let max_jobs_to_assign = usize::try_from(self.pool.remaining_capacity(worker, kind))
                .unwrap_or(usize::MAX)
                .min(remaining_job_slots);
            let (authorized, caps) = self.auth_and_caps(worker);
            let exec_peers = self.warm_exec_peers(worker, kind);
            let higher_scoring_workers = attach_local_store_filters(
                &self.pool,
                self.list_higher_scoring_workers(worker, kind, &instance),
            );
            let mut ranked = self.tracker.rank_jobs_of_kind(
                worker,
                &authorized,
                caps.as_ref(),
                self.pool.worker_local_store_bloom_filter(worker),
                kind,
                &*policy,
                &instance,
                &exec_peers,
                &higher_scoring_workers,
                max_jobs_to_assign,
            );
            let first_pick_of_kind = picked.len();
            while picked.len() < MAX_JOBS_PER_WORKER_PER_FILL
                && self.pool.remaining_capacity(worker, kind) > 0
            {
                if matches!(kind, JobKind::Build) && !self.can_take_job(worker, kind) {
                    break;
                }
                let caps = self.pool.worker_caps(worker);
                let higher_scoring_workers = attach_local_store_filters(
                    &self.pool,
                    self.list_higher_scoring_workers(worker, kind, &instance),
                );
                let Some(assignment) = self.tracker.assign_next_passing_candidate(
                    &mut ranked,
                    caps.as_ref(),
                    self.pool.worker_local_store_bloom_filter(worker),
                    &higher_scoring_workers,
                    &*policy,
                    &instance,
                ) else {
                    break;
                };
                self.reserve_assignment_on_worker(worker, &assignment);
                picked.push(assignment);
                self.refresh_instance_context(&mut instance);
            }
            let winners: Vec<&Assignment> = picked[first_pick_of_kind..].iter().collect();
            self.tracker.record_fill_pass_candidates(
                worker,
                kind,
                &winners,
                &ranked.scored,
                &ranked.worker_context,
                &ranked.instance_context,
            );
        }
        picked
    }

    fn reserve_assignment_on_worker(&mut self, worker: &str, assignment: &Assignment) {
        self.occupy(
            worker,
            assignment.job_id(),
            &assignment.pending,
            assignment.ram_need,
            assignment.outputs_present,
            Some(&assignment.assignment_record),
        );
        if let gradient_wire::types::Job::Exec(exec) = &assignment.job {
            self.pool.hold_exec(
                worker,
                assignment.job_id(),
                exec.requirement.devices.clone(),
                exec.requirement.guest,
            );
        }
    }

    fn vetoes_all_builds(&self, worker: &str, kind: &JobKind) -> bool {
        if !matches!(kind, JobKind::Build) {
            return false;
        }
        let phases = self
            .pool
            .running_build_phase_timelines(worker, Instant::now());
        self.policy
            .vetoes_all_builds(&self.build_worker_score_input(worker, &phases))
    }

    fn has_non_build_job(&self, worker: &str) -> bool {
        let (authorized, caps) = self.auth_and_caps(worker);
        self.tracker.has_non_build_job(
            worker,
            &authorized,
            caps.as_ref(),
            self.pool.worker_local_store_bloom_filter(worker),
        )
    }

    fn record_full_cpu_refusals(&mut self, worker: &str) -> bool {
        let (authorized, caps) = self.auth_and_caps(worker);
        self.tracker.record_full_cpu_refusals(
            worker,
            &authorized,
            caps.as_ref(),
            self.pool.worker_local_store_bloom_filter(worker),
        )
    }

    fn abort_running(&mut self, keep: impl Fn(&str, &PendingJob) -> bool) -> Vec<(String, String)> {
        let running: Vec<(String, String)> = self
            .tracker
            .active_jobs()
            .filter(|(job_id, _, job)| keep(job_id, job))
            .map(|(job_id, worker, _)| (worker.to_owned(), job_id.to_owned()))
            .collect();
        let now = Instant::now();
        for (worker, job_id) in &running {
            self.pool
                .send_abort(worker, job_id.clone(), "evaluation aborted".to_owned());
            self.tracker.mark_aborting(job_id, now);
        }
        running
    }

    fn occupy(
        &mut self,
        worker: &str,
        job_id: &str,
        job: &PendingJob,
        ram_need: gradient_pool::score::RamNeed,
        outputs_present: bool,
        record: Option<&AssignmentRecord>,
    ) {
        let expected_end =
            record.and_then(|record| estimated_end_instant(record.slot_busy_seconds));
        let build = self.active_build_transfer(job_id);
        self.transfers.set_job_transfer_data(worker, job_id, build);
        let reserved_ram_mb =
            ram_need.reserved_mb(self.latest_instance_snapshot.unmeasured_build_ram_mb());
        if matches!(job, PendingJob::Compute(_)) && !job.is_derivation_build(outputs_present) {
            self.pool
                .assign_non_build_job(worker, job_id, reserved_ram_mb, expected_end);
            self.store_job_expected_work(worker, job_id, job, outputs_present);
            return;
        }
        let reserved_cpu_millicores = self.expected_millicores_on(worker, job);
        let choice = record.and_then(|record| record.choice.as_ref());
        let usage_phases = self.expected_usage_phases(worker, job, choice, reserved_ram_mb);
        self.pool.assign_job(
            worker,
            job_id,
            job.job_kind(),
            reserved_ram_mb,
            reserved_cpu_millicores,
            expected_end,
        );
        self.store_job_expected_work(worker, job_id, job, outputs_present);
        if !usage_phases.is_empty() {
            self.pool
                .set_job_predicted_resource_usage(worker, job_id, usage_phases);
        }
    }

    fn expected_usage_phases(
        &self,
        worker: &str,
        job: &PendingJob,
        choice: Option<&CoreChoice>,
        reserved_ram_mb: u64,
    ) -> Vec<ResourceUsageSegment> {
        let mut usage_phases = job.usage_phases();
        if let PendingJob::Compute(build) = job
            && !usage_phases.is_empty()
        {
            let metrics = self.pool.metrics_for(worker);
            let cores = choice
                .map(|choice| choice.cores)
                .or_else(|| metrics.as_ref().map(WorkerMetricsView::full_cores))
                .unwrap_or(REFERENCE_CORES);
            let build_ms = expected_build_ms(
                &build.estimate,
                cores,
                metrics.as_ref(),
                worker,
                &self.latest_instance_snapshot,
            );
            scale_usage_phases(&mut usage_phases, build_ms, reserved_ram_mb);
        }
        usage_phases
    }

    fn store_job_expected_work(
        &mut self,
        worker: &str,
        job_id: &str,
        job: &PendingJob,
        outputs_present: bool,
    ) {
        let expected_work =
            expected_work(job, &self.latest_instance_snapshot, outputs_present).rounded_up();
        self.pool
            .set_job_expected_work(worker, job_id, expected_work);
    }

    fn expected_millicores_on(&self, worker: &str, job: &PendingJob) -> u32 {
        let full_cores = self.pool.metrics_for(worker).map_or(0, |m| m.full_cores());
        job.expected_millicores(&self.latest_instance_snapshot, full_cores)
    }

    fn update_capabilities(&mut self, worker: &str, caps: WorkerCapabilities) {
        self.pool.update_capabilities(worker, caps);
        self.stop_worker_early_input_downloads(worker);
        self.recompute_running_build_cpu(|on| on == worker);
    }

    fn set_instance_snapshot_recompute_cpu(&mut self, instance: &InstanceContext) {
        let mut instance = instance.clone();
        self.refresh_instance_context(&mut instance);
        self.latest_instance_snapshot = Arc::new(instance);
        self.tracker
            .set_server_averages_24h(Arc::clone(&self.latest_instance_snapshot));
        self.recompute_running_build_cpu(|_| true);
    }

    fn recompute_running_build_cpu(&mut self, on_worker: impl Fn(&str) -> bool) {
        let reservations: Vec<(String, String, u32)> = self
            .tracker
            .active_jobs()
            .filter(|(_, worker, _)| on_worker(worker))
            .map(|(job_id, worker, job)| {
                let millicores = self.expected_millicores_on(worker, job);
                (worker.to_owned(), job_id.to_owned(), millicores)
            })
            .collect();
        for (worker, job_id, millicores) in reservations {
            self.pool
                .set_job_reserved_cpu_millicores(&worker, &job_id, millicores);
        }
    }

    fn return_to_pending(&mut self, job_ids: &[String]) {
        for job_id in job_ids {
            self.cancel_assignments_waiting_on_job(job_id);
            if self.tracker.release_to_pending(job_id) {
                self.request_worker_fill();
            }
        }
    }

    fn assign_during_upload(
        &mut self,
        reporting_worker: &str,
        reported: DerivationId,
        reported_output_paths: &[String],
        builds: Vec<BuildBeforeInputStorage>,
        input_job_ids_by_derivation: HashMap<DerivationId, String>,
    ) {
        let mut worker_builds = self
            .uncommitted_snapshot_for_worker_jobs(reporting_worker, input_job_ids_by_derivation);
        for BuildBeforeInputStorage { parent, build } in builds {
            let job_id = crate::jobs::build_job_key(parent.derivation_build);
            if !worker_builds.can_assign_parent(&parent)
                || self.tracker.contains_job(&job_id)
                || self
                    .uncommitted_assignments
                    .early_assignment_for_job(&job_id)
                    .is_some()
            {
                continue;
            }
            let Some(uncommitted_input_paths) = self.uncommitted_input_paths(
                &worker_builds.builds_by_derivation,
                reported,
                reported_output_paths,
                &parent.pending_inputs,
            ) else {
                continue;
            };
            let uncommitted_indirect_input_paths = self
                .uncommitted_assignments
                .uncommitted_indirect_input_paths(reporting_worker, &parent.pending_inputs);
            let mut waiting = UncommittedJobAssignment {
                job_id,
                worker: reporting_worker.to_owned(),
                assignment_id: DispatchedJobId::now_v7(),
                pending_inputs: parent.pending_inputs.clone(),
                pending_input_job_ids: parent
                    .pending_inputs
                    .iter()
                    .filter_map(|input| worker_builds.builds_by_derivation.get(input))
                    .map(|build| build.job_id.clone())
                    .collect(),
                uncommitted_input_paths,
                job: PendingJob::Compute(build),
                record: None,
                finished: None,
                save_ref: Weak::new(),
            };
            let assigned = self
                .try_reserve_on_input_worker(&waiting)
                .map(|(record, score)| (waiting.worker.clone(), record, score))
                .or_else(|| self.reserve_on_worker_with_free_slot(&waiting, reported));
            let Some((worker, mut record, score)) = assigned else {
                continue;
            };
            let (_, caps) = self.auth_and_caps(&worker);
            let Some(worker_job) = waiting.job.assigned_job(caps.as_ref(), &mut record, None)
            else {
                self.release_job(&worker, &waiting.job_id);
                continue;
            };
            waiting.record = Some(record.clone());
            let assignment = Assignment {
                job: worker_job,
                ram_need: waiting
                    .job
                    .ram_need_with(record.choice.as_ref(), score.outputs_present),
                outputs_present: score.outputs_present,
                project_id: waiting.job.project_id(),
                assignment_record: record,
                pending: waiting.job.clone(),
                input_closure_rows: Vec::new(),
                assignment_kind: DispatchAction::UncommittedInputAssignment {
                    uncommitted_input_paths: waiting.uncommitted_input_paths.clone(),
                    uncommitted_indirect_input_paths,
                },
            };
            self.transfers.remove_job(&worker, &waiting.job_id);
            self.store_job_expected_work(
                &worker,
                &waiting.job_id,
                &waiting.job,
                score.outputs_present,
            );
            waiting.assignment_id = assignment.assignment_id();
            waiting.worker.clone_from(&worker);
            self.uncommitted_assignments.insert(waiting);
            if worker == reporting_worker {
                worker_builds.record_parent_assignment(&parent);
            }
            self.request_worker_fill();
            self.send_assignment_to_worker(&worker, assignment);
        }
    }

    fn uncommitted_input_paths(
        &self,
        builds_by_derivation: &HashMap<DerivationId, HeldBuild>,
        reported: DerivationId,
        reported_output_paths: &[String],
        pending_inputs: &[DerivationId],
    ) -> Option<Vec<String>> {
        let mut paths = BTreeSet::new();
        for input in pending_inputs {
            if *input == reported {
                paths.extend(reported_output_paths.iter().cloned());
                continue;
            }
            let job_id = &builds_by_derivation.get(input)?.job_id;
            paths.extend(self.build_for_job(job_id)?.output_paths());
        }
        (!paths.contains("")).then(|| paths.into_iter().collect())
    }

    fn build_for_job(&self, job_id: &str) -> Option<&PendingComputeJob> {
        match self
            .uncommitted_assignments
            .early_assignment_for_job(job_id)
        {
            Some(waiting) => Some(waiting.job.derivation_build_job()?.1),
            None => self.tracker.active_build_job(job_id),
        }
    }

    fn uncommitted_build_output(
        &self,
        worker: &str,
        job_id: &str,
    ) -> Option<UncommittedBuildOutput> {
        let build = self.build_for_job(job_id)?;
        self.worker_builds_on_uncommitted_inputs(worker)
            .then(|| UncommittedBuildOutput {
                derivation: build.derivation,
                output_paths: build.output_paths(),
                worker_builds: self.uncommitted_snapshot_for_worker(worker),
            })
    }

    fn uncommitted_snapshot_for_worker(&self, worker: &str) -> WorkerUncommittedBuilds {
        let builds = self
            .pool
            .assigned_jobs(worker)
            .into_iter()
            .flat_map(JobsWithTotals::iter)
            .filter_map(|(job_id, job)| {
                let build = self.build_for_job(job_id)?;
                Some((build.derivation, held_build(job_id.clone(), job)))
            })
            .collect();
        WorkerUncommittedBuilds::new(
            builds,
            self.uncommitted_assignments
                .early_assignments_for_worker(worker),
        )
    }

    fn uncommitted_snapshot_for_worker_jobs(
        &self,
        worker: &str,
        job_ids_by_derivation: HashMap<DerivationId, String>,
    ) -> WorkerUncommittedBuilds {
        let builds: HashMap<DerivationId, HeldBuild> = job_ids_by_derivation
            .into_iter()
            .filter_map(|(derivation, job_id)| {
                let job = self.pool.assigned_job(worker, &job_id)?;
                Some((derivation, held_build(job_id, job)))
            })
            .collect();
        let early_assignments: Vec<&UncommittedJobAssignment> = builds
            .keys()
            .flat_map(|input| {
                self.uncommitted_assignments
                    .early_assignments_waiting_for_input(*input)
            })
            .filter(|waiting| waiting.worker == worker)
            .collect();
        WorkerUncommittedBuilds::new(builds, early_assignments.into_iter())
    }

    fn waiting_build_inputs_present(&self, waiting: &UncommittedJobAssignment) -> bool {
        self.jobs_of_pending_inputs(waiting)
            .all(|(_, job)| job.stage == Some(BuildStage::Upload))
    }

    fn waiting_build_inputs_started(&self, waiting: &UncommittedJobAssignment) -> bool {
        self.jobs_of_pending_inputs(waiting)
            .all(|(_, job)| !job.waiting_for_input)
    }

    fn jobs_of_pending_inputs<'a>(
        &'a self,
        waiting: &'a UncommittedJobAssignment,
    ) -> impl Iterator<Item = (&'a String, &'a AssignedJob)> {
        waiting.pending_input_job_ids.iter().filter_map(|job_id| {
            let job = self.pool.assigned_job(&waiting.worker, job_id)?;
            Some((job_id, job))
        })
    }

    fn try_reserve_on_input_worker(
        &mut self,
        waiting: &UncommittedJobAssignment,
    ) -> Option<(AssignmentRecord, WorkerJobScore)> {
        let worker = waiting.worker.as_str();
        if !self.worker_builds_on_uncommitted_inputs(worker)
            || self.pool.worker_is_draining(worker)
            || !self.assignment_senders.contains_key(worker)
        {
            return None;
        }
        let assigned = self
            .try_assign_build_to_worker(waiting, &waiting.job)
            .ok()?;
        self.pool.assign_job_waiting_for_inputs(
            worker,
            &waiting.job_id,
            BuildSlotUse::SentBeforeInputs,
            0,
            0,
        );
        let scored = if self.waiting_build_inputs_started(waiting) {
            self.ensure_waiting_build_scores_highest(waiting)
        } else {
            Ok(())
        };
        if scored.is_err()
            || self.waiting_build_inputs_present(waiting)
                && self.try_start_early_build(waiting, &waiting.job).is_err()
        {
            self.release_job(worker, &waiting.job_id);
            return None;
        }
        Some(assigned)
    }

    fn reserve_on_worker_with_free_slot(
        &mut self,
        waiting: &UncommittedJobAssignment,
        reported: DerivationId,
    ) -> Option<(String, AssignmentRecord, WorkerJobScore)> {
        let input_is_early = waiting.pending_input_job_ids.iter().any(|job_id| {
            self.uncommitted_assignments
                .early_assignment_for_job(job_id)
                .is_some()
        });
        if waiting.pending_inputs != [reported] || input_is_early {
            return None;
        }
        let (worker, record, score) =
            self.pick_worker_for_uploading_input(&waiting.worker, &waiting.job_id, &waiting.job)?;
        let ram_need = waiting
            .job
            .ram_need_with(record.choice.as_ref(), score.outputs_present);
        let (reserved_ram_mb, reserved_cpu_millicores) = self.reserved_ram_and_cpu(
            &worker,
            &waiting.job,
            &ram_need,
            score.outputs_present,
            &self.latest_instance_snapshot,
        );
        self.pool.assign_job_waiting_for_inputs(
            &worker,
            &waiting.job_id,
            BuildSlotUse::WorkerBuildLimit,
            reserved_ram_mb,
            reserved_cpu_millicores,
        );
        Some((worker, record, score))
    }

    fn missing_worker_downloads(
        &self,
        waiting: &UncommittedJobAssignment,
        job: &PendingJob,
    ) -> WorkerJobScore {
        let outputs_on_worker: HashSet<[u64; 2]> = self
            .jobs_of_pending_inputs(waiting)
            .filter_map(|(job_id, _)| self.build_for_job(job_id))
            .flat_map(|build| {
                build
                    .output_path_bloom_filter_probe_words_after_store_path_mapping
                    .iter()
                    .copied()
                    .flatten()
            })
            .collect();
        let other_inputs: Vec<_> = job
            .direct_inputs()
            .iter()
            .filter(|input| {
                !input
                    .store_path_bloom_filter_probe_words
                    .is_some_and(|words| outputs_on_worker.contains(&words))
            })
            .cloned()
            .collect();
        let local_store = self.pool.worker_local_store_bloom_filter(&waiting.worker);
        WorkerJobScore {
            missing: missing_dependency_totals(local_store, &other_inputs),
            outputs_present: outputs_present(local_store, job),
        }
    }

    fn try_assign_build_to_worker(
        &self,
        waiting: &UncommittedJobAssignment,
        job: &PendingJob,
    ) -> Result<(AssignmentRecord, WorkerJobScore), &'static str> {
        let (worker, job_id) = (waiting.worker.as_str(), waiting.job_id.as_str());
        let (authorized, caps) = self.auth_and_caps(worker);
        if !visible_to(job, &authorized, caps.as_ref()) {
            return Err(PROJECT_ACCESS_LOST_REASON);
        }
        let missing_inputs = self.missing_worker_downloads(waiting, job);
        let (_, record, score) = self
            .tracker
            .pick_worker_without_reservation(
                [(worker.to_owned(), missing_inputs)],
                job_id,
                job,
                &*self.policy,
                &self.latest_instance_snapshot,
                |_| caps.clone(),
                |_| true,
            )
            .ok_or(INSUFFICIENT_CAPACITY_REASON)?;
        Ok((record, score))
    }

    fn try_score_waiting_build(
        &self,
        waiting: &UncommittedJobAssignment,
        job: &PendingJob,
    ) -> Result<(ScoredCandidate, WorkerJobScore), &'static str> {
        let (worker, job_id) = (waiting.worker.as_str(), waiting.job_id.as_str());
        let instance = &self.latest_instance_snapshot;
        let (authorized, caps) = self.auth_and_caps(worker);
        if !visible_to(job, &authorized, caps.as_ref()) {
            return Err(PROJECT_ACCESS_LOST_REASON);
        }
        let missing_inputs = self.missing_worker_downloads(waiting, job);
        let scored = self
            .tracker
            .score_job_on_worker(
                worker,
                caps.as_ref(),
                job_id,
                job,
                &missing_inputs,
                &self.tracker.project_work_shares(&*self.policy, instance),
                &*self.policy,
                instance,
            )
            .filter(|_| {
                self.worker_can_take_build_ignoring_own_reservation(worker, job_id, job, instance)
            })
            .ok_or(INSUFFICIENT_CAPACITY_REASON)?;
        Ok((scored, missing_inputs))
    }

    fn start_or_withdraw_waiting_builds(&mut self, worker: &str, input_job_id: &str) {
        let Some(input) = self
            .uncommitted_assignments
            .early_assignment_for_job(input_job_id)
            .and_then(UncommittedJobAssignment::derivation)
            .or_else(|| Some(self.tracker.active_build_job(input_job_id)?.derivation))
        else {
            return;
        };
        let startable: Vec<UncommittedJobAssignment> = self
            .uncommitted_assignments
            .early_assignments_waiting_for_input(input)
            .filter(|waiting| {
                waiting.worker == worker
                    && self
                        .pool
                        .assigned_job(worker, &waiting.job_id)
                        .is_some_and(|job| job.slot == BuildSlotUse::SentBeforeInputs)
                    && self.waiting_build_inputs_present(waiting)
            })
            .cloned()
            .collect();
        for waiting in startable {
            if let Err(reason) = self.try_start_early_build(&waiting, &waiting.job) {
                self.abort_waiting_assignment(&waiting.job_id, reason);
            }
        }
    }

    fn try_start_early_build(
        &mut self,
        waiting: &UncommittedJobAssignment,
        job: &PendingJob,
    ) -> Result<(), &'static str> {
        let (worker, job_id) = (waiting.worker.as_str(), waiting.job_id.as_str());
        let assigned = self
            .pool
            .assigned_job(worker, job_id)
            .ok_or(INSUFFICIENT_CAPACITY_REASON)?;
        if !assigned.waiting_for_input {
            return Ok(());
        }
        let slot = match assigned.slot {
            BuildSlotUse::SentBeforeInputs => self.choose_slot_before_inputs(waiting)?,
            BuildSlotUse::WorkerBuildLimit | BuildSlotUse::UploadResultSlot(_) => {
                assigned.slot.clone()
            }
        };
        let instance = Arc::clone(&self.latest_instance_snapshot);
        let (scored, missing_inputs) = self.try_score_waiting_build(waiting, job)?;
        let outputs_present = missing_inputs.outputs_present;
        let ram_need = job.ram_need_with(scored.choice.as_ref(), outputs_present);
        let (reserved_ram_mb, reserved_cpu_millicores) =
            self.reserved_ram_and_cpu(worker, job, &ram_need, outputs_present, &instance);
        let usage_phases =
            self.expected_usage_phases(worker, job, scored.choice.as_ref(), reserved_ram_mb);
        self.pool.start_waiting_job(
            worker,
            job_id,
            slot,
            reserved_ram_mb,
            reserved_cpu_millicores,
            estimated_end_instant(scored.expected_slot_busy_seconds(job)),
        );
        self.store_job_expected_work(worker, job_id, job, outputs_present);
        if !usage_phases.is_empty() {
            self.pool
                .set_job_predicted_resource_usage(worker, job_id, usage_phases);
        }
        if let Some(derivation) = waiting.derivation() {
            self.withdraw_lower_score_waiting_builds(worker, derivation);
        }
        Ok(())
    }

    fn withdraw_lower_score_waiting_builds(&mut self, worker: &str, started: DerivationId) {
        let next: Vec<UncommittedJobAssignment> = self
            .uncommitted_assignments
            .early_assignments_waiting_for_input(started)
            .filter(|waiting| {
                waiting.worker == worker && self.waiting_build_inputs_started(waiting)
            })
            .cloned()
            .collect();
        for waiting in next {
            if let Err(reason) = self.ensure_waiting_build_scores_highest(&waiting) {
                self.abort_waiting_assignment(&waiting.job_id, reason);
            }
        }
    }

    fn ensure_waiting_build_scores_highest(
        &self,
        waiting: &UncommittedJobAssignment,
    ) -> Result<(), &'static str> {
        let worker = waiting.worker.as_str();
        let input_job_id = self
            .jobs_of_pending_inputs(waiting)
            .max_by_key(|(_, job)| job.stage != Some(BuildStage::Upload))
            .map(|(job_id, _)| job_id);
        let caps = match &input_job_id {
            Some(job_id) => self.pool.worker_caps_without_job(worker, job_id),
            None => self.pool.worker_caps(worker),
        };
        if self.tracker.queued_build_scores_higher(
            worker,
            &waiting.job_id,
            &waiting.job,
            &self.missing_worker_downloads(waiting, &waiting.job),
            &*self.policy,
            &self.latest_instance_snapshot,
            self.pool.worker_local_store_bloom_filter(worker),
            &self.project_access(worker),
            caps.as_ref(),
        ) {
            return Err(HIGHER_SCORE_REASON);
        }
        Ok(())
    }

    fn choose_slot_before_inputs(
        &self,
        waiting: &UncommittedJobAssignment,
    ) -> Result<BuildSlotUse, &'static str> {
        let worker = waiting.worker.as_str();
        let build_slot_kind = crate::cluster::SlotKind::from(&JobKind::Build);
        if !self.pool.within_build_limit(worker)
            || self
                .reservation
                .as_ref()
                .is_some_and(|held| held.holds(worker, build_slot_kind))
        {
            return Err(INSUFFICIENT_CAPACITY_REASON);
        }
        let jobs = self.pool.assigned_jobs(worker);
        let uploading_input = self
            .jobs_of_pending_inputs(waiting)
            .map(|(job_id, _)| job_id)
            .find(|job_id| jobs.is_some_and(|jobs| !jobs.slot_taken_by_other(job_id)))
            .cloned();
        match uploading_input {
            Some(job_id) => Ok(BuildSlotUse::UploadResultSlot(job_id)),
            None if self.pool.remaining_capacity(worker, &JobKind::Build) > 0 => {
                Ok(BuildSlotUse::WorkerBuildLimit)
            }
            None => Err(INSUFFICIENT_CAPACITY_REASON),
        }
    }

    fn start_loaded_waiting_jobs(
        &mut self,
        job_ids: Vec<String>,
    ) -> StartedBuildsAndFinishedBatches {
        let mut finished_jobs_by_worker: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for job_id in &job_ids {
            if let Some(waiting) = self
                .uncommitted_assignments
                .early_assignment_for_job(job_id)
                .filter(|waiting| waiting.finished.is_some())
            {
                finished_jobs_by_worker
                    .entry(waiting.worker.clone())
                    .or_default()
                    .push(job_id.clone());
            }
        }
        let finished = finished_jobs_by_worker
            .into_iter()
            .filter_map(|(worker, job_ids)| {
                let saved_inputs = job_ids
                    .iter()
                    .filter_map(|job_id| {
                        self.uncommitted_assignments
                            .early_assignment_for_job(job_id)
                    })
                    .flat_map(|waiting| waiting.pending_inputs.iter().copied())
                    .collect();
                self.collect_finished_builds(&worker, job_ids, saved_inputs)
            })
            .collect();

        let mut started = Vec::new();
        let mut saving = Vec::new();
        for job_id in job_ids {
            let Some(waiting) = self
                .uncommitted_assignments
                .early_assignment_for_job(&job_id)
            else {
                continue;
            };
            let PendingJob::Compute(mut build) = waiting.job.clone() else {
                continue;
            };
            if waiting.saves_build() {
                saving.extend(build.derivation_build);
                continue;
            }
            build.ready_at = gradient_types::now();
            let job = PendingJob::Compute(build.clone());
            if self.start_or_withdraw_waiting_job(&job_id, job).is_none() {
                started.push(build);
            }
        }
        StartedBuildsAndFinishedBatches {
            started,
            saving,
            finished,
        }
    }

    fn add_finished_early_build(
        &mut self,
        worker: &str,
        job_id: &str,
        assignment_id: DispatchedJobId,
        result: Arc<EarlyBuildResult>,
    ) {
        if self.tracker.contains_job(job_id) {
            return;
        }
        let Some(waiting) = self
            .uncommitted_assignments
            .early_assignment_for_job_mut(job_id)
            .filter(|waiting| waiting.is_dispatch(worker, assignment_id))
        else {
            return;
        };
        if result.used_exactly(&waiting.uncommitted_input_paths) {
            waiting.finished = Some(result);
        } else {
            self.abort_waiting_assignment(job_id, INPUTS_NOT_SENT_REASON);
        }
    }

    fn collect_finished_builds(
        &mut self,
        worker: &str,
        job_ids: Vec<String>,
        mut saved_inputs: HashSet<DerivationId>,
    ) -> Option<WorkerEarlyBuilds> {
        let caps = self.pool.worker_caps(worker);
        let mut candidates = VecDeque::from(job_ids);
        let mut builds = Vec::new();
        while let Some(job_id) = candidates.pop_front() {
            let Some(waiting) = self
                .uncommitted_assignments
                .early_assignment_for_job_mut(&job_id)
                .filter(|waiting| {
                    waiting.worker == worker
                        && !waiting.saves_build()
                        && waiting
                            .pending_inputs
                            .iter()
                            .all(|input| saved_inputs.contains(input))
                })
            else {
                continue;
            };
            let (Some(result), Some(mut record), Some(derivation)) = (
                waiting.finished.clone(),
                waiting.record.clone(),
                waiting.derivation(),
            ) else {
                continue;
            };
            record.assignment_id = waiting.assignment_id;
            record.ready_at = gradient_types::now();
            let Some(job) = waiting.job.assigned_job(caps.as_ref(), &mut record, None) else {
                waiting.finished = None;
                continue;
            };
            let strong_ref = Arc::new(());
            waiting.save_ref = Arc::downgrade(&strong_ref);
            builds.push(FinishedEarlyBuild {
                assignment: Assignment {
                    job,
                    ram_need: waiting.job.ram_need_with(record.choice.as_ref(), false),
                    outputs_present: false,
                    project_id: waiting.job.project_id(),
                    assignment_record: record,
                    pending: waiting.job.clone(),
                    input_closure_rows: Vec::new(),
                    assignment_kind: DispatchAction::EarlyAssignmentInputsCommitted {
                        committed_input_paths: waiting.uncommitted_input_paths.clone(),
                    },
                },
                derivation,
                pending_inputs: waiting.pending_inputs.clone(),
                result,
                strong_ref,
            });
            saved_inputs.insert(derivation);
            candidates.extend(self.job_ids_waiting_for_input(derivation));
        }
        (!builds.is_empty()).then(|| WorkerEarlyBuilds {
            worker: worker.to_owned(),
            builds,
        })
    }

    fn job_ids_waiting_for_input(&self, input: DerivationId) -> Vec<String> {
        self.uncommitted_assignments
            .early_assignments_waiting_for_input(input)
            .map(|waiting| waiting.job_id.clone())
            .collect()
    }

    fn apply_batch_save_results(
        &mut self,
        worker: &str,
        results: Vec<(FinishedEarlyBuild, BuildSaveResult)>,
    ) -> Option<WorkerEarlyBuilds> {
        let mut saved = Vec::new();
        let mut saved_inputs = HashSet::new();
        for (build, result) in results {
            let job_id = build.assignment.job_id().to_owned();
            let Some(waiting) = self
                .uncommitted_assignments
                .early_assignment_for_job_mut(&job_id)
                .filter(|waiting| waiting.is_dispatch(worker, build.assignment.assignment_id()))
            else {
                continue;
            };
            let abort_reason = match result {
                BuildSaveResult::Saved(_) => {
                    self.uncommitted_assignments.remove(&job_id);
                    self.pool.mark_worker_working(worker);
                    self.release_job(worker, &job_id);
                    self.add_build_store_paths_to_worker_bloom_filter(
                        worker,
                        &build.assignment.pending,
                    );
                    saved_inputs.insert(build.derivation);
                    saved.push(build.assignment);
                    continue;
                }
                BuildSaveResult::InputNotSaved => {
                    waiting.save_ref = Weak::new();
                    continue;
                }
                BuildSaveResult::EvaluationRecordsPending => {
                    waiting.save_ref = Weak::new();
                    waiting.finished = None;
                    self.start_or_withdraw_waiting_job(&job_id, build.assignment.pending);
                    continue;
                }
                BuildSaveResult::ClaimRejected => BUILD_ALREADY_TAKEN_REASON,
                BuildSaveResult::BuildAborted => ABORTED_BUILD_REASON,
                BuildSaveResult::InputsDiffer => INPUT_CONTENT_CHANGED_REASON,
                BuildSaveResult::Failed(_) => DATABASE_ERROR_REASON,
            };
            self.abort_waiting_assignment(&job_id, abort_reason);
        }
        if saved.is_empty() {
            return None;
        }
        self.send_assignment(worker, AssignmentMessage::AssignmentsSaved(saved));
        let waiting_job_ids = saved_inputs
            .iter()
            .flat_map(|input| self.job_ids_waiting_for_input(*input))
            .collect();
        self.collect_finished_builds(worker, waiting_job_ids, saved_inputs)
    }

    fn pick_worker_for_uploading_input(
        &self,
        reporting_worker: &str,
        job_id: &str,
        job: &PendingJob,
    ) -> Option<(String, AssignmentRecord, WorkerJobScore)> {
        let instance = Arc::clone(&self.latest_instance_snapshot);
        let build_slot_kind = crate::cluster::SlotKind::from(&JobKind::Build);
        let no_project_access = ProjectAccess::no_project_access();
        let mut visible_free_workers: Vec<(String, WorkerJobScore)> = self
            .pool
            .all_workers()
            .into_iter()
            .filter(|worker| {
                !worker.draining
                    && self.worker_supports_v75(&worker.id)
                    && self.assignment_senders.contains_key(&worker.id)
                    && self.pool.remaining_capacity(&worker.id, &JobKind::Build) > 0
                    && !self
                        .reservation
                        .as_ref()
                        .is_some_and(|held| held.holds(&worker.id, build_slot_kind))
                    && visible_to(
                        job,
                        self.pool
                            .project_access_for_worker_id(&worker.id)
                            .unwrap_or(&no_project_access),
                        self.pool
                            .capabilities_without_timelines(&worker.id)
                            .as_ref(),
                    )
            })
            .map(|worker| {
                let local_store = self.pool.worker_local_store_bloom_filter(&worker.id);
                (
                    worker.id,
                    score_worker_job_by_missing_inputs(local_store, job),
                )
            })
            .collect();
        visible_free_workers.sort_unstable_by(|(a, a_score), (b, b_score)| {
            (
                a != reporting_worker,
                a_score.missing.nar_size,
                a_score.missing.path_count,
                a,
            )
                .cmp(&(
                    b != reporting_worker,
                    b_score.missing.nar_size,
                    b_score.missing.path_count,
                    b,
                ))
        });
        self.tracker.pick_worker_without_reservation(
            visible_free_workers,
            job_id,
            job,
            &*self.policy,
            &instance,
            |worker| self.pool.worker_caps(worker),
            |worker| {
                self.worker_can_take_build_ignoring_own_reservation(worker, job_id, job, &instance)
            },
        )
    }

    fn send_assignment_to_worker(&mut self, worker: &str, assignment: Assignment) {
        let job_id = assignment.job_id().to_owned();
        if !self.send_assignment(worker, AssignmentMessage::JobAssignment(assignment)) {
            self.uncommitted_assignments.remove(&job_id);
            self.release_job(worker, &job_id);
        }
    }

    fn send_assignment(&mut self, worker: &str, message: AssignmentMessage) -> bool {
        let sent = self
            .assignment_senders
            .get(worker)
            .is_some_and(|sender| sender.send(message).is_ok());
        if !sent {
            self.assignment_senders.remove(worker);
        }
        sent
    }

    fn cancel_assignments_waiting_on_job(&mut self, job_id: &str) {
        if let Some(build) = self.tracker.active_build_job(job_id) {
            let input = build.derivation;
            self.abort_waiting_assignments_for_input(input);
        }
    }

    fn abort_waiting_assignments_for_input(&mut self, input: DerivationId) {
        for waiting in self
            .uncommitted_assignments
            .take_assignments_for_input(input)
        {
            self.abort_uncommitted_assignment(&waiting, WAITING_ASSIGNMENT_ABORT_REASON);
        }
    }

    fn reap_overdue_aborts(
        &mut self,
        now: Instant,
        grace: Duration,
    ) -> Vec<(String, DispatchedJobId, PendingJob)> {
        let reaped = self.tracker.take_overdue_aborts(now, grace);
        for (worker, job_id, _, job) in &reaped {
            self.release_job(worker, job_id);
            if let Some((_, build)) = job.derivation_build_job() {
                self.abort_waiting_assignments_for_input(build.derivation);
            }
        }
        reaped
            .into_iter()
            .map(|(_, job_id, assignment, job)| (job_id, assignment, job))
            .collect()
    }

    fn abort_waiting_assignments(
        &mut self,
        job_ids: impl IntoIterator<Item = String>,
    ) -> Vec<(String, String)> {
        job_ids
            .into_iter()
            .filter_map(|job_id| {
                self.abort_waiting_assignment(&job_id, WAITING_ASSIGNMENT_ABORT_REASON)
            })
            .map(|waiting| (waiting.worker, waiting.job_id))
            .collect()
    }

    fn enqueue_jobs(&mut self, entries: Vec<EnqueueManyEntry>, withdraw_job_ids: Vec<String>) {
        for job_id in withdraw_job_ids {
            self.abort_waiting_assignment(&job_id, CLUSTER_JOB_WITHDRAWAL_REASON);
        }
        for EnqueueManyEntry {
            key,
            job,
            member_of,
        } in entries
        {
            match member_of {
                Some(of) => {
                    self.abort_waiting_assignment(&key, CLUSTER_JOB_WITHDRAWAL_REASON);
                    self.tracker.add_member(of, key, job);
                }
                None => {
                    if let Some(job) = self.start_or_withdraw_waiting_job(&key, job) {
                        self.tracker.add_pending(key, job);
                    }
                }
            }
        }
        self.request_worker_fill();
    }

    fn start_or_withdraw_waiting_job(
        &mut self,
        job_id: &str,
        mut job: PendingJob,
    ) -> Option<PendingJob> {
        let Some(waiting) = self
            .uncommitted_assignments
            .early_assignment_for_job(job_id)
            .cloned()
        else {
            return Some(job);
        };
        if waiting.saves_build() {
            return None;
        }
        match self.commit_early_assignment(&waiting, &mut job) {
            Ok(()) => {
                if let Some(waiting) = self
                    .uncommitted_assignments
                    .early_assignment_for_job_mut(job_id)
                {
                    waiting.finished = None;
                }
                None
            }
            Err(reason) => {
                self.abort_waiting_assignment(job_id, reason);
                Some(job)
            }
        }
    }

    fn commit_early_assignment(
        &mut self,
        waiting: &UncommittedJobAssignment,
        job: &mut PendingJob,
    ) -> Result<(), &'static str> {
        let worker = waiting.worker.as_str();
        let (mut record, score) = self.try_assign_build_to_worker(waiting, job)?;
        self.try_start_early_build(waiting, job)?;
        record.assignment_id = waiting.assignment_id;
        let caps = self.pool.worker_caps(worker);
        let worker_job = job
            .assigned_job(caps.as_ref(), &mut record, None)
            .ok_or(INSUFFICIENT_CAPACITY_REASON)?;
        let ram_need = job.ram_need_with(record.choice.as_ref(), score.outputs_present);
        let assignment = Assignment {
            job: worker_job,
            ram_need,
            outputs_present: score.outputs_present,
            project_id: job.project_id(),
            assignment_record: record,
            pending: job.clone(),
            input_closure_rows: Vec::new(),
            assignment_kind: DispatchAction::EarlyAssignmentInputsCommitted {
                committed_input_paths: waiting.uncommitted_input_paths.clone(),
            },
        };
        if !self.send_assignment(worker, AssignmentMessage::JobAssignment(assignment)) {
            return Err(INSUFFICIENT_CAPACITY_REASON);
        }
        self.tracker.restore_active(
            worker,
            Reattached::single(waiting.job_id.clone(), waiting.assignment_id, job.clone()),
        );
        let build = self.active_build_transfer(&waiting.job_id);
        self.transfers
            .replace_build_transfer(worker, &waiting.job_id, build);
        self.request_one_worker_fill(worker);
        Ok(())
    }

    fn release_early_assignment_worker_slot(&mut self, waiting: &UncommittedJobAssignment) {
        self.release_job(&waiting.worker, &waiting.job_id);
        if self
            .tracker
            .owns_dispatch(&waiting.worker, &waiting.job_id, waiting.assignment_id)
        {
            self.tracker.remove_active(&waiting.job_id);
        }
    }

    fn abort_waiting_assignment(
        &mut self,
        job_id: &str,
        reason: &str,
    ) -> Option<UncommittedJobAssignment> {
        let waiting = self.uncommitted_assignments.remove(job_id)?;
        self.abort_uncommitted_assignment(&waiting, reason);
        Some(waiting)
    }

    fn builds_with_pending_inputs(&self) -> Vec<(DerivationBuildId, Vec<DerivationId>)> {
        self.uncommitted_assignments
            .iter()
            .filter(|waiting| !waiting.saves_build())
            .filter(|waiting| {
                !self
                    .tracker
                    .owns_dispatch(&waiting.worker, &waiting.job_id, waiting.assignment_id)
            })
            .filter_map(|waiting| {
                let (shared_build, _) = waiting.job.derivation_build_job()?;
                Some((shared_build, waiting.pending_inputs.clone()))
            })
            .collect()
    }

    fn abort_uncommitted_assignment(&mut self, waiting: &UncommittedJobAssignment, reason: &str) {
        self.release_early_assignment_worker_slot(waiting);
        // Cancel messages go on the assignment channel, not the session signal channel.
        // Workers never receive AbortJob before the matching AssignJob.
        self.send_assignment(
            &waiting.worker,
            AssignmentMessage::CancelUnstartedJob {
                job_id: waiting.job_id.clone(),
                reason: reason.to_owned(),
            },
        );
        if let Some(derivation) = waiting.derivation() {
            self.abort_waiting_assignments_for_input(derivation);
        }
    }

    fn discard_waiting_assignment(&mut self, worker: &str, job_id: &str) -> bool {
        let Some(waiting) = self
            .uncommitted_assignments
            .remove_job_assignment_for_worker(job_id, worker)
        else {
            return false;
        };
        self.release_early_assignment_worker_slot(&waiting);
        if let Some(derivation) = waiting.derivation() {
            self.abort_waiting_assignments_for_input(derivation);
        }
        true
    }

    /// New values enter the pool before the idle worker signal at the end of the message. The next
    /// offer can't return aborted jobs directly to this worker.
    fn replace_worker_authorization(
        &mut self,
        worker: &str,
        project_access: ProjectAccess,
        capabilities: GradientCapabilities,
    ) -> RevokedJobs {
        let revoked = self.abort_and_requeue_jobs_worker_is_not_allowed_to_run(
            worker,
            &project_access,
            &capabilities,
        );
        self.pool
            .replace_worker_authorization(worker, project_access, capabilities);
        self.stop_worker_early_input_downloads(worker);
        self.release_cluster_reservation_if(|core, held| {
            held.seats_worker(worker)
                && !core.every_seated_worker_can_run_its_assigned_member(&held.placement)
        });
        self.request_worker_fill();
        revoked
    }

    fn release_cluster_reservation_if(
        &mut self,
        release: impl FnOnce(&Self, &crate::cluster::Reservation) -> bool,
    ) {
        if self
            .reservation
            .as_ref()
            .is_some_and(|held| release(self, held))
        {
            self.reservation = None;
            self.request_worker_fill();
        }
    }

    fn every_seated_worker_can_run_its_assigned_member(
        &self,
        placement: &crate::cluster::Placement,
    ) -> bool {
        let Some(cluster) = self.tracker.waiting_cluster(placement.cluster) else {
            return false;
        };
        placement.seats.iter().all(|seat| {
            let (authorized, caps) = self.auth_and_caps(&seat.worker);
            cluster
                .members
                .get(seat.member)
                .and_then(|member| member.job.as_ref())
                .is_some_and(|job| visible_to(job, &authorized, caps.as_ref()))
        })
    }

    fn abort_and_requeue_jobs_worker_is_not_allowed_to_run(
        &mut self,
        worker: &str,
        project_access: &ProjectAccess,
        capabilities: &GradientCapabilities,
    ) -> RevokedJobs {
        let lost_early_assignments: Vec<(String, &'static str)> = self
            .uncommitted_assignments
            .early_assignments_for_worker(worker)
            .filter_map(|waiting| {
                let reason = job_release_reason(&waiting.job, project_access, capabilities)?;
                Some((waiting.job_id.clone(), reason))
            })
            .collect();
        for (job_id, reason) in lost_early_assignments {
            self.abort_waiting_assignment(&job_id, reason);
        }
        let lost: Vec<(String, &'static str)> = self
            .tracker
            .active_jobs()
            .filter(|(job_id, on, _)| {
                *on == worker
                    && !self.tracker.is_aborting(job_id)
                    && !self.tracker.end_reported(job_id)
            })
            .filter_map(|(job_id, _, job)| {
                let reason = job_release_reason(job, project_access, capabilities)?;
                Some((job_id.to_owned(), reason))
            })
            .collect();
        let mut revoked = RevokedJobs::default();
        for (job_id, reason) in lost {
            let Some(assignment_id) = self.tracker.active_dispatch_id(worker, &job_id) else {
                continue;
            };
            self.pool
                .send_abort(worker, job_id.clone(), reason.to_owned());
            self.release_job(worker, &job_id);
            let Some(attempt) = self.tracker.active_cluster(&job_id) else {
                self.return_to_pending(std::slice::from_ref(&job_id));
                revoked.requeued_jobs.push((job_id, assignment_id));
                continue;
            };
            self.cancel_assignments_waiting_on_job(&job_id);
            if let Some(job) = self.tracker.remove_active(&job_id) {
                revoked.cluster_members.push(LostMember {
                    attempt,
                    assignment_id,
                    key: job_id,
                    job,
                });
            }
        }
        revoked
    }

    /// A build lost with its worker keeps the peak RAM the worker last reported for it. The
    /// next attempt reserves at least that much.
    fn unregister(
        &mut self,
        worker: &str,
        grace: Duration,
        held_attempts: &HashSet<ClusterAttemptId>,
    ) -> crate::jobs::Disconnected {
        let observed_peak_ram_mb = self.pool.observed_build_ram(worker);
        let reclaims_jobs = self.pool.reclaims_jobs(worker);
        let dropped_assignments = self
            .uncommitted_assignments
            .remove_worker_assignments(worker);
        let disconnected_worker_build_ids: Vec<DerivationId> = self
            .tracker
            .active_jobs()
            .filter(|(_, on, _)| *on == worker)
            .filter_map(|(_, _, job)| job.derivation_build_job())
            .map(|(_, build)| build.derivation)
            .chain(
                dropped_assignments
                    .iter()
                    .filter_map(UncommittedJobAssignment::derivation),
            )
            .collect();
        for input in disconnected_worker_build_ids {
            self.abort_waiting_assignments_for_input(input);
        }
        self.transfers.remove_worker_transfers(worker);
        let orphaned = self.pool.unregister(worker);
        self.assignment_senders.remove(worker);
        self.forget_early_input_downloads(worker);
        self.last_sent_ready_counts_by_worker.remove(worker);
        self.last_sent_work_totals_by_proxy.remove(worker);
        self.release_cluster_reservation_if(|_, held| held.seats_worker(worker));
        self.tracker.raise_predicted_ram(&observed_peak_ram_mb);
        let hold = if reclaims_jobs { grace } else { Duration::ZERO };
        let no_attempts = HashSet::new();
        let held_attempts = if hold.is_zero() {
            &no_attempts
        } else {
            held_attempts
        };
        let gone = self.tracker.hold_for_reclaim(
            worker,
            Instant::now() + hold,
            &observed_peak_ram_mb,
            held_attempts,
        );
        self.return_to_pending(&gone.requeued_keys);
        let dropped_waiting_job_ids: HashSet<String> = dropped_assignments
            .into_iter()
            .map(|waiting| waiting.job_id)
            .collect();
        let requeued_job_count = orphaned
            .iter()
            .filter(|job_id| !dropped_waiting_job_ids.contains(*job_id))
            .count();
        let total = requeued_job_count + gone.requeued.len() + gone.cluster_members.len();
        if total > 0 {
            info!(%worker, orphaned_jobs = total, "worker disconnected; jobs re-queued");
        }
        crate::jobs::Disconnected {
            observed_peak_ram_mb,
            ..gone
        }
    }

    fn restore(&mut self, worker: &str, reattached: Vec<Reattached>) -> RevokedJobs {
        for reattached in reattached {
            let job_id = reattached.job_id.clone();
            let assigned_at = assignment_created_at(reattached.assignment_id);
            let job = reattached.job.clone();
            let (cores, build_ram) = match &job {
                PendingJob::Compute(build) => (build.job.build.build_cores, build.build_ram),
                PendingJob::Eval(_) | PendingJob::Exec(_) => (None, None),
            };
            let ram_need = build_ram
                .unwrap_or_else(|| job.ram_need_at(cores.unwrap_or(REFERENCE_CORES), false));
            let held = match &job {
                PendingJob::Exec(exec) => Some((exec.spec.devices.clone(), exec.spec.guest)),
                PendingJob::Eval(_) | PendingJob::Compute(_) => None,
            };
            let split_member = reattached.cluster.is_some() && matches!(job, PendingJob::Eval(_));
            if self.tracker.restore_active(worker, reattached) {
                self.occupy(worker, &job_id, &job, ram_need, false, None);
                if split_member {
                    self.pool.set_job_split_evaluation(worker, &job_id);
                }
                if let Some(assigned_at) = assigned_at {
                    self.pool.set_job_assigned_at(worker, &job_id, assigned_at);
                }
                if let Some((devices, guest)) = held {
                    self.pool.hold_exec(worker, &job_id, devices, guest);
                }
            }
        }
        let (project_access, _) = self.auth_and_caps(worker);
        let capabilities = self.pool.gradient_caps_for(worker).unwrap_or_default();
        self.abort_and_requeue_jobs_worker_is_not_allowed_to_run(
            worker,
            &project_access,
            &capabilities,
        )
    }

    fn return_unreclaimed(&mut self, unreclaimed: &[(String, AwaitingReclaim)]) {
        if self.tracker.return_unreclaimed(unreclaimed) {
            self.request_worker_fill();
        }
    }

    fn refresh_instance_context(&self, instance: &mut InstanceContext) {
        let mut backlog = std::mem::take(&mut instance.storage_backlog);
        self.transfers
            .fill_backlog(&mut backlog, Instant::now(), instance);
        instance.storage_backlog = backlog;
    }

    fn active_build_transfer(&self, job_id: &str) -> Option<BuildTransfer> {
        let job = self.tracker.active_build_job(job_id)?;
        Some(BuildTransfer {
            substitute: job.substitute,
            is_chain_step: job.chain.is_chain_step,
            prioritized: job.prioritized,
            missing_nar_size: self.tracker.active_job_missing_nar_size(job_id),
            expected_upload_bytes: self
                .latest_instance_snapshot
                .expected_upload_bytes(&job.estimate),
            upload_expected_at: self.tracker.active_job_upload_expected_at(job_id),
        })
    }

    fn warm_exec_peers(&self, worker: &str, kind: &JobKind) -> Vec<crate::jobs::ExecPeer> {
        if !matches!(kind, JobKind::Exec) {
            return Vec::new();
        }

        self.pool
            .all_workers()
            .into_iter()
            .filter(|peer| peer.id != worker && self.pool.has_capacity(&peer.id, kind))
            .filter_map(|peer| {
                let (authorized, caps) = self.auth_and_caps(&peer.id);
                caps.filter(|caps| caps.exec.as_ref().is_some_and(|exec| exec.warm_guests > 0))
                    .map(|caps| crate::jobs::ExecPeer { authorized, caps })
            })
            .collect()
    }

    fn collect_connected_non_draining_worker_access_and_capabilities(
        &self,
    ) -> Vec<(String, ProjectAccess, WorkerCaps)> {
        self.pool
            .non_draining_worker_ids()
            .filter_map(|id| {
                let (authorized, caps) = self.access_and_caps_without_timelines(id);
                Some((id.to_owned(), authorized, caps?))
            })
            .collect()
    }

    fn access_and_caps_without_timelines(
        &self,
        worker: &str,
    ) -> (ProjectAccess, Option<WorkerCaps>) {
        (
            self.project_access(worker),
            self.pool.capabilities_without_timelines(worker),
        )
    }

    fn auth_and_caps(&self, worker: &str) -> (ProjectAccess, Option<WorkerCaps>) {
        (self.project_access(worker), self.pool.worker_caps(worker))
    }

    fn project_access(&self, worker: &str) -> ProjectAccess {
        self.pool
            .project_access_for_worker_id(worker)
            .cloned()
            .unwrap_or_else(ProjectAccess::no_project_access)
    }

    fn list_higher_scoring_workers(
        &self,
        worker: &str,
        kind: &JobKind,
        instance: &InstanceContext,
    ) -> Vec<HigherScoringWorker<'static>> {
        let idle_ids = self.other_idle_build_worker_ids(worker, kind, instance);
        let busy = self.other_busy_build_workers_freeing_soon(worker, kind);
        let mut full = self.other_build_worker_ids_starting_sooner(worker, kind, instance);
        let sleeping = !full.is_empty();
        full.retain(|other| {
            !idle_ids.contains(other) && !busy.iter().any(|soon| soon.worker_id == *other)
        });
        idle_ids
            .into_iter()
            .map(|other| (self.free_build_slots(&other, instance), other, None))
            .chain(
                busy.into_iter()
                    .map(|soon| (1, soon.worker_id.clone(), Some(soon))),
            )
            .chain(full.into_iter().map(|other| (0, other, None)))
            .map(|(available_build_slots, other, freeing)| {
                let (authorized, caps) = if available_build_slots == 0 {
                    self.access_and_caps_without_timelines(&other)
                } else {
                    self.auth_and_caps(&other)
                };
                let expected_slot_releases = if sleeping {
                    self.pool.expected_slot_releases(&other)
                } else {
                    Vec::new()
                };
                let available_ram_mb_now = caps
                    .as_ref()
                    .and_then(|caps| caps.metrics?.ram_available_mb());
                let time_until_free = freeing.as_ref().map(|soon| soon.time_until_free);
                let caps = match freeing {
                    None => caps,
                    Some(soon) => caps.map(|caps| WorkerCaps {
                        metrics: Some(soon.metrics),
                        job_end_resources: soon.job_end_resources,
                        ..caps
                    }),
                };
                HigherScoringWorker {
                    local_store: None,
                    available_build_slots,
                    time_until_free,
                    expected_slot_releases,
                    available_ram_mb_now,
                    worker_id: other,
                    authorized,
                    caps,
                }
            })
            .collect()
    }

    fn other_idle_build_worker_ids(
        &self,
        worker: &str,
        kind: &JobKind,
        instance: &InstanceContext,
    ) -> Vec<String> {
        use crate::cluster::SlotKind;

        if !matches!(kind, JobKind::Build) {
            return Vec::new();
        }
        self.pool
            .all_workers()
            .into_iter()
            .filter(|other| !other.draining && other.id != worker)
            .map(|other| other.id)
            .filter(|other| {
                self.free_build_slots(other, instance) > 0
                    && !self
                        .reservation
                        .as_ref()
                        .is_some_and(|r| r.holds(other, SlotKind::Build))
                    && !self.vetoes_all_builds(other, kind)
            })
            .collect()
    }

    fn other_build_worker_ids_starting_sooner(
        &self,
        worker: &str,
        kind: &JobKind,
        instance: &InstanceContext,
    ) -> Vec<String> {
        use crate::cluster::SlotKind;

        let start_delay_secs = |id: &str| {
            let metrics = self.pool.metrics_for(id);
            let durations = metrics.and_then(|metrics| metrics.first_assignment_durations);
            instance.seconds_until_job_start(Some(id), durations)
        };
        let own_delay_secs = start_delay_secs(worker);
        if !matches!(kind, JobKind::Build) || own_delay_secs <= 0.0 {
            return Vec::new();
        }
        self.pool
            .non_draining_worker_ids()
            .filter(|other| {
                *other != worker
                    && start_delay_secs(other) < own_delay_secs
                    && !self
                        .reservation
                        .as_ref()
                        .is_some_and(|r| r.holds(other, SlotKind::Build))
            })
            .map(str::to_owned)
            .collect()
    }

    fn other_busy_build_workers_freeing_soon(
        &self,
        worker: &str,
        kind: &JobKind,
    ) -> Vec<WorkerSlotFreeSoon> {
        use crate::cluster::SlotKind;

        if !matches!(kind, JobKind::Build) {
            return Vec::new();
        }
        let limit = Duration::from_secs(MAX_BUSY_WORKER_WAIT_SECONDS);
        self.pool
            .workers_freeing_slot_within(limit, Instant::now())
            .filter(|soon| soon.worker_id != worker)
            .filter(|soon| {
                !self
                    .reservation
                    .as_ref()
                    .is_some_and(|r| r.holds(&soon.worker_id, SlotKind::Build))
            })
            .collect()
    }

    fn take_placement(
        &mut self,
        placement: &crate::cluster::Placement,
        attempt: ClusterAttemptId,
        instance: &InstanceContext,
    ) -> Option<crate::cluster::Committing> {
        use crate::cluster::{CommittedSeat, SlotKind};

        let (seats_free, master_port) = {
            let cluster = self
                .tracker
                .waiting_cluster(placement.cluster)
                .filter(|c| c.ready())?;
            let mut seats_by_worker_slot: HashMap<(&str, SlotKind), u32> = HashMap::new();
            for s in &placement.seats {
                let kind = SlotKind::from(&cluster.members[s.member]);
                *seats_by_worker_slot
                    .entry((s.worker.as_str(), kind))
                    .or_default() += 1;
            }
            let seats_free = seats_by_worker_slot
                .iter()
                .all(|(&(worker, kind), &seats)| {
                    seats <= self.worker_job_capacity(worker, &kind.job_kind(), instance)
                });
            (seats_free, self.placement_master_port(cluster, placement))
        };
        if !seats_free || !self.every_seated_worker_can_run_its_assigned_member(placement) {
            return None;
        }
        let master_port = master_port?;

        let cluster = self.tracker.take_cluster(placement.cluster)?;
        let mut roles: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();
        let index_of: Vec<u32> = cluster
            .members
            .iter()
            .map(|m| {
                let next = roles.entry(m.role.as_str()).or_default();
                *next += 1;
                *next - 1
            })
            .collect();

        let policy = Arc::clone(&self.policy);
        let mut instance = instance.clone();
        self.refresh_instance_context(&mut instance);
        let instance = Arc::new(instance);
        self.latest_instance_snapshot = Arc::clone(&instance);
        self.rebuild_worker_list();
        let seats: Option<Vec<CommittedSeat>> = placement
            .seats
            .iter()
            .map(|s| {
                let m = &cluster.members[s.member];
                let mut job = m.job.clone()?;
                let caps = self.pool.worker_caps(&s.worker);
                let mut record = self.tracker.member_record(
                    caps.as_ref(),
                    self.pool.worker_local_store_bloom_filter(&s.worker),
                    &m.key,
                    &job,
                    &*policy,
                    &instance,
                );
                let assigned = job.assigned_job(caps.as_ref(), &mut record, master_port)?;
                Some(CommittedSeat {
                    worker: s.worker.clone(),
                    key: m.key.clone(),
                    index: job.cluster_index().unwrap_or(index_of[s.member]),
                    record,
                    job,
                    assigned,
                    role: m.role.clone(),
                    primary: m.primary,
                    zone: caps.as_ref().and_then(|c| c.zone.clone()),
                    endpoint: caps.as_ref().and_then(|c| c.endpoint.clone()),
                })
            })
            .collect();
        let Some(seats) = seats else {
            warn!(cluster = %cluster.id, "a cluster member has no worker job; the cluster waits");
            self.tracker.restore_cluster(cluster);
            return None;
        };

        let active = seats
            .iter()
            .map(|s| {
                (
                    s.worker.clone(),
                    s.key.clone(),
                    s.record.assignment_id,
                    s.job.clone(),
                )
            })
            .collect();
        self.tracker.activate_members(attempt, active);
        for s in &seats {
            self.tracker.record_placement(&s.worker, &s.record, &s.job);
            let need = s.job.ram_need_with(s.record.choice.as_ref(), false);
            self.occupy(&s.worker, &s.key, &s.job, need, false, Some(&s.record));
            if matches!(s.job, PendingJob::Eval(_)) {
                self.pool.set_job_split_evaluation(&s.worker, &s.key);
            }
            if let gradient_wire::types::Job::Exec(exec) = &s.assigned {
                self.pool.hold_exec(
                    &s.worker,
                    &s.key,
                    exec.requirement.devices.clone(),
                    exec.requirement.guest,
                );
            }
        }

        Some(crate::cluster::Committing { cluster, seats })
    }

    fn placement_master_port(
        &self,
        cluster: &crate::cluster::PendingCluster,
        placement: &crate::cluster::Placement,
    ) -> Option<Option<u16>> {
        let master =
            placement
                .seats
                .iter()
                .find_map(|s| match cluster.members[s.member].job.as_ref()? {
                    crate::jobs::PendingJob::Exec(exec) if exec.node_index == 0 => {
                        Some((s.worker.as_str(), exec.spec.ports.as_slice()))
                    }
                    _ => None,
                });
        let Some((worker, forwarded)) = master else {
            return Some(None);
        };
        let allow = self.pool.worker_caps(worker)?.exec?.allow.ports;
        let port = crate::cluster::master_port(&allow, forwarded);
        if port.is_none() {
            warn!(cluster = %cluster.id, %worker, "every port of the master's allow.ports is forwarded; the cluster waits");
        }

        port.map(Some)
    }

    fn restore_placement(
        &mut self,
        cluster: crate::cluster::PendingCluster,
        seats: &[(String, String)],
    ) {
        for (worker, key) in seats {
            self.tracker.remove_active(key);
            self.release_job(worker, key);
        }
        self.tracker.restore_cluster(cluster);
    }

    fn cluster_snapshot(&self, now: Instant) -> crate::cluster::ClusterSnapshot {
        let mut clusters: Vec<_> = self
            .tracker
            .ready_clusters()
            .filter(|c| c.not_before.is_none_or(|t| t <= now))
            .cloned()
            .collect();
        let instance = Arc::clone(&self.latest_instance_snapshot);
        let connected = self.connected_slots();
        let max_member_count = clusters
            .iter()
            .map(|c| c.members.len())
            .max()
            .unwrap_or(0)
            .max(1);
        let mut slots: Vec<_> = connected
            .iter()
            .flat_map(|slot| {
                let free = self.worker_job_capacity(&slot.worker, &slot.kind.job_kind(), &instance);
                let copies = usize::try_from(free)
                    .map_or(max_member_count, |free| free.min(max_member_count));
                std::iter::repeat_n(slot.clone(), copies)
            })
            .collect();
        clusters.sort_by_key(|c| (!c.prioritized(), c.queued_at, c.id));
        slots.sort_by(|a: &crate::cluster::Slot, b| (&a.worker, a.kind).cmp(&(&b.worker, b.kind)));
        let scores = crate::jobs::score_waiting_cluster_member_jobs_for_connected_workers(
            &clusters,
            self.pool.all_workers().into_iter().map(|worker| {
                let local_store = self.pool.worker_local_store_bloom_filter(&worker.id);
                (worker.id, local_store)
            }),
        );
        crate::cluster::ClusterSnapshot {
            clusters,
            slots,
            scores,
            connected,
            reservation: self.reservation.clone(),
        }
    }

    fn worker_has_no_evaluation(&self, worker: &str) -> bool {
        self.pool.assigned_job_count(worker, &JobKind::Flake) == 0
    }

    fn connected_slots(&self) -> Vec<crate::cluster::Slot> {
        use crate::cluster::{Slot, SlotKind};

        let mut slots = Vec::new();
        for worker in self.pool.all_workers().into_iter().filter(|w| !w.draining) {
            let (authorized, Some(caps)) = self.auth_and_caps(&worker.id) else {
                continue;
            };
            for kind in [SlotKind::Eval, SlotKind::Build, SlotKind::Exec] {
                if caps.takes_jobs_of(&kind.job_kind()) {
                    slots.push(Slot {
                        worker: worker.id.clone(),
                        kind,
                        zone: caps.zone.clone(),
                        caps: caps.clone(),
                        authorized: authorized.clone(),
                    });
                }
            }
        }
        slots.sort_by(|a, b| (&a.worker, a.kind).cmp(&(&b.worker, b.kind)));

        slots
    }
}

pub struct CoreActor;

impl Actor for CoreActor {
    type Msg = SchedulerMsg;
    type State = SchedulerCore;
    type Arguments = CoreArgs;

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        myself.send_after(ASSIGN_PENDING_WORK_INTERVAL, || {
            SchedulerMsg::AssignPendingWork
        });
        let tracker = JobTracker::new();
        Ok(SchedulerCore {
            pool: WorkerPool::with_job_policy(args.job_policy),
            tracker,
            policy: args.policy,
            reservation: None,
            latest_instance_snapshot: Arc::default(),
            fill_pending: false,
            next_fill_workers: NextFillWorkers::default(),
            self_actor_ref: Some(myself.clone()),
            transfers: AssignedJobTransfers::default(),
            minute_stats: args.minute_stats,
            assignment_senders: HashMap::new(),
            sent_early_input_downloads: HashMap::new(),
            last_sent_ready_counts_by_worker: HashMap::new(),
            last_sent_work_totals_by_proxy: HashMap::new(),
            other_instance_states: Vec::new(),
            input_waits: args.input_waits,
            uncommitted_assignments: UncommittedJobAssignments::default(),
            server_draining: args.server_draining,
        })
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        core: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let stats = core.minute_stats;
        let is_assign_pending_work_timer = matches!(msg, SchedulerMsg::AssignPendingWork);
        let result = handle_message(core, msg, stats).await;
        if is_assign_pending_work_timer {
            myself.send_after(ASSIGN_PENDING_WORK_INTERVAL, || {
                SchedulerMsg::AssignPendingWork
            });
        }
        result
    }
}

async fn handle_message(
    core: &mut SchedulerCore,
    msg: SchedulerMsg,
    stats: &MinuteStats,
) -> Result<(), ActorProcessingErr> {
    let kind = msg.variant_name();
    let started = Instant::now();
    let result = CoreActor::apply_message(core, msg).await;
    stats.record(
        metric::SCHEDULER_MESSAGE_MS,
        kind,
        started.elapsed().as_secs_f64() * 1000.0,
    );
    result
}

impl CoreActor {
    async fn apply_message(
        core: &mut SchedulerCore,
        msg: SchedulerMsg,
    ) -> Result<(), ActorProcessingErr> {
        match msg {
            SchedulerMsg::Register(reg, reply) => {
                if reg.is_new_worker_connection && core.pool.is_connected(&reg.worker) {
                    warn!(worker = %reg.worker, "Rejected second connection for an already registered worker");
                    let _ = reply.send(None);
                    return Ok(());
                }
                core.forget_early_input_downloads(&reg.worker);
                core.assignment_senders
                    .insert(reg.worker.clone(), reg.assignment_sender);
                if !reg.is_new_worker_connection {
                    core.send_assignment(&reg.worker, AssignmentMessage::CancelEarlyInputDownloads);
                }
                core.request_one_worker_fill(&reg.worker);
                core.transfers.remove_worker_transfers(&reg.worker);
                let last_seen = core.pool.register(
                    reg.worker.clone(),
                    reg.capabilities,
                    reg.project_access,
                    reg.session,
                );
                let revoked = core.restore(&reg.worker, reg.active);
                core.pool.set_reclaims_jobs(&reg.worker, reg.reclaims_jobs);
                core.pool
                    .set_worker_protocol_version(&reg.worker, reg.protocol_version);
                core.last_sent_work_totals_by_proxy.remove(&reg.worker);
                if reg.manages_workers {
                    core.last_sent_work_totals_by_proxy.insert(
                        reg.worker.clone(),
                        ProxyWorkTotalsLastCalculationAndSend::new_waiting_for_worker_states(),
                    );
                }
                core.pool.set_worker_session_facts(
                    &reg.worker,
                    reg.proxy_worker_id,
                    reg.manages_workers,
                );
                let unreclaimed = if reg.reclaims_jobs {
                    core.tracker.extend_reclaim_deadlines_for_worker(
                        &reg.worker,
                        reg.held_jobs_wait_deadline,
                    );
                    Vec::new()
                } else {
                    core.tracker.take_unlisted(&reg.worker, &HashSet::new())
                };
                info!(worker = %reg.worker, "worker registered");
                let _ = reply.send(Some(Registered {
                    last_seen,
                    unreclaimed,
                    revoked,
                }));
            }
            SchedulerMsg::Unregister {
                worker,
                grace,
                held_attempts,
                reply,
            } => {
                let _ = reply.send(core.unregister(&worker, grace, &held_attempts));
            }
            SchedulerMsg::Reclaim {
                worker,
                listed,
                reply,
            } => {
                let mut taken = core.tracker.take_reclaimable(&worker, &listed);
                taken.revoked = core.restore(&worker, taken.reattached.clone());
                taken
                    .reattached
                    .retain(|job| !taken.revoked.contains_job(&job.job_id));
                let _ = reply.send(taken);
            }
            SchedulerMsg::RestoreReclaimed {
                worker,
                reattached,
                hold_again,
                reply,
            } => {
                core.tracker.hold_again(hold_again);
                let (refused, restored): (Vec<_>, Vec<_>) = reattached
                    .into_iter()
                    .partition(|job| core.tracker.contains_job(&job.job_id));
                let revoked = core.restore(&worker, restored);
                let _ = reply.send(RefusedAndRevokedReattachedJobs { refused, revoked });
            }
            SchedulerMsg::TakeUnlisted {
                worker,
                listed,
                reply,
            } => {
                let _ = reply.send(core.tracker.take_unlisted(&worker, &listed));
            }
            SchedulerMsg::ActiveDispatchIdsForEndedWorker { worker, reply } => {
                let _ = reply.send(core.tracker.dispatches_with_reported_end(&worker));
            }
            SchedulerMsg::ReturnUnsentAssignments {
                worker,
                assignments,
                reply,
            } => {
                let unsent = core.tracker.take_listed(&worker, &assignments);
                core.return_unreclaimed(&unsent);
                let _ = reply.send(());
            }
            SchedulerMsg::TakeUnreclaimed { now, reply } => {
                let _ = reply.send(core.tracker.take_unreclaimed(now));
            }
            SchedulerMsg::PutBackInReclaimHold { held, reply } => {
                core.tracker.hold_again(held);
                let _ = reply.send(());
            }
            SchedulerMsg::ReturnUnreclaimed { unreclaimed, reply } => {
                core.return_unreclaimed(&unreclaimed);
                let _ = reply.send(());
            }
            SchedulerMsg::IsConnected { worker, reply } => {
                let _ = reply.send(core.pool.is_connected(&worker));
            }
            SchedulerMsg::WorkerPort { worker, reply } => {
                let _ = reply.send(core.pool.session_port(&worker));
            }
            SchedulerMsg::AuthorizedFor {
                worker,
                project,
                reply,
            } => {
                let ok = core
                    .pool
                    .project_access_for_worker_id(&worker)
                    .is_some_and(|access| access.contains(&project));
                let _ = reply.send(ok);
            }
            SchedulerMsg::ReplaceWorkerAuthorization {
                worker,
                project_access,
                capabilities,
                reply,
            } => {
                let revoked =
                    core.replace_worker_authorization(&worker, project_access, capabilities);
                let _ = reply.send(revoked);
            }
            SchedulerMsg::Reauth { worker } => core.pool.request_reauth(&worker),
            SchedulerMsg::UpdateCapabilities {
                worker,
                caps,
                reply,
            } => {
                core.update_capabilities(&worker, caps);
                core.request_one_worker_fill(&worker);
                let _ = reply.send(());
            }
            SchedulerMsg::UpdateWorkerLocalStoreBloomFilter {
                worker,
                filter,
                reply,
            } => {
                core.pool
                    .replace_worker_local_store_bloom_filter(&worker, filter);
                core.request_one_worker_fill(&worker);
                let _ = reply.send(());
            }
            SchedulerMsg::MissingInputClosureRows {
                worker,
                probe_words,
                reply,
            } => {
                let store = core.pool.worker_local_store_bloom_filter(&worker);
                let sent = core.pool.worker_sent_drv_filter(&worker);
                let missing = probe_words
                    .into_iter()
                    .filter(|words| {
                        !store.is_some_and(|filter| filter.probably_contains_probe_words(*words))
                            && !sent
                                .is_some_and(|filter| filter.probably_contains_probe_words(*words))
                    })
                    .collect();
                let _ = reply.send(missing);
            }
            SchedulerMsg::MissingDrvFiles {
                worker,
                derivations,
                reply,
            } => {
                let store = core.pool.worker_local_store_bloom_filter(&worker);
                let sent = core.pool.worker_sent_drv_filter(&worker);
                let lacking = derivations
                    .into_iter()
                    .filter_map(|(derivation, probe_words)| {
                        let lacks = probe_words.is_none_or(|words| {
                            !store.is_some_and(|filter| filter.probably_contains_probe_words(words))
                                && !sent.is_some_and(|filter| {
                                    filter.probably_contains_probe_words(words)
                                })
                        });
                        lacks.then_some(derivation)
                    })
                    .collect();
                let _ = reply.send(lacking);
            }
            SchedulerMsg::UpdateMetrics {
                worker,
                metrics,
                reply,
            } => {
                core.pool
                    .observe_build_ram(&worker, metrics.build_peak_ram_mb);
                let now = Instant::now();
                core.pool.update_running_build_usage(
                    &worker,
                    metrics.running_build_cpu_ram_samples,
                    now,
                );
                core.pool.update_metrics(
                    &worker,
                    metrics.cpu_usage_pct,
                    metrics.ram_free_mb,
                    metrics.disk_speed_mbps,
                    metrics.upload_speed_mbps,
                    metrics.download_speed_mbps,
                );
                core.pool.update_disk_space(&worker, metrics.disk_space);
                if core
                    .pool
                    .running_build_phase_timelines(&worker, now)
                    .iter()
                    .any(|timeline| !timeline.usage_phases.is_empty())
                {
                    core.request_one_worker_fill(&worker);
                }
                if metrics.exec.is_some() {
                    core.pool.update_exec_inventory(&worker, metrics.exec);
                }
                let _ = reply.send(());
            }
            SchedulerMsg::CancelDraining { worker, reply } => {
                let _ = reply.send(core.cancel_worker_drain(&worker));
            }
            SchedulerMsg::MarkDraining {
                worker,
                admin_stop_requested,
                reply,
            } => {
                if admin_stop_requested {
                    core.pool.mark_draining_by_admin(&worker);
                } else {
                    core.pool.mark_draining(&worker);
                }
                core.tracker.forget_waiting_build(&worker);
                let _ = reply.send(());
            }
            SchedulerMsg::SetVmKinds {
                proxy_worker_id,
                kinds,
                reply,
            } => {
                core.pool.set_vm_kinds(&proxy_worker_id, kinds);
                let proxies = core.all_proxies_with_vm_kinds();
                core.tracker.replace_worker_vm_kinds(proxies);
                let _ = reply.send(());
            }
            SchedulerMsg::GetConnectedWorkers { reply } => {
                let _ = reply.send(core.pool.connected_worker_connections());
            }
            SchedulerMsg::GetWorkersToCheck { reply } => {
                let workers = core
                    .pool
                    .connected_added_worker_ids()
                    .chain(core.tracker.reclaim_worker_ids())
                    .map(str::to_owned)
                    .collect();
                let _ = reply.send(workers);
            }
            SchedulerMsg::EnterStage {
                worker,
                job_id,
                stage,
                held_drv_probe_words,
            } => {
                if !matches!(stage, BuildStage::Prefetch) {
                    core.pool.add_drv_probe_words_to_worker_sent_drv_filter(
                        &worker,
                        held_drv_probe_words,
                    );
                }
                core.enter_stage(&worker, &job_id, stage);
            }
            SchedulerMsg::BuildEndedBeforeCommit {
                worker,
                job_id,
                assignment_id,
                succeeded,
                reply,
            } => {
                let waits_for_commit = !core.tracker.contains_job(&job_id)
                    && core
                        .uncommitted_assignments
                        .early_assignment_for_job(&job_id)
                        .is_some_and(|waiting| {
                            waiting.worker == worker && waiting.assignment_id == assignment_id
                        });
                if waits_for_commit && succeeded {
                    core.enter_stage(&worker, &job_id, BuildStage::Upload);
                } else if waits_for_commit {
                    core.pool.release_job_resources(&worker, &job_id);
                    core.request_one_worker_fill(&worker);
                }
                let output = (waits_for_commit && succeeded)
                    .then(|| core.uncommitted_build_output(&worker, &job_id))
                    .flatten();
                let _ = reply.send((waits_for_commit, output));
            }
            SchedulerMsg::Enqueue { job_id, job, reply } => {
                core.tracker.add_pending(job_id, job);
                core.request_worker_fill();
                let _ = reply.send(());
            }
            SchedulerMsg::EnqueueMany {
                entries,
                withdraw_job_ids,
                reply,
            } => {
                core.enqueue_jobs(entries, withdraw_job_ids);
                let _ = reply.send(());
            }
            SchedulerMsg::ClusterSnapshot { reply } => {
                let _ = reply.send(core.cluster_snapshot(Instant::now()));
            }
            SchedulerMsg::TakePlacement {
                placement,
                attempt,
                instance,
                reply,
            } => {
                let taken = core.take_placement(&placement, attempt, &instance);
                if taken.is_some()
                    && core
                        .reservation
                        .as_ref()
                        .is_some_and(|r| r.cluster() == placement.cluster)
                {
                    core.reservation = None;
                }
                let _ = reply.send(taken);
            }
            SchedulerMsg::RestoreCluster {
                cluster,
                seats,
                reply,
            } => {
                core.restore_placement(cluster, &seats);
                let _ = reply.send(());
            }
            SchedulerMsg::DropWaiting { cluster, reply } => {
                let _ = reply.send(core.tracker.drop_cluster(cluster));
            }
            SchedulerMsg::DropWaitingMembers {
                cluster,
                members,
                reply,
            } => {
                let _ = reply.send(core.tracker.drop_cluster_members(cluster, &members));
            }
            SchedulerMsg::IsAborting { job_id, reply } => {
                let _ = reply.send(core.tracker.is_aborting(&job_id));
            }
            SchedulerMsg::ReturnMember {
                worker,
                key,
                assignment_id,
                job,
                attempt,
                reply,
            } => {
                core.tracker
                    .activate_members(attempt, vec![(worker, key, assignment_id, job)]);
                let _ = reply.send(());
            }
            SchedulerMsg::Reserve { reservation, reply } => {
                let free = core
                    .reservation
                    .as_ref()
                    .is_none_or(|held| held.cluster() == reservation.cluster())
                    && core.every_seated_worker_can_run_its_assigned_member(&reservation.placement);
                if free {
                    info!(cluster = %reservation.cluster(), "cluster reserved its seats");
                    core.reservation = Some(reservation);
                }
                let _ = reply.send(free);
            }
            SchedulerMsg::ReleaseReservation { cluster } => {
                core.release_cluster_reservation_if(|_, held| held.cluster() == cluster);
            }
            SchedulerMsg::Reservation { reply } => {
                let _ = reply.send(core.reservation.clone());
            }
            SchedulerMsg::DropCluster { seats, reply } => {
                for (worker, key) in &seats {
                    core.tracker.remove_active(key);
                    core.release_job(worker, key);
                }
                let _ = reply.send(());
            }
            SchedulerMsg::SignalWorkers { signals, reply } => {
                for (worker, signal) in signals {
                    core.pool.signal(&worker, signal);
                }
                let _ = reply.send(());
            }
            SchedulerMsg::ClaimInputFetch {
                worker,
                fetch_id,
                signal,
                reply,
            } => {
                let claimed = if core.worker_supports_v75(&worker) {
                    core.pool.has_capacity(&worker, &JobKind::Build)
                } else {
                    core.pool.has_free_build_slot(&worker)
                };
                if claimed {
                    let key = crate::input_waits::input_fetch_key(&fetch_id);
                    core.pool.assign_input_fetch_job(&worker, &key);
                    core.pool.set_job_expected_work(
                        &worker,
                        &key,
                        expected_fetch_work().rounded_up(),
                    );
                    core.pool.signal(&worker, signal);
                }
                let _ = reply.send(claimed);
            }
            SchedulerMsg::ReleaseInputFetch {
                worker,
                fetch_id,
                reply,
            } => {
                core.release_job(&worker, &crate::input_waits::input_fetch_key(&fetch_id));
                let _ = reply.send(());
            }
            SchedulerMsg::Rejected {
                worker,
                job_id,
                job_limit_exceeded,
                reply,
            } => {
                core.return_rejected_job_to_pending(&worker, &job_id, job_limit_exceeded);
                let _ = reply.send(());
            }
            SchedulerMsg::RecordFailedWorker { worker, job_id } => {
                core.tracker
                    .record_rejection(&worker, &job_id, Instant::now());
            }
            SchedulerMsg::ReturnUnclaimedAssignment {
                worker,
                job_id,
                reason,
                reply,
            } => {
                let exec_attempt = core.tracker.active_exec_attempt(&worker, &job_id);
                let job_kind = core.tracker.active_job(&job_id).map(PendingJob::job_kind);
                core.discard_waiting_assignment(&worker, &job_id);
                core.release_job_without_fill(&worker, &job_id);
                if core.tracker.is_active_job_on_worker(&worker, &job_id) {
                    if !core.worker_supports_v75(&worker)
                        && let Some(kind) = job_kind
                    {
                        core.pool
                            .record_old_worker_request(&worker, kind, Instant::now());
                    }
                    match reason {
                        UnclaimedReason::ClaimLost => {
                            core.tracker.remove_active(&job_id);
                            info!(%worker, %job_id, "claim lost; dropped from the tracker");
                        }
                        UnclaimedReason::ClaimFailed => {
                            if core.tracker.release_to_pending(&job_id) {
                                info!(%worker, %job_id, "claim failed; job back in pending until the next re-offer");
                            } else {
                                info!(%worker, %job_id, "claim failed; exec or cluster job dropped from the tracker");
                            }
                        }
                    }
                }
                if reason == UnclaimedReason::ClaimLost {
                    core.request_worker_fill();
                }
                let _ = reply.send(exec_attempt);
            }
            SchedulerMsg::Release {
                worker,
                job_id,
                reply,
            } => {
                let worker_idle = core.release_job(&worker, &job_id);
                let job = core
                    .tracker
                    .is_active_job_on_worker(&worker, &job_id)
                    .then(|| core.tracker.remove_active(&job_id))
                    .flatten()
                    .or_else(|| core.tracker.take_finished_job(&worker, &job_id));
                core.rebuild_worker_list();
                let max_memory_mb = job
                    .as_ref()
                    .and_then(|job| core.tracker.best_retry_memory_offer(job));
                let _ = reply.send(Released {
                    job,
                    worker_idle,
                    max_memory_mb,
                });
            }
            SchedulerMsg::JobFinished {
                worker,
                job_id,
                assignment_id,
                job_succeeded,
            } => core.worker_finished_job(&worker, &job_id, assignment_id, job_succeeded),
            SchedulerMsg::ResetJobForReportResend {
                worker,
                job_id,
                disconnect_job_hold_duration,
            } => {
                if core
                    .tracker
                    .clear_end_reported_and_lost_report_failure(&worker, &job_id)
                    && !core.pool.is_connected(&worker)
                    && !core.tracker.is_aborting(&job_id)
                {
                    let deadline = Instant::now() + disconnect_job_hold_duration;
                    core.tracker
                        .hold_active_job_for_reclaim(job_id, deadline, None);
                }
            }
            SchedulerMsg::AbortJob {
                worker,
                job_id,
                reason,
                reply,
            } => {
                if core
                    .uncommitted_assignments
                    .early_assignment_for_job(&job_id)
                    .is_some_and(|waiting| waiting.worker == worker)
                {
                    core.abort_waiting_assignment(&job_id, &reason);
                    let _ = reply.send(true);
                } else {
                    let sent = core.pool.send_abort(&worker, job_id.clone(), reason);
                    if sent {
                        core.tracker.mark_aborting(&job_id, Instant::now());
                    }
                    let _ = reply.send(sent);
                }
            }
            SchedulerMsg::ReapOverdueAborts { grace, reply } => {
                let _ = reply.send(core.reap_overdue_aborts(Instant::now(), grace));
            }
            SchedulerMsg::AbortEvaluation {
                evaluation_id,
                aborted_shared_builds,
                reply,
            } => {
                let mut aborted_worker_jobs = core.abort_waiting_assignments(
                    aborted_shared_builds
                        .iter()
                        .copied()
                        .map(crate::jobs::build_job_key),
                );
                let aborted = crate::jobs::AbortedJobs {
                    evaluation: evaluation_id,
                    shared_builds: aborted_shared_builds.into_iter().collect(),
                };
                aborted_worker_jobs.extend(core.abort_running(|_, job| {
                    aborted.contains(job)
                        && !matches!(job, PendingJob::Exec(exec) if exec.spec.nodes <= 1)
                }));
                let canceled = CanceledJobs {
                    aborted_worker_jobs,
                    removed_member_dispatches: core.tracker.remove_disconnected_worker_nodes(
                        |_, job| job.is_some_and(|job| aborted.contains(job)),
                    ),
                };
                core.tracker.remove_waiting_jobs(&aborted);
                let _ = reply.send(canceled);
            }
            SchedulerMsg::Prioritize {
                evaluation,
                shared_builds,
                reply,
            } => {
                core.tracker
                    .prioritize(evaluation, &shared_builds.into_iter().collect());
                let _ = reply.send(());
            }
            SchedulerMsg::CancelJobs { job_ids, reply } => {
                let mut job_ids: HashSet<String> = job_ids.into_iter().collect();
                let mut aborted_worker_jobs =
                    core.abort_waiting_assignments(job_ids.iter().cloned());
                aborted_worker_jobs
                    .extend(core.abort_running(|job_id, _| job_ids.contains(job_id)));
                let canceled = CanceledJobs {
                    aborted_worker_jobs,
                    removed_member_dispatches: core
                        .tracker
                        .remove_disconnected_worker_nodes(|job_id, _| job_ids.contains(job_id)),
                };
                for (_, job_id) in &canceled.aborted_worker_jobs {
                    job_ids.remove(job_id);
                }
                for id in &job_ids {
                    core.tracker.remove_job(id);
                }
                let _ = reply.send(canceled);
            }
            SchedulerMsg::GetJobById { job_id, reply } => {
                let _ = reply.send(core.tracker.running_or_reclaim_job(&job_id).cloned());
            }
            SchedulerMsg::GetJobHolder {
                worker,
                job_id,
                reply,
            } => {
                let _ = reply.send(core.tracker.job_holder(&worker, &job_id));
            }
            SchedulerMsg::MarkEvaluationJobReportBatchLost {
                job_id,
                evaluation_id,
                message,
                reply,
            } => {
                let marked = core
                    .tracker
                    .store_lost_report_batch_failure_message_for_evaluation_job(
                        &job_id,
                        evaluation_id,
                        message,
                    );
                let _ = reply.send(marked);
            }
            SchedulerMsg::ActiveExecAttempt {
                worker,
                job_id,
                reply,
            } => {
                let _ = reply.send(core.tracker.active_exec_attempt(&worker, &job_id));
            }
            SchedulerMsg::ActiveBuildDispatch {
                worker,
                job_id,
                reply,
            } => {
                let dispatch = core
                    .tracker
                    .active_build_dispatch(&worker, &job_id)
                    .map(|(assignment_id, build)| (assignment_id, build.clone()));
                let _ = reply.send(dispatch);
            }
            SchedulerMsg::LimitReportedBuildMetricsToWorkerAdvertisedRamAndCoreCount {
                worker,
                job_id,
                metrics,
                reply,
            } => {
                let _ = reply.send(
                    core.pool
                        .clamp_reported_build_metrics_to_advertised_worker_capabilities(
                            &worker, &job_id, metrics,
                        ),
                );
            }
            SchedulerMsg::AcceptFirstActiveBuildOutputReport {
                worker,
                job_id,
                reply,
            } => {
                let accepted = core
                    .tracker
                    .accept_build_output_report_for_worker_job(&worker, &job_id);
                let accepted = accepted.map(|(dispatched_job, build)| {
                    core.add_build_store_paths_to_worker_bloom_filter(
                        &worker,
                        &PendingJob::Compute(build.clone()),
                    );
                    core.enter_stage(&worker, &job_id, BuildStage::Upload);
                    AcceptedBuildOutput {
                        dispatched_job,
                        build,
                        worker_builds: core.uncommitted_snapshot_for_worker(&worker),
                    }
                });
                let _ = reply.send(accepted);
            }
            SchedulerMsg::UndoBuildOutputReportAcceptanceAfterBuildGraphRecordFailure {
                worker,
                job_id,
                assignment_id,
            } => {
                core.tracker.clear_build_output_accepted_for_worker_job(
                    &worker,
                    &job_id,
                    assignment_id,
                );
            }
            SchedulerMsg::OwnsDispatch {
                worker,
                job_id,
                assignment_id,
                reply,
            } => {
                let _ = reply.send(core.tracker.owns_dispatch(&worker, &job_id, assignment_id));
            }
            SchedulerMsg::CanSendAssignments {
                worker,
                assignments,
                reply,
            } => {
                let can_send = assignments
                    .iter()
                    .map(|(job_id, id)| core.tracker.can_send_assignment(&worker, job_id, *id))
                    .collect();
                let _ = reply.send(can_send);
            }
            SchedulerMsg::PendingJob { job_id, reply } => {
                let _ = reply.send(core.tracker.pending_job(&job_id).cloned());
            }
            SchedulerMsg::Untracked { job_ids, reply } => {
                let unknown = job_ids
                    .into_iter()
                    .filter(|id| !core.tracker.contains_job(id))
                    .collect();
                let _ = reply.send(unknown);
            }
            SchedulerMsg::BuildsWithPendingInputs { reply } => {
                let _ = reply.send(core.builds_with_pending_inputs());
            }
            SchedulerMsg::LocalWorkerStatus {
                min_build_age,
                reply,
            } => {
                let _ = reply.send(core.local_worker_status(min_build_age));
            }
            SchedulerMsg::SyncWaitingDownloads { status } => core.sync_waiting_downloads(&status),
            SchedulerMsg::RequestEarlyDownloads { downloads } => {
                core.request_early_downloads(downloads);
            }
            SchedulerMsg::DropEarlyDownload {
                worker,
                download_id,
            } => core
                .sent_early_input_downloads
                .retain(|_, sent| sent.worker != worker || sent.download_id != download_id),
            SchedulerMsg::AddPresentStorePaths {
                worker,
                probe_words,
            } => {
                core.pool
                    .add_store_path_probe_words_to_worker_local_store_bloom_filter(
                        &worker,
                        probe_words,
                    );
            }
            SchedulerMsg::PendingSharedBuilds { reply } => {
                let _ = reply.send(core.tracker.pending_shared_builds());
            }
            SchedulerMsg::EstimatesToRefresh { changes, reply } => {
                let _ = reply.send(core.tracker.estimates_to_refresh(&changes));
            }
            SchedulerMsg::LearnEstimates { estimates } => {
                core.tracker.learn_estimates(estimates);
            }
            SchedulerMsg::LiftImports {
                checked,
                lifted,
                reply,
            } => {
                core.tracker.lift_imports(&checked, &lifted);
                let _ = reply.send(());
            }
            SchedulerMsg::PrunePendingBuilds { stale, reply } => {
                let _ = reply.send(core.tracker.prune_pending_builds(stale));
            }
            SchedulerMsg::RemoveMatchingPendingJobs {
                kind,
                matches,
                reply,
            } => {
                let _ = reply.send(core.tracker.remove_matching_pending_jobs(&kind, matches));
            }
            SchedulerMsg::RetainSbomOutputsJobsForActiveEvaluations { active, reply } => {
                let _ = reply.send(
                    core.tracker
                        .retain_sbom_outputs_jobs_for_active_evaluations(&active),
                );
            }
            SchedulerMsg::RemovePendingBuildsForDerivations { derivations, reply } => {
                let _ = reply.send(
                    core.tracker
                        .remove_pending_builds_for_derivations(&derivations),
                );
            }
            SchedulerMsg::RerankPendingBuilds { update, reply } => {
                core.tracker.rerank_pending_builds(update);
                let _ = reply.send(());
            }
            SchedulerMsg::HasIdleEvalOnlyWorker {
                fetch_needs_secrets,
                reply,
            } => {
                let _ = reply.send(core.pool.has_idle_eval_only_worker(fetch_needs_secrets));
            }
            SchedulerMsg::Workers { reply } => {
                let _ = reply.send(core.pool.all_workers());
            }
            SchedulerMsg::WorkerCaps { worker, reply } => {
                let _ = reply.send(core.pool.gradient_caps_for(&worker));
            }
            SchedulerMsg::StaleWorkers {
                now_ms,
                timeout_ms,
                reply,
            } => {
                let _ = reply.send(core.pool.stale_worker_ids(now_ms, timeout_ms));
            }
            SchedulerMsg::Counts { reply } => {
                let (workers, idle_workers) = core.pool.worker_counts();
                let (active_builds, pending_builds) = core.tracker.instance_counts();
                let _ = reply.send(Counts {
                    workers: workers as usize,
                    idle_workers: idle_workers as usize,
                    pending: core.tracker.pending_count(),
                    active: core.tracker.active_count(),
                    pending_builds,
                    active_builds,
                    cpu_core_score_mean: core.pool.mean_cpu_core_score(),
                    storage_backlog: core.tracker.latest_storage_backlog(),
                });
            }
            SchedulerMsg::PendingSnapshot { reply } => {
                let _ = reply.send(core.tracker.pending_snapshot());
            }
            SchedulerMsg::BoardActiveJobs { reply } => {
                let _ = reply.send(core.tracker.board_active_jobs());
            }
            SchedulerMsg::GetRunningJobsPerWorker { reply } => {
                let running_jobs = core
                    .pool
                    .connected_workers()
                    .map(|(id, worker)| (id.to_owned(), running_jobs_with_expected_work(worker)))
                    .collect();
                let _ = reply.send(running_jobs);
            }
            SchedulerMsg::SetOtherInstanceStates { states } => {
                core.tracker.replace_other_server_workers(
                    states
                        .iter()
                        .map(|state| &state.worker)
                        .filter(|worker| !worker.draining && !worker.manages_workers)
                        .map(|worker| {
                            let caps = WorkerCaps {
                                metrics: Some(WorkerMetricsView {
                                    ram_total_mb: worker.ram_total_mb,
                                    ram_without_jobs_mb: worker.ram_without_jobs_mb,
                                    ram_without_jobs_mb_with_only_builds: worker
                                        .ram_without_jobs_mb_with_only_builds,
                                    ..WorkerMetricsView::default()
                                }),
                                ..caps_of(worker)
                            };
                            (worker.id.clone(), worker.project_access.clone(), caps)
                        })
                        .collect(),
                );
                core.set_remote_worker_states(states);
                for last in core.last_sent_work_totals_by_proxy.values_mut() {
                    last.clear_wait_for_worker_states();
                }
            }
            SchedulerMsg::AssignDuringUpload {
                reporting_worker,
                builds,
                input_job_ids_by_derivation,
                reported,
                reported_output_paths,
            } => core.assign_during_upload(
                &reporting_worker,
                reported,
                &reported_output_paths,
                builds,
                input_job_ids_by_derivation,
            ),
            SchedulerMsg::StartLoadedWaitingJobs { job_ids, reply } => {
                let _ = reply.send(core.start_loaded_waiting_jobs(job_ids));
            }
            SchedulerMsg::OutputsSavedBeforeInputs {
                worker,
                job_id,
                assignment_id,
                result,
            } => core.add_finished_early_build(&worker, &job_id, assignment_id, result),
            SchedulerMsg::BatchSaveDone {
                worker,
                results,
                reply,
            } => {
                let _ = reply.send(core.apply_batch_save_results(&worker, results));
            }
            SchedulerMsg::CancelInputAssignments { input } => {
                core.abort_waiting_assignments_for_input(input);
            }
            SchedulerMsg::AbortWaitingAssignment { job_id, reason } => {
                core.abort_waiting_assignment(&job_id, reason);
            }
            SchedulerMsg::ClearEarlyAssignment {
                worker,
                job_id,
                reply,
            } => {
                let _ = reply.send(
                    core.uncommitted_assignments
                        .remove_job_assignment_for_worker(&job_id, &worker)
                        .is_some(),
                );
            }
            #[cfg(test)]
            SchedulerMsg::JobWaitsForInputCommit {
                worker,
                job_id,
                reply,
            } => {
                let job = core.pool.assigned_job(&worker, &job_id);
                let _ = reply.send(job.map(|job| job.waiting_for_input));
            }
            #[cfg(test)]
            SchedulerMsg::ReserveAllCores { worker, reply } => {
                let cpu_count = core.pool.metrics_for(&worker).map_or(0, |m| m.cpu_count);
                core.pool.assign_job(
                    &worker,
                    "build:core-filler",
                    JobKind::Build,
                    0,
                    cpu_count * 1000,
                    None,
                );
                let _ = reply.send(());
            }
            #[cfg(test)]
            SchedulerMsg::GetReservedMillicores { worker, reply } => {
                let _ = reply.send(
                    core.pool
                        .metrics_for(&worker)
                        .map_or(0, |m| m.running_build_millicores),
                );
            }
            #[cfg(test)]
            SchedulerMsg::TrackedKeys { reply } => {
                let _ = reply.send(core.tracker.tracked_keys());
            }
            #[cfg(test)]
            SchedulerMsg::WorkerJobKindCount {
                worker,
                kind,
                reply,
            } => {
                let _ = reply.send(core.pool.assigned_job_count(&worker, &kind));
            }
            #[cfg(test)]
            SchedulerMsg::WorkerJobKindRemaining {
                worker,
                kind,
                reply,
            } => {
                let _ = reply.send(core.pool.remaining_capacity(&worker, &kind));
            }
            #[cfg(test)]
            SchedulerMsg::ActiveWorker { job_id, reply } => {
                let _ = reply.send(core.tracker.active_worker(&job_id));
            }
            #[cfg(test)]
            SchedulerMsg::WorkerHasStorePath {
                worker,
                store_path_hash,
                reply,
            } => {
                let held = core
                    .pool
                    .worker_local_store_bloom_filter(&worker)
                    .zip(gradient_wire::worker_store_path_bloom_filter::decode_store_path_hash_into_two_u64_words(&store_path_hash))
                    .is_some_and(|(filter, words)| filter.probably_contains_probe_words(words));
                let _ = reply.send(held);
            }
            #[cfg(test)]
            SchedulerMsg::ExpireRejectionHolds { reply } => {
                core.tracker.expire_all_rejection_holds();
                let _ = reply.send(());
            }
            #[cfg(test)]
            SchedulerMsg::WaitingCluster { cluster, reply } => {
                let _ = reply.send(core.tracker.waiting_cluster(cluster).cloned());
            }
            SchedulerMsg::GetPendingBuildsByRequiredMemory { reply } => {
                let _ = reply.send(core.tracker.pending_memory_need_by_build());
            }
            SchedulerMsg::RecentDecisions { reply } => {
                let _ = reply.send(core.tracker.recent_decisions());
            }
            SchedulerMsg::CandidateDetail { id, reply } => {
                let _ = reply.send(core.tracker.candidate_detail(id));
            }
            SchedulerMsg::BumpRescore { reply } => {
                core.tracker.bump_rescore_counts();
                let _ = reply.send(());
            }
            SchedulerMsg::ReOffer | SchedulerMsg::AssignPendingWork => core.request_worker_fill(),
            SchedulerMsg::AssignPendingJobs => {
                core.fill_requested_workers();
                core.sync_proxy_workloads(Instant::now()).await;
            }
            SchedulerMsg::UpdateInstanceContext(instance) => {
                core.set_instance_snapshot_recompute_cpu(&instance);
            }
            SchedulerMsg::UpdateJobLimit {
                worker,
                kind,
                limit,
            } => {
                core.pool.set_job_limit(&worker, &kind, limit);
                core.request_one_worker_fill(&worker);
            }
            SchedulerMsg::RequestJobFromOldWorker { worker, kind } => {
                if core
                    .pool
                    .record_old_worker_request(&worker, kind, Instant::now())
                {
                    core.request_one_worker_fill(&worker);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cases::count_of;
    use crate::test_jobs::{build_job, port};
    use gradient_graph::policy::{FailureOutcome, out_of_memory_outcome};
    use gradient_pool::estimate::{
        BuildEstimate, CoreCountReason, CoreEffect, LogCurve, core_steps,
    };
    use gradient_types::memory_kill_retries::{AttemptKilledForMemory, fewer_cores};
    use rand::{RngExt, SeedableRng};
    use std::num::NonZeroUsize;

    #[test]
    fn only_a_known_build_duration_gives_an_expected_end() {
        let before = Instant::now();
        assert_eq!(estimated_end_instant(None), None);
        let end = estimated_end_instant(Some(30.0)).expect("a known duration gives an end");
        assert!(end >= before + Duration::from_secs(30));
    }

    fn busy_one_slot_worker(
        core: &mut SchedulerCore,
        worker: &str,
        running_build_ends_at: Instant,
        cpu_usage_pct: f32,
    ) {
        core.pool.register(
            worker.into(),
            GradientCapabilities {
                build: true,
                ..GradientCapabilities::default()
            },
            ProjectAccess::AllProjects,
            port().0,
        );
        core.pool.update_capabilities(
            worker,
            gradient_pool::WorkerProfile {
                architectures: vec!["x86_64-linux".into()],
                max_concurrent_builds: 1,
                cpu_count: 8,
                ram_total_mb: 128_000,
                ..Default::default()
            },
        );
        set_all_job_limits(core, worker);
        core.pool
            .update_metrics(worker, cpu_usage_pct, 118_000, None, None, None);
        core.pool.assign_job(
            worker,
            "build:running",
            JobKind::Build,
            0,
            8_000,
            Some(running_build_ends_at),
        );
    }

    #[test]
    fn only_busy_workers_that_free_a_slot_soon_are_offered_a_wait() {
        let mut core = core_with_a_128_gb_worker();
        let now = Instant::now();
        busy_one_slot_worker(&mut core, "w2", now + Duration::from_secs(10), 0.0);
        busy_one_slot_worker(&mut core, "w3", now + Duration::from_secs(60), 0.0);
        let overdue = now.checked_sub(Duration::from_secs(5)).expect("uptime");
        busy_one_slot_worker(&mut core, "w4", overdue, 0.0);

        let busy = core.other_busy_build_workers_freeing_soon("w1", &JobKind::Build);
        let ids: Vec<&str> = busy.iter().map(|soon| soon.worker_id.as_str()).collect();
        assert_eq!(ids, ["w2"]);
        assert!(busy[0].time_until_free <= Duration::from_secs(10));
    }

    #[test]
    fn a_build_waits_for_a_busy_worker_whose_cores_are_full_until_its_build_ends() {
        let mut core = core_with_a_128_gb_worker();
        busy_one_slot_worker(
            &mut core,
            "w2",
            Instant::now() + Duration::from_secs(5),
            100.0,
        );
        let hashes = crate::test_jobs::store_path_hashes(50);
        core.pool.replace_worker_local_store_bloom_filter(
            "w2",
            WorkerStorePathBloomFilter::from_store_path_hash_parts(&hashes),
        );
        pending_build(&mut core, 1_000, |job| {
            job.shared_direct_input_store_paths_with_probe_words_and_nar_sizes = hashes
                .iter()
                .map(|hash| crate::missing_download_paths::StorePathNode::without_references(gradient_wire::worker_store_path_bloom_filter::decode_store_path_hash_into_two_u64_words(hash), 33_000_000))
                .collect::<Vec<_>>()
                .into();
        });

        assert_eq!(assigned_build(&mut core, "w1"), None);
    }

    #[test]
    fn a_better_worker_with_cores_for_two_builds_holds_back_only_two_builds() {
        let mut core = core_with_a_128_gb_worker();
        core.update_capabilities("w1", sixteen_core_profile());
        register_build_and_eval_worker(&mut core, "w2");
        core.update_capabilities("w2", sixteen_core_profile());
        set_all_job_limits(&mut core, "w2");
        core.pool
            .update_metrics("w2", 0.0, 118_000, None, None, None);
        core.pool
            .assign_job("w2", "build:running", JobKind::Build, 0, 10_000, None);
        core.pool.enter_stage(
            "w2",
            "build:running",
            gradient_wire::types::BuildStage::Build,
        );
        let hashes = crate::test_jobs::store_path_hashes(50);
        core.pool.replace_worker_local_store_bloom_filter(
            "w2",
            WorkerStorePathBloomFilter::from_store_path_hash_parts(&hashes),
        );
        for _ in 0..5 {
            pending_build(&mut core, 1_000, |job| {
                job.shared_direct_input_store_paths_with_probe_words_and_nar_sizes = hashes
                    .iter()
                    .map(|hash| crate::missing_download_paths::StorePathNode::without_references(gradient_wire::worker_store_path_bloom_filter::decode_store_path_hash_into_two_u64_words(hash), 33_000_000))
                    .collect::<Vec<_>>()
                    .into();
            });
        }

        let taken_by_w1 = core
            .assign_pending_jobs("w1", &fleet_averaging_three_cores())
            .into_iter()
            .filter(|a| matches!(a.pending, PendingJob::Compute(_)))
            .count();

        assert_eq!(taken_by_w1, 3);
    }

    #[test]
    fn a_build_waits_for_an_idle_worker_whose_cores_are_full_until_its_next_build_ends() {
        let mut core = core_with_a_128_gb_worker();
        let caps = GradientCapabilities {
            build: true,
            ..GradientCapabilities::default()
        };
        core.pool
            .register("w2".into(), caps, ProjectAccess::AllProjects, port().0);
        core.pool.update_capabilities(
            "w2",
            gradient_pool::WorkerProfile {
                architectures: vec!["x86_64-linux".into()],
                max_concurrent_builds: 32,
                cpu_count: 16,
                ram_total_mb: 128_000,
                ..Default::default()
            },
        );
        set_all_job_limits(&mut core, "w2");
        core.pool
            .update_metrics("w2", 0.0, 118_000, None, None, None);
        let now = Instant::now();
        for i in 0..8 {
            let ends_in = Duration::from_secs(if i == 0 { 5 } else { 600 });
            core.pool.assign_job(
                "w2",
                &format!("build:running-{i}"),
                JobKind::Build,
                0,
                2_000,
                Some(now + ends_in),
            );
        }
        let hashes = crate::test_jobs::store_path_hashes(50);
        core.pool.replace_worker_local_store_bloom_filter(
            "w2",
            WorkerStorePathBloomFilter::from_store_path_hash_parts(&hashes),
        );
        pending_build(&mut core, 1_000, |job| {
            job.estimate.avg_cores = Some(2.0);
            job.shared_direct_input_store_paths_with_probe_words_and_nar_sizes = hashes
                .iter()
                .map(|hash| crate::missing_download_paths::StorePathNode::without_references(gradient_wire::worker_store_path_bloom_filter::decode_store_path_hash_into_two_u64_words(hash), 33_000_000))
                .collect::<Vec<_>>()
                .into();
        });

        assert_eq!(assigned_build(&mut core, "w1"), None);
    }

    fn scheduler_with_reserved_millicores(reserved_millicores: u32) -> SchedulerCore {
        let mut core = core_with_a_128_gb_worker();
        core.pool.update_capabilities(
            "w1",
            gradient_pool::WorkerProfile {
                architectures: vec!["x86_64-linux".into()],
                max_concurrent_builds: 32,
                cpu_count: 16,
                ram_total_mb: 128_000,
                ..Default::default()
            },
        );
        run_builds_reserving_cpu_with_pending_build(&mut core, "w1", reserved_millicores);
        core
    }

    fn run_builds_reserving_cpu_with_pending_build(
        core: &mut SchedulerCore,
        worker: &str,
        reserved_millicores: u32,
    ) {
        for i in 0..10 {
            core.pool.assign_job(
                worker,
                &format!("build:{i}"),
                JobKind::Build,
                0,
                reserved_millicores / 10,
                None,
            );
        }
        pending_heavy_build(core, 1_000);
    }

    #[test]
    fn free_core_worker_counts_as_idle() {
        let idle_others = |core: &SchedulerCore| {
            core.other_idle_build_worker_ids("w2", &JobKind::Build, &InstanceContext::default())
        };

        assert_eq!(
            idle_others(&scheduler_with_reserved_millicores(15_000)),
            ["w1"]
        );
        assert!(idle_others(&scheduler_with_reserved_millicores(16_000)).is_empty());
    }

    fn register_build_and_eval_worker(core: &mut SchedulerCore, worker: &str) {
        let caps = GradientCapabilities {
            build: true,
            eval: true,
            ..GradientCapabilities::default()
        };
        core.pool
            .register(worker.into(), caps, ProjectAccess::AllProjects, port().0);
        core.pool
            .set_worker_protocol_version(worker, *gradient_wire::PROTO_VERSIONS.end());
        core.pool.update_capabilities(
            worker,
            gradient_pool::WorkerProfile {
                architectures: vec!["x86_64-linux".into()],
                max_concurrent_builds: 32,
                ram_total_mb: 128_000,
                ..Default::default()
            },
        );
    }

    fn add_ready_cluster(core: &mut SchedulerCore, members: u32) {
        let cluster = gradient_types::ids::ClusterJobId::now_v7();
        for _ in 0..members {
            let build = DerivationBuildId::now_v7();
            core.tracker.add_member(
                crate::cluster::book::book_tests::member_of(cluster, members),
                crate::jobs::build_job_key(build),
                PendingJob::Compute(build_job(
                    EvaluationId::now_v7(),
                    ProjectId::now_v7(),
                    build,
                )),
            );
        }
    }

    fn cluster_slots(core: &SchedulerCore) -> Vec<(String, crate::cluster::SlotKind)> {
        core.cluster_snapshot(Instant::now())
            .slots
            .into_iter()
            .map(|slot| (slot.worker, slot.kind))
            .collect()
    }

    #[test]
    fn the_cluster_snapshot_lists_every_free_slot_of_a_worker() {
        use crate::cluster::SlotKind;
        let mut core = core_with_a_128_gb_worker();
        core.pool.mark_draining("w1");
        register_build_and_eval_worker(&mut core, "w2");
        core.pool.set_job_limit("w2", &JobKind::Build, 4);
        core.pool.set_job_limit("w2", &JobKind::Flake, 2);
        core.pool
            .assign_job("w2", "build:running", JobKind::Build, 0, 0, None);
        add_ready_cluster(&mut core, 4);

        assert_eq!(
            cluster_slots(&core),
            [
                ("w2".into(), SlotKind::Eval),
                ("w2".into(), SlotKind::Eval),
                ("w2".into(), SlotKind::Build),
                ("w2".into(), SlotKind::Build),
                ("w2".into(), SlotKind::Build),
            ]
        );
    }

    #[test]
    fn a_worker_with_a_running_evaluation_offers_no_place_in_a_split_evaluation() {
        use crate::cluster::SlotKind;
        let mut core = core_with_a_128_gb_worker();
        core.pool.mark_draining("w1");
        register_build_and_eval_worker(&mut core, "w2");
        core.pool.set_job_limit("w2", &JobKind::Flake, 2);
        core.pool
            .assign_job("w2", "eval:running", JobKind::Flake, 0, 0, None);

        let slots = cluster_slots(&core);

        assert!(slots.iter().all(|(_, kind)| *kind != SlotKind::Eval));
        assert_eq!(core.pool.remaining_capacity("w2", &JobKind::Flake), 1);
    }

    #[test]
    fn a_split_evaluation_takes_no_worker_that_got_an_evaluation_after_the_planning() {
        let mut core = core_with_a_128_gb_worker();
        register_build_and_eval_worker(&mut core, "w1");
        core.pool.set_job_limit("w1", &JobKind::Flake, 2);
        let cluster = gradient_types::ids::ClusterJobId::now_v7();
        core.tracker.add_member(
            crate::cluster::book::book_tests::member_of(cluster, 1),
            "eval:split".into(),
            crate::jobs::test_eval_job(ProjectId::now_v7()),
        );
        let placement = crate::cluster::Placement {
            cluster,
            seats: vec![crate::cluster::Seat {
                member: 0,
                worker: "w1".into(),
            }],
        };
        core.pool
            .assign_job("w1", "eval:other", JobKind::Flake, 0, 0, None);
        let take = |core: &mut SchedulerCore| {
            core.take_placement(
                &placement,
                ClusterAttemptId::now_v7(),
                &InstanceContext::default(),
            )
            .is_some()
        };

        assert!(!take(&mut core));
        core.pool.release_job("w1", "eval:other");
        assert!(take(&mut core));
        assert_eq!(core.pool.remaining_capacity("w1", &JobKind::Flake), 0);
    }

    #[test]
    fn a_reattached_split_member_keeps_other_evaluations_away() {
        let places_after_reattach = |cluster| {
            let mut core = core_with_a_128_gb_worker();
            register_build_and_eval_worker(&mut core, "w1");
            core.pool.set_job_limit("w1", &JobKind::Flake, 2);
            let single = Reattached::single(
                "eval:a".into(),
                DispatchedJobId::now_v7(),
                crate::jobs::test_eval_job(ProjectId::now_v7()),
            );
            core.restore("w1", vec![Reattached { cluster, ..single }]);
            core.pool.remaining_capacity("w1", &JobKind::Flake)
        };

        assert_eq!(places_after_reattach(None), 1);
        assert_eq!(places_after_reattach(Some(ClusterAttemptId::now_v7())), 0);
    }

    #[test]
    fn a_huge_job_limit_lists_a_worker_at_most_once_per_waiting_cluster_member() {
        use crate::cluster::SlotKind;
        let mut core = core_with_a_128_gb_worker();
        core.pool.mark_draining("w1");
        register_build_and_eval_worker(&mut core, "w2");
        core.pool.set_job_limit("w2", &JobKind::Flake, u32::MAX);

        let eval_copies = |core: &SchedulerCore| {
            cluster_slots(core)
                .iter()
                .filter(|(_, kind)| *kind == SlotKind::Eval)
                .count()
        };

        assert_eq!(eval_copies(&core), 1);
        add_ready_cluster(&mut core, 3);
        assert_eq!(eval_copies(&core), 3);
    }

    #[test]
    fn a_placement_with_two_seats_on_one_worker_needs_two_free_slots() {
        let take_with_build_limit = |limit: u32| {
            let mut core = core_with_a_128_gb_worker();
            core.pool.set_job_limit("w1", &JobKind::Build, limit);
            let cluster = gradient_types::ids::ClusterJobId::now_v7();
            for _ in 0..2 {
                let shared_build = DerivationBuildId::now_v7();
                core.tracker.add_member(
                    crate::cluster::book::book_tests::member_of(cluster, 2),
                    crate::jobs::build_job_key(shared_build),
                    PendingJob::Compute(build_job(
                        EvaluationId::now_v7(),
                        ProjectId::now_v7(),
                        shared_build,
                    )),
                );
            }
            let placement = crate::cluster::Placement {
                cluster,
                seats: (0..2)
                    .map(|member| crate::cluster::Seat {
                        member,
                        worker: "w1".into(),
                    })
                    .collect(),
            };
            core.take_placement(
                &placement,
                ClusterAttemptId::now_v7(),
                &InstanceContext::default(),
            )
        };

        assert!(take_with_build_limit(1).is_none());
        assert!(take_with_build_limit(2).is_some());
    }

    #[test]
    fn another_worker_counts_as_idle_by_its_free_capacity() {
        let mut core = core_with_a_128_gb_worker();
        register_build_and_eval_worker(&mut core, "w2");
        let idle_others = |core: &SchedulerCore| {
            core.other_idle_build_worker_ids("w1", &JobKind::Build, &InstanceContext::default())
        };

        core.pool.set_job_limit("w2", &JobKind::Build, 1);
        assert_eq!(idle_others(&core), ["w2"]);

        core.pool.set_job_limit("w2", &JobKind::Build, 0);
        assert!(idle_others(&core).is_empty());
    }

    #[test]
    fn worker_takes_substitution_job_when_builds_reserve_all_cores() {
        let mut core = core_with_a_sixteen_core_network_worker();
        run_builds_reserving_cpu_with_pending_build(&mut core, "net", 16_000);
        let signalled = |core: &SchedulerCore| core.can_take_job("net", &JobKind::Build);
        assert!(!signalled(&core));

        let shared_build = DerivationBuildId::now_v7();
        let substitution_id = crate::jobs::build_job_key(shared_build);
        let substitution =
            crate::test_jobs::substitution_job(ProjectId::now_v7(), shared_build, Vec::new());
        core.tracker
            .add_pending(substitution_id.clone(), PendingJob::Compute(substitution));

        assert!(signalled(&core));
        assert_eq!(
            assigned_build_with(&mut core, "net", &InstanceContext::default()),
            Some(substitution_id)
        );
        assert_eq!(
            assigned_build_with(&mut core, "net", &InstanceContext::default()),
            None
        );
    }

    #[test]
    fn test_worker_at_capacity_skips_scoring() {
        let mut core = scheduler_with_reserved_millicores(16_000);

        assert_eq!(
            assigned_build_with(&mut core, "w1", &InstanceContext::default()),
            None
        );
        assert!(core.tracker.recent_decisions().is_empty());
    }

    #[test]
    fn released_job_signals_workers_with_free_cores() {
        let at_limit = scheduler_with_reserved_millicores(16_000);
        let below_limit = scheduler_with_reserved_millicores(15_000);

        assert!(!at_limit.can_take_job("w1", &JobKind::Build));
        assert!(below_limit.can_take_job("w1", &JobKind::Build));
    }

    #[test]
    fn an_assigned_substitution_holds_a_slot_but_is_no_parallel_build() {
        let mut core = core_with_a_128_gb_worker();
        let network = GradientCapabilities {
            build: true,
            network: true,
            ..GradientCapabilities::default()
        };
        core.pool
            .register("net".into(), network, ProjectAccess::AllProjects, port().0);
        core.pool.update_capabilities(
            "net",
            gradient_pool::WorkerProfile {
                max_concurrent_builds: 4,
                ..Default::default()
            },
        );
        set_all_job_limits(&mut core, "net");
        let shared_build = DerivationBuildId::now_v7();
        let job_id = crate::jobs::build_job_key(shared_build);
        let substitution =
            crate::test_jobs::substitution_job(ProjectId::now_v7(), shared_build, Vec::new());
        core.tracker
            .add_pending(job_id.clone(), PendingJob::Compute(substitution));

        assert_eq!(assigned_build(&mut core, "net"), Some(job_id));
        assert_eq!(core.pool.remaining_capacity("net", &JobKind::Build), 3);
        assert_eq!(
            core.pool
                .metrics_for("net")
                .map(|m| m.assigned_build_job_count),
            Some(0)
        );
    }

    fn core_with_a_sixteen_core_network_worker() -> SchedulerCore {
        let mut core = core_with_a_128_gb_worker();
        let network = GradientCapabilities {
            build: true,
            network: true,
            ..GradientCapabilities::default()
        };
        core.pool
            .register("net".into(), network, ProjectAccess::AllProjects, port().0);
        core.update_capabilities("net", sixteen_core_profile());
        set_all_job_limits(&mut core, "net");
        core
    }

    fn sixteen_core_profile() -> gradient_pool::WorkerProfile {
        gradient_pool::WorkerProfile {
            architectures: vec!["x86_64-linux".into()],
            max_concurrent_builds: 32,
            cpu_count: 16,
            ram_total_mb: 128_000,
            ..Default::default()
        }
    }

    fn fleet_averaging_three_cores() -> InstanceContext {
        let over_a_day = |mean| gradient_pool::score::Windowed {
            w24h: Some(mean),
            ..gradient_pool::score::Windowed::default()
        };
        InstanceContext {
            cpu_time_ms: over_a_day(90_000.0),
            build_time_ms: over_a_day(30_000.0),
            ..InstanceContext::default()
        }
    }

    fn parallel_builds_and_millicores(core: &SchedulerCore, worker: &str) -> Option<(u32, u32)> {
        core.pool
            .metrics_for(worker)
            .map(|m| (m.assigned_build_job_count, m.running_build_millicores))
    }

    #[test]
    fn a_download_holds_a_slot_but_is_no_parallel_build_and_reserves_no_cores() {
        let mut core = core_with_a_sixteen_core_network_worker();
        let download = pending_build(&mut core, 1_000, |job| {
            job.job.build.kind = gradient_wire::types::BuildSpecKind::Download;
            job.job.requirement.architecture = gradient_types::BUILTIN_ARCH.into();
            job.is_fixed_output = true;
        });

        assert_eq!(
            assigned_build_with(&mut core, "net", &fleet_averaging_three_cores()),
            Some(download)
        );
        core.update_capabilities("net", sixteen_core_profile());
        assert_eq!(core.pool.remaining_capacity("net", &JobKind::Build), 31);
        assert_eq!(parallel_builds_and_millicores(&core, "net"), Some((0, 0)));
    }

    #[test]
    fn a_build_whose_outputs_the_worker_holds_is_no_parallel_build_and_reserves_no_cores() {
        let mut core = core_with_a_sixteen_core_network_worker();
        let output_hash = "0123456789abcdfghijklmnpqrsvwxyz";
        core.pool.replace_worker_local_store_bloom_filter(
            "net",
            WorkerStorePathBloomFilter::from_store_path_hash_parts(&[output_hash]),
        );
        let present = pending_build(&mut core, 1_000, |job| {
            job.output_path_bloom_filter_probe_words_after_store_path_mapping =
                [gradient_wire::worker_store_path_bloom_filter::decode_store_path_hash_into_two_u64_words(output_hash)].into();
        });

        assert_eq!(
            assigned_build_with(&mut core, "net", &fleet_averaging_three_cores()),
            Some(present)
        );
        core.update_capabilities("net", sixteen_core_profile());
        assert_eq!(parallel_builds_and_millicores(&core, "net"), Some((0, 0)));
    }

    fn usage_phase_durations(core: &SchedulerCore, worker: &str) -> Vec<u64> {
        core.pool
            .running_build_phase_timelines(worker, Instant::now())
            .iter()
            .flat_map(|timeline| &timeline.usage_phases)
            .map(|phase| phase.duration_ms)
            .collect()
    }

    #[test]
    fn the_usage_phases_of_a_running_build_fill_its_build_time_on_the_chosen_cores() {
        let mut core = core_with_a_sixteen_core_network_worker();
        let phase = ResourceUsageSegment {
            duration_ms: 310_000,
            avg_millicores: 2_000,
            peak_ram_mb: 100,
        };
        let build = pending_build(&mut core, 1_000, |job| {
            job.estimate = gradient_pool::score::BuildEstimate {
                build_time: Some(gradient_pool::estimate::LogCurve {
                    at_reference: 80_000f64.ln(),
                    core_effect: gradient_pool::estimate::CoreEffect::Exponent(-1.0),
                    ..Default::default()
                }),
                attempts_killed_for_memory: vec![AttemptKilledForMemory {
                    cores: 12,
                    peak_ram_mb: None,
                    ram_available_mb: None,
                    ram_without_jobs_mb: None,
                    ram_total_mb: None,
                }],
                usage_phases: vec![phase, phase],
                ..job.estimate.clone()
            };
        });

        assert_eq!(assigned_build(&mut core, "net"), Some(build.clone()));
        assert_eq!(usage_phase_durations(&core, "net"), [80_000; 2]);

        let job = core.tracker.active_job(&build).cloned().unwrap();
        let ram_need = job.ram_need_with(None, false);
        core.pool.release_job("net", &build);
        core.occupy("net", &build, &job, ram_need, false, None);
        assert_eq!(usage_phase_durations(&core, "net"), [40_000; 2]);
    }

    fn pending_heavy_build(core: &mut SchedulerCore, predicted_peak_ram_mb: u64) -> String {
        pending_build(core, predicted_peak_ram_mb, |_| {})
    }

    fn pending_build(
        core: &mut SchedulerCore,
        predicted_peak_ram_mb: u64,
        adjust: impl FnOnce(&mut crate::jobs::PendingComputeJob),
    ) -> String {
        let shared_build = DerivationBuildId::now_v7();
        let mut job = build_job(EvaluationId::now_v7(), ProjectId::now_v7(), shared_build);
        job.estimate =
            gradient_pool::score::BuildEstimate::fixed(Some(predicted_peak_ram_mb), None, 1);
        adjust(&mut job);
        let job_id = crate::jobs::build_job_key(shared_build);
        core.tracker
            .add_pending(job_id.clone(), PendingJob::Compute(job));
        job_id
    }

    impl SchedulerCore {
        fn assign_pending_jobs(
            &mut self,
            worker: &str,
            instance: &InstanceContext,
        ) -> Vec<Assignment> {
            let kinds = [JobKind::Build, JobKind::Exec, JobKind::Flake];
            self.assign_pending_jobs_for_kinds(worker, &kinds, instance)
        }
    }

    fn core_with_a_128_gb_worker() -> SchedulerCore {
        let mut core = SchedulerCore {
            pool: WorkerPool::new(),
            tracker: JobTracker::new(),
            policy: gradient_pool::score::policy_for(gradient_types::ScoringPolicy::ResourceAware),
            reservation: None,
            latest_instance_snapshot: Arc::default(),
            fill_pending: false,
            next_fill_workers: NextFillWorkers::default(),
            self_actor_ref: None,
            transfers: AssignedJobTransfers::default(),
            minute_stats: Box::leak(Box::new(MinuteStats::default())),
            assignment_senders: HashMap::new(),
            sent_early_input_downloads: HashMap::new(),
            last_sent_ready_counts_by_worker: HashMap::new(),
            last_sent_work_totals_by_proxy: HashMap::new(),
            other_instance_states: Vec::new(),
            input_waits: InputWaits::default(),
            uncommitted_assignments: UncommittedJobAssignments::default(),
            server_draining: Draining::default(),
        };
        let caps = GradientCapabilities {
            build: true,
            ..GradientCapabilities::default()
        };
        core.pool
            .register("w1".into(), caps, ProjectAccess::AllProjects, port().0);
        core.pool.update_capabilities(
            "w1",
            gradient_pool::WorkerProfile {
                architectures: vec!["x86_64-linux".into()],
                max_concurrent_builds: 32,
                ram_total_mb: 128_000,
                ..Default::default()
            },
        );
        set_all_job_limits(&mut core, "w1");
        core.pool
            .update_metrics("w1", 0.0, 118_000, None, None, None);
        core
    }

    fn set_all_job_limits(core: &mut SchedulerCore, worker: &str) {
        for kind in [JobKind::Build, JobKind::Flake, JobKind::Exec] {
            core.pool.set_job_limit(worker, &kind, 128);
        }
    }

    fn assigned_build(core: &mut SchedulerCore, worker: &str) -> Option<String> {
        assigned_build_with(core, worker, &InstanceContext::default())
    }

    fn assigned_build_with(
        core: &mut SchedulerCore,
        worker: &str,
        instance: &InstanceContext,
    ) -> Option<String> {
        fill_one_build_slot(core, worker, instance).map(|a| a.job_id().to_owned())
    }

    fn fill_one_build_slot(
        core: &mut SchedulerCore,
        worker: &str,
        instance: &InstanceContext,
    ) -> Option<Assignment> {
        let assigned_build_jobs = core.pool.assigned_job_count(worker, &JobKind::Build);
        core.pool
            .set_job_limit(worker, &JobKind::Build, assigned_build_jobs + 1);
        let picked = core.assign_pending_jobs(worker, instance);
        core.pool.set_job_limit(worker, &JobKind::Build, 128);
        picked
            .into_iter()
            .find(|a| matches!(a.pending, PendingJob::Compute(_)))
    }

    const MB: u64 = 1_000_000;

    fn storage_of(mb_per_sec: f64) -> InstanceContext {
        let rate = Some(mb_per_sec * 8.0);
        InstanceContext {
            wait_secs: gradient_pool::score::Windowed {
                w1h: Some(1.0),
                ..Default::default()
            },
            upload_concurrency: NonZeroUsize::new(8),
            max_concurrent_nar_downloads: NonZeroUsize::new(64),
            compression_ratio: Some(1.0),
            storage_upload_rate_mbps: rate,
            storage_download_rate_mbps: rate,
            ..Default::default()
        }
    }

    fn pending_upload(
        core: &mut SchedulerCore,
        output_nar_bytes: u64,
        build_ms: Option<u64>,
        waited_secs: i64,
    ) {
        pending_build(core, 1_000, |job| {
            job.estimate.output_nar_bytes = Some(output_nar_bytes);
            job.estimate.build_time =
                gradient_pool::score::BuildEstimate::fixed(None, build_ms, 1).build_time;
            job.ready_at -= chrono::Duration::seconds(waited_secs);
        });
    }

    fn assign_all(core: &mut SchedulerCore, instance: &InstanceContext) -> Vec<String> {
        std::iter::from_fn(|| assigned_build_with(core, "w1", instance)).collect()
    }

    fn builds_held_by_transfer_limit(core: &SchedulerCore) -> usize {
        core.tracker
            .latest_storage_backlog()
            .builds_held_by_transfer_limit
    }

    fn finish_build(core: &mut SchedulerCore, job_id: &str) {
        core.release_job("w1", job_id);
        core.tracker.remove_active(job_id);
    }

    #[test]
    fn large_uploads_leave_job_slots_to_builds_on_the_critical_path() {
        let mut core = core_with_a_128_gb_worker();
        let instance = storage_of(45.0);
        for _ in 0..100 {
            pending_upload(&mut core, 250 * MB, None, 0);
        }

        let started = assign_all(&mut core, &instance);
        assert_eq!(started.len(), 4);
        assert_eq!(builds_held_by_transfer_limit(&core), 96);

        let critical: HashSet<String> = (0..12)
            .map(|_| {
                pending_build(&mut core, 1_000, |job| {
                    job.estimate.output_nar_bytes = Some(5 * MB);
                    job.chain = gradient_pool::score::ChainRank::of(900.0, 900.0, 900.0);
                })
            })
            .collect();
        let started_critical: HashSet<String> =
            assign_all(&mut core, &instance).into_iter().collect();
        assert_eq!(started_critical, critical);

        finish_build(&mut core, &started[0]);
        assert_eq!(assign_all(&mut core, &instance).len(), 1);
    }

    #[test]
    fn slow_storage_queued_uploads_block_new_large_builds() {
        let mut core = core_with_a_128_gb_worker();
        let instance = storage_of(25.0);

        let started = [60_000, 85_000, 106_000].map(|build_ms| {
            for _ in 0..10 {
                pending_upload(&mut core, 250 * MB, Some(build_ms), 0);
            }
            assign_all(&mut core, &instance).len()
        });
        assert_eq!(started, [4, 2, 2]);
    }

    #[test]
    fn priority_build_starts_while_normal_large_uploads_fill_limit() {
        let mut core = core_with_a_128_gb_worker();
        let instance = storage_of(45.0);
        for _ in 0..10 {
            pending_upload(&mut core, 250 * MB, None, 0);
        }
        assert_eq!(assign_all(&mut core, &instance).len(), 4);

        let prioritized: HashSet<String> = (0..6)
            .map(|_| {
                pending_build(&mut core, 1_000, |job| {
                    job.estimate.output_nar_bytes = Some(250 * MB);
                    job.prioritized = true;
                })
            })
            .collect();
        let started = assign_all(&mut core, &instance);
        assert_eq!(started.len(), 4);
        assert!(started.iter().all(|job_id| prioritized.contains(job_id)));
        assert_eq!(builds_held_by_transfer_limit(&core), 8);
    }

    #[test]
    fn thirty_small_uploads_stored_within_twenty_seconds_start_together() {
        let mut core = core_with_a_128_gb_worker();
        for _ in 0..30 {
            pending_upload(&mut core, 2 * MB, None, 0);
        }

        assert_eq!(assign_all(&mut core, &storage_of(5.0)).len(), 30);
        assert_eq!(builds_held_by_transfer_limit(&core), 0);
    }

    #[test]
    fn a_held_upload_starts_after_a_wait_without_a_finished_upload() {
        let mut core = core_with_a_128_gb_worker();
        let instance = storage_of(1.0);
        for _ in 0..4 {
            pending_upload(&mut core, 50 * MB, None, 0);
        }
        assert_eq!(assign_all(&mut core, &instance).len(), 4);

        pending_upload(&mut core, 50 * MB, None, 590);
        assert!(assign_all(&mut core, &instance).is_empty());
        pending_upload(&mut core, 50 * MB, None, 600);
        assert_eq!(assign_all(&mut core, &instance).len(), 1);
    }

    #[test]
    fn large_downloads_start_up_to_the_download_limit_of_the_server() {
        let mut core = core_with_a_128_gb_worker();
        let instance = InstanceContext {
            max_concurrent_nar_downloads: NonZeroUsize::new(3),
            ..storage_of(1_000.0)
        };
        for _ in 0..10 {
            pending_build(&mut core, 1_000, |job| {
                job.shared_direct_input_store_paths_with_probe_words_and_nar_sizes =
                    uncached_100_mb_input_paths(1);
            });
        }

        let started = assign_all(&mut core, &instance);
        assert_eq!(started.len(), 3);
        assert_eq!(builds_held_by_transfer_limit(&core), 7);

        core.enter_stage("w1", &started[0], BuildStage::Build);
        assert_eq!(assign_all(&mut core, &instance).len(), 1);
    }

    #[test]
    fn a_build_waits_while_uploads_of_over_an_hour_are_due_and_starts_after_its_wait() {
        let mut core = core_with_a_128_gb_worker();
        let instance = storage_of(1.0);
        pending_upload(&mut core, 5_000 * MB, None, 0);
        assert_eq!(assign_all(&mut core, &instance).len(), 1);

        pending_upload(&mut core, 50 * MB, None, 0);
        assert!(assign_all(&mut core, &instance).is_empty());
        assert_eq!(builds_held_by_transfer_limit(&core), 1);

        pending_upload(&mut core, 50 * MB, None, 600);
        assert_eq!(assign_all(&mut core, &instance).len(), 1);
    }

    #[test]
    fn an_overdue_upload_stops_counting_after_the_window() {
        let mut core = core_with_a_128_gb_worker();
        let instance = storage_of(1.0);
        pending_upload(&mut core, 50 * MB, None, 0);
        assert_eq!(assign_all(&mut core, &instance).len(), 1);
        let expected_uploads_in = |secs| {
            let mut backlog = gradient_pool::score::StorageBacklog::default();
            let at = Instant::now() + Duration::from_secs(secs);
            core.transfers.fill_backlog(&mut backlog, at, &instance);
            backlog.expected_uploads.len()
        };

        assert_eq!(expected_uploads_in(10), 1);
        assert_eq!(expected_uploads_in(60), 0);
    }

    #[test]
    fn leaving_a_stage_requests_a_fill() {
        let mut core = core_with_a_128_gb_worker();
        let job_id = pending_build(&mut core, 1_000, |_| {});
        assert_eq!(assigned_build(&mut core, "w1"), Some(job_id.clone()));

        core.fill_pending = false;
        core.enter_stage("w1", &job_id, BuildStage::Upload);
        assert!(core.fill_pending);
    }

    fn assignment_channel(
        core: &mut SchedulerCore,
        worker: &str,
    ) -> tokio::sync::mpsc::UnboundedReceiver<AssignmentMessage> {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        core.assignment_senders.insert(worker.to_owned(), sender);
        receiver
    }

    fn next_job_assignment(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<AssignmentMessage>,
    ) -> Option<Assignment> {
        match receiver.try_recv().ok()? {
            AssignmentMessage::JobAssignment(assignment) => Some(assignment),
            AssignmentMessage::CancelUnstartedJob { .. }
            | AssignmentMessage::AssignmentsSaved(_)
            | AssignmentMessage::CancelJob { .. }
            | AssignmentMessage::RequestEarlyInputDownload(_)
            | AssignmentMessage::CancelEarlyInputDownloads => None,
        }
    }

    fn received(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<AssignmentMessage>,
    ) -> Vec<String> {
        std::iter::from_fn(|| receiver.try_recv().ok())
            .filter_map(|message| match message {
                AssignmentMessage::JobAssignment(assignment) => {
                    Some(assignment.job_id().to_owned())
                }
                AssignmentMessage::CancelUnstartedJob { .. }
                | AssignmentMessage::AssignmentsSaved(_)
                | AssignmentMessage::CancelJob { .. }
                | AssignmentMessage::RequestEarlyInputDownload(_)
                | AssignmentMessage::CancelEarlyInputDownloads => None,
            })
            .collect()
    }

    #[test]
    fn a_build_listed_twice_during_upload_is_assigned_once() {
        let mut core = core_with_a_128_gb_worker();
        let mut receiver = assignment_channel(&mut core, "w1");
        let derivation = DerivationId::now_v7();
        let first = DerivationBuildId::now_v7();
        let input = DerivationId::now_v7();
        let parent_build = || BuildBeforeInputStorage {
            parent: ParentWithPendingInputs {
                derivation,
                derivation_build: first,
                pending_inputs: vec![input],
            },
            build: PendingComputeJob {
                derivation,
                ..build_job(EvaluationId::now_v7(), ProjectId::now_v7(), first)
            },
        };

        core.pool
            .assign_job("w1", "build:input", JobKind::Build, 0, 0, None);
        core.assign_during_upload(
            "w1",
            input,
            &[],
            vec![parent_build(), parent_build()],
            HashMap::from([(input, "build:input".to_owned())]),
        );

        assert_eq!(
            received(&mut receiver),
            vec![crate::jobs::build_job_key(first)]
        );
    }

    fn make_uncommitted_assignment(
        worker: &str,
        build: PendingComputeJob,
        pending_inputs: Vec<DerivationId>,
    ) -> UncommittedJobAssignment {
        UncommittedJobAssignment {
            job_id: build.job_key(),
            worker: worker.to_owned(),
            assignment_id: DispatchedJobId::now_v7(),
            pending_inputs,
            pending_input_job_ids: Vec::new(),
            uncommitted_input_paths: Vec::new(),
            job: PendingJob::Compute(build),
            record: None,
            finished: None,
            save_ref: Weak::new(),
        }
    }

    #[test]
    fn disconnect_withdraws_build_waiting_for_early_build() {
        let mut core = core_with_a_128_gb_worker();
        let new_build = || {
            build_job(
                EvaluationId::now_v7(),
                ProjectId::now_v7(),
                DerivationBuildId::now_v7(),
            )
        };
        let (early, next) = (new_build(), new_build());
        let (early_derivation, next_key) = (early.derivation, next.job_key());
        for assignment in [
            make_uncommitted_assignment("w1", early, vec![DerivationId::now_v7()]),
            make_uncommitted_assignment("w2", next, vec![early_derivation]),
        ] {
            core.uncommitted_assignments.insert(assignment);
        }

        core.unregister("w1", Duration::ZERO, &HashSet::new());

        assert!(
            core.uncommitted_assignments
                .early_assignment_for_job(&next_key)
                .is_none()
        );
    }

    #[test]
    fn early_build_keeps_assignment_after_reap() {
        let mut core = core_with_a_128_gb_worker();
        core.pool
            .set_worker_protocol_version("w1", gradient_wire::SBOM_COLLECTION_SINCE);
        let mut receiver = assignment_channel(&mut core, "w1");
        let project = ProjectId::now_v7();
        let input = build_job(EvaluationId::now_v7(), project, DerivationBuildId::now_v7());
        let hash = PendingComputeJob {
            derivation: input.derivation,
            ..crate::test_jobs::sbom_outputs_job(EvaluationId::now_v7(), project)
        };
        let shared_build = DerivationBuildId::now_v7();
        let parent = build_job(EvaluationId::now_v7(), project, shared_build);
        let parent_key = parent.job_key();
        core.pool
            .assign_job("w1", "build:input", JobKind::Build, 0, 0, None);
        core.assign_during_upload(
            "w1",
            input.derivation,
            &[],
            vec![BuildBeforeInputStorage {
                parent: ParentWithPendingInputs {
                    derivation: parent.derivation,
                    derivation_build: shared_build,
                    pending_inputs: vec![input.derivation],
                },
                build: parent,
            }],
            HashMap::from([(input.derivation, "build:input".to_owned())]),
        );
        assert_eq!(received(&mut receiver), vec![parent_key.clone()]);

        let now = Instant::now();
        for (job, keeps_assignment) in [(hash, true), (input, false)] {
            let key = job.job_key();
            core.tracker
                .add_pending(key.clone(), PendingJob::Compute(job));
            assert_eq!(
                assigned_build_with(&mut core, "w1", &InstanceContext::default()),
                Some(key.clone())
            );
            core.tracker.mark_aborting(&key, now);

            let reaped = core.reap_overdue_aborts(now, Duration::ZERO);

            assert_eq!(reaped.len(), 1);
            assert_eq!(
                core.uncommitted_assignments
                    .early_assignment_for_job(&parent_key)
                    .is_some(),
                keeps_assignment,
                "{key}"
            );
        }
    }

    #[test]
    fn an_upload_pick_prefers_the_reporting_worker_then_the_fewest_missing_inputs_that_fit() {
        let mut core = core_with_a_128_gb_worker();
        core.pool.unregister("w1");
        let workers = ["w1", "w2", "w3", "w4"];
        let _receivers: Vec<_> = workers
            .iter()
            .map(|worker| {
                let signals = worker_with_signals(
                    &mut core,
                    worker,
                    build_capabilities(),
                    ProjectAccess::AllProjects,
                    x86_profile(),
                );
                core.pool
                    .update_metrics(worker, 0.0, 118_000, None, None, None);
                (signals, assignment_channel(&mut core, worker))
            })
            .collect();
        let hashes = crate::test_jobs::store_path_hashes(10);
        core.pool.replace_worker_local_store_bloom_filter(
            "w3",
            WorkerStorePathBloomFilter::from_store_path_hash_parts(&hashes),
        );
        let job_id = pending_build(&mut core, 50_000, |job| {
            job.shared_direct_input_store_paths_with_probe_words_and_nar_sizes = hashes
                .iter()
                .map(|hash| crate::missing_download_paths::StorePathNode::without_references(gradient_wire::worker_store_path_bloom_filter::decode_store_path_hash_into_two_u64_words(hash), 33_000_000))
                .collect::<Vec<_>>()
                .into();
        });
        let job = core.tracker.pending_job(&job_id).expect("pending").clone();
        let picked = |core: &SchedulerCore| {
            core.pick_worker_for_uploading_input("w4", &job_id, &job)
                .map(|(worker, _, _)| worker)
        };
        let fill_ram = |core: &mut SchedulerCore, worker: &str| {
            core.pool
                .assign_job(worker, "build:running", JobKind::Build, 100_000, 0, None);
        };

        assert_eq!(picked(&core).as_deref(), Some("w4"));
        fill_ram(&mut core, "w4");
        assert_eq!(picked(&core).as_deref(), Some("w3"));
        fill_ram(&mut core, "w3");
        assert_eq!(picked(&core).as_deref(), Some("w1"));
        fill_ram(&mut core, "w1");
        fill_ram(&mut core, "w2");
        assert_eq!(picked(&core), None);
    }

    fn fill(core: &mut SchedulerCore) -> bool {
        core.request_worker_fill();
        core.fill_requested_workers()
    }

    #[test]
    fn a_limit_of_n_assigns_n_builds_without_a_request() {
        let mut core = core_with_a_128_gb_worker();
        let mut assignments = assignment_channel(&mut core, "w1");
        for _ in 0..5 {
            pending_heavy_build(&mut core, 1_000);
        }
        core.pool.set_job_limit("w1", &JobKind::Build, 3);

        fill(&mut core);

        assert_eq!(received(&mut assignments).len(), 3);
        assert_eq!(core.pool.remaining_capacity("w1", &JobKind::Build), 0);
    }

    #[test]
    fn a_fill_of_three_builds_records_three_decisions_and_one_candidate_list() {
        let mut core = core_with_a_128_gb_worker();
        for _ in 0..10 {
            pending_heavy_build(&mut core, 1_000);
        }
        core.pool.set_job_limit("w1", &JobKind::Build, 3);

        let picked = core.assign_pending_jobs("w1", &InstanceContext::default());

        assert_eq!(picked.len(), 3);
        let decisions = core.tracker.recorded_decisions();
        assert_eq!(decisions.len(), 3);
        assert_eq!(
            decisions
                .iter()
                .filter(|d| !d.candidates.is_empty())
                .count(),
            1
        );
    }

    #[test]
    fn one_fill_assigns_at_most_eight_jobs_per_worker_and_asks_for_another_pass() {
        let mut core = core_with_a_128_gb_worker();
        let mut assignments = assignment_channel(&mut core, "w1");
        for _ in 0..20 {
            pending_heavy_build(&mut core, 1_000);
        }

        assert!(fill(&mut core));
        assert_eq!(
            received(&mut assignments).len(),
            MAX_JOBS_PER_WORKER_PER_FILL
        );
    }

    #[test]
    fn flake_and_exec_fill_stops_at_the_granted_limit() {
        let mut core = core_with_a_128_gb_worker();
        let evaluator = GradientCapabilities {
            build: true,
            eval: true,
            ..GradientCapabilities::default()
        };
        core.pool
            .replace_worker_authorization("w1", ProjectAccess::AllProjects, evaluator);
        core.pool
            .set_worker_protocol_version("w1", *gradient_wire::PROTO_VERSIONS.end());
        let mut assignments = assignment_channel(&mut core, "w1");
        for _ in 0..4 {
            let evaluation = PendingJob::Eval(crate::test_jobs::eval_job(ProjectId::now_v7()));
            core.tracker.add_pending(evaluation.job_key(), evaluation);
        }
        core.pool.set_job_limit("w1", &JobKind::Flake, 2);

        fill(&mut core);

        assert_eq!(received(&mut assignments).len(), 2);
    }

    #[test]
    fn a_waiting_evaluation_goes_to_the_worker_with_the_fewest_running_evaluations() {
        let mut core = core_with_a_128_gb_worker();
        core.pool.mark_draining("w1");
        let mut assignments = Vec::new();
        for worker in ["w2", "w3"] {
            register_build_and_eval_worker(&mut core, worker);
            core.pool.set_job_limit(worker, &JobKind::Flake, 2);
            assignments.push(assignment_channel(&mut core, worker));
        }
        core.pool
            .assign_job("w2", "eval:running", JobKind::Flake, 0, 0, None);
        let evaluation = PendingJob::Eval(crate::test_jobs::eval_job(ProjectId::now_v7()));
        core.tracker.add_pending(evaluation.job_key(), evaluation);

        fill(&mut core);

        let taken: Vec<usize> = assignments
            .iter_mut()
            .map(|receiver| received(receiver).len())
            .collect();
        assert_eq!(taken, [0, 1]);
    }

    #[test]
    fn builds_keep_the_worker_id_order_beside_running_evaluations() {
        let mut core = core_with_a_128_gb_worker();
        core.pool.mark_draining("w1");
        let mut assignments = Vec::new();
        for worker in ["w2", "w3"] {
            register_build_and_eval_worker(&mut core, worker);
            core.pool.set_job_limit(worker, &JobKind::Build, 4);
            core.pool.set_job_limit(worker, &JobKind::Flake, 2);
            assignments.push(assignment_channel(&mut core, worker));
        }
        core.pool
            .assign_job("w2", "eval:running", JobKind::Flake, 0, 0, None);
        let evaluation = PendingJob::Eval(crate::test_jobs::eval_job(ProjectId::now_v7()));
        let evaluation_id = evaluation.job_key();
        core.tracker.add_pending(evaluation_id.clone(), evaluation);
        let build_id = pending_heavy_build(&mut core, 1_000);

        fill(&mut core);

        let taken: Vec<Vec<String>> = assignments.iter_mut().map(received).collect();
        assert_eq!(taken, [vec![build_id], vec![evaluation_id]]);
    }

    #[test]
    fn every_pick_rechecks_the_vetoes_the_previous_pick_changed() {
        let mut core = core_with_a_128_gb_worker();
        core.update_capabilities("w1", sixteen_core_profile());
        let mut assignments = assignment_channel(&mut core, "w1");
        let builds: Vec<String> = (0..6)
            .map(|_| {
                pending_build(&mut core, 1_000, |job| {
                    job.estimate.avg_cores = Some(6.0);
                })
            })
            .collect();

        fill(&mut core);

        let assigned = received(&mut assignments);
        assert_eq!(assigned.len(), 2, "a third build exceeds the 16 cores");
        let still_pending = builds
            .iter()
            .filter(|id| core.tracker.pending_job(id).is_some())
            .count();
        assert_eq!(still_pending, 4);
    }

    #[test]
    fn a_build_that_waited_for_a_full_cpu_records_it() {
        let mut core = core_with_a_128_gb_worker();
        core.update_capabilities("w1", sixteen_core_profile());
        let ready_at = gradient_types::now() - chrono::Duration::seconds(10);
        for _ in 0..3 {
            pending_build(&mut core, 1_000, |job| {
                job.estimate.avg_cores = Some(8.0);
                job.ready_at = ready_at;
            });
        }
        core.rebuild_worker_list();
        let instance = InstanceContext::default();
        let running = core.assign_pending_jobs("w1", &instance);
        assert_eq!(running.len(), 2, "a third build exceeds the 16 cores");
        assert!(core.assign_pending_jobs("w1", &instance).is_empty());

        core.release_job("w1", running[0].job_id());
        core.tracker.remove_active(running[0].job_id());
        let last = core.assign_pending_jobs("w1", &instance);

        let refusals = last[0]
            .assignment_record
            .prior_refusals
            .as_ref()
            .and_then(serde_json::Value::as_array)
            .expect("the wait has refusals");
        assert!(
            refusals.iter().any(|refusal| {
                refusal["rule"] == "CoreSaturationRule" && refusal["last_worker_id"] == "w1"
            }),
            "{refusals:?}"
        );
    }

    fn instance_with_start_delay(start_delay_secs: f64) -> InstanceContext {
        let start = gradient_pool::score::WorkerStartSample {
            idle_secs: 0.0,
            start_delay_secs,
        };
        InstanceContext {
            starts_after_idle_by_worker: Arc::new(HashMap::from([(
                "w1".to_owned(),
                vec![start; 3],
            )])),
            ..InstanceContext::default()
        }
    }

    #[test]
    fn sleeping_worker_takes_build_when_awake_worker_lacks_ram() {
        for (used_ram_mb, ends_in_secs, taken) in [
            (100_000, None, 0),
            (126_000, None, 1),
            (126_000, Some(40), 0),
            (126_000, Some(60), 1),
        ] {
            let mut core = core_with_a_sixteen_core_network_worker();
            let ends_at = ends_in_secs.map(|secs| Instant::now() + Duration::from_secs(secs));
            core.pool.assign_job(
                "net",
                "build:running",
                JobKind::Build,
                used_ram_mb,
                1_000,
                ends_at,
            );
            pending_heavy_build(&mut core, 20_000);
            assert_eq!(
                core.assign_pending_jobs("w1", &instance_with_start_delay(50.0))
                    .len(),
                taken,
                "{used_ram_mb} MB, end {ends_in_secs:?}"
            );
        }
    }

    fn previous_build_estimate(cores: u32, peak_ram_mb: f64) -> BuildEstimate {
        let growth = LogCurve {
            at_reference: 0.0,
            core_effect: CoreEffect::MeasuredRam {
                fewest_cores: cores,
                most_cores: cores,
                most_cores_of_three_builds: 0,
                exponent_between: 0.0,
                exponent_above: 0.273,
            },
            spread: 0.3,
        };
        BuildEstimate {
            ram: Some(LogCurve {
                at_reference: (peak_ram_mb / growth.median(cores)).ln(),
                ..growth
            }),
            build_time: Some(LogCurve {
                at_reference: 20_000_f64.ln(),
                core_effect: CoreEffect::ParallelShare(0.9),
                spread: 0.0,
            }),
            own_samples: 1,
            ..BuildEstimate::default()
        }
    }

    fn register_worker_without_metrics(
        core: &mut SchedulerCore,
        (id, cpu_count, ram_total_mb): (&str, u32, u64),
    ) {
        core.pool.register(
            id.into(),
            build_capabilities(),
            ProjectAccess::AllProjects,
            port().0,
        );
        core.update_capabilities(
            id,
            gradient_pool::WorkerProfile {
                cpu_count,
                ram_total_mb,
                ..sixteen_core_profile()
            },
        );
        set_all_job_limits(core, id);
        core.pool
            .update_running_build_usage(id, Some(Vec::new()), Instant::now());
    }

    fn register_idle_worker(
        core: &mut SchedulerCore,
        (id, cpu_count, ram_total_mb, ram_free_mb): (&str, u32, u64, u64),
    ) {
        register_worker_without_metrics(core, (id, cpu_count, ram_total_mb));
        core.pool
            .update_metrics(id, 0.0, ram_free_mb, None, None, None);
    }

    fn core_with_idle_workers(workers: &[(&str, u32, u64, u64)]) -> SchedulerCore {
        let mut core = core_with_a_128_gb_worker();
        core.pool.unregister("w1");
        for worker in workers {
            register_idle_worker(&mut core, *worker);
        }
        core.rebuild_worker_list();
        core
    }

    fn take_builds_for_workers(
        core: &mut SchedulerCore,
        workers: &[&str],
    ) -> Vec<(String, u32, u64)> {
        let mut taken = Vec::new();
        loop {
            let before = taken.len();
            for worker in workers {
                let build = fill_one_build_slot(core, worker, &InstanceContext::default());
                taken.extend(build.map(|build| {
                    let choice = build
                        .assignment_record
                        .choice
                        .expect("a build has a choice");
                    (
                        (*worker).to_owned(),
                        choice.cores,
                        build.ram_need.reserved_mb(0),
                    )
                }));
            }
            if taken.len() == before {
                return taken;
            }
        }
    }

    const TWO_CORES_12_GB: (&str, u32, u64, u64) = ("builder2", 2, 11_960, 11_500);
    const EIGHT_CORES_3_GB: (&str, u32, u64, u64) = ("builder3", 8, 2_903, 2_486);

    #[test]
    fn parallel_builds_use_8_core_worker() {
        for (measured_cores, peak_ram_mb, expected) in [(2, 1_553.0, vec![2]), (8, 2_200.0, vec![])]
        {
            let mut core = core_with_idle_workers(&[TWO_CORES_12_GB, EIGHT_CORES_3_GB]);
            for _ in 0..8 {
                pending_build(&mut core, 0, |build| {
                    build.estimate = previous_build_estimate(measured_cores, peak_ram_mb);
                });
            }

            let taken = take_builds_for_workers(&mut core, &["builder2", "builder3"]);

            let on_eight_cores: Vec<u32> = taken
                .iter()
                .filter(|(worker, ..)| worker == "builder3")
                .map(|(_, cores, _)| *cores)
                .collect();
            assert_eq!(on_eight_cores, expected, "{taken:?}");
        }
    }

    fn estimate_from_three_builds(cores: u32, peak_ram_mb: f64) -> BuildEstimate {
        let estimate = previous_build_estimate(cores, peak_ram_mb);
        BuildEstimate {
            ram: estimate.ram.map(|curve| LogCurve {
                core_effect: CoreEffect::MeasuredRam {
                    fewest_cores: cores,
                    most_cores: cores,
                    most_cores_of_three_builds: cores,
                    exponent_between: 0.0,
                    exponent_above: 0.273,
                },
                spread: 0.05,
                ..curve
            }),
            own_samples: 3,
            ..estimate
        }
    }

    #[test]
    fn worker_takes_build_with_fewer_cores_only_if_47_percent_more_ram_fits() {
        for (peak_ram_mb, expected) in [(1_553.0, vec![(2, 2_280)]), (1_900.0, vec![])] {
            let mut core = core_with_idle_workers(&[TWO_CORES_12_GB, EIGHT_CORES_3_GB]);
            for _ in 0..12 {
                pending_build(&mut core, 0, |build| {
                    build.estimate = estimate_from_three_builds(2, peak_ram_mb);
                });
            }

            let taken = take_builds_for_workers(&mut core, &["builder2", "builder3"]);

            let on_eight_cores: Vec<(u32, u64)> = taken
                .iter()
                .filter(|(worker, ..)| worker == "builder3")
                .map(|(_, cores, ram_mb)| (*cores, *ram_mb))
                .collect();
            assert_eq!(on_eight_cores, expected, "{taken:?}");
        }
    }

    #[test]
    fn small_worker_memory_limit_and_larger_idle_worker_first() {
        let larger = ("larger", 8, 11_960, 11_500);
        for (order, parallel_share) in [
            (["larger", "builder3"], 0.9),
            (["builder3", "larger"], 0.9),
            (["builder3", "larger"], 0.0),
        ] {
            let mut core = core_with_idle_workers(&[larger, EIGHT_CORES_3_GB]);
            pending_build(&mut core, 0, |build| {
                build.estimate = previous_build_estimate(2, 1_553.0);
                build.estimate.build_time = build.estimate.build_time.map(|curve| LogCurve {
                    core_effect: CoreEffect::ParallelShare(parallel_share),
                    ..curve
                });
            });
            let taken = take_builds_for_workers(&mut core, &order);
            assert_eq!(taken.len(), 1);
            assert_eq!(
                (taken[0].0.as_str(), taken[0].1),
                ("larger", 8),
                "{order:?}, {parallel_share} of the build runs in parallel"
            );
        }

        let mut core = core_with_idle_workers(&[larger, EIGHT_CORES_3_GB]);
        for peak_ram_mb in [
            600.0, 1_553.0, 700.0, 1_553.0, 500.0, 1_553.0, 900.0, 1_553.0,
        ] {
            pending_build(&mut core, 0, |build| {
                build.estimate = previous_build_estimate(2, peak_ram_mb);
            });
        }
        let taken = take_builds_for_workers(&mut core, &["larger", "builder3"]);
        for (id, _, _, free_mb) in [larger, EIGHT_CORES_3_GB] {
            let reserved_mb: u64 = taken
                .iter()
                .filter(|(worker, ..)| worker == id)
                .map(|(.., ram_mb)| ram_mb)
                .sum();
            assert!(reserved_mb > 0 && reserved_mb <= free_mb, "{taken:?}");
        }
    }

    #[test]
    fn listed_full_slot_workers_have_no_build_usage_timeline_copies() {
        let mut core = core_with_a_sixteen_core_network_worker();
        core.pool.assign_job(
            "net",
            "build:running",
            JobKind::Build,
            1_000,
            1_000,
            Some(Instant::now() + Duration::from_secs(40)),
        );
        let listed_timelines = |core: &SchedulerCore| {
            let instance = instance_with_start_delay(50.0);
            let others = core.list_higher_scoring_workers("w1", &JobKind::Build, &instance);
            let caps = others[0].caps.as_ref().expect("the worker is connected");
            (others.len(), caps.running_build_phases.len())
        };

        assert_eq!(listed_timelines(&core), (1, 1));
        core.pool.set_job_limit("net", &JobKind::Build, 1);
        assert_eq!(listed_timelines(&core), (1, 0));
    }

    #[test]
    fn others_include_build_ends_for_sleeping_worker_only() {
        let mut core = core_with_a_sixteen_core_network_worker();
        core.pool.set_job_limit("net", &JobKind::Build, 1);
        let ends_at = Instant::now() + Duration::from_secs(40);
        core.pool.assign_job(
            "net",
            "build:running",
            JobKind::Build,
            1_000,
            1_000,
            Some(ends_at),
        );
        pending_heavy_build(&mut core, 1_000);
        let build_ends = |instance: &InstanceContext| -> Vec<(u32, Instant)> {
            core.list_higher_scoring_workers("w1", &JobKind::Build, instance)
                .into_iter()
                .flat_map(|other| {
                    let slots = other.available_build_slots;
                    let releases = other.expected_slot_releases.into_iter();
                    releases.map(move |release| (slots, release.expected_end.unwrap()))
                })
                .collect()
        };

        assert_eq!(build_ends(&instance_with_start_delay(50.0)), [(0, ends_at)]);
        assert!(build_ends(&instance_with_start_delay(0.0)).is_empty());
        for (start_delay_secs, assigned) in [(50.0, 0), (30.0, 1)] {
            let instance = instance_with_start_delay(start_delay_secs);
            assert_eq!(core.assign_pending_jobs("w1", &instance).len(), assigned);
        }
    }

    #[test]
    fn a_substitution_has_no_refusal_of_a_full_cpu() {
        let mut core = core_with_a_sixteen_core_network_worker();
        run_builds_reserving_cpu_with_pending_build(&mut core, "net", 16_000);
        let shared_build = DerivationBuildId::now_v7();
        let mut substitution =
            crate::test_jobs::substitution_job(ProjectId::now_v7(), shared_build, Vec::new());
        substitution.ready_at = gradient_types::now() - chrono::Duration::seconds(10);
        core.tracker.add_pending(
            crate::jobs::build_job_key(shared_build),
            PendingJob::Compute(substitution),
        );

        let picked = core.assign_pending_jobs("net", &InstanceContext::default());

        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].assignment_record.prior_refusals, None);
    }

    #[test]
    fn a_ram_reservation_of_one_pick_blocks_the_next() {
        let mut core = core_with_a_128_gb_worker();
        let mut assignments = assignment_channel(&mut core, "w1");
        pending_heavy_build(&mut core, 100_000);
        pending_heavy_build(&mut core, 100_000);

        fill(&mut core);

        assert_eq!(received(&mut assignments).len(), 1);
    }

    #[test]
    fn a_fill_for_a_worker_without_a_session_channel_returns_the_jobs_to_pending() {
        let mut core = core_with_a_128_gb_worker();
        drop(assignment_channel(&mut core, "w1"));
        let builds = [
            pending_heavy_build(&mut core, 1_000),
            pending_heavy_build(&mut core, 1_000),
        ];
        let free_before = core.pool.remaining_capacity("w1", &JobKind::Build);

        fill(&mut core);

        assert!(!core.assignment_senders.contains_key("w1"));
        assert_eq!(
            core.pool.remaining_capacity("w1", &JobKind::Build),
            free_before
        );
        assert!(
            builds
                .iter()
                .all(|id| core.tracker.pending_job(id).is_some())
        );
    }

    #[tokio::test]
    async fn a_lowered_limit_stops_the_fill() {
        let stats = MinuteStats::default();
        let mut core = core_with_a_128_gb_worker();
        let mut assignments = assignment_channel(&mut core, "w1");
        core.pool.set_job_limit("w1", &JobKind::Build, 3);
        pending_heavy_build(&mut core, 1_000);
        fill(&mut core);
        assert_eq!(received(&mut assignments).len(), 1);

        let lowered = SchedulerMsg::UpdateJobLimit {
            worker: "w1".into(),
            kind: JobKind::Build,
            limit: 1,
        };
        pending_heavy_build(&mut core, 1_000);
        handle_message(&mut core, lowered, &stats).await.unwrap();
        core.fill_requested_workers();

        assert!(received(&mut assignments).is_empty());
    }

    fn one_slot_worker_with_an_assigned_build(
        core: &mut SchedulerCore,
        second_build: bool,
    ) -> (
        tokio::sync::mpsc::UnboundedReceiver<AssignmentMessage>,
        Assignment,
    ) {
        let mut assignments = assignment_channel(core, "w1");
        core.pool.set_job_limit("w1", &JobKind::Build, 1);
        pending_heavy_build(core, 1_000);
        if second_build {
            pending_heavy_build(core, 1_000);
        }
        fill(core);
        let assigned = next_job_assignment(&mut assignments).expect("the fill assigns one build");
        (assignments, assigned)
    }

    async fn release(core: &mut SchedulerCore, stats: &MinuteStats, job_id: &str) -> Released {
        let (reply, released) = ractor::concurrency::oneshot();
        let msg = SchedulerMsg::Release {
            worker: "w1".into(),
            job_id: job_id.to_owned(),
            reply: reply.into(),
        };
        handle_message(core, msg, stats).await.unwrap();
        released.await.expect("the release replies")
    }

    #[tokio::test]
    async fn a_finished_job_frees_its_slot_before_the_release_and_requests_a_fill() {
        let stats = MinuteStats::default();
        let mut core = core_with_a_128_gb_worker();
        let (mut assignments, first) = one_slot_worker_with_an_assigned_build(&mut core, true);
        let first_job = first.job_id().to_owned();

        core.worker_finished_job("w1", &first_job, first.assignment_id(), true);

        assert_eq!(core.pool.remaining_capacity("w1", &JobKind::Build), 1);
        assert!(core.tracker.is_active_job_on_worker("w1", &first_job));
        assert!(core.fill_pending);

        core.fill_requested_workers();
        let second = received(&mut assignments);
        assert_eq!(second.len(), 1);
        assert_ne!(second[0], first_job);

        let released = release(&mut core, &stats, &first_job).await;
        assert!(released.job.is_some());
        assert_eq!(core.pool.remaining_capacity("w1", &JobKind::Build), 0);
        assert!(core.tracker.is_active_job_on_worker("w1", &second[0]));
    }

    #[test]
    fn a_reject_for_an_exceeded_job_limit_requeues_without_a_rejection_hold() {
        let mut core = core_with_a_128_gb_worker();
        let mut assignments = assignment_channel(&mut core, "w1");
        core.pool.set_job_limit("w1", &JobKind::Build, 2);
        pending_heavy_build(&mut core, 1_000);
        pending_heavy_build(&mut core, 1_000);
        fill(&mut core);
        let rejected = received(&mut assignments).remove(0);
        core.pool.set_job_limit("w1", &JobKind::Build, 1);

        core.return_rejected_job_to_pending("w1", &rejected, true);

        assert!(core.tracker.pending_job(&rejected).is_some());
        assert!(
            !core
                .tracker
                .worker_rejected_job("w1", &rejected, Instant::now())
        );
        core.pool.set_job_limit("w1", &JobKind::Build, 2);
        fill(&mut core);
        assert_eq!(received(&mut assignments), vec![rejected]);
    }

    #[test]
    fn a_reject_for_another_reason_keeps_the_rejection_hold() {
        let mut core = core_with_a_128_gb_worker();
        let mut assignments = assignment_channel(&mut core, "w1");
        pending_heavy_build(&mut core, 1_000);
        fill(&mut core);
        let rejected = received(&mut assignments).remove(0);

        core.return_rejected_job_to_pending("w1", &rejected, false);

        assert!(
            core.tracker
                .worker_rejected_job("w1", &rejected, Instant::now())
        );
    }

    #[test]
    fn a_finished_report_of_a_stale_assignment_frees_nothing() {
        let mut core = core_with_a_128_gb_worker();
        let (_assignments, first) = one_slot_worker_with_an_assigned_build(&mut core, false);

        core.worker_finished_job("w1", first.job_id(), DispatchedJobId::now_v7(), true);

        assert_eq!(core.pool.remaining_capacity("w1", &JobKind::Build), 0);
        assert!(!core.fill_pending);
    }

    #[tokio::test]
    async fn a_successful_build_adds_its_paths_to_the_worker_bloom_filter_at_job_finished() {
        let stats = MinuteStats::default();
        let output_hash = "0123456789abcdfghijklmnpqrsvwxyz";
        let output_words =
            gradient_wire::worker_store_path_bloom_filter::decode_store_path_hash_into_two_u64_words(output_hash)
                .expect("a valid store path hash");
        let core_with_an_assigned_build = || {
            let mut core = core_with_a_128_gb_worker();
            core.pool.replace_worker_local_store_bloom_filter(
                "w1",
                WorkerStorePathBloomFilter::new_for_store_path_count(16),
            );
            let mut assignments = assignment_channel(&mut core, "w1");
            let job_id = pending_build(&mut core, 1_000, |job| {
                job.output_path_bloom_filter_probe_words_after_store_path_mapping =
                    [Some(output_words)].into();
            });
            fill(&mut core);
            let assigned =
                next_job_assignment(&mut assignments).expect("the fill assigns the build");
            assert_eq!(assigned.job_id(), job_id);
            (core, assigned)
        };
        let holds_output = |core: &SchedulerCore| {
            core.pool
                .worker_local_store_bloom_filter("w1")
                .expect("the worker has a filter")
                .probably_contains_probe_words(output_words)
        };

        let (mut core, assigned) = core_with_an_assigned_build();
        let finished = SchedulerMsg::JobFinished {
            worker: "w1".into(),
            job_id: assigned.job_id().to_owned(),
            assignment_id: assigned.assignment_id(),
            job_succeeded: true,
        };
        handle_message(&mut core, finished, &stats).await.unwrap();
        assert!(holds_output(&core));

        let (mut core, assigned) = core_with_an_assigned_build();
        release(&mut core, &stats, assigned.job_id()).await;
        assert!(!holds_output(&core));
    }

    fn drv_words(at: u64) -> [u64; 2] {
        [at.wrapping_mul(0x9E37_79B9_7F4A_7C15), !at]
    }

    async fn missing_rows(
        core: &mut SchedulerCore,
        stats: &MinuteStats,
        probe_words: &[[u64; 2]],
    ) -> HashSet<[u64; 2]> {
        let (reply, missing) = ractor::concurrency::oneshot();
        let msg = SchedulerMsg::MissingInputClosureRows {
            worker: "w1".into(),
            probe_words: probe_words.to_vec(),
            reply: reply.into(),
        };
        handle_message(core, msg, stats).await.unwrap();
        missing.await.expect("the lookup replies")
    }

    async fn enter_stage_with_held_drvs(
        core: &mut SchedulerCore,
        stats: &MinuteStats,
        job_id: &str,
        stage: gradient_wire::types::BuildStage,
        held: &[[u64; 2]],
    ) {
        let msg = SchedulerMsg::EnterStage {
            worker: "w1".into(),
            job_id: job_id.to_owned(),
            stage,
            held_drv_probe_words: held.to_vec(),
        };
        handle_message(core, msg, stats).await.unwrap();
    }

    #[tokio::test]
    async fn a_drv_file_sent_in_a_job_past_prefetch_is_not_missing_for_the_next_job() {
        let stats = MinuteStats::default();
        let mut core = core_with_a_128_gb_worker();
        let (_assignments, assigned) = one_slot_worker_with_an_assigned_build(&mut core, false);
        let sent: Vec<[u64; 2]> = (1..=3).map(drv_words).collect();
        let other: Vec<[u64; 2]> = (10..=11).map(drv_words).collect();
        assert_eq!(
            missing_rows(&mut core, &stats, &sent).await,
            sent.iter().copied().collect()
        );

        enter_stage_with_held_drvs(
            &mut core,
            &stats,
            assigned.job_id(),
            gradient_wire::types::BuildStage::Build,
            &sent,
        )
        .await;

        assert!(missing_rows(&mut core, &stats, &sent).await.is_empty());
        assert_eq!(
            missing_rows(&mut core, &stats, &other).await,
            other.iter().copied().collect()
        );
    }

    #[tokio::test]
    async fn a_job_that_ends_in_prefetch_leaves_its_drv_files_missing() {
        let stats = MinuteStats::default();
        let mut core = core_with_a_128_gb_worker();
        let (_assignments, assigned) = one_slot_worker_with_an_assigned_build(&mut core, false);
        let sent: Vec<[u64; 2]> = (1..=3).map(drv_words).collect();

        enter_stage_with_held_drvs(
            &mut core,
            &stats,
            assigned.job_id(),
            gradient_wire::types::BuildStage::Prefetch,
            &sent,
        )
        .await;
        let finished = SchedulerMsg::JobFinished {
            worker: "w1".into(),
            job_id: assigned.job_id().to_owned(),
            assignment_id: assigned.assignment_id(),
            job_succeeded: false,
        };
        handle_message(&mut core, finished, &stats).await.unwrap();

        assert_eq!(
            missing_rows(&mut core, &stats, &sent).await,
            sent.iter().copied().collect()
        );
    }

    #[tokio::test]
    async fn a_new_store_filter_of_the_worker_forgets_the_sent_drv_files() {
        let stats = MinuteStats::default();
        let mut core = core_with_a_128_gb_worker();
        let (_assignments, assigned) = one_slot_worker_with_an_assigned_build(&mut core, false);
        let sent: Vec<[u64; 2]> = (1..=3).map(drv_words).collect();
        enter_stage_with_held_drvs(
            &mut core,
            &stats,
            assigned.job_id(),
            gradient_wire::types::BuildStage::Build,
            &sent,
        )
        .await;
        assert!(missing_rows(&mut core, &stats, &sent).await.is_empty());

        let (reply, replaced) = ractor::concurrency::oneshot();
        let msg = SchedulerMsg::UpdateWorkerLocalStoreBloomFilter {
            worker: "w1".into(),
            filter: WorkerStorePathBloomFilter::new_for_store_path_count(16),
            reply: reply.into(),
        };
        handle_message(&mut core, msg, &stats).await.unwrap();
        replaced.await.expect("the replace replies");

        assert_eq!(
            missing_rows(&mut core, &stats, &sent).await,
            sent.iter().copied().collect()
        );
    }

    #[tokio::test]
    async fn a_reconnected_worker_gets_every_granted_drv_file_again() {
        let stats = MinuteStats::default();
        let mut core = core_with_a_128_gb_worker();
        let (_assignments, assigned) = one_slot_worker_with_an_assigned_build(&mut core, false);
        let sent: Vec<[u64; 2]> = (1..=3).map(drv_words).collect();
        enter_stage_with_held_drvs(
            &mut core,
            &stats,
            assigned.job_id(),
            gradient_wire::types::BuildStage::Build,
            &sent,
        )
        .await;
        assert!(missing_rows(&mut core, &stats, &sent).await.is_empty());

        let (reply, disconnected) = ractor::concurrency::oneshot();
        let msg = SchedulerMsg::Unregister {
            worker: "w1".into(),
            grace: Duration::from_secs(60),
            held_attempts: HashSet::new(),
            reply: reply.into(),
        };
        handle_message(&mut core, msg, &stats).await.unwrap();
        disconnected.await.expect("the disconnect replies");
        let (reply, registered) = ractor::concurrency::oneshot();
        let msg = SchedulerMsg::Register(
            Registration {
                worker: "w1".into(),
                capabilities: GradientCapabilities {
                    build: true,
                    ..GradientCapabilities::default()
                },
                project_access: ProjectAccess::AllProjects,
                session: port().0,
                active: Vec::new(),
                reclaims_jobs: true,
                protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
                held_jobs_wait_deadline: Instant::now() + Duration::from_secs(60),
                is_new_worker_connection: true,
                proxy_worker_id: None,
                manages_workers: false,
                assignment_sender: tokio::sync::mpsc::unbounded_channel().0,
            },
            reply.into(),
        );
        handle_message(&mut core, msg, &stats).await.unwrap();
        assert!(registered.await.expect("the register replies").is_some());

        assert_eq!(
            missing_rows(&mut core, &stats, &sent).await,
            sent.iter().copied().collect()
        );
    }

    #[test]
    fn worker_can_take_build_only_if_ram_and_cores_fit() {
        let mut core = core_with_a_128_gb_worker();
        let instance = InstanceContext::default();
        let can_take = |core: &SchedulerCore, job_id: &str| {
            let job = core.tracker.pending_job(job_id).expect("pending");
            core.worker_can_take_build_ignoring_own_reservation("w1", job_id, job, &instance)
        };
        let small = pending_heavy_build(&mut core, 1_000);
        assert!(can_take(&core, &small));

        core.pool
            .assign_job("w1", "build:running", JobKind::Build, 100_000, 0, None);
        let heavy = pending_heavy_build(&mut core, 50_000);
        assert!(!can_take(&core, &heavy));

        let mut core = core_with_a_128_gb_worker();
        core.update_capabilities("w1", sixteen_core_profile());
        core.pool
            .assign_job("w1", "build:all-cores", JobKind::Build, 0, 16_000, None);
        let one_core = pending_build(&mut core, 1_000, |job| job.estimate.avg_cores = Some(1.0));
        assert!(!can_take(&core, &one_core));
    }

    #[test]
    fn free_build_slots_are_the_fewer_of_granted_slots_and_builds_fitting_the_free_cores() {
        let mut core = core_with_a_sixteen_core_network_worker();
        let three_core_builds = fleet_averaging_three_cores();

        assert_eq!(core.free_build_slots("net", &three_core_builds), 5);
        core.pool.set_job_limit("net", &JobKind::Build, 2);
        assert_eq!(core.free_build_slots("net", &three_core_builds), 2);
    }

    #[test]
    fn round_robin_grants_every_build_slot_regardless_of_free_cores() {
        let mut core = core_with_a_sixteen_core_network_worker();
        core.policy = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::RoundRobin);
        let three_core_builds = fleet_averaging_three_cores();

        core.pool.set_job_limit("net", &JobKind::Build, 12);
        assert_eq!(core.free_build_slots("net", &three_core_builds), 12);
    }

    #[test]
    fn unknown_worker_gets_no_project_access_and_no_capabilities() {
        let core = core_with_a_128_gb_worker();
        let (authorized, caps) = core.auth_and_caps("w9");
        assert!(!authorized.contains(&ProjectId::now_v7()));
        assert!(caps.is_none());
    }

    #[test]
    fn a_burst_of_heavy_builds_stops_at_the_ram_of_the_worker() {
        let mut core = core_with_a_128_gb_worker();
        for _ in 0..3 {
            pending_heavy_build(&mut core, 50_000);
        }

        let first = assigned_build(&mut core, "w1").expect("an idle worker takes a build");
        assert!(assigned_build(&mut core, "w1").is_some());
        assert!(
            assigned_build(&mut core, "w1").is_none(),
            "a third build would overcommit the worker before its free RAM shows any load"
        );

        core.pool.release_job("w1", &first);
        assert!(assigned_build(&mut core, "w1").is_some());
    }

    #[test]
    fn a_held_heavy_build_keeps_its_ram_free_of_later_small_builds() {
        let mut core = core_with_a_128_gb_worker();
        pending_heavy_build(&mut core, 50_000);
        pending_heavy_build(&mut core, 50_000);
        let running = assigned_build(&mut core, "w1").expect("an idle worker takes a build");
        assert!(assigned_build(&mut core, "w1").is_some());

        let heavy = pending_build(&mut core, 60_000, |job| job.prioritized = true);
        let small = pending_heavy_build(&mut core, 10_000);
        assert_eq!(assigned_build(&mut core, "w1"), Some(small));

        pending_heavy_build(&mut core, 10_000);
        assert!(
            assigned_build(&mut core, "w1").is_none(),
            "a small build fitting the unreserved RAM must leave the RAM of the held build free"
        );

        core.pool.release_job("w1", &running);
        assert_eq!(assigned_build(&mut core, "w1"), Some(heavy));
    }

    #[test]
    fn a_briefly_held_build_leaves_the_ram_to_small_builds() {
        let mut core = core_with_a_128_gb_worker();
        pending_heavy_build(&mut core, 50_000);
        pending_heavy_build(&mut core, 50_000);
        assert!(assigned_build(&mut core, "w1").is_some());
        assert!(assigned_build(&mut core, "w1").is_some());

        pending_heavy_build(&mut core, 60_000);
        for _ in 0..2 {
            let small = pending_heavy_build(&mut core, 10_000);
            assert_eq!(assigned_build(&mut core, "w1"), Some(small));
        }
    }

    #[test]
    fn a_build_held_past_the_wait_keeps_its_ram_free() {
        let mut core = core_with_a_128_gb_worker();
        pending_heavy_build(&mut core, 50_000);
        pending_heavy_build(&mut core, 50_000);
        assert!(assigned_build(&mut core, "w1").is_some());
        assert!(assigned_build(&mut core, "w1").is_some());

        let wait = gradient_pool::score::weights::HELD_BUILD_RESERVES_RAM_AFTER_SECS;
        pending_build(&mut core, 60_000, |job| {
            job.ready_at -= chrono::Duration::seconds(wait);
        });
        let small = pending_heavy_build(&mut core, 10_000);
        assert_eq!(assigned_build(&mut core, "w1"), Some(small));

        pending_heavy_build(&mut core, 10_000);
        assert!(assigned_build(&mut core, "w1").is_none());
    }

    #[test]
    fn a_build_lost_with_its_worker_is_requeued_with_its_observed_peak() {
        let mut core = core_with_a_128_gb_worker();
        let build = pending_heavy_build(&mut core, 2_000);
        assert_eq!(assigned_build(&mut core, "w1"), Some(build.clone()));
        core.pool
            .observe_build_ram("w1", Some(vec![(build.clone(), 70_000)]));

        let gone = core.unregister("w1", Duration::ZERO, &HashSet::new());
        let unreclaimed = core.tracker.take_unreclaimed(Instant::now());
        core.return_unreclaimed(&unreclaimed);

        assert_eq!(gone.observed_peak_ram_mb.get(&build), Some(&70_000));
        let requeued = core.tracker.pending_job(&build).expect("requeued");
        assert!(
            matches!(
                requeued.ram_need_at(1, false),
                gradient_pool::score::RamNeed::Predicted(mb) if mb >= 70_000
            ),
            "the requeued build reserves at least its observed peak"
        );
    }

    #[test]
    fn a_build_lost_with_its_worker_keeps_observed_peak_ram_at_most_the_advertised_total_ram_even_when_progress_claimed_more()
     {
        let mut core = core_with_a_128_gb_worker();
        let build = pending_heavy_build(&mut core, 2_000);
        assert_eq!(assigned_build(&mut core, "w1"), Some(build.clone()));
        core.pool
            .observe_build_ram("w1", Some(vec![(build.clone(), 9_000_000)]));

        let gone = core.unregister("w1", Duration::ZERO, &HashSet::new());

        assert_eq!(
            gone.observed_peak_ram_mb.get(&build),
            Some(&128_000),
            "The peak RAM of the lost build can't exceed the RAM that the worker reported."
        );
    }

    #[test]
    fn a_build_restored_before_the_first_instance_snapshot_reserves_cores_once_it_arrives() {
        let mut core = core_with_a_128_gb_worker();
        core.update_capabilities("w1", sixteen_core_profile());
        core.pool.set_reclaims_jobs("w1", true);
        pending_heavy_build(&mut core, 2_000);
        let assignment = fill_one_build_slot(&mut core, "w1", &fleet_averaging_three_cores())
            .expect("the build is assigned");
        core.unregister("w1", Duration::from_secs(60), &HashSet::new());
        core.latest_instance_snapshot = Arc::default();
        let caps = GradientCapabilities {
            build: true,
            ..GradientCapabilities::default()
        };
        core.pool
            .register("w1".into(), caps, ProjectAccess::AllProjects, port().0);
        let taken = core
            .tracker
            .take_reclaimable("w1", &[assignment.assignment_id()]);
        core.restore("w1", taken.reattached);
        core.update_capabilities("w1", sixteen_core_profile());
        assert_eq!(parallel_builds_and_millicores(&core, "w1"), Some((1, 0)));

        core.set_instance_snapshot_recompute_cpu(&fleet_averaging_three_cores());

        assert_eq!(
            parallel_builds_and_millicores(&core, "w1"),
            Some((1, 3_000))
        );
    }

    #[test]
    fn reclaimed_running_build_keeps_its_core_reservation() {
        use gradient_pool::score::Windowed;
        let mut core = core_with_a_128_gb_worker();
        let sixteen_cores = || gradient_pool::WorkerProfile {
            architectures: vec!["x86_64-linux".into()],
            max_concurrent_builds: 32,
            cpu_count: 16,
            ram_total_mb: 128_000,
            ..Default::default()
        };
        core.pool.update_capabilities("w1", sixteen_cores());
        core.pool.set_reclaims_jobs("w1", true);
        pending_heavy_build(&mut core, 2_000);
        let over_a_day = |mean| Windowed {
            w24h: Some(mean),
            ..Windowed::default()
        };
        let fleet_averaging_three_cores = InstanceContext {
            cpu_time_ms: over_a_day(90_000.0),
            build_time_ms: over_a_day(30_000.0),
            ..InstanceContext::default()
        };
        let running_build_millicores = |core: &SchedulerCore| {
            core.pool
                .metrics_for("w1")
                .map(|m| m.running_build_millicores)
        };
        let assignment = fill_one_build_slot(&mut core, "w1", &fleet_averaging_three_cores)
            .expect("the build is assigned");
        assert_eq!(running_build_millicores(&core), Some(3_000));

        core.unregister("w1", Duration::from_secs(60), &HashSet::new());
        let caps = GradientCapabilities {
            build: true,
            ..GradientCapabilities::default()
        };
        core.pool
            .register("w1".into(), caps, ProjectAccess::AllProjects, port().0);
        let taken = core
            .tracker
            .take_reclaimable("w1", &[assignment.assignment_id()]);
        core.restore("w1", taken.reattached);
        core.update_capabilities("w1", sixteen_cores());

        assert_eq!(running_build_millicores(&core), Some(3_000));
    }

    #[test]
    fn worker_reconnect_keeps_ram_reservation() {
        let mut core = core_with_a_128_gb_worker();
        let two_cores = || gradient_pool::WorkerProfile {
            architectures: vec!["x86_64-linux".into()],
            max_concurrent_builds: 32,
            cpu_count: 2,
            ram_total_mb: 128_000,
            ..Default::default()
        };
        core.pool.update_capabilities("w1", two_cores());
        core.pool.set_reclaims_jobs("w1", true);
        pending_build(&mut core, 8_000, |job| {
            job.estimate.ram = Some(gradient_pool::estimate::LogCurve {
                at_reference: 8_000f64.ln(),
                core_effect: gradient_pool::estimate::CoreEffect::Exponent(1.0),
                ..Default::default()
            });
        });
        let reserved_ram_mb =
            |core: &SchedulerCore| core.pool.metrics_for("w1").map(|m| m.ram_reserved_mb);
        let assignment = fill_one_build_slot(&mut core, "w1", &InstanceContext::default())
            .expect("the build is assigned");
        assert_eq!(reserved_ram_mb(&core), Some(1_000));

        core.unregister("w1", Duration::from_secs(60), &HashSet::new());
        core.pool.register(
            "w1".into(),
            build_capabilities(),
            ProjectAccess::AllProjects,
            port().0,
        );
        let taken = core
            .tracker
            .take_reclaimable("w1", &[assignment.assignment_id()]);
        core.restore("w1", taken.reattached);
        core.update_capabilities("w1", two_cores());

        assert_eq!(reserved_ram_mb(&core), Some(1_000));
    }

    #[test]
    fn a_reattached_exec_job_holds_its_devices_before_the_inventory_arrives() {
        use gradient_types::exec::{DeviceRequest, ExecSpec};
        use gradient_wire::types::{DeviceClass, ExecInventory};
        let mut core = core_with_a_128_gb_worker();
        let exec_worker = GradientCapabilities {
            exec: true,
            ..GradientCapabilities::default()
        };
        core.pool
            .replace_worker_authorization("w1", ProjectAccess::AllProjects, exec_worker);
        let job = crate::test_jobs::exec_job(ExecSpec {
            devices: vec![DeviceRequest {
                name: "gpu:h100".into(),
                count: 4,
            }],
            ..ExecSpec::default()
        });
        let job_id = crate::jobs::exec_job_key(job.exec_job);

        core.restore(
            "w1",
            vec![Reattached::single(
                job_id,
                DispatchedJobId::now_v7(),
                PendingJob::Exec(Box::new(job)),
            )],
        );
        core.pool.update_exec_inventory(
            "w1",
            Some(ExecInventory {
                devices: vec![DeviceClass {
                    name: "gpu:h100".into(),
                    total: 8,
                    free: 8,
                }],
                ..ExecInventory::default()
            }),
        );

        let free = core
            .pool
            .worker_caps("w1")
            .and_then(|caps| caps.exec)
            .map(|exec| exec.devices[0].free);
        assert_eq!(free, Some(4));
    }

    #[test]
    fn a_reattached_job_keeps_the_time_of_its_assignment() {
        let mut core = core_with_a_128_gb_worker();
        let job = crate::test_jobs::build_job(
            EvaluationId::now_v7(),
            ProjectId::now_v7(),
            DerivationBuildId::now_v7(),
        );
        let assigned_at = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let assignment_id = DispatchedJobId::new(uuid::Uuid::new_v7(uuid::Timestamp::from_unix(
            uuid::NoContext,
            1_700_000_000,
            0,
        )));

        core.restore(
            "w1",
            vec![Reattached::single(
                "build:a".into(),
                assignment_id,
                PendingJob::Compute(job),
            )],
        );

        let running: Vec<RunningJob> = core
            .pool
            .connected_workers()
            .flat_map(|(_, worker)| running_jobs_with_expected_work(worker))
            .collect();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].assigned_at, assigned_at.naive_utc());
    }

    #[tokio::test]
    async fn handling_a_message_records_its_time_under_the_variant_name() {
        let stats = MinuteStats::default();
        let msg = SchedulerMsg::ReOffer;
        assert_eq!(msg.variant_name(), "ReOffer");
        handle_message(&mut core_with_a_128_gb_worker(), msg, &stats)
            .await
            .unwrap();
        assert_eq!(count_of(&stats, metric::SCHEDULER_MESSAGE_MS, "ReOffer"), 1);
    }

    #[tokio::test]
    async fn three_messages_that_request_a_fill_run_one_fill() {
        let stats: &'static MinuteStats = Box::leak(Box::default());
        let (core, _) = Actor::spawn(
            None,
            CoreActor,
            CoreArgs {
                policy: gradient_pool::score::policy_for(
                    gradient_types::ScoringPolicy::ResourceAware,
                ),
                job_policy: Arc::new(gradient_pool::EveryJobAllowed),
                minute_stats: stats,
                input_waits: InputWaits::default(),
                server_draining: Draining::default(),
            },
        )
        .await
        .unwrap();
        let (assignment_sender, mut assignments) = tokio::sync::mpsc::unbounded_channel();
        let registered = ractor::call!(core, |reply| SchedulerMsg::Register(
            Registration {
                worker: "w1".into(),
                capabilities: GradientCapabilities {
                    build: true,
                    ..GradientCapabilities::default()
                },
                project_access: ProjectAccess::AllProjects,
                session: port().0,
                active: Vec::new(),
                reclaims_jobs: false,
                protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
                held_jobs_wait_deadline: Instant::now(),
                is_new_worker_connection: true,
                proxy_worker_id: None,
                manages_workers: false,
                assignment_sender,
            },
            reply
        ))
        .unwrap();
        assert!(registered.is_some());
        ractor::call!(core, |reply| SchedulerMsg::UpdateCapabilities {
            worker: "w1".into(),
            caps: gradient_pool::WorkerProfile {
                architectures: vec!["x86_64-linux".into()],
                max_concurrent_builds: 32,
                ram_total_mb: 128_000,
                ..Default::default()
            },
            reply,
        })
        .unwrap();
        ractor::call!(core, |reply| SchedulerMsg::UpdateMetrics {
            worker: "w1".into(),
            metrics: WorkerMetrics {
                cpu_usage_pct: 0.0,
                ram_free_mb: 118_000,
                disk_speed_mbps: None,
                upload_speed_mbps: None,
                download_speed_mbps: None,
                build_peak_ram_mb: None,
                running_build_cpu_ram_samples: None,
                disk_space: None,
                exits_at: None,
                exec: None,
            },
            reply,
        })
        .unwrap();
        core.cast(SchedulerMsg::UpdateJobLimit {
            worker: "w1".into(),
            kind: JobKind::Build,
            limit: 128,
        })
        .unwrap();
        ractor::call!(core, |reply| SchedulerMsg::BumpRescore { reply }).unwrap();
        let fills_before = count_of(stats, metric::SCHEDULER_MESSAGE_MS, "AssignPendingJobs");

        let mut replies = Vec::new();
        let mut job_ids = Vec::new();
        for _ in 0..3 {
            let build = build_job(
                EvaluationId::now_v7(),
                ProjectId::now_v7(),
                DerivationBuildId::now_v7(),
            );
            let key = build.job_key();
            job_ids.push(key.clone());
            let (reply, replied) = ractor::concurrency::oneshot();
            replies.push(replied);
            core.cast(SchedulerMsg::EnqueueMany {
                entries: vec![EnqueueManyEntry {
                    key,
                    job: PendingJob::Compute(build),
                    member_of: None,
                }],
                withdraw_job_ids: Vec::new(),
                reply: reply.into(),
            })
            .unwrap();
        }
        for replied in replies {
            replied.await.unwrap();
        }
        ractor::call!(core, |reply| SchedulerMsg::BumpRescore { reply }).unwrap();

        assert_eq!(
            count_of(stats, metric::SCHEDULER_MESSAGE_MS, "AssignPendingJobs") - fills_before,
            1
        );
        let mut assigned = received(&mut assignments);
        assigned.sort();
        job_ids.sort();
        assert_eq!(assigned, job_ids);
        core.stop(None);
    }

    #[derive(Debug, Clone)]
    enum TransferStep {
        Occupy(usize, usize),
        EnterStage(usize, usize, BuildStage),
        Release(usize, usize),
    }

    fn sort_expected_uploads(uploads: &mut [gradient_pool::score::ExpectedUpload]) {
        uploads.sort_by(|a, b| {
            let key = |u: &gradient_pool::score::ExpectedUpload| {
                (u.compressed_bytes, u.is_chain_step, u.prioritized)
            };
            a.starts_in_secs
                .total_cmp(&b.starts_in_secs)
                .then_with(|| key(a).cmp(&key(b)))
        });
    }

    fn storage_backlog_by_scan(
        core: &SchedulerCore,
        now: Instant,
    ) -> (u64, [u32; 2], Vec<gradient_pool::score::ExpectedUpload>) {
        let large = |bytes: Option<u64>| {
            bytes.filter(|b| *b > gradient_pool::score::weights::SMALL_TRANSFER_BYTES)
        };
        let (mut download_bytes, mut expected_downloads) = (0, [0; 2]);
        let mut uploads = Vec::new();
        for (job_id, stage) in core.pool.fleet_job_stages() {
            let Some(job) = core.tracker.active_build_job(job_id) else {
                continue;
            };
            if matches!(stage, None | Some(BuildStage::Prefetch)) && !job.substitute {
                let missing = large(core.tracker.active_job_missing_nar_size(job_id));
                download_bytes += missing.unwrap_or(0);
                let counted = missing.is_some() && !job.chain.is_chain_step;
                expected_downloads[0] += u32::from(counted);
                expected_downloads[1] += u32::from(counted && job.prioritized);
            }
            let starts_in_secs = if stage == Some(BuildStage::Upload) {
                Some(0.0)
            } else {
                core.tracker
                    .active_job_upload_expected_at(job_id)
                    .and_then(|at| match at.checked_duration_since(now) {
                        Some(ahead) => Some(ahead.as_secs_f64()),
                        None => (now.duration_since(at) <= Duration::from_secs(20)).then_some(0.0),
                    })
            };
            if let (Some(starts_in_secs), Some(compressed_bytes)) =
                (starts_in_secs, large(job.estimate.output_nar_bytes))
            {
                uploads.push(gradient_pool::score::ExpectedUpload {
                    starts_in_secs,
                    stored_in_secs: starts_in_secs,
                    compressed_bytes,
                    is_chain_step: job.chain.is_chain_step,
                    prioritized: job.prioritized,
                });
            }
        }
        sort_expected_uploads(&mut uploads);
        (download_bytes, expected_downloads, uploads)
    }

    fn storage_backlog_counted(
        core: &SchedulerCore,
        now: Instant,
    ) -> (f64, [u32; 2], Vec<gradient_pool::score::ExpectedUpload>) {
        let mut backlog = gradient_pool::score::StorageBacklog::default();
        core.transfers
            .fill_backlog(&mut backlog, now, &InstanceContext::default());
        sort_expected_uploads(&mut backlog.expected_uploads);
        let downloads = [backlog.expected_downloads, backlog.prioritized_downloads];
        (backlog.download_secs, downloads, backlog.expected_uploads)
    }

    #[test]
    fn live_transfer_totals_equal_a_full_recount_after_every_step() {
        use proptest::prelude::*;
        let job = 0..6_usize;
        let worker = 0..4_usize;
        let step = prop_oneof![
            (worker.clone(), job.clone()).prop_map(|(w, j)| TransferStep::Occupy(w, j)),
            (
                worker.clone(),
                job.clone(),
                prop_oneof![
                    Just(BuildStage::Prefetch),
                    Just(BuildStage::Build),
                    Just(BuildStage::Upload)
                ]
            )
                .prop_map(|(w, j, stage)| TransferStep::EnterStage(w, j, stage)),
            (worker, job).prop_map(|(w, j)| TransferStep::Release(w, j)),
        ];
        let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig::with_cases(100));
        runner
            .run(&proptest::collection::vec(step, 1..40), |steps| {
                let workers = ["w1", "w2", "w3", "w4"];
                let mut core = core_with_a_128_gb_worker();
                for worker in &workers[1..] {
                    core.pool.register(
                        (*worker).into(),
                        GradientCapabilities {
                            build: true,
                            ..GradientCapabilities::default()
                        },
                        ProjectAccess::AllProjects,
                        port().0,
                    );
                }
                let _assignments = assignment_channel(&mut core, "w1");
                let job_ids: Vec<String> = (0..6_u64)
                    .map(|index| {
                        pending_build(&mut core, 1_000, |job| {
                            let nar_size = if index % 2 == 0 { 100 } else { 5 << 20 };
                            job.shared_direct_input_store_paths_with_probe_words_and_nar_sizes = [
                                crate::missing_download_paths::StorePathNode::without_references(
                                    None, nar_size,
                                ),
                            ]
                            .into();
                            job.estimate.output_nar_bytes = [None, Some(100), Some(5 << 20)]
                                [usize::try_from(index % 3).unwrap()];
                            job.substitute = index % 4 == 1;
                            job.chain.is_chain_step = index % 5 == 0;
                            job.prioritized = index % 3 == 1;
                        })
                    })
                    .collect();
                fill(&mut core);
                for step in steps {
                    match step {
                        TransferStep::Occupy(w, j) => {
                            let job = core.tracker.active_job(&job_ids[j]).cloned().unwrap();
                            let ram_need = job.ram_need_with(None, false);
                            core.occupy(workers[w], &job_ids[j], &job, ram_need, false, None);
                        }
                        TransferStep::EnterStage(w, j, stage) => {
                            core.enter_stage(workers[w], &job_ids[j], stage);
                        }
                        TransferStep::Release(w, j) => {
                            core.release_job(workers[w], &job_ids[j]);
                        }
                    }
                    let now = Instant::now();
                    let (download_bytes, expected_downloads, uploads) =
                        storage_backlog_by_scan(&core, now);
                    prop_assert_eq!(
                        storage_backlog_counted(&core, now),
                        (
                            InstanceContext::default().download_storage_secs(download_bytes),
                            expected_downloads,
                            uploads
                        )
                    );
                }
                Ok(())
            })
            .unwrap();
    }

    fn worker_with_signals(
        core: &mut SchedulerCore,
        worker: &str,
        capabilities: GradientCapabilities,
        access: ProjectAccess,
        profile: gradient_pool::WorkerProfile,
    ) -> tokio::sync::mpsc::UnboundedReceiver<SessionSignal> {
        let (session, signals) = port();
        core.pool
            .register(worker.into(), capabilities, access, session);
        core.pool
            .set_worker_protocol_version(worker, *gradient_wire::PROTO_VERSIONS.end());
        core.update_capabilities(worker, profile);
        set_all_job_limits(core, worker);
        signals
    }

    fn build_capabilities() -> GradientCapabilities {
        GradientCapabilities {
            build: true,
            ..GradientCapabilities::default()
        }
    }

    fn x86_profile() -> gradient_pool::WorkerProfile {
        gradient_pool::WorkerProfile {
            architectures: vec!["x86_64-linux".into()],
            max_concurrent_builds: 32,
            ram_total_mb: 128_000,
            ..Default::default()
        }
    }

    fn signals(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<SessionSignal>,
    ) -> Vec<SessionSignal> {
        std::iter::from_fn(|| receiver.try_recv().ok()).collect()
    }

    fn build_demand(ready: u32) -> SessionSignal {
        SessionSignal::SendJobDemand {
            kind: JobKind::Build,
            ready,
        }
    }

    fn pending_builds_of(core: &mut SchedulerCore, project: ProjectId, count: usize) {
        for _ in 0..count {
            let shared_build = DerivationBuildId::now_v7();
            core.tracker.add_pending(
                crate::jobs::build_job_key(shared_build),
                PendingJob::Compute(build_job(EvaluationId::now_v7(), project, shared_build)),
            );
        }
    }

    #[test]
    fn should_send_demand_on_zero_crossing_and_quarter_steps() {
        assert!(should_send_demand(0, 1));
        assert!(should_send_demand(5, 0));
        assert!(!should_send_demand(100, 110));
        assert!(should_send_demand(100, 125));
        assert!(should_send_demand(100, 75));
        assert!(!should_send_demand(7, 7));
    }

    #[test]
    fn revoking_project_access_lowers_the_eligible_count_and_the_job_demand() {
        let mut core = core_with_a_128_gb_worker();
        let project = ProjectId::now_v7();
        let mut received = worker_with_signals(
            &mut core,
            "w2",
            build_capabilities(),
            ProjectAccess::OnlyListedProjects(HashSet::from([project])),
            x86_profile(),
        );
        pending_builds_of(&mut core, project, 3);
        fill(&mut core);
        assert_eq!(signals(&mut received), [build_demand(3)]);

        core.replace_worker_authorization(
            "w2",
            ProjectAccess::no_project_access(),
            build_capabilities(),
        );
        fill(&mut core);

        assert_eq!(
            core.tracker
                .count_eligible_queued_jobs("w2", &JobKind::Build),
            0
        );
        assert_eq!(signals(&mut received), [build_demand(0)]);
    }

    #[test]
    fn build_demand_is_capped_at_the_free_cores_and_flake_demand_is_not() {
        let mut core = core_with_a_128_gb_worker();
        let builds_and_evaluations = GradientCapabilities {
            build: true,
            eval: true,
            network: true,
            ..GradientCapabilities::default()
        };
        let mut received = worker_with_signals(
            &mut core,
            "net",
            builds_and_evaluations,
            ProjectAccess::AllProjects,
            sixteen_core_profile(),
        );
        core.latest_instance_snapshot = Arc::new(fleet_averaging_three_cores());
        core.pool
            .assign_job("net", "build:running", JobKind::Build, 0, 10_000, None);
        core.pool
            .enter_stage("net", "build:running", BuildStage::Build);
        for _ in 0..50 {
            pending_heavy_build(&mut core, 1_000);
            let evaluation = PendingJob::Eval(crate::test_jobs::eval_job(ProjectId::now_v7()));
            core.tracker.add_pending(evaluation.job_key(), evaluation);
        }

        fill(&mut core);

        assert_eq!(
            signals(&mut received),
            [
                build_demand(2),
                SessionSignal::SendJobDemand {
                    kind: JobKind::Flake,
                    ready: 50
                }
            ]
        );
    }

    #[test]
    fn a_pending_cluster_adds_its_seats_to_the_demand_of_a_worker_without_free_limit() {
        let mut core = core_with_a_128_gb_worker();
        let mut received = worker_with_signals(
            &mut core,
            "w2",
            build_capabilities(),
            ProjectAccess::AllProjects,
            x86_profile(),
        );
        core.pool.set_job_limit("w2", &JobKind::Build, 0);
        add_ready_cluster(&mut core, 2);

        fill(&mut core);

        assert_eq!(signals(&mut received), [build_demand(2)]);
    }

    #[test]
    fn a_cancelled_drain_resends_the_job_demand() {
        let mut core = core_with_a_128_gb_worker();
        let mut received = worker_with_signals(
            &mut core,
            "w2",
            build_capabilities(),
            ProjectAccess::AllProjects,
            x86_profile(),
        );
        pending_builds_of(&mut core, ProjectId::now_v7(), 3);
        fill(&mut core);
        core.pool.mark_draining("w2");
        fill(&mut core);
        assert_eq!(signals(&mut received), [build_demand(3)]);

        core.cancel_worker_drain("w2");
        fill(&mut core);

        assert_eq!(
            signals(&mut received),
            [SessionSignal::DrainCancelled, build_demand(3)]
        );
    }

    fn fleet_with_full_build_slots(
        slots_per_worker: u32,
    ) -> (
        SchedulerCore,
        Vec<(
            String,
            tokio::sync::mpsc::UnboundedReceiver<AssignmentMessage>,
        )>,
    ) {
        let mut core = core_with_a_128_gb_worker();
        core.pool.unregister("w1");
        let workers: Vec<_> = (0..16)
            .map(|index| {
                let worker = format!("w{index:02}");
                core.pool.register(
                    worker.clone(),
                    build_capabilities(),
                    ProjectAccess::AllProjects,
                    port().0,
                );
                core.update_capabilities(
                    &worker,
                    gradient_pool::WorkerProfile {
                        architectures: vec!["x86_64-linux".into()],
                        max_concurrent_builds: slots_per_worker,
                        ram_total_mb: 128_000,
                        ..Default::default()
                    },
                );
                core.pool
                    .set_job_limit(&worker, &JobKind::Build, slots_per_worker);
                let receiver = assignment_channel(&mut core, &worker);
                (worker, receiver)
            })
            .collect();
        for _ in 0..16 * slots_per_worker + 64 {
            pending_heavy_build(&mut core, 1_000);
        }
        while fill(&mut core) {}
        (core, workers)
    }

    fn fastest_fill_after_one_finished_build(slots_per_worker: u32) -> Duration {
        let (mut core, mut workers) = fleet_with_full_build_slots(slots_per_worker);
        let mut running: Vec<Vec<String>> = workers
            .iter_mut()
            .map(|(_, receiver)| received(receiver))
            .collect();
        (0..4)
            .map(|_| {
                let mut spent = Duration::ZERO;
                for (index, (worker, receiver)) in workers.iter_mut().enumerate() {
                    let finished = running[index].remove(0);
                    core.release_job(worker, &finished);
                    core.tracker.remove_active(&finished);
                    let started = Instant::now();
                    core.fill_requested_workers();
                    spent += started.elapsed();
                    let assigned = received(receiver);
                    assert_eq!(assigned.len(), 1);
                    running[index].extend(assigned);
                }
                spent
            })
            .min()
            .unwrap()
    }

    #[test]
    fn a_fill_costs_the_same_with_eight_and_with_one_hundred_twenty_eight_running_builds_per_worker()
     {
        let few = fastest_fill_after_one_finished_build(8);
        let many = fastest_fill_after_one_finished_build(128);
        assert!(
            many.as_secs_f64() <= 3.0 * few.as_secs_f64(),
            "16 fills took {few:?} with 8 and {many:?} with 128 running builds per worker"
        );
    }

    fn uncached_100_mb_input_paths(
        count: usize,
    ) -> Arc<[Arc<crate::missing_download_paths::StorePathNode>]> {
        (0..count)
            .map(|_| {
                crate::missing_download_paths::StorePathNode::without_references(None, 100_000_000)
            })
            .collect()
    }

    fn make_test_fleet(base_time: chrono::NaiveDateTime) -> SchedulerCore {
        let mut core = core_with_a_128_gb_worker();
        core.pool.unregister("w1");
        for index in 0..16 {
            let worker = format!("w{index:02}");
            core.pool.register(
                worker.clone(),
                build_capabilities(),
                ProjectAccess::AllProjects,
                port().0,
            );
            core.update_capabilities(
                &worker,
                gradient_pool::WorkerProfile {
                    architectures: vec!["x86_64-linux".into()],
                    max_concurrent_builds: 8,
                    ram_total_mb: 128_000,
                    ..Default::default()
                },
            );
            core.pool.set_job_limit(&worker, &JobKind::Build, 8);
        }
        let evaluation = EvaluationId::new(uuid::Uuid::from_u128(1));
        let project = ProjectId::new(uuid::Uuid::from_u128(1));
        for index in 0..600_u64 {
            let shared_build = DerivationBuildId::new(uuid::Uuid::from_u128(u128::from(index + 1)));
            let mut job = build_job(evaluation, project, shared_build);
            job.derivation = DerivationId::new(uuid::Uuid::from_u128(u128::from(index + 1)));
            job.estimate = gradient_pool::score::BuildEstimate::fixed(Some(1_000), None, 1);
            job.ready_at = base_time
                + chrono::Duration::milliseconds(i64::try_from(index).expect("small index"));
            job.queued_at = job.ready_at;
            job.shared_direct_input_store_paths_with_probe_words_and_nar_sizes =
                uncached_100_mb_input_paths(if index >= 100 && index % 50 == 0 {
                    0
                } else {
                    10
                });
            let job_id = crate::jobs::build_job_key(shared_build);
            core.tracker.add_pending(job_id, PendingJob::Compute(job));
        }
        core
    }

    #[test]
    fn a_full_fill_assigns_what_it_assigned_before() {
        let base_time = gradient_types::now() - chrono::Duration::minutes(10);
        let mut core = make_test_fleet(base_time);

        let assigned_ids: Vec<String> = core
            .assign_pending_jobs("w00", &InstanceContext::default())
            .into_iter()
            .map(|assignment| assignment.job_id().to_owned())
            .collect();

        let base_commit_ids: Vec<String> = (100..=450_u128)
            .step_by(50)
            .map(|index| {
                crate::jobs::build_job_key(DerivationBuildId::new(uuid::Uuid::from_u128(index + 1)))
            })
            .collect();
        assert_eq!(
            crate::jobs::max_pending_jobs_to_score(MAX_JOBS_PER_WORKER_PER_FILL),
            crate::jobs::MAX_SCORED_JOBS_PER_REQUEST
        );
        assert_eq!(assigned_ids, base_commit_ids);
    }

    #[test]
    fn a_single_slot_fill_takes_the_best_of_the_first_window() {
        let mut core = core_with_a_128_gb_worker();
        core.pool.set_job_limit("w1", &JobKind::Build, 1);
        let project = ProjectId::now_v7();
        let evaluation = EvaluationId::now_v7();
        let base_time = gradient_types::now() - chrono::Duration::minutes(5);
        let mut job_ids = Vec::with_capacity(200);
        for index in 0..200_usize {
            let missing_inputs = match index {
                30 => 5,
                64 => 2,
                100 => 0,
                _ => 10,
            };
            let job_id = pending_build(&mut core, 1_000, |job| {
                job.project_id = project;
                job.evaluation_id = evaluation;
                job.ready_at = base_time
                    + chrono::Duration::milliseconds(i64::try_from(index).expect("small index"));
                job.queued_at = job.ready_at;
                job.shared_direct_input_store_paths_with_probe_words_and_nar_sizes =
                    uncached_100_mb_input_paths(missing_inputs);
            });
            job_ids.push(job_id);
        }

        let first = core.assign_pending_jobs("w1", &InstanceContext::default());
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].job_id(), job_ids[30]);

        core.release_job("w1", &job_ids[30]);
        core.tracker.remove_active(&job_ids[30]);

        let second = core.assign_pending_jobs("w1", &InstanceContext::default());
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].job_id(), job_ids[64]);

        core.release_job("w1", &job_ids[64]);
        core.tracker.remove_active(&job_ids[64]);
        core.pool.set_job_limit("w1", &JobKind::Build, 2);

        let third = core.assign_pending_jobs("w1", &InstanceContext::default());
        assert_eq!(third.len(), 2);
        assert_eq!(third[0].job_id(), job_ids[100]);
    }

    #[test]
    fn an_old_protocol_worker_gets_one_job_per_request_and_no_demand_or_early_assignment() {
        let mut core = core_with_a_128_gb_worker();
        core.pool.mark_draining("w1");
        let (tx, mut received_signals) = tokio::sync::mpsc::unbounded_channel();
        core.pool.register(
            "w2".to_owned(),
            build_capabilities(),
            ProjectAccess::AllProjects,
            Arc::new(tx),
        );
        core.update_capabilities("w2", x86_profile());
        core.pool
            .set_worker_protocol_version("w2", gradient_wire::MIN_WORKER_PROTO_VERSION);
        let mut assignments = assignment_channel(&mut core, "w2");

        let project = ProjectId::now_v7();
        pending_builds_of(&mut core, project, 2);

        // No JobLimit and no RequestJob yet: nothing assigned and no JobDemand sent.
        fill(&mut core);
        assert!(received(&mut assignments).is_empty());
        assert!(signals(&mut received_signals).is_empty());

        // Input fetches work on pre-v75 workers without a pending RequestJob(Build).
        assert!(core.pool.has_free_build_slot("w2"));

        // One RequestJob grants exactly one build assignment, even with 2 pending.
        assert!(
            core.pool
                .record_old_worker_request("w2", JobKind::Build, Instant::now())
        );
        // Assigning an input fetch does not consume the worker's open RequestJob(Build).
        core.pool.assign_input_fetch_job("w2", "input-fetch:1");
        assert_eq!(core.pool.remaining_capacity("w2", &JobKind::Build), 1);
        core.pool.release_job("w2", "input-fetch:1");

        fill(&mut core);
        assert_eq!(received(&mut assignments).len(), 1);
        assert_eq!(core.pool.remaining_capacity("w2", &JobKind::Build), 0);
        assert!(signals(&mut received_signals).is_empty());

        // Another RequestJob grants the second build, and early assignment skips pre-v75 workers.
        assert!(
            core.pool
                .record_old_worker_request("w2", JobKind::Build, Instant::now())
        );
        let early_build = PendingJob::Compute(build_job(
            EvaluationId::now_v7(),
            project,
            DerivationBuildId::now_v7(),
        ));
        assert!(
            core.pick_worker_for_uploading_input("w2", "early-job", &early_build)
                .is_none(),
            "pre-v75 workers must not receive early assignments"
        );
        fill(&mut core);
        assert_eq!(received(&mut assignments).len(), 1);
        assert!(signals(&mut received_signals).is_empty());
    }

    #[test]
    fn an_old_protocol_worker_request_expires_after_the_timeout() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker = gradient_pool::worker_state::TypedWorker::new(
            build_capabilities(),
            ProjectAccess::AllProjects,
            Arc::new(tx),
        );
        worker.max_concurrent_builds = 4;
        worker.protocol_version = gradient_wire::MIN_WORKER_PROTO_VERSION;
        let start = Instant::now();
        worker.job_kind_requested_at.insert(JobKind::Build, start);

        assert_eq!(worker.remaining_capacity_at(&JobKind::Build, start), 1);
        assert_eq!(
            worker.remaining_capacity_at(
                &JobKind::Build,
                start + gradient_pool::worker_state::OLD_WORKER_REQUEST_JOB_TIMEOUT,
            ),
            1
        );
        assert_eq!(
            worker.remaining_capacity_at(
                &JobKind::Build,
                start
                    + gradient_pool::worker_state::OLD_WORKER_REQUEST_JOB_TIMEOUT
                    + std::time::Duration::from_secs(1),
            ),
            0
        );
    }

    fn run_build_until_finished(
        core: &mut SchedulerCore,
        workers: &[(&str, u64)],
        needed_mb: u64,
    ) -> (Vec<(String, u32)>, bool) {
        let mut kills = Vec::new();
        let mut attempts = Vec::new();
        loop {
            let Some((worker, free_mb, taken)) = workers.iter().find_map(|(worker, free_mb)| {
                let taken = fill_one_build_slot(core, worker, &InstanceContext::default())?;
                Some((*worker, *free_mb, taken))
            }) else {
                return (attempts, false);
            };
            let choice = taken.assignment_record.choice.clone().expect("a build");
            attempts.push((worker.to_owned(), choice.cores));
            if needed_mb <= free_mb {
                return (attempts, true);
            }
            core.pool.release_job(worker, taken.job_id());
            let mut job = core
                .tracker
                .remove_active(taken.job_id())
                .expect("the build ran");
            let kill = AttemptKilledForMemory {
                cores: choice.cores,
                peak_ram_mb: Some(free_mb / 2),
                ram_available_mb: Some(free_mb),
                ram_without_jobs_mb: Some(free_mb),
                ram_total_mb: taken.assignment_record.worker_context["ram_total_mb"].as_u64(),
            };
            core.rebuild_worker_list();
            let max_memory_mb = core.tracker.best_retry_memory_offer(&job);
            let outcome = out_of_memory_outcome(kill, &kills, false, max_memory_mb);
            kills.push(kill);
            if outcome == Some(FailureOutcome::Permanent) {
                return (attempts, false);
            }
            if let PendingJob::Compute(pending) = &mut job {
                pending.estimate.attempts_killed_for_memory = kills.clone();
                pending.estimate.ram_floor.push((choice.cores, free_mb));
            }
            core.tracker.add_pending(taken.job_id().to_owned(), job);
        }
    }

    #[test]
    fn large_worker_with_little_free_ram_passes_killed_build_to_smaller_worker() {
        for other_build_mb in [0, 4_000, 50_000] {
            let mut core = core_with_idle_workers(&[
                ("large", 16, 64_000, 8_000),
                ("medium", 16, 32_000, 30_000),
            ]);
            if other_build_mb > 0 {
                let mut other = build_job(
                    EvaluationId::now_v7(),
                    ProjectId::now_v7(),
                    DerivationBuildId::now_v7(),
                );
                other.estimate = BuildEstimate::fixed(Some(other_build_mb), None, 1);
                let other = PendingJob::Compute(other);
                let ram_need = other.ram_need_with(None, false);
                core.occupy("large", "other", &other, ram_need, false, None);
                core.rebuild_worker_list();
            }
            pending_build(&mut core, 0, |build| {
                build.estimate = previous_build_estimate(4, 1_000.0);
            });

            let (attempts, succeeded) = run_build_until_finished(
                &mut core,
                &[("large", 8_000), ("medium", 30_000)],
                14_000,
            );

            assert!(
                succeeded && attempts.len() <= 2,
                "{other_build_mb} MB used by another build: {attempts:?}"
            );
        }
    }

    struct SingleWorkerScenario {
        worker_cores: u32,
        ram_total_mb: u64,
        ram_without_jobs_mb: u64,
        reported_peak_percent: u64,
        other_builds_ram_mb: Vec<u64>,
    }

    impl SingleWorkerScenario {
        fn other_builds_ram_mb(&self, attempt: usize) -> u64 {
            self.other_builds_ram_mb[attempt % self.other_builds_ram_mb.len()]
        }

        fn worker_with_other_builds(&self, other_mb: u64) -> SchedulerCore {
            let mut core = core_with_idle_workers(&[(
                "only",
                self.worker_cores,
                self.ram_total_mb,
                self.ram_without_jobs_mb,
            )]);
            if other_mb > 0 {
                let other = "build:other".to_owned();
                core.pool
                    .assign_job("only", &other, JobKind::Build, other_mb, 100, None);
                core.pool
                    .observe_build_ram("only", Some(vec![(other, other_mb)]));
                let free_mb = self.ram_without_jobs_mb - other_mb;
                core.pool
                    .update_metrics("only", 0.0, free_mb, None, None, None);
                core.rebuild_worker_list();
            }
            core
        }

        fn run_build_until_finished(&self, needed_mb: impl Fn(u32) -> f64) -> (Vec<u32>, bool) {
            let mut kills: Vec<AttemptKilledForMemory> = Vec::new();
            let mut attempts_from_budget = 0;
            for attempt in 0..200 {
                let start = |other_mb| {
                    let mut core = self.worker_with_other_builds(other_mb);
                    pending_build(&mut core, 0, |build| {
                        build.estimate = previous_build_estimate(self.worker_cores, 500.0);
                        build.estimate.attempts_killed_for_memory = kills.clone();
                        build.estimate.ram_floor = kills
                            .iter()
                            .filter_map(|kill| Some((kill.cores, kill.peak_ram_mb?)))
                            .collect();
                    });
                    let taken =
                        fill_one_build_slot(&mut core, "only", &InstanceContext::default())?;
                    Some((core, taken, other_mb))
                };
                let (mut core, taken, other_mb) = start(self.other_builds_ram_mb(attempt))
                    .or_else(|| start(0))
                    .expect("a build alone on the worker starts");
                let cores = taken
                    .assignment_record
                    .choice
                    .clone()
                    .expect("a build")
                    .cores;
                let available_mb = self.ram_without_jobs_mb - other_mb;
                if needed_mb(cores) <= available_mb as f64 {
                    return (kills.iter().map(|kill| kill.cores).collect(), true);
                }
                let kill = killed_attempt(&taken, available_mb * self.reported_peak_percent / 100);
                core.pool.release_job("only", taken.job_id());
                let job = core
                    .tracker
                    .remove_active(taken.job_id())
                    .expect("the build ran");
                core.rebuild_worker_list();
                let max_memory_mb = core.tracker.best_retry_memory_offer(&job);
                let outcome = out_of_memory_outcome(kill, &kills, other_mb > 0, max_memory_mb);
                kills.push(kill);
                attempts_from_budget += u32::from(outcome.is_none());
                if outcome == Some(FailureOutcome::Permanent)
                    || attempts_from_budget >= MAX_FAILED_ATTEMPTS
                {
                    return (kills.iter().map(|kill| kill.cores).collect(), false);
                }
            }
            panic!("the build never ends, kills {kills:?}");
        }

        fn run_with_fewer_cores_after_each_kill(
            &self,
            needed_mb: impl Fn(u32) -> f64,
        ) -> (usize, bool) {
            let mut cores = self.worker_cores;
            let mut attempts_from_budget = 0;
            for attempt in 0.. {
                let other_mb = self.other_builds_ram_mb(attempt);
                if needed_mb(cores) <= (self.ram_without_jobs_mb - other_mb) as f64 {
                    return (attempt, true);
                }
                if cores > 1 {
                    cores = fewer_cores(cores);
                    continue;
                }
                attempts_from_budget += 1;
                if other_mb == 0 || attempts_from_budget >= MAX_FAILED_ATTEMPTS {
                    return (attempt + 1, false);
                }
            }
            unreachable!()
        }
    }

    fn killed_attempt(taken: &Assignment, peak_ram_mb: u64) -> AttemptKilledForMemory {
        let worker = &taken.assignment_record.worker_context;
        let choice = taken.assignment_record.choice.as_ref().expect("a build");
        AttemptKilledForMemory {
            cores: choice.cores,
            peak_ram_mb: Some(peak_ram_mb),
            ram_available_mb: worker["ram_available_mb"].as_u64(),
            ram_without_jobs_mb: worker["ram_without_jobs_mb"].as_u64(),
            ram_total_mb: worker["ram_total_mb"].as_u64(),
        }
    }

    #[test]
    fn build_killed_beside_other_builds_succeeds_after_one_kill_with_low_reported_peak() {
        let per_core =
            |base_mb: u32, core_mb: u32| move |cores: u32| f64::from(base_mb + core_mb * cores);
        let scenario = |reported_peak_percent, other_builds_ram_mb: &[u64]| SingleWorkerScenario {
            worker_cores: 8,
            ram_total_mb: 16_000,
            ram_without_jobs_mb: 15_000,
            reported_peak_percent,
            other_builds_ram_mb: other_builds_ram_mb.to_vec(),
        };
        for percent in [50, 62, 80, 90, 95, 100] {
            assert_eq!(
                scenario(percent, &[4_000]).run_build_until_finished(per_core(2_000, 1_500)),
                (vec![8], true),
                "always beside another build, {percent} % reported"
            );
            assert_eq!(
                scenario(percent, &[4_000]).run_build_until_finished(per_core(12_000, 0)),
                (vec![8], true),
                "12,000 MB with every core count, {percent} % reported"
            );
            assert_eq!(
                scenario(percent, &[0]).run_build_until_finished(per_core(2_000, 2_500)),
                (vec![8, 6], true),
                "always alone, {percent} % reported"
            );
        }
        for percent in [5, 20, 40] {
            assert_eq!(
                scenario(percent, &[4_000]).run_build_until_finished(per_core(12_000, 0)),
                (vec![8, 6], true),
                "12,000 MB with every core count, {percent} % reported"
            );
        }
        assert_eq!(
            scenario(62, &[4_000, 4_000, 4_000, 0])
                .run_build_until_finished(per_core(2_000, 1_500)),
            (vec![8], true)
        );
    }

    fn connect_proxy_of_all_workers(core: &mut SchedulerCore, vm_sizes_mb: &[u64]) {
        let vms: Vec<String> = core
            .pool
            .connected_workers()
            .map(|(id, _)| id.to_owned())
            .collect();
        for vm in vms {
            core.pool
                .set_worker_session_facts(&vm, Some("proxy".into()), false);
        }
        core.pool.register(
            "proxy".into(),
            GradientCapabilities::default(),
            ProjectAccess::AllProjects,
            port().0,
        );
        core.pool.set_worker_session_facts("proxy", None, true);
        let kind = |ram_mb| gradient_wire::types::VmKind {
            architectures: vec!["x86_64-linux".into()],
            capabilities: build_capabilities(),
            cores: 8,
            ram_mb,
            slots: 32,
            system_features: Vec::new(),
            exec: None,
        };
        core.pool
            .set_vm_kinds("proxy", vm_sizes_mb.iter().copied().map(kind).collect());
        let proxies = core.all_proxies_with_vm_kinds();
        core.tracker.replace_worker_vm_kinds(proxies);
        core.rebuild_worker_list();
    }

    #[test]
    fn killed_build_does_not_wait_for_another_vm_of_the_same_size() {
        for (vm_size_mb, usable_mb) in [(1_024, 533), (1_536, 1_045), (1_792, 1_301), (3_072, 900)]
        {
            let total_mb = vm_size_mb * 88 / 100;
            let mut core = core_with_idle_workers(&[("vm", 8, total_mb, usable_mb)]);
            connect_proxy_of_all_workers(&mut core, &[vm_size_mb]);
            pending_build(&mut core, 0, |_| {});

            let (attempts, _) = run_build_until_finished(&mut core, &[("vm", usable_mb)], u64::MAX);

            let cores: Vec<u32> = attempts.into_iter().map(|(_, cores)| cores).collect();
            assert_eq!(cores, core_steps(8), "VM size {vm_size_mb} MB");
        }
    }

    fn kills_on_worker(
        cores: &[u32],
        ram_total_mb: u64,
        usable_mb: u64,
    ) -> Vec<AttemptKilledForMemory> {
        cores
            .iter()
            .map(|cores| AttemptKilledForMemory {
                cores: *cores,
                peak_ram_mb: Some(usable_mb / 2),
                ram_available_mb: Some(usable_mb),
                ram_without_jobs_mb: Some(usable_mb),
                ram_total_mb: Some(ram_total_mb),
            })
            .collect()
    }

    fn check_killed_build_waits_for_vm_beside_other_job(
        other_job: JobKind,
        killed_on_vm: bool,
        idle_before: bool,
        vm_stops: bool,
        killed_cores: &[u32],
    ) {
        let (vm_total_mb, vm_usable_mb, other_job_mb) = (30_100, 29_300, 20_000);
        let case = format!(
            "{other_job:?}, killed on VM {killed_on_vm}, idle before {idle_before}, VM stops {vm_stops}, {killed_cores:?}"
        );
        let mut core = core_with_idle_workers(&[]);
        register_worker_without_metrics(&mut core, ("vm", 8, vm_total_mb));
        connect_proxy_of_all_workers(&mut core, &[30_720]);
        register_idle_worker(&mut core, ("own", 8, 12_000, 11_500));
        let report = |core: &mut SchedulerCore, free_mb| {
            core.pool
                .update_metrics("vm", 0.0, free_mb, None, None, None);
            core.rebuild_worker_list();
        };
        if idle_before {
            report(&mut core, vm_usable_mb);
        }
        core.pool.assign_job("vm", "other", other_job, 0, 0, None);
        report(&mut core, vm_usable_mb - other_job_mb);
        if vm_stops {
            core.pool.unregister("vm");
            core.rebuild_worker_list();
            core.tracker.expire_disconnected_workers();
        }
        let kills = if killed_on_vm {
            core.pool.unregister("own");
            core.rebuild_worker_list();
            core.tracker.expire_disconnected_workers();
            kills_on_worker(killed_cores, vm_total_mb, vm_usable_mb - other_job_mb)
        } else {
            kills_on_worker(killed_cores, 12_000, 11_500)
        };
        let id = pending_build(&mut core, 0, |build| {
            build.estimate = previous_build_estimate(8, 100.0);
            build.estimate.attempts_killed_for_memory = kills.clone();
        });
        let start = |core: &mut SchedulerCore| {
            ["vm", "own"]
                .into_iter()
                .filter(|worker| core.pool.is_connected(worker))
                .collect::<Vec<_>>()
                .into_iter()
                .find_map(|worker| {
                    let taken = fill_one_build_slot(core, worker, &InstanceContext::default())?;
                    Some((worker, taken.assignment_record.choice?.cores))
                })
        };

        assert_eq!(start(&mut core), None, "{case}");
        let offer_mb = core
            .tracker
            .best_retry_memory_offer(core.tracker.pending_job(&id).expect("it waits"));
        let (last, before) = kills.split_last().expect("a kill");
        assert_eq!(
            out_of_memory_outcome(*last, before, false, offer_mb),
            Some(FailureOutcome::RetryWithMoreMemory),
            "{case}"
        );

        if vm_stops {
            register_worker_without_metrics(&mut core, ("vm", 8, vm_total_mb));
            core.pool
                .set_worker_session_facts("vm", Some("proxy".into()), false);
        } else {
            core.pool.release_job("vm", "other");
            core.rebuild_worker_list();
            assert_eq!(start(&mut core), None, "no report since the end, {case}");
        }
        report(&mut core, vm_usable_mb);
        assert_eq!(start(&mut core), Some(("vm", 8)), "{case}");
    }

    #[test]
    fn killed_build_waits_for_vm_size_that_an_evaluation_or_exec_job_makes_look_small() {
        for other_job in [JobKind::Flake, JobKind::Exec] {
            for killed_cores in [vec![8], core_steps(8)] {
                for (killed_on_vm, idle_before) in
                    [(true, true), (true, false), (false, true), (false, false)]
                {
                    for vm_stops in [true, false] {
                        check_killed_build_waits_for_vm_beside_other_job(
                            other_job.clone(),
                            killed_on_vm,
                            idle_before,
                            vm_stops,
                            &killed_cores,
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn killed_build_does_not_wait_for_the_memory_of_an_earlier_vm_of_the_same_size() {
        let mut core = core_with_idle_workers(&[("earlier", 8, 30_100, 29_300)]);
        connect_proxy_of_all_workers(&mut core, &[30_720]);
        core.pool.unregister("earlier");
        register_idle_worker(&mut core, ("later", 8, 30_100, 20_000));
        core.pool
            .set_worker_session_facts("later", Some("proxy".into()), false);
        core.rebuild_worker_list();
        core.tracker.expire_disconnected_workers();
        pending_build(&mut core, 0, |_| {});

        let (attempts, _) = run_build_until_finished(&mut core, &[("later", 20_000)], u64::MAX);

        let cores: Vec<u32> = attempts.into_iter().map(|(_, cores)| cores).collect();
        assert_eq!(cores, core_steps(8));
    }

    #[test]
    fn killed_build_does_not_wait_for_a_larger_worker_that_drains() {
        let mut core =
            core_with_idle_workers(&[("small", 8, 3_000, 3_000), ("large", 8, 12_000, 12_000)]);
        pending_build(&mut core, 0, |build| {
            build.estimate.attempts_killed_for_memory = vec![AttemptKilledForMemory {
                cores: 8,
                ram_available_mb: Some(3_000),
                ..Default::default()
            }];
        });
        core.pool.mark_draining("large");
        core.rebuild_worker_list();

        let taken = fill_one_build_slot(&mut core, "small", &InstanceContext::default())
            .expect("the small worker takes the build");
        assert_eq!(taken.assignment_record.choice.expect("a build").cores, 6);

        core.pool.unregister("large");
        core.rebuild_worker_list();
        assert_eq!(core.tracker.disconnected_worker_count(), 0);
    }

    #[test]
    fn killed_build_runs_on_smaller_worker_once_larger_worker_stays_disconnected() {
        let mut core =
            core_with_idle_workers(&[("small", 8, 3_000, 3_000), ("large", 8, 12_000, 12_000)]);
        pending_build(&mut core, 0, |build| {
            build.estimate.attempts_killed_for_memory = vec![AttemptKilledForMemory {
                cores: 8,
                ram_available_mb: Some(3_000),
                ..Default::default()
            }];
        });
        core.pool.unregister("large");
        core.rebuild_worker_list();
        assert!(fill_one_build_slot(&mut core, "small", &InstanceContext::default()).is_none());

        core.tracker.expire_disconnected_workers();
        let taken = fill_one_build_slot(&mut core, "small", &InstanceContext::default())
            .expect("the small worker takes the build");
        assert_eq!(taken.assignment_record.choice.expect("a build").cores, 6);
    }

    #[test]
    fn build_larger_than_only_worker_fails_after_one_kill_per_core_step() {
        for (worker_cores, kills) in [(1, 1), (2, 2), (4, 4), (8, 6), (16, 8), (64, 12)] {
            for (percent, other_builds_ram_mb) in
                [(100, 0), (62, 0), (100, 4_000), (62, 4_000), (30, 12_000)]
            {
                let scenario = SingleWorkerScenario {
                    worker_cores,
                    ram_total_mb: 16_000,
                    ram_without_jobs_mb: 15_000,
                    reported_peak_percent: percent,
                    other_builds_ram_mb: vec![other_builds_ram_mb],
                };
                let (killed_cores, succeeded) = scenario.run_build_until_finished(|_| 20_000.0);
                let kills = kills + usize::from(worker_cores == 1 && other_builds_ram_mb > 0);
                assert_eq!(
                    (killed_cores.len(), succeeded),
                    (kills, false),
                    "{worker_cores} cores, {percent} % reported, {other_builds_ram_mb} MB used: {killed_cores:?}"
                );
            }
        }
    }

    #[test]
    fn build_that_finished_with_fewer_cores_after_each_kill_finishes_without_more_kills() {
        let mut finished = 0;
        for seed in 0..2_000 {
            let mut random = rand::rngs::StdRng::seed_from_u64(seed);
            let ram_total_mb: u64 = random.random_range(3_000..=64_000);
            let ram_without_jobs_mb = ram_total_mb * random.random_range(60..=100) / 100;
            let scenario = SingleWorkerScenario {
                worker_cores: [1, 2, 4, 6, 8, 16, 64][random.random_range(0..7)],
                ram_total_mb,
                ram_without_jobs_mb,
                reported_peak_percent: [100, 90, 80, 62, 50, 30][random.random_range(0..6)],
                other_builds_ram_mb: (0..random.random_range(1..=6))
                    .map(|_| ram_without_jobs_mb * random.random_range(0..=9) / 10)
                    .collect(),
            };
            let at_one_core_mb = ram_total_mb as f64 * random.random_range(0.05..1.1);
            let exponent = random.random_range(0.0..0.9);
            let needed_mb = |cores: u32| at_one_core_mb * f64::from(cores).powf(exponent);
            let (kills_before, finished_before) =
                scenario.run_with_fewer_cores_after_each_kill(needed_mb);
            let (killed_cores, succeeded) = scenario.run_build_until_finished(needed_mb);
            finished += usize::from(finished_before && kills_before > 0);
            assert!(
                (succeeded && killed_cores.len() <= kills_before) || !finished_before,
                "seed {seed}: {kills_before} kills before, now {killed_cores:?}, succeeded {succeeded}"
            );
            assert!(
                killed_cores.len() <= core_steps(scenario.worker_cores).len() + 1,
                "seed {seed}: {killed_cores:?}"
            );
        }
        assert!(finished > 300, "{finished} builds with kills finished");
    }

    const MAX_FAILED_ATTEMPTS: u32 = 3;

    struct SimulatedBuild {
        ram_mb_at_one_core: f64,
        ram_growth_exponent: f64,
        kills: Vec<AttemptKilledForMemory>,
        attempts: usize,
        attempts_from_budget: u32,
        reported_peak_percent: u64,
        succeeded: Option<bool>,
    }

    impl SimulatedBuild {
        fn needed_ram_mb(&self, cores: u32) -> f64 {
            self.ram_mb_at_one_core * f64::from(cores).powf(self.ram_growth_exponent)
        }
    }

    fn max_kills_per_build(
        workers: &[(String, u32, u64, u64)],
        kills: &[AttemptKilledForMemory],
        workers_reconnect: bool,
    ) -> usize {
        let mut sizes: Vec<u64> = workers.iter().map(|(.., free_mb)| *free_mb).collect();
        sizes.sort_unstable();
        let mut clearly_larger = vec![sizes[0]];
        for size in sizes {
            if size * 100 >= clearly_larger[clearly_larger.len() - 1] * 110 {
                clearly_larger.push(size);
            }
        }
        let most_cores = kills.iter().map(|kill| kill.cores).max().unwrap_or(1);
        let last_attempts_beside_other_builds = kills
            .iter()
            .filter(|kill| kill.cores == 1 && kill.ram_available_mb < kill.ram_without_jobs_mb)
            .count();
        let core_step_count = core_steps(most_cores).len()
            + last_attempts_beside_other_builds.min(MAX_FAILED_ATTEMPTS as usize - 1);
        if workers_reconnect {
            core_step_count + clearly_larger.len()
        } else {
            core_step_count.max(clearly_larger.len() + 1)
        }
    }

    fn check_random_worker_memory_retries(seed: u64, workers_reconnect: bool) -> [usize; 3] {
        let mut random = rand::rngs::StdRng::seed_from_u64(seed);
        let workers: Vec<(String, u32, u64, u64)> = (0..random.random_range(1..=4))
            .map(|n| {
                let cores = [1, 2, 4, 8, 16][random.random_range(0..5)];
                let total_mb =
                    [2_900, 3_000, 3_250, 6_000, 12_000, 64_000][random.random_range(0..6)];
                let free_mb = total_mb * random.random_range(5..=100) / 100;
                (format!("worker-{n}"), cores, total_mb, free_mb)
            })
            .collect();
        let specs: Vec<_> = workers
            .iter()
            .map(|(id, cores, total_mb, free_mb)| (id.as_str(), *cores, *total_mb, *free_mb))
            .collect();
        let mut core = core_with_idle_workers(&specs);
        let are_vms = random.random_bool(0.5);
        if are_vms {
            let sizes: Vec<u64> = workers
                .iter()
                .map(|(_, _, total_mb, _)| total_mb * 100 / 88)
                .collect();
            connect_proxy_of_all_workers(&mut core, &sizes);
        }
        let mut builds: HashMap<String, SimulatedBuild> = (0..random.random_range(1..=6))
            .map(|_| {
                let ram_mb_at_one_core = 400.0 * 200.0_f64.powf(random.random_range(0.0..1.0));
                let measured_mb = ram_mb_at_one_core * random.random_range(0.1..1.2);
                let measured_cores = random.random_range(1..=8);
                let id = pending_build(&mut core, 0, |build| {
                    build.estimate = previous_build_estimate(measured_cores, measured_mb);
                });
                let build = SimulatedBuild {
                    ram_mb_at_one_core,
                    ram_growth_exponent: random.random_range(0.0..0.6),
                    kills: Vec::new(),
                    attempts: 0,
                    attempts_from_budget: 0,
                    reported_peak_percent: [100, 100, 80, 50][random.random_range(0..4)],
                    succeeded: None,
                };
                (id, build)
            })
            .collect();

        let mut connected: Vec<bool> = vec![true; workers.len()];
        let mut running: Vec<(String, Assignment, u64)> = Vec::new();
        for round in 0_u32.. {
            assert!(round < 2_000, "seed {seed}: the builds never end");
            let reconnecting = workers_reconnect && round < 40;
            for (n, (id, cores, total_mb, free_mb)) in workers.iter().enumerate() {
                let is_idle = running.iter().all(|(worker, ..)| worker != id);
                let connect = !reconnecting || random.random_bool(0.6);
                if connected[n] && is_idle && !connect {
                    core.pool.unregister(id);
                } else if !connected[n] && connect {
                    register_idle_worker(&mut core, (id.as_str(), *cores, *total_mb, *free_mb));
                    if are_vms {
                        core.pool
                            .set_worker_session_facts(id, Some("proxy".into()), false);
                    }
                } else {
                    continue;
                }
                connected[n] = connect;
                core.rebuild_worker_list();
            }

            for (n, (id, ..)) in workers.iter().enumerate() {
                if !connected[n] {
                    continue;
                }
                loop {
                    let metrics = core.pool.metrics_for(id).expect("a connected worker");
                    let available_mb = metrics.ram_available_mb();
                    let Some(taken) =
                        fill_one_build_slot(&mut core, id, &InstanceContext::default())
                    else {
                        break;
                    };
                    let choice = taken.assignment_record.choice.clone().expect("a build");
                    assert!(
                        choice.reason == CoreCountReason::RunsOnLargestRamWorker
                            || Some(choice.need.reserved_mb(0)) <= available_mb,
                        "seed {seed}: {choice:?} on {id} with {available_mb:?} MB available"
                    );
                    running.push((id.clone(), taken, available_mb.unwrap_or(0)));
                }
            }

            if running.is_empty() {
                let waiting = builds.values().filter(|b| b.succeeded.is_none()).count();
                if waiting > 0 && reconnecting {
                    continue;
                }
                let killed_waiting = builds
                    .values()
                    .filter(|b| b.succeeded.is_none() && !b.kills.is_empty())
                    .count();
                assert_eq!(
                    killed_waiting, 0,
                    "seed {seed}: killed builds wait for ever on {workers:?}"
                );
                break;
            }
            let (worker, taken, available_mb) =
                running.swap_remove(random.random_range(0..running.len()));
            let job_id = taken.job_id().to_owned();
            core.pool.release_job(&worker, &job_id);
            let mut job = core.tracker.remove_active(&job_id).expect("the build ran");
            let build = builds.get_mut(&job_id).expect("a simulated build");
            build.attempts += 1;
            let kill = killed_attempt(&taken, available_mb * build.reported_peak_percent / 100);
            if build.needed_ram_mb(kill.cores) <= available_mb as f64 {
                build.succeeded = Some(true);
                continue;
            }
            let other_builds = taken.assignment_record.worker_context["ram_reserved_mb"]
                .as_u64()
                .is_some_and(|mb| mb > 0);
            core.rebuild_worker_list();
            let max_memory_mb = core.tracker.best_retry_memory_offer(&job);
            let outcome = out_of_memory_outcome(kill, &build.kills, other_builds, max_memory_mb);
            build.kills.push(kill);
            build.attempts_from_budget += u32::from(outcome.is_none());
            if outcome == Some(FailureOutcome::Permanent)
                || build.attempts_from_budget >= MAX_FAILED_ATTEMPTS
            {
                let better_worker = workers
                    .iter()
                    .find(|(.., free_mb)| free_mb * 100 >= available_mb * 111);
                assert!(
                    kill.cores == 1 && better_worker.is_none(),
                    "seed {seed}: failed for good at {available_mb} MB although {better_worker:?} exists, kills {:?}",
                    build.kills
                );
                build.succeeded = Some(false);
                continue;
            }
            if let PendingJob::Compute(pending) = &mut job {
                pending.estimate.attempts_killed_for_memory = build.kills.clone();
                pending
                    .estimate
                    .ram_floor
                    .push((kill.cores, kill.peak_ram_mb.unwrap_or(0)));
            }
            core.tracker.add_pending(job_id, job);
        }

        let largest_mb = workers.iter().map(|(.., free_mb)| *free_mb).max();
        let free_mb_on_every_largest_worker = workers
            .iter()
            .filter(|(.., free_mb)| largest_mb.unwrap_or(0) * 100 < free_mb * 110)
            .map(|(.., free_mb)| *free_mb as f64)
            .fold(f64::INFINITY, f64::min);
        for build in builds.values() {
            let limit = max_kills_per_build(&workers, &build.kills, workers_reconnect);
            assert!(
                build.kills.len() <= limit,
                "seed {seed}: {} kills, limit {limit}, workers {workers:?}, kills {:?}",
                build.kills.len(),
                build.kills
            );
            assert!(
                build.succeeded != Some(false)
                    || build.needed_ram_mb(1) > free_mb_on_every_largest_worker / 1.1,
                "seed {seed}: a build that fits the largest worker failed, kills {:?}",
                build.kills
            );
        }
        [
            builds.values().map(|build| build.kills.len()).sum(),
            builds
                .values()
                .filter(|b| b.succeeded == Some(false))
                .count(),
            builds
                .values()
                .filter(|b| b.succeeded == Some(true) && !b.kills.is_empty())
                .count(),
        ]
    }

    #[test]
    fn random_worker_churn_out_of_memory_kills_bound_attempts_and_free_memory() {
        for workers_reconnect in [false, true] {
            let mut sums = [0; 3];
            for seed in 0..2_000 {
                let counts = check_random_worker_memory_retries(seed, workers_reconnect);
                for (sum, count) in sums.iter_mut().zip(counts) {
                    *sum += count;
                }
            }
            let [kills, failed_for_good, succeeded_after_kill] = sums;
            assert!(
                kills > 2_000 && failed_for_good > 200 && succeeded_after_kill > 600,
                "{kills} kills, {failed_for_good} failed, {succeeded_after_kill} succeeded later"
            );
        }
    }
}
