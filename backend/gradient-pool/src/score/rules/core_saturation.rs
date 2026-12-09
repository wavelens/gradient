/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::estimate::cores::expected_millicores;
use crate::score::context::{InstanceContext, WorkerMetricsView};
use crate::score::rule::{CandidateEstimate, JobContext, ScoreRule, WorkerContext};
use crate::score::weights::MIN_PARALLEL_BUILD_GAIN;

pub fn parallel_throughput_gain(running_builds: u32, slowdown_per_extra_build: f64) -> f64 {
    if running_builds == 0 {
        return f64::INFINITY;
    }
    let n = f64::from(running_builds);
    let k = slowdown_per_extra_build;
    (n + 1.0) / n * (1.0 + k * n) / (1.0 + k * (n + 1.0)) - 1.0
}

#[derive(Debug, Default)]
pub struct CoreSaturationRule;

impl CoreSaturationRule {
    pub const NAME: &'static str = "CoreSaturationRule";
}

fn exceeds_cpu_capacity(
    metrics: &WorkerMetricsView,
    job: &JobContext<'_>,
    instance: &InstanceContext,
) -> bool {
    let expected = expected_millicores(job.build_estimate(), instance, metrics.full_cores());
    let capacity = u64::from(metrics.cpu_count) * 1000;
    u64::from(metrics.running_build_millicores) + u64::from(expected) > capacity
}

fn extra_build_gains_too_little(
    metrics: &WorkerMetricsView,
    worker: &WorkerContext<'_>,
    instance: &InstanceContext,
) -> bool {
    let slowdown = worker
        .worker_id
        .map_or(instance.fallback_slowdown_per_extra_build, |id| {
            instance.learned_slowdown_per_extra_build(id)
        });
    slowdown.is_some_and(|k| {
        parallel_throughput_gain(metrics.assigned_build_job_count, k) < MIN_PARALLEL_BUILD_GAIN
    })
}

impl ScoreRule for CoreSaturationRule {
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
        instance: &InstanceContext,
        _estimate: &CandidateEstimate,
    ) -> bool {
        let Some(metrics) = worker.metrics.as_ref() else {
            return false;
        };
        job.job.build().is_some()
            && metrics.assigned_build_job_count > 0
            && (exceeds_cpu_capacity(metrics, job, instance)
                || extra_build_gains_too_little(metrics, worker, instance))
    }

    fn description(&self) -> &'static str {
        "Builds wait on a worker when reserved cores reach full capacity. Builds also wait where one more parallel build can raise throughput by less than 5 percent. Always allow the first build on a worker. Only the core limit can block a build if learned slowdown per extra build is absent."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::BuildEstimate;
    use crate::score::context::ScoredJob;
    use gradient_types::ids::ProjectId;

    fn build_job(avg_cores: Option<f64>) -> ScoredJob<'static> {
        let estimate = BuildEstimate {
            avg_cores,
            ..Default::default()
        };
        ScoredJob::new_build(
            "test",
            ProjectId::now_v7(),
            "x86_64-linux",
            false,
            false,
            None,
            None,
            0.0,
            Box::leak(Box::new(estimate)),
        )
    }

    fn eval_job() -> ScoredJob<'static> {
        ScoredJob::new_eval(
            "eval",
            ProjectId::now_v7(),
            true,
            Box::leak(Box::new(BuildEstimate::default())),
        )
    }

    fn vetoed(job: &ScoredJob<'_>, metrics: WorkerMetricsView, slowdown: Option<f64>) -> bool {
        let ctx = JobContext {
            job,
            ..Default::default()
        };
        let worker = WorkerContext {
            metrics: Some(metrics),
            ..Default::default()
        };
        let instance = InstanceContext {
            fallback_slowdown_per_extra_build: slowdown,
            ..Default::default()
        };
        let estimate = CandidateEstimate::new(&ctx, &worker, &instance);
        CoreSaturationRule.veto(&ctx, &worker, &instance, &estimate)
    }

    fn worker_with(assigned: u32, reserved_millicores: u32) -> WorkerMetricsView {
        WorkerMetricsView {
            cpu_count: 16,
            assigned_build_job_count: assigned,
            running_build_millicores: reserved_millicores,
            ..Default::default()
        }
    }

    #[test]
    fn first_build_is_never_vetoed() {
        let job = build_job(Some(32.0));
        assert!(!vetoed(&job, worker_with(0, 0), Some(0.08)));
    }

    #[test]
    fn build_is_vetoed_when_expected_cores_exceed_cpu_count() {
        let job = build_job(Some(2.0));
        assert!(vetoed(&job, worker_with(1, 15_000), None));
        assert!(!vetoed(&job, worker_with(1, 14_000), None));
    }

    #[test]
    fn throughput_limit_stops_at_about_ten_builds_with_eight_percent_slowdown() {
        let job = build_job(None);
        assert!(!vetoed(&job, worker_with(9, 0), Some(0.08)));
        assert!(vetoed(&job, worker_with(11, 0), Some(0.08)));
    }

    #[test]
    fn no_learned_slowdown_means_only_slot_limit() {
        let job = build_job(None);
        assert!(!vetoed(&job, worker_with(15, 0), None));
    }

    #[test]
    fn throughput_gain_boundary_at_four_percent() {
        assert!(parallel_throughput_gain(12, 0.04) >= MIN_PARALLEL_BUILD_GAIN);
        assert!(parallel_throughput_gain(13, 0.04) < MIN_PARALLEL_BUILD_GAIN);
    }

    #[test]
    fn eval_jobs_are_never_vetoed() {
        assert!(!vetoed(&eval_job(), worker_with(20, 20_000), Some(0.5)));
    }
}
