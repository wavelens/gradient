/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::estimate::MILLISECONDS_PER_SECOND;
use crate::estimate::cores::{MIN_RESERVED_MILLICORES, expected_millicores};
use crate::estimate::phase_capacity::{
    CapacityCheck, FlatCoreCheckReason, PhaseOverlapCheck, WorkerCapacity,
    candidate_peak_cpu_ram_builds, phase_overlap_check, scale_usage_phases,
};
use crate::score::context::{InstanceContext, WorkerMetricsView};
use crate::score::rule::{CandidateEstimate, JobContext, ScoreRule, WorkerContext};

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
    let build_ms = estimate.time.build_secs * MILLISECONDS_PER_SECOND;
    let mut usage_phases = metrics.cap_phase_cpu_use(&build_estimate.usage_phases);
    scale_usage_phases(&mut usage_phases, build_ms, expected_ram);
    Some(phase_overlap_check(
        worker.running_build_phases,
        (build_ms.round() as u64).max(1),
        &usage_phases,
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
    reserved: u32,
) -> bool {
    let expected = expected_millicores(job.build_estimate(), instance, metrics.full_cores());
    exceeds_cpu_capacity(metrics, expected.saturating_add(reserved))
}

fn smallest_build_exceeds_cpu_capacity(metrics: &WorkerMetricsView) -> bool {
    metrics.running_build_millicores > 0 && exceeds_cpu_capacity(metrics, MIN_RESERVED_MILLICORES)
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
        let (reserved_cpu, reserved_ram) = worker
            .metrics
            .filter(|_| !estimate.ignores_reservation)
            .map_or((0, 0), |metrics| {
                (
                    metrics.waiting_build_reserved_millicores,
                    metrics.ram_reserved_for_waiting_build_mb,
                )
            });
        match (
            estimate.capacity_check(job, worker, instance),
            worker.metrics.as_ref(),
        ) {
            (Some(CapacityCheck::PhaseOverlap(overlap)), Some(_)) => {
                let peaks = overlap.peaks;
                let cpu_full = overlap.worker_cpu_millicores > 0
                    && peaks.peak_cpu_millicores + u64::from(reserved_cpu)
                        > overlap.worker_cpu_millicores;
                let ram_full = overlap.worker_ram_mb > 0
                    && peaks.peak_ram_mb + reserved_ram > overlap.worker_ram_mb;
                cpu_full || ram_full
            }
            (
                Some(CapacityCheck::FlatCoreCheck {
                    reason: FlatCoreCheckReason::NoRunningBuildWithPhases,
                }),
                Some(metrics),
            ) => job_exceeds_cpu_capacity(metrics, job, instance, reserved_cpu),
            _ => false,
        }
    }

    fn vetoes_all_builds(&self, worker: &WorkerContext<'_>, _instance: &InstanceContext) -> bool {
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
                return cpu_capacity > 0 && probe.peak_cpu_millicores > cpu_capacity;
            }
            smallest_build_exceeds_cpu_capacity(metrics)
        })
    }

    fn description(&self) -> &'static str {
        "Build jobs wait when a worker's CPU cores or RAM can't fit a new build alongside the running builds. RAM and cores reserved for a waiting build count as used. The exception is a build that is expected to finish before the waiting build needs them. A worker always accepts the first build."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::{BuildEstimate, BuildResourceTimeline};
    use crate::score::context::{ScoredBuild, ScoredJob};
    use gradient_types::ids::ProjectId;
    use gradient_wire::types::{BuildSpecKind, ResourceUsageSegment};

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

    fn context_with_w1_slowdown(slowdown: Option<f64>) -> InstanceContext {
        InstanceContext {
            contention_per_worker: slowdown.map(|k| ("w1".to_owned(), k)).into_iter().collect(),
            ..Default::default()
        }
    }

    fn vetoed(job: &ScoredJob<'_>, metrics: WorkerMetricsView, slowdown: Option<f64>) -> bool {
        let ctx = JobContext {
            job,
            ..Default::default()
        };
        let worker = WorkerContext {
            metrics: Some(metrics),
            worker_id: Some("w1"),
            ..Default::default()
        };
        let instance = context_with_w1_slowdown(slowdown);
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

    fn worker_with_128_cores(assigned: u32, reserved_millicores: u32) -> WorkerMetricsView {
        WorkerMetricsView {
            cpu_count: 128,
            ..worker_with(assigned, reserved_millicores)
        }
    }

    #[test]
    fn third_build_taken_despite_high_learned_slowdown() {
        let two_one_core_builds = worker_with_128_cores(2, 2_000);

        assert!(!vetoed(
            &build_job(Some(1.0)),
            two_one_core_builds,
            Some(0.5)
        ));
        assert!(!vetoes_all(two_one_core_builds, Some(0.5)));
    }

    #[test]
    fn build_is_refused_when_cores_are_nearly_used() {
        let one_core_build = build_job(Some(1.0));

        assert!(vetoed(
            &one_core_build,
            worker_with_128_cores(20, 127_500),
            Some(0.0)
        ));
        assert!(!vetoed(
            &one_core_build,
            worker_with_128_cores(20, 127_000),
            Some(0.5)
        ));
    }

    #[test]
    fn reject_candidate_for_reserved_cores() {
        let phases = [BuildResourceTimeline {
            job_key: "running".into(),
            elapsed_ms: 0,
            remaining_ms: Some(600_000),
            usage_phases: vec![ResourceUsageSegment {
                duration_ms: 600_000,
                avg_millicores: 8_000,
                peak_ram_mb: 1_000,
            }],
            flat_cpu_millicores: 8_000,
            flat_ram_mb: 1_000,
            observed_peak_ram_mb: 1_000,
            observed_current_ram_mb: None,
            observed_cpu_millicores: None,
        }];
        let one_minute_build = BuildEstimate {
            avg_cores: Some(2.0),
            ..BuildEstimate::fixed(None, Some(60_000), 2)
        };
        let job = ScoredJob::new_build(
            "test",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                estimate: &one_minute_build,
                ..Default::default()
            },
        );
        let ctx = JobContext {
            job: &job,
            ..Default::default()
        };
        for running_build_phases in [&phases[..], &[]] {
            let refused = |waiting_build_reserved_millicores,
                           waiting_build_resources_free_seconds| {
                let worker = WorkerContext {
                    metrics: Some(WorkerMetricsView {
                        waiting_build_reserved_millicores,
                        waiting_build_resources_free_seconds,
                        ..worker_with(1, 8_000)
                    }),
                    running_build_phases,
                    ..Default::default()
                };
                let instance = InstanceContext::default();
                let estimate = CandidateEstimate::new(&ctx, &worker, &instance);
                CoreSaturationRule.veto(&ctx, &worker, &instance, &estimate)
            };
            assert!(!refused(6_000, None));
            assert!(refused(6_001, None));
            assert!(refused(16_000, Some(30.0)));
            assert!(!refused(16_000, Some(300.0)));
        }
    }

    fn vetoes_all(metrics: WorkerMetricsView, slowdown: Option<f64>) -> bool {
        let worker = WorkerContext {
            metrics: Some(metrics),
            worker_id: Some("w1"),
            ..Default::default()
        };
        let instance = context_with_w1_slowdown(slowdown);
        CoreSaturationRule.vetoes_all_builds(&worker, &instance)
    }

    #[test]
    fn worker_vetoes_all_builds_when_smallest_build_does_not_fit() {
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
                worker_id: Some("w1"),
                ..Default::default()
            };
            let instance = context_with_w1_slowdown(Some(0.5));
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
            worker_id: Some("w1"),
            running_build_phases: &running,
            ..Default::default()
        };
        let instance = context_with_w1_slowdown(Some(0.5));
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

    fn recorded_overlap_beside_a_phased_build(
        built: &crate::estimate::Sample,
        worker_cores: u32,
    ) -> PhaseOverlapCheck {
        let estimate = crate::estimate::Model::fit(std::slice::from_ref(built))
            .estimate(&built.group(), &[(1.0, built)]);
        let job = ScoredJob::new_build(
            "test",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                estimate: &estimate,
                ..Default::default()
            },
        );
        let ctx = JobContext {
            job: &job,
            ..Default::default()
        };
        let running = [BuildResourceTimeline {
            job_key: "running".into(),
            elapsed_ms: 0,
            remaining_ms: Some(36_000_000),
            usage_phases: vec![ResourceUsageSegment {
                duration_ms: 36_000_000,
                avg_millicores: 1_000,
                peak_ram_mb: 100,
            }],
            flat_cpu_millicores: 1_000,
            flat_ram_mb: 100,
            observed_peak_ram_mb: 100,
            observed_current_ram_mb: None,
            observed_cpu_millicores: None,
        }];
        let worker = WorkerContext {
            metrics: Some(WorkerMetricsView {
                cpu_count: worker_cores,
                ram_total_mb: 512_000,
                assigned_build_job_count: 1,
                running_build_millicores: 1_000,
                ..Default::default()
            }),
            worker_id: Some("w1"),
            running_build_phases: &running,
            ..Default::default()
        };
        let instance = InstanceContext::default();
        let candidate = CandidateEstimate::new(&ctx, &worker, &instance);
        match candidate_capacity_check(&ctx, &worker, &instance, &candidate) {
            Some(CapacityCheck::PhaseOverlap(overlap)) => overlap,
            other => panic!("{other:?}"),
        }
    }

    fn built_with_two_equally_long_phases(cores: u32, used_cores: u32) -> crate::estimate::Sample {
        let build_ms = 620_000;
        let phase = |avg_millicores| ResourceUsageSegment {
            duration_ms: build_ms / 2,
            avg_millicores,
            peak_ram_mb: 100,
        };
        crate::estimate::Sample {
            derivation: gradient_types::ids::DerivationId::now_v7(),
            architecture: "x86_64-linux".into(),
            pname: "lib".into(),
            input_pnames: vec!["cc".into()],
            cores: Some(cores),
            peak_ram_mb: Some(100),
            build_ms: Some(build_ms as f64),
            reported_build_ms: Some(build_ms as f64),
            cpu_time_ms: Some(build_ms * u64::from(used_cores)),
            other_builds_on_worker: 0,
            output_nar_bytes: None,
            compressed_per_output_byte: None,
            lower_bound: false,
            created_at: chrono::DateTime::UNIX_EPOCH.naive_utc(),
            traits: Default::default(),
            usage_phases: vec![phase(900), phase(300)],
        }
    }

    #[test]
    fn usage_phases_fill_the_predicted_build_time_on_every_core_count() {
        for (measured_cores, used_cores, worker_cores) in [
            (2, 1, 2),
            (2, 2, 2),
            (2, 2, 8),
            (2, 2, 128),
            (8, 6, 2),
            (128, 1, 128),
            (128, 37, 128),
            (128, 128, 128),
            (128, 128, 8),
        ] {
            let built = built_with_two_equally_long_phases(measured_cores, used_cores);

            let overlap = recorded_overlap_beside_a_phased_build(&built, worker_cores);

            let second_phase = overlap
                .candidate_steps
                .iter()
                .find(|step| step.cpu_millicores == 300)
                .map(|step| step.at_ms as f64);
            let usage_ms_per_build_ms =
                second_phase.map(|at_ms| 2.0 * at_ms / overlap.duration_ms as f64);
            assert!(
                usage_ms_per_build_ms.is_some_and(|ratio| (ratio - 1.0).abs() < 0.01),
                "{usage_ms_per_build_ms:?} for {used_cores} of {measured_cores} cores on {worker_cores}"
            );
        }
    }

    #[test]
    fn test_low_cpu_use_takes_build() {
        use crate::estimate::BuildResourceTimeline;
        use gradient_wire::types::ResourceUsageSegment;

        let one_core_for_ten_minutes = BuildResourceTimeline {
            job_key: String::new(),
            elapsed_ms: 1_000,
            remaining_ms: Some(599_000),
            usage_phases: vec![ResourceUsageSegment {
                duration_ms: 600_000,
                avg_millicores: 1_000,
                peak_ram_mb: 500,
            }],
            flat_cpu_millicores: 1_000,
            flat_ram_mb: 500,
            observed_peak_ram_mb: 500,
            observed_current_ram_mb: Some(500),
            observed_cpu_millicores: Some(1_000),
        };
        let job = build_job(Some(1.0));
        let ctx = JobContext {
            job: &job,
            ..Default::default()
        };
        let instance = context_with_w1_slowdown(Some(0.5));
        let refused_beside = |running: u32| {
            let phases = vec![one_core_for_ten_minutes.clone(); running as usize];
            let worker = WorkerContext {
                metrics: Some(WorkerMetricsView {
                    ram_total_mb: 512_000,
                    ..worker_with_128_cores(running, running * 1_000)
                }),
                worker_id: Some("w1"),
                running_build_phases: &phases,
                ..Default::default()
            };
            let estimate = CandidateEstimate::new(&ctx, &worker, &instance);
            CoreSaturationRule.veto(&ctx, &worker, &instance, &estimate)
        };

        assert!(!refused_beside(2));
        assert!(!refused_beside(31));
        assert!(refused_beside(128));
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
            worker_id: Some("w1"),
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
