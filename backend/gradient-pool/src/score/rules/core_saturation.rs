/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::estimate::MILLISECONDS_PER_SECOND;
use crate::estimate::cores::{MIN_RESERVED_MILLICORES, expected_millicores};
use crate::estimate::phase_capacity::{
    CapacityCheck, FlatCoreCheckReason, PhaseOverlapCheck, WorkerCapacity,
    candidate_peak_cpu_ram_builds, phase_overlap_check,
};
use crate::score::context::{InstanceContext, ScoredBuild, WorkerMetricsView};
use crate::score::rule::{CandidateEstimate, JobContext, ScoreRule, WorkerContext};
use crate::score::weights::{
    MAX_CHAIN_STEP_EXTRA_SECONDS, MIN_MARGINAL_THROUGHPUT, REFERENCE_CORES,
};

pub fn extra_build_throughput_share(running_builds: u32, slowdown_per_extra_build: f64) -> f64 {
    let n = f64::from(running_builds);
    let k = slowdown_per_extra_build;
    1.0 / ((1.0 + k * n) * (1.0 + k * (n + 1.0)))
}

pub fn extra_build_marginal_throughput(
    running_builds: u32,
    relative_build_time: impl Fn(u32) -> f64,
) -> f64 {
    let n = f64::from(running_builds);
    let running_builds_throughput = running_builds
        .checked_sub(1)
        .map_or(0.0, |c| n / relative_build_time(c));
    (n + 1.0) / relative_build_time(running_builds) - running_builds_throughput
}

#[derive(Debug, Default)]
pub struct CoreSaturationRule;

impl CoreSaturationRule {
    pub const NAME: &'static str = "CoreSaturationRule";
}

