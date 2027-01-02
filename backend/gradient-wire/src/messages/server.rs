/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use bytes::Bytes;
use gradient_secret::{SecretBytes, SecretString};

use crate::codec::Proto;
use crate::types::{
    BuildSpec, CachedPath, ClusterAddress, ClusterMembership, ClusterPeer, CompressedNar,
    CredentialKind, CredentialScope, EvalCachePullOutcome, EvalShardOutcome, GitServerSshHostKey,
    GradientCapabilities, GrantTarget, GuestChannelKind, HttpsGitCredential, ImportOutcome,
    InputOutcome, Job, JobKind, JobSizeTotals, JobTotals, UploadOutcome, WarmGuests, WorkerAnswer,
};

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct FailedPeer {
    pub peer_id: String,
    pub reason: String,
}

#[derive(Proto, Debug, Clone, PartialEq)]
#[proto(oldest = 66)]
#[allow(
    clippy::large_enum_variant,
    reason = "AssignJob is a common server message. Boxing its job can only move the allocation."
)]
pub enum ServerMessage {
    AuthChallenge {
        peers: Vec<String>,
    },

    InitAck {
        capabilities: GradientCapabilities,
        authorized_peers: Vec<String>,
        failed_peers: Vec<FailedPeer>,
        #[proto(67)]
        user_url_destination_allowlist: Vec<String>,
    },

    AuthUpdate {
        authorized_peers: Vec<String>,
        failed_peers: Vec<FailedPeer>,
    },

    Reject {
        code: u16,
        reason: String,
    },

    Error {
        code: u16,
        message: String,
    },

    Draining,

    AssignJob {
        job_id: String,
        assignment_id: String,
        job: Job,
        cluster: Option<Box<ClusterMembership>>,
        ssh_key: Option<SecretString>,
        ssh_host_keys: Vec<GitServerSshHostKey>,
        https_git_credentials: Vec<HttpsGitCredential>,
        #[proto(75, default)]
        uncommitted_input_paths: Vec<String>,
        #[proto(78, default)]
        git_credential_scope: Option<CredentialScope>,
    },

    AbortJob {
        job_id: String,
        reason: String,
    },

    StartCluster {
        attempt: String,
        roster: Vec<ClusterPeer>,
    },

    ClusterSignal {
        attempt: String,
        from: ClusterAddress,
        payload: Bytes,
    },

    AbortCluster {
        attempt: String,
        reason: String,
    },

    Credential {
        kind: CredentialKind,
        data: SecretBytes,
    },

    NarPush {
        job_id: String,
        store_path: String,
        data: Bytes,
        offset: u64,
        is_final: bool,
    },

    /// No `NarPush` chunk is following for this path. The worker must resolve any waiter for
    /// `(job_id, store_path)` with this `reason` instead of waiting for `is_final`.
    NarUnavailable {
        job_id: String,
        store_path: String,
        reason: String,
    },

    NarAbort {
        job_id: String,
        store_path: String,
        reason: String,
    },

    NarStreamHeader {
        job_id: String,
        store_path: String,
        total_bytes: u64,
        stream_token: String,
    },

    EvalCachePullResult {
        job_id: String,
        outcome: EvalCachePullOutcome,
    },

    EvalCacheChunk {
        job_id: String,
        data: Bytes,
        offset: u64,
        is_final: bool,
    },

    CacheStatus {
        query_id: String,
        cached: Vec<CachedPath>,
    },

    KnownDerivations {
        query_id: String,
        known: Vec<String>,
    },

    /// The worker must treat this as a retryable transport failure, never as missing inputs. A
    /// server-side hiccup can then never poison a build.
    CacheError {
        query_id: String,
        message: String,
        #[proto(78, default)]
        answer_too_large: bool,
    },

    UploadGrant {
        request_id: u64,
        target: GrantTarget,
    },
    UploadCommitted {
        request_id: u64,
        outcome: UploadOutcome,
    },
    Authenticate {
        worker_id: String,
        tokens: Vec<(String, SecretString)>,
    },

    ImportResult {
        job_id: String,
        request_id: String,
        outcome: ImportOutcome,
    },

    InputResult {
        job_id: String,
        request_id: String,
        outcome: InputOutcome,
    },

    FetchInput {
        fetch_id: String,
        project: String,
        request: String,
        ssh_key: Option<SecretString>,
        #[proto(63, default)]
        ssh_host_keys: Vec<GitServerSshHostKey>,
        #[proto(65, default)]
        https_git_credentials: Vec<HttpsGitCredential>,
        #[proto(71, default)]
        needs_pure_eval_off: bool,
        #[proto(78, default)]
        hide_other_evaluations: bool,
        #[proto(80, default)]
        ssh_key_scope: Option<CredentialScope>,
    },

