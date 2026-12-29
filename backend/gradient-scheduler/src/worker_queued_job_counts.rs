/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use gradient_pool::{ProjectAccess, WorkerCaps};
use gradient_wire::types::JobKind;

use crate::jobs::{PendingJob, visible_to};

type ConnectedWorker = (String, ProjectAccess, WorkerCaps);

#[derive(Debug, Default)]
pub(crate) struct WorkerVisibleQueueCounts {
    by_worker: HashMap<String, HashMap<JobKind, u32>>,
}

impl WorkerVisibleQueueCounts {
    pub fn eligible_queued_job_count(&self, worker: &str, kind: &JobKind) -> Option<u32> {
        let counts = self.by_worker.get(worker)?;
        Some(counts.get(kind).copied().unwrap_or(0))
    }

    pub fn increment_eligible_worker_counts(
        &mut self,
        job: &PendingJob,
        workers: &[ConnectedWorker],
    ) {
        self.change_eligible_worker_counts(job, workers, |count| count.saturating_add(1));
    }

    pub fn decrement_queued_jobs_for_eligible_workers(
        &mut self,
        job: &PendingJob,
        workers: &[ConnectedWorker],
    ) {
        self.change_eligible_worker_counts(job, workers, |count| count.saturating_sub(1));
    }

    fn change_eligible_worker_counts(
        &mut self,
        job: &PendingJob,
        workers: &[ConnectedWorker],
        change: impl Fn(u32) -> u32,
    ) {
        let kind = job.job_kind();
        for (worker, access, caps) in workers {
            if visible_to(job, access, Some(caps)) {
                let count = self
                    .by_worker
                    .entry(worker.clone())
                    .or_default()
                    .entry(kind.clone())
                    .or_default();
                *count = change(*count);
            }
        }
    }

    pub fn recount_changed_workers<'a>(
        &mut self,
        previous: &[ConnectedWorker],
        current: &[ConnectedWorker],
        queued: impl Iterator<Item = &'a PendingJob> + Clone,
    ) {
        let connected: HashSet<&str> = current.iter().map(|(id, _, _)| id.as_str()).collect();
        self.by_worker
            .retain(|worker, _| connected.contains(worker.as_str()));
        let previous: HashMap<&str, (&ProjectAccess, &WorkerCaps)> = previous
            .iter()
            .map(|(id, access, caps)| (id.as_str(), (access, caps)))
            .collect();
        for (worker, access, caps) in current {
            let unchanged = previous
                .get(worker.as_str())
                .is_some_and(|(old_access, old_caps)| {
                    *old_access == access && same_job_eligibility(old_caps, caps)
                });
            if unchanged {
                continue;
            }
            let mut counts: HashMap<JobKind, u32> = HashMap::new();
            for job in queued
                .clone()
                .filter(|job| visible_to(job, access, Some(caps)))
            {
                *counts.entry(job.job_kind()).or_default() += 1;
            }
            self.by_worker.insert(worker.clone(), counts);
        }
    }
}

pub(crate) fn total_ram_mb(caps: &WorkerCaps) -> Option<u64> {
    caps.metrics.map(|metrics| metrics.ram_total_mb)
}

pub(crate) fn same_job_eligibility(a: &WorkerCaps, b: &WorkerCaps) -> bool {
    a.architectures == b.architectures
        && a.system_features == b.system_features
        && a.capabilities == b.capabilities
        && a.exec == b.exec
        && a.protocol_version == b.protocol_version
}
