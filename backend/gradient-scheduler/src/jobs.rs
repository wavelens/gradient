/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gradient_db::scheduling::assignment_record::{
    ClaimGate, exec_job_of_continuation_key, sbom_outputs_job_of_key,
};
use gradient_db::scheduling::build_input_closure::ClosureQueryRow;
use gradient_entity::dispatched_job::DispatchedJobKind;
use gradient_entity::evaluation::{EvaluationKind, WalkMode};
use gradient_entity::store_path_mapping::StorePathMapper;
use gradient_types::cli::ASSIGNMENT_RECLAIM_GRACE;
use gradient_types::ids::{
    ClusterAttemptId, ClusterJobId, ClusterMemberId, CommitId, DerivationBuildId, DerivationId,
    DispatchedJobId, EvaluationId, ExecJobId, ProjectId, TaskId,
};
use gradient_types::memory_kill_retries::{
    AttemptKilledForMemory, NextAttemptLimits, next_attempt_limits,
};
use gradient_wire::JOB_COMPUTE_SINCE;
use gradient_wire::types::{
    BuildJob, BuildSpecKind, ComputeJob, FlakeJob, FlakeSource, FlakeStep, GradientCapabilities,
    Job, JobKind, JobSizeTotals, JobTotals,
};
use gradient_wire::worker_store_path_bloom_filter::WorkerStorePathBloomFilter;

use crate::cluster::{ClusterBook, PendingCluster, ScoreLookup};
use crate::count::clamp_to_u32;
pub use crate::exec_job::{ExecAssignment, ExecPeer, PendingExecJob, exec_job_key};
use crate::input_fetch_vm_needs::UnassignedFetchWithProxyWorkers;
use crate::job_refusals::{JobRefusals, RefusalReason, refusing_rules};
use crate::missing_download_paths::{
    PendingDownload, StorePathNode,
    build_pending_job_shared_inputs_from_stored_path_and_cache_info_pairs_with_optional_project_store_path_mapping,
    missing_dependency_totals, store_holds,
};
use crate::pending_jobs::PendingJobs;
use crate::proxy_queue_totals::{
    ProxyQueueTotals, ProxyWithVmKinds, average_became_available, same_job_eligibility_for_proxies,
};
use crate::worker_queued_job_counts::{WorkerVisibleQueueCounts, total_ram_mb};
use gradient_pool::score::rules::CoreSaturationRule;
use gradient_pool::score::rules::estimated_time::{Fallback, TimeEstimate};
use gradient_pool::score::weights::{
    ASSIGN_FLOOR, ESTIMATED_TIME_POINTS_PER_SEC, MAX_BUSY_WORKER_WAIT_SECONDS,
    NO_WAIT_DOWNSTREAM_BUILD_SECONDS, REFERENCE_CORES, WAITING_BUILD_DELAY_LIMIT_SECS,
};
use gradient_pool::score::{
    BuildEstimate, ChainRank, CoreChoice, CoreCountReason, InstanceContext, JobContext, RamFit,
    RamNeed, ScoreBreakdown, ScoredBuild, ScoredJob, ScoringPolicy, WorkerContext,
    WorkerMetricsView,
};
use gradient_pool::{ProjectAccess, WorkerCaps, WorkerJob};

#[derive(Debug, Clone)]
pub struct PendingEvalJob {
    pub evaluation_id: EvaluationId,
    pub evaluation_kind: EvaluationKind,
    pub task_id: Option<TaskId>,
    pub project_id: ProjectId,
    pub commit_id: CommitId,
    pub repository: String,
    pub job: FlakeJob,
    pub shared_direct_input_store_paths_with_probe_words_and_nar_sizes: Arc<[Arc<StorePathNode>]>,
    pub queued_at: chrono::NaiveDateTime,
    pub ready_at: chrono::NaiveDateTime,
    pub rescore_count: u32,
    pub estimate: BuildEstimate,
    pub walk_mode: WalkMode,
    pub eval_index: u16,
    pub prioritized: bool,
    pub build_request: bool,
    pub continuation: Option<ExecJobId>,
    pub flake_fetch_needs_secrets: bool,
    pub derivation_batch_save_failure_message: Option<String>,
    pub allows_project_credentials_and_privileged_actions: bool,
}

impl PendingEvalJob {
    fn needs_project_secret_worker(&self) -> bool {
        self.flake_fetch_needs_secrets && self.allows_project_credentials_and_privileged_actions
    }

    pub fn cached_followup(
        &self,
        store_path: String,
        mapper: Option<&StorePathMapper>,
    ) -> PendingEvalJob {
        let mut follow = self.clone();
        follow
            .job
            .steps
            .retain(|step| matches!(step, FlakeStep::EvaluateDependencyDescriptions(_)));
        if follow.job.steps.is_empty() {
            follow.job.steps = vec![FlakeStep::EvaluateFlake, FlakeStep::EvaluateDerivations];
        }
        follow.shared_direct_input_store_paths_with_probe_words_and_nar_sizes =
            build_pending_job_shared_inputs_from_stored_path_and_cache_info_pairs_with_optional_project_store_path_mapping(
                mapper,
                [(store_path.as_str(), None)],
            );
        follow.job.source = FlakeSource::Cached {
            store_path,
            commit: self.job.source.commit().map(str::to_owned),
        };
        follow
    }
}

pub(crate) fn outputs_present(
    local_store: Option<&WorkerStorePathBloomFilter>,
    job: &PendingJob,
) -> bool {
    let outputs = job.output_path_bloom_filter_probe_words_after_store_path_mapping();
    !outputs.is_empty() && outputs.iter().all(|words| store_holds(local_store, *words))
}

fn build_scored_job<'a>(job_id: &'a str, build: &'a PendingComputeJob) -> ScoredJob<'a> {
    ScoredJob::new_build(
        job_id,
        build.project_id,
        ScoredBuild {
            architecture: build.job.requirement.architecture.as_str(),
            prefer_local_build: build.prefer_local_build,
            is_fixed_output: build.is_fixed_output,
            pname: build.pname.as_deref(),
            build_kind: build.job.build.kind,
            steps: &build.job.steps,
            closure_size: build.closure_size,
            chain: build.chain,
            estimate: &build.estimate,
        },
    )
}

pub fn score_worker_job_by_missing_inputs(
    local_store: Option<&WorkerStorePathBloomFilter>,
    job: &PendingJob,
) -> WorkerJobScore {
    WorkerJobScore {
        missing: missing_dependency_totals(local_store, job.direct_inputs()),
        outputs_present: outputs_present(local_store, job),
    }
}

pub fn score_waiting_cluster_member_jobs_for_connected_workers<'a>(
    clusters: &[PendingCluster],
    workers: impl IntoIterator<Item = (String, Option<&'a WorkerStorePathBloomFilter>)>,
) -> ScoreLookup {
    let mut scores = ScoreLookup::new();
    for (worker, local_store) in workers {
        let members = clusters.iter().flat_map(|cluster| &cluster.members);
        for member in members {
            if let Some(job) = &member.job {
                let score = score_worker_job_by_missing_inputs(local_store, job);
                scores.insert((worker.clone(), member.key.clone()), score);
            }
        }
    }
    scores
}

#[derive(Debug, Clone, Default)]
pub struct PendingComputeJob {
    pub derivation_build: Option<DerivationBuildId>,
    pub derivation: DerivationId,
    pub evaluation_id: EvaluationId,
    pub project_id: ProjectId,
    pub job: ComputeJob,
    pub build_ram: Option<RamNeed>,
    pub shared_direct_input_store_paths_with_probe_words_and_nar_sizes: Arc<[Arc<StorePathNode>]>,
    pub output_path_bloom_filter_probe_words_after_store_path_mapping: Arc<[Option<[u64; 2]>]>,
    pub dependency_count: u32,
    pub critical_path_seconds: f64,
    pub chain: ChainRank,
    pub closure_size: Option<i64>,
    pub closure_size_already_stored: bool,
    pub prefer_local_build: bool,
    pub is_fixed_output: bool,
    pub estimate: BuildEstimate,
    pub history_key: Option<gradient_pool::estimate::GroupKey>,
    pub queued_at: chrono::NaiveDateTime,
    pub ready_at: chrono::NaiveDateTime,
    pub rescore_count: u32,
    pub prioritized: bool,
    pub build_request: bool,
    pub ifd: bool,
    pub pname: Option<String>,
    pub substitute: bool,
    pub verifying_keys: Vec<Option<String>>,
}

#[derive(Debug, Clone)]
pub enum PendingJob {
    Eval(PendingEvalJob),
    Compute(PendingComputeJob),
    Exec(Box<PendingExecJob>),
}

pub fn eval_job_key(evaluation: EvaluationId, index: u16) -> String {
    let prefix = gradient_db::scheduling::assignment_record::EVAL_KEY_PREFIX;
    match index {
        0 => format!("{prefix}{evaluation}"),
        index => format!("{prefix}{evaluation}:{index}"),
    }
}

pub fn parse_eval_job_key(key: &str) -> Option<(EvaluationId, u16)> {
    let rest = key.strip_prefix(gradient_db::scheduling::assignment_record::EVAL_KEY_PREFIX)?;
    match rest.split_once(':') {
        Some((evaluation, index)) => Some((evaluation.parse().ok()?, index.parse().ok()?)),
        None => Some((rest.parse().ok()?, 0)),
    }
}

pub fn continuation_job_key(job: ExecJobId) -> String {
    format!(
        "{}{job}",
        gradient_db::scheduling::assignment_record::CONTINUE_KEY_PREFIX
    )
}

pub fn build_job_key(shared_build: DerivationBuildId) -> String {
    format!(
        "{}{shared_build}",
        gradient_db::scheduling::assignment_record::BUILD_KEY_PREFIX
    )
}

pub fn sbom_outputs_job_key(
    evaluation: EvaluationId,
    derivation: DerivationId,
    store_hash: &str,
) -> String {
    format!(
        "{}{evaluation}:{derivation}:{store_hash}",
        gradient_db::scheduling::assignment_record::SBOM_OUTPUTS_KEY_PREFIX
    )
}

impl PendingComputeJob {
    pub fn output_paths(&self) -> Vec<String> {
        let outputs = self.job.build.outputs.iter();
        outputs.map(|output| output.path.clone()).collect()
    }

    pub fn job_key(&self) -> String {
        match self.derivation_build {
            Some(shared_build) => build_job_key(shared_build),
            None => self.job.build.build_id.clone(),
        }
    }

    pub fn build_context(&self) -> serde_json::Value {
        serde_json::json!({
            "architecture": self.job.requirement.architecture,
            "required_features": self.job.requirement.required_features,
            "dependency_count": self.dependency_count,
            "closure_size": self.closure_size,
            "prefer_local_build": self.prefer_local_build,
            "is_fixed_output": self.is_fixed_output,
            "substitute": self.substitute,
        })
    }
}

impl PendingJob {
    pub fn build_context_or_null(&self) -> serde_json::Value {
        match self.derivation_build_job() {
            Some((_, build)) => build.build_context(),
            None => serde_json::Value::Null,
        }
    }

    pub fn allows_project_credentials_and_privileged_actions(&self) -> bool {
        match self {
            PendingJob::Eval(j) => j.allows_project_credentials_and_privileged_actions,
            PendingJob::Exec(j) => j.allows_project_credentials_and_privileged_actions,
            PendingJob::Compute(_) => false,
        }
    }

    pub(crate) fn evaluation_id_with_batch_save_failure(&self) -> Option<EvaluationId> {
        match self {
            PendingJob::Eval(j) if j.derivation_batch_save_failure_message.is_some() => {
                Some(j.evaluation_id)
            }
            _ => None,
        }
    }

    pub fn job_key(&self) -> String {
        match self {
            PendingJob::Eval(j) => eval_job_key(j.evaluation_id, j.eval_index),
            PendingJob::Compute(j) => j.job_key(),
            PendingJob::Exec(j) => exec_job_key(j.exec_job),
        }
    }

    pub fn direct_inputs(&self) -> &[Arc<StorePathNode>] {
        match self {
            PendingJob::Eval(j) => {
                &j.shared_direct_input_store_paths_with_probe_words_and_nar_sizes
            }
            PendingJob::Compute(j) => {
                &j.shared_direct_input_store_paths_with_probe_words_and_nar_sizes
            }
            PendingJob::Exec(j) => {
                &j.shared_direct_input_store_paths_with_probe_words_and_nar_sizes
            }
        }
    }

    pub fn output_path_bloom_filter_probe_words_after_store_path_mapping(
        &self,
    ) -> &[Option<[u64; 2]>] {
        match self {
            PendingJob::Compute(j) => {
                &j.output_path_bloom_filter_probe_words_after_store_path_mapping
            }
            PendingJob::Eval(_) | PendingJob::Exec(_) => &[],
        }
    }

    pub fn prunes_walk(&self) -> bool {
        matches!(self, PendingJob::Eval(j) if j.walk_mode == WalkMode::Pruned)
    }

    pub fn project_id(&self) -> ProjectId {
        match self {
            PendingJob::Eval(j) => j.project_id,
            PendingJob::Compute(j) => j.project_id,
            PendingJob::Exec(j) => j.project_id,
        }
    }

    pub fn cluster_index(&self) -> Option<u32> {
        match self {
            PendingJob::Exec(j) => Some(j.node_index),
            PendingJob::Eval(_) | PendingJob::Compute(_) => None,
        }
    }

    pub(crate) fn assigned_job(
        &mut self,
        caps: Option<&WorkerCaps>,
        record: &mut AssignmentRecord,
        master_port: Option<u16>,
    ) -> Option<Job> {
        match self {
            PendingJob::Exec(exec) => {
                let dispatch = caps.and_then(|caps| exec.dispatch_on(caps, master_port));
                exec.assignment = dispatch.as_ref().map(|(assignment, _)| assignment.clone());
                record.exec = exec.assignment.clone();
                dispatch.map(|(_, wire)| Job::Exec(Box::new(wire)))
            }
            PendingJob::Compute(compute) => {
                compute.build_ram = record.choice.as_ref().map(|c| c.need);
                let job = &mut compute.job;
                job.build.build_cores = record.choice.as_ref().map(|c| c.cores);
                let protocol_version = caps.map_or(0, |c| c.protocol_version);
                if !job.supports_protocol(protocol_version) {
                    return None;
                }
                Some(if protocol_version >= JOB_COMPUTE_SINCE {
                    Job::Compute(job.clone())
                } else {
                    Job::Build(BuildJob {
                        build: job.build.clone(),
                        requirement: job.requirement.clone(),
                    })
                })
            }
            PendingJob::Eval(eval) => Some(Job::Flake(Box::new(eval.job.clone()))),
        }
    }

    pub fn evaluation_id(&self) -> EvaluationId {
        match self {
            PendingJob::Eval(j) => j.evaluation_id,
            PendingJob::Compute(j) => j.evaluation_id,
            PendingJob::Exec(j) => j.evaluation_id,
        }
    }

    pub fn kind_disc(&self) -> DispatchedJobKind {
        match self {
            PendingJob::Eval(_) => DispatchedJobKind::Eval,
            PendingJob::Compute(_) => DispatchedJobKind::Compute,
            PendingJob::Exec(_) => DispatchedJobKind::Exec,
        }
    }

    pub fn derivation_build(&self) -> Option<DerivationBuildId> {
        match self {
            PendingJob::Compute(j) => j.derivation_build,
            PendingJob::Eval(_) | PendingJob::Exec(_) => None,
        }
    }

    pub fn derivation_build_job(&self) -> Option<(DerivationBuildId, &PendingComputeJob)> {
        match self {
            PendingJob::Compute(j) => j.derivation_build.map(|shared_build| (shared_build, j)),
            PendingJob::Eval(_) | PendingJob::Exec(_) => None,
        }
    }

    pub fn pname(&self) -> Option<String> {
        match self {
            PendingJob::Compute(j) => j.pname.clone(),
            PendingJob::Eval(_) | PendingJob::Exec(_) => None,
        }
    }

    pub fn dependency_count(&self) -> u32 {
        match self {
            PendingJob::Compute(j) => j.dependency_count,
            PendingJob::Eval(_) | PendingJob::Exec(_) => 0,
        }
    }

    pub fn queued_at(&self) -> chrono::NaiveDateTime {
        match self {
            PendingJob::Compute(j) => j.queued_at,
            PendingJob::Eval(j) => j.queued_at,
            PendingJob::Exec(j) => j.queued_at,
        }
    }

    pub fn ready_at(&self) -> chrono::NaiveDateTime {
        match self {
            PendingJob::Compute(j) => j.ready_at,
            PendingJob::Eval(j) => j.ready_at,
            PendingJob::Exec(j) => j.ready_at,
        }
    }

    pub fn rescore_count(&self) -> u32 {
        match self {
            PendingJob::Compute(j) => j.rescore_count,
            PendingJob::Eval(j) => j.rescore_count,
            PendingJob::Exec(j) => j.rescore_count,
        }
    }

    pub fn prioritized(&self) -> bool {
        match self {
            PendingJob::Compute(j) => j.prioritized,
            PendingJob::Eval(j) => j.prioritized,
            PendingJob::Exec(_) => false,
        }
    }

    pub fn build_request(&self) -> bool {
        match self {
            PendingJob::Compute(j) => j.build_request,
            PendingJob::Eval(j) => j.build_request,
            PendingJob::Exec(_) => false,
        }
    }

    pub fn job_kind(&self) -> JobKind {
        match self {
            PendingJob::Eval(_) => JobKind::Flake,
            PendingJob::Compute(_) => JobKind::Build,
            PendingJob::Exec(_) => JobKind::Exec,
        }
    }

    pub fn worker_job(&self) -> WorkerJob<'_> {
        match self {
            PendingJob::Eval(_) => WorkerJob::Evaluation,
            PendingJob::Exec(_) => WorkerJob::Exec,
            PendingJob::Compute(j) => match j.job.build.kind {
                BuildSpecKind::Build => WorkerJob::Build,
                BuildSpecKind::Download => WorkerJob::Download,
                BuildSpecKind::Substitute => WorkerJob::Substitution {
                    verifying_keys: &j.verifying_keys,
                },
            },
        }
    }

    pub fn ifd(&self) -> bool {
        matches!(self, PendingJob::Compute(j) if j.ifd)
    }

    /// Evaluations reserve nothing. They can wait on a build of an imported derivation while
    /// holding the worker, and a reservation would hold that build off the worker for good.
    pub fn ram_need_with(&self, choice: Option<&CoreChoice>, outputs_present: bool) -> RamNeed {
        choice.map_or_else(
            || self.ram_need_at(REFERENCE_CORES, outputs_present),
            |c| c.need,
        )
    }

    pub fn attempts_killed_for_memory(&self) -> &[AttemptKilledForMemory] {
        match self {
            PendingJob::Compute(build) => &build.estimate.attempts_killed_for_memory,
            PendingJob::Exec(_) | PendingJob::Eval(_) => &[],
        }
    }

    pub fn ram_need_at(&self, cores: u32, outputs_present: bool) -> RamNeed {
        match self {
            PendingJob::Compute(j) => RamNeed::of_build(
                j.estimate.ram_mb(cores),
                j.substitute || outputs_present,
                j.is_fixed_output || j.job.requirement.architecture == gradient_types::BUILTIN_ARCH,
            ),
            PendingJob::Exec(j) => RamNeed::Predicted(j.spec.guest.memory_mb),
            PendingJob::Eval(_) => RamNeed::Negligible,
        }
    }

    pub fn expected_millicores(
        &self,
        instance: &gradient_pool::score::InstanceContext,
        full_cores: u32,
    ) -> u32 {
        match self {
            PendingJob::Compute(j) => {
                gradient_pool::estimate::expected_millicores(&j.estimate, instance, full_cores)
            }
            PendingJob::Eval(_) | PendingJob::Exec(_) => 0,
        }
    }

    fn expected_peak_millicores(
        &self,
        instance: &gradient_pool::score::InstanceContext,
        metrics: &WorkerMetricsView,
    ) -> u32 {
        metrics
            .cap_phase_cpu_use(&self.usage_phases())
            .iter()
            .map(|phase| phase.avg_millicores)
            .fold(
                self.expected_millicores(instance, metrics.full_cores()),
                u32::max,
            )
    }

    pub fn usage_phases(&self) -> Vec<gradient_wire::types::ResourceUsageSegment> {
        match self {
            PendingJob::Compute(j) => j.estimate.usage_phases.clone(),
            PendingJob::Eval(_) | PendingJob::Exec(_) => Vec::new(),
        }
    }

    pub fn is_derivation_build(&self, outputs_present: bool) -> bool {
        matches!(self, PendingJob::Compute(j)
            if gradient_pool::score::is_derivation_build(&j.job.steps, j.job.build.kind, outputs_present))
    }

    pub fn substitute_outputs(&self) -> Option<u32> {
        match self {
            PendingJob::Compute(j) if j.substitute => Some(clamp_to_u32(j.job.build.outputs.len())),
            _ => None,
        }
    }

    pub fn set_rescore_count(&mut self, n: u32) {
        match self {
            PendingJob::Compute(j) => j.rescore_count = n,
            PendingJob::Eval(j) => j.rescore_count = n,
            PendingJob::Exec(j) => j.rescore_count = n,
        }
    }
}

pub struct Assignment {
    pub job: Job,
    pub ram_need: gradient_pool::score::RamNeed,
    pub outputs_present: bool,
    pub project_id: ProjectId,
    pub assignment_record: AssignmentRecord,
    pub pending: PendingJob,
    pub input_closure_rows: Vec<ClosureQueryRow>,
    pub assignment_kind: DispatchAction,
}

#[expect(
    clippy::large_enum_variant,
    reason = "almost every message is an assignment. boxing can make the rare cancel small at the cost of one allocation per assignment."
)]
pub enum AssignmentMessage {
    JobAssignment(Assignment),
    AssignmentsSaved(Vec<Assignment>),
    CancelUnstartedJob {
        job_id: String,
        reason: String,
    },
    CancelJob {
        job_id: String,
        assignment_id: Option<DispatchedJobId>,
        reason: String,
    },
    RequestEarlyInputDownload(Box<EarlyBuildInputDownload>),
    CancelEarlyInputDownloads,
}

pub struct EarlyBuildInputDownload {
    pub download_id: String,
    pub pending: PendingJob,
    pub input_closure_rows: Vec<ClosureQueryRow>,
    pub pending_input_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchAction {
    ClaimAndAssign,
    UncommittedInputAssignment {
        uncommitted_input_paths: Vec<String>,
        uncommitted_indirect_input_paths: HashSet<String>,
    },
    EarlyAssignmentInputsCommitted {
        committed_input_paths: Vec<String>,
    },
}

impl Assignment {
    pub fn job_id(&self) -> &str {
        &self.assignment_record.job_id
    }

    pub fn assignment_id(&self) -> DispatchedJobId {
        self.assignment_record.assignment_id
    }

    pub fn uncommitted_input_paths(&self) -> &[String] {
        match &self.assignment_kind {
            DispatchAction::ClaimAndAssign
            | DispatchAction::EarlyAssignmentInputsCommitted { .. } => &[],
            DispatchAction::UncommittedInputAssignment {
                uncommitted_input_paths,
                ..
            } => uncommitted_input_paths,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AssignmentRecord {
    pub job_id: String,
    pub assignment_id: DispatchedJobId,
    pub kind: DispatchedJobKind,
    pub derivation_build: Option<DerivationBuildId>,
    pub evaluation_id: EvaluationId,
    pub project: ProjectId,
    pub task: Option<TaskId>,
    pub score: f64,
    pub queued_at: chrono::NaiveDateTime,
    pub ready_at: chrono::NaiveDateTime,
    pub score_breakdown: serde_json::Value,
    pub worker_context: serde_json::Value,
    pub job_context: serde_json::Value,
    pub instance_context: serde_json::Value,
    pub prior_refusals: Option<serde_json::Value>,
    pub substitute: bool,
    pub output_names: Vec<String>,
    pub choice: Option<CoreChoice>,
    pub slot_busy_seconds: Option<f64>,
    pub exec: Option<ExecAssignment>,
}

/// An upstream probe can happen midway. That probe can turn a build into a passthrough. An old build can then rebuild bytes already available upstream (#593). Outputs that become necessary later can widen the set of outputs for a passthrough fetch. An old passthrough can miss that output. The build can look complete, but no later fetch can retrieve that output.
impl From<&AssignmentRecord> for ClaimGate {
    fn from(rec: &AssignmentRecord) -> Self {
        match (rec.derivation_build, &rec.exec) {
            (Some(shared_build), _) => ClaimGate::Build {
                shared_build,
                output_names_to_substitute: rec.substitute.then(|| rec.output_names.clone()),
            },
            (None, Some(exec)) => ClaimGate::Exec {
                exec_job: exec.exec_job,
            },
            (None, None) if rec.kind == DispatchedJobKind::Compute => ClaimGate::SbomOutputs {
                evaluation: rec.evaluation_id,
            },
            (None, None) => match exec_job_of_continuation_key(&rec.job_id) {
                Some(exec_job) => ClaimGate::Continue { exec_job },
                None => ClaimGate::Eval {
                    evaluation: rec.evaluation_id,
                },
            },
        }
    }
}

pub(crate) struct ScoredCandidate {
    total: f64,
    vetoed: bool,
    pub(crate) choice: Option<CoreChoice>,
    rule_score_breakdown: ScoreBreakdown,
    store_bloom_filter_missing_inputs_and_outputs_present: WorkerJobScore,
    job_project_running_build_work_share: Option<f32>,
    scored_at: chrono::NaiveDateTime,
}

impl ScoredCandidate {
    fn start_delay_secs(&self) -> f64 {
        self.rule_score_breakdown
            .estimate
            .as_ref()
            .map_or(0.0, |estimate| estimate.start_delay_secs)
    }

    fn comparison_start_delay_secs(&self) -> f64 {
        self.rule_score_breakdown
            .estimate
            .as_ref()
            .filter(|estimate| !estimate.fallbacks.contains(&Fallback::BuildHistory))
            .map_or(0.0, |estimate| estimate.start_delay_secs)
    }

    pub(crate) fn expected_slot_busy_seconds(&self, job: &PendingJob) -> Option<f64> {
        let estimate = self.rule_score_breakdown.estimate.as_ref()?;
        let outputs_present = self
            .store_bloom_filter_missing_inputs_and_outputs_present
            .outputs_present;
        if matches!(job, PendingJob::Compute(_)) && !job.is_derivation_build(outputs_present) {
            return Some(estimate.total())
                .filter(|secs| *secs > 0.0)
                .map(|secs| estimate.start_delay_secs + secs);
        }
        estimate.known_total_secs()
    }

    fn score_breakdown_to_json(&self) -> serde_json::Value {
        serde_json::to_value(&self.rule_score_breakdown).unwrap_or(serde_json::Value::Null)
    }

    fn job_context_view(&self, job: &PendingJob) -> crate::views::JobContextView {
        let ctx = build_scoring_job_context_for_pending_job(
            job,
            &self.store_bloom_filter_missing_inputs_and_outputs_present,
            self.job_project_running_build_work_share,
            self.scored_at,
        );
        crate::views::JobContextView::new(&ctx, job, self.choice.as_ref())
    }

    fn blocked_by_running_builds(&self) -> bool {
        self.vetoed
            && self
                .rule_score_breakdown
                .vetoes
                .iter()
                .all(|veto| is_resource_saturation_veto(veto))
            && self
                .choice
                .as_ref()
                .is_none_or(|choice| choice.fit != RamFit::WaitsForLargerWorker)
    }

    fn refused_by_ram_or_cpu(&self) -> bool {
        self.rule_score_breakdown
            .vetoes
            .iter()
            .any(|veto| is_resource_saturation_veto(veto))
    }

    fn can_start_later(&self) -> bool {
        self.rule_score_breakdown
            .vetoes
            .iter()
            .all(|veto| is_resource_saturation_veto(veto))
            && self.choice.as_ref().is_none_or(|choice| {
                matches!(choice.fit, RamFit::Fits | RamFit::FitsOnceRamIsReleased)
            })
    }

    fn refused_by_low_memory(&self) -> bool {
        self.blocked_by_running_builds()
            && self
                .rule_score_breakdown
                .vetoes
                .iter()
                .any(|veto| veto == gradient_pool::score::rules::ResourceSaturationRule::NAME)
    }

    fn refused_only_by_transfer_limit(&self) -> bool {
        let rule = gradient_pool::score::rules::TransferLimitRule::NAME;
        let breakdown = &self.rule_score_breakdown;
        let points = breakdown.rules.get(rule).copied().unwrap_or(0.0);
        !wins(self)
            && breakdown.vetoes.iter().all(|veto| veto == rule)
            && self.total - points >= ASSIGN_FLOOR
    }

    fn build_job_context_view_json(&self, job: &PendingJob) -> serde_json::Value {
        serde_json::to_value(self.job_context_view(job)).unwrap_or(serde_json::Value::Null)
    }
}

fn build_scoring_job_context_for_pending_job<'a>(
    job: &PendingJob,
    score: &WorkerJobScore,
    project_work_share: Option<f32>,
    now: chrono::NaiveDateTime,
) -> JobContext<'a> {
    JobContext {
        missing_count: score.missing.path_count,
        missing_nar_size: score.missing.nar_size,
        missing_download_size: score.missing.download_size,
        outputs_present: score.outputs_present,
        substitute_outputs: job.substitute_outputs(),
        dependency_count: job.dependency_count(),
        queued_at: job.queued_at(),
        ready_at: job.ready_at(),
        project_work_share,
        prioritized: job.prioritized(),
        build_request: job.build_request(),
        ifd: job.ifd(),
        rescore_count: job.rescore_count(),
        now,
        ..JobContext::default()
    }
}

fn sort_scored_candidates_by_total_score_then_job_id(scored: &mut [(&str, ScoredCandidate)]) {
    scored.sort_by(|(id_a, a), (id_b, b)| {
        b.total
            .partial_cmp(&a.total)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| id_a.cmp(id_b))
    });
}

pub(crate) fn worker_capability_flags_allow_job(
    job: &PendingJob,
    capabilities: &GradientCapabilities,
) -> bool {
    match job {
        PendingJob::Exec(j) => {
            capabilities.exec && (capabilities.secrets || j.secrets.server_names().is_empty())
        }
        PendingJob::Eval(j) => WorkerCaps {
            capabilities: capabilities.clone(),
            ..WorkerCaps::default()
        }
        .allows_flake_job(&j.job, j.needs_project_secret_worker()),
        PendingJob::Compute(j) => gradient_pool::capability_flags_allow_job(capabilities, &j.job),
    }
}

fn job_eligible_for_caps(job: &PendingJob, caps: Option<&WorkerCaps>) -> bool {
    let Some(c) = caps else {
        return match job {
            PendingJob::Exec(_) => false,
            PendingJob::Eval(j) => j
                .job
                .supports_protocol(*gradient_wire::PROTO_VERSIONS.start()),
            PendingJob::Compute(j) => j.job.has_build_job_steps(),
        };
    };
    c.allowed_jobs.contains(job.worker_job())
        && match job {
            PendingJob::Exec(j) => {
                worker_capability_flags_allow_job(job, &c.capabilities) && j.fits(c)
            }
            PendingJob::Eval(j) => c.can_eval(&j.job, j.needs_project_secret_worker()),
            PendingJob::Compute(j) => c.can_run_compute(&j.job),
        }
}

pub(crate) struct AbortedJobs {
    pub evaluation: EvaluationId,
    pub shared_builds: HashSet<DerivationBuildId>,
}

impl AbortedJobs {
    pub fn contains(&self, job: &PendingJob) -> bool {
        match job.derivation_build() {
            Some(shared_build) => self.shared_builds.contains(&shared_build),
            None => job.evaluation_id() == self.evaluation,
        }
    }
}

pub(crate) fn visible_to(
    job: &PendingJob,
    authorized: &ProjectAccess,
    caps: Option<&WorkerCaps>,
) -> bool {
    authorized.contains(&job.project_id()) && job_eligible_for_caps(job, caps)
}

fn is_resource_saturation_veto(veto: &str) -> bool {
    veto == gradient_pool::score::rules::ResourceSaturationRule::NAME
        || veto == CoreSaturationRule::NAME
}

fn wins(sc: &ScoredCandidate) -> bool {
    !sc.vetoed && sc.total >= ASSIGN_FLOOR
}

fn job_score_minus_wait_until_free(sc: &ScoredCandidate, time_until_free: Option<Duration>) -> f64 {
    let wait_secs =
        time_until_free.unwrap_or_default().as_secs_f64() + sc.comparison_start_delay_secs();
    sc.total - wait_secs * ESTIMATED_TIME_POINTS_PER_SEC
}

fn worker_compare_value(sc: &ScoredCandidate, time_until_free: Option<Duration>) -> (f64, bool) {
    let can_use_all_cores_with_free_ram = sc
        .choice
        .as_ref()
        .is_none_or(|choice| choice.reason != CoreCountReason::FitsFreeRam);
    (
        job_score_minus_wait_until_free(sc, time_until_free),
        can_use_all_cores_with_free_ram,
    )
}

fn remaining_build_time(expected_end: Instant, now: Instant) -> Duration {
    expected_end
        .checked_duration_since(now)
        .unwrap_or_else(|| now.duration_since(expected_end))
}

#[derive(Debug, Clone, Copy)]
struct BuildSlot {
    free_after: Duration,
    ram_mb_released_by_job: Option<u64>,
}

impl BuildSlot {
    fn is_free_now(self) -> bool {
        self.ram_mb_released_by_job.is_none()
    }
}

#[derive(Debug, Clone)]
struct OtherWorkerForecast {
    slots_by_free_after: Vec<BuildSlot>,
    available_ram_mb: Option<u64>,
    claimed_ram_mb: u64,
}

impl OtherWorkerForecast {
    fn new(
        other: &HigherScoringWorker<'_>,
        instance: &InstanceContext,
        most_builds: usize,
        now: Instant,
    ) -> Self {
        let durations = other
            .caps
            .as_ref()
            .and_then(|caps| caps.metrics?.first_assignment_durations);
        let start_delay = Duration::from_secs_f64(
            instance.seconds_until_job_start(Some(&other.worker_id), durations),
        );
        let free_slots = match other.time_until_free {
            Some(_) => 0,
            None => (other.available_build_slots as usize).min(most_builds),
        };
        let free_now = BuildSlot {
            free_after: start_delay,
            ram_mb_released_by_job: None,
        };
        let mut slots_by_free_after: Vec<_> = std::iter::repeat_n(free_now, free_slots)
            .chain(other.expected_slot_releases.iter().filter_map(|release| {
                Some(BuildSlot {
                    free_after: remaining_build_time(release.expected_end?, now),
                    ram_mb_released_by_job: Some(release.ram_mb),
                })
            }))
            .collect();
        slots_by_free_after.sort_by_key(|slot| slot.free_after);
        Self {
            slots_by_free_after,
            available_ram_mb: other.available_ram_mb_now,
            claimed_ram_mb: 0,
        }
    }

    fn first_start_index(
        &self,
        start_delay_secs: f64,
        needed_ram_mb: u64,
        starts_now: bool,
    ) -> Option<usize> {
        let mut available_ram_mb = self.available_ram_mb;
        self.slots_by_free_after
            .iter()
            .take_while(|slot| slot.free_after.as_secs_f64() < start_delay_secs)
            .position(|slot| {
                let Some(released_mb) = slot.ram_mb_released_by_job else {
                    return starts_now;
                };
                available_ram_mb = available_ram_mb.map(|mb| mb + released_mb);
                needed_ram_mb == 0
                    || available_ram_mb.is_none_or(|mb| needed_ram_mb + self.claimed_ram_mb <= mb)
            })
    }