    InputProgress {
        job_id: String,
        request_id: String,
        bytes_done: u64,
        bytes_total: Option<u64>,
    },

    EvalShardReply {
        job_id: String,
        outcome: EvalShardOutcome,
    },

    #[proto(43)]
    PreWarmVms {
        count: u32,
        #[proto(54, default)]
        sizes: Vec<WarmGuests>,
    },

    #[proto(44)]
    OpenGuestChannel {
        job_id: String,
        channel_id: u64,
        kind: GuestChannelKind,
        #[proto(60, default)]
        max_unread_output_bytes: Option<u64>,
    },

    #[proto(44)]
    GuestChannelData {
        channel_id: u64,
        data: Vec<u8>,
    },

    #[proto(44)]
    CloseGuestChannel {
        channel_id: u64,
    },

    #[proto(44)]
    GuestChannelResize {
        channel_id: u64,
        cols: u16,
        rows: u16,
    },

    #[proto(52)]
    ExecKeepVmRunning {
        job_id: String,
        keep_vm_running: bool,
    },

    #[proto(60)]
    GuestChannelTotalOutputBytesRead {
        channel_id: u64,
        total: u64,
    },

    #[proto(62)]
    DrainCancelled,

    #[proto(75)]
    JobDemand {
        kind: JobKind,
        ready: u32,
    },

    #[proto(75)]
    NarBatch {
        job_id: String,
        nars: Vec<CompressedNar>,
        #[proto(80, default)]
        request_id: u64,
    },

    /// Builds that still run or upload when the server saves their inputs need this message. The
    /// server saves completed builds together with their inputs and compares the input hashes.
    /// Servers below protocol 80 leave that comparison to the worker.
    #[proto(75)]
    InputsCommitted {
        job_id: String,
        paths: Vec<CachedPath>,
    },

    #[proto(75)]
    UploadPathResults {
        request_id: u64,
        rejected: Vec<(String, String)>,
    },

    #[proto(76)]
    StopJobAtPhaseEnd {
        job_id: String,
    },

    #[proto(79)]
    WorkerDecision {
        answers: Vec<(String, WorkerAnswer)>,
    },

    #[proto(79)]
    QueuedAndRunningWork {
        queued: Vec<(String, JobTotals)>,
        running: Vec<(String, JobTotals)>,
        #[proto(81, default)]
        queued_by_job_size: Vec<JobSizeTotals>,
    },

    #[proto(80)]
    SetJobLogPaused {
        job_id: String,
        hold_logs_back: bool,
    },

    #[proto(80)]
    JobUpdateAcknowledged {
        job_id: String,
        update_number: u64,
    },

    #[proto(80)]
    DownloadPendingInputs {
        download_id: String,
        build: BuildSpec,
        pending_input_paths: Vec<String>,
    },
}

impl ServerMessage {
    pub fn job_id(&self) -> Option<&str> {
        match self {
            ServerMessage::AssignJob { job_id, .. }
            | ServerMessage::AbortJob { job_id, .. }
            | ServerMessage::NarPush { job_id, .. }
            | ServerMessage::NarBatch { job_id, .. }
            | ServerMessage::InputsCommitted { job_id, .. }
            | ServerMessage::NarUnavailable { job_id, .. }
            | ServerMessage::NarAbort { job_id, .. }
            | ServerMessage::NarStreamHeader { job_id, .. }
            | ServerMessage::EvalCachePullResult { job_id, .. }
            | ServerMessage::EvalCacheChunk { job_id, .. }
            | ServerMessage::ImportResult { job_id, .. }
            | ServerMessage::InputResult { job_id, .. }
            | ServerMessage::InputProgress { job_id, .. }
            | ServerMessage::EvalShardReply { job_id, .. }
            | ServerMessage::OpenGuestChannel { job_id, .. }
            | ServerMessage::ExecKeepVmRunning { job_id, .. }
            | ServerMessage::StopJobAtPhaseEnd { job_id }
            | ServerMessage::JobUpdateAcknowledged { job_id, .. }
            | ServerMessage::SetJobLogPaused { job_id, .. } => Some(job_id),
            _ => None,
        }
    }

