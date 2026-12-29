/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::BuildEstimate;
use crate::score::{InstanceContext, RamFit, RamNeed, WorkerMetricsView};

const MILLICORES_PER_CORE: f64 = 1000.0;
pub(crate) const MIN_RESERVED_MILLICORES: u32 = 100;

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rounded and clamped to a positive u32 range"
)]
pub fn expected_millicores(
    estimate: &BuildEstimate,
    instance: &InstanceContext,
    full_cores: u32,
) -> u32 {
    let cores = estimate
        .avg_cores
        .or_else(|| fleet_average_cores(instance))
        .filter(|cores| *cores > 0.0);
    cores.map_or(0, |cores| {
        let most =
            (f64::from(full_cores) * MILLICORES_PER_CORE).max(f64::from(MIN_RESERVED_MILLICORES));
        (cores * MILLICORES_PER_CORE)
            .round()
            .clamp(f64::from(MIN_RESERVED_MILLICORES), most) as u32
    })
}

fn fleet_average_cores(instance: &InstanceContext) -> Option<f64> {
    let build_time_ms = instance.build_time_ms.w24h.filter(|ms| *ms > 0.0)?;
    Some(instance.cpu_time_ms.w24h? / build_time_ms)
}

pub fn fewer_cores(cores: u32) -> u32 {
    cores.saturating_sub(1).min((2 * cores).div_ceil(3)).max(1)
}

pub fn core_steps(full: u32) -> Vec<u32> {
    let mut steps = vec![full.max(1)];
    while let Some(&last) = steps.last().filter(|c| **c > 1) {
        steps.push(fewer_cores(last));
    }
    steps
}