    fn occupy_slot(&mut self, index: usize, ram_mb: u64, build_secs: Option<f64>) -> BuildSlot {
        let slot = self.slots_by_free_after.remove(index);
        let released_mb = slot.ram_mb_released_by_job.unwrap_or(0);
        self.claimed_ram_mb += ram_mb.saturating_sub(released_mb);
        self.available_ram_mb = self
            .available_ram_mb
            .map(|mb| mb + released_mb.saturating_sub(ram_mb));
        if let Some(build_time) = build_secs.and_then(|secs| Duration::try_from_secs_f64(secs).ok())
        {
            let free_after = slot.free_after.saturating_add(build_time);
            let next = self
                .slots_by_free_after
                .partition_point(|other| other.free_after <= free_after);
            let taken = BuildSlot {
                free_after,
                ram_mb_released_by_job: Some(ram_mb),
            };
            self.slots_by_free_after.insert(next, taken);
        }
        slot
    }
}

fn can_wait_for_busy_worker(
    job: &PendingJob,
    own: &ScoredCandidate,
    other: &ScoredCandidate,
    time_until_free: Option<Duration>,
) -> bool {
    let Some(wait) = time_until_free else {
        return true;
    };
    let ready_for = (own.scored_at - job.ready_at())
        .to_std()
        .unwrap_or_default();
    matches!(job, PendingJob::Compute(build) if !build.chain.is_chain_step
        && build.critical_path_seconds < NO_WAIT_DOWNSTREAM_BUILD_SECONDS)
        && wait.as_secs_f64() <= missing_input_fetch_secs(own) - missing_input_fetch_secs(other)
        && ready_for < Duration::from_secs(MAX_BUSY_WORKER_WAIT_SECONDS)
}

fn missing_input_fetch_secs(sc: &ScoredCandidate) -> f64 {
    sc.rule_score_breakdown
        .estimate
        .as_ref()
        .map_or(0.0, |estimate| estimate.download_secs + estimate.path_secs)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RamCpuAmounts {
    ram_mb: u64,
    cpu_millicores: u64,
}

const SHORT_BUILD_TIME_LIMIT: Duration = Duration::from_secs(WAITING_BUILD_DELAY_LIMIT_SECS);
const SHORT_BUILD_OVERRUN_ACCEPT_LIMIT_PER_WAIT: u32 = 2;
const FREE_RAM_REPORT_SETTLE_TIME: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
struct WaitingBuild {
    job_id: String,
    total_needed: RamCpuAmounts,
    short_job_ids: HashSet<String>,
    short_builds_deadline: Instant,
    unblocked_check_time: Option<Instant>,
    overrun_allowance_left: u32,
}

impl WaitingBuild {
    fn refresh_short_build_reservation(
        &mut self,
        caps: &WorkerCaps,
        blocked: bool,
        block_by_other_jobs: bool,
        now: Instant,
    ) {
        let short_builds_deadline_passed = now >= self.short_builds_deadline;
        let blocked_by_resources_and_short_jobs = blocked && !self.short_job_ids.is_empty();
        self.unblocked_check_time = (short_builds_deadline_passed
            && !block_by_other_jobs
            && !blocked_by_resources_and_short_jobs)
            .then(|| self.unblocked_check_time.unwrap_or(now));
        let other_programs_use_ram =
            blocked && self.unblocked_for(FREE_RAM_REPORT_SETTLE_TIME, now);
        let short_build_overruns = short_builds_deadline_passed
            && blocked_by_resources_and_short_jobs
            && caps.job_end_resources.iter().any(|release| {
                self.short_job_ids.contains(&release.job_id)
                    && release
                        .expected_end
                        .is_none_or(|end| end + SHORT_BUILD_TIME_LIMIT <= now)
            });
        if block_by_other_jobs || other_programs_use_ram {
            self.short_builds_deadline = now + SHORT_BUILD_TIME_LIMIT;
            self.unblocked_check_time = None;
        } else if short_build_overruns && self.overrun_allowance_left > 0 {
            self.overrun_allowance_left -= 1;
            self.short_job_ids.clear();
            self.short_builds_deadline = now + SHORT_BUILD_TIME_LIMIT;
        }
    }

    fn unblocked_for(&self, duration: Duration, now: Instant) -> bool {
        self.unblocked_check_time
            .is_some_and(|since| now >= since + duration)
    }

    fn remaining_need(
        &self,
        metrics: &WorkerMetricsView,
        available_ram_mb: Option<u64>,
    ) -> RamCpuAmounts {
        let free_millicores = (u64::from(metrics.cpu_count) * 1_000)
            .saturating_sub(u64::from(metrics.running_build_millicores));
        RamCpuAmounts {
            ram_mb: self
                .total_needed
                .ram_mb
                .saturating_sub(available_ram_mb.unwrap_or(0)),
            cpu_millicores: self
                .total_needed
                .cpu_millicores
                .saturating_sub(free_millicores),
        }
    }

    fn enough_resources_freed_at(
        missing: RamCpuAmounts,
        caps: &WorkerCaps,
        now: Instant,
        unknown_end: Option<Instant>,
    ) -> Option<(Instant, RamCpuAmounts)> {
        if missing == RamCpuAmounts::default() {
            return None;
        }
        let mut releases: Vec<(Instant, u64, u64)> = caps
            .job_end_resources
            .iter()
            .filter_map(|release| {
                let end = release.expected_end.filter(|end| *end > now);
                Some((
                    end.or(unknown_end)?,
                    release.ram_mb,
                    u64::from(release.cpu_millicores),
                ))
            })
            .collect();
        releases.sort_unstable();
        releases
            .into_iter()
            .scan(
                RamCpuAmounts::default(),
                |released, (end, ram_mb, cpu_millicores)| {
                    released.ram_mb += ram_mb;
                    released.cpu_millicores += cpu_millicores;
                    Some((end, *released))
                },
            )
            .find(|(_, released)| {
                released.ram_mb >= missing.ram_mb
                    && released.cpu_millicores >= missing.cpu_millicores
            })
    }

    /// Two times bound the window where other builds can use the reserved RAM and cores. Only
    /// running jobs with a predicted finish contribute to `known_start`. All other running jobs
    /// count as already finished under `earliest_start`. Both times come from the reservations of
    /// running jobs because the free RAM the worker reports can be stale. Reported values affect
    /// only `free_ram_start` and can end the window before `short_builds_deadline`. Builds that
    /// finish before `short_builds_deadline` can start even with an unknown end time. These builds
    /// keep the worker busy.
    fn record_reserved_usage(
        &self,
        metrics: &mut WorkerMetricsView,
        caps: &WorkerCaps,
        now: Instant,
    ) {
        let missing = self.remaining_need(metrics, metrics.ram_unreserved_mb());
        let free_ram_need = self.remaining_need(metrics, metrics.ram_available_mb());
        let known_start = Self::enough_resources_freed_at(missing, caps, now, None);
        let free_ram_start = Self::enough_resources_freed_at(free_ram_need, caps, now, None);
        let earliest_start = Self::enough_resources_freed_at(missing, caps, now, Some(now))
            .map_or(now, |(start, _)| start);
        let latest_short_build_end = earliest_start.max(self.short_builds_deadline);
        let resources_needed_at = free_ram_start.map_or(latest_short_build_end, |(start, _)| {
            start.min(latest_short_build_end)
        });
        let released = known_start
            .filter(|(start, _)| *start == earliest_start)
            .map_or_else(
                || {
                    let releases = &caps.job_end_resources;
                    RamCpuAmounts {
                        ram_mb: minimum_released_for_shortfall(
                            missing.ram_mb,
                            releases.iter().map(|release| release.ram_mb),
                        ),
                        cpu_millicores: minimum_released_for_shortfall(
                            missing.cpu_millicores,
                            releases
                                .iter()
                                .map(|release| u64::from(release.cpu_millicores)),
                        ),
                    }
                },
                |(_, released)| released,
            );
        metrics.ram_reserved_for_waiting_build_mb =
            self.total_needed.ram_mb.saturating_sub(released.ram_mb);
        metrics.waiting_build_reserved_millicores = u32::try_from(
            self.total_needed
                .cpu_millicores
                .saturating_sub(released.cpu_millicores),
        )
        .unwrap_or(u32::MAX);
        metrics.waiting_build_resources_free_seconds = Some(
            resources_needed_at
                .saturating_duration_since(now)
                .as_secs_f64(),
        );
    }
}

fn minimum_released_for_shortfall(shortfall: u64, releases: impl Iterator<Item = u64>) -> u64 {
    let (too_small, sufficient): (Vec<u64>, Vec<u64>) =
        releases.partition(|released| *released < shortfall);
    sufficient
        .into_iter()
        .min()
        .filter(|_| too_small.iter().sum::<u64>() < shortfall)
        .unwrap_or(shortfall)
}

fn reserves_ram_while_held(job: &PendingJob, now: chrono::NaiveDateTime) -> bool {
    let held_secs = (now - job.ready_at()).num_seconds();
    job.prioritized()
        || held_secs >= gradient_pool::score::weights::HELD_BUILD_RESERVES_RAM_AFTER_SECS
}

fn worker_context_of<'a>(
    worker_id: Option<&'a str>,
    caps: Option<&'a WorkerCaps>,
) -> WorkerContext<'a> {
    match caps {
        Some(c) => WorkerContext {
            architectures: &c.architectures,
            system_features: &c.system_features,
            fetches_flakes: c.capabilities.network,
            metrics: c.metrics,
            worker_id,
            exec: c.exec.as_ref(),
            rejected_job_ids: None,
            waiting_build_id: None,
            running_build_phases: &c.running_build_phases,
        },
        None => WorkerContext {
            worker_id,
            ..WorkerContext::default()
        },
    }
}

fn exec_candidate(
    exec: &PendingExecJob,
    score: &WorkerJobScore,
    worker: &WorkerContext<'_>,
    peers: &[ExecPeer],
    now: chrono::NaiveDateTime,
) -> ScoredCandidate {
    let breakdown = exec.score_on(worker.exec, score.missing.nar_size, peers, now);
    ScoredCandidate {
        total: breakdown.total,
        choice: None,
        vetoed: !breakdown.vetoes.is_empty(),
        rule_score_breakdown: breakdown,
        store_bloom_filter_missing_inputs_and_outputs_present: score.clone(),
        job_project_running_build_work_share: None,
        scored_at: now,
    }
}

fn assignment_record_with_snapshots(
    worker_ctx: &WorkerContext<'_>,
    caps: Option<&WorkerCaps>,
    job_id: &str,
    job: &PendingJob,
    sc: &ScoredCandidate,
    instance: &gradient_pool::score::InstanceContext,
) -> AssignmentRecord {
    let worker_context = serde_json::to_value(crate::views::WorkerContextView::new(
        worker_ctx,
        caps.map(|c| c.capabilities.clone()).unwrap_or_default(),
    ))
    .unwrap_or(serde_json::Value::Null);
    let worker_id = worker_ctx.worker_id.unwrap_or_default();
    let instance_context =
        serde_json::to_value(instance.for_worker(worker_id)).unwrap_or(serde_json::Value::Null);
    assignment_record_for(
        job_id,
        job,
        DispatchedJobId::now_v7(),
        sc,
        worker_context,
        instance_context,
    )
}

fn assignment_record_for(
    job_id: &str,
    job: &PendingJob,
    assignment_id: DispatchedJobId,
    sc: &ScoredCandidate,
    worker_context: serde_json::Value,
    instance_context: serde_json::Value,
) -> AssignmentRecord {
    let (task, output_names) = match job {
        PendingJob::Compute(b) => (
            None,
            b.job.build.outputs.iter().map(|o| o.name.clone()).collect(),
        ),
        PendingJob::Eval(e) => (e.task_id, Vec::new()),
        PendingJob::Exec(r) => (Some(r.task_id), Vec::new()),
    };
    AssignmentRecord {
        job_id: job_id.to_owned(),
        assignment_id,
        kind: job.kind_disc(),
        derivation_build: job.derivation_build(),
        evaluation_id: job.evaluation_id(),
        project: job.project_id(),
        task,
        score: sc.total,
        queued_at: job.queued_at(),
        ready_at: job.ready_at(),
        score_breakdown: sc.score_breakdown_to_json(),
        worker_context,
        job_context: sc.build_job_context_view_json(job),
        instance_context,
        prior_refusals: None,
        substitute: matches!(job, PendingJob::Compute(b) if b.substitute),
        output_names,
        choice: sc.choice.clone(),
        slot_busy_seconds: sc.expected_slot_busy_seconds(job),
        exec: None,
    }
}

pub(crate) struct ProjectWorkShare {
    by_project: HashMap<ProjectId, f64>,
    total: f64,
}

impl ProjectWorkShare {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a share below one needs single precision"
    )]
    fn share(&self, project: ProjectId) -> Option<f32> {
        (self.total > 0.0)
            .then(|| (self.by_project.get(&project).copied().unwrap_or(0.0) / self.total) as f32)
    }
}

pub fn is_fetch_only(job: &FlakeJob) -> bool {
    job.steps.as_slice() == [FlakeStep::FetchFlake]
}

pub(crate) fn is_fetch_only_job(job: &PendingJob) -> bool {
    matches!(job, PendingJob::Eval(j) if is_fetch_only(&j.job))
}

fn mark_job_prioritized_if_in_evaluation_or_shared_builds(
    job: &mut PendingJob,
    evaluation: Option<EvaluationId>,
    shared_builds: &HashSet<DerivationBuildId>,
) {
    match job {
        PendingJob::Eval(e) if Some(e.evaluation_id) == evaluation => e.prioritized = true,
        PendingJob::Compute(b)
            if b.derivation_build
                .is_some_and(|shared_build| shared_builds.contains(&shared_build)) =>
        {
            b.prioritized = true
        }
        _ => {}
    }
}

#[derive(Debug, Clone, Default)]
pub struct WorkerJobScore {
    pub missing: PendingDownload,
    pub outputs_present: bool,
}

