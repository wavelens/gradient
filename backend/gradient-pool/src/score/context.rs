/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap};

use gradient_wire::types::{BuildSpecKind, ResourceUsageSegment};

use crate::estimate::BuildEstimate;
use crate::score::weights::{CHAIN_FULL_POINTS_SECONDS, CHAIN_STEP_SHARE};

/// `None` is marking a window without samples. A measured zero is honored instead of being replaced
/// by a rule's fallback constant.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Windowed {
    pub w5m: Option<f64>,
    pub w1h: Option<f64>,
    pub w24h: Option<f64>,
}

impl InstanceContext {
    /// A build without history is expected to peak like the mean build of the instance.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "whole number clamped at zero"
    )]
    pub fn unmeasured_build_ram_mb(&self) -> u64 {
        let mean = self.peak_ram_mb.w24h.or(self.peak_ram_mb.w1h);
        mean.map_or(0, |mb| mb.max(0.0).trunc() as u64)
    }

    pub fn learned_slowdown_per_extra_build(&self, worker_id: Option<&str>) -> Option<f64> {
        worker_id
            .and_then(|id| self.contention_per_worker.get(id).copied())
            .or(self.fallback_slowdown_per_extra_build)
    }

    pub fn build_time_curve(&self, worker_id: Option<&str>) -> Option<&RelativeBuildTimeCurve> {
        worker_id
            .and_then(|id| self.measured_relative_build_time_per_worker.get(id))
            .or(self.fallback_measured_relative_build_time.as_ref())
    }

    pub fn relative_build_time(&self, worker_id: Option<&str>, other_builds: u32) -> Option<f64> {
        if let Some(curve) = self.build_time_curve(worker_id) {
            return Some(curve.relative_build_time(other_builds));
        }
        self.learned_slowdown_per_extra_build(worker_id)
            .map(|k| 1.0 + k * f64::from(other_builds))
    }

    pub fn slowdown_per_extra_build(&self, worker_id: Option<&str>) -> f64 {
        self.learned_slowdown_per_extra_build(worker_id)
            .unwrap_or(crate::score::weights::BUILD_CONTENTION_PER_BUILD)
    }

    pub fn stored_per_nar_byte(&self) -> f64 {
        self.compression_ratio
            .filter(|ratio| *ratio > 0.0)
            .unwrap_or(crate::score::weights::STORED_PER_NAR_BYTE_FALLBACK)
    }

    pub fn download_storage_secs(&self, nar_bytes: u64) -> f64 {
        self.storage_secs(nar_bytes, self.storage_download_rate_mbps)
    }

    pub fn upload_storage_secs(&self, nar_bytes: u64) -> f64 {
        self.storage_secs(nar_bytes, self.storage_upload_rate_mbps)
    }

    fn storage_secs(&self, nar_bytes: u64, rate_mbps: Option<f64>) -> f64 {
        const STORED_BYTES_PER_MEGABIT: f64 = 125_000.0;
        rate_mbps.filter(|mbps| *mbps > 0.0).map_or(0.0, |mbps| {
            nar_bytes as f64 * self.stored_per_nar_byte() / (mbps * STORED_BYTES_PER_MEGABIT)
        })
    }
}

impl Windowed {
    pub fn w1h_or(self, fallback: f64) -> f64 {
        self.w1h.unwrap_or(fallback)
    }

