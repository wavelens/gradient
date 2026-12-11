/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use gradient_pool::{ProjectAccess, WorkerCaps};
use gradient_wire::types::JobKind;

use super::{ClusterMember, PendingCluster};
use crate::jobs::WorkerJobScore;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SlotKind {
    Eval,
    Build,
    Exec,
}

impl From<&ClusterMember> for SlotKind {
    fn from(m: &ClusterMember) -> Self {
        use gradient_db::scheduling::assignment_record::{BUILD_KEY_PREFIX, EXEC_KEY_PREFIX};
        if m.key.starts_with(BUILD_KEY_PREFIX) {
            SlotKind::Build
        } else if m.key.starts_with(EXEC_KEY_PREFIX) {
            SlotKind::Exec
        } else {
            SlotKind::Eval
        }
    }
}

impl SlotKind {
    pub fn job_kind(self) -> JobKind {
        match self {
            SlotKind::Eval => JobKind::Flake,
            SlotKind::Build => JobKind::Build,
            SlotKind::Exec => JobKind::Exec,
        }
    }
}

impl From<&JobKind> for SlotKind {
    fn from(kind: &JobKind) -> Self {
        match kind {
            JobKind::Flake => Self::Eval,
            JobKind::Build => Self::Build,
            JobKind::Exec => Self::Exec,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Slot {
    pub worker: String,
    pub kind: SlotKind,
    pub zone: Option<String>,
    pub caps: WorkerCaps,
    pub authorized: ProjectAccess,
}

#[derive(Debug, Clone, Default)]
pub struct ClusterSnapshot {
    pub clusters: Vec<PendingCluster>,
    pub slots: Vec<Slot>,
    pub scores: HashMap<(String, String), WorkerJobScore>,
    pub connected: Vec<Slot>,
    pub reservation: Option<super::Reservation>,
}