#[derive(Debug, Clone)]
pub struct PendingJobInfo {
    pub kind: DispatchedJobKind,
    pub evaluation_id: EvaluationId,
    pub derivation_build: Option<DerivationBuildId>,
    pub exec_job: Option<ExecJobId>,
    pub cluster_job: Option<ClusterJobId>,
    pub project: ProjectId,
    pub queued_at: chrono::NaiveDateTime,
    pub dependency_count: u32,
    pub pname: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BoardActiveJob {
    pub worker_id: String,
    pub project: ProjectId,
    pub kind: DispatchedJobKind,
    pub architecture: Option<String>,
    pub required_features: Vec<String>,
    pub fetch_step: bool,
    pub eval_step: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DecisionCandidate {
    pub id: DispatchedJobId,
    pub job_id: String,
    pub kind: i16,
    pub project: ProjectId,
    pub derivation_build: Option<DerivationBuildId>,
    pub evaluation_id: EvaluationId,
    pub pname: Option<String>,
    pub score: f64,
    pub won: bool,
    pub queued_at: chrono::NaiveDateTime,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct AssignDecision {
    pub at: chrono::NaiveDateTime,
    pub worker_id: String,
    pub kind: i16,
    pub winner: Option<String>,
    pub worker_context: serde_json::Value,
    pub instance_context: serde_json::Value,
    pub candidates: Vec<DecisionCandidate>,
}

#[derive(Debug)]
enum RecordedCandidateDetail {
    Scored {
        score_breakdown: Box<ScoreBreakdown>,
        job_context: Box<crate::views::JobContextView>,
    },
    Placed {
        score_breakdown: serde_json::Value,
        job_context: serde_json::Value,
    },
}

impl RecordedCandidateDetail {
    fn score_breakdown_json(&self) -> serde_json::Value {
        match self {
            Self::Scored {
                score_breakdown, ..
            } => serde_json::to_value(score_breakdown).unwrap_or(serde_json::Value::Null),
            Self::Placed {
                score_breakdown, ..
            } => score_breakdown.clone(),
        }
    }

    fn job_context_json(&self) -> serde_json::Value {
        match self {
            Self::Scored { job_context, .. } => {
                serde_json::to_value(job_context).unwrap_or(serde_json::Value::Null)
            }
            Self::Placed { job_context, .. } => job_context.clone(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct RecordedCandidate {
    summary: DecisionCandidate,
    detail: RecordedCandidateDetail,
}

#[derive(Debug)]
pub(crate) struct RecordedDecision {
    at: chrono::NaiveDateTime,
    worker_id: String,
    kind: i16,
    winner: Option<String>,
    worker_context: serde_json::Value,
    instance_context: serde_json::Value,
    pub(crate) candidates: Vec<RecordedCandidate>,
}

impl RecordedDecision {
    fn to_assign_decision(&self) -> AssignDecision {
        AssignDecision {
            at: self.at,
            worker_id: self.worker_id.clone(),
            kind: self.kind,
            winner: self.winner.clone(),
            worker_context: self.worker_context.clone(),
            instance_context: self.instance_context.clone(),
            candidates: self.candidates.iter().map(|c| c.summary.clone()).collect(),
        }
    }
}

fn build_decision_candidate(record: &AssignmentRecord, job: &PendingJob) -> RecordedCandidate {
    RecordedCandidate {
        summary: DecisionCandidate {
            id: DispatchedJobId::now_v7(),
            job_id: record.job_id.clone(),
            kind: i16::from(record.kind),
            project: record.project,
            derivation_build: record.derivation_build,
            evaluation_id: record.evaluation_id,
            pname: job.pname(),
            score: record.score,
            won: true,
            queued_at: record.queued_at,
        },
        detail: RecordedCandidateDetail::Placed {
            score_breakdown: record.score_breakdown.clone(),
            job_context: record.job_context.clone(),
        },
    }
}

fn build_rejected_candidate_entry(
    job_id: &str,
    sc: &ScoredCandidate,
    job: &PendingJob,
) -> RecordedCandidate {
    RecordedCandidate {
        summary: DecisionCandidate {
            id: DispatchedJobId::now_v7(),
            job_id: job_id.to_owned(),
            kind: i16::from(job.kind_disc()),
            project: job.project_id(),
            derivation_build: job.derivation_build(),
            evaluation_id: job.evaluation_id(),
            pname: job.pname(),
            score: sc.total,
            won: false,
            queued_at: job.queued_at(),
        },
        detail: RecordedCandidateDetail::Scored {
            score_breakdown: Box::new(sc.rule_score_breakdown.clone()),
            job_context: Box::new(sc.job_context_view(job)),
        },
    }
}

#[derive(Debug, Clone)]
pub struct CandidateDetail {
    pub id: DispatchedJobId,
    pub job_id: String,
    pub kind: i16,
    pub project: ProjectId,
    pub derivation_build: Option<DerivationBuildId>,
    pub evaluation_id: EvaluationId,
    pub pname: Option<String>,
    pub score: f64,
    pub won: bool,
    pub worker_id: String,
    pub scored_at: chrono::NaiveDateTime,
    pub queued_at: chrono::NaiveDateTime,
    pub score_breakdown: serde_json::Value,
    pub worker_context: serde_json::Value,
    pub job_context: serde_json::Value,
    pub instance_context: serde_json::Value,
}

const DECISION_RING_CAP: usize = 200;
const CANDIDATES_PER_DECISION: usize = 64;
pub const MAX_SCORED_JOBS_PER_REQUEST: usize = 512;
pub const SCORED_JOBS_PER_FREE_SLOT: usize = 64;
const MAX_PENDING_JOBS_VISITED_PER_WORKER_JOB_REQUEST: usize = 4 * MAX_SCORED_JOBS_PER_REQUEST;
const CHAIN_PRIORITY_BUILDS_PER_REQUEST: usize = 64;
const REJECTION_HOLD_DURATION: Duration = Duration::from_secs(30 * 60);

pub fn max_pending_jobs_to_score(remaining_job_slots: usize) -> usize {
    MAX_SCORED_JOBS_PER_REQUEST.min(SCORED_JOBS_PER_FREE_SLOT.saturating_mul(remaining_job_slots))
}

/// An idle worker can skip a build when another worker can get a higher score, such as an idle
/// worker with a free build slot or a busy worker with a slot that can become free within 30
/// seconds and more of the build's inputs already in its local store. Builds go to the worker
/// with the highest score, not to the worker that requested them first. Workers with a start delay
/// also see full workers here, with the predicted end times of their running jobs.
pub struct HigherScoringWorker<'a> {
    pub worker_id: String,
    pub authorized: ProjectAccess,
    pub caps: Option<WorkerCaps>,
    pub local_store: Option<&'a WorkerStorePathBloomFilter>,
    pub available_build_slots: u32,
    pub time_until_free: Option<Duration>,
    pub expected_slot_releases: Vec<gradient_pool::ExpectedJobRelease>,
    pub available_ram_mb_now: Option<u64>,
}

pub struct RankedCandidates {
    worker_id: String,
    pub(crate) scored: Vec<(String, ScoredCandidate)>,
    scored_job_count: usize,
    first_job_id: Option<String>,
    rejected_job_ids: HashSet<String>,
    exec_peers: Vec<ExecPeer>,
    free_slots_by_worker: HashMap<String, u32>,
    forecasts_by_worker: HashMap<String, OtherWorkerForecast>,
    jobs_left_to_others: HashSet<String>,
    pub(crate) worker_context: serde_json::Value,
    pub(crate) instance_context: serde_json::Value,
}

impl RankedCandidates {
    pub fn scored_pending_jobs(&self) -> usize {
        self.scored_job_count
    }

    fn take_scored_candidate(&mut self, job_id: &str) -> Option<ScoredCandidate> {
        let position = self.scored.iter().position(|(id, _)| id == job_id)?;
        Some(self.scored.remove(position).1)
    }
}

#[derive(Debug)]
struct ActiveJob {
    worker: String,
    assignment_id: DispatchedJobId,
    job: PendingJob,
    aborted_at: Option<Instant>,
    cluster: Option<ClusterAttemptId>,
    build_output_accepted: bool,
    missing_nar_size: Option<u64>,
    upload_expected_at: Option<Instant>,
    end_reported: bool,
}

impl ActiveJob {
    fn new(worker: &str, assignment_id: DispatchedJobId, job: PendingJob) -> Self {
        Self {
            worker: worker.to_owned(),
            assignment_id,
            job,
            aborted_at: None,
            cluster: None,
            build_output_accepted: false,
            missing_nar_size: None,
            upload_expected_at: None,
            end_reported: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Reattached {
    pub job_id: String,
    pub assignment_id: DispatchedJobId,
    pub job: PendingJob,
    pub cluster: Option<ClusterAttemptId>,
}

impl Reattached {
    pub fn single(job_id: String, assignment_id: DispatchedJobId, job: PendingJob) -> Self {
        Self {
            job_id,
            assignment_id,
            job,
            cluster: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LostMember {
    pub attempt: ClusterAttemptId,
    pub assignment_id: DispatchedJobId,
    pub key: String,
    pub job: PendingJob,
}

#[derive(Debug, Default)]
pub struct RevokedJobs {
    pub requeued_jobs: Vec<(String, DispatchedJobId)>,
    pub cluster_members: Vec<LostMember>,
}

impl RevokedJobs {
    pub fn is_empty(&self) -> bool {
        self.requeued_jobs.is_empty() && self.cluster_members.is_empty()
    }

    pub fn contains_job(&self, job_id: &str) -> bool {
        self.requeued_jobs.iter().any(|(key, _)| key == job_id)
            || self.cluster_members.iter().any(|lost| lost.key == job_id)
    }
}

#[derive(Debug, Default)]
pub struct Disconnected {
    pub requeued: Vec<DispatchedJobId>,
    pub requeued_keys: Vec<String>,
    pub cluster_members: Vec<LostMember>,
    pub observed_peak_ram_mb: HashMap<String, u64>,
    pub held_dispatch_ids: Vec<DispatchedJobId>,
}

#[derive(Debug)]
pub struct AwaitingReclaim {
    pub worker: String,
    pub assignment_id: DispatchedJobId,
    pub job: Option<PendingJob>,
    pub deadline: Instant,
    pub observed_peak_ram_mb: Option<u64>,
    pub cluster_attempt_id: Option<ClusterAttemptId>,
}

#[derive(Debug)]
pub enum JobHolderAnswer {
    AskingWorker {
        job: Box<PendingJob>,
        assignment_id: DispatchedJobId,
    },
    NotHolder,
    UnknownHolder,
}

#[derive(Debug, Default)]
pub struct HeldReclaim {
    pub reattached: Vec<Reattached>,
    pub unresolved: Vec<DispatchedJobId>,
    pub seeded: Vec<(String, AwaitingReclaim)>,
    pub revoked: RevokedJobs,
}

#[derive(Debug, Default)]
pub struct RefusedAndRevokedReattachedJobs {
    pub refused: Vec<Reattached>,
    pub revoked: RevokedJobs,
}

pub fn reclaim_grace(configured: Duration, exits_at: Option<Instant>, now: Instant) -> Duration {
    exits_at.map_or(configured, |exits_at| {
        configured.min(exits_at.saturating_duration_since(now))
    })
}

#[cfg(test)]
#[derive(Debug, Default)]
pub struct TrackedKeys {
    pub pending: Vec<String>,
    pub active: Vec<String>,
    pub cluster_book: Vec<String>,
    pub awaiting_reclaim: Vec<String>,
}

#[derive(Debug, Default)]
pub struct JobTracker {
    pending: PendingJobs,
    pending_build_job_by_derivation: HashMap<DerivationId, String>,
    active: HashMap<String, ActiveJob>,
    decisions: VecDeque<RecordedDecision>,
    clusters: ClusterBook,
    waiting_builds: HashMap<String, WaitingBuild>,
    awaiting_reclaim: HashMap<String, AwaitingReclaim>,
    connected_non_draining_workers_with_project_access_and_capabilities:
        Vec<(String, ProjectAccess, WorkerCaps)>,
    worker_indexes_by_total_ram_desc: Vec<usize>,
    worker_indexes_by_build_ram_desc: Vec<usize>,
    disconnected_workers_available_until: HashMap<String, (ProjectAccess, WorkerCaps, Instant)>,
    other_server_workers: Vec<(String, ProjectAccess, WorkerCaps)>,
    latest_storage_backlog: StorageBacklogSnapshot,
    rejected_job_times_by_worker: HashMap<String, HashMap<String, Instant>>,
    refusals: JobRefusals,
    worker_eligible_job_counts: WorkerVisibleQueueCounts,
    proxy_queue_totals: ProxyQueueTotals,
    proxies: Vec<ProxyWithVmKinds>,
    other_server_job_ids: HashSet<String>,
    server_averages_24h: Arc<InstanceContext>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StorageBacklogSnapshot {
    pub download_secs: f64,
    pub upload_secs: f64,
    pub builds_held_by_transfer_limit: usize,
}

impl JobTracker {
    pub fn latest_storage_backlog(&self) -> StorageBacklogSnapshot {
        self.latest_storage_backlog
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn replace_connected_workers(
        &mut self,
        new_connected_non_draining_workers: Vec<(String, ProjectAccess, WorkerCaps)>,
    ) {
        let previous = std::mem::replace(
            &mut self.connected_non_draining_workers_with_project_access_and_capabilities,
            new_connected_non_draining_workers,
        );
        self.worker_eligible_job_counts.recount_changed_workers(
            &previous,
            &self.connected_non_draining_workers_with_project_access_and_capabilities,
            self.pending.values(),
        );
        self.prune_and_record_disconnected_workers(previous);
        for proxy in &mut self.proxies {
            proxy.record_reported_vm_memory(
                self.connected_non_draining_workers_with_project_access_and_capabilities
                    .iter()
                    .chain(&self.other_server_workers)
                    .map(|(.., caps)| caps),
            );
        }
        let workers = &self.connected_non_draining_workers_with_project_access_and_capabilities;
        let indexes_desc = |ram_mb_of: &dyn Fn(&WorkerCaps) -> Option<u64>| {
            let mut indexes: Vec<(u64, usize)> = workers
                .iter()
                .enumerate()
                .filter_map(|(index, (.., caps))| Some((ram_mb_of(caps)?, index)))
                .filter(|(ram_mb, _)| *ram_mb > 0)
                .collect();
            indexes.sort_unstable_by_key(|&(ram_mb, _)| std::cmp::Reverse(ram_mb));
            indexes.into_iter().map(|(_, index)| index).collect()
        };
        self.worker_indexes_by_total_ram_desc = indexes_desc(&total_ram_mb);
        self.worker_indexes_by_build_ram_desc = indexes_desc(&single_build_memory_mb);
    }

    fn prune_and_record_disconnected_workers(
        &mut self,
        previous: Vec<(String, ProjectAccess, WorkerCaps)>,
    ) {
        let now = Instant::now();
        let connected: HashSet<&str> = self
            .connected_non_draining_workers_with_project_access_and_capabilities
            .iter()
            .map(|(id, ..)| id.as_str())
            .collect();
        self.disconnected_workers_available_until
            .retain(|id, (.., until)| *until > now && !connected.contains(id.as_str()));
        self.disconnected_workers_available_until.extend(
            previous
                .into_iter()
                .filter(|(id, ..)| !connected.contains(id.as_str()))
                .map(|(id, access, caps)| (id, (access, caps, now + ASSIGNMENT_RECLAIM_GRACE))),
        );
    }

    pub(crate) fn forget_draining_workers(&mut self, is_draining: impl Fn(&str) -> bool) {
        self.disconnected_workers_available_until
            .retain(|id, _| !is_draining(id));
    }

    pub(crate) fn replace_other_server_workers(
        &mut self,
        workers: Vec<(String, ProjectAccess, WorkerCaps)>,
    ) {
        self.other_server_workers = workers;
    }

    pub(crate) fn replace_worker_vm_kinds(&mut self, mut proxies: Vec<ProxyWithVmKinds>) {
        proxies.retain(|proxy| !proxy.vm_kinds.is_empty());
        if same_job_eligibility_for_proxies(&self.proxies, &proxies) {
            return;
        }
        for proxy in &mut proxies {
            proxy.keep_reported_vm_memory(&self.proxies);
        }
        self.proxies = proxies;
        self.recompute_proxy_queue_totals();
    }

    fn recompute_proxy_queue_totals(&mut self) {
        self.proxy_queue_totals = ProxyQueueTotals::default();
        for (job_id, job) in self.pending.iter() {
            if !self.other_server_job_ids.contains(job_id) {
                self.proxy_queue_totals
                    .add(job_id, job, &self.proxies, &self.server_averages_24h);
            }
        }
    }

    pub(crate) fn set_other_server_job_ids(&mut self, job_ids: HashSet<String>) {
        let previous = std::mem::replace(&mut self.other_server_job_ids, job_ids);
        let changed: Vec<String> = previous
            .symmetric_difference(&self.other_server_job_ids)
            .cloned()
            .collect();
        for job_id in changed {
            self.update_proxy_queued_totals(&job_id);
        }
    }

    pub(crate) fn set_server_averages_24h(&mut self, averages: Arc<InstanceContext>) {
        let previous = std::mem::replace(&mut self.server_averages_24h, averages);
        if average_became_available(&previous, &self.server_averages_24h) {
            self.recompute_proxy_queue_totals();
        }
    }

    pub(crate) fn replace_input_fetches(&mut self, fetches: Vec<UnassignedFetchWithProxyWorkers>) {
        self.proxy_queue_totals.replace_input_fetches(fetches);
    }

    pub(crate) fn proxy_queued_work_by_architecture(
        &self,
        proxy_worker_id: &str,
    ) -> Vec<(String, JobTotals)> {
        self.proxy_queue_totals.totals_of(proxy_worker_id)
    }

    pub(crate) fn proxy_queued_work_by_architecture_and_job_size(
        &self,
        proxy_worker_id: &str,
    ) -> Vec<JobSizeTotals> {
        self.proxy_queue_totals
            .queued_work_by_arch_size(proxy_worker_id)
    }

    fn update_proxy_queued_totals(&mut self, job_id: &str) {
        match self.pending.get(job_id) {
            Some(job) if !self.other_server_job_ids.contains(job_id) => {
                self.proxy_queue_totals
                    .add(job_id, job, &self.proxies, &self.server_averages_24h);
            }
            Some(_) | None => self.proxy_queue_totals.remove(job_id),
        }
    }

    pub fn schedulable_workers(&self) -> &[(String, ProjectAccess, WorkerCaps)] {
        &self.connected_non_draining_workers_with_project_access_and_capabilities
    }

    pub fn count_eligible_queued_jobs(&self, worker_id: &str, kind: &JobKind) -> u32 {
        self.worker_eligible_job_counts
            .eligible_queued_job_count(worker_id, kind)
            .unwrap_or(0)
    }

    fn pending_jobs_visited_limit(&self, worker_id: &str, kind: &JobKind) -> usize {
        self.worker_eligible_job_counts
            .eligible_queued_job_count(worker_id, kind)
            .map_or(MAX_PENDING_JOBS_VISITED_PER_WORKER_JOB_REQUEST, |count| {
                MAX_PENDING_JOBS_VISITED_PER_WORKER_JOB_REQUEST.min(count as usize)
            })
    }

    fn largest_visible_connected_worker_ram_mb_for_pending_job(
        &self,
        job: &PendingJob,
    ) -> Option<u64> {
        let workers = &self.connected_non_draining_workers_with_project_access_and_capabilities;
        self.worker_indexes_by_total_ram_desc
            .iter()
            .map(|&index| &workers[index])
            .find(|(_, access, caps)| visible_to(job, access, Some(caps)))
            .and_then(|(_, _, caps)| total_ram_mb(caps))
    }

    fn best_memory_offer(&self, job_id: &str, job: &PendingJob) -> Option<u64> {
        let now = Instant::now();
        let accepting_mb = self.best_memory_offer_filtered(job, |worker| {
            !self.worker_rejected_job(worker, job_id, now)
        });
        let best_possible_attempt_killed = job
            .attempts_killed_for_memory()
            .iter()
            .any(|kill| kill.is_best_possible_attempt(accepting_mb.unwrap_or(0)));
        if best_possible_attempt_killed {
            self.best_retry_memory_offer(job)
        } else {
            accepting_mb
        }
    }

    pub(crate) fn best_retry_memory_offer(&self, job: &PendingJob) -> Option<u64> {
        self.best_memory_offer_filtered(job, |_| true)
    }

    fn best_memory_offer_filtered(
        &self,
        job: &PendingJob,
        includes_worker: impl Fn(&str) -> bool,
    ) -> Option<u64> {
        let now = Instant::now();
        let workers = &self.connected_non_draining_workers_with_project_access_and_capabilities;
        let usable = |id: &str, access: &ProjectAccess, caps: &WorkerCaps| {
            includes_worker(id) && visible_to(job, access, Some(caps))
        };
        let connected = self
            .worker_indexes_by_build_ram_desc
            .iter()
            .map(|&index| &workers[index])
            .find(|(id, access, caps)| usable(id, access, caps));
        let disconnected = self
            .disconnected_workers_available_until
            .iter()
            .filter(|(id, (access, caps, until))| *until > now && usable(id, access, caps))
            .map(|(_, (_, caps, _))| caps);
        connected
            .into_iter()
            .chain(
                self.other_server_workers
                    .iter()
                    .filter(|(id, access, caps)| usable(id, access, caps)),
            )
            .map(|(.., caps)| caps)
            .chain(disconnected)
            .filter_map(single_build_memory_mb)
            .chain(
                self.proxies
                    .iter()
                    .flat_map(|proxy| proxy.vm_memory_offers(job)),
            )
            .max()
    }

    pub(crate) fn pending_memory_need_by_build(&self) -> HashMap<DerivationBuildId, u64> {
        self.pending
            .iter()
            .filter_map(|(job_id, job)| {
                let (_, build) = job.derivation_build_job()?;
                if job.attempts_killed_for_memory().is_empty() || build.substitute {
                    return None;
                }
                let limits = self.next_attempt_limits(job_id, job);
                limits
                    .max_cores
                    .is_none()
                    .then_some((build.derivation_build?, limits.min_build_memory_mb))
            })
            .collect()
    }

    fn next_attempt_limits(&self, job_id: &str, job: &PendingJob) -> NextAttemptLimits {
        next_attempt_limits(
            job.attempts_killed_for_memory(),
            self.best_memory_offer(job_id, job).unwrap_or(0),
        )
    }

    #[cfg(test)]
    pub(crate) fn recorded_decisions(&self) -> Vec<&RecordedDecision> {
        self.decisions.iter().collect()
    }

    #[cfg(test)]
    pub fn expire_all_rejection_holds(&mut self) {
        self.rejected_job_times_by_worker.clear();
    }

    #[cfg(test)]
    pub fn disconnected_worker_count(&self) -> usize {
        self.disconnected_workers_available_until.len()
    }

    #[cfg(test)]
    pub fn expire_disconnected_workers(&mut self) {
        self.disconnected_workers_available_until.clear();
    }

    #[cfg(test)]
    pub fn active_worker(&self, job_id: &str) -> Option<String> {
        self.active.get(job_id).map(|a| a.worker.clone())
    }

    #[cfg(test)]
    pub fn tracked_keys(&self) -> TrackedKeys {
        TrackedKeys {
            pending: self.pending.keys().cloned().collect(),
            active: self.active.keys().cloned().collect(),
            cluster_book: self.clusters.jobs().map(|(key, _)| key.clone()).collect(),
            awaiting_reclaim: self.awaiting_reclaim.keys().cloned().collect(),
        }
    }

    pub fn add_pending(&mut self, job_id: String, job: PendingJob) {
        // Two dispatch passes both clear the `contains_job` filter ahead of the enqueue. Jobs
        // already pending or active stay as they are under the tracker write lock.
        if self.pending.contains_key(&job_id) || self.active.contains_key(&job_id) {
            return;
        }
        self.insert_pending_job(job_id, job);
    }

    fn insert_pending_job(&mut self, job_id: String, job: PendingJob) {
        self.remove_pending_job(&job_id);
        self.worker_eligible_job_counts
            .increment_eligible_worker_counts(
                &job,
                &self.connected_non_draining_workers_with_project_access_and_capabilities,
            );
        if let Some((_, build)) = job.derivation_build_job() {
            self.pending_build_job_by_derivation
                .insert(build.derivation, job_id.clone());
        }
        self.pending.insert(job_id.clone(), job);
        self.update_proxy_queued_totals(&job_id);
    }

    fn remove_pending_job(&mut self, job_id: &str) -> Option<PendingJob> {
        self.refusals.forget(job_id);
        let job = self.pending.remove(job_id)?;
        self.proxy_queue_totals.remove(job_id);
        if let Some((_, build)) = job.derivation_build_job() {
            self.pending_build_job_by_derivation
                .remove(&build.derivation);
        }
        self.worker_eligible_job_counts
            .decrement_queued_jobs_for_eligible_workers(
                &job,
                &self.connected_non_draining_workers_with_project_access_and_capabilities,
            );
        Some(job)
    }

    fn push_decision(&mut self, decision: RecordedDecision) {
        if self.decisions.len() >= DECISION_RING_CAP {
            self.decisions.pop_front();
        }

        self.decisions.push_back(decision);
    }

    pub fn recent_decisions(&self) -> Vec<AssignDecision> {
        self.decisions
            .iter()
            .rev()
            .map(RecordedDecision::to_assign_decision)
            .collect()
    }

    pub fn candidate_detail(&self, id: DispatchedJobId) -> Option<CandidateDetail> {
        for d in self.decisions.iter().rev() {
            if let Some(c) = d.candidates.iter().find(|c| c.summary.id == id) {
                let s = &c.summary;
                return Some(CandidateDetail {
                    id: s.id,
                    job_id: s.job_id.clone(),
                    kind: s.kind,
                    project: s.project,
                    derivation_build: s.derivation_build,
                    evaluation_id: s.evaluation_id,
                    pname: s.pname.clone(),
                    score: s.score,
                    won: s.won,
                    worker_id: d.worker_id.clone(),
                    scored_at: d.at,
                    queued_at: s.queued_at,
                    score_breakdown: c.detail.score_breakdown_json(),
                    worker_context: d.worker_context.clone(),
                    job_context: c.detail.job_context_json(),
                    instance_context: d.instance_context.clone(),
                });
            }
        }

        None
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "arg-heavy; refactor tracked in #503"
    )]
    pub fn rank_jobs_of_kind(
        &mut self,
        worker_id: &str,
        authorized: &ProjectAccess,
        caps: Option<&WorkerCaps>,
        local_store: Option<&WorkerStorePathBloomFilter>,
        kind: &JobKind,
        policy: &dyn ScoringPolicy,
        instance: &gradient_pool::score::InstanceContext,
        exec_peers: &[ExecPeer],
        higher_scoring_workers: &[HigherScoringWorker<'_>],
        remaining_job_slots: usize,
    ) -> RankedCandidates {
        let builds = matches!(kind, JobKind::Build);
        let shares = self.project_work_shares(policy, instance);
        let rejected = self.rejected_job_ids(worker_id, Instant::now());
        let alone = WorkerContext {
            rejected_job_ids: Some(&rejected),
            ..worker_context_of(Some(worker_id), caps)
        };
        let veto_all_builds = builds && policy.vetoes_all_builds(&alone);
        let waiting = (builds && !veto_all_builds)
            .then(|| {
                self.recheck_waiting_build(
                    worker_id,
                    authorized,
                    caps,
                    local_store,
                    &shares,
                    policy,
                    instance,
                    &alone,
                )
            })
            .flatten();
        let (waiting_id, waiting_candidate) = match waiting {
            Some((id, sc)) => (Some(id), Some(sc)),
            None => (None, None),
        };
        let waiting_wins = waiting_id
            .as_ref()
            .zip(waiting_candidate.as_ref())
            .filter(|(_, sc)| wins(sc))
            .map(|(id, _)| id.clone());
        let worker_ctx = self.beside_waiting_build(worker_id, alone, caps);
        let mut refusals = std::mem::take(&mut self.refusals);
        let mut scored = self.score_candidates(
            worker_id,
            local_store,
            authorized,
            caps,
            kind,
            &shares,
            policy,
            instance,
            &worker_ctx,
            exec_peers,
            veto_all_builds,
            remaining_job_slots,
        );
        let scored_job_count = scored.len();
        if let (Some(id), Some(alone)) = (waiting_id.as_deref(), waiting_candidate) {
            match scored.iter_mut().find(|(scored_id, _)| *scored_id == id) {
                Some((_, beside)) => *beside = alone,
                None => scored.push((id, alone)),
            }
        }
        for (id, sc) in scored.iter().filter(|(_, sc)| !wins(sc)) {
            refusals.record_refusal(
                id,
                worker_id,
                refusing_rules(&sc.rule_score_breakdown),
                sc.scored_at,
                || self.pending.get(id).map(PendingJob::ready_at),
            );
        }
        sort_scored_candidates_by_total_score_then_job_id(&mut scored);
        let next_waiting_build = caps
            .filter(|_| builds)
            .and_then(|caps| self.select_ram_reservation_build(worker_id, &scored, caps, instance));
        let builds_held_by_transfer_limit = builds.then(|| {
            scored
                .iter()
                .filter(|(_, sc)| sc.refused_only_by_transfer_limit())
                .count()
        });
        let scored: Vec<(String, ScoredCandidate)> = scored
            .into_iter()
            .enumerate()
            .filter(|(index, (_, sc))| *index < CANDIDATES_PER_DECISION || wins(sc))
            .map(|(_, (id, sc))| (id.to_owned(), sc))
            .collect();
        self.refusals = refusals;
        let worker_context = serde_json::to_value(crate::views::WorkerContextView::new(
            &worker_ctx,
            caps.map(|c| c.capabilities.clone()).unwrap_or_default(),
        ))
        .unwrap_or(serde_json::Value::Null);
        let mut ranked = RankedCandidates {
            worker_id: worker_id.to_owned(),
            scored,
            scored_job_count,
            first_job_id: None,
            rejected_job_ids: HashSet::new(),
            exec_peers: exec_peers.to_vec(),
            free_slots_by_worker: HashMap::new(),
            forecasts_by_worker: HashMap::new(),
            jobs_left_to_others: HashSet::new(),
            worker_context,
            instance_context: serde_json::to_value(instance.for_worker(worker_id))
                .unwrap_or(serde_json::Value::Null),
        };
        if let Some(waiting_build) = next_waiting_build {
            self.waiting_builds
                .insert(worker_id.to_owned(), waiting_build);
        } else {
            ranked.first_job_id = waiting_wins.or_else(|| {
                self.first_build_no_better_idle_worker(
                    &mut ranked,
                    higher_scoring_workers,
                    &shares,
                    policy,
                    instance,
                )
            });
        }
        if let Some(builds_held_by_transfer_limit) = builds_held_by_transfer_limit {
            self.latest_storage_backlog = StorageBacklogSnapshot {
                download_secs: instance.storage_backlog.download_secs,
                upload_secs: instance.storage_backlog.upload_secs,
                builds_held_by_transfer_limit,
            };
        }

        ranked.rejected_job_ids = rejected;
        ranked
    }

    pub fn assign_next_passing_candidate(
        &mut self,
        ranked: &mut RankedCandidates,
        caps: Option<&WorkerCaps>,
        local_store: Option<&WorkerStorePathBloomFilter>,
        higher_scoring_workers: &[HigherScoringWorker<'_>],
        policy: &dyn ScoringPolicy,
        instance: &gradient_pool::score::InstanceContext,
    ) -> Option<Assignment> {
        if let Some(job_id) = ranked.first_job_id.take() {
            let sc = ranked.take_scored_candidate(&job_id)?;
            return self.assign_candidate(ranked, &job_id, &sc, caps, local_store);
        }
        let shares = self.project_work_shares(policy, instance);
        loop {
            let job_id = self.first_build_no_better_idle_worker(
                ranked,
                higher_scoring_workers,
                &shares,
                policy,
                instance,
            )?;
            ranked.take_scored_candidate(&job_id);
            let Some(job) = self.pending.get(&job_id) else {
                continue;
            };
            let worker_now = self.beside_waiting_build(
                &ranked.worker_id,
                WorkerContext {
                    rejected_job_ids: Some(&ranked.rejected_job_ids),
                    ..worker_context_of(Some(&ranked.worker_id), caps)
                },
                caps,
            );
            let recomputed_job_score = self.score_job(
                &job_id,
                job,
                &score_worker_job_by_missing_inputs(local_store, job),
                &shares,
                policy,
                instance,
                &worker_now,
                &ranked.exec_peers,
                gradient_types::now(),
            );
            if wins(&recomputed_job_score) {
                return self.assign_candidate(
                    ranked,
                    &job_id,
                    &recomputed_job_score,
                    caps,
                    local_store,
                );
            }
            self.refusals.record_refusal(
                &job_id,
                &ranked.worker_id,
                refusing_rules(&recomputed_job_score.rule_score_breakdown),
                recomputed_job_score.scored_at,
                || Some(job.ready_at()),
            );
        }
    }

    fn assign_candidate(
        &mut self,
        ranked: &RankedCandidates,
        job_id: &str,
        sc: &ScoredCandidate,
        caps: Option<&WorkerCaps>,
        local_store: Option<&WorkerStorePathBloomFilter>,
    ) -> Option<Assignment> {
        let record = assignment_record_for(
            job_id,
            self.pending.get(job_id)?,
            DispatchedJobId::now_v7(),
            sc,
            ranked.worker_context.clone(),
            ranked.instance_context.clone(),
        );
        let upload_expected_at = sc
            .rule_score_breakdown
            .estimate
            .as_ref()
            .map(gradient_pool::score::rules::transfer_limit::secs_until_upload)
            .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
            .and_then(|secs| Instant::now().checked_add(secs));

        let assignment =
            self.assign_pending(&ranked.worker_id, job_id, record, caps, local_store)?;
        if let Some(active) = self.active.get_mut(job_id) {
            active.upload_expected_at = upload_expected_at;
        }
        let is_short = sc
            .rule_score_breakdown
            .estimate
            .as_ref()
            .and_then(TimeEstimate::known_total_secs)
            .is_some_and(|secs| secs <= SHORT_BUILD_TIME_LIMIT.as_secs_f64());
        if let Some(waiting) = self
            .waiting_builds
            .get_mut(&ranked.worker_id)
            .filter(|_| is_short)
        {
            waiting.short_job_ids.insert(job_id.to_owned());
        }
        Some(assignment)
    }

    pub(crate) fn job_fits_worker(
        &self,
        job: &PendingJob,
        local_store: Option<&WorkerStorePathBloomFilter>,
        worker_ctx: &WorkerContext<'_>,
        policy: &dyn ScoringPolicy,
        instance: &gradient_pool::score::InstanceContext,
    ) -> bool {
        let sc = self.score_job(
            &job.job_key(),
            job,
            &score_worker_job_by_missing_inputs(local_store, job),
            &self.project_work_shares(policy, instance),
            policy,
            instance,
            worker_ctx,
            &[],
            gradient_types::now(),
        );
        !sc.rule_score_breakdown
            .vetoes
            .iter()
            .any(|veto| is_resource_saturation_veto(veto))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "arg-heavy; refactor tracked in #503"
    )]
    fn recheck_waiting_build(
        &mut self,
        worker_id: &str,
        authorized: &ProjectAccess,
        caps: Option<&WorkerCaps>,
        local_store: Option<&WorkerStorePathBloomFilter>,
        shares: &ProjectWorkShare,
        policy: &dyn ScoringPolicy,
        instance: &gradient_pool::score::InstanceContext,
        alone: &WorkerContext<'_>,
    ) -> Option<(String, ScoredCandidate)> {
        let waiting = self.waiting_builds.get(worker_id)?;
        let job_id = waiting.job_id.clone();
        let score_on = |worker_ctx: &WorkerContext<'_>| {
            let job = self.pending.get(&job_id)?;
            let worker_ctx = WorkerContext {
                waiting_build_id: Some(&job_id),
                ..*worker_ctx
            };
            visible_to(job, authorized, caps).then(|| {
                self.score_job(
                    &job_id,
                    job,
                    &score_worker_job_by_missing_inputs(local_store, job),
                    shares,
                    policy,
                    instance,
                    &worker_ctx,
                    &[],
                    gradient_types::now(),
                )
            })
        };
        let rescored = score_on(alone).filter(ScoredCandidate::can_start_later);
        let updated = rescored.as_ref().zip(caps).and_then(|(sc, caps)| {
            let mut updated = WaitingBuild {
                total_needed: self
                    .plan_waiting_jobs(&job_id, sc, caps, instance)?
                    .total_needed,
                ..waiting.clone()
            };
            updated.short_job_ids.retain(|short_job_id| {
                caps.job_end_resources
                    .iter()
                    .any(|release| release.job_id == *short_job_id)
            });
            let now = Instant::now();
            let blocked = sc.refused_by_ram_or_cpu();
            let block_by_other_jobs = blocked && {
                let caps_without_short_jobs = caps.without_running_jobs(&updated.short_job_ids);
                let metrics = caps_without_short_jobs.metrics.unwrap_or_default();
                let missing = updated.remaining_need(&metrics, metrics.ram_unreserved_mb());
                let enough_resources_by_deadline = WaitingBuild::enough_resources_freed_at(
                    missing,
                    &caps_without_short_jobs,
                    now,
                    None,
                )
                .is_some_and(|(end, _)| end <= updated.short_builds_deadline);
                !enough_resources_by_deadline
                    && score_on(&WorkerContext {
                        rejected_job_ids: alone.rejected_job_ids,
                        ..worker_context_of(Some(worker_id), Some(&caps_without_short_jobs))
                    })
                    .is_some_and(|sc| sc.refused_by_ram_or_cpu())
            };
            updated.refresh_short_build_reservation(caps, blocked, block_by_other_jobs, now);
            (blocked || wins(sc)).then_some(updated)
        });
        match updated {
            Some(updated) => self.waiting_builds.insert(worker_id.to_owned(), updated),
            None => self.waiting_builds.remove(worker_id),
        };

        rescored.map(|sc| (job_id, sc))
    }

    fn beside_waiting_build<'a>(
        &self,
        worker_id: &str,
        mut worker_ctx: WorkerContext<'a>,
        caps: Option<&WorkerCaps>,
    ) -> WorkerContext<'a> {
        if let (Some(metrics), Some(waiting), Some(caps)) = (
            worker_ctx.metrics.as_mut(),
            self.waiting_builds.get(worker_id),
            caps,
        ) {
            waiting.record_reserved_usage(metrics, caps, Instant::now());
        }

        worker_ctx
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "arg-heavy; refactor tracked in #503"
    )]
    pub(crate) fn queued_build_scores_higher(
        &self,
        worker_id: &str,
        job_id: &str,
        job: &PendingJob,
        missing_inputs: &WorkerJobScore,
        policy: &dyn ScoringPolicy,
        instance: &gradient_pool::score::InstanceContext,
        local_store: Option<&WorkerStorePathBloomFilter>,
        authorized: &ProjectAccess,
        caps: Option<&WorkerCaps>,
    ) -> bool {
        if self.count_eligible_queued_jobs(worker_id, &JobKind::Build) == 0 {
            return false;
        }
        let shares = self.project_work_shares(policy, instance);
        let rejected = self.rejected_job_ids(worker_id, Instant::now());
        let alone = WorkerContext {
            rejected_job_ids: Some(&rejected),
            ..worker_context_of(Some(worker_id), caps)
        };
        let worker_ctx = self.beside_waiting_build(worker_id, alone, caps);
        let own = self.score_job(
            job_id,
            job,
            missing_inputs,
            &shares,
            policy,
            instance,
            &worker_ctx,
            &[],
            gradient_types::now(),
        );
        !wins(&own)
            || self
                .score_candidates(
                    worker_id,
                    local_store,
                    authorized,
                    caps,
                    &JobKind::Build,
                    &shares,
                    policy,
                    instance,
                    &worker_ctx,
                    &[],
                    false,
                    1,
                )
                .iter()
                .any(|(_, queued)| wins(queued) && queued.total > own.total)
    }

    fn ram_mb_beside_waiting_build(&self, worker_id: &str, job_id: &str, needed_mb: u64) -> u64 {
        let waiting_build_mb = self
            .waiting_builds
            .get(worker_id)
            .filter(|waiting| waiting.job_id != job_id && needed_mb > 0)
            .map_or(0, |waiting| waiting.total_needed.ram_mb);
        needed_mb + waiting_build_mb
    }

    fn select_ram_reservation_build(
        &self,
        worker_id: &str,
        scored: &[(&str, ScoredCandidate)],
        caps: &WorkerCaps,
        instance: &gradient_pool::score::InstanceContext,
    ) -> Option<WaitingBuild> {
        if self.waiting_builds.contains_key(worker_id) {
            return None;
        }

        let now = gradient_types::now();
        let elsewhere: HashSet<&str> = self
            .waiting_builds
            .values()
            .map(|waiting| waiting.job_id.as_str())
            .collect();
        scored
            .iter()
            .filter(|(id, sc)| sc.refused_by_low_memory() && !elsewhere.contains(*id))
            .filter_map(|(id, sc)| Some((*id, sc, self.pending.get(id)?)))
            .filter(|(_, _, job)| reserves_ram_while_held(job, now))
            .min_by_key(|(id, _, job)| (!job.prioritized(), job.ready_at(), *id))
            .and_then(|(id, sc, _)| self.plan_waiting_jobs(id, sc, caps, instance))
    }

    fn plan_waiting_jobs(
        &self,
        job_id: &str,
        sc: &ScoredCandidate,
        caps: &WorkerCaps,
        instance: &gradient_pool::score::InstanceContext,
    ) -> Option<WaitingBuild> {
        let job = self.pending.get(job_id)?;
        let metrics = caps.metrics.unwrap_or_default();
        let peak_millicores = job.expected_peak_millicores(instance, &metrics);
        Some(WaitingBuild {
            job_id: job_id.to_owned(),
            total_needed: RamCpuAmounts {
                ram_mb: job
                    .ram_need_with(sc.choice.as_ref(), false)
                    .reserved_mb(instance.unmeasured_build_ram_mb()),
                cpu_millicores: u64::from(peak_millicores.min(metrics.cpu_count * 1_000)),
            },
            short_job_ids: HashSet::new(),
            short_builds_deadline: Instant::now() + SHORT_BUILD_TIME_LIMIT,
            unblocked_check_time: None,
            overrun_allowance_left: SHORT_BUILD_OVERRUN_ACCEPT_LIMIT_PER_WAIT,
        })
    }

    pub fn forget_waiting_build(&mut self, worker_id: &str) {
        self.waiting_builds.remove(worker_id);
    }

    pub fn record_rejection(&mut self, worker_id: &str, job_id: &str, now: Instant) {
        let held = |at: &Instant| now.duration_since(*at) < REJECTION_HOLD_DURATION;
        self.rejected_job_times_by_worker.retain(|_, jobs| {
            jobs.retain(|_, at| held(at));
            !jobs.is_empty()
        });
        self.rejected_job_times_by_worker
            .entry(worker_id.to_owned())
            .or_default()
            .insert(job_id.to_owned(), now);
    }

    pub(crate) fn worker_rejected_job(&self, worker_id: &str, job_id: &str, now: Instant) -> bool {
        self.rejected_job_times_by_worker
            .get(worker_id)
            .and_then(|jobs| jobs.get(job_id))
            .is_some_and(|at| now.duration_since(*at) < REJECTION_HOLD_DURATION)
    }

    fn rejected_job_ids(&self, worker_id: &str, now: Instant) -> HashSet<String> {
        self.rejected_job_times_by_worker
            .get(worker_id)
            .into_iter()
            .flatten()
            .filter(|(job_id, _)| self.worker_rejected_job(worker_id, job_id, now))
            .filter(|(job_id, _)| {
                self.pending
                    .get(job_id.as_str())
                    .is_some_and(|job| self.has_other_capable_worker(worker_id, job_id, job, now))
            })
            .map(|(job_id, _)| job_id.clone())
            .collect()
    }

    fn has_other_capable_worker(
        &self,
        worker_id: &str,
        job_id: &str,
        job: &PendingJob,
        now: Instant,
    ) -> bool {
        let limits = (!job.attempts_killed_for_memory().is_empty())
            .then(|| self.next_attempt_limits(job_id, job));
        let has_memory = |caps: &WorkerCaps| match (&limits, caps.metrics) {
            (Some(limits), Some(metrics)) => limits
                .reserve_memory_mb(metrics.single_build_memory_mb().unwrap_or(0))
                .is_some(),
            _ => worker_has_memory_for_job(job, caps),
        };
        self.connected_non_draining_workers_with_project_access_and_capabilities
            .iter()
            .any(|(other, access, caps)| {
                other != worker_id
                    && visible_to(job, access, Some(caps))
                    && !self.worker_rejected_job(other, job_id, now)
                    && has_memory(caps)
            })
    }

    fn first_build_no_better_idle_worker(
        &mut self,
        ranked: &mut RankedCandidates,
        higher_scoring_workers: &[HigherScoringWorker<'_>],
        shares: &ProjectWorkShare,
        policy: &dyn ScoringPolicy,
        instance: &gradient_pool::score::InstanceContext,
    ) -> Option<String> {
        let RankedCandidates {
            worker_id,
            scored,
            free_slots_by_worker,
            forecasts_by_worker,
            jobs_left_to_others,
            ..
        } = ranked;
        let start_delay_secs = scored.first().map_or(0.0, |(_, sc)| sc.start_delay_secs());
        let mut passing = scored
            .iter()
            .filter(|(id, sc)| wins(sc) && !jobs_left_to_others.contains(id));
        if higher_scoring_workers.is_empty() {
            return passing.next().map(|(id, _)| id.clone());
        }
        let now = Instant::now();
        let rejected: Vec<HashSet<String>> = higher_scoring_workers
            .iter()
            .map(|other| self.rejected_job_ids(&other.worker_id, now))
            .collect();
        let contexts: Vec<WorkerContext<'_>> = higher_scoring_workers
            .iter()
            .zip(&rejected)
            .map(|(other, rejected)| {
                let alone = WorkerContext {
                    rejected_job_ids: Some(rejected),
                    ..worker_context_of(Some(&other.worker_id), other.caps.as_ref())
                };
                self.beside_waiting_build(&other.worker_id, alone, other.caps.as_ref())
            })
            .collect();
        let mut free_slots: Vec<u32> = higher_scoring_workers
            .iter()
            .map(|other| {
                free_slots_by_worker
                    .get(&other.worker_id)
                    .copied()
                    .unwrap_or(other.available_build_slots)
            })
            .collect();
        if start_delay_secs > 0.0 {
            for other in higher_scoring_workers {
                forecasts_by_worker
                    .entry(other.worker_id.clone())
                    .or_insert_with(|| {
                        OtherWorkerForecast::new(other, instance, scored.len(), now)
                    });
            }
        }
        let mut skipped_jobs = Vec::new();
        let mut first_available_build_job_id = None;

        for (job_id, own) in passing {
            let Some(job) = self.pending.get(job_id) else {
                continue;
            };
            let ready_secs = (own.scored_at - job.ready_at()).as_seconds_f64();
            let needed_ram_mb = |other: &HigherScoringWorker<'_>| {
                let metrics = other.caps.as_ref().and_then(|caps| caps.metrics);
                job.ram_need_at(metrics.unwrap_or_default().full_cores(), false)
                    .reserved_mb(instance.unmeasured_build_ram_mb())
            };
            let build_secs = |sc: &ScoredCandidate| {
                sc.expected_slot_busy_seconds(job)
                    .map(|secs| secs - sc.start_delay_secs())
            };
            let can_be_left = matches!(job, PendingJob::Compute(build)
                if ready_secs < start_delay_secs
                    && build.critical_path_seconds < NO_WAIT_DOWNSTREAM_BUILD_SECONDS);
            let starts_at_once = Cell::new(false);
            let own_score = worker_compare_value(own, None);
            let sooner = higher_scoring_workers
                .iter()
                .enumerate()
                .take_while(|_| can_be_left && !starts_at_once.get())
                .filter(|(i, other)| {
                    let caps = other.caps.as_ref();
                    !rejected[*i].contains(job_id)
                        && visible_to(job, &other.authorized, caps)
                        && caps.is_none_or(|caps| worker_has_memory_for_job(job, caps))
                })
                .filter_map(|(i, other)| {
                    let forecast = forecasts_by_worker.get(&other.worker_id)?;
                    let build_start_index = |starts_now| {
                        forecast.first_start_index(
                            start_delay_secs,
                            self.ram_mb_beside_waiting_build(
                                &other.worker_id,
                                job_id,
                                needed_ram_mb(other),
                            ),
                            starts_now,
                        )
                    };
                    let first_fit_step_without_delay = build_start_index(true)?;
                    let score_now = other
                        .time_until_free
                        .is_none()
                        .then(|| {
                            let metrics = contexts[i].metrics.map(|metrics| WorkerMetricsView {
                                ram_reserved_for_waiting_build_mb: metrics
                                    .ram_reserved_for_waiting_build_mb
                                    + forecast.claimed_ram_mb,
                                ..metrics
                            });
                            self.score_job(
                                job_id,
                                job,
                                &score_worker_job_by_missing_inputs(other.local_store, job),
                                shares,
                                policy,
                                instance,
                                &WorkerContext {
                                    metrics,
                                    ..contexts[i]
                                },
                                &[],
                                own.scored_at,
                            )
                        })
                        .filter(wins);
                    if score_now
                        .as_ref()
                        .is_some_and(|sc| worker_compare_value(sc, None) < own_score)
                    {
                        return None;
                    }
                    let index = if score_now.is_some() {
                        first_fit_step_without_delay
                    } else {
                        build_start_index(false)?
                    };
                    Some((i, index, forecast.slots_by_free_after[index].free_after))
                })
                .inspect(|(_, _, free_after)| starts_at_once.set(free_after.is_zero()))
                .min_by_key(|(_, _, free_after)| *free_after);
            if let Some((i, index, _)) = sooner {
                let other = &higher_scoring_workers[i];
                let slot = forecasts_by_worker
                    .get_mut(&other.worker_id)
                    .map(|forecast| {
                        forecast.occupy_slot(index, needed_ram_mb(other), build_secs(own))
                    });
                if other.time_until_free.is_some() || slot.is_some_and(BuildSlot::is_free_now) {
                    free_slots[i] = free_slots[i].saturating_sub(1);
                    free_slots_by_worker.insert(other.worker_id.clone(), free_slots[i]);
                }
                skipped_jobs.push((job_id, own, job.ready_at(), other.worker_id.clone()));
                continue;
            }
            let better = higher_scoring_workers
                .iter()
                .zip(&contexts)
                .enumerate()
                .filter(|(i, (other, _))| {
                    free_slots[*i] > 0 && visible_to(job, &other.authorized, other.caps.as_ref())
                })
                .map(|(i, (other, ctx))| {
                    let score = score_worker_job_by_missing_inputs(other.local_store, job);
                    let sc = self.score_job(
                        job_id,
                        job,
                        &score,
                        shares,
                        policy,
                        instance,
                        ctx,
                        &[],
                        own.scored_at,
                    );
                    (i, sc)
                })
                .map(|(i, sc)| {
                    (
                        i,
                        worker_compare_value(&sc, higher_scoring_workers[i].time_until_free),
                        sc,
                    )
                })
                .filter(|(i, score_after_wait, sc)| {
                    wins(sc)
                        && *score_after_wait > own_score
                        && can_wait_for_busy_worker(
                            job,
                            own,
                            sc,
                            higher_scoring_workers[*i].time_until_free,
                        )
                })
                .max_by(|(_, (a, _), _), (_, (b, _), _)| a.total_cmp(b));
            let Some((i, _, sc)) = better else {
                first_available_build_job_id = Some(job_id.clone());
                break;
            };
            free_slots[i] -= 1;
            let better_worker = higher_scoring_workers[i].worker_id.clone();
            free_slots_by_worker.insert(better_worker.clone(), free_slots[i]);
            if let Some(forecast) = forecasts_by_worker
                .get_mut(&better_worker)
                .filter(|forecast| !forecast.slots_by_free_after.is_empty())
            {
                let ram_mb = needed_ram_mb(&higher_scoring_workers[i]);
                forecast.occupy_slot(0, ram_mb, build_secs(&sc));
            }
            skipped_jobs.push((job_id, own, job.ready_at(), better_worker));
            tracing::debug!(
                worker = %worker_id,
                job = %job_id,
                other = %higher_scoring_workers[i].worker_id,
                own = own.total,
                better = sc.total,
                waits_secs = higher_scoring_workers[i].time_until_free.unwrap_or_default().as_secs_f64(),
                "build left to a worker with a higher score"
            );
        }
        for (job_id, own, ready_at, better_worker) in skipped_jobs {
            self.refusals.record_refusal(
                job_id,
                worker_id,
                [RefusalReason::KeptForWorker(&better_worker)],
                own.scored_at,
                || Some(ready_at),
            );
            jobs_left_to_others.insert(job_id.clone());
        }
        first_available_build_job_id
    }

    fn pending_jobs_with_chain_priority_flag<'a, 'b>(
        &'a self,
        worker_id: &str,
        kind: &'b JobKind,
        authorized: &'b ProjectAccess,
        caps: Option<&'b WorkerCaps>,
    ) -> impl Iterator<Item = (&'a String, &'a PendingJob, bool)> {
        let limit = self.pending_jobs_visited_limit(worker_id, kind);
        let is_visible_to_worker =
            move |(_, job): &(&String, &PendingJob)| visible_to(job, authorized, caps);
        let chain_priority_builds: Vec<_> = self
            .pending
            .iter_pending_jobs_for_kind_in_chain_priority_order(kind)
            .filter(is_visible_to_worker)
            .take(CHAIN_PRIORITY_BUILDS_PER_REQUEST.min(limit))
            .collect();
        let yielded_job_ids: HashSet<&String> =
            chain_priority_builds.iter().map(|(id, _)| *id).collect();
        chain_priority_builds
            .into_iter()
            .map(|(id, job)| (id, job, true))
            .chain(
                self.pending
                    .iter_pending_jobs_for_kind_in_dispatch_order(kind)
                    .filter(is_visible_to_worker)
                    .filter(move |(id, _)| !yielded_job_ids.contains(id))
                    .map(|(id, job)| (id, job, false)),
            )
            .take(limit)
    }

    fn visible_pending_jobs<'a, 'b>(
        &'a self,
        worker_id: &str,
        kind: &'b JobKind,
        authorized: &'b ProjectAccess,
        caps: Option<&'b WorkerCaps>,
    ) -> impl Iterator<Item = (&'a String, &'a PendingJob)> {
        self.pending_jobs_with_chain_priority_flag(worker_id, kind, authorized, caps)
            .map(|(id, job, _)| (id, job))
    }

    pub fn has_non_build_job(
        &self,
        worker_id: &str,
        authorized: &ProjectAccess,
        caps: Option<&WorkerCaps>,
        local_store: Option<&WorkerStorePathBloomFilter>,
    ) -> bool {
        self.visible_pending_jobs(worker_id, &JobKind::Build, authorized, caps)
            .any(|(_, job)| !job.is_derivation_build(outputs_present(local_store, job)))
    }

    pub(crate) fn record_full_cpu_refusals(
        &mut self,
        worker_id: &str,
        authorized: &ProjectAccess,
        caps: Option<&WorkerCaps>,
        local_store: Option<&WorkerStorePathBloomFilter>,
    ) -> bool {
        let now = gradient_types::now();
        let mut refusals = std::mem::take(&mut self.refusals);
        let mut has_other_job = false;
        for (id, job) in self.visible_pending_jobs(worker_id, &JobKind::Build, authorized, caps) {
            if job.is_derivation_build(outputs_present(local_store, job)) {
                let reason = RefusalReason::Rule(CoreSaturationRule::NAME);
                refusals.record_refusal(id, worker_id, [reason], now, || Some(job.ready_at()));
            } else {
                has_other_job = true;
            }
        }
        self.refusals = refusals;
        has_other_job
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "arg-heavy; refactor tracked in #503"
    )]
    fn score_candidates<'a>(
        &'a self,
        worker_id: &str,
        local_store: Option<&WorkerStorePathBloomFilter>,
        authorized: &ProjectAccess,
        caps: Option<&WorkerCaps>,
        kind: &JobKind,
        shares: &ProjectWorkShare,
        policy: &dyn ScoringPolicy,
        instance: &gradient_pool::score::InstanceContext,
        worker_ctx: &WorkerContext<'_>,
        exec_peers: &[ExecPeer],
        veto_all_builds: bool,
        remaining_job_slots: usize,
    ) -> Vec<(&'a str, ScoredCandidate)> {
        let now = gradient_types::now();
        let window = max_pending_jobs_to_score(remaining_job_slots);

        let mut scored = Vec::with_capacity(window);
        let mut scored_regular_jobs = 0;
        let mut scored_job_count = 0;
        let eligible = self
            .pending_jobs_with_chain_priority_flag(worker_id, kind, authorized, caps)
            .filter(|(_, job, _)| {
                !veto_all_builds || !job.is_derivation_build(outputs_present(local_store, job))
            });
        for (id, job, from_priority_prefix) in eligible {
            if !from_priority_prefix && window == 0 {
                break;
            }
            let score = score_worker_job_by_missing_inputs(local_store, job);
            let candidate = self.score_job(
                id, job, &score, shares, policy, instance, worker_ctx, exec_peers, now,
            );
            let not_vetoed = usize::from(!candidate.vetoed);
            scored_job_count += not_vetoed;
            if !from_priority_prefix {
                scored_regular_jobs += not_vetoed;
            }
            scored.push((id.as_str(), candidate));
            if scored_job_count == MAX_SCORED_JOBS_PER_REQUEST
                || (!from_priority_prefix && scored_regular_jobs == window)
            {
                break;
            }
        }
        scored
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "arg-heavy; refactor tracked in #503"
    )]
    fn score_job(
        &self,
        id: &str,
        job: &PendingJob,
        score: &WorkerJobScore,
        shares: &ProjectWorkShare,
        policy: &dyn ScoringPolicy,
        instance: &gradient_pool::score::InstanceContext,
        worker_ctx: &WorkerContext<'_>,
        exec_peers: &[ExecPeer],
        now: chrono::NaiveDateTime,
    ) -> ScoredCandidate {
        let scored_job = match job {
            PendingJob::Exec(exec) => {
                return exec_candidate(exec, score, worker_ctx, exec_peers, now);
            }
            PendingJob::Eval(e) => ScoredJob::new_eval(
                id,
                job.project_id(),
                e.job.steps.contains(&FlakeStep::FetchFlake),
                &e.estimate,
            ),
            PendingJob::Compute(b) => build_scored_job(id, b),
        };
        let project_work_share = shares.share(job.project_id());
        let ctx = JobContext {
            job: &scored_job,
            largest_usable_worker_ram_mb: match job {
                PendingJob::Compute(b) if b.estimate.attempts_killed_for_memory.is_empty() => {
                    self.largest_visible_connected_worker_ram_mb_for_pending_job(job)
                }
                PendingJob::Compute(_) => self.best_memory_offer(id, job),
                _ => None,
            },
            ..build_scoring_job_context_for_pending_job(job, score, project_work_share, now)
        };
        let (mut breakdown, choice) = policy.score_detailed(&ctx, worker_ctx, instance);
        breakdown.fill_running_assignment_ids(|key| {
            worker_ctx
                .worker_id
                .and_then(|worker| self.active_dispatch_id(worker, key))
        });
        let choice = choice.filter(|_| matches!(job, PendingJob::Compute(_)));
        ScoredCandidate {
            total: breakdown.total,
            vetoed: !breakdown.vetoes.is_empty(),
            choice,
            rule_score_breakdown: breakdown,
            store_bloom_filter_missing_inputs_and_outputs_present: score.clone(),
            job_project_running_build_work_share: project_work_share,
            scored_at: now,
        }
    }

    pub fn member_record(
        &self,
        caps: Option<&WorkerCaps>,
        local_store: Option<&WorkerStorePathBloomFilter>,
        key: &str,
        job: &PendingJob,
        policy: &dyn ScoringPolicy,
        instance: &gradient_pool::score::InstanceContext,
    ) -> AssignmentRecord {
        let worker_ctx = worker_context_of(None, caps);
        let sc = self.score_job(
            key,
            job,
            &score_worker_job_by_missing_inputs(local_store, job),
            &self.project_work_shares(policy, instance),
            policy,
            instance,
            &worker_ctx,
            &[],
            gradient_types::now(),
        );
        assignment_record_with_snapshots(&worker_ctx, caps, key, job, &sc, instance)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "arg-heavy; refactor tracked in #503"
    )]
    pub(crate) fn pick_worker_without_reservation(
        &self,
        workers_in_preference_order: impl IntoIterator<Item = (String, WorkerJobScore)>,
        job_id: &str,
        job: &PendingJob,
        policy: &dyn ScoringPolicy,
        instance: &gradient_pool::score::InstanceContext,
        caps_of: impl Fn(&str) -> Option<WorkerCaps>,
        fits: impl Fn(&str) -> bool,
    ) -> Option<(String, AssignmentRecord, WorkerJobScore)> {
        let shares = self.project_work_shares(policy, instance);
        workers_in_preference_order
            .into_iter()
            .find_map(|(worker_id, missing_inputs)| {
                let caps = caps_of(&worker_id);
                let sc = self
                    .score_job_on_worker(
                        &worker_id,
                        caps.as_ref(),
                        job_id,
                        job,
                        &missing_inputs,
                        &shares,
                        policy,
                        instance,
                    )
                    .filter(|_| fits(&worker_id))?;
                let record = assignment_record_with_snapshots(
                    &worker_context_of(Some(&worker_id), caps.as_ref()),
                    caps.as_ref(),
                    job_id,
                    job,
                    &sc,
                    instance,
                );
                Some((worker_id, record, missing_inputs))
            })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "arg-heavy; refactor tracked in #503"
    )]
    pub(crate) fn score_job_on_worker(
        &self,
        worker_id: &str,
        caps: Option<&WorkerCaps>,
        job_id: &str,
        job: &PendingJob,
        missing_inputs: &WorkerJobScore,
        shares: &ProjectWorkShare,
        policy: &dyn ScoringPolicy,
        instance: &gradient_pool::score::InstanceContext,
    ) -> Option<ScoredCandidate> {
        let now = Instant::now();
        let rejected: HashSet<String> = (self.worker_rejected_job(worker_id, job_id, now)
            && self.has_other_capable_worker(worker_id, job_id, job, now))
        .then(|| job_id.to_owned())
        .into_iter()
        .collect();
        let worker_ctx = WorkerContext {
            rejected_job_ids: Some(&rejected),
            ..worker_context_of(Some(worker_id), caps)
        };
        let scored = self.score_job(
            job_id,
            job,
            missing_inputs,
            shares,
            policy,
            instance,
            &worker_ctx,
            &[],
            gradient_types::now(),
        );
        scored
            .rule_score_breakdown
            .vetoes
            .iter()
            .all(|veto| is_resource_saturation_veto(veto))
            .then_some(scored)
    }

    pub(crate) fn project_work_shares(
        &self,
        policy: &dyn ScoringPolicy,
        instance: &gradient_pool::score::InstanceContext,
    ) -> ProjectWorkShare {
        let mut by_project: HashMap<ProjectId, f64> = HashMap::new();
        let mut total: f64 = 0.0;
        if policy.uses_project_work_share() {
            for ActiveJob { job, .. } in self.active.values() {
                if let Some((_, b)) = job.derivation_build_job() {
                    let w = match b.estimate.build_ms(REFERENCE_CORES).filter(|ms| *ms > 0.0) {
                        Some(ms) => ms,
                        None => {
                            (if b.prefer_local_build { 0.5 } else { 1.0 })
                                * instance.build_time_ms.w1h.unwrap_or(0.0)
                        }
                    };
                    *by_project.entry(b.project_id).or_default() += w;
                    total += w;
                }
            }
        }
        ProjectWorkShare { by_project, total }
    }

    pub(crate) fn record_fill_pass_candidates(
        &mut self,
        worker_id: &str,
        kind: &JobKind,
        winners: &[&Assignment],
        scored: &[(String, ScoredCandidate)],
        worker_context: &serde_json::Value,
        instance_context: &serde_json::Value,
    ) {
        let mut candidates: Vec<RecordedCandidate> = winners
            .iter()
            .map(|a| build_decision_candidate(&a.assignment_record, &a.pending))
            .chain(scored.iter().filter_map(|(id, sc)| {
                self.pending
                    .get(id)
                    .map(|job| build_rejected_candidate_entry(id, sc, job))
            }))
            .take(CANDIDATES_PER_DECISION)
            .collect();
        if candidates.is_empty() {
            return;
        }

        let kind = i16::from(match kind {
            JobKind::Flake => DispatchedJobKind::Eval,
            JobKind::Build => DispatchedJobKind::Compute,
            JobKind::Exec => DispatchedJobKind::Exec,
        });
        let winner_ids: Vec<Option<String>> = if winners.is_empty() {
            vec![None]
        } else {
            winners
                .iter()
                .map(|a| Some(a.job_id().to_owned()))
                .collect()
        };
        for winner in winner_ids {
            self.push_decision(RecordedDecision {
                at: gradient_types::now(),
                worker_id: worker_id.to_owned(),
                kind,
                winner,
                worker_context: worker_context.clone(),
                instance_context: instance_context.clone(),
                candidates: std::mem::take(&mut candidates),
            });
        }
    }

    pub fn record_placement(
        &mut self,
        worker_id: &str,
        record: &AssignmentRecord,
        job: &PendingJob,
    ) {
        self.push_decision(RecordedDecision {
            at: gradient_types::now(),
            worker_id: worker_id.to_owned(),
            kind: i16::from(record.kind),
            winner: Some(record.job_id.clone()),
            worker_context: record.worker_context.clone(),
            instance_context: record.instance_context.clone(),
            candidates: vec![build_decision_candidate(record, job)],
        });
    }

    fn assign_pending(
        &mut self,
        worker_id: &str,
        job_id: &str,
        mut record: AssignmentRecord,
        caps: Option<&WorkerCaps>,
        local_store: Option<&WorkerStorePathBloomFilter>,
    ) -> Option<Assignment> {
        let refusals = self.refusals.take_job_refusals(job_id);
        record.prior_refusals = (!refusals.is_empty())
            .then(|| serde_json::to_value(refusals).ok())
            .flatten();
        let mut job = self.remove_pending_job(job_id)?;
        let Some(wire_job) = job.assigned_job(caps, &mut record, None) else {
            self.insert_pending_job(job_id.to_owned(), job);
            return None;
        };
        self.waiting_builds
            .retain(|_, waiting| waiting.job_id != job_id);
        let missing = score_worker_job_by_missing_inputs(local_store, &job);

        let assignment_id = record.assignment_id;
        let assignment = Assignment {
            job: wire_job,
            ram_need: job.ram_need_with(record.choice.as_ref(), missing.outputs_present),
            outputs_present: missing.outputs_present,
            project_id: job.project_id(),
            assignment_record: record,
            pending: job.clone(),
            input_closure_rows: Vec::new(),
            assignment_kind: DispatchAction::ClaimAndAssign,
        };
        self.active.insert(
            job_id.to_owned(),
            ActiveJob {
                missing_nar_size: Some(if missing.outputs_present {
                    0
                } else {
                    missing.missing.nar_size
                }),
                ..ActiveJob::new(worker_id, assignment_id, job)
            },
        );
        Some(assignment)
    }

    pub fn restore_active(&mut self, worker_id: &str, reattached: Reattached) -> bool {
        let Reattached {
            job_id,
            assignment_id,
            job,
            cluster,
        } = reattached;
        if self.active.contains_key(&job_id) {
            return false;
        }
        self.remove_pending_job(&job_id);
        self.clusters.forget(&job_id);
        self.awaiting_reclaim.remove(&job_id);
        self.active.insert(
            job_id,
            ActiveJob {
                cluster,
                ..ActiveJob::new(worker_id, assignment_id, job)
            },
        );
        true
    }

    pub fn owns_dispatch(
        &self,
        worker_id: &str,
        job_id: &str,
        assignment_id: DispatchedJobId,
    ) -> bool {
        self.active
            .get(job_id)
            .is_some_and(|a| a.worker == worker_id && a.assignment_id == assignment_id)
    }

    pub fn can_send_assignment(
        &self,
        worker_id: &str,
        job_id: &str,
        assignment_id: DispatchedJobId,
    ) -> bool {
        self.owns_dispatch(worker_id, job_id, assignment_id) && !self.is_aborting(job_id)
    }

    pub fn set_end_reported(&mut self, job_id: &str) {
        if let Some(active) = self.active.get_mut(job_id) {
            active.end_reported = true;
        }
    }

    pub fn clear_end_reported_and_lost_report_failure(
        &mut self,
        worker_id: &str,
        job_id: &str,
    ) -> bool {
        let Some(active) = self
            .active
            .get_mut(job_id)
            .filter(|active| active.worker == worker_id)
        else {
            return false;
        };
        active.end_reported = false;
        if let PendingJob::Eval(job) = &mut active.job {
            job.derivation_batch_save_failure_message = None;
        }
        true
    }

    pub fn end_reported(&self, job_id: &str) -> bool {
        self.active
            .get(job_id)
            .is_some_and(|active| active.end_reported)
    }

    pub fn dispatches_with_reported_end(&self, worker_id: &str) -> Vec<DispatchedJobId> {
        self.active
            .values()
            .filter(|active| active.worker == worker_id && active.end_reported)
            .map(|active| active.assignment_id)
            .collect()
    }

    pub fn is_active_job_on_worker(&self, worker_id: &str, job_id: &str) -> bool {
        self.active
            .get(job_id)
            .is_some_and(|a| a.worker == worker_id)
    }

    pub fn active_dispatch_id(&self, worker_id: &str, job_id: &str) -> Option<DispatchedJobId> {
        self.active
            .get(job_id)
            .filter(|a| a.worker == worker_id)
            .map(|a| a.assignment_id)
    }

    pub fn active_build_dispatch(
        &self,
        worker_id: &str,
        job_id: &str,
    ) -> Option<(DispatchedJobId, &PendingComputeJob)> {
        let active = self.active.get(job_id).filter(|a| a.worker == worker_id)?;
        let (_, build) = active.job.derivation_build_job()?;
        Some((active.assignment_id, build))
    }

    pub fn accept_build_output_report_for_worker_job(
        &mut self,
        worker_id: &str,
        job_id: &str,
    ) -> Option<(DispatchedJobId, PendingComputeJob)> {
        let (assignment_id, build) = self.active_build_dispatch(worker_id, job_id)?;
        let build = build.clone();
        let active = self.active.get_mut(job_id)?;
        if std::mem::replace(&mut active.build_output_accepted, true) {
            return None;
        }
        Some((assignment_id, build))
    }

    pub fn clear_build_output_accepted_for_worker_job(
        &mut self,
        worker_id: &str,
        job_id: &str,
        assignment_id: DispatchedJobId,
    ) {
        if let Some(active) = self
            .active
            .get_mut(job_id)
            .filter(|a| a.worker == worker_id && a.assignment_id == assignment_id)
        {
            active.build_output_accepted = false;
        }
    }

    pub fn active_exec_attempt(
        &self,
        worker_id: &str,
        job_id: &str,
    ) -> Option<gradient_types::ids::ExecJobAttemptId> {
        let active = self.active.get(job_id).filter(|a| a.worker == worker_id)?;
        match &active.job {
            PendingJob::Exec(exec) => exec.assignment.as_ref().map(|a| a.attempt),
            PendingJob::Eval(_) | PendingJob::Compute(_) => None,
        }
    }

    pub fn release_to_pending(&mut self, job_id: &str) -> bool {
        if let Some(active) = self.active.remove(job_id)
            && active.cluster.is_none()
            && !matches!(active.job, PendingJob::Exec(_))
        {
            self.insert_pending_job(job_id.to_owned(), active.job);
            return true;
        }
        false
    }

    pub fn add_member(
        &mut self,
        of: gradient_db::scheduling::cluster::MemberOf,
        key: String,
        job: PendingJob,
    ) {
        if self.active.contains_key(&key) {
            return;
        }
        if let Some((_, build)) = job.derivation_build_job() {
            self.pending_build_job_by_derivation
                .insert(build.derivation, key.clone());
        }
        self.clusters.add(of, key, job);
    }

    pub fn ready_clusters(&self) -> impl Iterator<Item = &PendingCluster> {
        self.clusters.ready()
    }

    pub fn count_ready_cluster_job_members_for_worker(
        &self,
        worker_id: &str,
        authorized: &ProjectAccess,
        caps: &WorkerCaps,
        kind: &JobKind,
    ) -> u32 {
        let members = self
            .ready_clusters()
            .flat_map(|cluster| &cluster.members)
            .filter(|member| {
                crate::cluster::SlotKind::from(*member).job_kind() == *kind
                    && member.pin.as_deref().is_none_or(|pin| pin == worker_id)
            })
            .filter_map(|member| member.job.as_ref())
            .filter(|job| visible_to(job, authorized, Some(caps)));
        clamp_to_u32(members.count())
    }

    pub fn drop_cluster(&mut self, id: ClusterJobId) -> Option<PendingCluster> {
        self.clusters.drop_cluster(id)
    }

    pub fn drop_cluster_members(
        &mut self,
        id: ClusterJobId,
        members: &[ClusterMemberId],
    ) -> Option<PendingCluster> {
        self.clusters.drop_members(id, members);
        self.clusters.get(id).cloned()
    }

    pub fn is_aborting(&self, job_id: &str) -> bool {
        self.active
            .get(job_id)
            .is_some_and(|a| a.aborted_at.is_some())
    }

    pub fn waiting_cluster(&self, id: ClusterJobId) -> Option<&PendingCluster> {
        self.clusters.get(id)
    }

    pub fn take_cluster(&mut self, id: ClusterJobId) -> Option<PendingCluster> {
        self.clusters.take(id)
    }

    pub fn restore_cluster(&mut self, cluster: PendingCluster) {
        self.clusters.restore(cluster);
    }

    pub fn activate_members(
        &mut self,
        attempt: ClusterAttemptId,
        members: Vec<(String, String, DispatchedJobId, PendingJob)>,
    ) {
        for (worker, key, assignment_id, job) in members {
            self.clusters.release(&key);
            self.active.insert(
                key,
                ActiveJob {
                    cluster: Some(attempt),
                    ..ActiveJob::new(&worker, assignment_id, job)
                },
            );
        }
    }

    pub fn active_cluster(&self, job_id: &str) -> Option<ClusterAttemptId> {
        self.active.get(job_id).and_then(|a| a.cluster)
    }

    pub fn remove_active(&mut self, job_id: &str) -> Option<PendingJob> {
        self.active.remove(job_id).map(|a| a.job)
    }

    pub fn active_job(&self, job_id: &str) -> Option<&PendingJob> {
        self.active.get(job_id).map(|a| &a.job)
    }

    pub fn running_or_reclaim_job(&self, job_id: &str) -> Option<&PendingJob> {
        self.active_job(job_id)
            .or_else(|| self.awaiting_reclaim.get(job_id)?.job.as_ref())
    }

    pub fn job_holder(&self, worker_id: &str, job_id: &str) -> JobHolderAnswer {
        let active = self
            .active
            .get(job_id)
            .map(|a| (&a.worker, a.assignment_id, Some(&a.job)));
        let holder = active.or_else(|| {
            let held = self.awaiting_reclaim.get(job_id)?;
            Some((&held.worker, held.assignment_id, held.job.as_ref()))
        });
        match holder {
            Some((worker, assignment_id, job)) if worker == worker_id => {
                job.map_or(JobHolderAnswer::UnknownHolder, |job| {
                    JobHolderAnswer::AskingWorker {
                        job: Box::new(job.clone()),
                        assignment_id,
                    }
                })
            }
            None if !self.contains_job(job_id) => JobHolderAnswer::UnknownHolder,
            _ => JobHolderAnswer::NotHolder,
        }
    }

    pub fn active_job_missing_nar_size(&self, job_id: &str) -> Option<u64> {
        self.active.get(job_id).and_then(|a| a.missing_nar_size)
    }

    pub fn active_job_upload_expected_at(&self, job_id: &str) -> Option<Instant> {
        self.active.get(job_id).and_then(|a| a.upload_expected_at)
    }

    pub fn active_eval_job(&self, job_id: &str) -> Option<&PendingEvalJob> {
        match self.active_job(job_id) {
            Some(PendingJob::Eval(j)) => Some(j),
            _ => None,
        }
    }

    pub fn active_build_job(&self, job_id: &str) -> Option<&PendingComputeJob> {
        let (_, build) = self.active_job(job_id)?.derivation_build_job()?;
        Some(build)
    }

    pub(crate) fn estimates_to_refresh(
        &self,
        changes: &crate::build_history::Changes,
    ) -> Vec<(
        String,
        gradient_pool::estimate::GroupKey,
        DerivationId,
        ProjectId,
    )> {
        self.pending
            .iter()
            .filter_map(|(job_id, job)| match job {
                PendingJob::Compute(build) => build
                    .history_key
                    .as_ref()
                    .filter(|key| changes.touches(key, build.derivation))
                    .map(|key| {
                        (
                            job_id.clone(),
                            key.clone(),
                            build.derivation,
                            build.project_id,
                        )
                    }),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn learn_estimates(&mut self, estimates: Vec<(String, BuildEstimate)>) {
        for (job_id, estimate) in estimates {
            self.pending
                .update_pending_job_by_id_and_resort_if_sort_key_changed(&job_id, |job| {
                    if let PendingJob::Compute(build) = job {
                        build.estimate.learn(estimate);
                    }
                });
            self.update_proxy_queued_totals(&job_id);
        }
    }

    pub fn pending_job(&self, job_id: &str) -> Option<&PendingJob> {
        self.pending.get(job_id)
    }

    pub fn raise_predicted_ram(&mut self, observed_peak_ram_mb: &HashMap<String, u64>) {
        for (job_id, observed) in observed_peak_ram_mb {
            if let Some(ActiveJob {
                job: PendingJob::Compute(build),
                ..
            }) = self.active.get_mut(job_id)
            {
                build.estimate.raise_ram_to(*observed);
            }
        }
    }

    pub fn worker_disconnected(&mut self, worker_id: &str) -> Disconnected {
        self.waiting_builds.remove(worker_id);
        let orphaned: Vec<String> = self
            .active
            .iter()
            .filter(|(_, a)| a.worker == worker_id && !a.end_reported)
            .map(|(id, _)| id.clone())
            .collect();
        let mut gone = Disconnected::default();
        for job_id in orphaned {
            let Some(active) = self.active.get(&job_id) else {
                continue;
            };
            match active.cluster {
                Some(attempt) => {
                    let removed = self.active.remove(&job_id);
                    gone.cluster_members
                        .extend(removed.map(|active| LostMember {
                            attempt,
                            assignment_id: active.assignment_id,
                            job: active.job,
                            key: job_id,
                        }));
                }
                None => {
                    gone.requeued.push(active.assignment_id);
                    gone.requeued_keys.push(job_id);
                }
            }
        }
        gone
    }

    pub fn hold_for_reclaim(
        &mut self,
        worker_id: &str,
        deadline: Instant,
        observed_peak_ram_mb: &HashMap<String, u64>,
        held_attempts: &HashSet<ClusterAttemptId>,
    ) -> Disconnected {
        self.waiting_builds.remove(worker_id);
        let held: Vec<String> = self
            .active
            .iter()
            .filter(|(_, a)| {
                a.worker == worker_id
                    && a.aborted_at.is_none()
                    && !a.end_reported
                    && a.cluster
                        .is_none_or(|attempt| held_attempts.contains(&attempt))
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut held_dispatch_ids = Vec::new();
        for job_id in held {
            let observed_peak_ram_mb = observed_peak_ram_mb.get(&job_id).copied();
            held_dispatch_ids.extend(self.hold_active_job_for_reclaim(
                job_id,
                deadline,
                observed_peak_ram_mb,
            ));
        }
        Disconnected {
            held_dispatch_ids,
            ..self.worker_disconnected(worker_id)
        }
    }

    pub fn hold_active_job_for_reclaim(
        &mut self,
        job_id: String,
        deadline: Instant,
        observed_peak_ram_mb: Option<u64>,
    ) -> Option<DispatchedJobId> {
        let active = self.active.remove(&job_id)?;
        self.awaiting_reclaim.insert(
            job_id,
            AwaitingReclaim {
                worker: active.worker,
                assignment_id: active.assignment_id,
                job: Some(active.job),
                deadline,
                observed_peak_ram_mb,
                cluster_attempt_id: active.cluster,
            },
        );
        active.cluster.is_none().then_some(active.assignment_id)
    }

    pub fn await_reclaim(&mut self, kept: AwaitingReclaim, job_key: String) {
        if !self.contains_job(&job_key) {
            self.awaiting_reclaim.insert(job_key, kept);
        }
    }

    pub fn extend_reclaim_deadlines_for_worker(&mut self, worker_id: &str, deadline: Instant) {
        self.awaiting_reclaim
            .values_mut()
            .filter(|held| held.worker == worker_id)
            .for_each(|held| held.deadline = held.deadline.max(deadline));
    }

    pub fn reclaim_worker_ids(&self) -> impl Iterator<Item = &str> {
        self.awaiting_reclaim
            .values()
            .map(|held| held.worker.as_str())
    }

    pub fn take_unreclaimed(&mut self, now: Instant) -> Vec<(String, AwaitingReclaim)> {
        self.awaiting_reclaim
            .extract_if(|_, held| held.deadline <= now)
            .collect()
    }

    pub fn take_unlisted(
        &mut self,
        worker_id: &str,
        listed: &HashSet<DispatchedJobId>,
    ) -> Vec<(String, AwaitingReclaim)> {
        self.awaiting_reclaim
            .extract_if(|_, held| held.worker == worker_id && !listed.contains(&held.assignment_id))
            .collect()
    }

    pub fn take_listed(
        &mut self,
        worker_id: &str,
        listed: &HashSet<DispatchedJobId>,
    ) -> Vec<(String, AwaitingReclaim)> {
        self.awaiting_reclaim
            .extract_if(|_, held| held.worker == worker_id && listed.contains(&held.assignment_id))
            .collect()
    }

    pub fn take_reclaimable(&mut self, worker_id: &str, listed: &[DispatchedJobId]) -> HeldReclaim {
        let mut taken = HeldReclaim::default();
        for assignment_id in listed {
            let key = self
                .awaiting_reclaim
                .iter()
                .find(|(_, held)| held.worker == worker_id && held.assignment_id == *assignment_id)
                .map(|(key, _)| key.clone());
            let Some((key, held)) =
                key.and_then(|key| Some((key.clone(), self.awaiting_reclaim.remove(&key)?)))
            else {
                taken.unresolved.push(*assignment_id);
                continue;
            };
            match held.job {
                Some(job) => taken.reattached.push(Reattached {
                    job_id: key,
                    assignment_id: *assignment_id,
                    job,
                    cluster: held.cluster_attempt_id,
                }),
                None => {
                    taken.unresolved.push(*assignment_id);
                    taken.seeded.push((key, held));
                }
            }
        }
        taken
    }

    pub fn take_finished_job(&mut self, worker_id: &str, job_id: &str) -> Option<PendingJob> {
        let held = self.awaiting_reclaim.get(job_id)?;
        if held.worker != worker_id || held.cluster_attempt_id.is_none() {
            return None;
        }
        self.awaiting_reclaim.remove(job_id)?.job
    }

    pub fn remove_disconnected_worker_nodes(
        &mut self,
        matches: impl Fn(&str, Option<&PendingJob>) -> bool,
    ) -> Vec<(String, DispatchedJobId)> {
        let removed: Vec<(String, DispatchedJobId)> = self
            .awaiting_reclaim
            .iter()
            .filter(|(key, held)| {
                held.cluster_attempt_id.is_some() && matches(key, held.job.as_ref())
            })
            .map(|(key, held)| (key.clone(), held.assignment_id))
            .collect();
        for (key, _) in &removed {
            self.awaiting_reclaim.remove(key);
        }
        removed
    }

    pub fn hold_again(&mut self, held: Vec<(String, AwaitingReclaim)>) {
        for (job_id, held) in held {
            self.await_reclaim(held, job_id);
        }
    }

    pub fn return_unreclaimed(&mut self, unreclaimed: &[(String, AwaitingReclaim)]) -> bool {
        let mut returned = false;
        for (job_id, held) in unreclaimed {
            if let Some(job) = &held.job
                && !matches!(job, PendingJob::Exec(_))
                && !self.contains_job(job_id)
            {
                self.insert_pending_job(job_id.clone(), job.clone());
                returned = true;
            }
        }
        returned
    }

    pub fn contains_job(&self, job_id: &str) -> bool {
        self.pending.contains_key(job_id)
            || self.active.contains_key(job_id)
            || self.clusters.contains(job_id)
            || self.awaiting_reclaim.contains_key(job_id)
    }

    pub fn remove_job(&mut self, job_id: &str) {
        self.remove_pending_job(job_id);
        self.active.remove(job_id);
        self.clusters.forget(job_id);
        self.awaiting_reclaim.remove(job_id);
    }

    pub fn store_lost_report_batch_failure_message_for_evaluation_job(
        &mut self,
        job_id: &str,
        evaluation_id: EvaluationId,
        message: String,
    ) -> bool {
        let of_evaluation = |active: &ActiveJob| matches!(&active.job, PendingJob::Eval(job) if job.evaluation_id == evaluation_id);
        let key = match self.active.get(job_id) {
            Some(active) if of_evaluation(active) => job_id.to_owned(),
            _ => match self.active.iter().find(|(_, active)| of_evaluation(active)) {
                Some((key, _)) => key.clone(),
                None => return false,
            },
        };
        if let Some(ActiveJob {
            job: PendingJob::Eval(job),
            ..
        }) = self.active.get_mut(&key)
        {
            job.derivation_batch_save_failure_message = Some(message);
        }
        true
    }

    pub fn mark_aborting(&mut self, job_id: &str, now: Instant) {
        if let Some(active) = self.active.get_mut(job_id) {
            active.aborted_at.get_or_insert(now);
        }
    }

    pub fn take_overdue_aborts(
        &mut self,
        now: Instant,
        grace: Duration,
    ) -> Vec<(String, String, DispatchedJobId, PendingJob)> {
        let overdue: Vec<String> = self
            .active
            .iter()
            .filter(|(_, a)| {
                a.aborted_at
                    .is_some_and(|at| now.duration_since(at) >= grace)
            })
            .map(|(id, _)| id.clone())
            .collect();

        overdue
            .into_iter()
            .filter_map(|job_id| {
                let active = self.active.remove(&job_id)?;
                Some((active.worker, job_id, active.assignment_id, active.job))
            })
            .collect()
    }

    pub fn active_jobs(&self) -> impl Iterator<Item = (&str, &str, &PendingJob)> {
        self.active
            .iter()
            .map(|(job_id, a)| (job_id.as_str(), a.worker.as_str(), &a.job))
    }

    pub fn board_active_jobs(&self) -> Vec<BoardActiveJob> {
        self.active_jobs()
            .map(|(_, worker_id, job)| {
                let (architecture, required_features, fetch_step, eval_step) = match job {
                    PendingJob::Compute(b) => (
                        Some(b.job.requirement.architecture.clone()),
                        b.job.requirement.required_features.clone(),
                        false,
                        false,
                    ),
                    PendingJob::Eval(e) => {
                        let fetch = e.job.steps.contains(&FlakeStep::FetchFlake);
                        let eval = e
                            .job
                            .steps
                            .iter()
                            .any(|step| !matches!(step, FlakeStep::FetchFlake));
                        (None, Vec::new(), fetch, eval)
                    }
                    PendingJob::Exec(r) => (Some(r.architecture.clone()), Vec::new(), false, false),
                };

                BoardActiveJob {
                    worker_id: worker_id.to_owned(),
                    project: job.project_id(),
                    kind: job.kind_disc(),
                    architecture,
                    required_features,
                    fetch_step,
                    eval_step,
                }
            })
            .collect()
    }

    pub(crate) fn remove_waiting_jobs(&mut self, aborted: &AbortedJobs) {
        let pending: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, job)| aborted.contains(job))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &pending {
            self.remove_pending_job(id);
        }
        let members: Vec<String> = self
            .clusters
            .jobs()
            .filter(|(_, job)| aborted.contains(job))
            .map(|(key, _)| key.clone())
            .collect();
        for key in &members {
            self.clusters.forget(key);
        }
        self.awaiting_reclaim
            .retain(|_, held| !held.job.as_ref().is_some_and(|job| aborted.contains(job)));
    }

    pub fn prioritize(
        &mut self,
        evaluation: Option<EvaluationId>,
        shared_builds: &HashSet<DerivationBuildId>,
    ) {
        let prioritize = |job: &mut PendingJob| {
            mark_job_prioritized_if_in_evaluation_or_shared_builds(job, evaluation, shared_builds)
        };
        self.pending
            .update_all_pending_jobs_and_resort_jobs_with_changed_sort_key(prioritize);
        let active = self.active.values_mut().map(|a| &mut a.job);
        active.chain(self.clusters.jobs_mut()).for_each(prioritize);
    }

    pub fn pending_shared_builds(&self) -> Vec<DerivationBuildId> {
        let members = self.clusters.jobs().map(|(_, job)| job);
        self.pending
            .values()
            .chain(members)
            .filter_map(PendingJob::derivation_build)
            .collect()
    }

    pub fn lift_imports(
        &mut self,
        checked: &HashSet<DerivationBuildId>,
        lifted: &HashSet<DerivationBuildId>,
    ) {
        let lift = |job: &mut PendingJob| {
            if let PendingJob::Compute(b) = job
                && let Some(shared_build) = b.derivation_build
                && checked.contains(&shared_build)
            {
                b.ifd = lifted.contains(&shared_build);
            }
        };
        self.pending
            .update_all_pending_jobs_and_resort_jobs_with_changed_sort_key(lift);
        self.clusters.jobs_mut().for_each(lift);
    }

    pub fn rerank_pending_builds(&mut self, update: impl Fn(&mut PendingComputeJob)) {
        let rerank = |job: &mut PendingJob| {
            if let PendingJob::Compute(b) = job
                && b.derivation_build.is_some()
            {
                update(b);
            }
        };
        self.pending
            .update_all_pending_jobs_and_resort_jobs_with_changed_sort_key(rerank);
        self.clusters.jobs_mut().for_each(rerank);
    }

    pub fn prune_pending_builds(&mut self, stale: impl Fn(&PendingComputeJob) -> bool) -> usize {
        let pruned: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, job)| matches!(job.derivation_build_job(), Some((_, b)) if stale(b)))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &pruned {
            self.remove_pending_job(id);
        }
        let members: Vec<String> = self
            .clusters
            .jobs()
            .filter(|(_, job)| matches!(job.derivation_build_job(), Some((_, b)) if stale(b)))
            .map(|(key, _)| key.clone())
            .collect();
        for key in &members {
            self.clusters.forget(key);
        }

        pruned.len() + members.len()
    }

    pub fn remove_matching_pending_jobs(
        &mut self,
        kind: &JobKind,
        matches: impl Fn(&PendingJob) -> bool,
    ) -> usize {
        let matching: Vec<String> = self
            .pending
            .iter_pending_jobs_for_kind_in_dispatch_order(kind)
            .filter(|(_, job)| matches(job))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &matching {
            self.remove_pending_job(id);
        }
        matching.len()
    }

    pub fn retain_sbom_outputs_jobs_for_active_evaluations(
        &mut self,
        active: &HashSet<EvaluationId>,
    ) -> HashSet<EvaluationId> {
        let inactive: Vec<String> = self
            .pending
            .iter()
            .filter(
                |(_, job)| matches!(job, PendingJob::Compute(h) if h.derivation_build.is_none() && !active.contains(&h.evaluation_id)),
            )
            .map(|(id, _)| id.clone())
            .collect();
        for id in &inactive {
            self.remove_pending_job(id);
        }
        let queued_or_running = self
            .pending
            .values()
            .chain(self.active.values().map(|a| &a.job))
            .filter_map(|job| match job {
                PendingJob::Compute(h) if h.derivation_build.is_none() => Some(h.evaluation_id),
                _ => None,
            });
        let awaiting_reclaim = self
            .awaiting_reclaim
            .keys()
            .filter_map(|key| sbom_outputs_job_of_key(key).map(|job| job.evaluation));
        queued_or_running
            .chain(awaiting_reclaim)
            .filter(|evaluation| active.contains(evaluation))
            .collect()
    }

    pub fn remove_pending_builds_for_derivations(
        &mut self,
        derivations: &HashSet<DerivationId>,
    ) -> usize {
        let keys: Vec<String> = derivations
            .iter()
            .filter_map(|derivation| self.pending_build_job_by_derivation.remove(derivation))
            .collect();
        keys.iter()
            .filter(|key| {
                let pending = self.remove_pending_job(key).is_some();
                let member = self.clusters.forget_waiting_job(key);
                pending || member
            })
            .count()
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn pending_snapshot(&self) -> Vec<PendingJobInfo> {
        let members = self
            .clusters
            .member_jobs()
            .map(|(cluster, job)| (job, Some(cluster)));
        self.pending
            .values()
            .map(|job| (job, None))
            .chain(members)
            .map(|(job, cluster_job)| PendingJobInfo {
                cluster_job,
                kind: job.kind_disc(),
                evaluation_id: job.evaluation_id(),
                derivation_build: job.derivation_build(),
                exec_job: match job {
                    PendingJob::Exec(exec) => Some(exec.exec_job),
                    PendingJob::Eval(_) | PendingJob::Compute(_) => None,
                },
                project: job.project_id(),
                queued_at: job.queued_at(),
                dependency_count: job.dependency_count(),
                pname: job.pname(),
            })
            .collect()
    }

    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    pub fn instance_counts(&self) -> (u32, u32) {
        let active = clamp_to_u32(
            self.active
                .values()
                .filter(|a| a.job.derivation_build().is_some())
                .count(),
        );
        let pending = clamp_to_u32(
            self.pending
                .values()
                .filter(|j| j.derivation_build().is_some())
                .count(),
        );
        (active, pending)
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn bump_rescore_counts(&mut self) {
        self.pending
            .update_all_pending_jobs_and_resort_jobs_with_changed_sort_key(|j| {
                j.set_rescore_count(j.rescore_count() + 1)
            });
    }

    #[cfg(test)]
    pub fn rescore_count_of(&self, job_id: &str) -> u32 {
        self.pending
            .get(job_id)
            .map(|j| j.rescore_count())
            .unwrap_or(0)
    }
}

fn single_build_memory_mb(caps: &WorkerCaps) -> Option<u64> {
    caps.metrics?.single_build_memory_mb()
}

fn worker_has_memory_for_job(job: &PendingJob, caps: &WorkerCaps) -> bool {
    caps.metrics.as_ref().is_none_or(|metrics| {
        let need = job.ram_need_at(metrics.full_cores(), false).reserved_mb(0);
        metrics.ram_total_mb == 0 || need <= metrics.ram_total_mb
    })
}

#[cfg(test)]
pub(crate) fn test_eval_job(peer: ProjectId) -> PendingJob {
    tests::eval_job(peer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_jobs::store_path_hashes;
    use gradient_pool::score::InstanceContext;
    use gradient_wire::SBOM_COLLECTION_SINCE;
    use gradient_wire::types::{
        BuildJob, BuildRequirement, BuildSpec, BuildSpecKind, FlakeJob, FlakeSource, FlakeStep,
        GuestSize,
    };
    use gradient_wire::worker_store_path_bloom_filter::decode_store_path_hash_into_two_u64_words;

    impl JobTracker {
        #[expect(
            clippy::too_many_arguments,
            reason = "arg-heavy; refactor tracked in #503"
        )]
        fn take_best_of_kind(
            &mut self,
            worker_id: &str,
            authorized: &ProjectAccess,
            caps: Option<&WorkerCaps>,
            local_store: Option<&WorkerStorePathBloomFilter>,
            kind: &JobKind,
            policy: &dyn ScoringPolicy,
            instance: &gradient_pool::score::InstanceContext,
            exec_peers: &[ExecPeer],
            higher_scoring_workers: &[HigherScoringWorker<'_>],
        ) -> Option<Assignment> {
            let mut ranked = self.rank_jobs_of_kind(
                worker_id,
                authorized,
                caps,
                local_store,
                kind,
                policy,
                instance,
                exec_peers,
                higher_scoring_workers,
                MAX_SCORED_JOBS_PER_REQUEST / SCORED_JOBS_PER_FREE_SLOT,
            );
            let assignment = self.assign_next_passing_candidate(
                &mut ranked,
                caps,
                local_store,
                higher_scoring_workers,
                policy,
                instance,
            );
            let winners: Vec<&Assignment> = assignment.iter().collect();
            self.record_fill_pass_candidates(
                worker_id,
                kind,
                &winners,
                &ranked.scored,
                &ranked.worker_context,
                &ranked.instance_context,
            );
            assignment
        }
    }

    fn take_exec(tracker: &mut JobTracker, worker: &str, caps: &WorkerCaps) -> Option<Assignment> {
        take_exec_beside(tracker, worker, caps, &[])
    }

    fn take_exec_beside(
        tracker: &mut JobTracker,
        worker: &str,
        caps: &WorkerCaps,
        peers: &[ExecPeer],
    ) -> Option<Assignment> {
        let policy = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let instance = gradient_pool::score::InstanceContext::default();
        tracker.take_best_of_kind(
            worker,
            &ProjectAccess::AllProjects,
            Some(caps),
            None,
            &JobKind::Exec,
            &*policy,
            &instance,
            peers,
            &[],
        )
    }

    fn exec_caps_with_warm_guests(count: u32, size: GuestSize) -> WorkerCaps {
        use crate::test_jobs::{allow_all, exec_caps};

        let mut caps = exec_caps(allow_all(), gradient_types::exec::ExecDefaults::default());
        if let Some(inventory) = caps.exec.as_mut() {
            inventory.warm_guests = count;
            inventory.warm_guest_size = size;
        }
        caps
    }

    fn peer(caps: WorkerCaps) -> ExecPeer {
        ExecPeer {
            authorized: ProjectAccess::AllProjects,
            caps,
        }
    }

    fn pending_exec(tracker: &mut JobTracker, guest: GuestSize) -> String {
        let job = crate::test_jobs::exec_job(gradient_types::exec::ExecSpec {
            guest,
            ..Default::default()
        });
        let key = exec_job_key(job.exec_job);
        tracker.add_pending(key.clone(), PendingJob::Exec(Box::new(job)));
        key
    }

    fn sized(cpus: u32) -> GuestSize {
        GuestSize {
            cpus,
            ..GuestSize::default_request()
        }
    }

    #[test]
    fn a_cold_worker_leaves_an_exec_job_to_a_peer_with_a_usable_warm_guest_for_a_few_rounds() {
        let mut tracker = JobTracker::new();
        let key = pending_exec(&mut tracker, sized(2));
        let cold = exec_caps_with_warm_guests(0, sized(2));
        let warm = [peer(exec_caps_with_warm_guests(1, sized(2)))];

        assert!(take_exec_beside(&mut tracker, "cold", &cold, &warm).is_none());
        for _ in 0..gradient_pool::score::weights::EXEC_WARM_GUEST_HOLD_ROUNDS {
            tracker.bump_rescore_counts();
        }

        let assignment = take_exec_beside(&mut tracker, "cold", &cold, &warm);
        assert_eq!(assignment.map(|a| a.job_id().to_owned()), Some(key));
    }

    #[test]
    fn a_warm_guest_elsewhere_holds_nothing_when_it_cannot_take_the_job() {
        let mut tracker = JobTracker::new();
        let unauthorized = ExecPeer {
            authorized: ProjectAccess::no_project_access(),
            ..peer(exec_caps_with_warm_guests(1, sized(2)))
        };
        pending_exec(&mut tracker, sized(2));
        let peers = [peer(exec_caps_with_warm_guests(1, sized(8))), unauthorized];

        let cold = exec_caps_with_warm_guests(0, sized(2));
        assert!(take_exec_beside(&mut tracker, "cold", &cold, &peers).is_some());
    }

    #[test]
    fn exec_job_is_eligible_only_while_worker_has_exec_capability() {
        let job = PendingJob::Exec(Box::new(crate::test_jobs::exec_job(
            gradient_types::exec::ExecSpec::default(),
        )));
        let mut caps = exec_caps_with_warm_guests(0, sized(2));
        assert!(job_eligible_for_caps(&job, Some(&caps)));

        caps.capabilities.exec = false;
        assert!(!worker_capability_flags_allow_job(&job, &caps.capabilities));
        assert!(!job_eligible_for_caps(&job, Some(&caps)));
    }

    #[test]
    fn evaluation_of_unapproved_fork_requires_protocol_78() {
        let mut job = eval_job(ProjectId::now_v7());
        if let PendingJob::Eval(j) = &mut job {
            j.job.hide_other_evaluations = true;
        }
        let mut caps = WorkerCaps {
            capabilities: GradientCapabilities {
                eval: true,
                network: true,
                ..GradientCapabilities::default()
            },
            protocol_version: 77,
            ..WorkerCaps::default()
        };

        assert!(!job_eligible_for_caps(&job, None));
        assert!(!job_eligible_for_caps(&job, Some(&caps)));
        caps.protocol_version = 78;
        assert!(job_eligible_for_caps(&job, Some(&caps)));
    }

    #[test]
    fn dependency_descriptions_require_protocol_79() {
        let mut job = eval_job(ProjectId::now_v7());
        if let PendingJob::Eval(j) = &mut job {
            j.job.steps = vec![FlakeStep::EvaluateDependencyDescriptions(Default::default())];
        }
        let mut caps = WorkerCaps {
            capabilities: GradientCapabilities {
                eval: true,
                ..GradientCapabilities::default()
            },
            protocol_version: SBOM_COLLECTION_SINCE - 1,
            ..WorkerCaps::default()
        };

        assert!(!job_eligible_for_caps(&job, None));
        assert!(!job_eligible_for_caps(&job, Some(&caps)));
        assert!(
            worker_capability_flags_allow_job(&job, &caps.capabilities),
            "a worker of another version can keep the job"
        );
        caps.protocol_version = SBOM_COLLECTION_SINCE;
        assert!(job_eligible_for_caps(&job, Some(&caps)));
    }

    #[test]
    fn nix_channels_requires_protocol_71() {
        let with_nix_channels = |channels: Vec<gradient_wire::types::NixChannelInput>| {
            let mut job = eval_job(ProjectId::now_v7());
            if let PendingJob::Eval(j) = &mut job {
                j.job.nix_channels = Some(channels);
            }
            job
        };
        let without_channels = eval_job(ProjectId::now_v7());
        let setting_on_without_channels = with_nix_channels(Vec::new());
        let with_channels = with_nix_channels(vec![gradient_wire::types::NixChannelInput {
            name: "nixpkgs".into(),
            url: "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz".into(),
            pin: None,
        }]);
        let mut caps = WorkerCaps {
            capabilities: GradientCapabilities {
                eval: true,
                network: true,
                ..GradientCapabilities::default()
            },
            protocol_version: 70,
            ..WorkerCaps::default()
        };

        assert!(job_eligible_for_caps(&without_channels, None));
        assert!(!job_eligible_for_caps(&setting_on_without_channels, None));
        assert!(!job_eligible_for_caps(&with_channels, None));
        assert!(job_eligible_for_caps(&without_channels, Some(&caps)));
        assert!(!job_eligible_for_caps(
            &setting_on_without_channels,
            Some(&caps)
        ));
        assert!(!job_eligible_for_caps(&with_channels, Some(&caps)));
        caps.protocol_version = 71;
        assert!(job_eligible_for_caps(
            &setting_on_without_channels,
            Some(&caps)
        ));
        assert!(job_eligible_for_caps(&with_channels, Some(&caps)));
    }

    #[test]
    fn a_warm_worker_takes_the_job_its_warm_guest_fits_first() {
        let mut tracker = JobTracker::new();
        pending_exec(&mut tracker, sized(8));
        let fitting = pending_exec(&mut tracker, sized(2));
        let warm = exec_caps_with_warm_guests(1, sized(2));

        let assignment = take_exec(&mut tracker, "warm", &warm);
        assert_eq!(assignment.map(|a| a.job_id().to_owned()), Some(fitting));
    }

    #[test]
    fn an_assigned_exec_job_carries_the_clamped_limits_and_the_filled_defaults() {
        use crate::test_jobs::{allow_all, exec_caps, exec_job};
        use gradient_types::exec::{ExecAllow, ExecDefaults, ExecSpec};

        let mut tracker = JobTracker::new();
        let job = exec_job(ExecSpec {
            timeout_secs: Some(60 * 24 * 3600),
            retries: 9,
            ..ExecSpec::default()
        });
        let key = exec_job_key(job.exec_job);
        tracker.add_pending(key, PendingJob::Exec(Box::new(job)));
        let caps = exec_caps(
            ExecAllow {
                timeout_secs: Some(30 * 24 * 3600),
                retries: 5,
                ..allow_all()
            },
            ExecDefaults {
                ssh: true,
                max_silent_secs: Some(3600),
                ..Default::default()
            },
        );

        let assignment = take_exec(&mut tracker, "w1", &caps).expect("placed");

        let Job::Exec(r) = assignment.job else {
            panic!("exec job")
        };
        assert_eq!(
            (r.timeout_secs, r.max_silent_secs, r.attempt),
            (Some(30 * 24 * 3600), Some(3600), 1)
        );
        assert!(r.requirement.ssh);
        assert_eq!(
            assignment
                .assignment_record
                .exec
                .as_ref()
                .expect("an exec assignment")
                .retries_cap,
            5
        );
        assert_eq!(r.context.entry_point, "apps.x86_64-linux.train");
        assert_eq!(
            (r.context.repository.as_str(), r.context.commit.as_str()),
            ("git+ssh://git@example.com/repo", "abc123")
        );
    }

    #[test]
    fn an_assigned_exec_job_carries_a_token_whose_hash_is_stored() {
        use crate::test_jobs::{allow_all, exec_caps, exec_job};
        use gradient_types::exec::{ExecDefaults, ExecSpec, JOB_TOKEN_PREFIX, hash_job_token};

        let mut tracker = JobTracker::new();
        let job = exec_job(ExecSpec {
            timeout_secs: Some(600),
            ..ExecSpec::default()
        });
        tracker.add_pending(exec_job_key(job.exec_job), PendingJob::Exec(Box::new(job)));
        let assignment = take_exec(
            &mut tracker,
            "w1",
            &exec_caps(allow_all(), ExecDefaults::default()),
        )
        .expect("placed");
        let Job::Exec(r) = assignment.job else {
            panic!("exec job")
        };
        let record = assignment.assignment_record.exec.unwrap();
        assert!(r.context.token.starts_with(JOB_TOKEN_PREFIX));
        assert_eq!(record.token_hash, hash_job_token(&r.context.token));
        assert_eq!(
            (
                r.context.project_name.as_str(),
                r.context.task_name.as_str()
            ),
            ("infra", "master")
        );
    }

    #[test]
    fn an_exec_job_is_not_offered_to_a_worker_it_does_not_fit() {
        use crate::test_jobs::{allow_all, exec_caps, exec_job};
        use gradient_types::exec::{ExecDefaults, ExecSpec};

        let job = PendingJob::Exec(Box::new(exec_job(ExecSpec {
            labels: vec!["3d-printer".into()],
            ..ExecSpec::default()
        })));
        assert!(!visible_to(
            &job,
            &ProjectAccess::AllProjects,
            Some(&exec_caps(allow_all(), ExecDefaults::default()))
        ));
    }

    #[test]
    fn exec_job_for_project_with_secret_released_on_second_worker_is_placed_on_second_worker_and_project_without_released_secret_gets_not_found_refusal()
     {
        use crate::exec_secrets::{ResolvedSecretNames, secret_refusal};
        use crate::test_jobs::{
            exec_job, exec_worker_caps_allowing_all_commands_with_sops_secret_for_one_project,
            worker_info,
        };
        use gradient_types::exec::{ExecDefaults, ExecSpec};

        let project_id = ProjectId::now_v7();
        let project_p2_id = ProjectId::now_v7();
        let third_project_with_no_release_on_any_worker = ProjectId::now_v7();
        let first_worker_caps =
            exec_worker_caps_allowing_all_commands_with_sops_secret_for_one_project(
                "hf-token", project_id,
            );
        let second_worker_caps =
            exec_worker_caps_allowing_all_commands_with_sops_secret_for_one_project(
                "hf-token",
                project_p2_id,
            );
        let pending_exec_job_for_project_with_hf_token_worker_secret =
            |project_id: ProjectId| PendingExecJob {
                project_id,
                secrets: ResolvedSecretNames {
                    worker: vec!["hf-token".into()],
                    ..Default::default()
                },
                ..exec_job(ExecSpec::default())
            };

        let mut tracker = JobTracker::new();
        let job = pending_exec_job_for_project_with_hf_token_worker_secret(project_p2_id);
        let key = exec_job_key(job.exec_job);
        tracker.add_pending(key.clone(), PendingJob::Exec(Box::new(job)));
        assert!(take_exec(&mut tracker, "w1", &first_worker_caps).is_none());
        let assignment = take_exec(&mut tracker, "w2", &second_worker_caps).expect("placed");
        assert_eq!(assignment.job_id(), key);

        let job = pending_exec_job_for_project_with_hf_token_worker_secret(
            third_project_with_no_release_on_any_worker,
        );
        let requirement = job
            .spec
            .requirement_on(&job.architecture, &ExecDefaults::default());
        let workers = [
            worker_info("w1", first_worker_caps),
            worker_info("w2", second_worker_caps),
        ];
        assert_eq!(
            secret_refusal(
                &requirement,
                &job.secrets,
                &workers,
                third_project_with_no_release_on_any_worker
            )
            .expect("refused")
            .to_string(),
            r#"secret "hf-token" not found in project secrets, repository sops files or worker sops files"#
        );
    }

    #[test]
    fn companion_keys_carry_their_index() {
        let evaluation = EvaluationId::now_v7();

        assert_eq!(eval_job_key(evaluation, 2), format!("eval:{evaluation}:2"));
        assert_eq!(eval_job_key(evaluation, 0), format!("eval:{evaluation}"));
        for index in [0, 1, 3] {
            assert_eq!(
                parse_eval_job_key(&eval_job_key(evaluation, index)),
                Some((evaluation, index))
            );
        }
        assert_eq!(
            parse_eval_job_key(&build_job_key(DerivationBuildId::now_v7())),
            None
        );
        assert_eq!(parse_eval_job_key(&format!("eval:{evaluation}:x")), None);
    }

    #[test]
    fn a_pending_job_reports_its_own_key() {
        let peer = ProjectId::now_v7();

        let eval = eval_job(peer);
        let PendingJob::Eval(e) = &eval else {
            unreachable!("eval_job builds an eval")
        };
        assert_eq!(eval.job_key(), eval_job_key(e.evaluation_id, 0));

        let build = build_job(peer, vec![]);
        let PendingJob::Compute(b) = &build else {
            unreachable!("build_job builds a build")
        };
        assert_eq!(Some(build.job_key()), b.derivation_build.map(build_job_key));

        let hash = crate::test_jobs::sbom_outputs_job(EvaluationId::now_v7(), peer);
        let parts = sbom_outputs_job_of_key(&hash.job_key()).expect("the key of an SBOM job");
        assert_eq!(
            (parts.evaluation, parts.derivation, parts.store_hash),
            (
                hash.evaluation_id,
                hash.derivation,
                crate::cases::A_OUT.to_owned()
            )
        );
    }

    #[test]
    fn prioritize_lifts_the_evaluations_eval_job_and_the_named_builds_only() {
        let peer = ProjectId::now_v7();
        let eval = eval_job(peer);
        let other_eval = eval_job(peer);
        let named = build_job(peer, vec![]);
        let unnamed = build_job(peer, vec![]);
        let evaluation = eval.evaluation_id();
        let shared_build = named.derivation_build().expect("build");

        let mut tracker = JobTracker::new();
        for (key, job) in [
            ("e1", eval),
            ("e2", other_eval),
            ("b1", named),
            ("b2", unnamed),
        ] {
            tracker.add_pending(key.into(), job);
        }
        tracker.prioritize(Some(evaluation), &HashSet::from([shared_build]));

        let lifted = |key: &str| tracker.pending_job(key).expect("pending").prioritized();
        assert!(lifted("e1"));
        assert!(!lifted("e2"));
        assert!(lifted("b1"));
        assert!(!lifted("b2"));
    }

    #[test]
    fn only_a_pruned_evaluation_prunes_its_walk() {
        let peer = ProjectId::now_v7();
        let mut full = eval_job(peer);
        if let PendingJob::Eval(e) = &mut full {
            e.walk_mode = WalkMode::Full;
        }

        assert!(eval_job(peer).prunes_walk());
        assert!(!full.prunes_walk());
        assert!(!build_job(peer, vec![]).prunes_walk());
    }

    pub(super) fn eval_job(peer: ProjectId) -> PendingJob {
        PendingJob::Eval(PendingEvalJob {
            evaluation_id: EvaluationId::now_v7(),
            task_id: None,
            project_id: peer,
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
            prioritized: false,
            build_request: false,
            estimate: Default::default(),
            walk_mode: Default::default(),
            eval_index: 0,
            continuation: None,
            evaluation_kind: EvaluationKind::Normal,
            flake_fetch_needs_secrets: false,
            derivation_batch_save_failure_message: None,
            allows_project_credentials_and_privileged_actions: true,
        })
    }

    fn fetch_eval_job(peer: ProjectId) -> PendingJob {
        PendingJob::Eval(PendingEvalJob {
            evaluation_id: EvaluationId::now_v7(),
            task_id: None,
            project_id: peer,
            commit_id: CommitId::now_v7(),
            repository: "git+ssh://git@example.com/repo".into(),
            job: FlakeJob {
                steps: vec![
                    FlakeStep::FetchFlake,
                    FlakeStep::EvaluateFlake,
                    FlakeStep::EvaluateDerivations,
                ],
                source: FlakeSource::Repository {
                    url: "git+ssh://git@example.com/repo".into(),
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
            prioritized: false,
            build_request: false,
            estimate: Default::default(),
            walk_mode: Default::default(),
            eval_index: 0,
            continuation: None,
            evaluation_kind: EvaluationKind::Normal,
            flake_fetch_needs_secrets: true,
            derivation_batch_save_failure_message: None,
            allows_project_credentials_and_privileged_actions: true,
        })
    }

    #[test]
    fn an_import_lift_reaches_queued_builds_and_leaves_once_the_import_finished() {
        let peer = ProjectId::now_v7();
        let (dependency, plain, mut unchecked) = (
            build_job(peer, vec![]),
            build_job(peer, vec![]),
            build_job(peer, vec![]),
        );
        if let PendingJob::Compute(b) = &mut unchecked {
            b.ifd = true;
        }
        let ids = [&dependency, &plain, &unchecked].map(|j| j.derivation_build().expect("build"));
        let mut tracker = JobTracker::new();
        for (key, job) in [("dep", dependency), ("plain", plain), ("new", unchecked)] {
            tracker.add_pending(key.into(), job);
        }

        assert_eq!(tracker.pending_shared_builds().len(), 3);
        let checked = HashSet::from([ids[0], ids[1]]);
        tracker.lift_imports(&checked, &HashSet::from([ids[0]]));
        let lifted =
            |tracker: &JobTracker, key: &str| tracker.pending_job(key).expect("pending").ifd();
        assert!(
            lifted(&tracker, "dep"),
            "a build queued before the import gains the lift"
        );
        assert!(!lifted(&tracker, "plain"));
        assert!(
            lifted(&tracker, "new"),
            "a build outside the checked set keeps its flag"
        );

        tracker.lift_imports(&checked, &HashSet::new());
        assert!(!lifted(&tracker, "dep"), "the lift ends with the import");
    }

    #[test]
    fn rerank_pending_builds_updates_changed_queued_and_waiting_cluster_members() {
        let peer = ProjectId::now_v7();
        let cluster = ClusterJobId::now_v7();
        let (ranked, unranked, member_job) = (
            build_job(peer, vec![]),
            build_job(peer, vec![]),
            build_job(peer, vec![]),
        );
        let derivation = |job: &PendingJob| match job {
            PendingJob::Compute(b) => b.derivation,
            _ => unreachable!(),
        };
        let changed = HashSet::from([derivation(&ranked), derivation(&member_job)]);
        let mut tracker = JobTracker::new();
        tracker.add_pending("build:ranked".into(), ranked);
        tracker.add_pending("build:unranked".into(), unranked);
        tracker.add_member(member(cluster, 2), "build:member".into(), member_job);
        let rank = ChainRank {
            priority: 1.0,
            is_chain_step: true,
        };

        tracker.rerank_pending_builds(|b| {
            if changed.contains(&b.derivation) {
                b.chain = rank;
            }
        });

        let chain_of = |job: Option<&PendingJob>| match job {
            Some(PendingJob::Compute(b)) => b.chain,
            _ => panic!("a queued build"),
        };
        assert_eq!(chain_of(tracker.pending_job("build:ranked")), rank);
        assert_eq!(
            chain_of(tracker.pending_job("build:unranked")),
            ChainRank::default()
        );
        let waiting = tracker.waiting_cluster(cluster).expect("the cluster waits");
        assert_eq!(chain_of(waiting.members[0].job.as_ref()), rank);
    }

    fn keyed_build(tracker: &mut JobTracker, job_id: &str, pname: &str) -> DerivationId {
        let mut job = build_job(gradient_fixtures::ids::project_id(), vec![]);
        let PendingJob::Compute(build) = &mut job else {
            unreachable!()
        };
        build.history_key = Some(gradient_pool::estimate::GroupKey {
            architecture: "x86_64-linux".into(),
            pname: pname.into(),
            input_pnames: vec!["cmake".into()],
            traits: Default::default(),
        });
        let derivation = build.derivation;
        tracker.add_pending(job_id.into(), job);
        derivation
    }

    fn refresh_estimates(tracker: &mut JobTracker, history: &crate::build_history::BuildHistory) {
        let wanted = tracker.estimates_to_refresh(&history.take_changes());
        tracker.learn_estimates(history.estimate_all(wanted));
    }

    fn out_of_memory_attempt_core_counts(tracker: &JobTracker, job_id: &str) -> Vec<u32> {
        let Some(PendingJob::Compute(build)) = tracker.pending_job(job_id) else {
            unreachable!()
        };
        let kills = &build.estimate.attempts_killed_for_memory;
        kills.iter().map(|kill| kill.cores).collect()
    }

    #[test]
    fn a_refit_keeps_the_known_output_size_of_a_pending_build() {
        let mut tracker = JobTracker::new();
        let mut job = build_job(gradient_fixtures::ids::project_id(), vec![]);
        let PendingJob::Compute(build) = &mut job else {
            unreachable!()
        };
        build.estimate.output_nar_bytes = Some(1_000);
        build.estimate.output_nar_bytes_known = true;
        tracker.add_pending("known".into(), job);

        tracker.learn_estimates(vec![(
            "known".into(),
            BuildEstimate {
                output_nar_bytes: Some(5_000),
                ..BuildEstimate::default()
            },
        )]);

        let Some(PendingJob::Compute(build)) = tracker.pending_job("known") else {
            unreachable!()
        };
        assert_eq!(build.estimate.output_nar_bytes, Some(1_000));
    }

    #[test]
    fn a_pending_build_follows_an_out_of_memory_kill_read_after_its_admission() {
        let mut tracker = JobTracker::new();
        let killed = keyed_build(&mut tracker, "torch", "torch");
        keyed_build(&mut tracker, "torch-again", "torch");
        let history = crate::build_history::BuildHistory::with_out_of_memory_kill(
            gradient_pool::estimate::GroupKey {
                architecture: "x86_64-linux".into(),
                pname: "torch".into(),
                input_pnames: vec!["cmake".into()],
                traits: Default::default(),
            },
            killed,
            gradient_types::memory_kill_retries::AttemptKilledForMemory {
                cores: 64,
                peak_ram_mb: Some(100_000),
                ram_total_mb: Some(128_000),
                ..Default::default()
            },
        );

        refresh_estimates(&mut tracker, &history);

        assert_eq!(out_of_memory_attempt_core_counts(&tracker, "torch"), [64]);
        assert!(out_of_memory_attempt_core_counts(&tracker, "torch-again").is_empty());
    }

    #[tokio::test]
    async fn only_builds_of_a_package_with_new_samples_are_estimated_again() {
        let mut tracker = JobTracker::new();
        let killed = keyed_build(&mut tracker, "torch", "torch");
        keyed_build(&mut tracker, "hello", "hello");
        let history = crate::build_history::BuildHistory::with_out_of_memory_kill(
            gradient_pool::estimate::GroupKey {
                architecture: "x86_64-linux".into(),
                pname: "torch".into(),
                input_pnames: vec!["cmake".into()],
                traits: Default::default(),
            },
            killed,
            gradient_types::memory_kill_retries::AttemptKilledForMemory {
                cores: 64,
                peak_ram_mb: Some(100_000),
                ram_total_mb: Some(128_000),
                ..Default::default()
            },
        );

        let wanted: Vec<String> = tracker
            .estimates_to_refresh(&history.take_changes())
            .into_iter()
            .map(|(job_id, ..)| job_id)
            .collect();
        assert_eq!(wanted, vec!["torch".to_owned()]);
        assert!(history.take_changes().is_empty());

        history.refit().await;
        assert_eq!(
            tracker.estimates_to_refresh(&history.take_changes()).len(),
            2
        );

        history.refit().await;
        assert!(history.take_changes().is_empty());
    }

    fn build_predicted(peak_ram_mb: u64) -> PendingJob {
        let mut job = build_job(ProjectId::now_v7(), vec![]);
        if let PendingJob::Compute(build) = &mut job {
            build.estimate = gradient_pool::score::BuildEstimate::fixed(Some(peak_ram_mb), None, 1);
        }
        job
    }

    fn build_worker(total_mb: u64, free_mb: u64, reserved_mb: u64) -> WorkerCaps {
        WorkerCaps {
            metrics: Some(gradient_pool::score::WorkerMetricsView {
                ram_total_mb: total_mb,
                ram_free_mb: Some(free_mb),
                ram_reserved_mb: reserved_mb,
                ..Default::default()
            }),
            ..build_caps(&["x86_64-linux"], &[])
        }
    }

    #[test]
    fn largest_visible_connected_worker_ram_mb_for_pending_job_ignores_workers_without_metrics_zero_ram_other_architecture_or_project_access_and_uses_total_ram()
     {
        let mut tracker = JobTracker::new();
        let job = build_predicted(113_218);
        let mut unmeasured = build_worker(0, 0, 0);
        unmeasured.metrics = None;
        let zero = build_worker(0, 0, 0);
        let mut other_architecture = build_worker(256_000, 256_000, 0);
        other_architecture.architectures = vec!["aarch64-linux".into()];
        let not_granted = build_worker(512_000, 512_000, 0);
        let busy = build_worker(128_540, 60_000, 40_000);
        tracker.replace_connected_workers(vec![
            ("w1".into(), ProjectAccess::AllProjects, unmeasured),
            ("w2".into(), ProjectAccess::AllProjects, zero),
            ("w3".into(), ProjectAccess::AllProjects, other_architecture),
            (
                "w4".into(),
                ProjectAccess::OnlyListedProjects(HashSet::new()),
                not_granted,
            ),
            ("w5".into(), ProjectAccess::AllProjects, busy),
        ]);

        assert_eq!(
            tracker.largest_visible_connected_worker_ram_mb_for_pending_job(&job),
            Some(128_540),
            "The largest available worker is a busy x86_64-linux worker with 128540 MB total RAM."
        );
    }

    #[test]
    fn largest_visible_connected_worker_ram_mb_follows_the_latest_worker_list_in_any_order() {
        let mut tracker = JobTracker::new();
        let job = build_predicted(1_000);
        let mut other_architecture = build_worker(512_000, 512_000, 0);
        other_architecture.architectures = vec!["aarch64-linux".into()];
        let largest = |tracker: &JobTracker| {
            tracker.largest_visible_connected_worker_ram_mb_for_pending_job(&job)
        };

        tracker.replace_connected_workers(vec![
            (
                "w1".into(),
                ProjectAccess::AllProjects,
                build_worker(64_000, 64_000, 0),
            ),
            ("w2".into(), ProjectAccess::AllProjects, other_architecture),
            (
                "w3".into(),
                ProjectAccess::AllProjects,
                build_worker(256_000, 1_000, 200_000),
            ),
            (
                "w4".into(),
                ProjectAccess::AllProjects,
                build_worker(128_000, 128_000, 0),
            ),
        ]);
        assert_eq!(largest(&tracker), Some(256_000));

        tracker.replace_connected_workers(vec![
            (
                "w4".into(),
                ProjectAccess::AllProjects,
                build_worker(128_000, 128_000, 0),
            ),
            (
                "w1".into(),
                ProjectAccess::AllProjects,
                build_worker(64_000, 64_000, 0),
            ),
        ]);
        assert_eq!(largest(&tracker), Some(128_000));

        tracker.replace_connected_workers(vec![(
            "w2".into(),
            ProjectAccess::AllProjects,
            build_worker(0, 0, 0),
        )]);
        assert_eq!(largest(&tracker), None);
    }

    fn build_job(peer: ProjectId, required: Vec<Arc<StorePathNode>>) -> PendingJob {
        build_job_arch(peer, required, "x86_64-linux", vec![])
    }

    fn record_for(tracker: &JobTracker, job_id: &str) -> AssignmentRecord {
        record_with_breakdown(tracker, job_id, ScoreBreakdown::default())
    }

    fn record_with_breakdown(
        tracker: &JobTracker,
        job_id: &str,
        rule_score_breakdown: ScoreBreakdown,
    ) -> AssignmentRecord {
        let sc = ScoredCandidate {
            total: 1.0,
            vetoed: false,
            choice: None,
            rule_score_breakdown,
            store_bloom_filter_missing_inputs_and_outputs_present: WorkerJobScore::default(),
            job_project_running_build_work_share: None,
            scored_at: gradient_types::now(),
        };

        assignment_record_for(
            job_id,
            tracker.pending_job(job_id).expect("the job is pending"),
            DispatchedJobId::now_v7(),
            &sc,
            serde_json::json!({}),
            serde_json::json!({}),
        )
    }

    #[test]
    fn pending_job_is_no_larger_than_a_pending_compute_job() {
        assert_eq!(
            std::mem::size_of::<PendingJob>(),
            std::mem::size_of::<PendingComputeJob>()
        );
    }

    #[test]
    fn unknown_caps_get_build_job() {
        let mut tracker = JobTracker::new();
        tracker.add_pending("build:a".into(), build_job(ProjectId::now_v7(), vec![]));
        let mut record = record_for(&tracker, "build:a");
        let mut job = tracker.pending_job("build:a").cloned().expect("pending");
        let newest = WorkerCaps {
            protocol_version: SBOM_COLLECTION_SINCE,
            ..crate::test_jobs::build_only_caps()
        };
        let without_hash_steps = WorkerCaps {
            protocol_version: SBOM_COLLECTION_SINCE - 1,
            ..crate::test_jobs::build_only_caps()
        };
        let older = WorkerCaps {
            protocol_version: JOB_COMPUTE_SINCE - 1,
            ..crate::test_jobs::build_only_caps()
        };

        assert!(matches!(
            job.assigned_job(None, &mut record, None),
            Some(Job::Build(_))
        ));
        assert!(matches!(
            job.assigned_job(Some(&older), &mut record, None),
            Some(Job::Build(_))
        ));
        assert!(matches!(
            job.assigned_job(Some(&newest), &mut record, None),
            Some(Job::Compute(compute)) if compute.has_build_job_steps()
        ));

        let hash = PendingJob::Compute(crate::test_jobs::sbom_outputs_job(
            EvaluationId::now_v7(),
            ProjectId::now_v7(),
        ));
        assert!(!job_eligible_for_caps(&hash, None));
        assert!(!job_eligible_for_caps(&hash, Some(&older)));
        assert!(!job_eligible_for_caps(&hash, Some(&without_hash_steps)));
        assert!(job_eligible_for_caps(&hash, Some(&newest)));
    }

    #[test]
    fn a_build_holds_its_slot_through_download_build_and_upload() {
        let mut tracker = JobTracker::new();
        tracker.add_pending("build:a".into(), build_job(ProjectId::now_v7(), vec![]));
        let slot_busy = |build_secs| {
            let breakdown = ScoreBreakdown {
                estimate: Some(TimeEstimate {
                    download_secs: 5.0,
                    path_secs: 1.0,
                    build_secs,
                    upload_secs: 4.0,
                    ..TimeEstimate::default()
                }),
                ..ScoreBreakdown::default()
            };
            record_with_breakdown(&tracker, "build:a", breakdown).slot_busy_seconds
        };

        assert_eq!(slot_busy(10.0), Some(20.0));
        assert_eq!(slot_busy(0.0), None);
    }

    #[test]
    fn predicts_end_from_transfer_time() {
        let mut tracker = JobTracker::new();
        let PendingJob::Compute(mut copy) = build_job(ProjectId::now_v7(), vec![]) else {
            unreachable!("build_job builds a build");
        };
        copy.substitute = true;
        copy.job.build.kind = BuildSpecKind::Substitute;
        tracker.add_pending("build:copy".into(), PendingJob::Compute(copy));
        let slot_busy = |download_secs| {
            let breakdown = ScoreBreakdown {
                estimate: Some(TimeEstimate {
                    start_delay_secs: 50.0,
                    download_secs,
                    ..TimeEstimate::default()
                }),
                ..ScoreBreakdown::default()
            };
            record_with_breakdown(&tracker, "build:copy", breakdown).slot_busy_seconds
        };

        assert_eq!(slot_busy(3.0), Some(53.0));
        assert_eq!(slot_busy(0.0), None);
    }

    fn build_job_arch(
        peer: ProjectId,
        required: Vec<Arc<StorePathNode>>,
        architecture: &str,
        required_features: Vec<String>,
    ) -> PendingJob {
        let derivation_build = DerivationBuildId::now_v7();
        PendingJob::Compute(PendingComputeJob {
            build_ram: None,
            derivation_build: Some(derivation_build),
            derivation: DerivationId::now_v7(),
            evaluation_id: EvaluationId::now_v7(),
            project_id: peer,
            job: BuildJob {
                build: BuildSpec {
                    build_id: derivation_build.to_string(),
                    drv_path: "/nix/store/abc.drv".into(),
                    kind: BuildSpecKind::Build,
                    is_fixed_output: false,
                    outputs: vec![],
                    timeout_secs: None,
                    max_silent_secs: None,
                    build_cores: None,
                    input_realisations: Vec::new(),
                    ..Default::default()
                },
                requirement: BuildRequirement {
                    architecture: architecture.into(),
                    required_features,
                },
            }
            .into(),
            shared_direct_input_store_paths_with_probe_words_and_nar_sizes: required.into(),
            output_path_bloom_filter_probe_words_after_store_path_mapping: Default::default(),
            dependency_count: 0,
            critical_path_seconds: 0.0,
            chain: ChainRank::default(),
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

    fn build_caps(architectures: &[&str], features: &[&str]) -> WorkerCaps {
        WorkerCaps {
            architectures: architectures.iter().map(|a| (*a).into()).collect(),
            system_features: features.iter().map(|f| (*f).into()).collect(),
            capabilities: GradientCapabilities {
                build: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn can_build_multi_arch_worker_accepts_one_of_many() {
        let caps = build_caps(&["x86_64-linux", "aarch64-linux"], &[]);
        assert!(caps.can_build("x86_64-linux", &[]));
        assert!(caps.can_build("aarch64-linux", &[]));
        assert!(!caps.can_build("riscv64-linux", &[]));
    }

    #[test]
    fn can_build_requires_all_features() {
        let caps = build_caps(&["x86_64-linux"], &["kvm"]);
        assert!(caps.can_build("x86_64-linux", &["kvm".into()]));
        assert!(!caps.can_build("x86_64-linux", &["kvm".into(), "big-parallel".into()],));
    }

    fn flake_job(steps: Vec<FlakeStep>) -> FlakeJob {
        FlakeJob {
            steps,
            source: FlakeSource::Cached {
                store_path: "/nix/store/abc-source".into(),
                commit: None,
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
        }
    }

    #[test]
    fn can_eval_requires_eval_for_evaluation_steps() {
        let fetch_only = WorkerCaps {
            capabilities: GradientCapabilities {
                network: true,
                secrets: true,
                ..Default::default()
            },
            protocol_version: SBOM_COLLECTION_SINCE,
            ..Default::default()
        };
        let network_only = WorkerCaps {
            capabilities: GradientCapabilities {
                network: true,
                ..Default::default()
            },
            protocol_version: SBOM_COLLECTION_SINCE,
            ..Default::default()
        };
        let eval_only = WorkerCaps {
            capabilities: GradientCapabilities {
                eval: true,
                ..Default::default()
            },
            protocol_version: SBOM_COLLECTION_SINCE,
            ..Default::default()
        };
        let both = WorkerCaps {
            capabilities: GradientCapabilities {
                network: true,
                secrets: true,
                eval: true,
                ..Default::default()
            },
            protocol_version: SBOM_COLLECTION_SINCE,
            ..Default::default()
        };
        let bundled = flake_job(vec![
            FlakeStep::FetchFlake,
            FlakeStep::EvaluateFlake,
            FlakeStep::EvaluateDerivations,
        ]);
        let cached_eval = flake_job(vec![FlakeStep::EvaluateDerivations]);
        let fetch = FlakeJob {
            source: FlakeSource::Repository {
                url: "git+ssh://git@example.com/repo".into(),
                commit: "abc123".into(),
                fetch_submodules: false,
            },
            ..flake_job(vec![FlakeStep::FetchFlake])
        };

        assert!(
            !fetch_only.can_eval(&bundled, false),
            "fetch-only lacks eval"
        );
        assert!(
            !eval_only.can_eval(&bundled, false),
            "eval-only lacks fetch"
        );
        assert!(both.can_eval(&bundled, false));
        assert!(eval_only.can_eval(&cached_eval, false));
        assert!(
            !fetch_only.can_eval(&cached_eval, false),
            "cached eval needs eval"
        );
        assert!(fetch_only.can_eval(&fetch, true));
        assert!(
            !eval_only.can_eval(&fetch, true),
            "fetch step needs network"
        );
        assert!(
            !network_only.can_eval(&fetch, true),
            "fetch step of an ssh repository needs secrets"
        );
    }

    #[test]
    fn add_pending_does_not_requeue_active_job() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending("build:1".into(), build_job(peer, vec![]));
        let record = record_for(&tracker, "build:1");
        assert!(
            tracker
                .assign_pending("worker", "build:1", record, None, None)
                .is_some(),
            "job should assign"
        );
        assert_eq!(tracker.pending_count(), 0);
        assert_eq!(tracker.active_count(), 1);

        tracker.add_pending("build:1".into(), build_job(peer, vec![]));
        assert_eq!(
            tracker.pending_count(),
            0,
            "active job must not be re-queued"
        );
        assert_eq!(tracker.active_count(), 1);
    }

    fn assigned(tracker: &mut JobTracker, job_id: &str) -> DispatchedJobId {
        tracker.add_pending(job_id.into(), build_job(ProjectId::now_v7(), vec![]));
        let record = record_for(tracker, job_id);
        let assignment = record.assignment_id;
        tracker
            .assign_pending("w1", job_id, record, None, None)
            .expect("the job assigns");
        assignment
    }

    #[test]
    fn an_abort_the_worker_never_confirms_is_dropped_after_the_grace() {
        let mut tracker = JobTracker::new();
        let aborted = assigned(&mut tracker, "build:1");
        assigned(&mut tracker, "build:2");
        let (t0, grace) = (Instant::now(), Duration::from_secs(300));

        tracker.mark_aborting("build:1", t0);

        assert!(
            tracker
                .take_overdue_aborts(t0 + grace - Duration::from_secs(1), grace)
                .is_empty(),
            "the worker still has time to confirm"
        );
        assert_eq!(
            tracker
                .take_overdue_aborts(t0 + grace, grace)
                .into_iter()
                .map(|(worker, job_id, assignment, _)| (worker, job_id, assignment))
                .collect::<Vec<_>>(),
            vec![("w1".to_owned(), "build:1".to_owned(), aborted)]
        );
        assert!(!tracker.contains_job("build:1"));
        assert!(
            tracker.contains_job("build:2"),
            "a job nobody aborted is never overdue"
        );
    }

    #[test]
    fn a_lost_report_batch_of_a_closed_split_member_is_stored_on_a_running_sibling() {
        let mut tracker = JobTracker::new();
        let evaluation = EvaluationId::now_v7();
        let sibling = eval_job_key(evaluation, 1);
        let mut job = eval_job(ProjectId::now_v7());
        if let PendingJob::Eval(e) = &mut job {
            e.evaluation_id = evaluation;
            e.eval_index = 1;
        }
        tracker.add_pending(sibling.clone(), job);
        let record = record_for(&tracker, &sibling);
        tracker
            .assign_pending("w1", &sibling, record, None, None)
            .expect("the job assigns");

        assert!(
            !tracker.store_lost_report_batch_failure_message_for_evaluation_job(
                &sibling,
                EvaluationId::now_v7(),
                "lost".into(),
            ),
            "a running job of another evaluation never carries the failure"
        );
        assert!(
            tracker.store_lost_report_batch_failure_message_for_evaluation_job(
                &eval_job_key(evaluation, 0),
                evaluation,
                "lost".into(),
            )
        );
        assert_eq!(
            tracker
                .active_eval_job(&sibling)
                .and_then(|job| job.derivation_batch_save_failure_message.as_deref()),
            Some("lost")
        );
    }

    #[test]
    fn a_job_assigned_again_after_an_abort_starts_without_a_deadline() {
        let mut tracker = JobTracker::new();
        let (t0, grace) = (Instant::now(), Duration::from_secs(300));
        assigned(&mut tracker, "build:1");
        tracker.mark_aborting("build:1", t0);
        tracker.remove_active("build:1");

        assigned(&mut tracker, "build:1");

        assert!(tracker.take_overdue_aborts(t0 + grace, grace).is_empty());
        assert!(tracker.contains_job("build:1"));
    }

    #[test]
    fn a_repeated_abort_keeps_the_first_deadline() {
        let mut tracker = JobTracker::new();
        let (t0, grace) = (Instant::now(), Duration::from_secs(300));
        assigned(&mut tracker, "build:1");

        tracker.mark_aborting("build:1", t0);
        tracker.mark_aborting("build:1", t0 + grace);

        assert_eq!(tracker.take_overdue_aborts(t0 + grace, grace).len(), 1);
    }

    #[test]
    fn pending_job_visible_only_to_authorized_peer() {
        let peer_a = ProjectId::now_v7();
        let peer_b = ProjectId::now_v7();
        let authorized = ProjectAccess::OnlyListedProjects(HashSet::from([peer_a]));

        assert!(visible_to(&eval_job(peer_a), &authorized, None));
        assert!(!visible_to(&eval_job(peer_b), &authorized, None));
    }

    #[test]
    fn build_job_requires_worker_architecture_and_builtin_is_visible_to_all() {
        let peer = ProjectId::now_v7();
        let x86_caps = build_caps(&["x86_64-linux"], &[]);
        let visible = |architecture: &str| {
            let job = build_job_arch(peer, vec![], architecture, vec![]);
            visible_to(&job, &ProjectAccess::AllProjects, Some(&x86_caps))
        };

        assert!(visible("x86_64-linux"));
        assert!(visible("builtin"));
        assert!(!visible("aarch64-linux"));
    }

    #[test]
    fn fetch_flake_job_requires_fetch_capability() {
        // Regression guard for #252. A FetchFlake job is cloning over SSH and must only go to
        // workers with network and secrets. Only those workers are receiving SSH credentials.
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending("j1".into(), fetch_eval_job(peer));

        let no_fetch = WorkerCaps {
            architectures: vec!["x86_64-linux".into()],
            system_features: vec![],
            ..Default::default()
        };
        let p = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let inst = gradient_pool::score::InstanceContext::default();
        assert!(
            tracker
                .take_best_of_kind(
                    "w1",
                    &ProjectAccess::AllProjects,
                    Some(&no_fetch),
                    None,
                    &JobKind::Flake,
                    &*p,
                    &inst,
                    &[],
                    &[],
                )
                .is_none(),
            "worker without network and secrets must not receive a fetch flake job"
        );
        assert_eq!(tracker.pending_count(), 1);

        let with_fetch = WorkerCaps {
            architectures: vec!["x86_64-linux".into()],
            system_features: vec![],
            capabilities: GradientCapabilities {
                network: true,
                secrets: true,
                eval: true,
                ..Default::default()
            },
            protocol_version: SBOM_COLLECTION_SINCE,
            ..Default::default()
        };
        assert!(
            tracker
                .take_best_of_kind(
                    "w2",
                    &ProjectAccess::AllProjects,
                    Some(&with_fetch),
                    None,
                    &JobKind::Flake,
                    &*p,
                    &inst,
                    &[],
                    &[],
                )
                .is_some(),
            "worker with network, secrets and eval must receive the bundled flake job"
        );
    }

    #[test]
    fn cached_eval_job_requires_eval_not_fetch() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending("j1".into(), eval_job(peer));

        let eval_no_fetch = WorkerCaps {
            architectures: vec![],
            system_features: vec![],
            capabilities: GradientCapabilities {
                eval: true,
                ..Default::default()
            },
            protocol_version: SBOM_COLLECTION_SINCE,
            ..Default::default()
        };
        let p = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let inst = gradient_pool::score::InstanceContext::default();
        assert!(
            tracker
                .take_best_of_kind(
                    "w1",
                    &ProjectAccess::AllProjects,
                    Some(&eval_no_fetch),
                    None,
                    &JobKind::Flake,
                    &*p,
                    &inst,
                    &[],
                    &[],
                )
                .is_some(),
            "cached eval job must run on an eval-capable worker without network"
        );
    }

    #[test]
    fn bundled_eval_job_skips_worker_without_eval() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending("j1".into(), fetch_eval_job(peer));

        let fetch_build = WorkerCaps {
            architectures: vec!["x86_64-linux".into()],
            system_features: vec![],
            capabilities: GradientCapabilities {
                network: true,
                secrets: true,
                build: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let p = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let inst = gradient_pool::score::InstanceContext::default();
        assert!(
            tracker
                .take_best_of_kind(
                    "w1",
                    &ProjectAccess::AllProjects,
                    Some(&fetch_build),
                    None,
                    &JobKind::Flake,
                    &*p,
                    &inst,
                    &[],
                    &[],
                )
                .is_none(),
            "worker without eval must not receive a bundled eval job"
        );
        assert_eq!(tracker.pending_count(), 1);
    }

    #[test]
    fn test_take_best_of_kind_skips_wrong_arch() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending(
            "arm".into(),
            build_job_arch(peer, vec![], "aarch64-linux", vec![]),
        );
        let x86_caps = build_caps(&["x86_64-linux"], &[]);
        let p = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let inst = gradient_pool::score::InstanceContext::default();
        let assignment = tracker.take_best_of_kind(
            "w1",
            &ProjectAccess::AllProjects,
            Some(&x86_caps),
            None,
            &JobKind::Build,
            &*p,
            &inst,
            &[],
            &[],
        );
        assert!(assignment.is_none());
        assert_eq!(tracker.pending_count(), 1);
    }

    #[test]
    fn a_substitution_the_job_policy_refuses_a_worker_goes_to_another_worker() {
        use crate::test_jobs::{RESTRICTED_WORKER, TRUSTED_KEY, TrustedSubstitutionsOnly};

        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        let untrusted = vec![Some("other-1:o0o0".to_owned())];
        let trusted = vec![Some(TRUSTED_KEY.to_owned())];
        for (id, keys) in [("untrusted", untrusted), ("trusted", trusted)] {
            let job = crate::test_jobs::substitution_job(peer, DerivationBuildId::now_v7(), keys);
            tracker.add_pending(id.into(), PendingJob::Compute(job));
        }
        let policy: std::sync::Arc<dyn gradient_pool::WorkerJobPolicy> =
            std::sync::Arc::new(TrustedSubstitutionsOnly);
        let caps = |worker: &str| WorkerCaps {
            capabilities: GradientCapabilities {
                network: true,
                build: true,
                ..Default::default()
            },
            allowed_jobs: gradient_pool::AllowedJobs::of(worker, None, &policy),
            ..Default::default()
        };
        let (restricted, other) = (caps(RESTRICTED_WORKER), caps("other"));
        let p = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let inst = gradient_pool::score::InstanceContext::default();
        let mut take = |worker: &str, caps: &WorkerCaps| {
            tracker
                .take_best_of_kind(
                    worker,
                    &ProjectAccess::AllProjects,
                    Some(caps),
                    None,
                    &JobKind::Build,
                    &*p,
                    &inst,
                    &[],
                    &[],
                )
                .map(|a| a.job_id().to_owned())
        };

        assert_eq!(
            take(RESTRICTED_WORKER, &restricted).as_deref(),
            Some("trusted")
        );
        assert_eq!(take(RESTRICTED_WORKER, &restricted), None);
        assert_eq!(take("other", &other).as_deref(), Some("untrusted"));
    }

    #[test]
    fn test_take_best_of_kind_requires_features() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending(
            "kvm".into(),
            build_job_arch(peer, vec![], "x86_64-linux", vec!["kvm".into()]),
        );
        let no_kvm = build_caps(&["x86_64-linux"], &[]);
        let with_kvm = build_caps(&["x86_64-linux"], &["kvm"]);
        let p = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let inst = gradient_pool::score::InstanceContext::default();
        assert!(
            tracker
                .take_best_of_kind(
                    "w1",
                    &ProjectAccess::AllProjects,
                    Some(&no_kvm),
                    None,
                    &JobKind::Build,
                    &*p,
                    &inst,
                    &[],
                    &[],
                )
                .is_none()
        );
        assert!(
            tracker
                .take_best_of_kind(
                    "w2",
                    &ProjectAccess::AllProjects,
                    Some(&with_kvm),
                    None,
                    &JobKind::Build,
                    &*p,
                    &inst,
                    &[],
                    &[],
                )
                .is_some()
        );
    }

    #[test]
    fn a_fill_pass_with_eight_winners_records_the_candidates_once() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        for i in 0..80 {
            tracker.add_pending(format!("b{i}"), build_job(peer, vec![]));
        }
        let policy = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let inst = gradient_pool::score::InstanceContext::default();
        let mut ranked = tracker.rank_jobs_of_kind(
            "w1",
            &ProjectAccess::AllProjects,
            None,
            None,
            &JobKind::Build,
            &*policy,
            &inst,
            &[],
            &[],
            8,
        );
        let assignments: Vec<Assignment> = (0..8)
            .map(|_| {
                tracker
                    .assign_next_passing_candidate(&mut ranked, None, None, &[], &*policy, &inst)
                    .expect("a build is ready")
            })
            .collect();
        let winners: Vec<&Assignment> = assignments.iter().collect();

        tracker.record_fill_pass_candidates(
            "w1",
            &JobKind::Build,
            &winners,
            &ranked.scored,
            &ranked.worker_context,
            &ranked.instance_context,
        );

        let decisions = tracker.recorded_decisions();
        assert_eq!(decisions.len(), 8);
        assert_eq!(
            decisions
                .iter()
                .filter(|d| !d.candidates.is_empty())
                .count(),
            1
        );
        assert_eq!(decisions[0].candidates.len(), CANDIDATES_PER_DECISION);
        assert!(decisions.iter().all(|d| d.winner.is_some()));
    }

    #[test]
    fn an_assignment_holds_the_refusals_of_the_wait() {
        let mut tracker = JobTracker::new();
        let PendingJob::Compute(mut job) = build_job(ProjectId::now_v7(), vec![]) else {
            unreachable!("a build job");
        };
        job.ready_at = gradient_types::now() - chrono::Duration::seconds(10);
        tracker.add_pending("vetoed".into(), PendingJob::Compute(job));
        let vetoing =
            gradient_pool::score::RulePolicy::new("test", vec![Box::new(PreferAndVeto)], false);
        let accepting = gradient_pool::score::RulePolicy::new("test", vec![], false);
        let mut take = |worker_id: &str, policy, others: &[HigherScoringWorker<'_>]| {
            tracker.take_best_of_kind(
                worker_id,
                &ProjectAccess::AllProjects,
                None,
                None,
                &JobKind::Build,
                policy,
                &InstanceContext::default(),
                &[],
                others,
            )
        };

        assert!(take("w1", &vetoing, &[]).is_none());
        assert!(take("w1", &vetoing, &[]).is_none());
        let record = take("w2", &accepting, &[])
            .expect("w2 takes the build")
            .assignment_record;

        let refusals = record.prior_refusals.expect("the refusal is recorded");
        assert_eq!(refusals.as_array().map(Vec::len), Some(1));
        assert_eq!(refusals[0]["last_worker_id"], "w1");
        assert_eq!(refusals[0]["refusing_worker_count"], 1);
        assert_eq!(refusals[0]["rule"], "PreferAndVeto");
    }

    #[test]
    fn an_assignment_names_the_worker_the_build_was_kept_for() {
        let mut tracker = JobTracker::new();
        let PendingJob::Compute(mut job) = build_job(ProjectId::now_v7(), vec![]) else {
            unreachable!("a build job");
        };
        job.ready_at = gradient_types::now() - chrono::Duration::seconds(10);
        tracker.add_pending("build:a".into(), PendingJob::Compute(job));
        let late = scoring_context_late_start_after_idle();

        let better = [higher_scoring_worker("w2", None, 1)];
        assert_eq!(take_build_after_idle(&mut tracker, &better, &late), None);
        let policy = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::ResourceAware);
        let refusals = tracker
            .take_best_of_kind(
                "w2",
                &ProjectAccess::AllProjects,
                None,
                None,
                &JobKind::Build,
                &*policy,
                &late,
                &[],
                &[],
            )
            .expect("w2 takes the build")
            .assignment_record
            .prior_refusals
            .expect("the refusal is recorded");

        assert_eq!(refusals[0]["kept_for_worker_id"], "w2");
        assert_eq!(refusals[0].get("rule"), None);
    }

    #[test]
    fn records_assign_decisions_including_rejected_candidates() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending("vetoed".into(), build_job(peer, vec![]));
        let p = gradient_pool::score::RulePolicy::new("test", vec![Box::new(PreferAndVeto)], false);
        let inst = gradient_pool::score::InstanceContext::default();

        assert!(
            tracker
                .take_best_of_kind(
                    "w1",
                    &ProjectAccess::AllProjects,
                    None,
                    None,
                    &JobKind::Build,
                    &p,
                    &inst,
                    &[],
                    &[],
                )
                .is_none()
        );
        let decisions = tracker.recent_decisions();
        assert_eq!(decisions.len(), 1);
        assert!(decisions[0].winner.is_none());
        assert_eq!(decisions[0].candidates.len(), 1);
        let candidate = &decisions[0].candidates[0];
        assert_eq!(candidate.job_id, "vetoed");
        assert!(!candidate.won);
        let detail = tracker.candidate_detail(candidate.id).expect("kept");
        let vetoes = detail.score_breakdown["vetoes"]
            .as_array()
            .expect("a vetoed candidate records its vetoes");
        assert!(vetoes.iter().any(|v| v == "PreferAndVeto"));

        tracker.add_pending("valid".into(), build_job(peer, vec![]));
        assert!(
            tracker
                .take_best_of_kind(
                    "w1",
                    &ProjectAccess::AllProjects,
                    None,
                    None,
                    &JobKind::Build,
                    &p,
                    &inst,
                    &[],
                    &[],
                )
                .is_some()
        );
        let decisions = tracker.recent_decisions();
        assert_eq!(decisions.len(), 2, "most recent first");
        assert_eq!(decisions[0].winner.as_deref(), Some("valid"));
    }

    #[test]
    fn candidates_carry_ephemeral_id_and_breakdown_for_detail_lookup() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending("vetoed".into(), build_job(peer, vec![]));
        let p = gradient_pool::score::RulePolicy::new("test", vec![Box::new(PreferAndVeto)], false);
        let inst = gradient_pool::score::InstanceContext::default();

        tracker.take_best_of_kind(
            "w1",
            &ProjectAccess::AllProjects,
            None,
            None,
            &JobKind::Build,
            &p,
            &inst,
            &[],
            &[],
        );

        let decisions = tracker.recent_decisions();
        let cand = &decisions[0].candidates[0];
        assert!(!cand.won);

        let detail = tracker
            .candidate_detail(cand.id)
            .expect("ephemeral id resolves to a candidate detail");
        assert!(
            detail.score_breakdown.get("rules").is_some(),
            "candidate must carry its per-rule breakdown for the detail page"
        );
        assert_eq!(detail.id, cand.id);
        assert_eq!(detail.worker_id, "w1");
        assert!(!detail.won);
        assert!(detail.worker_context.is_object());

        assert!(
            tracker
                .candidate_detail(DispatchedJobId::now_v7())
                .is_none()
        );
    }

    #[test]
    fn an_abort_keeps_a_pending_build_another_evaluation_still_wants() {
        let mut tracker = JobTracker::new();
        let job = build_job(ProjectId::now_v7(), vec![]);
        let driving = job.evaluation_id();
        tracker.add_pending("build:j1".into(), job);

        tracker.remove_waiting_jobs(&AbortedJobs {
            evaluation: driving,
            shared_builds: HashSet::new(),
        });

        assert!(tracker.contains_job("build:j1"));
    }

    #[test]
    fn worker_store_summary_records_missing_direct_input_count_and_nar_size_for_pending_build_and_without_summary_counts_all()
     {
        let hashes = [
            "0123456789abcdfghijklmnpqrsvwxyz",
            "zyxwvsrqpnmlkjihgfdcba9876543210",
            "abcdfghijklmnpqrsvwxyz0123456789",
        ];
        let inputs = hashes
            .iter()
            .zip([100, 200, 300])
            .map(|(hash, nar_size)| {
                StorePathNode::without_references(
                    decode_store_path_hash_into_two_u64_words(hash),
                    nar_size,
                )
            })
            .collect();
        let mut tracker = JobTracker::new();
        tracker.add_pending("j1".into(), build_job(ProjectId::now_v7(), inputs));
        let holds_two = WorkerStorePathBloomFilter::from_store_path_hash_parts(&hashes[..2]);
        let p = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let inst = gradient_pool::score::InstanceContext::default();

        let job = tracker.pending_job("j1").expect("pending");
        let without_summary = tracker.member_record(None, None, "j1", job, &*p, &inst);
        assert_eq!(without_summary.job_context["missing_count"], 3);
        assert_eq!(without_summary.job_context["missing_nar_size"], 600);

        let assignment = tracker.take_best_of_kind(
            "w1",
            &ProjectAccess::AllProjects,
            None,
            Some(&holds_two),
            &JobKind::Build,
            &*p,
            &inst,
            &[],
            &[],
        );
        assert_eq!(
            assignment.map(|a| a.job_id().to_owned()).as_deref(),
            Some("j1")
        );
        let candidate = &tracker.recent_decisions()[0].candidates[0];
        assert!(candidate.won);
        let detail = tracker.candidate_detail(candidate.id).expect("kept");
        assert_eq!(detail.job_context["missing_count"], 1);
        assert_eq!(detail.job_context["missing_nar_size"], 300);
    }

    #[test]
    fn decision_log_shows_the_winner_with_the_breakdown_and_job_context_of_its_assignment() {
        let mut tracker = JobTracker::new();
        for (index, ram_mb) in [900, 4_000, 16_000, 60_000, 200_000]
            .into_iter()
            .enumerate()
        {
            let mut job = build_predicted(ram_mb);
            if let PendingJob::Compute(build) = &mut job {
                build.estimate.build_time = gradient_pool::score::BuildEstimate::fixed(
                    None,
                    Some(30_000 * (index as u64 + 1)),
                    2,
                )
                .build_time;
                build.pname = Some(format!("package-{index}"));
            }
            tracker.add_pending(format!("j{index}"), job);
        }
        let worker = build_worker(64_000, 48_000, 0);
        let policy = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::ResourceAware);
        let instance = gradient_pool::score::InstanceContext::default();

        for _ in 0..3 {
            let assignment = tracker
                .take_best_of_kind(
                    "w1",
                    &ProjectAccess::AllProjects,
                    Some(&worker),
                    None,
                    &JobKind::Build,
                    &*policy,
                    &instance,
                    &[],
                    &[],
                )
                .expect("a build is assigned");
            let record = &assignment.assignment_record;
            let decision = &tracker.recent_decisions()[0];
            let winner = decision
                .candidates
                .iter()
                .find(|candidate| candidate.won)
                .expect("the decision names its winner");
            assert_eq!(winner.job_id, record.job_id);
            assert_eq!(decision.worker_context, record.worker_context);
            assert_eq!(decision.instance_context, record.instance_context);
            let detail = tracker
                .candidate_detail(winner.id)
                .expect("the winner can be looked up");
            assert_eq!(detail.score_breakdown, record.score_breakdown);
            assert_eq!(detail.job_context, record.job_context);
        }
    }

    #[test]
    fn worker_store_summary_sets_outputs_present_and_ram_need() {
        let output_hash = "0123456789abcdfghijklmnpqrsvwxyz";
        let mut tracker = JobTracker::new();
        for key in ["j1", "j2"] {
            let mut job = build_job(ProjectId::now_v7(), vec![]);
            if let PendingJob::Compute(build) = &mut job {
                build.output_path_bloom_filter_probe_words_after_store_path_mapping =
                    [decode_store_path_hash_into_two_u64_words(output_hash)].into();
            }
            tracker.add_pending(key.into(), job);
        }
        let holds_output = WorkerStorePathBloomFilter::from_store_path_hash_parts(&[output_hash]);
        let p = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let inst = gradient_pool::score::InstanceContext::default();
        let mut take = |worker: &str, local_store: Option<&WorkerStorePathBloomFilter>| {
            tracker
                .take_best_of_kind(
                    worker,
                    &ProjectAccess::AllProjects,
                    None,
                    local_store,
                    &JobKind::Build,
                    &*p,
                    &inst,
                    &[],
                    &[],
                )
                .expect("a build is assigned")
                .ram_need
        };

        assert_eq!(take("w2", None), RamNeed::Unmeasured);
        assert_eq!(take("w1", Some(&holds_output)), RamNeed::Negligible);
        let candidate = &tracker.recent_decisions()[0].candidates[0];
        let detail = tracker.candidate_detail(candidate.id).expect("kept");
        assert_eq!(detail.job_context["outputs_present"], true);
    }

    #[derive(Debug)]
    struct PreferAndVeto;

    impl gradient_pool::score::ScoreRule for PreferAndVeto {
        fn name(&self) -> &'static str {
            "PreferAndVeto"
        }
        fn score(
            &self,
            job: &JobContext<'_>,
            _: &WorkerContext<'_>,
            _: &gradient_pool::score::InstanceContext,
        ) -> f64 {
            if job.job.job_id == "vetoed" {
                10.0
            } else {
                1.0
            }
        }
        fn veto(
            &self,
            job: &JobContext<'_>,
            _: &WorkerContext<'_>,
            _: &gradient_pool::score::InstanceContext,
            _: &gradient_pool::score::CandidateEstimate,
        ) -> bool {
            job.job.job_id == "vetoed"
        }
        fn description(&self) -> &'static str {
            "test"
        }
    }

    #[derive(Debug)]
    struct TestJobScoringRuleRejectingVetoedIdsAndPreferringPreferredId;

    impl gradient_pool::score::ScoreRule
        for TestJobScoringRuleRejectingVetoedIdsAndPreferringPreferredId
    {
        fn name(&self) -> &'static str {
            "TestJobScoringRuleRejectingVetoedIdsAndPreferringPreferredId"
        }
        fn score(
            &self,
            job: &JobContext<'_>,
            _: &WorkerContext<'_>,
            _: &gradient_pool::score::InstanceContext,
        ) -> f64 {
            if job.job.job_id == "preferred" {
                10.0
            } else {
                1.0
            }
        }
        fn veto(
            &self,
            job: &JobContext<'_>,
            _: &WorkerContext<'_>,
            _: &gradient_pool::score::InstanceContext,
            _: &gradient_pool::score::CandidateEstimate,
        ) -> bool {
            job.job.job_id.starts_with("vetoed")
        }
        fn description(&self) -> &'static str {
            "test"
        }
    }

    fn make_pending_project_build_job_with_ready_at(
        peer: ProjectId,
        ready_at: chrono::NaiveDateTime,
    ) -> PendingJob {
        let mut job = build_job(peer, vec![]);
        if let PendingJob::Compute(build) = &mut job {
            build.ready_at = ready_at;
        }
        job
    }

    fn request_one_job_id_for_w1(tracker: &mut JobTracker) -> Option<String> {
        let p = gradient_pool::score::RulePolicy::new(
            "test",
            vec![Box::new(
                TestJobScoringRuleRejectingVetoedIdsAndPreferringPreferredId,
            )],
            false,
        );
        let inst = gradient_pool::score::InstanceContext::default();
        tracker
            .take_best_of_kind(
                "w1",
                &ProjectAccess::AllProjects,
                None,
                None,
                &JobKind::Build,
                &p,
                &inst,
                &[],
                &[],
            )
            .map(|a| a.job_id().to_owned())
    }

    #[test]
    fn build_beyond_first_512_eligible_builds_is_not_scored_until_prioritized() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        let first_ready = gradient_types::now() - chrono::Duration::hours(1);
        let ready_at = |index: usize| {
            first_ready + chrono::Duration::seconds(i64::try_from(index).expect("small index"))
        };
        for index in 0..=MAX_SCORED_JOBS_PER_REQUEST {
            let job = make_pending_project_build_job_with_ready_at(peer, ready_at(index));
            tracker.add_pending(format!("build:{index:04}"), job);
        }
        let preferred = make_pending_project_build_job_with_ready_at(
            peer,
            ready_at(MAX_SCORED_JOBS_PER_REQUEST + 1),
        );
        let preferred_build = preferred.derivation_build().expect("a build");
        tracker.add_pending("preferred".into(), preferred);

        assert_eq!(
            request_one_job_id_for_w1(&mut tracker).as_deref(),
            Some("build:0000")
        );
        assert_eq!(
            request_one_job_id_for_w1(&mut tracker).as_deref(),
            Some("build:0001")
        );

        tracker.prioritize(None, &HashSet::from([preferred_build]));
        assert_eq!(
            request_one_job_id_for_w1(&mut tracker).as_deref(),
            Some("preferred")
        );
    }

    #[test]
    fn vetoed_builds_do_not_use_512_scoring_slots_and_2048_visited_eligible_builds_stop_walk_with_no_job()
     {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        let first_ready = gradient_types::now() - chrono::Duration::hours(1);
        let ready_at = |seconds: i64| first_ready + chrono::Duration::seconds(seconds);
        for index in 1..MAX_PENDING_JOBS_VISITED_PER_WORKER_JOB_REQUEST {
            let seconds = i64::try_from(index).expect("small index");
            let job = make_pending_project_build_job_with_ready_at(peer, ready_at(seconds));
            tracker.add_pending(format!("vetoed:{index:04}"), job);
        }
        let valid = make_pending_project_build_job_with_ready_at(peer, ready_at(10_000));
        tracker.add_pending("valid".into(), valid);

        assert_eq!(
            request_one_job_id_for_w1(&mut tracker).as_deref(),
            Some("valid")
        );

        let head = make_pending_project_build_job_with_ready_at(peer, ready_at(0));
        tracker.add_pending("vetoed:0000".into(), head);
        let late = make_pending_project_build_job_with_ready_at(peer, ready_at(10_001));
        tracker.add_pending("late".into(), late);

        assert_eq!(request_one_job_id_for_w1(&mut tracker), None);
        assert!(tracker.pending_job("late").is_some());
    }

    fn make_pending_build_job_with_ready_at_and_chain_priority(
        peer: ProjectId,
        ready_at: chrono::NaiveDateTime,
        priority: f64,
    ) -> PendingJob {
        let mut job = make_pending_project_build_job_with_ready_at(peer, ready_at);
        if let PendingJob::Compute(build) = &mut job {
            build.chain.priority = priority;
        }
        job
    }

    fn visible_build_job_ids(tracker: &JobTracker) -> Vec<String> {
        tracker
            .visible_pending_jobs("w1", &JobKind::Build, &ProjectAccess::AllProjects, None)
            .map(|(id, _)| id.clone())
            .collect()
    }

    #[test]
    fn a_fresh_chain_step_behind_thousands_of_older_builds_is_visited_first() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        let older_build_ready_at = gradient_types::now() - chrono::Duration::hours(1);
        for index in 0..3000 {
            let job = make_pending_build_job_with_ready_at_and_chain_priority(
                peer,
                older_build_ready_at,
                0.0,
            );
            tracker.add_pending(format!("old:{index:04}"), job);
        }
        let ready_chain_step_build = make_pending_build_job_with_ready_at_and_chain_priority(
            peer,
            gradient_types::now(),
            1.0,
        );
        tracker.add_pending("chain-step".into(), ready_chain_step_build);

        let visited = visible_build_job_ids(&tracker);

        assert_eq!(visited[0], "chain-step");
        assert_eq!(
            visited.len(),
            MAX_PENDING_JOBS_VISITED_PER_WORKER_JOB_REQUEST
        );
        assert_eq!(visited.iter().collect::<HashSet<_>>().len(), visited.len());
    }

    #[test]
    fn a_registered_worker_visits_at_most_the_jobs_it_can_see() {
        let mut tracker = JobTracker::new();
        let (served, foreign) = (ProjectId::now_v7(), ProjectId::now_v7());
        let access = ProjectAccess::OnlyListedProjects(HashSet::from([served]));
        tracker.replace_connected_workers(vec![(
            "w1".into(),
            access,
            build_caps(&["x86_64-linux"], &[]),
        )]);
        assert_eq!(tracker.pending_jobs_visited_limit("w1", &JobKind::Build), 0);
        for project in [foreign, served, foreign] {
            tracker.add_pending(
                format!("build:{}", DerivationBuildId::now_v7()),
                make_pending_project_build_job_with_ready_at(project, gradient_types::now()),
            );
        }

        assert_eq!(tracker.pending_jobs_visited_limit("w1", &JobKind::Build), 1);
        assert_eq!(
            tracker.pending_jobs_visited_limit("w2", &JobKind::Build),
            MAX_PENDING_JOBS_VISITED_PER_WORKER_JOB_REQUEST
        );
    }

    #[test]
    fn the_chain_prefix_holds_sixty_four_builds() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        let now = gradient_types::now();
        for index in 0..100 {
            let priority = f64::from(index + 1) / 100.0;
            let job = make_pending_build_job_with_ready_at_and_chain_priority(peer, now, priority);
            tracker.add_pending(format!("chain:{index:03}"), job);
        }
        for index in 0..10 {
            let ready_at = now - chrono::Duration::hours(1) + chrono::Duration::seconds(index);
            let job = make_pending_build_job_with_ready_at_and_chain_priority(peer, ready_at, 0.0);
            tracker.add_pending(format!("leaf:{index}"), job);
        }

        let visited = visible_build_job_ids(&tracker);

        let expected_top_priority_job_ids: Vec<String> =
            (36..100).rev().map(|i| format!("chain:{i:03}")).collect();
        assert_eq!(
            visited[..CHAIN_PRIORITY_BUILDS_PER_REQUEST],
            expected_top_priority_job_ids
        );
        assert_eq!(visited[CHAIN_PRIORITY_BUILDS_PER_REQUEST], "leaf:0");
    }

    #[test]
    fn re_ranked_builds_move_in_the_chain_order() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        let now = gradient_types::now();
        tracker.add_pending(
            "chain".into(),
            make_pending_build_job_with_ready_at_and_chain_priority(peer, now, 0.5),
        );
        for index in 0..3 {
            let job = make_pending_build_job_with_ready_at_and_chain_priority(peer, now, 0.0);
            tracker.add_pending(format!("leaf:{index}"), job);
        }
        let Some(PendingJob::Compute(leaf_job)) = tracker.pending_job("leaf:2") else {
            unreachable!()
        };
        let leaf_derivation_id = leaf_job.derivation;

        tracker.rerank_pending_builds(|b| {
            if b.derivation == leaf_derivation_id {
                b.chain.priority = 1.0;
            }
        });

        assert_eq!(visible_build_job_ids(&tracker)[0], "leaf:2");
    }

    #[test]
    fn waiting_build_keeps_ram_reservation_and_vetoes_second_rule() {
        let mut tracker = JobTracker::new();
        let policy = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::ResourceAware);
        let inst = gradient_pool::score::InstanceContext::default();
        let ready_at = gradient_types::now() - chrono::Duration::hours(1);
        for (key, peak_ram_mb) in [("heavy", 40_000), ("light", 5_000)] {
            let mut job = build_predicted(peak_ram_mb);
            if let PendingJob::Compute(build) = &mut job {
                build.ready_at = ready_at;
            }
            tracker.add_pending(key.into(), job);
        }
        let mut caps = build_worker(64_000, 64_000, 45_000);
        caps.running_build_phases = vec![gradient_pool::estimate::BuildResourceTimeline {
            job_key: "running".into(),
            elapsed_ms: 1_000,
            remaining_ms: Some(600_000),
            usage_phases: vec![gradient_wire::types::ResourceUsageSegment {
                duration_ms: 601_000,
                avg_millicores: 1_000,
                peak_ram_mb: 45_000,
            }],
            flat_cpu_millicores: 1_000,
            flat_ram_mb: 45_000,
            observed_peak_ram_mb: 45_000,
            observed_current_ram_mb: Some(45_000),
            observed_cpu_millicores: Some(1_000),
        }];
        if let Some(metrics) = &mut caps.metrics {
            metrics.cpu_count = 64;
            metrics.assigned_build_job_count = 1;
        }

        for _ in 0..2 {
            let _ = tracker.take_best_of_kind(
                "w1",
                &ProjectAccess::AllProjects,
                Some(&caps),
                None,
                &JobKind::Build,
                &*policy,
                &inst,
                &[],
                &[],
            );

            assert_eq!(
                tracker
                    .waiting_builds
                    .get("w1")
                    .map(|waiting| waiting.job_id.as_str()),
                Some("heavy")
            );
        }
    }