    pub fn w24h_or(self, fallback: f64) -> f64 {
        self.w24h.unwrap_or(fallback)
    }
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RelativeBuildTimeCurve {
    time_by_parallel_count: BTreeMap<u32, f64>,
    slowdown_per_extra_build: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BuildTimeEffect {
    pub parallel_count_log_effect: f64,
    pub metric_row_count: u64,
}

const PRIOR_WEIGHT_ROWS: f64 = 100.0;

impl RelativeBuildTimeCurve {
    pub fn new(
        measured: &BTreeMap<u32, BuildTimeEffect>,
        slope: f64,
        prior: Option<&RelativeBuildTimeCurve>,
    ) -> Option<Self> {
        let (&lowest, lowest_effect) = measured.first_key_value()?;
        let anchor = 1.0 + slope * f64::from(lowest);
        let prior_time = |count: u32| {
            prior.map_or(1.0 + slope * f64::from(count), |prior| {
                prior.relative_build_time(count)
            })
        };
        let mut highest = 0.0_f64;
        let time_by_parallel_count = measured
            .iter()
            .map(|(&count, effect)| {
                let rows = effect.metric_row_count as f64;
                let measured_time = anchor
                    * (effect.parallel_count_log_effect - lowest_effect.parallel_count_log_effect)
                        .exp();
                let shrunk_time = (rows * measured_time + PRIOR_WEIGHT_ROWS * prior_time(count))
                    / (rows + PRIOR_WEIGHT_ROWS);
                highest = highest.max(shrunk_time);
                (count, highest)
            })
            .collect();
        Some(Self {
            time_by_parallel_count,
            slowdown_per_extra_build: slope,
        })
    }

    pub fn relative_build_time(&self, other_builds: u32) -> f64 {
        let slope = self.slowdown_per_extra_build;
        let below = self
            .time_by_parallel_count
            .range(..=other_builds)
            .next_back();
        let above = self.time_by_parallel_count.range(other_builds..).next();
        match (below, above) {
            (Some((&low, &low_time)), Some((&high, &high_time))) if low < high => {
                let fraction_between_counts = f64::from(other_builds - low) / f64::from(high - low);
                low_time + (high_time - low_time) * fraction_between_counts
            }
            (Some((_, &measured)), Some(_)) => measured,
            (Some((&highest, &highest_time)), None) => {
                highest_time + slope * f64::from(other_builds - highest)
            }
            (None, _) => 1.0 + slope * f64::from(other_builds),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TransferTimings {
    pub secs_per_transfer: f64,
    pub secs_per_path: f64,
    pub secs_per_mb: f64,
}

impl TransferTimings {
    pub fn estimated_seconds(&self, paths: f64, mb: f64) -> f64 {
        self.secs_per_transfer + paths * self.secs_per_path + mb * self.secs_per_mb
    }
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WorkerTransferCosts {
    pub timings_by_worker: HashMap<String, TransferTimings>,
    pub combined_timings: Option<TransferTimings>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ExpectedUpload {
    pub starts_in_secs: f64,
    pub nar_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StorageBacklog {
    pub download_secs: f64,
    pub upload_secs: f64,
    #[serde(skip)]
    pub expected_uploads: Vec<ExpectedUpload>,
}

impl StorageBacklog {
    pub fn upload_bytes_starting_near(&self, starts_in_secs: f64, limit_secs: f64) -> u64 {
        let uploads = &self.expected_uploads;
        let first = uploads.partition_point(|u| u.starts_in_secs < starts_in_secs - limit_secs);
        let end = uploads.partition_point(|u| u.starts_in_secs <= starts_in_secs + limit_secs);
        uploads
            .get(first..end)
            .unwrap_or_default()
            .iter()
            .map(|u| u.nar_bytes)
            .fold(0, u64::saturating_add)
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct InstanceContext {
    pub wait_secs: Windowed,
    pub build_time_ms: Windowed,
    pub build_time_median_ms: Windowed,
    pub peak_ram_mb: Windowed,
    pub cpu_time_ms: Windowed,
    pub avg_cpu_pct: Windowed,
    pub disk_bytes: Windowed,
    pub oom_rate: Windowed,
    pub closure_size: Windowed,
    pub nar_size_mb: Windowed,
    pub missing_paths: Windowed,
    pub dependency_cnt: Windowed,
    pub completed: Windowed,
    pub active_builds: u32,
    pub pending_builds: u32,
    pub total_workers: u32,
    pub idle_workers: u32,
    pub cpu_core_score_mean: Option<f64>,
    pub downloads_in_flight: u32,
    pub uploads_in_flight: u32,
    pub download_slots: u32,
    pub upload_slots: u32,
    pub storage_backlog_limit_secs: u64,
    pub storage_backlog: StorageBacklog,
    pub compression_ratio: Option<f64>,
    pub storage_download_rate_mbps: Option<f64>,
    pub storage_upload_rate_mbps: Option<f64>,
    pub input_download_costs_by_bytes: WorkerTransferCosts,
    pub output_upload_costs: WorkerTransferCosts,
    pub substitute_transfer_costs_by_bytes: WorkerTransferCosts,
    pub contention_per_worker: HashMap<String, f64>,
    pub fallback_slowdown_per_extra_build: Option<f64>,
    pub measured_relative_build_time_per_worker: HashMap<String, RelativeBuildTimeCurve>,
    pub fallback_measured_relative_build_time: Option<RelativeBuildTimeCurve>,
}

impl InstanceContext {
    pub fn for_worker(&self, worker_id: &str) -> Self {
        let mut context = self.clone();
        for costs in [
            &mut context.input_download_costs_by_bytes,
            &mut context.output_upload_costs,
            &mut context.substitute_transfer_costs_by_bytes,
        ] {
            costs.timings_by_worker.retain(|id, _| id == worker_id);
        }
        context
            .contention_per_worker
            .retain(|id, _| id == worker_id);
        context
            .measured_relative_build_time_per_worker
            .retain(|id, _| id == worker_id);
        context
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WorkerMetricsView {
    pub cpu_count: u32,
    pub build_cores: u32,
    pub cpu_core_score: u32,
    pub ram_total_mb: u64,
    pub ram_free_mb: Option<u64>,
    pub cpu_usage_pct: Option<f32>,
    pub disk_speed_mbps: Option<f32>,
    pub upload_speed_mbps: Option<f32>,
    pub download_speed_mbps: Option<f32>,
    pub running_builds: u32,
    pub assigned_build_job_count: u32,
    pub running_build_millicores: u32,
    pub ram_reserved_mb: u64,
    pub ram_reserved_unused_mb: Option<u64>,
    pub ram_reserved_for_waiting_build_mb: u64,
    pub chain_step_builds_over_limit: u32,
}

/// The RAM a job is expected to hold on its worker, reserved from the assignment to the release.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RamNeed {
    #[default]
    Negligible,
    Predicted(u64),
    Unmeasured,
}

impl RamNeed {
    pub fn of_build(predicted_peak_ram_mb: Option<u64>, substitution: bool, fetch: bool) -> Self {
        match predicted_peak_ram_mb {
            _ if substitution => Self::Negligible,
            Some(peak) => Self::Predicted(peak),
            None if fetch => Self::Negligible,
            None => Self::Unmeasured,
        }
    }

    pub fn reserved_mb(self, unmeasured_build_ram_mb: u64) -> u64 {
        match self {
            Self::Negligible => 0,
            Self::Predicted(peak) => peak,
            Self::Unmeasured => unmeasured_build_ram_mb,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RamFit {
    Fits,
    FitsOnceRamIsReleased,
    DoesNotFit,
    WaitsForLargerWorker,
}

impl WorkerMetricsView {
    pub fn full_cores(&self) -> u32 {
        match self.build_cores {
            0 => self.cpu_count.max(1),
            cores if self.cpu_count > 0 => cores.min(self.cpu_count),
            cores => cores,
        }
    }

    pub fn cap_phase_cpu_use(&self, phases: &[ResourceUsageSegment]) -> Vec<ResourceUsageSegment> {
        let limit = match self.cpu_count {
            0 => u32::MAX,
            _ => self.full_cores().saturating_mul(1000),
        };
        phases
            .iter()
            .map(|phase| ResourceUsageSegment {
                avg_millicores: phase.avg_millicores.min(limit),
                ..*phase
            })
            .collect()
    }

    pub fn ram_fit(&self, needed_mb: u64) -> RamFit {
        if needed_mb == 0 || self.ram_available_mb().is_none_or(|free| needed_mb <= free) {
            RamFit::Fits
        } else if self.will_release_ram() && needed_mb <= self.ram_total_mb {
            RamFit::FitsOnceRamIsReleased
        } else {
            RamFit::DoesNotFit
        }
    }

    pub fn ram_unreserved_mb(&self) -> Option<u64> {
        (self.ram_total_mb > 0).then(|| self.ram_total_mb.saturating_sub(self.ram_reserved_mb))
    }

    /// A build reaches its peak minutes after its assignment. The measured free RAM alone would
    /// let a burst of assignments overcommit the worker, so the predicted peaks of the jobs
    /// already assigned are bounding it too.
    pub fn ram_available_mb(&self) -> Option<u64> {
        let free = match (self.ram_free_mb, self.ram_reserved_unused_mb) {
            (Some(free), Some(unused)) => Some(free.saturating_sub(unused)),
            (free, _) => free,
        };
        let available = match (free, self.ram_unreserved_mb()) {
            (Some(free), Some(unreserved)) => Some(free.min(unreserved)),
            (free, unreserved) => free.or(unreserved),
        };
        available.map(|mb| mb.saturating_sub(self.ram_reserved_for_waiting_build_mb))
    }

    pub fn will_release_ram(&self) -> bool {
        self.ram_reserved_mb + self.ram_reserved_for_waiting_build_mb > 0
    }

    pub fn is_idle(&self) -> bool {
        self.running_builds == 0 && self.assigned_build_job_count == 0 && !self.will_release_ram()
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DerivationRef {
    pub build_id: String,
    pub drv_path: String,
    pub pname: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EvalContext<'a> {
    pub fetch_flake: bool,
    pub estimate: &'a BuildEstimate,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ChainRank {
    pub priority: f64,
    pub is_chain_step: bool,
}

impl ChainRank {
    pub fn of(
        critical_path_seconds: f64,
        longest_remaining_chain: f64,
        longest_chain_seen: f64,
    ) -> ChainRank {
        let share = if critical_path_seconds <= 0.0 {
            0.0
        } else {
            critical_path_seconds / longest_remaining_chain.max(critical_path_seconds)
        };
        let depth_weight = (longest_chain_seen / CHAIN_FULL_POINTS_SECONDS).min(1.0);
        ChainRank {
            priority: share * depth_weight,
            is_chain_step: share >= CHAIN_STEP_SHARE
                && longest_chain_seen >= CHAIN_FULL_POINTS_SECONDS,
        }
    }
}

#[derive(Default)]
pub struct ScoredBuild<'a> {
    pub architecture: &'a str,
    pub prefer_local_build: bool,
    pub is_fixed_output: bool,
    pub pname: Option<&'a str>,
    pub build_kind: BuildSpecKind,
    pub closure_size: Option<i64>,
    pub chain: ChainRank,
    pub estimate: &'a BuildEstimate,
}

pub fn is_derivation_build(kind: BuildSpecKind, outputs_present: bool) -> bool {
    kind == BuildSpecKind::Build && !outputs_present
}

impl<'a> ScoredBuild<'a> {
    pub fn chain_priority(&self) -> f64 {
        self.chain.priority
    }

    pub fn is_chain_step(&self) -> bool {
        self.chain.is_chain_step
    }

    pub fn is_fetch(&self) -> bool {
        self.is_fixed_output || self.architecture == gradient_types::BUILTIN_ARCH
    }
}

pub enum JobKindContext<'a> {
    Eval(EvalContext<'a>),
    Build(ScoredBuild<'a>),
}

pub struct ScoredJob<'a> {
    pub job_id: &'a str,
    pub project_id: gradient_types::ids::ProjectId,
    kind: JobKindContext<'a>,
}

impl<'a> ScoredJob<'a> {
    pub fn new_eval(
        job_id: &'a str,
        project_id: gradient_types::ids::ProjectId,
        fetch_flake: bool,
        estimate: &'a BuildEstimate,
    ) -> Self {
        Self {
            job_id,
            project_id,
            kind: JobKindContext::Eval(EvalContext {
                fetch_flake,
                estimate,
            }),
        }
    }

    pub fn new_build(
        job_id: &'a str,
        project_id: gradient_types::ids::ProjectId,
        build: ScoredBuild<'a>,
    ) -> Self {
        Self {
            job_id,
            project_id,
            kind: JobKindContext::Build(build),
        }
    }

    pub fn kind(&self) -> &JobKindContext<'a> {
        &self.kind
    }

    pub fn build(&self) -> Option<&ScoredBuild<'a>> {
        match &self.kind {
            JobKindContext::Build(b) => Some(b),
            _ => None,
        }
    }

    pub fn estimate(&self) -> &'a BuildEstimate {
        match &self.kind {
            JobKindContext::Eval(e) => e.estimate,
            JobKindContext::Build(b) => b.estimate,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windowed_or_falls_back_only_when_absent() {
        assert_eq!(
            Windowed {
                w1h: Some(5.0),
                ..Default::default()
            }
            .w1h_or(9.0),
            5.0
        );
        assert_eq!(
            Windowed {
                w1h: Some(0.0),
                ..Default::default()
            }
            .w1h_or(9.0),
            0.0
        );
        assert_eq!(Windowed::default().w1h_or(9.0), 9.0);
        assert_eq!(
            Windowed {
                w24h: Some(7.0),
                ..Default::default()
            }
            .w24h_or(9.0),
            7.0
        );
        assert_eq!(
            Windowed {
                w24h: Some(0.0),
                ..Default::default()
            }
            .w24h_or(9.0),
            0.0
        );
        assert_eq!(Windowed::default().w24h_or(9.0), 9.0);
    }

    #[test]
    fn a_late_step_of_a_long_chain_keeps_full_priority() {
        assert_eq!(
            ChainRank::of(20.0, 20.0, 3000.0),
            ChainRank {
                priority: 1.0,
                is_chain_step: true
            }
        );
    }

    #[test]
    fn the_last_step_after_its_chain_emptied_keeps_full_priority() {
        assert_eq!(
            ChainRank::of(3.0, 0.0, 645.0),
            ChainRank {
                priority: 1.0,
                is_chain_step: true
            }
        );
    }

    #[test]
    fn a_leaf_of_a_flat_evaluation_gets_only_its_depth_weight() {
        let rank = ChainRank::of(3.0, 3.0, 3.0);
        assert!((rank.priority - 0.025).abs() < 1e-9);
        assert!(!rank.is_chain_step);
    }

    #[test]
    fn a_leaf_beside_a_long_chain_gets_its_share() {
        let rank = ChainRank::of(30.0, 1200.0, 1200.0);
        assert!((rank.priority - 0.025).abs() < 1e-9);
        assert!(!rank.is_chain_step);
    }

    #[test]
    fn a_chain_step_needs_ninety_percent_share_and_a_two_minute_chain() {
        assert!(ChainRank::of(900.0, 1000.0, 1000.0).is_chain_step);
        assert!(!ChainRank::of(899.0, 1000.0, 1000.0).is_chain_step);
        assert!(ChainRank::of(120.0, 120.0, 120.0).is_chain_step);
        assert!(!ChainRank::of(119.0, 119.0, 119.0).is_chain_step);
    }

    #[test]
    fn an_evaluation_without_a_known_chain_has_no_priority() {
        assert_eq!(ChainRank::of(10.0, 0.0, 0.0), ChainRank::default());
    }

    fn measured_curve(
        points: &[(u32, f64, u64)],
        slope: f64,
        prior: Option<&RelativeBuildTimeCurve>,
    ) -> RelativeBuildTimeCurve {
        let measured = points
            .iter()
            .map(|&(count, r, metric_row_count)| {
                let effect = BuildTimeEffect {
                    parallel_count_log_effect: r.ln(),
                    metric_row_count,
                };
                (count, effect)
            })
            .collect();
        RelativeBuildTimeCurve::new(&measured, slope, prior).expect("a measured curve")
    }

    fn curve(points: &[(u32, f64)], slope: f64) -> RelativeBuildTimeCurve {
        let points: Vec<_> = points
            .iter()
            .map(|&(count, r)| (count, r, 1_000_000_000_000))
            .collect();
        measured_curve(&points, slope, None)
    }

    #[test]
    fn ten_rows_shrink_noisy_build_time_to_prior() {
        let noisy = measured_curve(&[(0, 1.0, 1_000_000), (4, 2.0, 10)], 0.05, None);
        let prior = 1.2;
        let raw_deviation = 2.0 - prior;

        assert!((noisy.relative_build_time(4) - prior).abs() < 0.1 * raw_deviation);
    }

    #[test]
    fn parallel_build_time_stays_within_5_percent() {
        let measured = measured_curve(&[(0, 1.0, 1_000_000), (4, 2.0, 2000)], 0.05, None);

        assert!((measured.relative_build_time(4) - 2.0).abs() < 0.05 * 2.0);
    }

    #[test]
    fn worker_curve_uses_fleet_prior() {
        let fleet = curve(&[(0, 1.0), (4, 1.8)], 0.05);
        let worker = measured_curve(&[(0, 1.0, 10), (4, 1.1, 10)], 0.05, Some(&fleet));

        for count in [0, 2, 4] {
            let gap = (worker.relative_build_time(count) - fleet.relative_build_time(count)).abs();
            assert!(gap < 0.1 * (1.8 - 1.1), "r({count}) is {gap} off the fleet");
        }
    }

    fn assert_relative_build_times(curve: &RelativeBuildTimeCurve, expected: &[(u32, f64)]) {
        for &(other_builds, r) in expected {
            let actual = curve.relative_build_time(other_builds);
            assert!(
                (actual - r).abs() < 1e-9,
                "r({other_builds}) = {actual}, not {r}"
            );
        }
    }

    #[test]
    fn the_curve_interpolates_between_measured_counts_and_follows_the_slope_above() {
        assert_relative_build_times(
            &curve(&[(0, 1.0), (4, 1.4)], 0.05),
            &[(0, 1.0), (2, 1.2), (4, 1.4), (6, 1.5)],
        );
    }

    #[test]
    fn the_curve_is_anchored_by_the_slope_at_its_lowest_count() {
        assert_relative_build_times(
            &curve(&[(3, 1.0), (5, 1.2)], 0.05),
            &[(3, 1.15), (5, 1.38), (1, 1.05)],
        );
    }

    #[test]
    fn the_curve_never_falls() {
        assert_relative_build_times(&curve(&[(0, 1.0), (2, 1.3), (4, 1.1)], 0.0), &[(4, 1.3)]);
    }

    #[test]
    fn an_empty_fit_gives_no_curve() {
        assert_eq!(
            RelativeBuildTimeCurve::new(&std::collections::BTreeMap::new(), 0.05, None),
            None
        );
    }
}
