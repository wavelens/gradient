/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use bytes::Bytes;
use gradient_secret::SecretString;

use crate::codec::Proto;
use crate::exec::ExecMetrics;
use crate::types::{
    BuildFailureKind, BuildMetrics, BuildProgressPhase, BuildUsageSample, ClusterAddress,
    EvalMessageLevel, EvalProgress, EvalShardSpec, ExecInventory, FinishedShard,
    GitSshHostKeyObservation, GradientCapabilities, InputOutcome, JobKind, JobPhaseSpan,
    JobUpdateKind, QueryMode, RunningAssignment, UploadMetadata, UploadObject, UploadedNar, VmKind,
    VmStateKind, WorkerDiskSpace, WorkerListEntry, WorkerReportAssignment,
};

#[derive(Proto, Debug, Clone, PartialEq)]
#[proto(oldest = 66)]
pub enum ClientMessage {
    InitConnection {
        capabilities: GradientCapabilities,
        id: String,
    },

    AuthResponse {
        tokens: Vec<(String, SecretString)>,
    },

    ReauthRequest,

    Reject {
        code: u16,
        reason: String,
    },

    WorkerCapabilities {
        architectures: Vec<String>,
        system_features: Vec<String>,
        max_concurrent_builds: u32,
        cpu_count: u32,
        ram_total_mb: u64,
        cpu_core_score: u32,
        zone: Option<String>,
        endpoint: Option<String>,
        build_cores: Option<u32>,
        #[proto(43, default)]
        exec: Option<Box<ExecInventory>>,
    },

    WorkerMetrics {
        cpu_usage_pct: f32,
        ram_free_mb: u64,
        disk_speed_mbps: Option<f32>,
        upload_speed_mbps: Option<f32>,
        download_speed_mbps: Option<f32>,
        build_peak_ram_mb: Option<Vec<(String, u64)>>,
        #[proto(42, default)]
        lifetime_left_secs: Option<u64>,
        #[proto(43, default)]
        exec: Option<Box<ExecInventory>>,
        #[proto(76, default)]
        running_build_cpu_ram_samples: Option<Vec<BuildUsageSample>>,
        #[proto(78, default)]
        disk_space: Option<WorkerDiskSpace>,
    },

    AssignJobResponse {
        job_id: String,
        accepted: bool,
        reason: Option<String>,
        #[proto(49, default)]
        endpoint: Option<String>,
        #[proto(75, default)]
        job_limit_exceeded: bool,
    },

    JobUpdate {
        job_id: String,
        assignment_id: String,
        update: JobUpdateKind,
        #[proto(80, default)]
        update_number: u64,
    },

    #[proto(removed(78..80, Option<u32>))]
    JobCompleted {
        job_id: String,
        assignment_id: String,
        spans: Vec<JobPhaseSpan>,
        elapsed_ms: u64,
    },

    JobFailed {
        job_id: String,
        assignment_id: String,
        error: String,
        kind: BuildFailureKind,
        missing_paths: Vec<String>,
        spans: Vec<JobPhaseSpan>,
        elapsed_ms: u64,
        metrics: Option<BuildMetrics>,
    },

    Draining,

    BuildProgress {
        job_id: String,
        assignment_id: String,
        build_id: String,
        phase: BuildProgressPhase,
        bytes_done: u64,
        bytes_total: Option<u64>,
        paths_done: u32,
        paths_total: Option<u32>,
    },

    EvalProgress {
        job_id: String,
        assignment_id: String,
        progress: EvalProgress,
    },

    LogChunk {
        job_id: String,
        data: Bytes,
    },

    NarRequest {
        job_id: String,
        paths: Vec<String>,
    },

    NarRequestResume {
        job_id: String,
        store_path: String,
        received_bytes: u64,
        stream_token: String,
    },

    EvalCachePull {
        job_id: String,
        fingerprint: String,
        applied: Vec<String>,
    },

