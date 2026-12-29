/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gradient_db::scheduling::assignment_record::find_open_dispatched_jobs;
use gradient_util::sync::Mutex;
use sea_orm::DbErr;

use crate::Scheduler;
use crate::jobs::{eval_job_key, parse_eval_job_key};

type ShardIdsByWorker = HashMap<String, HashSet<String>>;

#[derive(Clone, Default)]
pub struct ShardsTakenAfterDrop {
    by_job: Arc<Mutex<HashMap<String, ShardIdsByWorker>>>,
}

impl ShardsTakenAfterDrop {
    pub fn record_dropped_result(&self, worker_id: &str, job_id: &str) {
        self.by_job
            .lock()
            .entry(job_id.to_owned())
            .or_default()
            .insert(worker_id.to_owned(), HashSet::new());
    }

    pub fn record_taken_shard(&self, job_id: &str, shard: &str) {
        if let Some(workers) = self.by_job.lock().get_mut(job_id) {
            for shards in workers.values_mut() {
                shards.insert(shard.to_owned());
            }
        }
    }

    pub fn has_dropped_for_shard(&self, worker_id: &str, job_id: &str, shard: &str) -> bool {
        self.by_job
            .lock()
            .get(job_id)
            .and_then(|workers| workers.get(worker_id))
            .is_some_and(|taken| !taken.contains(shard))
    }

    pub fn has_dropped_result(&self, worker_id: &str, job_id: &str) -> bool {
        self.by_job
            .lock()
            .get(job_id)
            .is_some_and(|workers| workers.contains_key(worker_id))
    }

    pub fn has_dropped_for_job(&self, job_id: &str) -> bool {
        self.by_job.lock().contains_key(job_id)
    }

    pub fn dropped_result_pairs(&self) -> Vec<(String, String)> {
        self.by_job
            .lock()
            .iter()
            .flat_map(|(job, workers)| workers.keys().map(|worker| (job.clone(), worker.clone())))
            .collect()
    }

    pub fn clear_job_results(&self, job_id: &str) {
        self.by_job.lock().remove(job_id);
    }

    fn remove_dropped_result(&self, worker_id: &str, job_id: &str) {
        let mut by_job = self.by_job.lock();
        if let Some(workers) = by_job.get_mut(job_id) {
            workers.remove(worker_id);
            if workers.is_empty() {
                by_job.remove(job_id);
            }
        }
    }
}

impl Scheduler {
    pub fn record_results_lost_on_connection(&self, worker_id: &str, job_id: &str) {
        if let Some((evaluation, _)) = parse_eval_job_key(job_id) {
            self.shards_taken_after_drop
                .record_dropped_result(worker_id, &eval_job_key(evaluation, 0));
        }
    }

    pub(crate) async fn remove_unassigned_dropped_results(&self) -> Result<(), DbErr> {
        let recorded = self.shards_taken_after_drop.dropped_result_pairs();
        if recorded.is_empty() {
            return Ok(());
        }

        let jobs: Vec<String> = recorded.iter().map(|(job, _)| job.clone()).collect();
        let open: HashSet<(String, String)> = find_open_dispatched_jobs(&self.db.worker_db, &jobs)
            .await?
            .into_iter()
            .collect();
        for entry in recorded {
            if open.contains(&entry) || self.cluster.book.attempt_of(&entry.0).await.is_some() {
                continue;
            }
            let (job, worker) = entry;
            self.shards_taken_after_drop
                .remove_dropped_result(&worker, &job);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_refused_for_shard_taken_before_drop_and_accepted_for_shard_taken_after_it() {
        let shards = ShardsTakenAfterDrop::default();
        shards.record_taken_shard("job", "first");
        assert!(!shards.has_dropped_for_shard("w1", "job", "first"));

        shards.record_dropped_result("w1", "job");
        shards.record_taken_shard("job", "second");
        assert!(shards.has_dropped_for_shard("w1", "job", "first"));
        assert!(!shards.has_dropped_for_shard("w1", "job", "second"));
        assert!(!shards.has_dropped_for_shard("w2", "job", "first"));
        assert!(!shards.has_dropped_for_shard("w1", "other job", "first"));

        shards.record_dropped_result("w1", "job");
        assert!(shards.has_dropped_for_shard("w1", "job", "second"));

        assert!(shards.has_dropped_result("w1", "job"));
        assert!(!shards.has_dropped_result("w2", "job"));
        shards.clear_job_results("other job");
        assert!(shards.has_dropped_for_job("job"));
        shards.clear_job_results("job");
        assert!(!shards.has_dropped_for_shard("w1", "job", "first"));
    }
}
