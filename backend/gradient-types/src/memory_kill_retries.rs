/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use serde::Serialize;

const MEMORY_MORE_THRESHOLD_PERCENT: u64 = 110;
const BUILD_FREE_MEMORY_PERCENT: u64 = 80;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AttemptKilledForMemory {
    pub cores: u32,
    pub peak_ram_mb: Option<u64>,
    pub ram_available_mb: Option<u64>,
    pub ram_without_jobs_mb: Option<u64>,
    pub ram_total_mb: Option<u64>,
}

impl AttemptKilledForMemory {
    /// Peak is a sampled value and can be too low. The build had at least the memory available at
    /// build start, so the peak can be higher than that sample.
    pub fn actual_memory_mb(&self) -> Option<u64> {
        self.peak_ram_mb
            .max(self.ram_available_mb)
            .or(self.ram_total_mb)
    }

    pub fn max_worker_memory_mb(&self) -> Option<u64> {
        self.ram_without_jobs_mb
            .or(self.ram_total_mb)
            .max(self.actual_memory_mb())
    }

    pub fn is_best_possible_attempt(&self, best_worker_memory_mb: u64) -> bool {
        self.cores <= 1
            && self
                .ram_available_mb
                .and(self.actual_memory_mb())
                .or(single_build_memory_mb(
                    self.ram_without_jobs_mb,
                    self.ram_total_mb,
                ))
                .is_none_or(|mb| !memory_at_least_ten_percent_more(best_worker_memory_mb, mb))
    }
}

const fn memory_at_least_ten_percent_more(memory_mb: u64, than_mb: u64) -> bool {
    memory_mb.saturating_mul(100) >= than_mb.saturating_mul(MEMORY_MORE_THRESHOLD_PERCENT)
}

const fn memory_plus_ten_percent(memory_mb: u64) -> u64 {
    memory_mb
        .saturating_mul(MEMORY_MORE_THRESHOLD_PERCENT)
        .div_ceil(100)
}

const fn almost_all_memory(worker_memory_mb: u64) -> u64 {
    let mb = worker_memory_mb.saturating_mul(100) / MEMORY_MORE_THRESHOLD_PERCENT + 1;
    if mb < worker_memory_mb {
        mb
    } else {
        worker_memory_mb
    }
}

pub fn single_build_memory_mb(
    ram_without_jobs_mb: Option<u64>,
    ram_total_mb: Option<u64>,
) -> Option<u64> {
    ram_without_jobs_mb
        .or_else(|| Some(ram_total_mb?.saturating_mul(BUILD_FREE_MEMORY_PERCENT) / 100))
        .filter(|mb| *mb > 0)
}