    RequestJob {
        kind: JobKind,
    },

    ClusterSignal {
        attempt: String,
        to: Option<ClusterAddress>,
        payload: Bytes,
    },

    CacheQuery {
        job_id: String,
        /// The server is echoing this id in its `CacheStatus` or `CacheError` reply. Concurrent or
        /// retried queries under one `job_id` can never steal each other's answer.
        query_id: String,
        paths: Vec<String>,
        mode: QueryMode,
        nar_sizes: Vec<Option<u64>>,
        /// Only an external query can consult the upstream caches, and only for the one path named.
        /// A build's inputs are in our cache or the build is failing with `InputsUnavailable`.
        /// Putting them there is a Substitute's job.
        external: bool,
    },

    EvalMessage {
        job_id: String,
        level: EvalMessageLevel,
        source: String,
        message: String,
    },

    QueryKnownDerivations {
        job_id: String,
        query_id: String,
        drv_paths: Vec<String>,
        #[proto(80, default)]
        entry_point_attributes: Vec<String>,
    },

    UploadRequest {
        job_id: String,
        #[proto(80, default)]
        assignment_id: String,
        #[proto(80, default)]
        built_before_input_confirmation: bool,
        request_id: u64,
        object: UploadObject,
        size: u64,
    },
    UploadChunk {
        request_id: u64,
        data: Bytes,
        offset: u64,
        is_final: bool,
    },
    UploadFinished {
        request_id: u64,
        metadata: UploadMetadata,
    },
    UploadCancel {
        request_id: u64,
    },

    ImportRequest {
        job_id: String,
        request_id: String,
        drv_paths: Vec<String>,
    },

    InputRequest {
        job_id: String,
        request_id: String,
        request: String,
    },

    InputFetched {
        fetch_id: String,
        outcome: InputOutcome,
    },

    InputFetchProgress {
        fetch_id: String,
        bytes_done: u64,
        bytes_total: Option<u64>,
    },

    EvalSourceReady {
        job_id: String,
        store_path: String,
        fingerprint: String,
    },

    EvalShardsPlanned {
        job_id: String,
        shards: Vec<EvalShardSpec>,
    },

    EvalShardRequest {
        job_id: String,
        have_source: bool,
        finished: Option<FinishedShard>,
        #[proto(55, default)]
        held: Vec<String>,
    },

    #[proto(42)]
    RunningJobs {
        assignments: Vec<RunningAssignment>,
    },

    #[proto(43)]
    JobPhase {
        job_id: String,
        name: String,
        payload: Vec<u8>,
        #[proto(76, default)]
        finish_on_abort: bool,
    },

    #[proto(44)]
    GuestChannelData {
        channel_id: u64,
        data: Vec<u8>,
    },

    #[proto(44)]
    CloseGuestChannel {
        channel_id: u64,
        exit_code: Option<i32>,
        message: Option<String>,
    },

    #[proto(46)]
    VmState {
        vm: String,
        state: VmStateKind,
        job_id: Option<String>,
    },

    #[proto(63)]
    SshHostKeyObservations {
        assignment: WorkerReportAssignment,
        observations: Vec<GitSshHostKeyObservation>,
    },

    #[proto(65)]
    WorkerLocalStoreBloomFilterChunk {
        bit_count: u64,
        probe_count: u8,
        offset: u64,
        bits: Bytes,
        is_final: bool,
    },

    #[proto(68)]
    ExecMetrics {
        job_id: String,
        metrics: ExecMetrics,
    },

    #[proto(75)]
    JobLimit {
        kind: JobKind,
        limit: u32,
    },

    #[proto(75)]
    NarBatchRequest {
        job_id: String,
        paths: Vec<String>,
        #[proto(80, default)]
        request_id: u64,
    },