    fn build_predicted_ready_for_hour(ram_mb: u64, build_secs: Option<u64>) -> PendingJob {
        let mut job = build_predicted(ram_mb);
        if let PendingJob::Compute(build) = &mut job {
            build.ready_at = gradient_types::now() - chrono::Duration::hours(1);
            build.estimate = gradient_pool::score::BuildEstimate::fixed(
                Some(ram_mb),
                build_secs.map(|secs| secs * 1_000),
                1,
            );
        }
        job
    }

    fn with_cores(mut job: PendingJob, avg_cores: f64) -> PendingJob {
        if let PendingJob::Compute(build) = &mut job {
            build.estimate.avg_cores = Some(avg_cores);
        }
        job
    }

    struct SimulatedBuild {
        job_id: String,
        ram_mb: u64,
        seconds_until_end: Option<f64>,
        end_after_secs: f64,
        cpu_millicores: u32,
        started_after_ram_report: bool,
    }

    struct SimulatedWorker {
        tracker: JobTracker,
        cpu_cores: u32,
        ram_total_mb: u64,
        run_time_factor: f64,
        actual_run_time: fn(&str) -> Option<f64>,
        non_job_ram_mb: u64,
        ram_report_interval_secs: f64,
        last_free_mb: Option<u64>,
        running: Vec<SimulatedBuild>,
        running_build_phases: Vec<gradient_pool::estimate::BuildResourceTimeline>,
        elapsed_secs: f64,
        other_uploads_at: fn(f64) -> bool,
        worker_context: serde_json::Value,
    }

