/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::score::context::InstanceContext;
use crate::score::rule::{JobContext, ScoreRule, WorkerContext};
use crate::score::weights::{CRITICAL_PATH_SCORE_CAP, CRITICAL_PATH_WAIT_TIME_GAIN};

#[derive(Debug)]
pub struct CriticalPathRule;

impl ScoreRule for CriticalPathRule {
    fn name(&self) -> &'static str {
        "CriticalPathRule"
    }

    fn score(
        &self,
        job: &JobContext<'_>,
        _worker: &WorkerContext<'_>,
        _instance: &InstanceContext,
    ) -> f64 {
        let seconds = job.job.build().map_or(0.0, |b| b.critical_path_seconds());
        (CRITICAL_PATH_WAIT_TIME_GAIN * seconds).min(CRITICAL_PATH_SCORE_CAP)
    }

    fn description(&self) -> &'static str {
        "The score can increase with the estimated build time in seconds of the longest chain of unfinished builds that wait on this build (itself included). The scheduler can then start the build with the most work waiting on it first. A cap lower than the priority lift of the Quality of Service rule can keep user-prioritized builds prioritized."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::NO_ESTIMATE;
    use crate::score::context::ScoredJob;
    use crate::score::rules::qos::QosRule;
    use gradient_types::ids::ProjectId;

    fn build_job(critical_path_seconds: f64) -> ScoredJob<'static> {
        ScoredJob::new_build(
            "j",
            ProjectId::now_v7(),
            "x86_64-linux",
            false,
            false,
            None,
            None,
            critical_path_seconds,
            &NO_ESTIMATE,
        )
    }

    fn score(job: &ScoredJob<'_>) -> f64 {
        let ctx = JobContext {
            job,
            ..Default::default()
        };
        CriticalPathRule.score(&ctx, &WorkerContext::default(), &InstanceContext::default())
    }

    #[test]
    fn points_grow_with_seconds_and_cap() {
        assert!(score(&build_job(3.0)) < score(&build_job(300.0)));
        assert_eq!(score(&build_job(1.0e9)), CRITICAL_PATH_SCORE_CAP);
        assert_eq!(score(&build_job(2.0e9)), CRITICAL_PATH_SCORE_CAP);
    }

    #[test]
    fn prioritized_build_still_wins() {
        let job = build_job(1.0e9);
        let ctx = JobContext {
            job: &job,
            prioritized: true,
            ..Default::default()
        };
        let qos =
            QosRule::default().score(&ctx, &WorkerContext::default(), &InstanceContext::default());
        assert!(qos > score(&job));
    }
}