pub fn fewer_cores(cores: u32) -> u32 {
    cores.saturating_sub(1).min((2 * cores).div_ceil(3)).max(1)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NextAttemptLimits {
    pub max_cores: Option<u32>,
    pub min_build_memory_mb: u64,
    memory_limit_mb: u64,
}

/// Each kill takes away one step of cores, unless a worker with at least 10 percent more memory than
/// the workers of all kills exists. Workers of the same size report slightly different memory, so
/// smaller differences do not count. The last step has 1 core and almost all memory of the best
/// worker.
pub fn next_attempt_limits(
    kills: &[AttemptKilledForMemory],
    best_worker_memory_mb: u64,
) -> NextAttemptLimits {
    let Some(killed_mb) = kills
        .iter()
        .map(AttemptKilledForMemory::actual_memory_mb)
        .max()
    else {
        return NextAttemptLimits::default();
    };
    let memory_limit_mb = match kills {
        [
            AttemptKilledForMemory {
                peak_ram_mb: Some(peak_mb @ 1..),
                ..
            },
        ] => memory_plus_ten_percent(peak_mb.saturating_mul(2)),
        _ => killed_mb.map_or(u64::MAX, |mb| mb.saturating_mul(2)),
    };
    let killed_worker_mb = kills
        .iter()
        .map(|kill| kill.max_worker_memory_mb().unwrap_or(u64::MAX))
        .fold(0, u64::max);
    if memory_at_least_ten_percent_more(best_worker_memory_mb, killed_worker_mb) {
        return NextAttemptLimits {
            max_cores: None,
            min_build_memory_mb: memory_plus_ten_percent(killed_worker_mb),
            memory_limit_mb,
        };
    }
    let mut killed_cores: Vec<u32> = kills.iter().map(|kill| kill.cores).collect();
    killed_cores.sort_unstable_by_key(|cores| std::cmp::Reverse(*cores));
    let max_cores = killed_cores.into_iter().fold(u32::MAX, |max_cores, cores| {
        fewer_cores(max_cores.min(cores))
    });
    let almost_best_mb = almost_all_memory(best_worker_memory_mb);
    let is_last_step = max_cores <= 1;
    NextAttemptLimits {
        max_cores: Some(max_cores),
        min_build_memory_mb: killed_mb
            .filter(|_| !is_last_step)
            .map_or(almost_best_mb, |mb| {
                memory_plus_ten_percent(mb).min(almost_best_mb)
            }),
        memory_limit_mb: if is_last_step {
            u64::MAX
        } else {
            memory_limit_mb
        },
    }
}

impl NextAttemptLimits {
    pub fn reserve_memory_mb(&self, worker_memory_mb: u64) -> Option<u64> {
        (worker_memory_mb >= self.min_build_memory_mb)
            .then(|| almost_all_memory(worker_memory_mb).min(self.memory_limit_mb))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kill(cores: u32, available_mb: u64, worker_mb: u64) -> AttemptKilledForMemory {
        AttemptKilledForMemory {
            cores,
            ram_available_mb: Some(available_mb),
            ram_without_jobs_mb: Some(worker_mb),
            ..Default::default()
        }
    }

    #[test]
    fn memory_of_kill_is_peak_or_available_ram_then_total_ram() {
        for (peak_ram_mb, ram_available_mb, ram_total_mb, expected) in [
            (Some(1_598), Some(2_581), Some(3_000), Some(2_581)),
            (Some(2_700), Some(2_581), Some(3_000), Some(2_700)),
            (Some(1_598), None, Some(3_000), Some(1_598)),
            (None, None, Some(3_000), Some(3_000)),
            (None, None, None, None),
        ] {
            let kill = AttemptKilledForMemory {
                cores: 8,
                peak_ram_mb,
                ram_available_mb,
                ram_total_mb,
                ..Default::default()
            };
            assert_eq!(kill.actual_memory_mb(), expected, "{kill:?}");
        }
    }

    #[test]
    fn worker_without_memory_report_offers_80_percent_of_total_ram() {
        for (ram_without_jobs_mb, ram_total_mb, expected) in [
            (Some(2_581), Some(3_000), Some(2_581)),
            (None, Some(3_000), Some(2_400)),
            (None, Some(0), None),
            (None, None, None),
        ] {
            assert_eq!(
                single_build_memory_mb(ram_without_jobs_mb, ram_total_mb),
                expected
            );
        }
        let unreported = AttemptKilledForMemory {
            cores: 8,
            peak_ram_mb: Some(1_936),
            ram_total_mb: Some(3_000),
            ..Default::default()
        };
        for (best_mb, max_cores) in [(2_640, Some(6)), (3_299, Some(6)), (3_300, None)] {
            assert_eq!(
                next_attempt_limits(&[unreported], best_mb).max_cores,
                max_cores,
                "best worker {best_mb} MB"
            );
        }
    }

    #[test]
    fn each_kill_reduces_cores_unless_larger_worker_exists() {
        for (kills, best_mb, max_cores, min_build_memory_mb) in [
            (vec![], 3_000, None, 0),
            (vec![kill(8, 3_000, 3_000)], 3_299, Some(6), 3_000),
            (vec![kill(8, 3_000, 3_000)], 3_300, None, 3_300),
            (vec![kill(8, 1_000, 3_000)], 3_000, Some(6), 1_100),
            (
                vec![kill(8, 1_000, 3_000), kill(8, 2_800, 3_000)],
                3_000,
                Some(4),
                2_728,
            ),
            (
                vec![kill(8, 3_000, 3_000), kill(16, 12_000, 12_000)],
                12_000,
                Some(6),
                10_910,
            ),
            (vec![kill(2, 1_000, 3_000)], 3_000, Some(1), 2_728),
            (vec![kill(4, 3_000, 3_000)], 0, Some(3), 0),
        ] {
            let limits = next_attempt_limits(&kills, best_mb);
            assert_eq!(
                (limits.max_cores, limits.min_build_memory_mb),
                (max_cores, min_build_memory_mb),
                "best worker {best_mb} MB, {kills:?}"
            );
        }
        let unknown_memory = AttemptKilledForMemory {
            cores: 4,
            ..Default::default()
        };
        assert_eq!(
            next_attempt_limits(&[unknown_memory], 64_000).max_cores,
            Some(3)
        );
    }

    #[test]
    fn next_attempt_gets_twice_the_memory_or_a_worker_of_its_own() {
        for (killed, best_mb, worker_mb, required_mb) in [
            (kill(8, 3_000, 3_000), 12_000, 3_000, None),
            (kill(8, 3_000, 3_000), 12_000, 3_300, Some(3_001)),
            (kill(8, 3_000, 3_000), 12_000, 12_000, Some(6_000)),
            (kill(8, 11_000, 15_000), 15_000, 15_000, Some(13_637)),
            (kill(8, 8_000, 60_000), 60_000, 30_000, Some(16_000)),
            (kill(8, 8_000, 60_000), 60_000, 8_500, None),
            (kill(2, 8_000, 60_000), 60_000, 30_000, None),
            (kill(2, 8_000, 60_000), 60_000, 60_000, Some(54_546)),
        ] {
            assert_eq!(
                next_attempt_limits(&[killed], best_mb).reserve_memory_mb(worker_mb),
                required_mb,
                "worker {worker_mb} MB, best worker {best_mb} MB, {killed:?}"
            );
        }
        assert_eq!(
            NextAttemptLimits::default().reserve_memory_mb(3_000),
            Some(0)
        );
    }

    #[test]
    fn first_retry_gets_twice_the_measured_peak_and_later_ones_twice_the_available_ram() {
        let measured = |cores, peak_mb| AttemptKilledForMemory {
            peak_ram_mb: Some(peak_mb),
            ..kill(cores, 60_000, 60_000)
        };
        for (kills, best_mb, required_mb) in [
            (vec![measured(16, 2_000)], 60_000, 4_400),
            (vec![measured(16, 2_000)], 120_000, 4_400),
            (vec![measured(16, 0)], 60_000, 54_546),
            (vec![kill(16, 60_000, 60_000)], 60_000, 54_546),
            (vec![measured(2, 2_000)], 60_000, 54_546),
            (
                vec![measured(16, 2_000), measured(10, 2_000)],
                60_000,
                54_546,
            ),
        ] {
            assert_eq!(
                next_attempt_limits(&kills, best_mb).reserve_memory_mb(best_mb),
                Some(required_mb),
                "best worker {best_mb} MB, {kills:?}"
            );
        }
    }

    #[test]
    fn last_possible_attempt_has_one_core_and_almost_the_best_worker() {
        let unreported = AttemptKilledForMemory {
            cores: 1,
            peak_ram_mb: Some(1_000),
            ram_total_mb: Some(3_000),
            ..Default::default()
        };
        for (killed, best_mb, expected) in [
            (kill(1, 3_000, 3_000), 3_000, true),
            (kill(1, almost_all_memory(3_000), 3_000), 3_000, true),
            (kill(1, 2_000, 3_000), 3_000, false),
            (kill(1, 3_000, 3_000), 3_300, false),
            (kill(2, 3_000, 3_000), 3_000, false),
            (kill(1, 3_000, 3_000), 0, true),
            (unreported, 2_400, true),
            (unreported, 2_640, false),
        ] {
            assert_eq!(
                killed.is_best_possible_attempt(best_mb),
                expected,
                "best worker {best_mb} MB, {killed:?}"
            );
        }
    }
}