    #[proto(75)]
    UploadOutputs {
        job_id: String,
        #[proto(80, default)]
        assignment_id: String,
        #[proto(80, default)]
        built_before_input_confirmation: bool,
        request_id: u64,
        nars: Vec<UploadedNar>,
    },

    #[proto(79)]
    SupportedVmKinds {
        kinds: Vec<VmKind>,
    },

    #[proto(79)]
    AddedWorkers {
        workers: Vec<WorkerListEntry>,
    },

    #[proto(80)]
    EarlyInputsDownloaded {
        download_id: String,
    },

    #[proto(80)]
    CancelNarTransfer {
        job_id: String,
        store_path: String,
    },

    #[proto(80)]
    EarlyInputsDropped {
        download_id: String,
    },
}

impl ClientMessage {
    pub fn job_id(&self) -> Option<&str> {
        match self {
            ClientMessage::AssignJobResponse { job_id, .. }
            | ClientMessage::JobUpdate { job_id, .. }
            | ClientMessage::JobCompleted { job_id, .. }
            | ClientMessage::JobFailed { job_id, .. }
            | ClientMessage::BuildProgress { job_id, .. }
            | ClientMessage::EvalProgress { job_id, .. }
            | ClientMessage::LogChunk { job_id, .. }
            | ClientMessage::NarRequest { job_id, .. }
            | ClientMessage::NarBatchRequest { job_id, .. }
            | ClientMessage::NarRequestResume { job_id, .. }
            | ClientMessage::CancelNarTransfer { job_id, .. }
            | ClientMessage::EvalCachePull { job_id, .. }
            | ClientMessage::CacheQuery { job_id, .. }
            | ClientMessage::EvalMessage { job_id, .. }
            | ClientMessage::QueryKnownDerivations { job_id, .. }
            | ClientMessage::UploadRequest { job_id, .. }
            | ClientMessage::UploadOutputs { job_id, .. }
            | ClientMessage::ImportRequest { job_id, .. }
            | ClientMessage::InputRequest { job_id, .. }
            | ClientMessage::EvalSourceReady { job_id, .. }
            | ClientMessage::EvalShardsPlanned { job_id, .. }
            | ClientMessage::EvalShardRequest { job_id, .. }
            | ClientMessage::JobPhase { job_id, .. }
            | ClientMessage::ExecMetrics { job_id, .. } => Some(job_id),
            ClientMessage::VmState { job_id, .. } => job_id.as_deref(),
            _ => None,
        }
    }