    struct SimulatedRun {
        large_started_after: u32,
        small_builds: usize,
        longest_start_gap_seconds: u32,
    }

    impl SimulatedRun {
        fn assert_large_start_and_gap_limit(
            &self,
            name: &str,
            large_start_second_range: std::ops::RangeInclusive<u32>,
            max_start_gap_seconds: u32,
        ) {
            println!(
                "{name}: longest time without a start {} s, large build after {} s, {} small builds",
                self.longest_start_gap_seconds, self.large_started_after, self.small_builds
            );
            assert!(
                large_start_second_range.contains(&self.large_started_after),
                "{name}: large build after {} s",
                self.large_started_after
            );
            assert!(
                self.longest_start_gap_seconds <= max_start_gap_seconds,
                "{name}: {} s without a start",
                self.longest_start_gap_seconds
            );
        }
    }

    impl SimulatedWorker {
        fn new(ram_total_mb: u64, running: &[(u64, Option<f64>, f64)]) -> Self {
            Self {
                tracker: JobTracker::new(),
                cpu_cores: 0,
                ram_total_mb,
                run_time_factor: 1.0,
                actual_run_time: |_| None,
                non_job_ram_mb: 0,
                ram_report_interval_secs: 0.0,
                last_free_mb: None,
                running_build_phases: Vec::new(),
                elapsed_secs: 0.0,
                other_uploads_at: |_| false,
                worker_context: serde_json::Value::Null,
                running: running
                    .iter()
                    .enumerate()
                    .map(
                        |(index, (ram_mb, seconds_until_end, end_after_secs))| SimulatedBuild {
                            job_id: format!("running:{index}"),
                            ram_mb: *ram_mb,
                            seconds_until_end: *seconds_until_end,
                            end_after_secs: *end_after_secs,
                            cpu_millicores: 0,
                            started_after_ram_report: false,
                        },
                    )
                    .collect(),
            }
        }

