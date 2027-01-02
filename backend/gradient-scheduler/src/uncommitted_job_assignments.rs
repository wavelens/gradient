/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::{Arc, Weak};

use gradient_db::graph::can_start::ParentWithPendingInputs;
use gradient_types::ids::{DerivationId, DispatchedJobId};

use crate::early_build_result::EarlyBuildResult;
use crate::jobs::{AssignmentRecord, PendingJob};

const MAX_SENT_AHEAD_BUILDS: usize = 4;
const MAX_UNSAVED_BUILDS: usize = 32;

#[derive(Debug, Clone)]
pub struct UncommittedJobAssignment {
    pub job_id: String,
    pub worker: String,
    pub assignment_id: DispatchedJobId,
    pub pending_inputs: Vec<DerivationId>,
    pub pending_input_job_ids: Vec<String>,
    pub uncommitted_input_paths: Vec<String>,
    pub job: PendingJob,
    pub record: Option<AssignmentRecord>,
    pub finished: Option<Arc<EarlyBuildResult>>,
    pub save_ref: Weak<()>,
}

impl UncommittedJobAssignment {
    pub fn is_dispatch(&self, worker: &str, assignment_id: DispatchedJobId) -> bool {
        self.worker == worker && self.assignment_id == assignment_id
    }

    pub fn saves_build(&self) -> bool {
        self.save_ref.strong_count() > 0
    }

    pub fn derivation(&self) -> Option<DerivationId> {
        let (_, build) = self.job.derivation_build_job()?;
        Some(build.derivation)
    }
}

#[derive(Debug, Default)]
pub struct UncommittedJobAssignments {
    assignments_by_job_id: HashMap<String, UncommittedJobAssignment>,
    job_ids_by_worker_id: HashMap<String, HashSet<String>>,
    job_ids_by_input_id: HashMap<DerivationId, HashSet<String>>,
}

impl UncommittedJobAssignments {
    pub fn insert(&mut self, assignment: UncommittedJobAssignment) {
        self.remove(&assignment.job_id);
        self.job_ids_by_worker_id
            .entry(assignment.worker.clone())
            .or_default()
            .insert(assignment.job_id.clone());
        for input in &assignment.pending_inputs {
            self.job_ids_by_input_id
                .entry(*input)
                .or_default()
                .insert(assignment.job_id.clone());
        }
        self.assignments_by_job_id
            .insert(assignment.job_id.clone(), assignment);
    }

    pub fn early_assignment_for_job(&self, job_id: &str) -> Option<&UncommittedJobAssignment> {
        self.assignments_by_job_id.get(job_id)
    }

    pub fn early_assignment_for_job_mut(
        &mut self,
        job_id: &str,
    ) -> Option<&mut UncommittedJobAssignment> {
        self.assignments_by_job_id.get_mut(job_id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &UncommittedJobAssignment> {
        self.assignments_by_job_id.values()
    }

    pub fn early_assignments_for_worker(
        &self,
        worker: &str,
    ) -> impl Iterator<Item = &UncommittedJobAssignment> {
        self.assignments_with_job_ids(self.job_ids_by_worker_id.get(worker))
    }

    pub fn early_assignments_waiting_for_input(
        &self,
        input: DerivationId,
    ) -> impl Iterator<Item = &UncommittedJobAssignment> {
        self.assignments_with_job_ids(self.job_ids_by_input_id.get(&input))
    }

    fn assignments_with_job_ids<'a>(
        &'a self,
        job_ids: Option<&'a HashSet<String>>,
    ) -> impl Iterator<Item = &'a UncommittedJobAssignment> {
        job_ids
            .into_iter()
            .flatten()
            .filter_map(|job_id| self.assignments_by_job_id.get(job_id))
    }

    pub fn uncommitted_indirect_input_paths(
        &self,
        worker: &str,
        inputs: &[DerivationId],
    ) -> HashSet<String> {
        let waiting_builds: HashMap<DerivationId, &UncommittedJobAssignment> = self
            .early_assignments_for_worker(worker)
            .filter_map(|waiting| Some((waiting.derivation()?, waiting)))
            .collect();
        let mut visited = HashSet::new();
        let mut inputs = inputs.to_vec();
        let mut paths = HashSet::new();
        while let Some(input) = inputs.pop() {
            if visited.insert(input)
                && let Some(waiting) = waiting_builds.get(&input)
            {
                paths.extend(waiting.uncommitted_input_paths.iter().cloned());
                inputs.extend(&waiting.pending_inputs);
            }
        }
        paths
    }

    pub fn take_assignments_for_input(
        &mut self,
        input: DerivationId,
    ) -> Vec<UncommittedJobAssignment> {
        let job_ids = self.job_ids_by_input_id.get(&input).cloned();
        self.take_assignments(job_ids)
    }

    pub fn remove_worker_assignments(&mut self, worker: &str) -> Vec<UncommittedJobAssignment> {
        let job_ids = self.job_ids_by_worker_id.get(worker).cloned();
        self.take_assignments(job_ids)
    }

    fn take_assignments(
        &mut self,
        job_ids: Option<HashSet<String>>,
    ) -> Vec<UncommittedJobAssignment> {
        job_ids
            .into_iter()
            .flatten()
            .filter_map(|job_id| self.remove(&job_id))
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
        let assignment = self.assignments_by_job_id.remove(job_id)?;
        remove_job_id(&mut self.job_ids_by_worker_id, &assignment.worker, job_id);
        for input in &assignment.pending_inputs {
            remove_job_id(&mut self.job_ids_by_input_id, input, job_id);
        }
        Some(assignment)
    }
}

