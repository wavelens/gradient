/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod client;
pub mod server;

pub use crate::types::{
    AssignmentId, BuildFailureKind, BuildJob, BuildMetrics, BuildOutput, BuildProduct,
    BuildProgressPhase, BuildRequirement, BuildSpec, BuildSpecKind, BuildStage, BumpedInputWire,
    CacheInfo, CachedPath, ClusterAddress, ClusterMembership, ClusterPeer, CredentialKind,
    DerivationOutput, DiscoveredDerivation, EvalAttrCost, EvalCachePullOutcome, EvalMessageLevel,
    EvalProgress, EvalSetCost, EvalShard, EvalShardOutcome, EvalShardSpec, EvalStatsReport,
    EvalSubtreeCost, FinishedShard, FlakeInputOverride, FlakeInputSourceWire, FlakeJob,
    FlakeOutputNode, FlakeSource, FlakeStep, GitServerSshHostKey, GitSshHostKeyObservation,
    GradientCapabilities, GuestChannelKind, HttpsGitCredential, InputFetch, InputFetchState,
    InputUpdateSpec, Job, JobKind, JobPhase, JobPhaseSpan, JobUpdateKind, NixChannelInput,
    NixChannelInputPinned, NixChannelPin, QueryMode, Realisation, RequiredPath, RunningAssignment,
    VmStateKind, WorkerReportAssignment,
};
pub use crate::types::{
    CompletedMultipart, GrantTarget, NarUploadMetadata, PresignedMultipart, SegmentFetch,
    SegmentSource, UploadMetadata, UploadObject, UploadOutcome,
};
pub use crate::types::{
    DeviceClass, DeviceRequest, DeviceRequestError, ExecAllow, ExecDefaults, ExecInventory,
    ExecJob, ExecLimits, ExecRequirement, ExecSpec, JobContext, Phase, RepositoryCommit, SopsFile,
    exec_image_attr,
};
pub use client::ClientMessage;
pub use server::{FailedPeer, ServerMessage};

use crate::codec::{Proto, max};

pub const PROTO_VERSIONS: std::ops::RangeInclusive<u16> =
    max(ClientMessage::OLDEST, ServerMessage::OLDEST)
        ..=max(ClientMessage::NEWEST, ServerMessage::NEWEST);

pub const GUEST_CHANNEL_CHUNK: usize = 32 * 1024;

pub const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

pub const WORKER_LOCAL_STORE_BLOOM_FILTER_REBUILD_AND_RESEND_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(60 * 60);

pub const EVAL_PROGRESS_RESEND_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

pub use crate::constants::{NAR_ZSTD_LEVEL, PRESIGN_TTL};

pub const TRANSFER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

pub const SMALL_UPLOAD_BYTES: u64 = 1024 * 1024;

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

// The server must give up and reply `CacheError` while the worker is still listening. A slow query
// would otherwise read as a silent miss.
const _: () = assert!(CACHE_QUERY_BUDGET.as_secs() < CACHE_QUERY_TIMEOUT.as_secs());
