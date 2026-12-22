/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};

use gradient_wire::types::JobKind;

use crate::jobs::PendingJob;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PendingJobSortKey(bool, chrono::NaiveDateTime, String);

impl PendingJobSortKey {
    fn new(job_id: &str, job: &PendingJob) -> Self {
        let (not_prioritized, ready_at) = sort_position(job);
        Self(not_prioritized, ready_at, job_id.to_owned())
    }
}

fn sort_position(job: &PendingJob) -> (bool, chrono::NaiveDateTime) {
    (!job.prioritized(), job.ready_at())
}

fn replace_pending_job_sort_key_if_sort_position_changed(
    dispatch_order_sort_key_sets_by_job_kind: &mut [BTreeSet<PendingJobSortKey>; 3],
    job_id: &str,
    job: &PendingJob,
    before: (bool, chrono::NaiveDateTime),
) {
    let after = sort_position(job);
    if before == after {
        return;
    }
    let set =
        &mut dispatch_order_sort_key_sets_by_job_kind[job_kind_to_array_index(&job.job_kind())];
    set.remove(&PendingJobSortKey(before.0, before.1, job_id.to_owned()));
    set.insert(PendingJobSortKey(after.0, after.1, job_id.to_owned()));
}

fn chain_priority_key(job: &PendingJob) -> Option<Reverse<u64>> {
    match job {
        PendingJob::Compute(build) if build.chain.priority > 0.0 => {
            Some(Reverse(build.chain.priority.to_bits()))
        }
        _ => None,
    }
}

fn replace_pending_job_chain_priority_key_if_changed(
    chain_priority_build_id_sets_by_job_kind: &mut [BTreeSet<(Reverse<u64>, String)>; 3],
    job_id: &str,
    job: &PendingJob,
    before: Option<Reverse<u64>>,
) {
    let after = chain_priority_key(job);
    if before == after {
        return;
    }
    let set =
        &mut chain_priority_build_id_sets_by_job_kind[job_kind_to_array_index(&job.job_kind())];
    if let Some(key) = before {
        set.remove(&(key, job_id.to_owned()));
    }
    if let Some(key) = after {
        set.insert((key, job_id.to_owned()));
    }
}

fn job_kind_to_array_index(kind: &JobKind) -> usize {
    match kind {
        JobKind::Flake => 0,
        JobKind::Build => 1,
        JobKind::Exec => 2,
    }
}

#[derive(Debug, Default)]
pub struct PendingJobs {
    jobs_by_id: HashMap<String, PendingJob>,
    dispatch_order_sort_key_sets_by_job_kind: [BTreeSet<PendingJobSortKey>; 3],
    chain_priority_build_id_sets_by_job_kind: [BTreeSet<(Reverse<u64>, String)>; 3],
}

impl PendingJobs {
    pub fn insert(&mut self, job_id: String, job: PendingJob) {
        self.remove(&job_id);
        let kind = job_kind_to_array_index(&job.job_kind());
        self.dispatch_order_sort_key_sets_by_job_kind[kind]
            .insert(PendingJobSortKey::new(&job_id, &job));
        if let Some(key) = chain_priority_key(&job) {
            self.chain_priority_build_id_sets_by_job_kind[kind].insert((key, job_id.clone()));
        }
        self.jobs_by_id.insert(job_id, job);
    }

    pub fn remove(&mut self, job_id: &str) -> Option<PendingJob> {
        let job = self.jobs_by_id.remove(job_id)?;
        self.remove_job_sort_key_from_kind_ordered_set(job_id, &job);
        Some(job)
    }

    fn remove_job_sort_key_from_kind_ordered_set(&mut self, job_id: &str, job: &PendingJob) {
        let kind = job_kind_to_array_index(&job.job_kind());
        self.dispatch_order_sort_key_sets_by_job_kind[kind]
            .remove(&PendingJobSortKey::new(job_id, job));
        if let Some(key) = chain_priority_key(job) {
            self.chain_priority_build_id_sets_by_job_kind[kind].remove(&(key, job_id.to_owned()));
        }
    }

    pub fn get(&self, job_id: &str) -> Option<&PendingJob> {
        self.jobs_by_id.get(job_id)
    }

    pub fn contains_key(&self, job_id: &str) -> bool {
        self.jobs_by_id.contains_key(job_id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &PendingJob)> {
        self.jobs_by_id.iter()
    }

    pub fn values(&self) -> impl Iterator<Item = &PendingJob> + Clone {
        self.jobs_by_id.values()
    }

    #[cfg(test)]
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.jobs_by_id.keys()
    }

    pub fn len(&self) -> usize {
        self.jobs_by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.jobs_by_id.is_empty()
    }

