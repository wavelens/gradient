/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::score::context::{InstanceContext, RamFit};
use crate::score::rule::{CandidateEstimate, JobContext, ScoreRule, WorkerContext};

/// Substitute-only `builtin` jobs are getting a more lenient CPU threshold. RAM saturation is still
/// applying because a RAM-starved worker can fail a fetch too.
#[derive(Debug)]
pub struct ResourceSaturationRule {
    pub penalty: f64,
    pub cpu_saturated_pct: f32,
    pub cpu_saturated_pct_builtin: f32,
    pub ram_saturated_free_frac: f64,
}

impl Default for ResourceSaturationRule {
    fn default() -> Self {
        Self {
            penalty: crate::score::weights::RESOURCE_SATURATION_PENALTY,
            cpu_saturated_pct: crate::score::weights::CPU_SATURATED_PCT,
            cpu_saturated_pct_builtin: crate::score::weights::CPU_SATURATED_PCT_BUILTIN,
            ram_saturated_free_frac: crate::score::weights::RAM_SATURATED_FREE_FRAC,
        }
    }
}

impl ResourceSaturationRule {
    pub const NAME: &'static str = "ResourceSaturationRule";

    fn penalties(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        ram_fit: Option<RamFit>,
    ) -> f64 {
        let Some(m) = worker.metrics else { return 0.0 };

        let Some(b) = job.job.build() else { return 0.0 };
        let cpu_saturated_pct = if b.architecture == gradient_types::BUILTIN_ARCH {
            self.cpu_saturated_pct_builtin
        } else {
            self.cpu_saturated_pct
        };

        let mut s = 0.0;

        // Absent pre-heartbeat samples are never counting as saturated.
        let cpu_saturated = m.cpu_usage_pct.is_some_and(|c| c >= cpu_saturated_pct);
        let ram_saturated = m.ram_total_mb > 0
            && m.ram_free_mb.is_some_and(|f| {
                (f as f64 / m.ram_total_mb as f64) <= self.ram_saturated_free_frac
            });
        let prior_memory_kill_fits_ram = ram_fit == Some(RamFit::Fits)
            && !job.build_estimate().attempts_killed_for_memory.is_empty();
        if cpu_saturated || (ram_saturated && !prior_memory_kill_fits_ram) {
            s -= self.penalty;
        }

        if ram_fit != Some(RamFit::Fits) {
            s -= self.penalty;
        }

        s
    }
}