    pub fn variant_name(&self) -> &'static str {
        match self {
            ClientMessage::InitConnection { .. } => "InitConnection",
            ClientMessage::AuthResponse { .. } => "AuthResponse",
            ClientMessage::ReauthRequest => "ReauthRequest",
            ClientMessage::Reject { .. } => "Reject",
            ClientMessage::WorkerCapabilities { .. } => "WorkerCapabilities",
            ClientMessage::WorkerMetrics { .. } => "WorkerMetrics",
            ClientMessage::AssignJobResponse { .. } => "AssignJobResponse",
            ClientMessage::JobUpdate { .. } => "JobUpdate",
            ClientMessage::JobCompleted { .. } => "JobCompleted",
            ClientMessage::JobFailed { .. } => "JobFailed",
            ClientMessage::Draining => "Draining",
            ClientMessage::BuildProgress { .. } => "BuildProgress",
            ClientMessage::EvalProgress { .. } => "EvalProgress",
            ClientMessage::LogChunk { .. } => "LogChunk",
            ClientMessage::NarRequest { .. } => "NarRequest",
            ClientMessage::NarRequestResume { .. } => "NarRequestResume",
            ClientMessage::EvalCachePull { .. } => "EvalCachePull",
            ClientMessage::RequestJob { .. } => "RequestJob",
            ClientMessage::JobLimit { .. } => "JobLimit",
            ClientMessage::ClusterSignal { .. } => "ClusterSignal",
            ClientMessage::CacheQuery { .. } => "CacheQuery",
            ClientMessage::EvalMessage { .. } => "EvalMessage",
            ClientMessage::QueryKnownDerivations { .. } => "QueryKnownDerivations",
            ClientMessage::UploadRequest { .. } => "UploadRequest",
            ClientMessage::UploadChunk { .. } => "UploadChunk",
            ClientMessage::UploadFinished { .. } => "UploadFinished",
            ClientMessage::UploadCancel { .. } => "UploadCancel",
            ClientMessage::ImportRequest { .. } => "ImportRequest",
            ClientMessage::InputRequest { .. } => "InputRequest",
            ClientMessage::InputFetched { .. } => "InputFetched",
            ClientMessage::InputFetchProgress { .. } => "InputFetchProgress",
            ClientMessage::EvalSourceReady { .. } => "EvalSourceReady",
            ClientMessage::EvalShardsPlanned { .. } => "EvalShardsPlanned",
            ClientMessage::EvalShardRequest { .. } => "EvalShardRequest",
            ClientMessage::RunningJobs { .. } => "RunningJobs",
            ClientMessage::JobPhase { .. } => "JobPhase",
            ClientMessage::GuestChannelData { .. } => "GuestChannelData",
            ClientMessage::CloseGuestChannel { .. } => "CloseGuestChannel",
            ClientMessage::VmState { .. } => "VmState",
            ClientMessage::SshHostKeyObservations { .. } => "SshHostKeyObservations",
            ClientMessage::WorkerLocalStoreBloomFilterChunk { .. } => {
                "WorkerLocalStoreBloomFilterChunk"
            }
            ClientMessage::ExecMetrics { .. } => "ExecMetrics",
            ClientMessage::NarBatchRequest { .. } => "NarBatchRequest",
            ClientMessage::UploadOutputs { .. } => "UploadOutputs",
            ClientMessage::SupportedVmKinds { .. } => "SupportedVmKinds",
            ClientMessage::AddedWorkers { .. } => "AddedWorkers",
            ClientMessage::EarlyInputsDownloaded { .. } => "EarlyInputsDownloaded",
            ClientMessage::CancelNarTransfer { .. } => "CancelNarTransfer",
            ClientMessage::EarlyInputsDropped { .. } => "EarlyInputsDropped",
        }
    }

    pub fn carries_secret(&self) -> bool {
        matches!(
            self,
            ClientMessage::AuthResponse { .. } | ClientMessage::GuestChannelData { .. }
        )
    }
}

#[cfg(test)]
mod job_id_tests {
    use super::*;

    #[test]
    fn job_scoped_messages_name_their_job() {
        let m = ClientMessage::NarRequest {
            job_id: "j1".into(),
            paths: vec![],
        };
        assert_eq!(m.job_id(), Some("j1"));
        assert_eq!(ClientMessage::Draining.job_id(), None);

        let progress = ClientMessage::EvalProgress {
            job_id: "j".into(),
            assignment_id: "a".into(),
            progress: EvalProgress::Evaluating { thunks: 3 },
        };
        assert_eq!(progress.job_id(), Some("j"));
        assert_eq!(progress.variant_name(), "EvalProgress");

        let upload = ClientMessage::BuildProgress {
            job_id: "j".into(),
            assignment_id: "a".into(),
            build_id: "b".into(),
            phase: BuildProgressPhase::Upload,
            bytes_done: 1,
            bytes_total: Some(2),
            paths_done: 0,
            paths_total: Some(1),
        };
        assert_eq!(upload.job_id(), Some("j"));
        assert_eq!(upload.variant_name(), "BuildProgress");

        let import = ClientMessage::ImportRequest {
            job_id: "j".into(),
            request_id: "r".into(),
            drv_paths: vec![],
        };
        assert_eq!(import.job_id(), Some("j"));
        assert_eq!(import.variant_name(), "ImportRequest");
    }
}
