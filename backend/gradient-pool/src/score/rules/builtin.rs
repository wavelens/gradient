/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::score::context::{InstanceContext, JobKindContext};
use crate::score::rule::{JobContext, ScoreRule, WorkerContext};

#[derive(Debug)]
pub struct WaitTimeRule {
    pub gain: f64,
    pub fallback_avg_secs: f64,
    pub cap: f64,
}

impl Default for WaitTimeRule {
    fn default() -> Self {
        Self {
            gain: crate::score::weights::WAIT_TIME_GAIN,
            fallback_avg_secs: crate::score::weights::WAIT_TIME_FALLBACK_AVG_SECS,
            cap: crate::score::weights::WAIT_TIME_CAP,
        }
    }
}

impl ScoreRule for WaitTimeRule {
    fn name(&self) -> &'static str {
        "WaitTimeRule"
    }

    fn score(
        &self,
        job: &JobContext<'_>,
        _worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> f64 {
        let waited = (job.now - job.ready_at).num_seconds().max(0) as f64;
        let avg = instance.wait_secs.w1h_or(self.fallback_avg_secs);
        if avg <= 0.0 {
            return if waited > 0.0 { self.cap } else { 0.0 };
        }

        (self.gain * (waited / avg)).min(self.cap)
    }

    fn description(&self) -> &'static str {
        "Grows with how long a job has been waiting in the queue, preventing starvation of jobs the other rules keep deprioritizing."
    }
}

#[derive(Debug, Default)]
pub struct ReadySecondsRule;

impl ScoreRule for ReadySecondsRule {
    fn name(&self) -> &'static str {
        "ReadySecondsRule"
    }

    fn score(
        &self,
        job: &JobContext<'_>,
        _worker: &WorkerContext<'_>,
        _instance: &InstanceContext,
    ) -> f64 {
        (job.now - job.ready_at).num_seconds().max(0) as f64
    }

    fn description(&self) -> &'static str {
        "Scores a job with the seconds since all its dependencies finished. Jobs leave the queue oldest first."
    }
}

#[derive(Debug)]
pub struct ReserveFetchWorkersRule {
    pub penalty: f64,
}

impl Default for ReserveFetchWorkersRule {
    fn default() -> Self {
        Self {
            penalty: crate::score::weights::RESERVE_FETCH_PENALTY,
        }
    }
}

impl ScoreRule for ReserveFetchWorkersRule {
    fn name(&self) -> &'static str {
        "ReserveFetchWorkersRule"
    }

    fn score(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> f64 {
        let cached_eval = matches!(job.job.kind(), JobKindContext::Eval(e) if !e.fetch_flake);
        if !(worker.fetches_flakes && cached_eval) {
            return 0.0;
        }

        let spare = if instance.total_workers > 0 {
            instance.idle_workers as f64 / instance.total_workers as f64
        } else {
            0.0
        };

        -self.penalty * (1.0 - spare).clamp(0.0, 1.0)
    }

    fn description(&self) -> &'static str {
        "Keeps workers that can fetch flakes free for flake fetches by penalizing them for cached evaluations, easing off as idle workers appear."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::NO_ESTIMATE;
    use crate::score::context::{ScoredBuild, ScoredJob};
    use gradient_types::ids::ProjectId;

    fn build_job(arch: &'static str) -> ScoredJob<'static> {
        ScoredJob::new_build(
            "test",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: arch,
                ..Default::default()
            },
        )
    }

    fn eval_job(fetch_flake: bool) -> ScoredJob<'static> {
        ScoredJob::new_eval("test", ProjectId::now_v7(), fetch_flake, &NO_ESTIMATE)
    }

    fn worker<'a>(archs: &'a [String], fetches_flakes: bool) -> WorkerContext<'a> {
        WorkerContext {
            architectures: archs,
            fetches_flakes,
            ..Default::default()
        }
    }

    #[test]
    fn wait_time_longer_wait_scores_higher_but_capped() {
        let rule = WaitTimeRule::default();
        let job = build_job("x86_64-linux");
        let archs = vec!["x86_64-linux".to_string()];
        let w = worker(&archs, false);
        let now = gradient_types::now();

        let ctx_fresh = JobContext {
            job: &job,
            queued_at: now,
            ready_at: now,
            now,
            ..Default::default()
        };
        let ctx_mid = JobContext {
            job: &job,
            queued_at: now - chrono::Duration::seconds(60),
            ready_at: now - chrono::Duration::seconds(60),
            now,
            ..Default::default()
        };
        let ctx_ancient = JobContext {
            job: &job,
            queued_at: now - chrono::Duration::seconds(10_000),
            ready_at: now - chrono::Duration::seconds(10_000),
            now,
            ..Default::default()
        };

        let fresh = rule.score(&ctx_fresh, &w, &InstanceContext::default());
        let mid = rule.score(&ctx_mid, &w, &InstanceContext::default());
        let ancient = rule.score(&ctx_ancient, &w, &InstanceContext::default());

        assert!(fresh < mid, "older should score higher: {fresh} vs {mid}");
        assert!(
            mid < ancient,
            "even older should score higher: {mid} vs {ancient}"
        );
        assert!(
            ancient <= rule.cap + 1.0,
            "ancient must be capped at {}, got {ancient}",
            rule.cap
        );
        assert!(
            ancient > 1140.0,
            "ancient must clear the soft-cap budget for anti-starvation, got {ancient}"
        );
    }

    #[test]
    fn reserve_rule_penalizes_fetch_worker_for_cached_eval_only() {
        let rule = ReserveFetchWorkersRule::default();
        let cached_eval = eval_job(false);
        let fetch_eval = eval_job(true);
        let build = build_job("x86_64-linux");

        let archs: Vec<String> = vec![];
        let fetch_w = worker(&archs, true);
        let eval_w = worker(&archs, false);
        let now = gradient_types::now();

        let inst_full = crate::score::context::InstanceContext {
            total_workers: 4,
            idle_workers: 0,
            ..Default::default()
        };
        let inst_idle = crate::score::context::InstanceContext {
            total_workers: 4,
            idle_workers: 4,
            ..Default::default()
        };

        let ctx_cached = JobContext {
            job: &cached_eval,
            queued_at: now,
            ready_at: now,
            now,
            ..Default::default()
        };
        let ctx_fetch = JobContext {
            job: &fetch_eval,
            queued_at: now,
            ready_at: now,
            now,
            ..Default::default()
        };
        let ctx_build = JobContext {
            job: &build,
            queued_at: now,
            ready_at: now,
            now,
            ..Default::default()
        };

        assert!(
            (rule.score(&ctx_cached, &fetch_w, &inst_full) - (-300.0)).abs() < 1e-9,
            "full penalty when no idle workers"
        );
        assert_eq!(
            rule.score(&ctx_cached, &fetch_w, &inst_idle),
            0.0,
            "fully relaxed when all workers idle"
        );
        assert_eq!(
            rule.score(&ctx_cached, &eval_w, &InstanceContext::default()),
            0.0,
            "eval-only worker not penalized"
        );
        assert_eq!(
            rule.score(&ctx_fetch, &fetch_w, &InstanceContext::default()),
            0.0,
            "fetch-only eval not penalized"
        );
        assert_eq!(
            rule.score(&ctx_build, &fetch_w, &InstanceContext::default()),
            0.0,
            "build job not penalized"
        );
    }
}