    pub fn variant_name(&self) -> &'static str {
        match self {
            ServerMessage::AuthChallenge { .. } => "AuthChallenge",
            ServerMessage::InitAck { .. } => "InitAck",
            ServerMessage::AuthUpdate { .. } => "AuthUpdate",
            ServerMessage::Reject { .. } => "Reject",
            ServerMessage::Error { .. } => "Error",
            ServerMessage::Draining => "Draining",
            ServerMessage::JobDemand { .. } => "JobDemand",
            ServerMessage::AssignJob { .. } => "AssignJob",
            ServerMessage::AbortJob { .. } => "AbortJob",
            ServerMessage::StartCluster { .. } => "StartCluster",
            ServerMessage::ClusterSignal { .. } => "ClusterSignal",
            ServerMessage::AbortCluster { .. } => "AbortCluster",
            ServerMessage::Credential { .. } => "Credential",
            ServerMessage::NarPush { .. } => "NarPush",
            ServerMessage::NarUnavailable { .. } => "NarUnavailable",
            ServerMessage::NarAbort { .. } => "NarAbort",
            ServerMessage::NarStreamHeader { .. } => "NarStreamHeader",
            ServerMessage::EvalCachePullResult { .. } => "EvalCachePullResult",
            ServerMessage::EvalCacheChunk { .. } => "EvalCacheChunk",
            ServerMessage::CacheStatus { .. } => "CacheStatus",
            ServerMessage::KnownDerivations { .. } => "KnownDerivations",
            ServerMessage::CacheError { .. } => "CacheError",
            ServerMessage::UploadGrant { .. } => "UploadGrant",
            ServerMessage::UploadCommitted { .. } => "UploadCommitted",
            ServerMessage::Authenticate { .. } => "Authenticate",
            ServerMessage::ImportResult { .. } => "ImportResult",
            ServerMessage::InputResult { .. } => "InputResult",
            ServerMessage::FetchInput { .. } => "FetchInput",
            ServerMessage::InputProgress { .. } => "InputProgress",
            ServerMessage::EvalShardReply { .. } => "EvalShardReply",
            ServerMessage::PreWarmVms { .. } => "PreWarmVms",
            ServerMessage::OpenGuestChannel { .. } => "OpenGuestChannel",
            ServerMessage::GuestChannelData { .. } => "GuestChannelData",
            ServerMessage::CloseGuestChannel { .. } => "CloseGuestChannel",
            ServerMessage::GuestChannelResize { .. } => "GuestChannelResize",
            ServerMessage::ExecKeepVmRunning { .. } => "ExecKeepVmRunning",
            ServerMessage::StopJobAtPhaseEnd { .. } => "StopJobAtPhaseEnd",
            ServerMessage::SetJobLogPaused { .. } => "SetJobLogPaused",
            ServerMessage::JobUpdateAcknowledged { .. } => "JobUpdateAcknowledged",
            ServerMessage::GuestChannelTotalOutputBytesRead { .. } => {
                "GuestChannelTotalOutputBytesRead"
            }
            ServerMessage::DrainCancelled => "DrainCancelled",
            ServerMessage::NarBatch { .. } => "NarBatch",
            ServerMessage::InputsCommitted { .. } => "InputsCommitted",
            ServerMessage::UploadPathResults { .. } => "UploadPathResults",
            ServerMessage::WorkerDecision { .. } => "WorkerDecision",
            ServerMessage::QueuedAndRunningWork { .. } => "QueuedAndRunningWork",
            ServerMessage::DownloadPendingInputs { .. } => "DownloadPendingInputs",
        }
    }

    pub fn carries_secret(&self) -> bool {
        match self {
            ServerMessage::Authenticate { .. }
            | ServerMessage::Credential { .. }
            | ServerMessage::GuestChannelData { .. } => true,
            ServerMessage::WorkerDecision { answers } => answers.iter().any(|(_, answer)| {
                matches!(
                    answer,
                    WorkerAnswer::Accepted {
                        sign_in_token: Some(_)
                    }
                )
            }),
            ServerMessage::AssignJob {
                ssh_key,
                https_git_credentials,
                ..
            }
            | ServerMessage::FetchInput {
                ssh_key,
                https_git_credentials,
                ..
            } => ssh_key.is_some() || !https_git_credentials.is_empty(),
            _ => false,
        }
    }
}

#[cfg(test)]
mod job_id_tests {
    use super::*;

    #[test]
    fn an_import_result_names_its_job() {
        let m = ServerMessage::ImportResult {
            job_id: "j".into(),
            request_id: "r".into(),
            outcome: ImportOutcome::Completed {
                realisations: Vec::new(),
            },
        };
        assert_eq!(m.job_id(), Some("j"));
        assert_eq!(m.variant_name(), "ImportResult");
    }
}