fn has_phased_running_builds(worker: &WorkerContext<'_>) -> bool {
    worker
        .running_build_phases
        .iter()
        .any(|timeline| !timeline.usage_phases.is_empty())
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped positive build duration in milliseconds"
)]
fn candidate_phase_overlap(
    metrics: &WorkerMetricsView,
    job: &JobContext<'_>,
    worker: &WorkerContext<'_>,
    instance: &InstanceContext,
    estimate: &CandidateEstimate,
) -> Option<PhaseOverlapCheck> {
    if !has_phased_running_builds(worker) {
        return None;
    }
    let build_estimate = job.build_estimate();
    let expected_cpu = expected_millicores(build_estimate, instance, metrics.full_cores());
    let expected_ram = estimate.core_choice.as_ref().map_or(0, |choice| {
        choice.need.reserved_mb(instance.unmeasured_build_ram_mb())
    });
    let duration_ms = ((estimate.time.build_secs * MILLISECONDS_PER_SECOND).round() as u64).max(1);
    Some(phase_overlap_check(
        worker.running_build_phases,
        duration_ms,
        &metrics.cap_phase_cpu_use(&build_estimate.usage_phases),
        expected_cpu,
        expected_ram,
        WorkerCapacity {
            cpu_millicores: u64::from(metrics.cpu_count) * 1000,
            ram_mb: metrics.ram_total_mb,
        },
    ))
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

fn extra_build_gains_too_little_at(
    running_builds: u32,
    worker: &WorkerContext<'_>,
    instance: &InstanceContext,
) -> bool {
    if running_builds == 0 {
        return false;
    }
    if let Some(curve) = instance.build_time_curve(worker.worker_id) {
        return extra_build_marginal_throughput(running_builds, |c| curve.relative_build_time(c))
            < MIN_MARGINAL_THROUGHPUT;
    }
    instance
        .learned_slowdown_per_extra_build(worker.worker_id)
        .is_some_and(|k| extra_build_throughput_share(running_builds, k) < MIN_MARGINAL_THROUGHPUT)
}

fn extra_build_gains_too_little(
    metrics: &WorkerMetricsView,
    worker: &WorkerContext<'_>,
    instance: &InstanceContext,
) -> bool {
    extra_build_gains_too_little_at(metrics.assigned_build_job_count, worker, instance)
}

fn parallel_slowdown_seconds(
    job: &JobContext<'_>,
    metrics: &WorkerMetricsView,
    worker: &WorkerContext<'_>,
    instance: &InstanceContext,
) -> Option<f64> {
    let build_seconds = job.build_estimate().build_ms(REFERENCE_CORES)? / MILLISECONDS_PER_SECOND;
    let alone = instance.relative_build_time(worker.worker_id, 0)?;
    let beside_running_builds =
        instance.relative_build_time(worker.worker_id, metrics.assigned_build_job_count)?;
    Some(build_seconds * (beside_running_builds / alone - 1.0))
}

pub fn worker_can_take_chain_step_past_limit(
    worker: &WorkerContext<'_>,
    instance: &InstanceContext,
) -> bool {
    worker.metrics.as_ref().is_some_and(|metrics| {
        metrics.assigned_build_job_count > 0
            && metrics.chain_step_builds_over_limit == 0
            && !smallest_build_exceeds_cpu_capacity(metrics)
            && extra_build_gains_too_little(metrics, worker, instance)
    })
}

pub fn candidate_capacity_check(
    job: &JobContext<'_>,
    worker: &WorkerContext<'_>,
    instance: &InstanceContext,
    estimate: &CandidateEstimate,
) -> Option<CapacityCheck> {
    if !job.is_derivation_build() {
        return None;
    }
    let flat = |reason| Some(CapacityCheck::FlatCoreCheck { reason });
    let Some(metrics) = worker.metrics.as_ref() else {
        return flat(FlatCoreCheckReason::NoWorkerMetrics);
    };
    if metrics.assigned_build_job_count == 0 {
        return flat(FlatCoreCheckReason::NoBuildAssigned);
    }
    candidate_phase_overlap(metrics, job, worker, instance, estimate)
        .map(CapacityCheck::PhaseOverlap)
        .or_else(|| flat(FlatCoreCheckReason::NoRunningBuildWithPhases))
}

pub fn chain_step_skips_throughput_limit(
    job: &JobContext<'_>,
    worker: &WorkerContext<'_>,
    instance: &InstanceContext,
) -> bool {
    worker.metrics.as_ref().is_some_and(|metrics| {
        let fits_cpu = if has_phased_running_builds(worker) {
            let estimate = CandidateEstimate::new(job, worker, instance);
            candidate_phase_overlap(metrics, job, worker, instance, &estimate).is_none_or(
                |overlap| {
                    overlap.worker_cpu_millicores == 0
                        || overlap.peaks.peak_cpu_millicores <= overlap.worker_cpu_millicores
                },
            )
        } else {
            !job_exceeds_cpu_capacity(metrics, job, instance)
        };
        job.job.build().is_some_and(ScoredBuild::is_chain_step)
            && job.missing_count == 0
            && worker_can_take_chain_step_past_limit(worker, instance)
            && fits_cpu
            && parallel_slowdown_seconds(job, metrics, worker, instance)
                .is_some_and(|seconds| seconds <= MAX_CHAIN_STEP_EXTRA_SECONDS)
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
        estimate: &CandidateEstimate,
    ) -> bool {
        match (
            estimate.capacity_check(job, worker, instance),
            worker.metrics.as_ref(),
        ) {
            (Some(CapacityCheck::PhaseOverlap(overlap)), _) => {
                let peaks = overlap.peaks;
                let cpu_full = overlap.worker_cpu_millicores > 0
                    && peaks.peak_cpu_millicores > overlap.worker_cpu_millicores;
                let ram_full =
                    overlap.worker_ram_mb > 0 && peaks.peak_ram_mb > overlap.worker_ram_mb;
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "non-negative effective parallel build count"
                )]
                let effective_running = peaks.effective_parallel_builds.round().max(0.0) as u32;
                let throughput_full =
                    extra_build_gains_too_little_at(effective_running, worker, instance)
                        && !chain_step_skips_throughput_limit(job, worker, instance);
                cpu_full || ram_full || throughput_full
            }
            (
                Some(CapacityCheck::FlatCoreCheck {
                    reason: FlatCoreCheckReason::NoRunningBuildWithPhases,
                }),
                Some(metrics),
            ) => {
                job_exceeds_cpu_capacity(metrics, job, instance)
                    || (extra_build_gains_too_little(metrics, worker, instance)
                        && !chain_step_skips_throughput_limit(job, worker, instance))
            }
            _ => false,
        }
    }

    fn vetoes_all_builds(&self, worker: &WorkerContext<'_>, instance: &InstanceContext) -> bool {
        worker.metrics.as_ref().is_some_and(|metrics| {
            if metrics.assigned_build_job_count == 0 {
                return false;
            }
            if has_phased_running_builds(worker) {
                let probe = candidate_peak_cpu_ram_builds(
                    worker.running_build_phases,
                    1_000,
                    &[],
                    MIN_RESERVED_MILLICORES,
                    0,
                );
                let cpu_capacity = u64::from(metrics.cpu_count) * 1000;
                let cpu_full = cpu_capacity > 0 && probe.peak_cpu_millicores > cpu_capacity;
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "non-negative effective parallel build count"
                )]
                let effective_running = probe.effective_parallel_builds.round().max(0.0) as u32;
                return cpu_full
                    || extra_build_gains_too_little_at(effective_running, worker, instance);
            }
            smallest_build_exceeds_cpu_capacity(metrics)
                || extra_build_gains_too_little(metrics, worker, instance)
        })
    }

    fn description(&self) -> &'static str {
        "Build jobs wait on workers after reserved cores are full. Build jobs can also wait if one more parallel build would add less than 30 percent of single-build throughput. A worker can always accept the first build. Only the core limit can block a build without a measured curve of build time or a learned slowdown for each extra build. A worker can let a chain step with all inputs pass the throughput limit. The condition is a slowdown that can cost at most 10 seconds for that step. Each worker can accept one such build. The core limit can still block builds."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::BuildEstimate;
    use crate::score::context::{
        BuildTimeEffect, ChainRank, RelativeBuildTimeCurve, ScoredBuild, ScoredJob,
    };
    use gradient_types::ids::ProjectId;
    use gradient_wire::types::BuildSpecKind;

    fn build_job(avg_cores: Option<f64>) -> ScoredJob<'static> {
        build_job_with(avg_cores, ScoredBuild::default())
    }

    fn build_job_with(avg_cores: Option<f64>, build: ScoredBuild<'static>) -> ScoredJob<'static> {
        let estimate = BuildEstimate {
            avg_cores,
            ..Default::default()
        };
        ScoredJob::new_build(
            "test",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                estimate: Box::leak(Box::new(estimate)),
                ..build
            },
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
    fn core_full_worker_cannot_take_chain_step() {
        let instance = InstanceContext {
            fallback_slowdown_per_extra_build: Some(0.08),
            ..Default::default()
        };
        let can_take = |metrics: WorkerMetricsView| {
            let worker = WorkerContext {
                metrics: Some(metrics),
                ..Default::default()
            };
            worker_can_take_chain_step_past_limit(&worker, &instance)
        };

        assert!(can_take(worker_with(10, 0)));
        assert!(!can_take(worker_with(10, 15_950)));
        assert!(!can_take(worker_with(9, 0)));
        assert!(!can_take(WorkerMetricsView {
            chain_step_builds_over_limit: 1,
            ..worker_with(10, 0)
        }));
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
            let job = build_job_with(
                Some(2.0),
                ScoredBuild {
                    build_kind: kind,
                    ..Default::default()
                },
            );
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

    fn curve(points: &[(u32, f64)], slope: f64) -> RelativeBuildTimeCurve {
        let measured = points
            .iter()
            .map(|&(count, r)| {
                let effect = BuildTimeEffect {
                    parallel_count_log_effect: r.ln(),
                    metric_row_count: 1_000_000_000_000,
                };
                (count, effect)
            })
            .collect();
        RelativeBuildTimeCurve::new(&measured, slope, None).expect("a measured curve")
    }

    fn jump_at_three_others() -> RelativeBuildTimeCurve {
        curve(&[(0, 1.0), (1, 1.0), (2, 1.0), (3, 2.5)], 0.04)
    }

    fn vetoed_with_curves(instance: &InstanceContext, worker_id: &str, assigned: u32) -> bool {
        let job = build_job(None);
        let ctx = JobContext {
            job: &job,
            ..Default::default()
        };
        let worker = WorkerContext {
            metrics: Some(worker_with(assigned, 0)),
            worker_id: Some(worker_id),
            ..Default::default()
        };
        let estimate = CandidateEstimate::new(&ctx, &worker, instance);
        CoreSaturationRule.veto(&ctx, &worker, instance, &estimate)
    }

    fn with_worker_curve(curve: RelativeBuildTimeCurve) -> InstanceContext {
        InstanceContext {
            measured_relative_build_time_per_worker: [("w1".to_owned(), curve)].into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_marginal_throughput_counts_the_new_build_against_the_running_ones() {
        let marginal = extra_build_marginal_throughput(3, |c| [1.0, 1.0, 1.0, 2.5][c as usize]);
        assert!((marginal - -1.4).abs() < 1e-9, "marginal {marginal}");
    }

    #[test]
    fn a_measured_jump_stops_admission() {
        let instance = with_worker_curve(jump_at_three_others());

        assert!(!vetoed_with_curves(&instance, "w1", 2));
        assert!(vetoed_with_curves(&instance, "w1", 3));
    }

    #[test]
    fn above_the_measured_counts_the_slope_lets_the_limit_rise() {
        let points: Vec<_> = (0..=3).map(|c| (c, 1.0 + 0.04 * f64::from(c))).collect();
        let instance = with_worker_curve(curve(&points, 0.04));

        assert!(!vetoed_with_curves(&instance, "w1", 10));
        assert!(!vetoed_with_curves(&instance, "w1", 20));
        assert!(vetoed_with_curves(&instance, "w1", 21));
    }

    #[test]
    fn the_worker_curve_overrides_the_fleet_curve() {
        let flat = curve(&[(0, 1.0), (1, 1.0), (2, 1.0), (3, 1.0)], 0.04);
        let instance = InstanceContext {
            fallback_measured_relative_build_time: Some(jump_at_three_others()),
            ..with_worker_curve(flat)
        };

        assert!(!vetoed_with_curves(&instance, "w1", 3));
        assert!(vetoed_with_curves(&instance, "other", 3));
    }

    fn chain_step(build_ms: u64) -> ScoredJob<'static> {
        let estimate = BuildEstimate::fixed(None, Some(build_ms), 3);
        ScoredJob::new_build(
            "chain",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                chain: ChainRank {
                    priority: 1.0,
                    is_chain_step: true,
                },
                estimate: Box::leak(Box::new(estimate)),
                ..Default::default()
            },
        )
    }

    fn vetoed_with_missing_inputs(
        job: &ScoredJob<'_>,
        metrics: WorkerMetricsView,
        missing_count: u32,
    ) -> bool {
        let ctx = JobContext {
            job,
            missing_count,
            ..Default::default()
        };
        let worker = WorkerContext {
            metrics: Some(metrics),
            ..Default::default()
        };
        let instance = InstanceContext {
            fallback_slowdown_per_extra_build: Some(0.08),
            ..Default::default()
        };
        let estimate = CandidateEstimate::new(&ctx, &worker, &instance);
        CoreSaturationRule.veto(&ctx, &worker, &instance, &estimate)
    }

    #[test]
    fn a_chain_step_holding_all_inputs_passes_the_throughput_limit() {
        assert!(!vetoed_with_missing_inputs(
            &chain_step(10_000),
            worker_with(10, 0),
            0
        ));
    }

    #[test]
    fn a_chain_step_losing_more_than_ten_seconds_is_vetoed() {
        assert!(vetoed_with_missing_inputs(
            &chain_step(20_000),
            worker_with(10, 0),
            0
        ));
    }

    #[test]
    fn throughput_limit_vetoes_chain_step_without_build_time() {
        let job = ScoredJob::new_build(
            "chain",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                chain: ChainRank {
                    priority: 1.0,
                    is_chain_step: true,
                },
                ..Default::default()
            },
        );
        assert!(vetoed_with_missing_inputs(&job, worker_with(10, 0), 0));
    }

    #[test]
    fn a_chain_step_missing_an_input_is_vetoed() {
        assert!(vetoed_with_missing_inputs(
            &chain_step(10_000),
            worker_with(10, 0),
            1
        ));
    }

    #[test]
    fn a_worker_takes_one_chain_step_past_its_limit() {
        let one_past_the_limit = WorkerMetricsView {
            chain_step_builds_over_limit: 1,
            ..worker_with(10, 0)
        };
        assert!(vetoed_with_missing_inputs(
            &chain_step(10_000),
            one_past_the_limit,
            0
        ));
    }

    #[test]
    fn a_chain_step_never_passes_the_core_limit() {
        let job = build_job_with(
            Some(2.0),
            ScoredBuild {
                chain: ChainRank {
                    priority: 1.0,
                    is_chain_step: true,
                },
                ..Default::default()
            },
        );
        assert!(vetoed_with_missing_inputs(&job, worker_with(1, 15_000), 0));
    }

    #[test]
    fn without_measurements_the_linear_limit_is_unchanged() {
        for k in [0.04, 0.08] {
            for n in 1..=40 {
                assert_eq!(
                    vetoed(&build_job(None), worker_with(n, 0), Some(k)),
                    extra_build_throughput_share(n, k) < MIN_MARGINAL_THROUGHPUT,
                    "k {k}, n {n}"
                );
            }
        }
    }

    #[test]
    fn phased_running_build_admits_short_build_during_low_cpu_phase_and_blocks_burst_overlap() {
        use crate::estimate::BuildResourceTimeline;
        use gradient_wire::types::ResourceUsageSegment;

        let phases = vec![
            ResourceUsageSegment {
                duration_ms: 600_000,
                avg_millicores: 8_000,
                peak_ram_mb: 25_000,
            },
            ResourceUsageSegment {
                duration_ms: 900_000,
                avg_millicores: 1_000,
                peak_ram_mb: 38_000,
            },
            ResourceUsageSegment {
                duration_ms: 60_000,
                avg_millicores: 120_000,
                peak_ram_mb: 16_000,
            },
        ];
        let running = [BuildResourceTimeline {
            job_key: String::new(),
            elapsed_ms: 700_000,
            remaining_ms: Some(860_000),
            usage_phases: phases,
            flat_cpu_millicores: 128_000,
            flat_ram_mb: 38_000,
            observed_peak_ram_mb: 36_000,
            observed_current_ram_mb: Some(36_000),
            observed_cpu_millicores: Some(1_000),
        }];
        let metrics = WorkerMetricsView {
            cpu_count: 128,
            ram_total_mb: 512_000,
            assigned_build_job_count: 1,
            running_build_millicores: 128_000,
            ..Default::default()
        };
        let worker = WorkerContext {
            metrics: Some(metrics),
            running_build_phases: &running,
            ..Default::default()
        };
        let instance = InstanceContext {
            fallback_slowdown_per_extra_build: Some(0.5),
            ..Default::default()
        };
        assert!(!CoreSaturationRule.vetoes_all_builds(&worker, &instance));

        let short_est = BuildEstimate {
            avg_cores: Some(4.0),
            ..BuildEstimate::fixed(Some(2_000), Some(10_000), 3)
        };
        let short_job = ScoredJob::new_build(
            "short",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                estimate: Box::leak(Box::new(short_est)),
                ..Default::default()
            },
        );
        let short_ctx = JobContext {
            job: &short_job,
            ..Default::default()
        };
        let short_ce = CandidateEstimate::new(&short_ctx, &worker, &instance);
        assert!(!CoreSaturationRule.veto(&short_ctx, &worker, &instance, &short_ce));

        let long_est = BuildEstimate {
            avg_cores: Some(32.0),
            ..BuildEstimate::fixed(Some(2_000), Some(900_000), 3)
        };
        let long_job = ScoredJob::new_build(
            "long",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                estimate: Box::leak(Box::new(long_est)),
                ..Default::default()
            },
        );
        let long_ctx = JobContext {
            job: &long_job,
            ..Default::default()
        };
        let long_ce = CandidateEstimate::new(&long_ctx, &worker, &instance);
        assert!(CoreSaturationRule.veto(&long_ctx, &worker, &instance, &long_ce));
        let Some(CapacityCheck::PhaseOverlap(recorded)) =
            long_ce.capacity_check(&long_ctx, &worker, &instance)
        else {
            panic!("{:?}", long_ce.capacity_check);
        };
        assert!(recorded.peaks.peak_cpu_millicores > recorded.worker_cpu_millicores);
    }

    #[test]
    fn a_flat_core_check_records_its_reason() {
        let job = build_job(Some(2.0));
        let ctx = JobContext {
            job: &job,
            ..Default::default()
        };
        let worker = WorkerContext {
            metrics: Some(worker_with(1, 15_000)),
            ..Default::default()
        };
        let instance = InstanceContext::default();
        let estimate = CandidateEstimate::new(&ctx, &worker, &instance);

        assert!(CoreSaturationRule.veto(&ctx, &worker, &instance, &estimate));
        assert_eq!(
            estimate.capacity_check(&ctx, &worker, &instance),
            Some(&CapacityCheck::FlatCoreCheck {
                reason: FlatCoreCheckReason::NoRunningBuildWithPhases
            })
        );
    }
}
