/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use gradient_db::graph::can_start::ParentWithPendingInputs;
use gradient_types::ids::{DerivationId, DispatchedJobId};

use crate::jobs::PendingJob;

#[derive(Debug, Clone)]
pub struct UncommittedJobAssignment {
    pub job_id: String,
    pub worker: String,
    pub assignment_id: DispatchedJobId,
    pub pending_inputs: Vec<DerivationId>,
    pub uncommitted_input_paths: Vec<String>,
    pub job: PendingJob,
}

impl UncommittedJobAssignment {
    pub fn derivation(&self) -> Option<DerivationId> {
        let (_, build) = self.job.derivation_build_job()?;
        Some(build.derivation)
    }
}

#[derive(Debug, Default)]
pub struct UncommittedJobAssignments {
    assignments_by_job_id: HashMap<String, UncommittedJobAssignment>,
}

impl UncommittedJobAssignments {
    pub fn insert(&mut self, assignment: UncommittedJobAssignment) {
        self.assignments_by_job_id
            .insert(assignment.job_id.clone(), assignment);
    }

    pub fn early_assignment_for_job(&self, job_id: &str) -> Option<&UncommittedJobAssignment> {
        self.assignments_by_job_id.get(job_id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &UncommittedJobAssignment> {
        self.assignments_by_job_id.values()
    }

    pub fn early_assignments_for_worker(
        &self,
        worker: &str,
    ) -> impl Iterator<Item = &UncommittedJobAssignment> {
        self.assignments_by_job_id
            .values()
            .filter(move |assignment| assignment.worker == worker)
    }

    pub fn take_assignments_for_input(
        &mut self,
        input: DerivationId,
    ) -> Vec<UncommittedJobAssignment> {
        self.assignments_by_job_id
            .extract_if(|_, assignment| assignment.pending_inputs.contains(&input))
            .map(|(_, assignment)| assignment)
            .collect()
    }

    pub fn remove_worker_assignments(&mut self, worker: &str) -> Vec<UncommittedJobAssignment> {
        self.assignments_by_job_id
            .extract_if(|_, assignment| assignment.worker == worker)
            .map(|(_, assignment)| assignment)
            .collect()
    }

    pub fn remove_job_assignment_for_worker(
        &mut self,
        job_id: &str,
        worker: &str,
    ) -> Option<UncommittedJobAssignment> {
        self.early_assignment_for_job(job_id)
            .filter(|assignment| assignment.worker == worker)?;
        self.remove(job_id)
    }

    pub fn remove(&mut self, job_id: &str) -> Option<UncommittedJobAssignment> {
        self.assignments_by_job_id.remove(job_id)
    }
}

#[derive(Debug, Default)]
pub struct WorkerUncommittedBuilds {
    pub job_ids_by_derivation: HashMap<DerivationId, String>,
    pub next_build_waiting: HashMap<DerivationId, bool>,
    pub uncommitted_derivations: HashMap<DerivationId, Vec<DerivationId>>,
}

impl WorkerUncommittedBuilds {
    pub fn waiting_behind(&self, derivation: DerivationId) -> Vec<DerivationId> {
        let mut inputs = vec![derivation];
        let mut next = 0;
        while let Some(input) = inputs.get(next).copied() {
            next += 1;
            for (waiting, pending_inputs) in &self.uncommitted_derivations {
                if pending_inputs.contains(&input) && !inputs.contains(waiting) {
                    inputs.push(*waiting);
                }
            }
        }
        inputs.split_off(1)
    }

    pub fn filter_without_waiting_next(
        &self,
        derivations: impl IntoIterator<Item = DerivationId>,
    ) -> Vec<DerivationId> {
        derivations
            .into_iter()
            .filter(|derivation| self.next_build_waiting.get(derivation) == Some(&false))
            .collect()
    }

    pub fn assign_parents(
        &mut self,
        parents: Vec<ParentWithPendingInputs>,
        reported: DerivationId,
        limit: usize,
    ) -> Vec<ParentWithPendingInputs> {
        parents
            .into_iter()
            .filter(|parent| {
                let can_assign = self.can_assign_parent(parent, reported);
                if can_assign {
                    self.record_parent_assignment(parent);
                }
                can_assign
            })
            .take(limit)
            .collect()
    }

    pub fn can_assign_parent(
        &self,
        parent: &ParentWithPendingInputs,
        reported: DerivationId,
    ) -> bool {
        let mut unfinished = parent
            .pending_inputs
            .iter()
            .filter_map(|input| self.next_build_waiting.get(input))
            .peekable();
        !self
            .uncommitted_derivations
            .contains_key(&parent.derivation)
            && parent
                .pending_inputs
                .iter()
                .all(|input| *input == reported || self.job_ids_by_derivation.contains_key(input))
            && (unfinished.peek().is_none() || unfinished.any(|waiting| !waiting))
    }

    pub fn record_parent_assignment(&mut self, parent: &ParentWithPendingInputs) {
        for input in &parent.pending_inputs {
            if let Some(waiting) = self.next_build_waiting.get_mut(input) {
                *waiting = true;
            }
        }
        self.job_ids_by_derivation.insert(
            parent.derivation,
            crate::jobs::build_job_key(parent.derivation_build),
        );
        self.next_build_waiting.insert(parent.derivation, false);
        self.uncommitted_derivations
            .insert(parent.derivation, parent.pending_inputs.clone());
    }
}
