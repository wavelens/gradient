/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::score::context::InstanceContext;
use crate::score::rule::{CandidateEstimate, JobContext, ScoreRule, WorkerContext};

#[derive(Debug, Default)]
pub struct RecentRejectionRule;

impl RecentRejectionRule {
    pub const NAME: &'static str = "RecentRejectionRule";
}

impl ScoreRule for RecentRejectionRule {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn score(
        &self,
        _job: &JobContext<'_>,
        _worker: &WorkerContext<'_>,
        _instance: &InstanceContext,
    ) -> f64 {
        0.0
    }

    fn veto(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        _instance: &InstanceContext,
        _estimate: &CandidateEstimate,
    ) -> bool {
        worker
            .rejected_job_ids
            .is_some_and(|rejected| rejected.contains(job.job.job_id))
    }

    fn description(&self) -> &'static str {
        "The worker that rejected a build or evaluation doesn't receive it again for 30 minutes. The hold applies only when another connected worker that hasn't rejected the job can run that job."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::NO_ESTIMATE;
    use crate::score::context::ScoredJob;
    use gradient_types::ids::ProjectId;
    use std::collections::HashSet;

    fn vetoed(job_id: &str, rejected: &HashSet<String>) -> bool {
        let job = ScoredJob::new_build(
            job_id,
            ProjectId::now_v7(),
            "x86_64-linux",
            false,
            false,
            None,
            None,
            0.0,
            &NO_ESTIMATE,
        );
        let ctx = JobContext {
            job: &job,
            ..Default::default()
        };
        let worker = WorkerContext {
            rejected_job_ids: Some(rejected),
            ..Default::default()
        };
        let instance = InstanceContext::default();
        let estimate = CandidateEstimate::new(&ctx, &worker, &instance);
        RecentRejectionRule.veto(&ctx, &worker, &instance, &estimate)
    }

    #[test]
    fn vetoes_only_the_job_the_worker_rejected() {
        let rejected = HashSet::from(["b:rejected".to_owned()]);

        assert!(vetoed("b:rejected", &rejected));
        assert!(!vetoed("b:other", &rejected));
    }
}