        fn free_ram_mb(&self) -> u64 {
            let used_mb: u64 = self.running.iter().map(|build| build.ram_mb).sum();
            self.ram_total_mb
                .checked_sub(used_mb + self.non_job_ram_mb)
                .expect("the simulated worker ran out of RAM")
        }

        fn worker_caps_from_running(&self) -> WorkerCaps {
            let now = Instant::now();
            let reserved_mb = self.running.iter().map(|build| build.ram_mb).sum();
            let mut caps = build_worker(
                self.ram_total_mb,
                self.last_free_mb.unwrap_or_else(|| self.free_ram_mb()),
                reserved_mb,
            );
            if let Some(metrics) = caps
                .metrics
                .as_mut()
                .filter(|_| self.last_free_mb.is_some())
            {
                metrics.ram_reserved_unused_mb = Some(
                    self.running
                        .iter()
                        .filter(|build| build.started_after_ram_report)
                        .map(|build| build.ram_mb)
                        .sum(),
                );
            }
            if let Some(metrics) = caps.metrics.as_mut().filter(|_| self.cpu_cores > 0) {
                metrics.cpu_count = self.cpu_cores;
                metrics.running_build_millicores = self.used_millicores();
                metrics.assigned_build_job_count = u32::try_from(self.running.len()).unwrap();
            }
            WorkerCaps {
                running_build_phases: self.running_build_phases.clone(),
                job_end_resources: self
                    .running
                    .iter()
                    .map(|build| gradient_pool::ExpectedJobRelease {
                        job_id: build.job_id.clone(),
                        ram_mb: build.ram_mb,
                        cpu_millicores: build.cpu_millicores,
                        expected_end: build.seconds_until_end.map(|secs| {
                            if secs < 0.0 {
                                now - Duration::from_secs_f64(-secs)
                            } else {
                                now + Duration::from_secs_f64(secs)
                            }
                        }),
                    })
                    .collect(),
                ..caps
            }
        }

        fn used_millicores(&self) -> u32 {
            self.running.iter().map(|build| build.cpu_millicores).sum()
        }

        fn start_available_builds(&mut self) -> Vec<String> {
            let policy =
                gradient_pool::score::policy_for(gradient_types::ScoringPolicy::ResourceAware);
            let mut instance = gradient_pool::score::InstanceContext::default();
            if (self.other_uploads_at)(self.elapsed_secs) {
                instance.storage_upload_rate_mbps = Some(8.0);
                instance.compression_ratio = Some(1.0);
                instance.upload_concurrency = std::num::NonZeroUsize::new(8);
                let mut uploads = vec![
                    gradient_pool::score::context::ExpectedUpload {
                        starts_in_secs: 900.0,
                        stored_in_secs: 900.0,
                        compressed_bytes: 1_000_000_000,
                        is_chain_step: false,
                        prioritized: false,
                    };
                    8
                ];
                instance.compute_upload_end_times(&mut uploads);
                instance.storage_backlog.expected_uploads = uploads;
            }
            let caps = self.worker_caps_from_running();
            let mut ranked = self.tracker.rank_jobs_of_kind(
                "w1",
                &ProjectAccess::AllProjects,
                Some(&caps),
                None,
                &JobKind::Build,
                &*policy,
                &instance,
                &[],
                &[],
                MAX_SCORED_JOBS_PER_REQUEST,
            );
            self.worker_context = ranked.worker_context.clone();
            let mut started = Vec::new();
            while let Some(assignment) = {
                let caps = self.worker_caps_from_running();
                self.tracker.assign_next_passing_candidate(
                    &mut ranked,
                    Some(&caps),
                    None,
                    &[],
                    &*policy,
                    &instance,
                )
            } {
                let seconds_until_end = assignment.assignment_record.slot_busy_seconds;
                self.running.push(SimulatedBuild {
                    job_id: assignment.job_id().to_owned(),
                    ram_mb: assignment
                        .ram_need
                        .reserved_mb(instance.unmeasured_build_ram_mb()),
                    seconds_until_end,
                    end_after_secs: (self.actual_run_time)(assignment.job_id())
                        .unwrap_or(seconds_until_end.unwrap_or(60.0) * self.run_time_factor),
                    cpu_millicores: assignment
                        .pending
                        .expected_millicores(&instance, self.cpu_cores),
                    started_after_ram_report: true,
                });
                started.push(assignment.job_id().to_owned());
                self.free_ram_mb();
                assert!(self.cpu_cores == 0 || self.used_millicores() <= self.cpu_cores * 1_000);
            }
            started.sort();
            started
        }

        fn advance_simulated_time(&mut self, secs: f64) {
            self.elapsed_secs += secs;
            for build in &mut self.running {
                build.seconds_until_end = build.seconds_until_end.map(|left| left - secs);
                build.end_after_secs -= secs;
            }
            let reports_ram = self.ram_report_interval_secs > 0.0
                && self.elapsed_secs % self.ram_report_interval_secs < secs;
            if reports_ram {
                self.last_free_mb = Some(self.free_ram_mb());
                for build in &mut self.running {
                    build.started_after_ram_report = false;
                }
            }
            self.running.retain(|build| build.end_after_secs > 0.0);
            self.tracker.rerank_pending_builds(|build| {
                build.ready_at -= Duration::from_secs_f64(secs);
            });
            for waiting in self.tracker.waiting_builds.values_mut() {
                let elapsed = Duration::from_secs_f64(secs);
                waiting.short_builds_deadline -= elapsed;
                waiting.unblocked_check_time = waiting.unblocked_check_time.map(|at| at - elapsed);
            }
        }

        fn run_small_builds_until_large(
            &mut self,
            limit_secs: u32,
            small_build_cores: Option<f64>,
        ) -> SimulatedRun {
            self.run_small_builds_each_step(limit_secs, 10, |_| match small_build_cores {
                Some(cores) => with_cores(build_predicted_ready_for_hour(500, Some(60)), cores),
                None => build_predicted_ready_for_hour(5_000, Some(60)),
            })
        }

        fn run_small_builds_each_step(
            &mut self,
            limit_secs: u32,
            step_secs: u32,
            small_build_at: impl Fn(u32) -> PendingJob,
        ) -> SimulatedRun {
            let mut small_builds = 0;
            let (mut last_start, mut longest_start_gap_seconds) = (0, 0);
            for large_started_after in (0..=limit_secs).step_by(step_secs as usize) {
                self.tracker.add_pending(
                    format!("small:{large_started_after:05}"),
                    small_build_at(large_started_after),
                );
                let started = self.start_available_builds();
                longest_start_gap_seconds =
                    longest_start_gap_seconds.max(large_started_after - last_start);
                if !started.is_empty() {
                    last_start = large_started_after;
                }
                if started.iter().any(|id| id == "large") {
                    return SimulatedRun {
                        large_started_after,
                        small_builds,
                        longest_start_gap_seconds,
                    };
                }
                small_builds += started.len();
                self.advance_simulated_time(f64::from(step_secs));
            }
            panic!(
                "the large build did not start within {limit_secs} s, longest time without a start: {longest_start_gap_seconds} s"
            );
        }
    }

    #[test]
    fn ten_small_builds_start_while_large_build_waits_for_ram() {
        let mut worker = SimulatedWorker::new(
            515_787,
            &[(130_930, Some(1_500.0), 1_500.0), (264_857, None, 9_000.0)],
        );
        worker.tracker.add_pending(
            "large".into(),
            build_predicted_ready_for_hour(130_930, Some(1_500)),
        );
        let small: Vec<String> = (0..10).map(|index| format!("small:{index}")).collect();
        for id in &small {
            worker
                .tracker
                .add_pending(id.clone(), build_predicted_ready_for_hour(725, Some(60)));
        }

        assert_eq!(worker.start_available_builds(), small);
        assert_eq!(worker.tracker.waiting_builds["w1"].job_id, "large");

        worker.advance_simulated_time(1_500.0);
        assert_eq!(worker.start_available_builds(), ["large"]);
    }

    #[test]
    fn small_build_skipped_when_overlapping_waiting_large_build() {
        let mut worker = SimulatedWorker::new(
            100_000,
            &[(40_000, Some(600.0), 600.0), (30_000, None, 9_000.0)],
        );
        worker.tracker.add_pending(
            "large".into(),
            build_predicted_ready_for_hour(60_000, Some(900)),
        );
        worker.tracker.add_pending(
            "too-long".into(),
            build_predicted_ready_for_hour(15_000, Some(700)),
        );
        worker.tracker.add_pending(
            "in-time".into(),
            build_predicted_ready_for_hour(15_000, Some(300)),
        );
        worker.tracker.add_pending(
            "in-time-too".into(),
            build_predicted_ready_for_hour(15_000, Some(300)),
        );

        assert_eq!(worker.start_available_builds(), ["in-time", "in-time-too"]);

        worker.advance_simulated_time(600.0);
        assert_eq!(worker.start_available_builds(), ["large"]);
    }

    #[test]
    fn small_build_held_when_reserving_ram_for_large_build() {
        let mut worker = SimulatedWorker::new(64_000, &[(45_000, Some(600.0), 600.0)]);
        worker.tracker.add_pending(
            "large".into(),
            build_predicted_ready_for_hour(60_000, Some(900)),
        );
        worker.tracker.add_pending(
            "too-long".into(),
            build_predicted_ready_for_hour(5_000, Some(3_600)),
        );

        assert!(worker.start_available_builds().is_empty());
        assert_eq!(worker.tracker.waiting_builds["w1"].job_id, "large");
    }

    #[test]
    fn large_build_starts_despite_small_build_arrivals_within_memory_limit() {
        let mut worker = SimulatedWorker::new(
            64_000,
            &[(25_000, Some(300.0), 300.0), (25_000, Some(600.0), 600.0)],
        );
        worker.tracker.add_pending(
            "large".into(),
            build_predicted_ready_for_hour(40_000, Some(900)),
        );

        let SimulatedRun {
            large_started_after,
            small_builds,
            ..
        } = worker.run_small_builds_until_large(1_000, None);

        assert_eq!(large_started_after, 600);
        assert!(small_builds > 20, "{small_builds}");
    }

    #[test]
    fn steady_arrival_with_long_builds() {
        let mut worker = SimulatedWorker::new(
            64_000,
            &[(25_000, Some(300.0), 400.0), (25_000, Some(600.0), 700.0)],
        );
        worker.run_time_factor = 5.0;
        worker.tracker.add_pending(
            "large".into(),
            build_predicted_ready_for_hour(40_000, Some(900)),
        );

        let SimulatedRun {
            large_started_after,
            small_builds,
            ..
        } = worker.run_small_builds_until_large(5_000, None);

        assert!(large_started_after <= 1_440, "{large_started_after}");
        assert!(small_builds > 2, "{small_builds}");
    }

    #[test]
    fn unknown_end_build_spare_ram_or_wait() {
        let mut worker = SimulatedWorker::new(100_000, &[(70_000, None, 2_000.0)]);
        worker.tracker.add_pending(
            "large".into(),
            build_predicted_ready_for_hour(90_000, Some(900)),
        );
        worker.tracker.add_pending(
            "beside-large".into(),
            build_predicted_ready_for_hour(9_000, Some(5_000)),
        );
        worker.tracker.add_pending(
            "short".into(),
            build_predicted_ready_for_hour(15_000, Some(1)),
        );

        assert_eq!(worker.start_available_builds(), ["short"]);

        worker.advance_simulated_time(60.0);
        assert_eq!(worker.start_available_builds(), ["beside-large"]);

        worker.advance_simulated_time(2_000.0);
        assert_eq!(worker.start_available_builds(), ["large"]);
    }

    #[test]
    fn build_without_prediction_does_not_end_before_waiting_build_starts() {
        let mut worker = SimulatedWorker::new(64_000, &[(45_000, Some(600.0), 600.0)]);
        worker.tracker.add_pending(
            "large".into(),
            build_predicted_ready_for_hour(60_000, Some(900)),
        );
        worker.tracker.add_pending(
            "predicted".into(),
            build_predicted_ready_for_hour(5_000, Some(60)),
        );
        worker.tracker.add_pending(
            "without-prediction".into(),
            build_predicted_ready_for_hour(5_000, None),
        );

        assert_eq!(worker.start_available_builds(), ["predicted"]);
    }

    #[test]
    fn large_build_starts_when_running_build_ends() {
        let mut worker = SimulatedWorker::new(
            100_000,
            &[(50_000, Some(10.0), 14_400.0), (30_000, Some(600.0), 600.0)],
        );
        worker.tracker.add_pending(
            "large".into(),
            build_predicted_ready_for_hour(45_000, Some(900)),
        );

        let SimulatedRun {
            large_started_after,
            small_builds,
            ..
        } = worker.run_small_builds_until_large(15_000, None);

        assert_eq!(large_started_after, 600);
        assert!(small_builds > 15, "{small_builds}");
    }

    fn worker_with_large_build_waiting_for_cores(
        seconds_until_end: Option<f64>,
    ) -> SimulatedWorker {
        let mut worker = SimulatedWorker::new(
            64_000,
            &[
                (45_000, Some(600.0), 600.0),
                (1_000, seconds_until_end, 14_400.0),
            ],
        );
        worker.cpu_cores = 8;
        worker.running[1].cpu_millicores = 1_000;
        worker.tracker.add_pending(
            "large".into(),
            with_cores(build_predicted_ready_for_hour(50_000, Some(900)), 8.0),
        );
        worker
    }

    #[test]
    fn large_build_waits_for_cores_small_build_starts_in_free_ram() {
        for seconds_until_end in [None, Some(590.0)] {
            let mut worker = worker_with_large_build_waiting_for_cores(seconds_until_end);
            assert!(worker.start_available_builds().is_empty());
            worker.advance_simulated_time(600.0);
            worker.tracker.add_pending(
                "small".into(),
                build_predicted_ready_for_hour(500, Some(60)),
            );

            assert_eq!(worker.start_available_builds(), ["small"]);
            assert_eq!(worker.tracker.waiting_builds["w1"].job_id, "large");
            assert_eq!(
                worker.worker_context["waiting_build_reserved_millicores"],
                7_000
            );
        }
    }

