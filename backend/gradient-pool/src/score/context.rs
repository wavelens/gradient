/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use gradient_wire::types::{BuildSpecKind, ComputeStep, ResourceUsageSegment};

use gradient_types::memory_kill_retries::single_build_memory_mb;

use crate::estimate::BuildEstimate;
use crate::score::weights::{
    CHAIN_FULL_POINTS_SECONDS, CHAIN_STEP_SHARE, MEDIAN_DELAY_START_COUNT,
    MIN_COUNTED_START_DELAY_SECS, UPLOAD_TIME_MARGIN_SECS,
};
use crate::worker_caps::WorkerNeeds;

/// `None` is marking a window without samples. A measured zero is honored instead of being replaced
/// by a rule's fallback constant.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Windowed {
    pub w5m: Option<f64>,
    pub w1h: Option<f64>,
    pub w24h: Option<f64>,
}

pub fn slowdown_per_extra_build(
    contention_per_worker: &HashMap<String, f64>,
    worker_id: Option<&str>,
) -> f64 {
    worker_id
        .and_then(|id| contention_per_worker.get(id).copied())
        .unwrap_or(crate::score::weights::BUILD_CONTENTION_PER_BUILD)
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

    pub fn slowdown_per_extra_build(&self, worker_id: Option<&str>) -> f64 {
        slowdown_per_extra_build(&self.contention_per_worker, worker_id)
    }

    pub fn seconds_until_job_start(
        &self,
        worker_id: Option<&str>,
        durations: Option<FirstAssignmentDurations>,
    ) -> f64 {
        let samples = worker_id.and_then(|id| self.starts_after_idle_by_worker.get(id));
        let Some((durations, samples)) = durations.zip(samples) else {
            return 0.0;
        };
        let idle_secs = durations.idle_before_first.as_secs_f64();
        similar_idle_median_start_delay(samples, idle_secs)
            .filter(|delay_secs| *delay_secs >= MIN_COUNTED_START_DELAY_SECS)
            .map_or(0.0, |delay_secs| {
                (delay_secs - durations.first_assignment_age.as_secs_f64()).max(0.0)
            })
    }

    pub fn stored_per_nar_byte(&self) -> f64 {
        self.compression_ratio
            .filter(|ratio| *ratio > 0.0)
            .unwrap_or(crate::score::weights::STORED_PER_NAR_BYTE_FALLBACK)
    }

    pub fn download_storage_secs(&self, nar_bytes: u64) -> f64 {
        storage_secs(
            nar_bytes as f64 * self.stored_per_nar_byte(),
            self.storage_download_rate_mbps,
        )
    }

    pub fn upload_storage_secs<'a>(
        &self,
        uploads: impl IntoIterator<Item = &'a ExpectedUpload>,
    ) -> f64 {
        let compressed_bytes = uploads.into_iter().map(|u| u.compressed_bytes as f64).sum();
        storage_secs(compressed_bytes, self.storage_upload_rate_mbps)
    }

    pub fn compute_upload_end_times(&self, uploads_by_start: &mut [ExpectedUpload]) {
        let mut previous_end = 0.0_f64;
        for upload in uploads_by_start {
            previous_end =
                previous_end.max(upload.starts_in_secs) + self.upload_storage_secs([&*upload]);
            upload.stored_in_secs = previous_end;
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded and positive"
    )]
    pub fn expected_upload_bytes(&self, estimate: &BuildEstimate) -> Option<u64> {
        let compressed_per_output_byte = estimate
            .compressed_per_output_byte
            .unwrap_or_else(|| self.stored_per_nar_byte());
        let output_nar_bytes = estimate.output_nar_bytes? as f64;
        Some((output_nar_bytes * compressed_per_output_byte).round() as u64)
    }
}

fn storage_secs(stored_bytes: f64, rate_mbps: Option<f64>) -> f64 {
    const STORED_BYTES_PER_MEGABIT: f64 = 125_000.0;
    rate_mbps
        .filter(|mbps| *mbps > 0.0)
        .map_or(0.0, |mbps| stored_bytes / (mbps * STORED_BYTES_PER_MEGABIT))
}