impl ScoreRule for ResourceSaturationRule {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn score(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> f64 {
        let ram_fit = job.core_choice_on_worker(worker, instance).map(|c| c.fit);
        self.penalties(job, worker, ram_fit)
    }

    fn score_with_estimate(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        _instance: &InstanceContext,
        estimate: &CandidateEstimate,
    ) -> f64 {
        self.penalties(job, worker, estimate.core_choice.as_ref().map(|c| c.fit))
    }

    /// Vetoes need reserved RAM that the worker can free, or a larger worker that the project can
    /// use. A build with too little RAM can only get a penalty on a worker without reservations.
    fn veto(
        &self,
        _job: &JobContext<'_>,
        _worker: &WorkerContext<'_>,
        _instance: &InstanceContext,
        estimate: &CandidateEstimate,
    ) -> bool {
        estimate.core_choice.as_ref().is_some_and(|c| {
            matches!(
                c.fit,
                RamFit::FitsOnceRamIsReleased | RamFit::WaitsForLargerWorker
            )
        })
    }

    fn description(&self) -> &'static str {
        "Strong penalties apply to an actual build on a worker with saturated CPU or RAM. Each build can keep the maximum core count where predicted peak RAM can fit in total RAM of workers available to the project. Each step down can cut core count by a third, down to 1. Smaller workers can take such a build only with at least as many cores as an earlier successful build of the package. The available RAM on that worker has to be at least 47 percent higher than the RAM that a previous build measured. The kernel can kill builds due to out of memory. Those builds wait for an available worker that can offer at least 10 percent more RAM than the worker of the kill. Any worker with enough RAM can accept that build with one third fewer cores when no such worker is available. Free RAM can be low. Such builds take no penalty from low free RAM, provided that each build can fit in the free RAM. Available RAM on a worker is free RAM minus RAM reserved for assigned jobs and pending builds that wait for that worker. A build can wait while that available RAM can't fit the predicted peak. Only workers with no reservations they can release start a build with fewer cores. A build with priority can wait for the RAM of builds that run on a single worker. A build that waited 60 seconds can do the same. A smaller build can start on that worker if its expected finish is before the waiting build can start. The end time of a running job can be unknown. Builds of at most 10 minutes can still start then, until only such short builds keep the waiting build from starting. A smaller build can always use RAM that the waiting build doesn't need. A build that no instance measured yet can count as the average peak RAM of builds for that instance. Substitute-only builtin fetches get a more lenient CPU threshold. Each build too large for any worker available to the project can get a cap equal to total RAM of the largest such worker. Such a build can wait for that worker and run there. Smaller workers don't take part. An idle worker with the highest total RAM among the available workers can start a build when no core steps fit in free RAM. This is a last resort. That build can use the smallest core step, normally 1 core, with no penalty."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::BuildEstimate;
    use crate::score::context::{ScoredBuild, ScoredJob, WorkerMetricsView};
    use crate::score::weights::RESOURCE_SATURATION_PENALTY as PENALTY;
    use gradient_types::ids::ProjectId;
    use gradient_types::memory_kill_retries::AttemptKilledForMemory;

    fn job_with_estimate(estimate: BuildEstimate) -> ScoredJob<'static> {
        ScoredJob::new_build(
            "test",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                estimate: Box::leak(Box::new(estimate)),
                ..Default::default()
            },
        )
    }

    fn eval_job_with_estimate(estimate: BuildEstimate) -> ScoredJob<'static> {
        ScoredJob::new_eval(
            "eval",
            ProjectId::now_v7(),
            true,
            Box::leak(Box::new(estimate)),
        )
    }

    fn ctx<'a>(job: &'a ScoredJob<'a>) -> JobContext<'a> {
        JobContext {
            job,
            ..Default::default()
        }
    }

    fn worker_with(metrics: WorkerMetricsView) -> WorkerContext<'static> {
        WorkerContext {
            metrics: Some(metrics),
            ..Default::default()
        }
    }

    fn builtin_job() -> ScoredJob<'static> {
        ScoredJob::new_build(
            "test",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "builtin",
                ..Default::default()
            },
        )
    }

    #[test]
    fn saturation_penalizes_real_build_on_hot_cpu_or_ram_only() {
        let rule = ResourceSaturationRule::default();
        let job = job_with_estimate(BuildEstimate::default());

        let cpu_hot = worker_with(WorkerMetricsView {
            cpu_usage_pct: Some(95.0),
            ram_total_mb: 16_000,
            ram_free_mb: Some(8_000),
            ..Default::default()
        });
        let ram_hot = worker_with(WorkerMetricsView {
            cpu_usage_pct: Some(10.0),
            ram_total_mb: 16_000,
            ram_free_mb: Some(800),
            ..Default::default()
        });
        let idle = worker_with(WorkerMetricsView {
            cpu_usage_pct: Some(10.0),
            ram_total_mb: 16_000,
            ram_free_mb: Some(8_000),
            ..Default::default()
        });

        assert_eq!(
            rule.score(&ctx(&job), &cpu_hot, &InstanceContext::default()),
            -PENALTY
        );
        assert_eq!(
            rule.score(&ctx(&job), &ram_hot, &InstanceContext::default()),
            -PENALTY
        );
        assert_eq!(
            rule.score(&ctx(&job), &idle, &InstanceContext::default()),
            0.0
        );
    }

    #[test]
    fn low_ram_penalty_skips_killed_build_fitting_free_ram() {
        let rule = ResourceSaturationRule::default();
        let worker = |free_mb| {
            worker_with(WorkerMetricsView {
                ram_total_mb: 64_000,
                ram_free_mb: Some(free_mb),
                ram_without_jobs_mb: Some(free_mb),
                ..Default::default()
            })
        };
        let score = |killed: bool, free_mb: u64| {
            let mut estimate = BuildEstimate::fixed(Some(1_000), None, 5);
            if killed {
                estimate.attempts_killed_for_memory = vec![AttemptKilledForMemory {
                    cores: 1,
                    peak_ram_mb: Some(1_827),
                    ..Default::default()
                }];
            }
            let job = job_with_estimate(estimate);
            let job = JobContext {
                largest_usable_worker_ram_mb: Some(5_760),
                ..ctx(&job)
            };
            rule.score(&job, &worker(free_mb), &InstanceContext::default())
        };

        assert_eq!(score(true, 5_760), 0.0);
        assert_eq!(score(false, 5_760), -PENALTY);
        assert!(score(true, 1_900) <= -PENALTY);
    }

    #[test]
    fn saturation_is_lenient_for_builtin_and_exempts_evals_and_no_metrics() {
        let rule = ResourceSaturationRule::default();

        let warm = WorkerMetricsView {
            cpu_usage_pct: Some(85.0),
            ram_total_mb: 16_000,
            ram_free_mb: Some(8_000),
            ..Default::default()
        };
        assert_eq!(
            rule.score(
                &ctx(&builtin_job()),
                &worker_with(warm),
                &InstanceContext::default()
            ),
            0.0
        );
        let real = job_with_estimate(BuildEstimate::default());
        assert_eq!(
            rule.score(&ctx(&real), &worker_with(warm), &InstanceContext::default()),
            -PENALTY
        );

        let hot = WorkerMetricsView {
            cpu_usage_pct: Some(99.0),
            ram_total_mb: 16_000,
            ram_free_mb: Some(100),
            ..Default::default()
        };
        let eval = eval_job_with_estimate(BuildEstimate::default());
        assert_eq!(
            rule.score(&ctx(&eval), &worker_with(hot), &InstanceContext::default()),
            0.0
        );

        let no_metrics = WorkerContext::default();
        assert_eq!(
            rule.score(&ctx(&real), &no_metrics, &InstanceContext::default()),
            0.0
        );
    }

    #[test]
    fn a_build_larger_than_the_unreserved_ram_is_penalized_before_the_first_heartbeat() {
        let cold = WorkerMetricsView {
            ram_total_mb: 16_000,
            cpu_usage_pct: None,
            ram_free_mb: None,
            ..Default::default()
        };
        let fits = job_with_estimate(BuildEstimate::fixed(Some(8_000), None, 5));
        let job = job_with_estimate(BuildEstimate::fixed(Some(64_000), None, 5));
        let sat = ResourceSaturationRule::default();
        assert_eq!(
            sat.score(&ctx(&fits), &worker_with(cold), &InstanceContext::default()),
            0.0
        );
        assert_eq!(
            sat.score(&ctx(&job), &worker_with(cold), &InstanceContext::default()),
            -PENALTY
        );

        let starved = WorkerMetricsView {
            ram_total_mb: 16_000,
            cpu_usage_pct: Some(10.0),
            ram_free_mb: Some(0),
            ..Default::default()
        };
        assert!(
            sat.score(
                &ctx(&job),
                &worker_with(starved),
                &InstanceContext::default()
            ) < 0.0
        );
    }

    fn just_reconnected(ram_reserved_mb: u64) -> WorkerContext<'static> {
        worker_with(WorkerMetricsView {
            cpu_usage_pct: Some(0.2),
            ram_total_mb: 128_540,
            ram_free_mb: Some(118_426),
            ram_reserved_mb,
            ..Default::default()
        })
    }

    fn held_on(
        rule: &ResourceSaturationRule,
        job: &JobContext<'_>,
        w: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> bool {
        rule.veto(job, w, instance, &CandidateEstimate::new(job, w, instance))
    }

    fn held(rule: &ResourceSaturationRule, job: &JobContext<'_>, w: &WorkerContext<'_>) -> bool {
        held_on(rule, job, w, &InstanceContext::default())
    }

    #[test]
    fn ram_reserved_by_assigned_jobs_is_holding_a_burst_off_an_idle_looking_worker() {
        let rule = ResourceSaturationRule::default();
        let job = job_with_estimate(BuildEstimate::fixed(Some(24_000), None, 4));

        let roomy = just_reconnected(77_000);
        assert_eq!(
            rule.score(&ctx(&job), &roomy, &InstanceContext::default()),
            0.0
        );
        assert!(!held(&rule, &ctx(&job), &roomy));

        let reserved = just_reconnected(110_000);
        assert_eq!(
            rule.score(&ctx(&job), &reserved, &InstanceContext::default()),
            -PENALTY
        );
        assert!(held(&rule, &ctx(&job), &reserved));
    }

    #[test]
    fn a_build_without_history_is_held_for_the_mean_peak_of_the_instance() {
        let rule = ResourceSaturationRule::default();
        let unmeasured = job_with_estimate(BuildEstimate::default());
        let instance = InstanceContext {
            peak_ram_mb: crate::score::Windowed {
                w24h: Some(600.0),
                ..Default::default()
            },
            ..Default::default()
        };
        let held = |job: &JobContext<'_>, reserved| {
            held_on(&rule, job, &just_reconnected(reserved), &instance)
        };

        assert!(!held(&ctx(&unmeasured), 127_000));
        assert!(held(&ctx(&unmeasured), 128_000));
        assert!(!held(&ctx(&builtin_job()), 128_000));

        let substitution = JobContext {
            substitute_outputs: Some(1),
            ..ctx(&unmeasured)
        };
        assert!(!held(&substitution, 128_000));
        assert!(!held_on(
            &rule,
            &ctx(&unmeasured),
            &just_reconnected(128_000),
            &InstanceContext::default()
        ));
    }

    #[test]
    fn reserved_ram_no_build_uses_yet_is_taken_off_the_measured_free_ram() {
        let rule = ResourceSaturationRule::default();
        let job = job_with_estimate(BuildEstimate::fixed(Some(30_000), None, 4));
        let evaluations_using_40_gb = |ram_reserved_unused_mb| {
            worker_with(WorkerMetricsView {
                cpu_usage_pct: Some(0.2),
                ram_total_mb: 128_000,
                ram_free_mb: Some(88_000),
                ram_reserved_mb: 60_000,
                ram_reserved_unused_mb,
                ..Default::default()
            })
        };

        assert!(!held(&rule, &ctx(&job), &evaluations_using_40_gb(None)));
        assert!(!held(
            &rule,
            &ctx(&job),
            &evaluations_using_40_gb(Some(10_000))
        ));
        assert!(held(
            &rule,
            &ctx(&job),
            &evaluations_using_40_gb(Some(60_000))
        ));
    }

    #[test]
    fn ram_kept_for_a_waiting_build_is_holding_other_builds_off_the_worker() {
        let rule = ResourceSaturationRule::default();
        let job = job_with_estimate(BuildEstimate::fixed(Some(24_000), None, 4));
        let keeping = |ram_reserved_for_waiting_build_mb| {
            worker_with(WorkerMetricsView {
                cpu_usage_pct: Some(0.2),
                ram_total_mb: 128_540,
                ram_free_mb: Some(118_426),
                ram_reserved_for_waiting_build_mb,
                ..Default::default()
            })
        };

        assert!(!held(&rule, &ctx(&job), &keeping(90_000)));
        assert!(held(&rule, &ctx(&job), &keeping(100_000)));
    }

    #[test]
    fn candidate_can_use_waiting_build_ram_if_done_before_needed() {
        let rule = ResourceSaturationRule::default();
        let held_until = |build_ms, ram_mb, waiting_build_resources_free_seconds| {
            let job = job_with_estimate(BuildEstimate::fixed(Some(ram_mb), build_ms, 4));
            held(
                &rule,
                &ctx(&job),
                &worker_with(WorkerMetricsView {
                    ram_total_mb: 128_000,
                    ram_free_mb: Some(50_000),
                    ram_reserved_mb: 78_000,
                    ram_reserved_for_waiting_build_mb: 40_000,
                    waiting_build_resources_free_seconds,
                    ..Default::default()
                }),
            )
        };

        assert!(!held_until(Some(60_000), 24_000, Some(300.0)));
        assert!(held_until(Some(600_000), 24_000, Some(300.0)));
        assert!(held_until(Some(60_000), 60_000, Some(300.0)));
        assert!(held_until(Some(60_000), 24_000, None));
        assert!(held_until(None, 24_000, Some(300.0)));
        assert!(!held_until(None, 9_000, None));
    }

    #[test]
    fn a_build_short_of_ram_on_a_busy_worker_without_reservations_is_penalized_but_never_held() {
        let rule = ResourceSaturationRule::default();
        let job = job_with_estimate(BuildEstimate::fixed(Some(120_000), None, 4));
        let busy = WorkerContext {
            metrics: just_reconnected(0)
                .metrics
                .map(|metrics| WorkerMetricsView {
                    running_builds: 1,
                    ..metrics
                }),
            ..Default::default()
        };

        assert_eq!(
            rule.score(&ctx(&job), &busy, &InstanceContext::default()),
            -PENALTY
        );
        assert!(!held(&rule, &ctx(&job), &busy));
    }

    #[test]
    fn an_idle_largest_worker_takes_a_build_short_of_ram_without_penalty() {
        let rule = ResourceSaturationRule::default();
        let job = job_with_estimate(BuildEstimate::fixed(Some(120_000), None, 4));
        let idle = just_reconnected(0);

        assert_eq!(
            rule.score(&ctx(&job), &idle, &InstanceContext::default()),
            0.0
        );
        assert!(!held(&rule, &ctx(&job), &idle));
    }

    #[test]
    fn a_build_larger_than_the_whole_worker_is_penalized_but_never_held() {
        let rule = ResourceSaturationRule::default();
        let job = job_with_estimate(BuildEstimate::fixed(Some(200_000), None, 4));
        let busy = just_reconnected(50_000);

        assert_eq!(
            rule.score(&ctx(&job), &busy, &InstanceContext::default()),
            -PENALTY
        );
        assert!(!held(&rule, &ctx(&job), &busy));
    }

    #[test]
    fn ram_prediction_exceeding_free_penalizes_and_stacks_with_saturation() {
        let rule = ResourceSaturationRule::default();
        let job = job_with_estimate(BuildEstimate::fixed(Some(10_000), None, 5));

        let tight = worker_with(WorkerMetricsView {
            cpu_usage_pct: Some(10.0),
            ram_total_mb: 16_000,
            ram_free_mb: Some(8_000),
            running_builds: 1,
            ..Default::default()
        });
        assert_eq!(
            rule.score(&ctx(&job), &tight, &InstanceContext::default()),
            -PENALTY
        );

        let roomy = worker_with(WorkerMetricsView {
            cpu_usage_pct: Some(10.0),
            ram_total_mb: 32_000,
            ram_free_mb: Some(12_000),
            ..Default::default()
        });
        assert_eq!(
            rule.score(&ctx(&job), &roomy, &InstanceContext::default()),
            0.0
        );

        let hot_and_tight = worker_with(WorkerMetricsView {
            cpu_usage_pct: Some(99.0),
            ram_total_mb: 16_000,
            ram_free_mb: Some(8_000),
            running_builds: 1,
            ..Default::default()
        });
        assert_eq!(
            rule.score(&ctx(&job), &hot_and_tight, &InstanceContext::default()),
            -2.0 * PENALTY
        );
    }

    #[test]
    fn build_that_fits_with_fewer_cores_is_held_for_ram_at_full_core_count() {
        let rule = ResourceSaturationRule::default();
        let mut estimate = BuildEstimate::fixed(Some(8_000), Some(60_000), 5);
        if let Some(ram) = estimate.ram.as_mut() {
            ram.core_effect = crate::estimate::CoreEffect::Exponent(1.0);
        }
        let job = job_with_estimate(estimate);
        let worker = worker_with(WorkerMetricsView {
            cpu_count: 64,
            ram_total_mb: 40_000,
            ram_free_mb: Some(20_000),
            ram_reserved_mb: 20_000,
            ..Default::default()
        });

        assert!(held(&rule, &ctx(&job), &worker));
        assert_eq!(
            ctx(&job)
                .core_choice(
                    &worker.metrics.expect("worker has metrics"),
                    InstanceContext::default().unmeasured_build_ram_mb()
                )
                .cores,
            64
        );
    }
}