    fn worker_with_128_cores(running_cores: u32, large_build_cores: f64) -> SimulatedWorker {
        let mut worker = SimulatedWorker::new(
            256_000,
            &[(180_000, Some(600.0), 600.0), (4_000, None, 14_400.0)],
        );
        worker.cpu_cores = 128;
        worker.running[1].cpu_millicores = running_cores * 1_000;
        worker.tracker.add_pending(
            "large".into(),
            with_cores(
                build_predicted_ready_for_hour(200_000, Some(900)),
                large_build_cores,
            ),
        );
        worker
    }

    #[test]
    fn large_build_starts_after_long_job() {
        for (name, mut worker) in [
            ("8 cores", worker_with_large_build_waiting_for_cores(None)),
            (
                "8 cores, passed end",
                worker_with_large_build_waiting_for_cores(Some(590.0)),
            ),
            (
                "8 cores, known end",
                worker_with_large_build_waiting_for_cores(Some(14_400.0)),
            ),
            ("29 + 100 of 128 cores", worker_with_128_cores(29, 100.0)),
            ("40 + 100 of 128 cores", worker_with_128_cores(40, 100.0)),
            ("113 + 16 of 128 cores", worker_with_128_cores(113, 16.0)),
        ] {
            let run = worker.run_small_builds_until_large(20_000, Some(1.0));

            run.assert_large_start_and_gap_limit(name, 14_400..=14_460, 70);
        }
    }

    #[test]
    fn long_build_starts_only_on_cores_spare_for_waiting_build() {
        for elapsed_secs in [0.0, 600.0, 1_300.0, 7_200.0] {
            let mut worker = worker_with_128_cores(40, 100.0);
            assert!(worker.start_available_builds().is_empty());
            worker.advance_simulated_time(elapsed_secs);
            for (job_id, cores) in [("fits-beside", 28.0), ("too-wide", 29.0)] {
                worker.tracker.add_pending(
                    job_id.into(),
                    with_cores(build_predicted_ready_for_hour(500, Some(36_000)), cores),
                );
            }

            assert_eq!(worker.start_available_builds(), ["fits-beside"]);
        }
    }

    #[test]
    fn large_build_waits_for_many_core_phase_while_small_build_starts() {
        let mut worker = worker_with_large_build_waiting_for_cores(None);
        worker.tracker.remove_pending_job("large");
        worker.tracker.add_pending(
            "large".into(),
            with_cores(build_predicted_ready_for_hour(50_000, Some(900)), 6.0),
        );
        worker.running_build_phases = vec![gradient_pool::estimate::BuildResourceTimeline {
            job_key: "running:1".into(),
            elapsed_ms: 0,
            remaining_ms: Some(14_400_000),
            usage_phases: [(300_000, 1_000), (14_100_000, 5_000)]
                .map(
                    |(duration_ms, avg_millicores)| gradient_wire::types::ResourceUsageSegment {
                        duration_ms,
                        avg_millicores,
                        peak_ram_mb: 1_000,
                    },
                )
                .into(),
            flat_cpu_millicores: 1_000,
            flat_ram_mb: 1_000,
            observed_peak_ram_mb: 1_000,
            observed_current_ram_mb: None,
            observed_cpu_millicores: None,
        }];
        assert!(worker.start_available_builds().is_empty());

        for step in 0..3 {
            worker.advance_simulated_time(700.0);
            let small = format!("small:{step}");
            worker.tracker.add_pending(
                small.clone(),
                with_cores(build_predicted_ready_for_hour(500, Some(60)), 1.0),
            );

            assert_eq!(worker.start_available_builds(), [small]);
            assert_eq!(worker.tracker.waiting_builds["w1"].job_id, "large");
        }
    }

    #[test]
    fn large_build_starts_with_free_ram_although_other_uploads_are_due() {
        for (name, other_uploads_at) in [
            (
                "uploads every second round",
                (|secs| secs % 20.0 >= 10.0) as fn(f64) -> bool,
            ),
            ("uploads for hours", |_| true),
        ] {
            let mut worker = SimulatedWorker::new(64_000, &[(45_000, Some(600.0), 600.0)]);
            worker.other_uploads_at = other_uploads_at;
            worker.tracker.add_pending(
                "large".into(),
                build_predicted_ready_for_hour(55_000, Some(900)),
            );

            let run = worker.run_small_builds_until_large(20_000, None);

            run.assert_large_start_and_gap_limit(name, 600..=660, 70);
        }
    }

    #[test]
    fn a_build_keeps_its_reserved_ram_while_too_many_uploads_are_due() {
        let mut worker = SimulatedWorker::new(64_000, &[(45_000, Some(600.0), 600.0)]);
        worker.other_uploads_at = |secs| secs >= 10.0;
        let mut large = build_predicted_ready_for_hour(55_000, Some(900));
        if let PendingJob::Compute(build) = &mut large {
            build.ready_at = gradient_types::now() - chrono::Duration::minutes(2);
        }
        worker.tracker.add_pending("large".into(), large);

        let run = worker.run_small_builds_until_large(20_000, None);

        run.assert_large_start_and_gap_limit("uploads after the reservation", 600..=660, 70);
    }

    #[test]
    fn large_build_on_an_empty_worker_starts_once_its_wait_outweighs_other_uploads() {
        let ready_now = |ram_mb, build_secs| {
            let mut job = build_predicted_ready_for_hour(ram_mb, Some(build_secs));
            if let PendingJob::Compute(build) = &mut job {
                build.ready_at = gradient_types::now();
            }
            with_cores(job, 7.0)
        };
        for (other_uploads_at, expected_start) in [
            ((|_| false) as fn(f64) -> bool, 510..=510),
            (|_| true, 3_060..=3_060),
        ] {
            let mut worker = SimulatedWorker::new(64_000, &[]);
            worker.cpu_cores = 8;
            worker.other_uploads_at = other_uploads_at;
            worker
                .tracker
                .add_pending("large".into(), ready_now(55_000, 900));

            let run = worker.run_small_builds_each_step(20_000, 510, |_| ready_now(5_000, 500));

            run.assert_large_start_and_gap_limit("empty worker", expected_start, 510);
        }
    }

    #[test]
    fn large_build_starts_after_long_job_with_late_memory_reports_and_small_builds() {
        for ram_report_interval_secs in [0.0, 10.0] {
            let mut worker = SimulatedWorker::new(
                256_000,
                &[(130_000, None, 3_000.0), (4_000, None, 40_000.0)],
            );
            worker.cpu_cores = 64;
            worker.running[1].cpu_millicores = 1_000;
            worker.non_job_ram_mb = 4_000;
            worker.ram_report_interval_secs = ram_report_interval_secs;
            worker.tracker.add_pending(
                "large".into(),
                with_cores(build_predicted_ready_for_hour(240_000, Some(900)), 16.0),
            );

            let run = worker.run_small_builds_each_step(20_000, 5, |secs| {
                let build_secs = 45 + u64::from(secs * 7 % 31);
                with_cores(build_predicted_ready_for_hour(5_000, Some(build_secs)), 1.0)
            });

            run.assert_large_start_and_gap_limit(
                &format!("reports every {ram_report_interval_secs} s"),
                3_000..=3_700,
                100,
            );
        }
    }

    #[test]
    fn large_build_starts_after_long_job_with_late_reports() {
        for run_time_factor in [1.3, 1.5, 2.0] {
            let mut worker = SimulatedWorker::new(
                256_000,
                &[(130_000, None, 3_000.0), (4_000, None, 40_000.0)],
            );
            worker.cpu_cores = 16;
            worker.running[1].cpu_millicores = 1_000;
            worker.non_job_ram_mb = 4_000;
            worker.ram_report_interval_secs = 10.0;
            worker.run_time_factor = run_time_factor;
            worker.tracker.add_pending(
                "large".into(),
                with_cores(build_predicted_ready_for_hour(246_000, Some(900)), 15.0),
            );

            let run = worker.run_small_builds_each_step(20_000, 5, |_| {
                with_cores(build_predicted_ready_for_hour(5_000, Some(500)), 15.0)
            });

            run.assert_large_start_and_gap_limit(
                &format!("all cores taken, {run_time_factor} times the estimate"),
                3_000..=3_600,
                1_020,
            );
        }
    }

    fn worker_with_waiting_large_build_and_slow_small_builds(
        cpu_cores: u32,
        actual_run_time: fn(&str) -> Option<f64>,
    ) -> SimulatedWorker {
        let mut worker = SimulatedWorker::new(256_000, &[(180_000, Some(600.0), 600.0)]);
        worker.cpu_cores = cpu_cores;
        worker.actual_run_time = actual_run_time;
        worker.tracker.add_pending(
            "large".into(),
            with_cores(
                build_predicted_ready_for_hour(200_000, Some(900)),
                f64::from(cpu_cores),
            ),
        );
        worker
    }

    #[test]
    fn short_builds_start_while_one_overruns_then_large_build_starts() {
        for cpu_cores in [8, 128] {
            let mut worker =
                worker_with_waiting_large_build_and_slow_small_builds(cpu_cores, |job_id| {
                    (job_id == "small:00010").then_some(14_400.0)
                });

            let run = worker.run_small_builds_until_large(40_000, Some(1.0));

            run.assert_large_start_and_gap_limit(
                &format!("{cpu_cores} cores"),
                14_410..=15_100,
                680,
            );
        }
    }

    #[test]
    fn large_build_starts_despite_short_builds_overrunning_estimate() {
        for (name, actual_run_time, large_start_second_range, max_start_gap_seconds) in [
            (
                "every build runs 10 times as long",
                (|_| Some(600.0)) as fn(&str) -> Option<f64>,
                600..=3_000,
                680,
            ),
            (
                "one of 100 builds runs for 4 hours",
                |job_id| job_id.ends_with("000").then_some(14_400.0),
                14_400..=50_000,
                14_400,
            ),
        ] {
            let mut worker =
                worker_with_waiting_large_build_and_slow_small_builds(8, actual_run_time);

            let run = worker.run_small_builds_until_large(100_000, Some(1.0));

            run.assert_large_start_and_gap_limit(
                name,
                large_start_second_range,
                max_start_gap_seconds,
            );
        }
    }

    #[test]
    fn waiting_large_build_keeps_short_build_deadline() {
        let mut worker = SimulatedWorker::new(
            100_000,
            &[
                (40_000, Some(400.0), 400.0),
                (10_000, Some(200.0), 200.0),
                (8_000, Some(3_000.0), 3_000.0),
            ],
        );
        worker.tracker.add_pending(
            "large".into(),
            build_predicted_ready_for_hour(85_000, Some(900)),
        );
        worker.start_available_builds();
        let short_job_id = worker.running[0].job_id.clone();
        let waiting = worker.tracker.waiting_builds.values_mut().next().unwrap();
        waiting.short_job_ids.insert(short_job_id);
        worker.advance_simulated_time(100.0);
        let deadline_of = |worker: &SimulatedWorker| {
            let waiting = worker.tracker.waiting_builds.values().next().unwrap();
            waiting.short_builds_deadline
        };
        let deadline = deadline_of(&worker);

        worker.start_available_builds();

        assert_eq!(deadline_of(&worker), deadline);
    }

    #[test]
    fn small_builds_start_while_large_build_waits_for_memory() {
        let mut worker = SimulatedWorker::new(
            64_000,
            &[(45_000, Some(600.0), 600.0), (1_000, None, 14_400.0)],
        );
        worker.non_job_ram_mb = 6_000;
        worker.ram_report_interval_secs = 10.0;
        worker.tracker.add_pending(
            "large".into(),
            build_predicted_ready_for_hour(58_000, Some(900)),
        );

        let run = worker.run_small_builds_until_large(30_000, None);

        run.assert_large_start_and_gap_limit("6 GB used by other programs", 14_400..=15_100, 180);
    }

    #[test]
    fn small_builds_start_until_time_limit_then_large_starts_after_job_ends() {
        for seconds_until_end in [None, Some(10.0)] {
            let mut worker = SimulatedWorker::new(
                100_000,
                &[
                    (50_000, seconds_until_end, 14_400.0),
                    (30_000, seconds_until_end, 3_000.0),
                ],
            );
            worker.tracker.add_pending(
                "large".into(),
                build_predicted_ready_for_hour(45_000, Some(900)),
            );

            let run = worker.run_small_builds_until_large(15_000, None);

            run.assert_large_start_and_gap_limit("end unknown or passed", 3_000..=3_060, 70);
        }
    }

    #[test]
    fn small_builds_start_in_ram_left_by_first_ended_job_after_time_limit() {
        for (running_ram_mb, large_ram_mb, started) in [
            (vec![70_000], 45_000, vec!["late"]),
            (vec![40_000, 30_000], 60_000, vec![]),
        ] {
            let running: Vec<_> = running_ram_mb
                .iter()
                .map(|ram_mb| (*ram_mb, None, 9_000.0))
                .collect();
            let mut worker = SimulatedWorker::new(100_000, &running);
            worker.tracker.add_pending(
                "large".into(),
                build_predicted_ready_for_hour(large_ram_mb, Some(900)),
            );
            assert!(worker.start_available_builds().is_empty());
            worker.advance_simulated_time(601.0);
            worker
                .tracker
                .add_pending("late".into(), build_predicted_ready_for_hour(5_000, None));

            assert_eq!(worker.start_available_builds(), started);
        }
    }

    #[test]
    fn waiting_build_outside_512_scored_jobs_is_assigned_after_ram_release_without_panic() {
        let mut tracker = JobTracker::new();
        let policy = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::ResourceAware);
        let inst = gradient_pool::score::InstanceContext::default();
        let send_job_request_from_worker_w1_with_capabilities =
            |tracker: &mut JobTracker, caps: &WorkerCaps| {
                tracker
                    .take_best_of_kind(
                        "w1",
                        &ProjectAccess::AllProjects,
                        Some(caps),
                        None,
                        &JobKind::Build,
                        &*policy,
                        &inst,
                        &[],
                        &[],
                    )
                    .map(|a| a.job_id().to_owned())
            };
        let heavy_build_ready_at_one_hour_ago = gradient_types::now() - chrono::Duration::hours(1);
        let mut pending_build_with_60_gb_predicted_peak_ram = build_predicted(60_000);
        if let PendingJob::Compute(build) = &mut pending_build_with_60_gb_predicted_peak_ram {
            build.ready_at = heavy_build_ready_at_one_hour_ago;
        }
        tracker.add_pending("heavy".into(), pending_build_with_60_gb_predicted_peak_ram);

        let worker_caps_with_ram_reserved_by_assigned_jobs =
            build_worker(128_000, 128_000, 100_000);
        assert_eq!(
            send_job_request_from_worker_w1_with_capabilities(
                &mut tracker,
                &worker_caps_with_ram_reserved_by_assigned_jobs
            ),
            None
        );
        assert_eq!(tracker.waiting_builds["w1"].job_id, "heavy");

        for index in 0..=MAX_SCORED_JOBS_PER_REQUEST {
            let mut older_pending_build = build_job(ProjectId::now_v7(), vec![]);
            if let PendingJob::Compute(build) = &mut older_pending_build {
                build.ready_at = heavy_build_ready_at_one_hour_ago - chrono::Duration::hours(1);
            }
            tracker.add_pending(format!("older:{index:04}"), older_pending_build);
        }

