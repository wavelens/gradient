/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::estimate::cores::{MIN_RESERVED_MILLICORES, expected_millicores};
use crate::score::context::{InstanceContext, WorkerMetricsView};
use crate::score::rule::{CandidateEstimate, JobContext, ScoreRule, WorkerContext};
use crate::score::weights::MIN_MARGINAL_THROUGHPUT;

pub fn extra_build_throughput_share(running_builds: u32, slowdown_per_extra_build: f64) -> f64 {
    let n = f64::from(running_builds);
    let k = slowdown_per_extra_build;
    1.0 / ((1.0 + k * n) * (1.0 + k * (n + 1.0)))
}

#[derive(Debug, Default)]
pub struct CoreSaturationRule;

impl CoreSaturationRule {
    pub const NAME: &'static str = "CoreSaturationRule";
}

fn exceeds_cpu_capacity(metrics: &WorkerMetricsView, extra_millicores: u32) -> bool {
    let capacity = u64::from(metrics.cpu_count) * 1000;
    u64::from(metrics.running_build_millicores) + u64::from(extra_millicores) > capacity
}

fn job_exceeds_cpu_capacity(
    metrics: &WorkerMetricsView,
    job: &JobContext<'_>,
    instance: &InstanceContext,
) -> bool {
    let expected = expected_millicores(job.build_estimate(), instance, metrics.full_cores());
    exceeds_cpu_capacity(metrics, expected)
}

fn smallest_build_exceeds_cpu_capacity(metrics: &WorkerMetricsView) -> bool {
    metrics.running_build_millicores > 0 && exceeds_cpu_capacity(metrics, MIN_RESERVED_MILLICORES)
}

fn extra_build_gains_too_little(
    metrics: &WorkerMetricsView,
    worker: &WorkerContext<'_>,
    instance: &InstanceContext,
) -> bool {
    instance
        .learned_slowdown_per_extra_build(worker.worker_id)
        .is_some_and(|k| {
            extra_build_throughput_share(metrics.assigned_build_job_count, k)
                < MIN_MARGINAL_THROUGHPUT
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
        job.is_derivation_build()
            && metrics.assigned_build_job_count > 0
            && (job_exceeds_cpu_capacity(metrics, job, instance)
                || extra_build_gains_too_little(metrics, worker, instance))
    }

    fn vetoes_all_builds(&self, worker: &WorkerContext<'_>, instance: &InstanceContext) -> bool {
        worker.metrics.as_ref().is_some_and(|metrics| {
            metrics.assigned_build_job_count > 0
                && (smallest_build_exceeds_cpu_capacity(metrics)
                    || extra_build_gains_too_little(metrics, worker, instance))
        })
    }

    fn description(&self) -> &'static str {
        "Builds wait on the worker after reserved cores fill up. A build can also wait if one more parallel build can add less than 30 percent of the throughput of one build alone. The worker can always allow its first build. Only the core limit can block a build when no learned slowdown per extra build is present."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::BuildEstimate;
    use crate::score::context::ScoredJob;
    use gradient_types::ids::ProjectId;
    use gradient_wire::types::BuildSpecKind;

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
    fn throughput_limit_stops_at_ten_builds_with_eight_percent_slowdown() {
        let job = build_job(None);
        assert!(!vetoed(&job, worker_with(9, 0), Some(0.08)));
        assert!(vetoed(&job, worker_with(10, 0), Some(0.08)));
    }

    #[test]
    fn no_slowdown_never_limits_parallel_builds() {
        let job = build_job(None);
        assert!(!vetoed(&job, worker_with(60, 0), Some(0.0)));
    }

    #[test]
    fn no_learned_slowdown_means_only_slot_limit() {
        let job = build_job(None);
        assert!(!vetoed(&job, worker_with(15, 0), None));
    }

    #[test]
    fn marginal_throughput_boundary_at_four_percent() {
        assert!(extra_build_throughput_share(20, 0.04) >= MIN_MARGINAL_THROUGHPUT);
        assert!(extra_build_throughput_share(21, 0.04) < MIN_MARGINAL_THROUGHPUT);
    }

    #[test]
    fn the_slowdown_learned_for_the_worker_overrides_the_fleet_slowdown() {
        let job = build_job(None);
        let ctx = JobContext {
            job: &job,
            ..Default::default()
        };
        let instance = InstanceContext {
            contention_per_worker: [("slow".to_owned(), 0.08)].into(),
            fallback_slowdown_per_extra_build: Some(0.0),
            ..Default::default()
        };
        let vetoed_on = |worker_id| {
            let worker = WorkerContext {
                metrics: Some(worker_with(12, 0)),
                worker_id: Some(worker_id),
                ..Default::default()
            };
            let estimate = CandidateEstimate::new(&ctx, &worker, &instance);
            CoreSaturationRule.veto(&ctx, &worker, &instance, &estimate)
        };

        assert!(vetoed_on("slow"));
        assert!(!vetoed_on("other"));
    }

    fn vetoes_all(metrics: WorkerMetricsView, slowdown: Option<f64>) -> bool {
        let worker = WorkerContext {
            metrics: Some(metrics),
            ..Default::default()
        };
        let instance = InstanceContext {
            fallback_slowdown_per_extra_build: slowdown,
            ..Default::default()
        };
        CoreSaturationRule.vetoes_all_builds(&worker, &instance)
    }

    #[test]
    fn a_worker_vetoes_all_builds_when_no_build_fits_its_cores_or_throughput() {
        assert!(vetoes_all(worker_with(10, 0), Some(0.08)));
        assert!(!vetoes_all(worker_with(9, 0), Some(0.08)));
        assert!(vetoes_all(worker_with(2, 15_950), None));
        assert!(!vetoes_all(worker_with(2, 15_900), None));
        assert!(!vetoes_all(worker_with(0, 0), Some(0.5)));
    }

    #[test]
    fn without_build_metrics_a_worker_never_vetoes_all_builds() {
        let unmeasured = WorkerMetricsView {
            assigned_build_job_count: 40,
            ..Default::default()
        };
        assert!(!vetoes_all(unmeasured, None));
    }

    #[test]
    fn only_derivation_builds_are_vetoed() {
        let vetoed_as = |kind: BuildSpecKind, outputs_present: bool| {
            let job = build_job(Some(2.0)).with_build_spec_kind(kind);
            let ctx = JobContext {
                job: &job,
                outputs_present,
                ..Default::default()
            };
            let worker = WorkerContext {
                metrics: Some(worker_with(20, 16_000)),
                ..Default::default()
            };
            let instance = InstanceContext {
                fallback_slowdown_per_extra_build: Some(0.5),
                ..Default::default()
            };
            let estimate = CandidateEstimate::new(&ctx, &worker, &instance);
            CoreSaturationRule.veto(&ctx, &worker, &instance, &estimate)
        };

        assert!(vetoed_as(BuildSpecKind::Build, false));
        assert!(!vetoed_as(BuildSpecKind::Build, true));
        assert!(!vetoed_as(BuildSpecKind::Substitute, false));
        assert!(!vetoed_as(BuildSpecKind::Download, false));
    }

    #[test]
    fn eval_jobs_are_never_vetoed() {
        assert!(!vetoed(&eval_job(), worker_with(20, 20_000), Some(0.5)));
    }
}
