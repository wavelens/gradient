/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::ids::ProjectId;
use gradient_wire::types::{
    ClusterAddress, ClusterPeer, ImportOutcome, InputOutcome, JobKind, JobSizeTotals, JobTotals,
    WarmGuests,
};

use crate::guest_channels::GuestChannelSignal;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionSignal {
    Draining,
    DrainCancelled,
    Reauth,
    Abort {
        job_id: String,
        reason: String,
    },
    /// The scheduler has already re-queued the in-flight jobs. The worker must reconnect instead of
    /// reporting into a session the pool no longer knows.
    Close {
        reason: String,
    },
    ClusterAssign {
        job_id: String,
    },
    TakeOverCluster {
        job_id: String,
    },
    StartCluster {
        attempt: String,
        roster: Vec<ClusterPeer>,
    },
    ClusterSignal {
        attempt: String,
        from: ClusterAddress,
        payload: Vec<u8>,
    },
    AbortCluster {
        attempt: String,
        reason: String,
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
    InputProgress {
        job_id: String,
        request_id: String,
        bytes_done: u64,
        bytes_total: Option<u64>,
    },
    FetchInput {
        fetch_id: String,
        project: ProjectId,
        request: String,
        needs_secrets: bool,
        needs_pure_eval_off: bool,
        hide_other_evaluations: bool,
    },
    PreWarmVms {
        count: u32,
        sizes: Vec<WarmGuests>,
    },
    GuestChannel(GuestChannelSignal),
    ExecKeepVmRunning {
        job_id: String,
        keep_vm_running: bool,
    },
    StopJobAtPhaseEnd {
        job_id: String,
    },
    SendJobDemand {
        kind: JobKind,
        ready: u32,
    },
    WorkTotals {
        queued: Vec<(String, JobTotals)>,
        running: Vec<(String, JobTotals)>,
        queued_by_job_size: Vec<JobSizeTotals>,
    },
}

pub trait SessionPort: Send + Sync + 'static {
    fn signal(&self, signal: SessionSignal);
}

impl SessionPort for tokio::sync::mpsc::UnboundedSender<SessionSignal> {
    fn signal(&self, signal: SessionSignal) {
        let _ = self.send(signal);
    }
}