        let worker_capabilities_after_jobs_finished = build_worker(128_000, 128_000, 0);
        assert_eq!(
            send_job_request_from_worker_w1_with_capabilities(
                &mut tracker,
                &worker_capabilities_after_jobs_finished
            )
            .as_deref(),
            Some("heavy")
        );
    }

    #[test]
    fn a_vetoed_top_candidate_yields_to_the_next_valid_one() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending("vetoed".into(), build_job(peer, vec![]));
        tracker.add_pending("valid".into(), build_job(peer, vec![]));
        let p = gradient_pool::score::RulePolicy::new("test", vec![Box::new(PreferAndVeto)], false);
        let inst = gradient_pool::score::InstanceContext::default();

        let assignment = tracker.take_best_of_kind(
            "w1",
            &ProjectAccess::AllProjects,
            None,
            None,
            &JobKind::Build,
            &p,
            &inst,
            &[],
            &[],
        );

        assert_eq!(
            assignment.map(|a| a.job_id().to_owned()).as_deref(),
            Some("valid")
        );
        assert!(tracker.pending_job("vetoed").is_some());
        assert_eq!(
            tracker.recent_decisions()[0].winner.as_deref(),
            Some("valid")
        );
    }

    #[test]
    fn test_release_to_pending_after_rejection() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending("j1".into(), eval_job(peer));

        let p = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let inst = gradient_pool::score::InstanceContext::default();
        let assignment = tracker.take_best_of_kind(
            "w1",
            &ProjectAccess::AllProjects,
            None,
            None,
            &JobKind::Flake,
            &*p,
            &inst,
            &[],
            &[],
        );
        assert!(assignment.is_some());
        assert_eq!(tracker.pending_count(), 0);
        assert_eq!(tracker.active_count(), 1);

        tracker.release_to_pending("j1");
        assert_eq!(tracker.pending_count(), 1);
        assert_eq!(tracker.active_count(), 0);
    }

    #[test]
    fn test_worker_disconnected_requeues() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending("j1".into(), eval_job(peer));
        tracker.add_pending("j2".into(), eval_job(peer));

        tracker.take_best_of_kind(
            "w1",
            &ProjectAccess::AllProjects,
            None,
            None,
            &JobKind::Flake,
            &*gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple),
            &gradient_pool::score::InstanceContext::default(),
            &[],
            &[],
        );
        tracker.take_best_of_kind(
            "w1",
            &ProjectAccess::AllProjects,
            None,
            None,
            &JobKind::Flake,
            &*gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple),
            &gradient_pool::score::InstanceContext::default(),
            &[],
            &[],
        );
        assert_eq!(tracker.active_count(), 2);
        assert_eq!(tracker.pending_count(), 0);

        let gone = tracker.worker_disconnected("w1");
        assert_eq!(gone.requeued.len(), 2);
        gone.requeued_keys.iter().for_each(|key| {
            tracker.release_to_pending(key);
        });
        assert_eq!(tracker.pending_count(), 2);
        assert_eq!(tracker.active_count(), 0);
    }

    #[test]
    fn test_take_empty_required() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending(
            "j1".into(),
            build_job(peer, vec![StorePathNode::without_references(None, 0)]),
        );
        tracker.add_pending("j2".into(), eval_job(peer));

        let p = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let inst = gradient_pool::score::InstanceContext::default();
        let assignment = tracker.take_best_of_kind(
            "w1",
            &ProjectAccess::AllProjects,
            None,
            None,
            &JobKind::Flake,
            &*p,
            &inst,
            &[],
            &[],
        );
        assert!(assignment.is_some());
        assert_eq!(assignment.unwrap().job_id(), "j2");
    }

    #[test]
    fn test_contains_job_both_maps() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending("j1".into(), eval_job(peer));
        assert!(tracker.contains_job("j1"));
        assert!(!tracker.contains_job("j2"));

        tracker.take_best_of_kind(
            "w1",
            &ProjectAccess::AllProjects,
            None,
            None,
            &JobKind::Flake,
            &*gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple),
            &gradient_pool::score::InstanceContext::default(),
            &[],
            &[],
        );
        assert!(tracker.contains_job("j1"));
    }

    #[test]
    fn remove_job_drops_pending_entry() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending("j1".into(), eval_job(peer));
        assert!(tracker.contains_job("j1"));
        tracker.remove_job("j1");
        assert!(!tracker.contains_job("j1"));
    }

    #[test]
    fn remove_job_drops_active_entry() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending("j1".into(), eval_job(peer));
        tracker.take_best_of_kind(
            "w1",
            &ProjectAccess::AllProjects,
            None,
            None,
            &JobKind::Flake,
            &*gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple),
            &gradient_pool::score::InstanceContext::default(),
            &[],
            &[],
        );
        assert!(tracker.contains_job("j1"));
        tracker.remove_job("j1");
        assert!(!tracker.contains_job("j1"));
    }

    #[test]
    fn pending_snapshot_reports_kind_and_project() {
        let mut tracker = JobTracker::new();
        let project = ProjectId::now_v7();
        tracker.add_pending("eval:1".into(), eval_job(project));
        let snap = tracker.pending_snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].kind, DispatchedJobKind::Eval);
        assert_eq!(snap[0].project, project);
        assert!(snap[0].derivation_build.is_none());
    }

    #[test]
    fn the_pending_snapshot_names_exec_jobs_and_the_cluster_of_waiting_nodes() {
        use gradient_types::exec::ExecSpec;
        let single = crate::test_jobs::exec_job(ExecSpec::default());
        let node = crate::test_jobs::exec_job(ExecSpec {
            nodes: 2,
            ..ExecSpec::default()
        });
        let (single_id, node_id) = (single.exec_job, node.exec_job);
        let cluster = ClusterJobId::now_v7();
        let mut tracker = JobTracker::new();
        tracker.add_pending(exec_job_key(single_id), PendingJob::Exec(Box::new(single)));
        tracker.add_member(
            member(cluster, 2),
            exec_job_key(node_id),
            PendingJob::Exec(Box::new(node)),
        );

        let mut snap: Vec<(Option<ExecJobId>, Option<ClusterJobId>)> = tracker
            .pending_snapshot()
            .into_iter()
            .map(|info| (info.exec_job, info.cluster_job))
            .collect();
        snap.sort_by_key(|(id, _)| *id);

        let mut expected = vec![(Some(single_id), None), (Some(node_id), Some(cluster))];
        expected.sort_by_key(|(id, _)| *id);
        assert_eq!(snap, expected);
    }

    #[test]
    fn a_cluster_placement_is_kept_as_a_won_decision() {
        use gradient_types::exec::ExecSpec;
        let job = PendingJob::Exec(Box::new(crate::test_jobs::exec_job(ExecSpec {
            nodes: 2,
            ..ExecSpec::default()
        })));
        let key = job.job_key();
        let mut tracker = JobTracker::new();
        let record = tracker.member_record(
            None,
            None,
            &key,
            &job,
            &*gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple),
            &gradient_pool::score::InstanceContext::default(),
        );

        tracker.record_placement("w1", &record, &job);

        let decisions = tracker.recent_decisions();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].winner.as_deref(), Some(key.as_str()));
        assert_eq!(decisions[0].kind, i16::from(DispatchedJobKind::Exec));
        let candidate = &decisions[0].candidates[0];
        assert!(candidate.won);
        assert_eq!(candidate.score, record.score);
        let detail = tracker.candidate_detail(candidate.id).expect("kept");
        assert_eq!(detail.score_breakdown, record.score_breakdown);
        assert_eq!(detail.job_id, key);
        assert_eq!(detail.worker_id, "w1");
    }

    #[test]
    fn a_cached_followup_keeps_the_flake_directory() {
        let PendingJob::Eval(mut original) = fetch_eval_job(ProjectId::now_v7()) else {
            unreachable!()
        };
        original.job.flake_dir = Some("nix/hosts".into());

        let follow = original.cached_followup("/nix/store/abc-source".into(), None);

        assert_eq!(follow.job.flake_dir.as_deref(), Some("nix/hosts"));
    }

    #[test]
    fn cached_followup_rewrites_source_and_steps() {
        let peer = ProjectId::now_v7();
        let PendingJob::Eval(original) = fetch_eval_job(peer) else {
            unreachable!()
        };

        let source_hash = "0123456789abcdfghijklmnpqrsvwxyz";
        let source = format!("/nix/store/{source_hash}-source");
        let follow = original.cached_followup(source.clone(), None);

        assert_eq!(
            follow.job.steps,
            vec![FlakeStep::EvaluateFlake, FlakeStep::EvaluateDerivations]
        );
        match &follow.job.source {
            FlakeSource::Cached { store_path, .. } => assert_eq!(store_path, &source),
            other => panic!("expected Cached, got {other:?}"),
        }
        assert_eq!(follow.evaluation_id, original.evaluation_id);
        assert_eq!(follow.project_id, original.project_id);
        assert_eq!(follow.repository, original.repository);
        let words = decode_store_path_hash_into_two_u64_words(source_hash);
        assert!(words.is_some());
        assert_eq!(
            *follow.shared_direct_input_store_paths_with_probe_words_and_nar_sizes,
            [StorePathNode::without_references(words, 0)]
        );
    }

    #[test]
    fn bump_rescore_increments_pending_only() {
        let mut tracker = JobTracker::new();
        let peer = ProjectId::now_v7();
        tracker.add_pending("build:1".into(), build_job(peer, vec![]));

        tracker.bump_rescore_counts();
        tracker.bump_rescore_counts();
        assert_eq!(tracker.rescore_count_of("build:1"), 2);

        let record = record_for(&tracker, "build:1");
        tracker.assign_pending("worker", "build:1", record, None, None);
        tracker.bump_rescore_counts();
        assert_eq!(
            tracker.rescore_count_of("build:1"),
            0,
            "active job not bumped"
        );
    }

    #[test]
    fn an_assigned_job_keeps_the_nar_bytes_it_has_to_fetch() {
        let mut tracker = JobTracker::new();
        let input = |nar_size| StorePathNode::without_references(None, nar_size);
        tracker.add_pending(
            "build:1".into(),
            build_job(ProjectId::now_v7(), vec![input(300), input(500)]),
        );
        assert_eq!(tracker.active_job_missing_nar_size("build:1"), None);

        let record = record_for(&tracker, "build:1");
        tracker.assign_pending("worker", "build:1", record, None, None);

        assert_eq!(tracker.active_job_missing_nar_size("build:1"), Some(800));
    }

    #[test]
    fn is_fetch_only_true_only_for_fetch_step_alone() {
        let fetch_only = FlakeJob {
            steps: vec![FlakeStep::FetchFlake],
            source: FlakeSource::Repository {
                url: "u".into(),
                commit: "c".into(),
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
        };
        assert!(is_fetch_only(&fetch_only));

        let bundled = FlakeJob {
            steps: vec![
                FlakeStep::FetchFlake,
                FlakeStep::EvaluateFlake,
                FlakeStep::EvaluateDerivations,
            ],
            ..fetch_only.clone()
        };
        assert!(!is_fetch_only(&bundled));

        let cached = FlakeJob {
            steps: vec![FlakeStep::EvaluateFlake, FlakeStep::EvaluateDerivations],
            ..fetch_only.clone()
        };
        assert!(!is_fetch_only(&cached));
    }

    fn member(cluster: ClusterJobId, count: u32) -> gradient_db::scheduling::cluster::MemberOf {
        crate::cluster::book::book_tests::member_of(cluster, count)
    }

    #[test]
    fn pending_cluster_member_is_tracked_but_never_offered_to_single_worker_request() {
        let peer = ProjectId::now_v7();
        let mut tracker = JobTracker::new();
        tracker.add_member(
            member(ClusterJobId::now_v7(), 2),
            "m1".into(),
            eval_job(peer),
        );

        assert!(tracker.contains_job("m1"));

        let p = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let inst = gradient_pool::score::InstanceContext::default();
        assert!(
            tracker
                .take_best_of_kind(
                    "w1",
                    &ProjectAccess::AllProjects,
                    None,
                    None,
                    &JobKind::Flake,
                    &*p,
                    &inst,
                    &[],
                    &[],
                )
                .is_none()
        );
    }

    #[test]
    fn build_bookkeeping_skips_the_sbom_outputs_job_of_the_same_derivation() {
        let peer = ProjectId::now_v7();
        let mut tracker = JobTracker::new();
        let build =
            crate::test_jobs::build_job(EvaluationId::now_v7(), peer, DerivationBuildId::now_v7());
        let hash = PendingComputeJob {
            derivation: build.derivation,
            ..crate::test_jobs::sbom_outputs_job(build.evaluation_id, peer)
        };
        let (build_key, sbom_outputs_key) = (build.job_key(), hash.job_key());
        let derivations = HashSet::from([build.derivation]);
        tracker.add_pending(build_key.clone(), PendingJob::Compute(build));
        tracker.add_pending(sbom_outputs_key.clone(), PendingJob::Compute(hash));
        assert_eq!(tracker.pending_count(), 2);

        tracker.rerank_pending_builds(|job| job.dependency_count = 7);
        let dependency_count =
            |key: &str| tracker.pending_job(key).map(PendingJob::dependency_count);
        assert_eq!(dependency_count(&build_key), Some(7));
        assert_eq!(dependency_count(&sbom_outputs_key), Some(0));

        assert_eq!(
            tracker.remove_pending_builds_for_derivations(&derivations),
            1
        );
        assert!(tracker.pending_job(&sbom_outputs_key).is_some());
        assert_eq!(tracker.prune_pending_builds(|_| true), 0);
        assert!(tracker.pending_job(&sbom_outputs_key).is_some());
    }

    #[test]
    fn removing_pending_builds_of_two_derivations_among_fifty_thousand_visits_no_other_job() {
        let peer = ProjectId::now_v7();
        let mut tracker = JobTracker::new();
        let mut derivations = Vec::new();
        for _ in 0..50_000 {
            let job = build_job(peer, vec![]);
            let PendingJob::Compute(build) = &job else {
                unreachable!("build_job makes a build job");
            };
            derivations.push(build.derivation);
            tracker.add_pending(build.job_key(), job);
        }
        let removed: HashSet<DerivationId> = derivations[..2].iter().copied().collect();

        let started = Instant::now();
        let count = tracker.remove_pending_builds_for_derivations(&removed);
        let elapsed = started.elapsed();

        assert_eq!(count, 2);
        assert!(elapsed < Duration::from_millis(1), "took {elapsed:?}");
        assert_eq!(tracker.pending_build_job_by_derivation.len(), 49_998);
        assert_eq!(tracker.pending_count(), 49_998);
    }

    #[test]
    fn removing_the_pending_builds_of_a_derivation_forgets_its_waiting_cluster_member() {
        let peer = ProjectId::now_v7();
        let cluster = ClusterJobId::now_v7();
        let mut tracker = JobTracker::new();
        let member_job = build_job(peer, vec![]);
        let PendingJob::Compute(build) = &member_job else {
            unreachable!("build_job makes a build job");
        };
        let derivation = build.derivation;
        tracker.add_member(member(cluster, 2), "build:a".into(), member_job);
        tracker.add_member(member(cluster, 2), "eval:b".into(), eval_job(peer));
        assert_eq!(tracker.ready_clusters().count(), 1);

        let removed = tracker.remove_pending_builds_for_derivations(&HashSet::from([derivation]));

        assert_eq!(removed, 1);
        assert_eq!(tracker.ready_clusters().count(), 0);
        assert!(!tracker.contains_job("build:a"));
        assert!(tracker.contains_job("eval:b"));
        assert!(tracker.pending_build_job_by_derivation.is_empty());
    }

    #[test]
    fn a_pruned_member_unreadies_its_cluster() {
        let peer = ProjectId::now_v7();
        let cluster = ClusterJobId::now_v7();
        let mut tracker = JobTracker::new();
        tracker.add_member(
            member(cluster, 2),
            "build:a".into(),
            build_job(peer, vec![]),
        );
        tracker.add_member(member(cluster, 2), "eval:b".into(), eval_job(peer));
        assert_eq!(tracker.ready_clusters().count(), 1);

        assert_eq!(tracker.prune_pending_builds(|_| true), 1);

        assert_eq!(tracker.ready_clusters().count(), 0);
        assert!(!tracker.contains_job("build:a"));
        assert!(tracker.contains_job("eval:b"));
    }

    #[test]
    fn cancelling_an_evaluation_forgets_its_member() {
        let peer = ProjectId::now_v7();
        let job = eval_job(peer);
        let evaluation = job.evaluation_id();
        let mut tracker = JobTracker::new();
        tracker.add_member(member(ClusterJobId::now_v7(), 1), "eval:x".into(), job);

        tracker.remove_waiting_jobs(&AbortedJobs {
            evaluation,
            shared_builds: HashSet::new(),
        });

        assert!(!tracker.contains_job("eval:x"));
        assert_eq!(tracker.ready_clusters().count(), 0);
    }

    #[test]
    fn a_released_member_is_not_requeued() {
        let mut tracker = JobTracker::new();
        tracker.activate_members(
            ClusterAttemptId::now_v7(),
            vec![(
                "w1".into(),
                "m1".into(),
                DispatchedJobId::now_v7(),
                eval_job(ProjectId::now_v7()),
            )],
        );

        tracker.release_to_pending("m1");

        assert_eq!(tracker.pending_count(), 0);
        assert_eq!(tracker.active_count(), 0);
    }

    fn held_on_w1(tracker: &mut JobTracker, key: &str, job: PendingJob) -> DispatchedJobId {
        let assignment_id = DispatchedJobId::now_v7();
        tracker.restore_active("w1", Reattached::single(key.into(), assignment_id, job));
        assignment_id
    }

    #[test]
    fn a_held_job_stays_tracked_until_its_deadline() {
        let mut tracker = JobTracker::new();
        held_on_w1(&mut tracker, "build:a", eval_job(ProjectId::now_v7()));
        let t0 = Instant::now();

        let gone = tracker.hold_for_reclaim(
            "w1",
            t0 + Duration::from_secs(600),
            &HashMap::new(),
            &HashSet::new(),
        );

        assert!(gone.requeued.is_empty() && gone.requeued_keys.is_empty());
        assert!(tracker.contains_job("build:a"));
        assert_eq!(tracker.active_count(), 0);
        assert!(
            tracker
                .take_unreclaimed(t0 + Duration::from_secs(599))
                .is_empty()
        );
        let unreclaimed = tracker.take_unreclaimed(t0 + Duration::from_secs(600));
        assert_eq!(
            unreclaimed
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            vec!["build:a"]
        );
        assert!(!tracker.contains_job("build:a"));
    }

    #[test]
    fn only_a_member_of_a_held_attempt_waits_for_its_worker() {
        let peer = ProjectId::now_v7();
        let (preparing, running) = (ClusterAttemptId::now_v7(), ClusterAttemptId::now_v7());
        let mut tracker = JobTracker::new();
        for (attempt, key) in [(preparing, "m1"), (running, "m2")] {
            tracker.activate_members(
                attempt,
                vec![(
                    "w1".into(),
                    key.into(),
                    DispatchedJobId::now_v7(),
                    eval_job(peer),
                )],
            );
        }

        let gone = tracker.hold_for_reclaim(
            "w1",
            Instant::now(),
            &HashMap::new(),
            &HashSet::from([running]),
        );

        assert_eq!(
            gone.cluster_members
                .iter()
                .map(|m| m.key.as_str())
                .collect::<Vec<_>>(),
            vec!["m1"]
        );
        assert!(!tracker.contains_job("m1"));
        assert!(tracker.take_finished_job("w2", "m2").is_none());
        assert!(tracker.take_finished_job("w1", "m2").is_some());
        assert!(!tracker.contains_job("m2"));
    }

    #[test]
    fn a_job_whose_worker_reported_its_end_is_not_orphaned_by_a_disconnect() {
        let peer = ProjectId::now_v7();
        let mut tracker = JobTracker::new();
        let ended = held_on_w1(&mut tracker, "eval:ended", eval_job(peer));
        let running = held_on_w1(&mut tracker, "eval:running", eval_job(peer));
        tracker.set_end_reported("eval:ended");

        let gone = tracker.worker_disconnected("w1");

        assert_eq!(gone.requeued, vec![running]);
        assert_eq!(gone.requeued_keys, vec!["eval:running".to_owned()]);
        assert!(tracker.owns_dispatch("w1", "eval:ended", ended));
    }

    #[test]
    fn a_held_worker_keeps_no_hold_on_a_job_with_a_reported_end() {
        let peer = ProjectId::now_v7();
        let mut tracker = JobTracker::new();
        let ended = held_on_w1(&mut tracker, "eval:ended", eval_job(peer));
        let running = held_on_w1(&mut tracker, "eval:running", eval_job(peer));
        tracker.set_end_reported("eval:ended");

        let gone = tracker.hold_for_reclaim(
            "w1",
            Instant::now() + Duration::from_secs(600),
            &HashMap::new(),
            &HashSet::new(),
        );

        assert_eq!(gone.held_dispatch_ids, vec![running]);
        assert!(gone.requeued.is_empty());
        assert!(tracker.owns_dispatch("w1", "eval:ended", ended));
        assert!(!tracker.owns_dispatch("w1", "eval:running", running));
    }

    #[test]
    fn cleared_report_job_kept_for_worker_after_disconnect_ignores_other_worker() {
        let peer = ProjectId::now_v7();
        let mut tracker = JobTracker::new();
        let unsaved = held_on_w1(&mut tracker, "eval:unsaved", eval_job(peer));
        let failure_message = |tracker: &JobTracker| match tracker.active_job("eval:unsaved") {
            Some(PendingJob::Eval(job)) => job.derivation_batch_save_failure_message.clone(),
            other => panic!("expected an active evaluation job, got {other:?}"),
        };
        let evaluation = tracker.active_job("eval:unsaved").unwrap().evaluation_id();
        tracker.set_end_reported("eval:unsaved");
        tracker.store_lost_report_batch_failure_message_for_evaluation_job(
            "eval:unsaved",
            evaluation,
            "not saved".into(),
        );

        tracker.clear_end_reported_and_lost_report_failure("w2", "eval:unsaved");
        assert!(tracker.end_reported("eval:unsaved"));
        assert_eq!(failure_message(&tracker).as_deref(), Some("not saved"));
        tracker.clear_end_reported_and_lost_report_failure("w1", "eval:unsaved");
        assert_eq!(failure_message(&tracker), None);

        let gone = tracker.hold_for_reclaim(
            "w1",
            Instant::now() + Duration::from_secs(600),
            &HashMap::new(),
            &HashSet::new(),
        );
        assert_eq!(gone.held_dispatch_ids, vec![unsaved]);
    }

    #[test]
    fn dispatches_with_reported_end_returns_only_active_dispatches() {
        let peer = ProjectId::now_v7();
        let mut tracker = JobTracker::new();
        let ended = held_on_w1(&mut tracker, "eval:ended", eval_job(peer));
        held_on_w1(&mut tracker, "eval:running", eval_job(peer));
        let other = DispatchedJobId::now_v7();
        tracker.restore_active(
            "w2",
            Reattached::single("eval:other".into(), other, eval_job(peer)),
        );
        tracker.set_end_reported("eval:ended");
        tracker.set_end_reported("eval:other");

        assert_eq!(tracker.dispatches_with_reported_end("w1"), vec![ended]);
        assert_eq!(tracker.dispatches_with_reported_end("w2"), vec![other]);
    }

    #[test]
    fn only_the_unlisted_jobs_of_the_worker_leave_the_hold() {
        let peer = ProjectId::now_v7();
        let mut tracker = JobTracker::new();
        let listed = held_on_w1(&mut tracker, "eval:listed", eval_job(peer));
        held_on_w1(&mut tracker, "eval:unlisted", eval_job(peer));
        tracker.restore_active(
            "w2",
            Reattached::single(
                "eval:other".into(),
                DispatchedJobId::now_v7(),
                eval_job(peer),
            ),
        );
        let deadline = Instant::now() + Duration::from_secs(600);
        tracker.hold_for_reclaim("w1", deadline, &HashMap::new(), &HashSet::new());
        tracker.hold_for_reclaim("w2", deadline, &HashMap::new(), &HashSet::new());

        let unlisted = tracker.take_unlisted("w1", &HashSet::from([listed]));

        assert_eq!(
            unlisted
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            vec!["eval:unlisted"]
        );
        assert!(tracker.contains_job("eval:listed"));
        assert!(tracker.contains_job("eval:other"));
    }

    #[test]
    fn reclaim_grace_is_capped_by_the_remaining_lifetime() {
        let now = Instant::now();
        let configured = Duration::from_secs(600);

        assert_eq!(
            reclaim_grace(configured, Some(now + Duration::from_secs(60)), now),
            Duration::from_secs(60)
        );
        assert_eq!(reclaim_grace(configured, None, now), configured);
        assert_eq!(
            reclaim_grace(configured, Some(now - Duration::from_secs(1)), now),
            Duration::ZERO
        );
    }

    #[test]
    fn a_disconnect_keeps_cluster_members_out_of_pending() {
        let peer = ProjectId::now_v7();
        let attempt = ClusterAttemptId::now_v7();
        let mut tracker = JobTracker::new();
        tracker.add_pending("single".into(), eval_job(peer));
        let p = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let inst = gradient_pool::score::InstanceContext::default();
        tracker.take_best_of_kind(
            "w1",
            &ProjectAccess::AllProjects,
            None,
            None,
            &JobKind::Flake,
            &*p,
            &inst,
            &[],
            &[],
        );
        tracker.activate_members(
            attempt,
            vec![(
                "w1".into(),
                "m1".into(),
                DispatchedJobId::now_v7(),
                eval_job(peer),
            )],
        );
        assert_eq!(tracker.active_cluster("m1"), Some(attempt));

        let gone = tracker.worker_disconnected("w1");
        gone.requeued_keys.iter().for_each(|key| {
            tracker.release_to_pending(key);
        });

        assert_eq!(gone.requeued.len(), 1);
        assert_eq!(gone.cluster_members.len(), 1);
        assert_eq!(
            (
                gone.cluster_members[0].attempt,
                gone.cluster_members[0].key.as_str()
            ),
            (attempt, "m1")
        );
        assert_eq!(tracker.pending_count(), 1);
        assert!(tracker.pending_job("m1").is_none());
    }

    #[test]
    fn a_member_record_is_scored_like_a_candidate() {
        let tracker = JobTracker::new();
        let shared_build = DerivationBuildId::now_v7();
        let job = PendingJob::Compute(PendingComputeJob {
            substitute: true,
            ..crate::test_jobs::build_job(EvaluationId::now_v7(), ProjectId::now_v7(), shared_build)
        });
        let key = build_job_key(shared_build);

        let rec = tracker.member_record(
            None,
            None,
            &key,
            &job,
            &*gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple),
            &gradient_pool::score::InstanceContext::default(),
        );

        assert_eq!(rec.job_id, key);
        assert_eq!(rec.derivation_build, Some(shared_build));
        assert!(rec.substitute);
        assert!(rec.score_breakdown.is_object(), "{}", rec.score_breakdown);
    }

    #[test]
    fn a_flat_core_check_stores_its_reason_and_no_series() {
        let tracker = JobTracker::new();
        let shared_build = DerivationBuildId::now_v7();
        let job = PendingJob::Compute(crate::test_jobs::build_job(
            EvaluationId::now_v7(),
            ProjectId::now_v7(),
            shared_build,
        ));

        let rec = tracker.member_record(
            None,
            None,
            &build_job_key(shared_build),
            &job,
            &*gradient_pool::score::policy_for(gradient_types::ScoringPolicy::ResourceAware),
            &gradient_pool::score::InstanceContext::default(),
        );

        assert_eq!(
            rec.score_breakdown["overlap_check"],
            serde_json::json!({ "kind": "flat_core_check", "reason": "no_worker_metrics" })
        );
    }

    #[test]
    fn prioritizing_an_evaluation_lifts_its_waiting_cluster() {
        let job = eval_job(ProjectId::now_v7());
        let evaluation = job.evaluation_id();
        let mut tracker = JobTracker::new();
        tracker.add_member(member(ClusterJobId::now_v7(), 1), "eval:x".into(), job);

        tracker.prioritize(Some(evaluation), &HashSet::new());

        assert!(
            tracker
                .ready_clusters()
                .next()
                .expect("ready")
                .prioritized()
        );
    }

    #[test]
    fn a_member_activated_from_a_taken_cluster_leaves_the_book() {
        let cluster = ClusterJobId::now_v7();
        let job = eval_job(ProjectId::now_v7());
        let mut tracker = JobTracker::new();
        tracker.add_member(member(cluster, 1), "eval:x".into(), job.clone());
        tracker.take_cluster(cluster).expect("taken");
        assert!(tracker.contains_job("eval:x"), "tracked while claimed");

        tracker.activate_members(
            ClusterAttemptId::now_v7(),
            vec![("w1".into(), "eval:x".into(), DispatchedJobId::now_v7(), job)],
        );
        tracker.remove_active("eval:x");

        assert!(!tracker.contains_job("eval:x"));
    }

    #[test]
    fn a_reattached_member_keeps_its_attempt() {
        let attempt = ClusterAttemptId::now_v7();
        let mut tracker = JobTracker::new();

        tracker.restore_active(
            "w1",
            Reattached {
                job_id: "m1".into(),
                assignment_id: DispatchedJobId::now_v7(),
                job: eval_job(ProjectId::now_v7()),
                cluster: Some(attempt),
            },
        );
        tracker.release_to_pending("m1");

        assert_eq!(tracker.pending_count(), 0);
    }

    #[test]
    fn only_the_live_dispatch_on_its_worker_owns_a_job() {
        let mut tracker = JobTracker::new();
        tracker.add_pending("eval:x".into(), eval_job(ProjectId::now_v7()));
        let p = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::Simple);
        let inst = gradient_pool::score::InstanceContext::default();
        let claimed = tracker
            .take_best_of_kind(
                "w1",
                &ProjectAccess::AllProjects,
                None,
                None,
                &JobKind::Flake,
                &*p,
                &inst,
                &[],
                &[],
            )
            .expect("w1 claims eval:x")
            .assignment_id();
        let reattached = DispatchedJobId::now_v7();
        tracker.restore_active(
            "w2",
            Reattached::single("eval:y".into(), reattached, eval_job(ProjectId::now_v7())),
        );

        assert!(tracker.owns_dispatch("w1", "eval:x", claimed));
        assert!(tracker.owns_dispatch("w2", "eval:y", reattached));
        assert!(!tracker.owns_dispatch("w1", "eval:x", DispatchedJobId::now_v7()));
        assert!(!tracker.owns_dispatch("w2", "eval:x", claimed));
        assert!(!tracker.owns_dispatch("w1", "eval:z", claimed));
    }

    #[test]
    fn undoing_build_output_acceptance_allows_next_report_again_and_other_dispatch_id_has_no_effect()
     {
        let mut tracker = JobTracker::new();
        let dispatch = DispatchedJobId::now_v7();
        tracker.restore_active(
            "w1",
            Reattached::single(
                "build:a".into(),
                dispatch,
                build_job(ProjectId::now_v7(), vec![]),
            ),
        );
        let accepted = |tracker: &mut JobTracker| {
            tracker
                .accept_build_output_report_for_worker_job("w1", "build:a")
                .map(|(id, _)| id)
        };

        assert_eq!(accepted(&mut tracker), Some(dispatch));
        assert_eq!(accepted(&mut tracker), None);

        tracker.clear_build_output_accepted_for_worker_job(
            "w1",
            "build:a",
            DispatchedJobId::now_v7(),
        );
        assert_eq!(accepted(&mut tracker), None);

        tracker.clear_build_output_accepted_for_worker_job("w2", "build:a", dispatch);
        assert_eq!(accepted(&mut tracker), None);

        tracker.clear_build_output_accepted_for_worker_job("w1", "build:a", dispatch);
        assert_eq!(accepted(&mut tracker), Some(dispatch));
        assert_eq!(accepted(&mut tracker), None);
    }

    const INPUT_HASHES: [&str; 3] = [
        "0123456789abcdfghijklmnpqrsvwxyz",
        "zyxwvsrqpnmlkjihgfdcba9876543210",
        "abcdfghijklmnpqrsvwxyz0123456789",
    ];

    fn build_with_large_inputs() -> PendingJob {
        let inputs = INPUT_HASHES
            .iter()
            .map(|hash| {
                StorePathNode::without_references(
                    decode_store_path_hash_into_two_u64_words(hash),
                    4 << 30,
                )
            })
            .collect();
        build_job(ProjectId::now_v7(), inputs)
    }

    fn take_build(
        tracker: &mut JobTracker,
        worker: &str,
        local_store: Option<&WorkerStorePathBloomFilter>,
        higher_scoring_workers: &[HigherScoringWorker<'_>],
        instance: &InstanceContext,
    ) -> Option<String> {
        let policy = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::ResourceAware);
        tracker
            .take_best_of_kind(
                worker,
                &ProjectAccess::AllProjects,
                None,
                local_store,
                &JobKind::Build,
                &*policy,
                instance,
                &[],
                higher_scoring_workers,
            )
            .map(|a| a.job_id().to_owned())
    }

    fn higher_scoring_worker<'a>(
        worker_id: &str,
        local_store: Option<&'a WorkerStorePathBloomFilter>,
        available_build_slots: u32,
    ) -> HigherScoringWorker<'a> {
        HigherScoringWorker {
            worker_id: worker_id.to_owned(),
            authorized: ProjectAccess::AllProjects,
            caps: None,
            local_store,
            available_build_slots,
            time_until_free: None,
            expected_slot_releases: Vec::new(),
            available_ram_mb_now: None,
        }
    }

    #[test]
    fn a_build_waits_for_the_idle_worker_that_scores_it_higher() {
        let mut tracker = JobTracker::new();
        tracker.add_pending("build:a".into(), build_with_large_inputs());
        let holds_inputs = WorkerStorePathBloomFilter::from_store_path_hash_parts(&INPUT_HASHES);

        let first = take_build(
            &mut tracker,
            "w1",
            None,
            &[higher_scoring_worker("w2", Some(&holds_inputs), 1)],
            &InstanceContext::default(),
        );
        assert_eq!(first, None);

        let second = take_build(
            &mut tracker,
            "w2",
            Some(&holds_inputs),
            &[higher_scoring_worker("w1", None, 1)],
            &InstanceContext::default(),
        );
        assert_eq!(second.as_deref(), Some("build:a"));
    }

    fn scoring_context_late_start_after_idle() -> InstanceContext {
        scoring_context_with_start_delay(50.0)
    }

    fn scoring_context_with_start_delay(start_delay_secs: f64) -> InstanceContext {
        let samples = [60.0, 600.0, 6000.0]
            .map(|idle_secs| gradient_pool::score::WorkerStartSample {
                idle_secs,
                start_delay_secs,
            })
            .to_vec();
        InstanceContext {
            starts_after_idle_by_worker: Arc::new(HashMap::from([
                ("w1".into(), samples.clone()),
                ("w3".into(), samples),
            ])),
            ..Default::default()
        }
    }

    fn idle_build_caps() -> WorkerCaps {
        WorkerCaps {
            metrics: Some(gradient_pool::score::WorkerMetricsView {
                first_assignment_durations: Some(gradient_pool::score::FirstAssignmentDurations {
                    idle_before_first: Duration::from_secs(3600),
                    first_assignment_age: Duration::ZERO,
                }),
                ..Default::default()
            }),
            ..build_caps(&["x86_64-linux"], &[])
        }
    }

    fn take_build_after_idle(
        tracker: &mut JobTracker,
        higher_scoring_workers: &[HigherScoringWorker<'_>],
        instance: &InstanceContext,
    ) -> Option<String> {
        let policy = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::ResourceAware);
        tracker
            .take_best_of_kind(
                "w1",
                &ProjectAccess::AllProjects,
                Some(&idle_build_caps()),
                None,
                &JobKind::Build,
                &*policy,
                instance,
                &[],
                higher_scoring_workers,
            )
            .map(|assignment| assignment.job_id().to_owned())
    }

    #[test]
    fn build_is_left_to_the_worker_that_starts_without_delay() {
        let mut tracker = JobTracker::new();
        tracker.add_pending("build:a".into(), build_job(ProjectId::now_v7(), vec![]));
        let ready = [higher_scoring_worker("w2", None, 1)];
        let late = scoring_context_late_start_after_idle();

        assert_eq!(take_build_after_idle(&mut tracker, &ready, &late), None);
        assert_eq!(
            take_build(&mut tracker, "w1", None, &ready, &late).as_deref(),
            Some("build:a")
        );
    }

    fn claim_build_by_idle_workers(
        start_delay_and_missing_input_secs: &[(f64, usize)],
        own_samples: u32,
    ) -> Vec<String> {
        const INPUTS_PER_DOWNLOAD_SECOND: usize = 5;
        let hashes = store_path_hashes(100 * INPUTS_PER_DOWNLOAD_SECOND);
        let workers: Vec<_> = start_delay_and_missing_input_secs
            .iter()
            .zip(1..)
            .map(|((delay_secs, missing_secs), number)| {
                let held = &hashes[missing_secs * INPUTS_PER_DOWNLOAD_SECOND..];
                (
                    format!("w{number}"),
                    *delay_secs,
                    WorkerStorePathBloomFilter::from_store_path_hash_parts(held),
                )
            })
            .collect();
        let instance = InstanceContext {
            starts_after_idle_by_worker: Arc::new(
                workers
                    .iter()
                    .flat_map(|(id, delay_secs, _)| {
                        scoring_context_with_start_delay(*delay_secs)
                            .starts_after_idle_by_worker
                            .get("w1")
                            .map(|samples| (id.clone(), samples.clone()))
                    })
                    .collect(),
            ),
            ..Default::default()
        };
        let policy = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::ResourceAware);
        workers
            .iter()
            .filter(|(id, _, store)| {
                let others: Vec<_> = workers
                    .iter()
                    .filter(|(other, ..)| other != id)
                    .map(|(other, _, store)| HigherScoringWorker {
                        caps: Some(idle_build_caps()),
                        ..higher_scoring_worker(other, Some(store), 1)
                    })
                    .collect();
                let mut tracker = JobTracker::new();
                let build = build_with_inputs(&hashes, 16_500_000, |build| {
                    build.estimate = BuildEstimate::fixed(None, Some(10_000), own_samples);
                });
                tracker.add_pending("build:a".into(), build);
                tracker
                    .take_best_of_kind(
                        id,
                        &ProjectAccess::AllProjects,
                        Some(&idle_build_caps()),
                        Some(store),
                        &JobKind::Build,
                        &*policy,
                        &instance,
                        &[],
                        &others,
                    )
                    .is_some()
            })
            .map(|(id, ..)| id.clone())
            .collect()
    }

    #[test]
    fn one_worker_takes_build_across_start_delays() {
        let workers = [
            &[(50.0, 0), (0.0, 100)][..],
            &[(50.0, 0), (0.0, 20)],
            &[(50.0, 0), (0.0, 0)],
            &[(50.0, 0), (20.0, 50), (0.0, 100)],
            &[(50.0, 50), (20.0, 0), (0.0, 100)],
            &[(50.0, 40), (20.0, 30), (0.0, 10)],
            &[(50.0, 0), (20.0, 0), (0.0, 0)],
        ];

        assert_eq!(
            workers.map(|workers| claim_build_by_idle_workers(workers, 3)),
            [["w1"], ["w2"], ["w2"], ["w1"], ["w2"], ["w3"], ["w3"]]
        );
    }

    #[test]
    fn sleep_delay_only_counts_for_earlier_builds() {
        let awake_worker_needs_20_seconds_more = [(50.0, 0), (0.0, 20)];
        let equal_workers = [(50.0, 0), (0.0, 0)];

        assert_eq!(
            claim_build_by_idle_workers(&awake_worker_needs_20_seconds_more, 1),
            ["w2"]
        );
        assert_eq!(
            claim_build_by_idle_workers(&awake_worker_needs_20_seconds_more, 0),
            ["w1"]
        );
        assert_eq!(claim_build_by_idle_workers(&equal_workers, 0), ["w2"]);
    }

    #[test]
    fn late_worker_takes_the_build_without_a_faster_way() {
        let late = scoring_context_late_start_after_idle();
        let other_architecture = HigherScoringWorker {
            caps: Some(build_caps(&["aarch64-linux"], &[])),
            ..higher_scoring_worker("w2", None, 1)
        };
        for others in [
            vec![],
            vec![other_architecture],
            vec![higher_scoring_worker("w2", None, 0)],
            vec![busy_worker("w2", None, 55)],
        ] {
            let mut tracker = JobTracker::new();
            tracker.add_pending("build:a".into(), build_job(ProjectId::now_v7(), vec![]));
            assert_eq!(
                take_build_after_idle(&mut tracker, &others, &late).as_deref(),
                Some("build:a")
            );
        }
    }

    fn worker_without_free_slot(ends_in_secs: &[i64]) -> HigherScoringWorker<'static> {
        let now = Instant::now();
        HigherScoringWorker {
            caps: Some(build_caps(&["x86_64-linux"], &[])),
            expected_slot_releases: ends_in_secs
                .iter()
                .map(|secs| {
                    let distance = Duration::from_secs(secs.unsigned_abs());
                    gradient_pool::ExpectedJobRelease {
                        job_id: "build:running".into(),
                        ram_mb: 0,
                        cpu_millicores: 0,
                        expected_end: Some(if *secs < 0 {
                            now - distance
                        } else {
                            now + distance
                        }),
                    }
                })
                .collect(),
            ..higher_scoring_worker("w2", None, 0)
        }
    }

    fn sleeping_worker_takes_build(
        other: HigherScoringWorker<'_>,
        start_delay_secs: f64,
        adjust: impl FnOnce(&mut PendingComputeJob),
    ) -> bool {
        let mut tracker = JobTracker::new();
        tracker.add_pending("build:a".into(), build_with_inputs(&[], 0, adjust));
        let instance = scoring_context_with_start_delay(start_delay_secs);
        take_build_after_idle(&mut tracker, &[other], &instance).is_some()
    }

    #[test]
    fn build_waits_for_a_full_worker_no_longer_than_the_start_delay() {
        let taken_after = |ready_secs| {
            sleeping_worker_takes_build(worker_without_free_slot(&[10]), 50.0, |build| {
                build.ready_at = gradient_types::now() - chrono::Duration::seconds(ready_secs);
            })
        };

        assert!(!taken_after(0));
        assert!(!taken_after(45));
        assert!(taken_after(51));
    }

    #[test]
    fn sleeping_worker_defers_only_when_full_worker_frees_slot_first() {
        let taken = |ends: &[i64], start_delay_secs| {
            sleeping_worker_takes_build(worker_without_free_slot(ends), start_delay_secs, |_| {})
        };

        assert!(!taken(&[45], 50.0));
        assert!(!taken(&[400, 45], 50.0));
        assert!(taken(&[55], 50.0));
        assert!(taken(&[], 50.0));
        assert!(taken(&[0], 0.4));
    }

    #[test]
    fn urgent_builds_never_wait_for_a_full_worker() {
        let taken = |adjust: fn(&mut PendingComputeJob)| {
            sleeping_worker_takes_build(worker_without_free_slot(&[10]), 50.0, adjust)
        };

        assert!(!taken(|build| build.critical_path_seconds = 599.0));
        assert!(!taken(|build| build.chain.is_chain_step = true));
        assert!(taken(|build| build.critical_path_seconds = 600.0));
    }

    #[test]
    fn running_build_wait_uses_lateness() {
        for (end_in_secs, taken) in [(-20, false), (-55, true)] {
            let full = worker_without_free_slot(&[end_in_secs]);
            assert_eq!(
                sleeping_worker_takes_build(full, 50.0, |_| {}),
                taken,
                "{end_in_secs}"
            );
        }
    }

    #[test]
    fn second_build_uses_sleeping_worker() {
        for (build_ms, second_is_taken) in
            [(None, true), (Some(100_000), true), (Some(1_000), false)]
        {
            let mut tracker = JobTracker::new();
            for job_id in ["build:a", "build:b"] {
                let build = build_with_inputs(&[], 0, |build| {
                    build.estimate = BuildEstimate::fixed(None, build_ms, 3);
                });
                tracker.add_pending(job_id.into(), build);
            }
            let taken = take_build_after_idle(
                &mut tracker,
                &[worker_without_free_slot(&[30])],
                &scoring_context_late_start_after_idle(),
            );
            assert_eq!(taken.is_some(), second_is_taken, "{build_ms:?}");
        }
    }

    fn builds_taken_by_sleeping_worker(
        other: &HigherScoringWorker<'_>,
        builds: Vec<(&str, PendingJob)>,
    ) -> Vec<String> {
        let mut tracker = JobTracker::new();
        for (job_id, build) in builds {
            tracker.add_pending(job_id.into(), build);
        }
        let instance = scoring_context_late_start_after_idle();
        std::iter::from_fn(|| {
            take_build_after_idle(&mut tracker, std::slice::from_ref(other), &instance)
        })
        .collect()
    }

    #[test]
    fn higher_score_build_takes_awake_slot_then_next_uses_sleeping_worker() {
        let build = |critical_path_seconds, build_ms| {
            build_with_inputs(&[], 0, |build| {
                build.critical_path_seconds = critical_path_seconds;
                build.estimate = BuildEstimate::fixed(None, Some(build_ms), 3);
            })
        };
        let awake = HigherScoringWorker {
            caps: Some(build_caps(&["x86_64-linux"], &[])),
            ..higher_scoring_worker("w2", None, 1)
        };

        for (build_ms, taken) in [(100_000, vec!["build:b"]), (1_000, vec![])] {
            assert_eq!(
                builds_taken_by_sleeping_worker(
                    &awake,
                    vec![
                        ("build:a", build(5_000.0, build_ms)),
                        ("build:b", build(0.0, build_ms)),
                    ],
                ),
                taken,
                "{build_ms}"
            );
        }
        assert!(
            builds_taken_by_sleeping_worker(&awake, vec![("build:b", build(0.0, 100_000))])
                .is_empty()
        );
    }

    #[test]
    fn build_waits_for_full_worker_only_if_early_jobs_free_enough_ram() {
        let builds = |rams_mb: &[u64]| {
            ["build:a", "build:b"]
                .into_iter()
                .zip(rams_mb)
                .map(|(job_id, ram_mb)| {
                    let build = build_with_inputs(&[], 0, |build| {
                        build.estimate = BuildEstimate::fixed(Some(*ram_mb), Some(100_000), 3);
                    });
                    (job_id, build)
                })
                .collect()
        };
        let full_worker = |releases: &[(i64, u64)]| {
            let ends: Vec<i64> = releases.iter().map(|(secs, _)| *secs).collect();
            let mut full = worker_without_free_slot(&ends);
            for (release, (_, ram_mb)) in full.expected_slot_releases.iter_mut().zip(releases) {
                release.ram_mb = *ram_mb;
            }
            full.available_ram_mb_now = Some(2_000);
            full
        };

        for (releases, rams_mb, taken_count) in [
            (&[(30, 18_000)][..], &[20_000][..], 0),
            (&[(30, 17_000)], &[20_000], 1),
            (&[(20, 9_000), (40, 9_000)], &[20_000], 0),
            (&[(20, 9_000), (55, 9_000)], &[20_000], 1),
            (&[(20, 9_000), (40, 9_000)], &[10_000, 10_000], 0),
            (&[(20, 9_000), (40, 9_000)], &[10_000, 11_000], 1),
        ] {
            assert_eq!(
                builds_taken_by_sleeping_worker(&full_worker(releases), builds(rams_mb)).len(),
                taken_count,
                "{releases:?} {rams_mb:?}"
            );
        }
    }

    #[test]
    fn late_worker_takes_a_build_that_no_other_worker_can_start_sooner() {
        let other_architecture = HigherScoringWorker {
            caps: Some(build_caps(&["aarch64-linux"], &[])),
            ..worker_without_free_slot(&[10])
        };
        let also_sleeping = HigherScoringWorker {
            caps: Some(idle_build_caps()),
            ..higher_scoring_worker("w3", None, 1)
        };

        for other in [other_architecture, also_sleeping] {
            let other_worker = other.worker_id.clone();
            assert!(
                sleeping_worker_takes_build(other, 50.0, |_| {}),
                "{other_worker}"
            );
        }
    }

    fn build_with_inputs(
        hashes: &[String],
        nar_size: u64,
        adjust: impl FnOnce(&mut PendingComputeJob),
    ) -> PendingJob {
        let inputs = hashes
            .iter()
            .map(|hash| {
                StorePathNode::without_references(
                    decode_store_path_hash_into_two_u64_words(hash),
                    nar_size,
                )
            })
            .collect();
        let PendingJob::Compute(mut build) = build_job(ProjectId::now_v7(), inputs) else {
            unreachable!("build_job builds a build");
        };
        adjust(&mut build);
        PendingJob::Compute(build)
    }

    fn busy_worker<'a>(
        worker_id: &str,
        local_store: Option<&'a WorkerStorePathBloomFilter>,
        frees_in_secs: u64,
    ) -> HigherScoringWorker<'a> {
        HigherScoringWorker {
            time_until_free: Some(Duration::from_secs(frees_in_secs)),
            ..higher_scoring_worker(worker_id, local_store, 1)
        }
    }

    fn build_with_twenty_seconds_of_inputs(
        adjust: impl FnOnce(&mut PendingComputeJob),
    ) -> (PendingJob, WorkerStorePathBloomFilter) {
        let hashes = store_path_hashes(50);
        (
            build_with_inputs(&hashes, 33_000_000, adjust),
            WorkerStorePathBloomFilter::from_store_path_hash_parts(&hashes),
        )
    }

    #[test]
    fn a_build_waits_for_a_busy_worker_that_holds_its_inputs_and_frees_soon() {
        let mut tracker = JobTracker::new();
        let (job, holds_inputs) = build_with_twenty_seconds_of_inputs(|_| {});
        tracker.add_pending("build:a".into(), job);

        let busy = [busy_worker("w2", Some(&holds_inputs), 5)];
        assert_eq!(
            take_build(&mut tracker, "w1", None, &busy, &InstanceContext::default()),
            None
        );
    }

    #[test]
    fn a_build_does_not_wait_longer_than_it_saves() {
        let mut tracker = JobTracker::new();
        let hashes = store_path_hashes(10);
        tracker.add_pending(
            "build:a".into(),
            build_with_inputs(&hashes, 18_000_000, |build| {
                build.estimate = BuildEstimate::fixed(None, Some(100_000), 3);
            }),
        );
        let holds_inputs = WorkerStorePathBloomFilter::from_store_path_hash_parts(&hashes);
        let builds_twice_as_fast = WorkerCaps {
            metrics: Some(gradient_pool::score::WorkerMetricsView {
                cpu_core_score: 8000,
                ..Default::default()
            }),
            ..build_caps(&["x86_64-linux"], &[])
        };
        let busy = [HigherScoringWorker {
            caps: Some(builds_twice_as_fast),
            ..busy_worker("w2", Some(&holds_inputs), 25)
        }];

        assert_eq!(
            take_build(&mut tracker, "w1", None, &busy, &InstanceContext::default()).as_deref(),
            Some("build:a")
        );
    }

    #[test]
    fn a_build_on_the_critical_path_never_waits() {
        let mut tracker = JobTracker::new();
        let (job, holds_inputs) = build_with_twenty_seconds_of_inputs(|build| {
            build.critical_path_seconds =
                gradient_pool::score::weights::NO_WAIT_DOWNSTREAM_BUILD_SECONDS;
        });
        tracker.add_pending("build:a".into(), job);

        let busy = [busy_worker("w2", Some(&holds_inputs), 5)];
        assert_eq!(
            take_build(&mut tracker, "w1", None, &busy, &InstanceContext::default()).as_deref(),
            Some("build:a")
        );
    }

    #[test]
    fn chain_step_does_not_wait_for_worker_with_more_inputs() {
        let mut tracker = JobTracker::new();
        let (job, holds_inputs) = build_with_twenty_seconds_of_inputs(|build| {
            build.critical_path_seconds = 20.0;
            build.chain = ChainRank::of(20.0, 20.0, 200.0);
            assert!(build.chain.is_chain_step);
        });
        tracker.add_pending("build:a".into(), job);

        let busy = [busy_worker("w2", Some(&holds_inputs), 5)];
        assert_eq!(
            take_build(&mut tracker, "w1", None, &busy, &InstanceContext::default()).as_deref(),
            Some("build:a")
        );
    }

    #[test]
    fn a_build_ready_longer_than_the_wait_limit_is_taken() {
        let mut tracker = JobTracker::new();
        let waited = gradient_pool::score::weights::MAX_BUSY_WORKER_WAIT_SECONDS + 1;
        let (job, holds_inputs) = build_with_twenty_seconds_of_inputs(|build| {
            build.ready_at -= chrono::Duration::seconds(waited as i64);
        });
        tracker.add_pending("build:a".into(), job);

        let busy = [busy_worker("w2", Some(&holds_inputs), 5)];
        assert_eq!(
            take_build(&mut tracker, "w1", None, &busy, &InstanceContext::default()).as_deref(),
            Some("build:a")
        );
    }

    #[test]
    fn one_freed_slot_holds_back_one_build_only() {
        let mut tracker = JobTracker::new();
        let (job, holds_inputs) = build_with_twenty_seconds_of_inputs(|_| {});
        tracker.add_pending("build:a".into(), job.clone());
        tracker.add_pending("build:b".into(), job);
        let busy = [busy_worker("w2", Some(&holds_inputs), 5)];

        assert!(take_build(&mut tracker, "w1", None, &busy, &InstanceContext::default()).is_some());
        assert_eq!(
            take_build(&mut tracker, "w1", None, &busy, &InstanceContext::default()),
            None
        );
    }

    fn build_with_chain_rank(chain: ChainRank, waited_secs: i64) -> PendingJob {
        let PendingJob::Compute(mut build) = build_job(ProjectId::now_v7(), vec![]) else {
            unreachable!("build_job builds a build");
        };
        build.chain = chain;
        build.ready_at = gradient_types::now() - chrono::Duration::seconds(waited_secs);
        PendingJob::Compute(build)
    }

    #[test]
    fn chain_step_is_dispatched_before_leaf_builds() {
        let mut tracker = JobTracker::new();
        for leaf in 0..200 {
            tracker.add_pending(
                format!("build:leaf{leaf}"),
                build_with_chain_rank(ChainRank::of(3.0, 2500.0, 2500.0), 60),
            );
        }
        tracker.add_pending(
            "build:chain".into(),
            build_with_chain_rank(ChainRank::of(2500.0, 2500.0, 2500.0), 0),
        );

        assert_eq!(
            take_build(&mut tracker, "w1", None, &[], &InstanceContext::default()).as_deref(),
            Some("build:chain")
        );
    }

    #[test]
    fn a_worker_takes_the_builds_the_better_worker_has_no_slot_for() {
        let mut tracker = JobTracker::new();
        tracker.add_pending("build:a".into(), build_with_large_inputs());
        tracker.add_pending("build:b".into(), build_with_large_inputs());
        let holds_inputs = WorkerStorePathBloomFilter::from_store_path_hash_parts(&INPUT_HASHES);
        let better = [higher_scoring_worker("w2", Some(&holds_inputs), 1)];

        let first = take_build(
            &mut tracker,
            "w1",
            None,
            &better,
            &InstanceContext::default(),
        );
        assert!(first.is_some());
        assert_eq!(
            take_build(
                &mut tracker,
                "w1",
                None,
                &better,
                &InstanceContext::default()
            ),
            None
        );
    }

    fn connect_build_workers(tracker: &mut JobTracker, worker_ids: &[&str]) {
        tracker.replace_connected_workers(
            worker_ids
                .iter()
                .map(|id| {
                    (
                        (*id).to_owned(),
                        ProjectAccess::AllProjects,
                        build_caps(&["x86_64-linux"], &[]),
                    )
                })
                .collect(),
        );
    }

    #[test]
    fn a_rejected_build_stays_with_its_only_capable_worker() {
        let mut tracker = JobTracker::new();
        connect_build_workers(&mut tracker, &["w1"]);
        tracker.add_pending("build:a".into(), build_with_large_inputs());
        take_build(&mut tracker, "w1", None, &[], &InstanceContext::default());
        tracker.record_rejection("w1", "build:a", Instant::now());
        tracker.release_to_pending("build:a");

        assert_eq!(
            take_build(&mut tracker, "w1", None, &[], &InstanceContext::default()).as_deref(),
            Some("build:a")
        );
    }

    #[test]
    fn build_with_one_worker_memory_returns_to_rejecting_worker() {
        let with_ram = |ram_total_mb| {
            let mut caps = build_caps(&["x86_64-linux"], &[]);
            caps.metrics = Some(gradient_pool::score::WorkerMetricsView {
                cpu_count: REFERENCE_CORES,
                ram_total_mb,
                ..Default::default()
            });
            caps
        };
        let mut tracker = JobTracker::new();
        tracker.replace_connected_workers(vec![
            (
                "large".into(),
                ProjectAccess::AllProjects,
                with_ram(256_000),
            ),
            ("small".into(), ProjectAccess::AllProjects, with_ram(32_000)),
        ]);
        let mut job = build_with_large_inputs();
        let PendingJob::Compute(build) = &mut job else {
            unreachable!()
        };
        build.estimate = gradient_pool::estimate::BuildEstimate::fixed(Some(100_000), None, 1);
        tracker.add_pending("build:a".into(), job);
        let now = Instant::now();
        tracker.record_rejection("large", "build:a", now);

        assert!(tracker.rejected_job_ids("large", now).is_empty());
    }

    #[test]
    fn a_build_rejected_by_every_capable_worker_is_offered_again() {
        let mut tracker = JobTracker::new();
        connect_build_workers(&mut tracker, &["w1", "w2"]);
        tracker.add_pending("build:a".into(), build_with_large_inputs());
        for worker in ["w1", "w2"] {
            take_build(&mut tracker, worker, None, &[], &InstanceContext::default());
            tracker.record_rejection(worker, "build:a", Instant::now());
            tracker.release_to_pending("build:a");
        }

        assert_eq!(
            take_build(&mut tracker, "w1", None, &[], &InstanceContext::default()).as_deref(),
            Some("build:a")
        );
    }

    #[test]
    fn a_rejected_build_goes_to_another_worker_until_the_rejection_expires() {
        let mut tracker = JobTracker::new();
        connect_build_workers(&mut tracker, &["w1", "w2"]);
        tracker.add_pending("build:a".into(), build_with_large_inputs());
        assert_eq!(
            take_build(&mut tracker, "w1", None, &[], &InstanceContext::default()).as_deref(),
            Some("build:a")
        );

        let rejected_at = Instant::now();
        tracker.record_rejection("w1", "build:a", rejected_at);
        tracker.release_to_pending("build:a");

        assert_eq!(
            take_build(&mut tracker, "w1", None, &[], &InstanceContext::default()),
            None
        );
        assert_eq!(
            take_build(&mut tracker, "w2", None, &[], &InstanceContext::default()).as_deref(),
            Some("build:a")
        );
        assert!(
            tracker
                .rejected_job_ids("w1", rejected_at + REJECTION_HOLD_DURATION)
                .is_empty()
        );
    }

    fn add_build(tracker: &mut JobTracker, job: PendingJob) -> String {
        let job_id = job.job_key();
        tracker.add_pending(job_id.clone(), job);
        job_id
    }

    #[test]
    fn the_eligible_count_follows_enqueue_assign_and_requeue() {
        let project = ProjectId::now_v7();
        let w1_access = ProjectAccess::OnlyListedProjects(HashSet::from([project]));
        let x86 = build_caps(&["x86_64-linux"], &[]);
        let mut tracker = JobTracker::new();
        tracker.replace_connected_workers(vec![
            ("w1".into(), w1_access.clone(), x86.clone()),
            (
                "w2".into(),
                ProjectAccess::AllProjects,
                build_caps(&["aarch64-linux"], &[]),
            ),
        ]);
        for _ in 0..3 {
            add_build(
                &mut tracker,
                build_job_arch(project, vec![], "x86_64-linux", vec![]),
            );
        }
        add_build(
            &mut tracker,
            build_job_arch(project, vec![], "aarch64-linux", vec![]),
        );

        assert_eq!(tracker.count_eligible_queued_jobs("w1", &JobKind::Build), 3);
        assert_eq!(tracker.count_eligible_queued_jobs("w2", &JobKind::Build), 1);

        let policy = gradient_pool::score::policy_for(gradient_types::ScoringPolicy::ResourceAware);
        let assigned = tracker
            .take_best_of_kind(
                "w1",
                &w1_access,
                Some(&x86),
                None,
                &JobKind::Build,
                &*policy,
                &InstanceContext::default(),
                &[],
                &[],
            )
            .expect("w1 takes an x86 build")
            .job_id()
            .to_owned();
        assert_eq!(tracker.count_eligible_queued_jobs("w1", &JobKind::Build), 2);

        tracker.release_to_pending(&assigned);
        assert_eq!(tracker.count_eligible_queued_jobs("w1", &JobKind::Build), 3);

        add_build(
            &mut tracker,
            build_job_arch(ProjectId::now_v7(), vec![], "x86_64-linux", vec![]),
        );
        assert_eq!(tracker.count_eligible_queued_jobs("w1", &JobKind::Build), 3);
        assert_eq!(tracker.count_eligible_queued_jobs("w1", &JobKind::Flake), 0);
    }

    #[test]
    fn a_changed_capability_recounts_only_that_worker() {
        let project = ProjectId::now_v7();
        let worker = |id: &str, features: &[&str]| {
            (
                id.to_owned(),
                ProjectAccess::AllProjects,
                build_caps(&["x86_64-linux"], features),
            )
        };
        let mut tracker = JobTracker::new();
        tracker.replace_connected_workers(vec![worker("w1", &[]), worker("w2", &[])]);
        add_build(
            &mut tracker,
            build_job_arch(project, vec![], "x86_64-linux", vec![]),
        );
        add_build(
            &mut tracker,
            build_job_arch(project, vec![], "x86_64-linux", vec!["kvm".into()]),
        );
        assert_eq!(tracker.count_eligible_queued_jobs("w1", &JobKind::Build), 1);

        tracker.replace_connected_workers(vec![worker("w1", &["kvm"]), worker("w2", &[])]);

        assert_eq!(tracker.count_eligible_queued_jobs("w1", &JobKind::Build), 2);
        assert_eq!(tracker.count_eligible_queued_jobs("w2", &JobKind::Build), 1);

        tracker.replace_connected_workers(vec![worker("w2", &[])]);
        assert_eq!(tracker.count_eligible_queued_jobs("w1", &JobKind::Build), 0);
    }

    #[test]
    fn job_holder_reports_asking_worker_other_worker_queue_or_unknown() {
        let held = |job: Option<PendingJob>| AwaitingReclaim {
            worker: "w1".into(),
            assignment_id: DispatchedJobId::now_v7(),
            job,
            deadline: Instant::now(),
            observed_peak_ram_mb: None,
            cluster_attempt_id: None,
        };
        let job = eval_job(ProjectId::now_v7());
        let running_assignment = DispatchedJobId::now_v7();
        let mut tracker = JobTracker::new();
        tracker.insert_pending_job("queued".into(), job.clone());
        tracker.restore_active(
            "w1",
            Reattached::single("running".into(), running_assignment, job.clone()),
        );
        assert!(matches!(
            tracker.job_holder("w1", "running"),
            JobHolderAnswer::AskingWorker { assignment_id, .. }
                if assignment_id == running_assignment
        ));
        tracker
            .awaiting_reclaim
            .insert("held".into(), held(Some(job)));
        tracker
            .awaiting_reclaim
            .insert("held-after-restart".into(), held(None));

        let holders = |worker: &str| {
            [
                "running",
                "held",
                "held-after-restart",
                "queued",
                "not-tracked",
            ]
            .map(|key| match tracker.job_holder(worker, key) {
                JobHolderAnswer::AskingWorker { .. } => "asking worker",
                JobHolderAnswer::NotHolder => "not holder",
                JobHolderAnswer::UnknownHolder => "unknown",
            })
        };
        assert_eq!(
            holders("w1"),
            [
                "asking worker",
                "asking worker",
                "unknown",
                "not holder",
                "unknown"
            ]
        );
        assert_eq!(
            holders("w2"),
            [
                "not holder",
                "not holder",
                "not holder",
                "not holder",
                "unknown"
            ]
        );
    }
}