impl Windowed {
    pub fn w1h_or(self, fallback: f64) -> f64 {
        self.w1h.unwrap_or(fallback)
    }

    pub fn w24h_or(self, fallback: f64) -> f64 {
        self.w24h.unwrap_or(fallback)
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
    pub stored_in_secs: f64,
    pub compressed_bytes: u64,
    pub is_chain_step: bool,
    pub prioritized: bool,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StorageBacklog {
    pub download_secs: f64,
    pub upload_secs: f64,
    pub expected_downloads: u32,
    pub prioritized_downloads: u32,
    #[serde(skip)]
    pub expected_uploads: Vec<ExpectedUpload>,
}

impl StorageBacklog {
    pub fn uploads_active_near(&self, starts_in_secs: f64) -> &[ExpectedUpload] {
        let uploads = &self.expected_uploads;
        let first = uploads.partition_point(|u| {
            u.starts_in_secs < starts_in_secs - UPLOAD_TIME_MARGIN_SECS
                && u.stored_in_secs <= starts_in_secs
        });
        let end = uploads
            .partition_point(|u| u.starts_in_secs <= starts_in_secs + UPLOAD_TIME_MARGIN_SECS);
        uploads.get(first..end).unwrap_or_default()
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
    pub upload_concurrency: Option<NonZeroUsize>,
    pub max_concurrent_nar_downloads: Option<NonZeroUsize>,
    pub storage_backlog: StorageBacklog,
    pub compression_ratio: Option<f64>,
    pub storage_download_rate_mbps: Option<f64>,
    pub storage_upload_rate_mbps: Option<f64>,
    pub input_download_costs_by_bytes: WorkerTransferCosts,
    pub output_upload_costs: WorkerTransferCosts,
    pub substitute_transfer_costs_by_bytes: WorkerTransferCosts,
    pub contention_per_worker: HashMap<String, f64>,
    #[serde(skip)]
    pub starts_after_idle_by_worker: Arc<HashMap<String, Vec<WorkerStartSample>>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorkerStartSample {
    pub idle_secs: f64,
    pub start_delay_secs: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FirstAssignmentDurations {
    pub idle_before_first: Duration,
    pub first_assignment_age: Duration,
}

fn similar_idle_median_start_delay(
    samples_by_idle_time: &[WorkerStartSample],
    idle_secs: f64,
) -> Option<f64> {
    if samples_by_idle_time.len() < MEDIAN_DELAY_START_COUNT {
        return None;
    }
    let idle_ratio =
        |sample: &WorkerStartSample| (sample.idle_secs.max(1.0) / idle_secs.max(1.0)).ln().abs();
    let mut first = samples_by_idle_time.partition_point(|sample| sample.idle_secs < idle_secs);
    let mut end = first;
    while end - first < MEDIAN_DELAY_START_COUNT {
        let before = first.checked_sub(1).map(|i| &samples_by_idle_time[i]);
        let after = samples_by_idle_time.get(end);
        let nearer_before = match (before, after) {
            (Some(before), Some(after)) => idle_ratio(before) <= idle_ratio(after),
            (before, _) => before.is_some(),
        };
        if nearer_before {
            first -= 1;
        } else {
            end += 1;
        }
    }
    let mut delays: [f64; MEDIAN_DELAY_START_COUNT] =
        std::array::from_fn(|i| samples_by_idle_time[first + i].start_delay_secs);
    delays.sort_unstable_by(f64::total_cmp);
    Some(delays[MEDIAN_DELAY_START_COUNT / 2])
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
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WorkerMetricsView {
    pub cpu_count: u32,
    pub build_cores: u32,
    pub cpu_core_score: u32,
    pub ram_total_mb: u64,
    pub ram_free_mb: Option<u64>,
    pub ram_without_jobs_mb: Option<u64>,
    pub ram_without_jobs_mb_with_only_builds: Option<u64>,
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
    pub waiting_build_resources_free_seconds: Option<f64>,
    pub waiting_build_reserved_millicores: u32,
    pub first_assignment_durations: Option<FirstAssignmentDurations>,
}

/// The RAM a job is expected to hold on its worker, reserved from the assignment to the release.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

    pub fn single_build_memory_mb(&self) -> Option<u64> {
        single_build_memory_mb(self.ram_without_jobs_mb, Some(self.ram_total_mb))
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

pub struct ScoredBuild<'a> {
    pub architecture: &'a str,
    pub prefer_local_build: bool,
    pub is_fixed_output: bool,
    pub pname: Option<&'a str>,
    pub build_kind: BuildSpecKind,
    pub steps: &'a [ComputeStep],
    pub closure_size: Option<i64>,
    pub chain: ChainRank,
    pub estimate: &'a BuildEstimate,
}

impl Default for ScoredBuild<'_> {
    fn default() -> Self {
        Self {
            architecture: "",
            prefer_local_build: false,
            is_fixed_output: false,
            pname: None,
            build_kind: BuildSpecKind::default(),
            steps: ComputeStep::BUILD_JOB,
            closure_size: None,
            chain: ChainRank::default(),
            estimate: Default::default(),
        }
    }
}

pub fn is_derivation_build(
    steps: &[ComputeStep],
    kind: BuildSpecKind,
    outputs_present: bool,
) -> bool {
    steps
        .iter()
        .any(|step| step.uses_compiler_cores(kind, outputs_present))
}

impl<'a> ScoredBuild<'a> {
    pub fn chain_priority(&self) -> f64 {
        self.chain.priority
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

    fn scoring_context_from_idle_start_pairs(samples: &[(f64, f64)]) -> InstanceContext {
        let samples = samples
            .iter()
            .map(|&(idle_secs, start_delay_secs)| WorkerStartSample {
                idle_secs,
                start_delay_secs,
            })
            .collect();
        InstanceContext {
            starts_after_idle_by_worker: Arc::new(HashMap::from([("w1".into(), samples)])),
            ..Default::default()
        }
    }

    fn some_first_assignment_durations(
        idle_secs: u64,
        age_secs: u64,
    ) -> Option<FirstAssignmentDurations> {
        Some(FirstAssignmentDurations {
            idle_before_first: Duration::from_secs(idle_secs),
            first_assignment_age: Duration::from_secs(age_secs),
        })
    }

    #[test]
    fn worker_starts_late_only_after_similar_idle_time() {
        let instance = scoring_context_from_idle_start_pairs(&[
            (31.0, 0.1),
            (40.0, 0.2),
            (54.0, 0.1),
            (201.0, 52.0),
            (900.0, 55.0),
            (3600.0, 50.0),
        ]);

        let start = |durations| instance.seconds_until_job_start(Some("w1"), durations);
        assert_eq!(start(some_first_assignment_durations(45, 0)), 0.0);
        assert_eq!(start(some_first_assignment_durations(1800, 0)), 52.0);
        assert_eq!(start(some_first_assignment_durations(1800, 20)), 32.0);
        assert_eq!(start(some_first_assignment_durations(1800, 60)), 0.0);
        assert_eq!(start(None), 0.0);
        assert_eq!(
            instance.seconds_until_job_start(Some("w2"), some_first_assignment_durations(1800, 0)),
            0.0
        );
    }

    #[test]
    fn start_delays_below_five_seconds_count_as_none() {
        for (delay_secs, counted_secs) in [(0.4, 0.0), (4.9, 0.0), (5.0, 5.0), (50.0, 50.0)] {
            let instance = scoring_context_from_idle_start_pairs(&[(600.0, delay_secs); 3]);
            assert_eq!(
                instance
                    .seconds_until_job_start(Some("w1"), some_first_assignment_durations(600, 0)),
                counted_secs
            );
        }
    }

    #[test]
    fn single_late_start_predicts_no_delay() {
        for samples in [
            &[(600.0, 0.1), (700.0, 58.0), (800.0, 0.2)][..],
            &[(700.0, 58.0)],
        ] {
            let instance = scoring_context_from_idle_start_pairs(samples);
            let delay = instance
                .seconds_until_job_start(Some("w1"), some_first_assignment_durations(700, 0));
            assert!(delay < 1.0, "{delay} s after {samples:?}");
        }
    }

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
}
