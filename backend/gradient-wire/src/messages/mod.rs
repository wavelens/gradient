/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod client;
pub mod server;

pub use crate::types::{
    AssignmentId, BuildFailureKind, BuildJob, BuildMetrics, BuildOutput, BuildProduct,
    BuildProgressPhase, BuildRequirement, BuildSpec, BuildSpecKind, BuildStage, BuildUsageSample,
    BumpedInputWire, CacheInfo, CachedPath, ClusterAddress, ClusterMembership, ClusterPeer,
    CompressedNar, ComputeJob, ComputeStep, CredentialKind, DerivationOutput, DiscoveredDerivation,
    EvalAttrCost, EvalCachePullOutcome, EvalMessageLevel, EvalProgress, EvalSetCost, EvalShard,
    EvalShardOutcome, EvalShardSpec, EvalStatsReport, EvalSubtreeCost, FileHash, FinishedShard,
    FlakeInputOverride, FlakeInputSourceWire, FlakeJob, FlakeOutputNode, FlakeSource, FlakeStep,
    GitServerSshHostKey, GitSshHostKeyObservation, GradientCapabilities, GuestChannelKind,
    HashAlgorithm, HashValue, HttpsGitCredential, InputFetch, InputFetchState, InputUpdateSpec,
    Job, JobKind, JobPhase, JobPhaseSpan, JobUpdateKind, NixChannelInput, NixChannelInputPinned,
    NixChannelPin, OutputPathHashes, QueryMode, Realisation, RequiredPath, ResourceUsageSegment,
    RunningAssignment, StepResult, VmStateKind, WorkerReportAssignment,
};
pub use crate::types::{
    CompletedMultipart, GrantTarget, NarUploadMetadata, PresignedMultipart, SegmentFetch,
    SegmentSource, UploadMetadata, UploadObject, UploadOutcome, UploadedNar,
};
pub use crate::types::{
    DeviceClass, DeviceRequest, DeviceRequestError, ExecAllow, ExecDefaults, ExecInventory,
    ExecJob, ExecLimits, ExecRequirement, ExecSpec, JobContext, Phase, RepositoryCommit, SopsFile,
    exec_image_attr,
};
pub use crate::types::{JobSizeTotals, JobTotals, VmKind, WorkerAnswer, WorkerListEntry};
pub use client::ClientMessage;
pub use server::{FailedPeer, ServerMessage};

use crate::codec::{Proto, max};

pub const PROTO_VERSIONS: std::ops::RangeInclusive<u16> =
    max(ClientMessage::OLDEST, ServerMessage::OLDEST)
        ..=max(
            max(ClientMessage::NEWEST, ServerMessage::NEWEST),
            MIN_WORKER_PROTO_VERSION_ALL_TOKENS,
        );

// Keep support through Gradient 2.2 for the oldest protocol version of Gradient 2.1 workers.
pub const MIN_WORKER_PROTO_VERSION: u16 = 67;

const _: () = assert!(*PROTO_VERSIONS.start() <= MIN_WORKER_PROTO_VERSION);

pub const MIN_WORKER_PROTO_VERSION_ALL_TOKENS: u16 = 78;

pub const GUEST_CHANNEL_CHUNK: usize = 32 * 1024;

pub const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

pub const WORKER_LOCAL_STORE_BLOOM_FILTER_REBUILD_AND_RESEND_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(60 * 60);

pub const EVAL_PROGRESS_RESEND_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

pub use crate::constants::{NAR_ZSTD_LEVEL, PRESIGN_TTL};

pub const TRANSFER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

pub const SMALL_UPLOAD_BYTES: u64 = 1024 * 1024;

pub const CACHE_FULL_REPORT_SINCE: u16 = 74;

pub const JOB_LIMITS_SINCE: u16 = 75;

pub const STOP_JOB_AT_PHASE_END_SINCE: u16 = 76;

pub const HIDE_OTHER_EVAL_STORE_PATHS_SINCE: u16 = 78;

pub const JOB_COMPUTE_SINCE: u16 = 78;

pub const JOB_PROXY_WORKERS_TOTALS_SINCE: u16 = 79;

pub const SBOM_COLLECTION_SINCE: u16 = 80;

pub const PAUSE_JOB_LOG_SINCE: u16 = 80;

pub const NUMBERED_JOB_UPDATE_ACKNOWLEDGED_SINCE: u16 = 80;

pub const SAVED_ENTRY_POINT_SHORT_FORM_SINCE: u16 = 80;

pub const UNCOMMITTED_INPUTS_SINCE: u16 = 80;

pub const EARLY_INPUT_DOWNLOADS_SINCE: u16 = 80;

pub const NAR_BATCH_REQUEST_NUMBER_SINCE: u16 = 80;

pub const MAX_PROTO_BATCH_BYTES: usize = 4 * 1024 * 1024;

pub const MAX_NAR_SIZE_IN_MULTI_NAR: u64 = 1024 * 1024;

pub fn chunk_by_encoded_size<T>(
    items: Vec<T>,
    budget: usize,
    encoded_size: impl Fn(&T) -> usize,
) -> Vec<Vec<T>> {
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut used = 0usize;
    for item in items {
        let size = encoded_size(&item);
        if !current.is_empty() && used.saturating_add(size) > budget {
            chunks.push(std::mem::take(&mut current));
            used = 0;
        }
        current.push(item);
        used = used.saturating_add(size);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

pub fn is_small_upload(size: u64) -> bool {
    size <= SMALL_UPLOAD_BYTES
}

pub const SMALL_UPLOADS_IN_FLIGHT: usize = 128;

pub const CACHE_QUERY_BUDGET: std::time::Duration = std::time::Duration::from_secs(45);

pub const CACHE_QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(75);

/// A whole evaluation's path set is serialising into a multi-MB request with a larger reply. Both
/// peers are then holding a write the socket cannot absorb, and the connection is deadlocking until
/// a send timeout. Chunking is keeping every request and its reply inside
/// [`crate::session::frame::SAFE_INFLIGHT_MESSAGE_SIZE`].
pub const CACHE_QUERY_MAX_PATHS: usize = 1_000;

pub const CACHE_QUERY_WINDOW: usize = 4;

/// The maximum number of evaluation results per job that a worker can send without an acknowledgement from the server.
pub const EVAL_RESULT_WINDOW: usize = 128;

pub const MAX_UNSAVED_EVAL_RESULT_BYTES: usize = 256 * 1024 * 1024;

// The server must give up and reply `CacheError` while the worker is still listening. A slow query
// would otherwise read as a silent miss.
const _: () = assert!(CACHE_QUERY_BUDGET.as_secs() < CACHE_QUERY_TIMEOUT.as_secs());