fn remove_job_id<K: Eq + Hash>(index: &mut HashMap<K, HashSet<String>>, key: &K, job_id: &str) {
    if let Some(job_ids) = index.get_mut(key) {
        job_ids.remove(job_id);
        if job_ids.is_empty() {
            index.remove(key);
        }
    }
}

#[derive(Debug, Clone)]
pub struct HeldBuild {
    pub job_id: String,
    pub unfinished: bool,
    pub next_build_waiting: bool,
}

impl HeldBuild {
    pub fn new(job_id: String, unfinished: bool) -> Self {
        Self {
            job_id,
            unfinished,
            next_build_waiting: false,
        }
    }

    fn can_get_next_build(&self) -> bool {
        self.unfinished && !self.next_build_waiting
    }
}

#[derive(Debug, Clone, Default)]
pub struct WorkerUncommittedBuilds {
    pub builds_by_derivation: HashMap<DerivationId, HeldBuild>,
    uncommitted_derivations: HashMap<DerivationId, Vec<DerivationId>>,
}

impl WorkerUncommittedBuilds {
    pub fn new<'a>(
        builds_by_derivation: HashMap<DerivationId, HeldBuild>,
        early_assignments: impl Iterator<Item = &'a UncommittedJobAssignment>,
    ) -> Self {
        let mut builds = Self {
            builds_by_derivation,
            uncommitted_derivations: HashMap::new(),
        };
        for waiting in early_assignments {
            if let Some(derivation) = waiting.derivation() {
                builds.record_next_build(derivation, &waiting.pending_inputs);
            }
        }
        builds
    }

    pub fn input_job_ids_by_derivation(
        &self,
        parents: &[ParentWithPendingInputs],
    ) -> HashMap<DerivationId, String> {
        parents
            .iter()
            .flat_map(|parent| &parent.pending_inputs)
            .filter_map(|input| {
                let build = self.builds_by_derivation.get(input)?;
                Some((*input, build.job_id.clone()))
            })
            .collect()
    }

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

    pub fn further_builds_allowed(&self, waiting: &[DerivationId]) -> usize {
        let unfinished = self.count_unfinished_derivations(waiting);
        if unfinished > MAX_SENT_AHEAD_BUILDS / 2
            || self.count_finished_uncommitted_builds() >= MAX_UNSAVED_BUILDS
        {
            return 0;
        }
        MAX_SENT_AHEAD_BUILDS - unfinished
    }

    fn count_unfinished_derivations(&self, derivations: &[DerivationId]) -> usize {
        derivations
            .iter()
            .filter_map(|derivation| self.builds_by_derivation.get(derivation))
            .filter(|build| build.unfinished)
            .count()
    }

    fn count_finished_uncommitted_builds(&self) -> usize {
        self.uncommitted_derivations
            .keys()
            .filter_map(|derivation| self.builds_by_derivation.get(derivation))
            .filter(|build| !build.unfinished)
            .count()
    }

    pub fn filter_without_waiting_next(
        &self,
        derivations: impl IntoIterator<Item = DerivationId>,
    ) -> Vec<DerivationId> {
        derivations
            .into_iter()
            .filter(|derivation| {
                self.builds_by_derivation
                    .get(derivation)
                    .is_some_and(HeldBuild::can_get_next_build)
            })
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
            .filter_map(|input| self.builds_by_derivation.get(input))
            .filter(|build| build.unfinished)
            .peekable();
        !self
            .uncommitted_derivations
            .contains_key(&parent.derivation)
            && parent
                .pending_inputs
                .iter()
                .all(|input| *input == reported || self.builds_by_derivation.contains_key(input))
            && (unfinished.peek().is_none() || unfinished.any(HeldBuild::can_get_next_build))
    }

    pub fn record_parent_assignment(&mut self, parent: &ParentWithPendingInputs) {
        self.record_next_build(parent.derivation, &parent.pending_inputs);
        self.builds_by_derivation.insert(
            parent.derivation,
            HeldBuild::new(crate::jobs::build_job_key(parent.derivation_build), true),
        );
    }

    fn record_next_build(&mut self, derivation: DerivationId, pending_inputs: &[DerivationId]) {
        for input in pending_inputs {
            if let Some(build) = self.builds_by_derivation.get_mut(input) {
                build.next_build_waiting = true;
            }
        }
        self.uncommitted_derivations
            .insert(derivation, pending_inputs.to_vec());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain(finished: usize, unfinished: usize) -> (WorkerUncommittedBuilds, Vec<DerivationId>) {
        let waiting: Vec<DerivationId> = (0..finished + unfinished)
            .map(|_| DerivationId::now_v7())
            .collect();
        let mut builds = WorkerUncommittedBuilds::default();
        for (position, derivation) in waiting.iter().enumerate() {
            builds.builds_by_derivation.insert(
                *derivation,
                HeldBuild::new(format!("job-{position}"), position >= finished),
            );
            builds.record_next_build(*derivation, &[]);
        }
        (builds, waiting)
    }

    #[test]
    fn only_unfinished_builds_count_against_the_builds_sent_ahead() {
        for (finished, unfinished, allowed) in [(0, 0, 4), (3, 2, 2), (9, 0, 4), (0, 3, 0)] {
            let (builds, waiting) = chain(finished, unfinished);

            assert_eq!(builds.further_builds_allowed(&waiting), allowed);
        }
    }

    #[test]
    fn a_worker_with_too_many_unsaved_builds_gets_no_further_ones() {
        for (finished, allowed) in [(MAX_UNSAVED_BUILDS - 1, 4), (MAX_UNSAVED_BUILDS, 0)] {
            let (builds, waiting) = chain(finished, 0);

            assert_eq!(builds.further_builds_allowed(&waiting), allowed);
        }
    }
}
