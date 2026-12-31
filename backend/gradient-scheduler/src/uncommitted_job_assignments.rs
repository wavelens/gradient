/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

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

    pub fn waiting_behind(&self, worker: &str, derivation: DerivationId) -> Vec<DerivationId> {
        let mut inputs = vec![derivation];
        let mut next = 0;
        while let Some(input) = inputs.get(next).copied() {
            next += 1;
            for waiting in self.early_assignments_for_worker(worker) {
                if let Some(derivation) = waiting.derivation()
                    && waiting.pending_inputs.contains(&input)
                    && !inputs.contains(&derivation)
                {
                    inputs.push(derivation);
                }
            }
        }
        inputs.split_off(1)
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
