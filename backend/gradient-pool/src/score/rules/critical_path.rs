/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::score::context::InstanceContext;
use crate::score::rule::{JobContext, ScoreRule, WorkerContext};
use crate::score::weights::CRITICAL_PATH_SCORE_CAP;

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
        CRITICAL_PATH_SCORE_CAP * job.job.build().map_or(0.0, |b| b.chain_priority())
    }

    fn description(&self) -> &'static str {
        "Scores follow each build's share of the longest remaining chain in the evaluation, counted from that build. A larger share can give a higher score. A depth weight can also multiply the score. That depth weight can equal 1 at 2 minutes for the longest chain seen in the evaluation. The scheduler can then start steps of long chains earlier, up to chain completion. Shallow evaluations show little improvement. A cap can preserve the priority of user-prioritized builds. Set the cap below the priority boost from the Quality of Service rule."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::NO_ESTIMATE;
    use crate::score::context::{ChainRank, ScoredJob};
    use crate::score::rules::qos::QosRule;
    use gradient_types::ids::ProjectId;

    fn build_job(chain: ChainRank) -> ScoredJob<'static> {
        ScoredJob::new_build(
            "j",
            ProjectId::now_v7(),
            "x86_64-linux",
            false,
            false,
            None,
            None,
            &NO_ESTIMATE,
        )
        .with_chain_rank(chain)
    }

    fn chain_rank(priority: f64) -> ChainRank {
        ChainRank {
            priority,
            is_chain_step: false,
        }
    }

    fn score(job: &ScoredJob<'_>) -> f64 {
        let ctx = JobContext {
            job,
            ..Default::default()
        };
        CriticalPathRule.score(&ctx, &WorkerContext::default(), &InstanceContext::default())
    }

    #[test]
    fn points_are_the_cap_times_chain_priority() {
        assert_eq!(score(&build_job(chain_rank(0.0))), 0.0);
        assert_eq!(score(&build_job(chain_rank(0.5))), 1000.0);
        assert_eq!(score(&build_job(chain_rank(1.0))), CRITICAL_PATH_SCORE_CAP);
    }

    #[test]
    fn prioritized_build_still_wins() {
        let job = build_job(chain_rank(1.0));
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
