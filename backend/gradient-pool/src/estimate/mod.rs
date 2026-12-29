/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod cores;
mod log_measure_prediction;
pub mod model;
pub mod phase_capacity;

pub use cores::{CoreChoice, CoreCountReason, choose_cores, core_steps, expected_millicores};
pub use model::{DerivationTraits, GroupKey, Model, Sample, input_overlap, median};
pub use phase_capacity::{
    BuildResourceTimeline, CapacityCheck, CapacityStep, FlatCoreCheckReason, OverlapPeaks,
    PhaseOverlapCheck, RunningBuildUsage, WorkerCapacity, candidate_peak_cpu_ram_builds,
    observed_ram_reservation, phase_overlap_check, scale_usage_phases,
};

use crate::score::weights::{FEW_SAMPLES_SPREAD, RAM_FLOOR_MARGIN, RAM_UPPER_Z, REFERENCE_CORES};
use gradient_types::memory_kill_retries::AttemptKilledForMemory;
use gradient_wire::types::ResourceUsageSegment;
use serde::Serialize;

pub const MILLISECONDS_PER_SECOND: f64 = 1000.0;

pub fn estimated_build_seconds(estimate: &BuildEstimate) -> f64 {
    estimate
        .build_ms(REFERENCE_CORES)
        .map_or(1.0, |ms| ms / MILLISECONDS_PER_SECOND)
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CoreEffect {
    Exponent(f64),
    ParallelShare(f64),
    MeasuredRam {
        fewest_cores: u32,
        most_cores: u32,
        most_cores_of_three_builds: u32,
        exponent_between: f64,
        exponent_above: f64,
    },
}

impl Default for CoreEffect {
    fn default() -> Self {
        Self::Exponent(0.0)
    }
}

impl CoreEffect {
    fn log_change_from_one_core(self, cores: u32) -> f64 {
        let cores = cores.max(1);
        match self {
            Self::Exponent(exponent) => exponent * f64::from(cores).ln(),
            Self::ParallelShare(share) => (1.0 - share + share / f64::from(cores)).ln(),
            Self::MeasuredRam {
                fewest_cores,
                most_cores,
                exponent_between,
                exponent_above,
                ..
            } => {
                let measured_cores = f64::from(cores.clamp(fewest_cores, most_cores));
                let cores_above = f64::from(cores.max(most_cores)) / f64::from(most_cores);
                exponent_between * measured_cores.ln() + exponent_above * cores_above.ln()
            }
        }
    }

    fn log_change_from_reference(self, cores: u32) -> f64 {
        self.log_change_from_one_core(cores) - self.log_change_from_one_core(REFERENCE_CORES)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct LogCurve {
    pub at_reference: f64,
    pub core_effect: CoreEffect,
    pub spread: f64,
}

impl LogCurve {
    fn log_at(&self, cores: u32) -> f64 {
        let fitted = |cores| self.at_reference + self.core_effect.log_change_from_reference(cores);
        match self.core_effect {
            CoreEffect::MeasuredRam {
                fewest_cores,
                most_cores,
                ..
            } if cores < most_cores => {
                let cores = cores.max(fewest_cores);
                let log_core_ratio = (f64::from(most_cores) / f64::from(cores)).ln();
                fitted(cores).max(fitted(most_cores) - log_core_ratio)
            }
            _ => fitted(cores),
        }
    }

    pub fn median(&self, cores: u32) -> f64 {
        self.log_at(cores).exp()
    }

    pub fn upper(&self, cores: u32) -> f64 {
        let spread = match self.core_effect {
            CoreEffect::MeasuredRam {
                most_cores_of_three_builds,
                ..
            } if cores > most_cores_of_three_builds => self.spread.max(FEW_SAMPLES_SPREAD),
            _ => self.spread,
        };
        (self.log_at(cores) + RAM_UPPER_Z * spread).exp()
    }

    fn upper_within_measured_cores(&self, cores: u32) -> f64 {
        let cores = match self.core_effect {
            CoreEffect::MeasuredRam { most_cores, .. } => cores.min(most_cores),
            _ => cores,
        };
        (self.log_at(cores) + RAM_UPPER_Z * self.spread).exp()
    }

    fn flat(value: f64) -> Self {
        Self {
            at_reference: value.max(1.0).ln(),
            core_effect: CoreEffect::default(),
            spread: 0.0,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct BuildEstimate {
    pub ram: Option<LogCurve>,
    pub build_time: Option<LogCurve>,
    pub avg_cores: Option<f64>,
    pub cpu_time_ms: Option<f64>,
    pub output_nar_bytes: Option<u64>,
    pub output_nar_bytes_known: bool,
    pub compressed_per_output_byte: Option<f64>,
    pub own_samples: u32,
    pub ram_floor: Vec<(u32, u64)>,
    pub attempts_killed_for_memory: Vec<AttemptKilledForMemory>,
    pub usage_phases: Vec<ResourceUsageSegment>,
}

impl Default for &BuildEstimate {
    fn default() -> Self {
        &NO_ESTIMATE
    }
}

pub static NO_ESTIMATE: BuildEstimate = BuildEstimate {
    ram: None,
    build_time: None,
    avg_cores: None,
    cpu_time_ms: None,
    output_nar_bytes: None,
    output_nar_bytes_known: false,
    compressed_per_output_byte: None,
    own_samples: 0,
    ram_floor: Vec::new(),
    attempts_killed_for_memory: Vec::new(),
    usage_phases: Vec::new(),
};

impl BuildEstimate {
    pub fn fixed(ram_mb: Option<u64>, build_ms: Option<u64>, own_samples: u32) -> Self {
        Self {
            ram: ram_mb.map(|mb| LogCurve::flat(mb as f64)),
            build_time: build_ms.map(|ms| LogCurve::flat(ms as f64)),
            own_samples,
            ..Self::default()
        }
    }

    pub fn ram_mb(&self, cores: u32) -> Option<u64> {
        self.at_least_ram_floor(self.ram.map(|curve| curve.upper(cores)), cores)
    }

    /// RAM reserved on a worker that is too small can keep the margin for packages with only one
    /// recorded build. A new version can need more RAM than every recorded version.
    pub fn ram_mb_with_safety_margin(&self, cores: u32) -> Option<u64> {
        let curve = self.ram?;
        let CoreEffect::MeasuredRam { fewest_cores, .. } = curve.core_effect else {
            return None;
        };
        let with_margin = LogCurve {
            spread: curve.spread.max(FEW_SAMPLES_SPREAD),
            ..curve
        };
        (cores >= fewest_cores)
            .then(|| self.at_least_ram_floor(Some(with_margin.upper(cores)), cores))
            .flatten()
    }

    pub fn ram_mb_within_measured_cores(&self, cores: u32) -> Option<u64> {
        let predicted = self
            .ram
            .map(|curve| curve.upper_within_measured_cores(cores));
        self.at_least_ram_floor(predicted, cores)
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded and positive"
    )]
    fn at_least_ram_floor(&self, predicted: Option<f64>, cores: u32) -> Option<u64> {
        let floor = self
            .ram_floor
            .iter()
            .filter(|(at, _)| cores >= *at)
            .map(|(_, mb)| *mb as f64 * RAM_FLOOR_MARGIN)
            .reduce(f64::max);
        let mb = match (predicted, floor) {
            (Some(predicted), Some(floor)) => predicted.max(floor),
            (predicted, floor) => predicted.or(floor)?,
        };
        Some(mb.round() as u64)
    }

    pub fn build_ms(&self, cores: u32) -> Option<f64> {
        self.build_time.map(|curve| curve.median(cores))
    }

    pub fn learn(&mut self, fresh: BuildEstimate) {
        let (output_nar_bytes, compressed_per_output_byte) = if self.output_nar_bytes_known {
            (
                self.output_nar_bytes,
                self.compressed_per_output_byte
                    .or(fresh.compressed_per_output_byte),
            )
        } else {
            (
                fresh.output_nar_bytes.or(self.output_nar_bytes),
                fresh
                    .compressed_per_output_byte
                    .or(self.compressed_per_output_byte),
            )
        };
        let output_nar_bytes_known = self.output_nar_bytes_known || fresh.output_nar_bytes_known;
        let mut ram_floor = fresh.ram_floor.clone();
        ram_floor.extend(
            self.ram_floor
                .iter()
                .filter(|f| !fresh.ram_floor.contains(f)),
        );
        *self = BuildEstimate {
            output_nar_bytes,
            output_nar_bytes_known,
            compressed_per_output_byte,
            ram_floor,
            ..fresh
        };
    }

    pub fn raise_ram_to(&mut self, observed_mb: u64) {
        self.ram_floor.push((1, observed_mb));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_out_of_memory_floor_holds_without_a_fitted_estimate() {
        let killed = BuildEstimate {
            ram_floor: vec![(16, 20_000)],
            ..BuildEstimate::default()
        };

        assert_eq!(killed.ram_mb(16), Some(22_000));
        assert_eq!(killed.ram_mb(64), Some(22_000));
        assert_eq!(killed.ram_mb(8), None);
    }

    #[test]
    fn a_fresh_output_size_replaces_the_learned_one_and_a_missing_one_keeps_it() {
        let mut learned = BuildEstimate {
            output_nar_bytes: Some(1_000),
            ..BuildEstimate::default()
        };

        learned.learn(BuildEstimate {
            output_nar_bytes: Some(5_000),
            ..BuildEstimate::default()
        });
        assert_eq!(learned.output_nar_bytes, Some(5_000));

        learned.learn(BuildEstimate::default());
        assert_eq!(learned.output_nar_bytes, Some(5_000));
    }

    #[test]
    fn a_learned_compression_ratio_only_fills_in_beside_a_known_output_size() {
        let build = |output_nar_bytes_known, compressed_per_output_byte| BuildEstimate {
            output_nar_bytes: Some(1_000),
            output_nar_bytes_known,
            compressed_per_output_byte,
            ..BuildEstimate::default()
        };

        for (known, old, fresh, expected) in [
            (true, Some(0.1), Some(0.5), Some(0.1)),
            (true, None, Some(0.5), Some(0.5)),
            (false, Some(0.1), Some(0.5), Some(0.5)),
            (false, Some(0.1), None, Some(0.1)),
        ] {
            let mut estimate = build(known, old);
            estimate.learn(build(false, fresh));

            assert_eq!(estimate.compressed_per_output_byte, expected);
        }
    }

    #[test]
    fn a_learned_output_size_never_replaces_a_known_one() {
        let mut known = BuildEstimate {
            output_nar_bytes: Some(1_000),
            output_nar_bytes_known: true,
            ..BuildEstimate::default()
        };

        known.learn(BuildEstimate {
            output_nar_bytes: Some(5_000),
            ..BuildEstimate::default()
        });

        assert_eq!(known.output_nar_bytes, Some(1_000));
        assert!(known.output_nar_bytes_known);
    }
}
