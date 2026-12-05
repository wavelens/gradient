/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub(crate) mod book;
mod coordinator;
mod divert;
mod exec_settlement;
mod master_port;
mod matching;
mod planner;
mod prepared;
mod recovery;
mod reservation;
mod settlement;
mod slots;
mod take_over;

pub use book::{ClusterBook, ClusterMember, PendingCluster};
pub use coordinator::*;
pub(crate) use divert::{Membership, Route};
pub use exec_settlement::{cluster_next, node_ends, requeue_for};
pub use master_port::master_port;
pub use matching::kuhn;
pub use planner::{Placement, ScoreLookup, Seat, fillable_seats, plan};
pub use prepared::{PreparedMember, PreparedMembers};
pub use reservation::*;
pub use settlement::*;
pub use slots::{ClusterSnapshot, IDLE_SLOT_TTL, IdleSlots, Slot, SlotKind};
pub use take_over::{AttemptReconnectWait, HeldAttempts, ReconnectedWorkerNode, TakenOverJobs};

use std::sync::Arc;

use tokio::sync::Notify;

#[derive(Clone, Default)]
pub struct ClusterAttempts {
    pub(crate) book: AttemptBook,
    pub prepared: PreparedMembers,
    pub(crate) wake: Arc<Notify>,
    pub(crate) reservation_timeout_skip_until_by_cluster:
        Arc<gradient_util::sync::Mutex<ReservationTimeoutSkipUntilByCluster>>,
    pub(crate) held_attempts: HeldAttempts,
    pub taken_over: TakenOverJobs,
}

#[derive(Debug, Clone)]
pub struct CommittedSeat {
    pub worker: String,
    pub key: String,
    pub job: crate::jobs::PendingJob,
    pub assigned: gradient_wire::types::Job,
    pub record: crate::jobs::AssignmentRecord,
    pub role: String,
    pub index: u32,
    pub primary: bool,
    pub zone: Option<String>,
    pub endpoint: Option<String>,
}

#[derive(Debug)]
pub struct Committing {
    pub cluster: PendingCluster,
    pub seats: Vec<CommittedSeat>,
}