/// The reason that the build has this core count. The job board shows this reason next to the
/// estimate. A custom policy for scoring can return `CustomPolicy` with its own text.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CoreCountReason {
    AllCores,
    CappedForOutOfMemory,
    PredictedRamTooHigh,
    FitsFreeRam,
    WaitsForFreeRam,
    WaitsForLargerWorker,
    RunsOnLargestRamWorker,
    CustomPolicy(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreChoice {
    pub cores: u32,
    pub need: RamNeed,
    pub fit: RamFit,
    pub reason: CoreCountReason,
}

/// Builds keep the largest core step that can fit in the total RAM of this worker or in the total
/// RAM of the largest worker the project can use. Builds with predicted RAM above the total RAM of
/// this worker wait for that larger worker at that step. The build can wait for that RAM at a step
/// that can fit after release of the RAM reserved for assigned jobs. Only a worker with no
/// reservations can shrink the build to the largest step that can fit right now.
///
/// Even a worker whose total RAM is too small for that step can take the build at a lower core
/// count. The core count must be at least the minimum core count from previous successful builds of
/// that package and predicted RAM must fit the current conditions.
///
/// Builds that match no step in the estimate get RAM proportional to core count. That RAM can pick
/// the starting point. OOM kills lower the step from there. Upper limits for builds that stay too
/// large even on all workers the project can use come from the total RAM of the largest worker.
/// Smaller workers leave the build to that one machine.
pub fn choose_cores(
    worker: &WorkerMetricsView,
    max_cores: Option<u32>,
    need_with_safety_margin: impl Fn(u32) -> Option<RamNeed>,
    unmeasured_mb: u64,
    largest_usable_worker_ram_mb: Option<u64>,
    need_at: impl Fn(u32) -> RamNeed,
) -> CoreChoice {
    let worker_cores = worker.full_cores();
    let (full, full_core_count_reason) = match max_cores {
        Some(cap) if cap < worker_cores => (cap, CoreCountReason::CappedForOutOfMemory),
        _ => (worker_cores, CoreCountReason::AllCores),
    };
    let choice = choose_cores_for_ram(
        worker,
        full,
        &full_core_count_reason,
        need_with_safety_margin,
        unmeasured_mb,
        largest_usable_worker_ram_mb,
        need_at,
    );
    mark_last_resort_fit(worker, unmeasured_mb, largest_usable_worker_ram_mb, choice)
}

fn mark_last_resort_fit(
    worker: &WorkerMetricsView,
    unmeasured_mb: u64,
    largest_usable_worker_ram_mb: Option<u64>,
    choice: CoreChoice,
) -> CoreChoice {
    let runs_anyway = choice.reason == CoreCountReason::WaitsForFreeRam
        && worker.ram_free_mb.is_some()
        && worker.is_idle()
        && largest_usable_worker_ram_mb.is_none_or(|largest| worker.ram_total_mb >= largest)
        && choice.need.reserved_mb(unmeasured_mb) <= worker.ram_total_mb;
    if !runs_anyway {
        return choice;
    }
    CoreChoice {
        fit: RamFit::Fits,
        reason: CoreCountReason::RunsOnLargestRamWorker,
        ..choice
    }
}

fn ram_ceiling_mb(worker: &WorkerMetricsView, largest_usable_worker_ram_mb: Option<u64>) -> u64 {
    worker
        .ram_total_mb
        .max(largest_usable_worker_ram_mb.unwrap_or(0))
}

fn choose_cores_for_ram(
    worker: &WorkerMetricsView,
    full: u32,
    full_core_count_reason: &CoreCountReason,
    need_with_safety_margin: impl Fn(u32) -> Option<RamNeed>,
    unmeasured_mb: u64,
    largest_usable_worker_ram_mb: Option<u64>,
    need_at: impl Fn(u32) -> RamNeed,
) -> CoreChoice {
    let steps = core_steps(full);
    let smallest_step = *steps.last().expect("core_steps is never empty");
    let choice_with_need = |cores: u32, need: RamNeed, reason: CoreCountReason| CoreChoice {
        cores,
        need,
        fit: worker.ram_fit(need.reserved_mb(unmeasured_mb)),
        reason,
    };
    let ceiling_mb = ram_ceiling_mb(worker, largest_usable_worker_ram_mb);
    let target = steps.iter().position(|&cores| {
        ceiling_mb == 0 || need_at(cores).reserved_mb(unmeasured_mb) <= ceiling_mb
    });
    if let Some(target) = target {
        let reason = if target == 0 {
            full_core_count_reason.clone()
        } else {
            CoreCountReason::PredictedRamTooHigh
        };
        let choice = choice_with_need(steps[target], need_at(steps[target]), reason);
        let highest_cores_fitting_free_ram = |need_at: &dyn Fn(u32) -> Option<RamNeed>| {
            steps[target + 1..]
                .iter()
                .map_while(|&cores| Some((cores, need_at(cores)?)))
                .map(|(cores, need)| choice_with_need(cores, need, CoreCountReason::FitsFreeRam))
                .find(|c| c.fit == RamFit::Fits)
        };
        if worker.ram_total_mb > 0 && choice.need.reserved_mb(unmeasured_mb) > worker.ram_total_mb {
            return highest_cores_fitting_free_ram(&need_with_safety_margin).unwrap_or(
                CoreChoice {
                    fit: RamFit::WaitsForLargerWorker,
                    reason: CoreCountReason::WaitsForLargerWorker,
                    ..choice
                },
            );
        }
        if choice.fit != RamFit::DoesNotFit {
            return choice;
        }
        return highest_cores_fitting_free_ram(&|cores| Some(need_at(cores))).unwrap_or_else(
            || {
                choice_with_need(
                    smallest_step,
                    need_at(smallest_step),
                    CoreCountReason::WaitsForFreeRam,
                )
            },
        );
    }
    let estimated = largest_fitting(
        worker,
        &steps,
        full_core_count_reason,
        unmeasured_mb,
        &need_at,
    );
    let RamNeed::Predicted(at_full) = need_at(full) else {
        return estimated;
    };
    let proportional = |at_full: u64| {
        largest_fitting(
            worker,
            &steps,
            full_core_count_reason,
            unmeasured_mb,
            |cores| RamNeed::Predicted((at_full * u64::from(cores)).div_ceil(u64::from(full))),
        )
    };
    let scaled = proportional(at_full);
    match largest_usable_worker_ram_mb {
        _ if scaled.fit != RamFit::DoesNotFit => scaled,
        Some(largest) if worker.ram_total_mb >= largest => {
            proportional(at_full.min(worker.ram_total_mb))
        }
        Some(_) => CoreChoice {
            fit: RamFit::WaitsForLargerWorker,
            reason: CoreCountReason::WaitsForLargerWorker,
            ..scaled
        },
        None => scaled,
    }
}

fn largest_fitting(
    worker: &WorkerMetricsView,
    steps: &[u32],
    full_core_count_reason: &CoreCountReason,
    unmeasured_mb: u64,
    need_at: impl Fn(u32) -> RamNeed,
) -> CoreChoice {
    let choices: Vec<CoreChoice> = steps
        .iter()
        .enumerate()
        .map(|(step, &cores)| {
            let need = need_at(cores);
            CoreChoice {
                cores,
                need,
                fit: worker.ram_fit(need.reserved_mb(unmeasured_mb)),
                reason: if step == 0 {
                    full_core_count_reason.clone()
                } else {
                    CoreCountReason::PredictedRamTooHigh
                },
            }
        })
        .collect();
    [RamFit::Fits, RamFit::FitsOnceRamIsReleased]
        .into_iter()
        .find_map(|fit| choices.iter().find(|c| c.fit == fit))
        .cloned()
        .unwrap_or_else(|| CoreChoice {
            reason: CoreCountReason::WaitsForFreeRam,
            ..choices.last().cloned().expect("core_steps is never empty")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::score::Windowed;

    fn worker(total_mb: u64, free_mb: u64, reserved_mb: u64) -> WorkerMetricsView {
        WorkerMetricsView {
            cpu_count: 64,
            ram_total_mb: total_mb,
            ram_free_mb: Some(free_mb),
            ram_reserved_mb: reserved_mb,
            ..WorkerMetricsView::default()
        }
    }

    fn linear(mb_per_core: u64) -> impl Fn(u32) -> RamNeed {
        move |cores| RamNeed::Predicted(mb_per_core * u64::from(cores))
    }

    #[test]
    fn each_step_takes_a_third_off_and_ends_at_one_core() {
        assert_eq!(
            core_steps(64),
            vec![64, 43, 29, 20, 14, 10, 7, 5, 4, 3, 2, 1]
        );
        assert_eq!((fewer_cores(2), fewer_cores(1)), (1, 1));
    }

    #[test]
    fn the_largest_step_that_fits_now_is_chosen() {
        let choice = choose_cores(
            &worker(128_000, 119_000, 0),
            None,
            |_| None,
            0,
            None,
            linear(2_000),
        );
        assert_eq!((choice.cores, choice.fit), (43, RamFit::Fits));
    }

    #[test]
    fn a_build_waits_for_ram_instead_of_shrinking_when_no_step_fits_now() {
        let busy = worker(128_000, 1_000, 100_000);
        let choice = choose_cores(&busy, None, |_| None, 0, None, linear(1_500));
        assert_eq!(
            (choice.cores, choice.fit),
            (64, RamFit::FitsOnceRamIsReleased)
        );
    }

    #[test]
    fn largest_step_that_fits_worker_total_ram_waits_for_reserved_ram_instead_of_starting_with_fewer_cores()
     {
        let busy = worker(128_000, 50_000, 70_000);
        let choice = choose_cores(&busy, None, |_| None, 0, None, linear(1_000));
        assert_eq!(
            (choice.cores, choice.fit),
            (64, RamFit::FitsOnceRamIsReleased)
        );
    }

    fn predicted_build_ram_from_four_core_ram_scaled_by_sqrt_core_count(
        mb_at_four_cores: u64,
    ) -> impl Fn(u32) -> RamNeed {
        move |cores| {
            RamNeed::Predicted(mb_at_four_cores * (u64::from(cores) * 1_000_000).isqrt() / 2_000)
        }
    }

    #[test]
    fn test_eight_core_build_waits_for_reserved_ram_instead_of_shrinking_to_four_cores() {
        let busy = WorkerMetricsView {
            cpu_count: 12,
            ram_total_mb: 32_087,
            ram_free_mb: Some(21_900),
            ram_reserved_mb: 145,
            ..WorkerMetricsView::default()
        };
        for largest_usable_worker_ram_mb in [Some(32_087), None] {
            let choice = choose_cores(
                &busy,
                None,
                |_| None,
                0,
                largest_usable_worker_ram_mb,
                predicted_build_ram_from_four_core_ram_scaled_by_sqrt_core_count(20_400),
            );
            assert_eq!(
                (choice.cores, choice.fit),
                (8, RamFit::FitsOnceRamIsReleased)
            );
        }
    }

    #[test]
    fn build_waits_for_larger_worker_at_largest_core_step() {
        let choice = choose_cores(
            &worker(32_000, 32_000, 0),
            None,
            |_| None,
            0,
            Some(64_000),
            linear(800),
        );
        assert_eq!(
            (choice.cores, choice.fit),
            (64, RamFit::WaitsForLargerWorker)
        );
    }

    #[test]
    fn test_worker_with_too_little_free_ram_and_no_released_reservations_shrinks_build_to_largest_fitting_core_step()
     {
        let choice = choose_cores(
            &worker(128_000, 50_000, 0),
            None,
            |_| None,
            0,
            None,
            linear(1_000),
        );
        assert_eq!((choice.cores, choice.fit), (43, RamFit::Fits));
    }

    #[test]
    fn a_build_too_large_at_every_step_assumes_ram_proportional_to_cores() {
        let choice = choose_cores(
            &worker(60_000, 60_000, 0),
            None,
            |_| None,
            0,
            None,
            |_| RamNeed::Predicted(100_000),
        );
        assert_eq!((choice.cores, choice.fit), (29, RamFit::Fits));
        assert_eq!(choice.need, RamNeed::Predicted(45_313));
    }

    #[test]
    fn a_build_too_large_even_at_one_proportional_core_does_not_fit() {
        let choice = choose_cores(
            &worker(1_000, 1_000, 0),
            None,
            |_| None,
            0,
            None,
            |_| RamNeed::Predicted(128_000),
        );
        assert_eq!((choice.cores, choice.fit), (1, RamFit::DoesNotFit));
    }
    #[test]
    fn the_cap_after_an_out_of_memory_kill_bounds_the_steps() {
        let choice = choose_cores(
            &worker(128_000, 128_000, 0),
            Some(29),
            |_| None,
            0,
            None,
            linear(10),
        );
        assert_eq!(choice.cores, 29);
    }

    #[test]
    fn each_core_choice_names_what_limited_the_core_count() {
        let choice = |worker: WorkerMetricsView,
                      max_cores,
                      largest_usable_worker_ram_mb,
                      need_at: &dyn Fn(u32) -> RamNeed| {
            let choice = choose_cores(
                &worker,
                max_cores,
                |_| None,
                0,
                largest_usable_worker_ram_mb,
                need_at,
            );
            (choice.cores, choice.fit, choice.reason)
        };
        let idle = || worker(128_000, 128_000, 0);
        assert_eq!(
            [
                choice(idle(), None, None, &linear(10)),
                choice(idle(), Some(29), None, &linear(10)),
                choice(idle(), None, Some(128_000), &linear(4_000)),
                choice(worker(128_000, 50_000, 0), None, None, &linear(1_000)),
                choice(
                    WorkerMetricsView {
                        running_builds: 1,
                        ..worker(128_000, 500, 0)
                    },
                    None,
                    Some(128_000),
                    &linear(1_000)
                ),
                choice(worker(128_000, 500, 0), None, Some(128_000), &linear(1_000)),
                choice(worker(32_000, 32_000, 0), None, Some(64_000), &linear(800)),
                choice(worker(60_000, 60_000, 0), None, None, &|_| {
                    RamNeed::Predicted(100_000)
                }),
                choice(worker(1_000, 1_000, 0), None, Some(2_000), &|_| {
                    RamNeed::Predicted(128_000)
                }),
                choice(worker(1_000, 1_000, 0), None, None, &|_| {
                    RamNeed::Predicted(128_000)
                }),
            ],
            [
                (64, RamFit::Fits, CoreCountReason::AllCores),
                (29, RamFit::Fits, CoreCountReason::CappedForOutOfMemory),
                (29, RamFit::Fits, CoreCountReason::PredictedRamTooHigh),
                (43, RamFit::Fits, CoreCountReason::FitsFreeRam),
                (1, RamFit::DoesNotFit, CoreCountReason::WaitsForFreeRam),
                (1, RamFit::Fits, CoreCountReason::RunsOnLargestRamWorker),
                (
                    64,
                    RamFit::WaitsForLargerWorker,
                    CoreCountReason::WaitsForLargerWorker
                ),
                (29, RamFit::Fits, CoreCountReason::PredictedRamTooHigh),
                (
                    1,
                    RamFit::WaitsForLargerWorker,
                    CoreCountReason::WaitsForLargerWorker
                ),
                (1, RamFit::DoesNotFit, CoreCountReason::WaitsForFreeRam),
            ]
        );
    }

    fn eight_core_worker_with_too_little_free_ram_while_idle() -> WorkerMetricsView {
        WorkerMetricsView {
            cpu_count: 8,
            ram_total_mb: 7_496,
            ram_free_mb: Some(4_400),
            ..WorkerMetricsView::default()
        }
    }

    fn above_the_free_ram_at_every_step(cores: u32) -> RamNeed {
        RamNeed::Predicted(5_000 + 100 * u64::from(cores))
    }

    #[test]
    fn an_idle_largest_worker_runs_a_build_above_its_free_ram_at_one_core() {
        for largest_usable_worker_ram_mb in [Some(7_496), Some(4_000), None] {
            let choice = choose_cores(
                &eight_core_worker_with_too_little_free_ram_while_idle(),
                None,
                |_| None,
                0,
                largest_usable_worker_ram_mb,
                above_the_free_ram_at_every_step,
            );
            assert_eq!(
                (choice.cores, choice.fit, choice.reason),
                (1, RamFit::Fits, CoreCountReason::RunsOnLargestRamWorker)
            );
        }
    }

    #[test]
    fn a_busy_or_smaller_worker_keeps_waiting_for_free_ram() {
        let idle = eight_core_worker_with_too_little_free_ram_while_idle();
        let reason = |worker: WorkerMetricsView, largest_usable_worker_ram_mb| {
            choose_cores(
                &worker,
                None,
                |_| None,
                0,
                largest_usable_worker_ram_mb,
                above_the_free_ram_at_every_step,
            )
            .reason
        };

        for busy in [
            WorkerMetricsView {
                running_builds: 1,
                ..idle
            },
            WorkerMetricsView {
                assigned_build_job_count: 1,
                ..idle
            },
        ] {
            assert_eq!(reason(busy, None), CoreCountReason::WaitsForFreeRam);
        }
        assert_eq!(reason(idle, Some(16_000)), CoreCountReason::WaitsForFreeRam);
        assert_ne!(
            reason(
                WorkerMetricsView {
                    ram_free_mb: None,
                    ..idle
                },
                None
            ),
            CoreCountReason::RunsOnLargestRamWorker
        );
        for reserving in [
            WorkerMetricsView {
                ram_reserved_mb: 1_000,
                ..idle
            },
            WorkerMetricsView {
                ram_reserved_for_waiting_build_mb: 1_000,
                ..idle
            },
        ] {
            assert_ne!(
                reason(reserving, None),
                CoreCountReason::RunsOnLargestRamWorker
            );
        }
    }

    #[test]
    fn an_idle_largest_worker_keeps_waiting_when_one_core_needs_more_than_its_total_ram() {
        let choice = choose_cores(
            &eight_core_worker_with_too_little_free_ram_while_idle(),
            None,
            |_| None,
            0,
            None,
            |_| RamNeed::Predicted(80_000),
        );
        assert_eq!(
            (choice.cores, choice.fit, choice.reason),
            (1, RamFit::DoesNotFit, CoreCountReason::WaitsForFreeRam)
        );
    }

    #[test]
    fn a_custom_policy_reason_carries_text_built_at_run_time() {
        let cores = 3;
        let reason = CoreCountReason::CustomPolicy(format!("Licence allows {cores} cores."));
        assert_eq!(
            serde_json::to_value(&reason).unwrap(),
            serde_json::json!({ "custom_policy": "Licence allows 3 cores." })
        );
        assert_eq!(
            serde_json::to_value(CoreCountReason::WaitsForFreeRam).unwrap(),
            serde_json::json!("waits_for_free_ram")
        );
    }

    #[test]
    fn a_worker_without_any_core_count_still_gets_one_core() {
        let unknown = WorkerMetricsView::default();
        let choice = choose_cores(&unknown, None, |_| None, 0, None, |_| RamNeed::Negligible);
        assert_eq!(choice.cores, 1);
    }

    #[test]
    fn test_build_ram_above_largest_worker_caps_ram_requirement_and_fits_at_reduced_core_count() {
        let choice = choose_cores(
            &worker(1_000, 800, 0),
            None,
            |_| None,
            0,
            Some(1_000),
            |_| RamNeed::Predicted(128_000),
        );
        assert_eq!((choice.cores, choice.fit), (43, RamFit::Fits));
        assert_eq!(choice.need, RamNeed::Predicted(672));
    }

    #[test]
    fn test_build_too_large_for_all_core_counts_on_smaller_than_largest_usable_worker_gets_no_cap_and_does_not_fit()
     {
        let choice = choose_cores(
            &worker(1_000, 1_000, 0),
            None,
            |_| None,
            0,
            Some(2_000),
            |_| RamNeed::Predicted(128_000),
        );
        assert_eq!(
            (choice.cores, choice.fit),
            (1, RamFit::WaitsForLargerWorker)
        );
    }

    #[test]
    fn build_that_fits_by_estimate_gets_same_core_count_with_or_without_largest_usable_worker_ram()
    {
        assert_eq!(
            choose_cores(
                &worker(128_000, 119_000, 0),
                None,
                |_| None,
                0,
                Some(128_000),
                linear(2_000)
            ),
            choose_cores(
                &worker(128_000, 119_000, 0),
                None,
                |_| None,
                0,
                None,
                linear(2_000)
            )
        );
    }

    fn medium_build_measured_with_two_cores(cores: u32) -> RamNeed {
        RamNeed::Predicted(match cores {
            0..=2 => 2_280,
            3 => 2_546,
            4 => 2_754,
            5..=6 => 3_076,
            _ => 3_327,
        })
    }

    fn eight_core_worker_with_2903_mb(free_mb: u64) -> WorkerMetricsView {
        WorkerMetricsView {
            cpu_count: 8,
            ..worker(2_903, free_mb, 0)
        }
    }

    #[test]
    fn test_too_small_worker_uses_largest_core_count_that_fits_ram() {
        for (free_mb, largest_mb, cores, reason) in [
            (2_486, 11_960, 2, CoreCountReason::FitsFreeRam),
            (2_800, 11_960, 4, CoreCountReason::FitsFreeRam),
            (2_486, 2_903, 2, CoreCountReason::FitsFreeRam),
        ] {
            let choice = choose_cores(
                &eight_core_worker_with_2903_mb(free_mb),
                None,
                |cores| (cores >= 2).then(|| medium_build_measured_with_two_cores(cores)),
                0,
                Some(largest_mb),
                medium_build_measured_with_two_cores,
            );
            assert_eq!(
                (choice.cores, choice.fit, choice.reason),
                (cores, RamFit::Fits, reason),
                "{free_mb} MB free, largest worker {largest_mb} MB"
            );
        }
    }

    #[test]
    fn measured_build_waits_for_more_memory_worker() {
        for (fewest_cores, free_mb) in [(Some(8), 2_903), (None, 2_903), (Some(2), 2_200)] {
            let choice = choose_cores(
                &eight_core_worker_with_2903_mb(free_mb),
                None,
                |cores| {
                    fewest_cores
                        .is_some_and(|fewest| cores >= fewest)
                        .then(|| medium_build_measured_with_two_cores(cores))
                },
                0,
                Some(11_960),
                medium_build_measured_with_two_cores,
            );
            assert_eq!(
                (choice.cores, choice.fit),
                (8, RamFit::WaitsForLargerWorker),
                "built with {fewest_cores:?} cores before, {free_mb} MB free"
            );
        }
    }

    fn fleet(cpu_time_ms: Option<f64>, build_time_ms: Option<f64>) -> InstanceContext {
        let over_a_day = |mean| Windowed {
            w24h: mean,
            ..Windowed::default()
        };
        InstanceContext {
            cpu_time_ms: over_a_day(cpu_time_ms),
            build_time_ms: over_a_day(build_time_ms),
            ..InstanceContext::default()
        }
    }

    fn averaging(cores: f64) -> BuildEstimate {
        BuildEstimate {
            avg_cores: Some(cores),
            ..BuildEstimate::default()
        }
    }

    #[test]
    fn expected_millicores_falls_back_to_fleet_then_zero() {
        let unknown = BuildEstimate::default();
        let fleet_of_two = fleet(Some(60_000.0), Some(30_000.0));

        assert_eq!(
            expected_millicores(&averaging(2.5), &fleet_of_two, 16),
            2_500
        );
        assert_eq!(
            expected_millicores(&averaging(2.5), &fleet_of_two, 2),
            2_000
        );
        assert_eq!(expected_millicores(&unknown, &fleet_of_two, 16), 2_000);
        assert_eq!(
            expected_millicores(&unknown, &fleet(None, Some(30_000.0)), 16),
            0
        );
        assert_eq!(
            expected_millicores(&unknown, &fleet(Some(0.0), Some(30_000.0)), 16),
            0
        );
        assert_eq!(
            expected_millicores(&unknown, &fleet(Some(60_000.0), Some(0.0)), 16),
            0
        );
    }

    #[test]
    fn expected_millicores_is_at_least_a_tenth_core() {
        let barely_busy = averaging(0.01);

        assert_eq!(
            expected_millicores(&barely_busy, &InstanceContext::default(), 16),
            100
        );
        assert_eq!(
            expected_millicores(&barely_busy, &InstanceContext::default(), 0),
            100
        );
    }
}
