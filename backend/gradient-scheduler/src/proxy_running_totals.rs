/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::{DateTime, NaiveDateTime};
use gradient_pool::WorkerShared;
use gradient_types::ids::DispatchedJobId;
use gradient_wire::types::JobTotals;
use serde::{Deserialize, Serialize};

use crate::proxy_queue_totals::{DEFAULT_JOB_DURATION_SECONDS, core_seconds};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunningJob {
    pub job_id: String,
    pub assigned_at: NaiveDateTime,
    pub expected_work: JobTotals,
}

impl RunningJob {
    fn remaining_job_totals(&self, now: NaiveDateTime) -> JobTotals {
        let expected = self.expected_work;
        let elapsed_seconds =
            u64::try_from((now - self.assigned_at).num_seconds()).unwrap_or_default();
        let done = core_seconds(expected.millicores, elapsed_seconds);
        let least = core_seconds(expected.millicores, DEFAULT_JOB_DURATION_SECONDS);
        JobTotals {
            core_seconds: expected.core_seconds.saturating_sub(done).max(least),
            ..expected
        }
    }
}

pub(crate) fn running_jobs_with_expected_work(worker: &WorkerShared) -> Vec<RunningJob> {
    worker
        .assigned_jobs
        .iter()
        .filter(|(_, job)| job.expected_work.jobs > 0)
        .map(|(job_id, job)| RunningJob {
            job_id: job_id.clone(),
            assigned_at: job.assigned_at,
            expected_work: job.expected_work,
        })
        .collect()
}

pub(crate) fn assignment_created_at(assignment_id: DispatchedJobId) -> Option<NaiveDateTime> {
    let (seconds, nanoseconds) = assignment_id.into_inner().get_timestamp()?.to_unix();
    DateTime::from_timestamp(seconds.try_into().ok()?, nanoseconds).map(|at| at.naive_utc())
}

pub(crate) fn sum_running_job_totals_by_worker(
    running_jobs_by_worker: impl IntoIterator<Item = (String, Vec<RunningJob>)>,
    now: NaiveDateTime,
) -> Vec<(String, JobTotals)> {
    let mut totals: Vec<(String, JobTotals)> = running_jobs_by_worker
        .into_iter()
        .filter(|(_, jobs)| !jobs.is_empty())
        .map(|(worker, jobs)| {
            let sum = jobs.iter().map(|job| job.remaining_job_totals(now)).sum();
            (worker, sum)
        })
        .collect();
    totals.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    totals
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;

    use super::*;

    #[test]
    fn a_running_job_past_its_estimate_counts_60_seconds() {
        let now = gradient_types::now();
        let assigned = |seconds_ago| RunningJob {
            job_id: "build:a".into(),
            assigned_at: now - TimeDelta::seconds(seconds_ago),
            expected_work: JobTotals {
                jobs: 1,
                exec_jobs: 0,
                core_seconds: 1_500,
                millicores: 2_500,
                ram_mb: 4_096,
            },
        };
        for (seconds_ago, left) in [
            (-30, 1_500),
            (0, 1_500),
            (200, 1_000),
            (599, 150),
            (9_000, 150),
        ] {
            assert_eq!(
                assigned(seconds_ago).remaining_job_totals(now),
                JobTotals {
                    core_seconds: left,
                    ..assigned(0).expected_work
                },
                "{seconds_ago} seconds after the assignment"
            );
        }

        let jobs = vec![assigned(200), assigned(9_000)];
        assert_eq!(
            sum_running_job_totals_by_worker(
                [("w2".to_owned(), jobs), ("w1".to_owned(), Vec::new())],
                now
            ),
            vec![(
                "w2".to_owned(),
                JobTotals {
                    jobs: 2,
                    exec_jobs: 0,
                    core_seconds: 1_150,
                    millicores: 5_000,
                    ram_mb: 8_192,
                }
            )]
        );
    }
}