    pub fn iter_pending_jobs_for_kind_in_dispatch_order(
        &self,
        kind: &JobKind,
    ) -> impl Iterator<Item = (&String, &PendingJob)> {
        self.dispatch_order_sort_key_sets_by_job_kind[job_kind_to_array_index(kind)]
            .iter()
            .filter_map(|PendingJobSortKey(_, _, job_id)| self.jobs_by_id.get_key_value(job_id))
    }

    pub fn iter_pending_jobs_for_kind_in_chain_priority_order(
        &self,
        kind: &JobKind,
    ) -> impl Iterator<Item = (&String, &PendingJob)> {
        self.chain_priority_build_id_sets_by_job_kind[job_kind_to_array_index(kind)]
            .iter()
            .filter_map(|(_, job_id)| self.jobs_by_id.get_key_value(job_id))
    }

    pub fn update_all_pending_jobs_and_resort_jobs_with_changed_sort_key(
        &mut self,
        mut update: impl FnMut(&mut PendingJob),
    ) {
        let Self {
            jobs_by_id,
            dispatch_order_sort_key_sets_by_job_kind,
            chain_priority_build_id_sets_by_job_kind,
        } = self;
        for (job_id, job) in jobs_by_id.iter_mut() {
            let before = (sort_position(job), chain_priority_key(job));
            update(job);
            replace_pending_job_sort_key_if_sort_position_changed(
                dispatch_order_sort_key_sets_by_job_kind,
                job_id,
                job,
                before.0,
            );
            replace_pending_job_chain_priority_key_if_changed(
                chain_priority_build_id_sets_by_job_kind,
                job_id,
                job,
                before.1,
            );
        }
    }

    pub fn update_pending_job_by_id_and_resort_if_sort_key_changed(
        &mut self,
        job_id: &str,
        update: impl FnOnce(&mut PendingJob),
    ) {
        let Some(job) = self.jobs_by_id.get_mut(job_id) else {
            return;
        };
        let before = (sort_position(job), chain_priority_key(job));
        update(job);
        replace_pending_job_sort_key_if_sort_position_changed(
            &mut self.dispatch_order_sort_key_sets_by_job_kind,
            job_id,
            job,
            before.0,
        );
        replace_pending_job_chain_priority_key_if_changed(
            &mut self.chain_priority_build_id_sets_by_job_kind,
            job_id,
            job,
            before.1,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_types::ids::{DerivationBuildId, EvaluationId, ProjectId};

    fn build_job_with_priority(priority: f64) -> PendingJob {
        let mut job = crate::test_jobs::build_job(
            EvaluationId::now_v7(),
            ProjectId::now_v7(),
            DerivationBuildId::now_v7(),
        );
        job.chain.priority = priority;
        PendingJob::Compute(job)
    }

    fn build_job_ids_in_priority_order(pending: &PendingJobs) -> Vec<String> {
        pending
            .iter_pending_jobs_for_kind_in_chain_priority_order(&JobKind::Build)
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn build_job_chain_priority_setter(priority: f64) -> impl FnMut(&mut PendingJob) {
        move |job| {
            if let PendingJob::Compute(build) = job {
                build.chain.priority = priority;
            }
        }
    }

    fn pending_jobs_with_low_high_zero() -> PendingJobs {
        let mut pending = PendingJobs::default();
        for (id, priority) in [("low", 0.2), ("high", 0.9), ("zero", 0.0)] {
            pending.insert(id.into(), build_job_with_priority(priority));
        }
        pending
    }

    #[test]
    fn the_chain_order_lists_the_highest_priority_first_and_leaves_out_zero() {
        let pending = pending_jobs_with_low_high_zero();

        assert_eq!(build_job_ids_in_priority_order(&pending), ["high", "low"]);
    }

    #[test]
    fn removing_a_build_drops_it_from_the_chain_order() {
        let mut pending = pending_jobs_with_low_high_zero();

        pending.remove("high");

        assert_eq!(build_job_ids_in_priority_order(&pending), ["low"]);
    }

    #[test]
    fn an_update_of_the_chain_priority_resorts_the_build() {
        let mut pending = pending_jobs_with_low_high_zero();

        let low_build_id = pending.get("low").and_then(PendingJob::derivation_build);
        let mut lift = build_job_chain_priority_setter(1.0);
        pending.update_all_pending_jobs_and_resort_jobs_with_changed_sort_key(|job| {
            if job.derivation_build() == low_build_id {
                lift(job);
            }
        });
        assert_eq!(build_job_ids_in_priority_order(&pending), ["low", "high"]);

        pending.update_pending_job_by_id_and_resort_if_sort_key_changed(
            "low",
            build_job_chain_priority_setter(0.0),
        );
        assert_eq!(build_job_ids_in_priority_order(&pending), ["high"]);
    }
}
