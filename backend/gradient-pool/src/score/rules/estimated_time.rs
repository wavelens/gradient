/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use serde::{Deserialize, Serialize};

use crate::estimate::{BuildEstimate, CoreChoice};
use crate::score::context::{
    InstanceContext, StorageTransferCost, SubstituteCost, WorkerMetricsView,
};
use crate::score::rule::{CandidateEstimate, JobContext, ScoreRule, WorkerContext};
use crate::score::weights;

const BYTES_PER_MB: f64 = 1_000_000.0;
const BITS_PER_BYTE: f64 = 8.0;
const BITS_PER_MEGABIT: f64 = 1_000_000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fallback {
    BuildHistory,
    CoreScore,
    DownloadSpeed,
    UploadSpeed,
    StorageReadSpeed,
    StorageWriteSpeed,
    CompressionRatio,
    PerPathSecs,
    OutputNarSize,
    SubstituteCost,
    DownloadCost,
    UploadCost,
    UploadHistory,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TimeEstimate {
    pub download_secs: f64,
    pub path_secs: f64,
    pub build_secs: f64,
    pub upload_secs: f64,
    pub eval_secs: f64,
    pub nar_bytes: f64,
    pub paths: f64,
    pub output_nar_bytes: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cores: Option<u32>,
    pub fallbacks: Vec<Fallback>,
}

impl TimeEstimate {
    pub fn total(&self) -> f64 {
        self.download_secs + self.path_secs + self.build_secs + self.upload_secs + self.eval_secs
    }
}

pub fn contention_factor(other_builds: u32, slowdown_per_extra_build: f64) -> f64 {
    1.0 + slowdown_per_extra_build * f64::from(other_builds)
}

struct StorageDirection {
    cost_fallback: Fallback,
    storage_speed_fallback: Fallback,
    worker_speed_fallback: Fallback,
    fallback_storage_mbps: f64,
}

const UPLOADS: StorageDirection = StorageDirection {
    cost_fallback: Fallback::UploadCost,
    storage_speed_fallback: Fallback::StorageWriteSpeed,
    worker_speed_fallback: Fallback::UploadSpeed,
    fallback_storage_mbps: weights::STORAGE_WRITE_FALLBACK_MBPS,
};

const DOWNLOADS: StorageDirection = StorageDirection {
    cost_fallback: Fallback::DownloadCost,
    storage_speed_fallback: Fallback::StorageReadSpeed,
    worker_speed_fallback: Fallback::DownloadSpeed,
    fallback_storage_mbps: weights::STORAGE_READ_FALLBACK_MBPS,
};

struct StoredTransfer {
    stored_mb: f64,
    transfers_sharing_storage: f64,
    cost: StorageTransferCost,
    worker_nar_mbps: Option<f32>,
    fleet_nar_mbps: Option<f64>,
    stored_per_nar_byte: f64,
}

fn stored_transfer_secs(
    transfer: StoredTransfer,
    direction: &StorageDirection,
    fallbacks: &mut Vec<Fallback>,
) -> f64 {
    let StorageTransferCost {
        fixed_secs,
        alone_secs_per_mb,
        shared_storage_mbps,
        most_transfers_at_once,
    } = transfer.cost;
    let smallest_sampled_mb =
        weights::SMALL_TRANSFER_BYTES as f64 * transfer.stored_per_nar_byte / BYTES_PER_MB;
    let slowest_sample_sharing_explains =
        shared_storage_mbps
            .zip(most_transfers_at_once)
            .map(|(shared, most)| {
                fixed_secs.unwrap_or(0.0) / smallest_sampled_mb + most * secs_per_mb(shared)
            });
    let link_bound_secs_per_mb = transfer
        .worker_nar_mbps
        .map(|nar_mbps| f64::from(nar_mbps) * transfer.stored_per_nar_byte)
        .filter(|mbps| *mbps > 0.0)
        .map(secs_per_mb)
        .zip(slowest_sample_sharing_explains)
        .filter(|(worker, slowest)| worker > slowest)
        .map(|(worker, _)| worker);
    if fixed_secs.is_none() || alone_secs_per_mb.is_none() {
        fallbacks.push(direction.cost_fallback);
    }
    let shared_secs_per_mb = known(
        shared_storage_mbps.filter(|mbps| *mbps > 0.0),
        direction.storage_speed_fallback,
        fallbacks,
    )
    .map(secs_per_mb);
    let alone_secs_per_mb = alone_secs_per_mb.or(shared_secs_per_mb).unwrap_or_else(|| {
        speed(
            transfer.worker_nar_mbps,
            transfer.fleet_nar_mbps,
            direction.worker_speed_fallback,
            fallbacks,
        )
        .filter(|mbps| *mbps > 0.0)
        .map_or_else(
            || secs_per_mb(direction.fallback_storage_mbps),
            |nar_mbps| secs_per_mb(nar_mbps * transfer.stored_per_nar_byte),
        )
    });
    let model_secs_per_mb = alone_secs_per_mb
        .max(transfer.transfers_sharing_storage * shared_secs_per_mb.unwrap_or(alone_secs_per_mb));
    fixed_secs.unwrap_or(0.0)
        + transfer.stored_mb * model_secs_per_mb.max(link_bound_secs_per_mb.unwrap_or(0.0))
}

fn known<T>(value: Option<T>, fallback: Fallback, fallbacks: &mut Vec<Fallback>) -> Option<T> {
    if value.is_none() {
        fallbacks.push(fallback);
    }
    value
}

fn stored_per_nar_byte(instance: &InstanceContext, fallbacks: &mut Vec<Fallback>) -> f64 {
    known(
        instance.compression_ratio.filter(|r| *r > 0.0),
        Fallback::CompressionRatio,
        fallbacks,
    )
    .unwrap_or(weights::STORED_PER_NAR_BYTE_FALLBACK)
}

fn speed(
    own: Option<f32>,
    fleet_mean: Option<f64>,
    fallback: Fallback,
    fallbacks: &mut Vec<Fallback>,
) -> Option<f64> {
    known(own.map(f64::from), fallback, fallbacks).or(fleet_mean)
}

fn output_nar_bytes(estimate: &BuildEstimate, fallbacks: &mut Vec<Fallback>) -> f64 {
    known(
        estimate.output_nar_bytes,
        Fallback::OutputNarSize,
        fallbacks,
    )
    .unwrap_or(0) as f64
}

fn download_secs(
    nar_bytes: f64,
    worker: Option<&WorkerMetricsView>,
    instance: &InstanceContext,
    fallbacks: &mut Vec<Fallback>,
) -> f64 {
    if nar_bytes <= 0.0 {
        return 0.0;
    }
    let stored_per_nar_byte = stored_per_nar_byte(instance, fallbacks);
    stored_transfer_secs(
        StoredTransfer {
            stored_mb: nar_bytes * stored_per_nar_byte / BYTES_PER_MB,
            transfers_sharing_storage: f64::from(instance.large_downloads_in_flight) + 1.0,
            cost: instance.download_cost,
            worker_nar_mbps: worker.and_then(|m| m.download_speed_mbps),
            fleet_nar_mbps: instance.download_speed_mean_mbps,
            stored_per_nar_byte,
        },
        &DOWNLOADS,
        fallbacks,
    )
}

fn path_secs(paths: f64, instance: &InstanceContext, fallbacks: &mut Vec<Fallback>) -> f64 {
    paths
        * known(instance.per_path_secs, Fallback::PerPathSecs, fallbacks)
            .unwrap_or(weights::PER_PATH_FALLBACK_SECS)
}

fn secs_per_mb(mbps: f64) -> f64 {
    BITS_PER_BYTE * BYTES_PER_MB / BITS_PER_MEGABIT / mbps
}

fn upload_secs(
    estimate: &BuildEstimate,
    output_nar_bytes: f64,
    uploads_sharing_storage: f64,
    worker: Option<&WorkerMetricsView>,
    instance: &InstanceContext,
    fallbacks: &mut Vec<Fallback>,
) -> f64 {
    let stored_per_nar_byte = stored_per_nar_byte(instance, fallbacks);
    let size_secs = stored_transfer_secs(
        StoredTransfer {
            stored_mb: output_nar_bytes * stored_per_nar_byte / BYTES_PER_MB,
            transfers_sharing_storage: uploads_sharing_storage,
            cost: instance.upload_cost,
            worker_nar_mbps: worker.and_then(|m| m.upload_speed_mbps),
            fleet_nar_mbps: instance.upload_speed_mean_mbps,
            stored_per_nar_byte,
        },
        &UPLOADS,
        fallbacks,
    );
    if estimate.output_nar_bytes_known {
        return size_secs;
    }
    known(
        estimate.own_upload_secs(),
        Fallback::UploadHistory,
        fallbacks,
    )
    .map_or(size_secs, |own_secs| own_secs.max(size_secs))
}

fn uploads_sharing_storage_with_this_one(instance: &InstanceContext) -> f64 {
    instance
        .uploads_sharing_storage
        .unwrap_or_else(|| f64::from(instance.large_uploads_in_flight) + 1.0)
}

fn core_ratio(built_on: Option<f64>, runs_on: Option<f64>) -> f64 {
    match (built_on, runs_on) {
        (Some(built), Some(runs)) if built > 0.0 && runs > 0.0 => {
            (built / runs).clamp(weights::CORE_SCORE_RATIO_MIN, weights::CORE_SCORE_RATIO_MAX)
        }
        _ => 1.0,
    }
}

fn run_secs(
    estimate: &BuildEstimate,
    cores: u32,
    worker: Option<&WorkerMetricsView>,
    worker_id: Option<&str>,
    instance: &InstanceContext,
    fallback_ms: Option<f64>,
    fallbacks: &mut Vec<Fallback>,
) -> f64 {
    let fleet = instance.cpu_core_score_mean;
    let (reference_ms, built_on) = match estimate.build_ms(cores) {
        Some(ms) => {
            if estimate.own_samples == 0 {
                fallbacks.push(Fallback::BuildHistory);
            }
            (ms, Some(weights::REFERENCE_CORE_SCORE))
        }
        None => {
            fallbacks.push(Fallback::BuildHistory);
            match fallback_ms {
                Some(ms) => {
                    fallbacks.push(Fallback::CoreScore);
                    (ms, fleet)
                }
                None => return 0.0,
            }
        }
    };
    let runs_on = known(
        worker.map(|m| m.cpu_core_score).filter(|score| *score > 0),
        Fallback::CoreScore,
        fallbacks,
    )
    .map(f64::from)
    .or(fleet);
    let running = worker.map_or(0, |m| m.running_builds);

    reference_ms / 1000.0
        * core_ratio(built_on, runs_on)
        * contention_factor(running, instance.slowdown_per_extra_build(worker_id))
}

fn eval_estimate(
    estimate: &BuildEstimate,
    worker: Option<&WorkerMetricsView>,
    worker_id: Option<&str>,
    instance: &InstanceContext,
    fallbacks: &mut Vec<Fallback>,
) -> TimeEstimate {
    TimeEstimate {
        eval_secs: run_secs(
            estimate,
            weights::REFERENCE_CORES,
            worker,
            worker_id,
            instance,
            None,
            fallbacks,
        ),
        ..Default::default()
    }
}

fn upload_estimate(
    estimate: &BuildEstimate,
    worker: Option<&WorkerMetricsView>,
    instance: &InstanceContext,
    fallbacks: &mut Vec<Fallback>,
) -> TimeEstimate {
    let output_nar_bytes = output_nar_bytes(estimate, fallbacks);
    TimeEstimate {
        upload_secs: upload_secs(
            estimate,
            output_nar_bytes,
            f64::from(instance.large_uploads_in_flight) + 1.0,
            worker,
            instance,
            fallbacks,
        ),
        output_nar_bytes,
        ..Default::default()
    }
}

fn substitute_secs(
    outputs: u32,
    output_nar_bytes: f64,
    worker: Option<&WorkerMetricsView>,
    instance: &InstanceContext,
    fallbacks: &mut Vec<Fallback>,
) -> f64 {
    match known(
        instance.substitute_cost,
        Fallback::SubstituteCost,
        fallbacks,
    ) {
        Some(SubstituteCost {
            per_path_secs,
            secs_per_mb,
        }) => f64::from(outputs) * per_path_secs + output_nar_bytes / BYTES_PER_MB * secs_per_mb,
        None => {
            let nar_mbps = speed(
                worker.and_then(|m| m.download_speed_mbps),
                instance.download_speed_mean_mbps,
                Fallback::DownloadSpeed,
                fallbacks,
            )
            .filter(|mbps| *mbps > 0.0)
            .unwrap_or(weights::STORAGE_READ_FALLBACK_MBPS);
            output_nar_bytes / BYTES_PER_MB * secs_per_mb(nar_mbps)
        }
    }
}

fn substitute_estimate(
    estimate: &BuildEstimate,
    outputs: u32,
    worker: Option<&WorkerMetricsView>,
    instance: &InstanceContext,
    fallbacks: &mut Vec<Fallback>,
) -> TimeEstimate {
    let output_nar_bytes = output_nar_bytes(estimate, fallbacks);
    TimeEstimate {
        download_secs: substitute_secs(outputs, output_nar_bytes, worker, instance, fallbacks),
        upload_secs: upload_secs(
            estimate,
            output_nar_bytes,
            uploads_sharing_storage_with_this_one(instance),
            worker,
            instance,
            fallbacks,
        ),
        nar_bytes: output_nar_bytes,
        output_nar_bytes,
        ..Default::default()
    }
}

fn build_estimate(
    job: &JobContext<'_>,
    worker: Option<&WorkerMetricsView>,
    worker_id: Option<&str>,
    instance: &InstanceContext,
    core_choice: Option<&CoreChoice>,
    fallbacks: &mut Vec<Fallback>,
) -> TimeEstimate {
    let estimate = job.build_estimate();
    let cores = core_choice.map_or(weights::REFERENCE_CORES, |c| c.cores);
    let nar_bytes = job.missing_nar_size as f64;
    let paths = f64::from(job.missing_count);
    let median = instance.build_time_median_ms;
    let build_secs = run_secs(
        estimate,
        cores,
        worker,
        worker_id,
        instance,
        median.w1h.or(median.w24h),
        fallbacks,
    );
    let output_nar_bytes = output_nar_bytes(estimate, fallbacks);
    TimeEstimate {
        download_secs: download_secs(nar_bytes, worker, instance, fallbacks),
        path_secs: path_secs(paths, instance, fallbacks),
        build_secs,
        upload_secs: upload_secs(
            estimate,
            output_nar_bytes,
            uploads_sharing_storage_with_this_one(instance),
            worker,
            instance,
            fallbacks,
        ),
        nar_bytes,
        paths,
        output_nar_bytes,
        cores: Some(cores),
        ..Default::default()
    }
}

pub fn estimate(
    job: &JobContext<'_>,
    worker: &WorkerContext<'_>,
    instance: &InstanceContext,
    core_choice: Option<&CoreChoice>,
) -> TimeEstimate {
    let metrics = worker.metrics.as_ref();
    let mut fallbacks = Vec::new();
    let mut estimate = if job.job.build().is_none() {
        eval_estimate(
            job.job.estimate(),
            metrics,
            worker.worker_id,
            instance,
            &mut fallbacks,
        )
    } else if job.outputs_present {
        upload_estimate(job.job.estimate(), metrics, instance, &mut fallbacks)
    } else if let Some(outputs) = job.substitute_outputs {
        substitute_estimate(
            job.job.estimate(),
            outputs,
            metrics,
            instance,
            &mut fallbacks,
        )
    } else {
        build_estimate(
            job,
            metrics,
            worker.worker_id,
            instance,
            core_choice,
            &mut fallbacks,
        )
    };
    fallbacks.sort_unstable();
    fallbacks.dedup();
    estimate.fallbacks = fallbacks;
    estimate
}

#[derive(Debug)]
pub struct EstimatedTimeRule {
    pub points_per_sec: f64,
    pub cap_secs: f64,
}

impl Default for EstimatedTimeRule {
    fn default() -> Self {
        Self {
            points_per_sec: weights::ESTIMATED_TIME_POINTS_PER_SEC,
            cap_secs: weights::ESTIMATED_TIME_CAP_SECS,
        }
    }
}

impl ScoreRule for EstimatedTimeRule {
    fn name(&self) -> &'static str {
        "EstimatedTimeRule"
    }

    fn score(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> f64 {
        self.score_with_estimate(
            job,
            worker,
            instance,
            &CandidateEstimate::new(job, worker, instance),
        )
    }

    fn score_with_estimate(
        &self,
        _job: &JobContext<'_>,
        _worker: &WorkerContext<'_>,
        _instance: &InstanceContext,
        estimate: &CandidateEstimate,
    ) -> f64 {
        self.points_per_sec * (self.cap_secs - estimate.time.total().min(self.cap_secs))
    }

    fn description(&self) -> &'static str {
        "Ranks builds by the seconds they are expected to take on this worker: downloading the missing inputs, building, and uploading the outputs. Each second costs one point, up to a cap."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::{NO_ESTIMATE, OwnUploadTime};
    use crate::score::context::{ScoredBuild, ScoredJob, Windowed};
    use gradient_types::ids::ProjectId;

    fn estimate(
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> TimeEstimate {
        CandidateEstimate::new(job, worker, instance).time
    }

    const GIGABYTE_BYTES: u64 = 1_000_000_000;
    const GIGABYTE: f64 = GIGABYTE_BYTES as f64;

    #[test]
    fn downloads_running_at_the_same_time_share_the_storage_read_rate() {
        let job = build_job(BuildEstimate::default());
        let inst = InstanceContext {
            compression_ratio: Some(0.5),
            download_cost: StorageTransferCost {
                shared_storage_mbps: Some(80.0),
                ..learned_transfer_cost()
            },
            ..Default::default()
        };
        let download = |missing_nar_size, large_downloads_in_flight| {
            estimate(
                &ctx(&job, missing_nar_size, false),
                &WorkerContext::default(),
                &InstanceContext {
                    large_downloads_in_flight,
                    ..inst.clone()
                },
            )
            .download_secs
        };

        assert!((download(GIGABYTE_BYTES, 0) - 50.2).abs() < 1e-9);
        assert!((download(GIGABYTE_BYTES, 7) - 400.2).abs() < 1e-9);
        assert_eq!(download(0, 7), 0.0);
    }

    #[test]
    fn prefetches_without_a_large_download_do_not_share_the_storage_read_rate() {
        let job = build_job(BuildEstimate::default());
        let inst = InstanceContext {
            compression_ratio: Some(1.0),
            download_cost: StorageTransferCost {
                shared_storage_mbps: Some(800.0),
                ..learned_transfer_cost()
            },
            ..Default::default()
        };
        let download = |downloads_in_flight, large_downloads_in_flight| {
            estimate(
                &ctx(&job, 2 * GIGABYTE_BYTES, false),
                &WorkerContext::default(),
                &InstanceContext {
                    downloads_in_flight,
                    large_downloads_in_flight,
                    ..inst.clone()
                },
            )
            .download_secs
        };

        assert!((download(0, 0) - 20.2).abs() < 1e-9);
        assert_eq!(download(12, 0), download(0, 0));
        assert!((download(12, 12) - 260.2).abs() < 1e-9);
    }

    fn built(ms: u64) -> BuildEstimate {
        BuildEstimate::fixed(None, Some(ms), 3)
    }

    fn on(cpu_core_score: u32, running_builds: u32) -> WorkerMetricsView {
        WorkerMetricsView {
            cpu_core_score,
            running_builds,
            ..Default::default()
        }
    }

    fn secs(estimate: &BuildEstimate, worker: &WorkerMetricsView, inst: &InstanceContext) -> f64 {
        let median = inst.build_time_median_ms;
        run_secs(
            estimate,
            weights::REFERENCE_CORES,
            Some(worker),
            None,
            inst,
            median.w1h.or(median.w24h),
            &mut Vec::new(),
        )
    }

    #[test]
    fn a_build_takes_longer_on_a_slower_core_and_beside_running_builds() {
        let estimate = built(100_000);
        let inst = InstanceContext::default();

        assert!((secs(&estimate, &on(4_000, 0), &inst) - 100.0).abs() < 1e-9);
        assert!((secs(&estimate, &on(2_000, 0), &inst) - 200.0).abs() < 1e-9);
        assert!((secs(&estimate, &on(2_000, 5), &inst) - 240.0).abs() < 1e-9);
    }

    #[test]
    fn contention_factor_uses_the_given_slowdown() {
        assert!((contention_factor(10, 0.08) - 1.8).abs() < 1e-9);
    }

    #[test]
    fn a_learned_slowdown_of_the_candidate_worker_lengthens_its_run_time() {
        let inst = InstanceContext {
            contention_per_worker: std::collections::HashMap::from([("w1".into(), 0.1)]),
            fallback_slowdown_per_extra_build: Some(0.08),
            ..Default::default()
        };
        let job = build_job(built(100_000));
        let on_worker = |worker_id| WorkerContext {
            worker_id,
            ..worker(on(4_000, 10))
        };
        let build_secs =
            |worker_id| estimate(&ctx(&job, 0, false), &on_worker(worker_id), &inst).build_secs;

        assert!((build_secs(Some("w1")) - 200.0).abs() < 1e-9);
        assert!((build_secs(Some("w2")) - 180.0).abs() < 1e-9);
        assert!((build_secs(None) - 180.0).abs() < 1e-9);
    }

    #[test]
    fn the_core_score_ratio_is_bounded() {
        let estimate = built(100_000);
        let inst = InstanceContext::default();

        assert!((secs(&estimate, &on(1, 0), &inst) - 200.0).abs() < 1e-9);
        assert!((secs(&estimate, &on(1_000_000, 0), &inst) - 50.0).abs() < 1e-9);
    }

    #[test]
    fn an_unknown_core_score_is_the_fleet_mean() {
        let inst = InstanceContext {
            cpu_core_score_mean: Some(2_000.0),
            ..Default::default()
        };

        assert!((secs(&built(100_000), &on(0, 0), &inst) - 200.0).abs() < 1e-9);
    }

    #[test]
    fn without_history_the_instance_median_build_time_is_the_estimate() {
        let inst = InstanceContext {
            build_time_ms: Windowed {
                w24h: Some(900_000.0),
                ..Default::default()
            },
            build_time_median_ms: Windowed {
                w24h: Some(60_000.0),
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(secs(&NO_ESTIMATE, &on(2_000, 0), &inst), 60.0);
        assert_eq!(
            run_secs(
                &NO_ESTIMATE,
                weights::REFERENCE_CORES,
                None,
                None,
                &InstanceContext::default(),
                None,
                &mut Vec::new()
            ),
            0.0
        );
    }

    fn build_job(estimate: BuildEstimate) -> ScoredJob<'static> {
        ScoredJob::new_build(
            "j",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                estimate: Box::leak(Box::new(estimate)),
                ..Default::default()
            },
        )
    }

    fn ctx<'a>(
        job: &'a ScoredJob<'a>,
        missing_nar_size: u64,
        outputs_present: bool,
    ) -> JobContext<'a> {
        JobContext {
            job,
            missing_count: 0,
            missing_nar_size,
            outputs_present,
            ..Default::default()
        }
    }

    fn worker(metrics: WorkerMetricsView) -> WorkerContext<'static> {
        WorkerContext {
            metrics: Some(metrics),
            ..Default::default()
        }
    }

    #[test]
    fn every_missing_path_costs_the_learned_overhead() {
        let job = build_job(BuildEstimate::default());
        let inst = InstanceContext {
            per_path_secs: Some(0.5),
            ..Default::default()
        };
        let c = JobContext {
            missing_count: 6,
            ..ctx(&job, 0, false)
        };

        assert_eq!(
            estimate(&c, &WorkerContext::default(), &inst).path_secs,
            3.0
        );
    }

    #[test]
    fn the_score_is_the_capped_time_left_unspent() {
        let rule = EstimatedTimeRule::default();
        let inst = InstanceContext::default();
        let short = build_job(built(100_000));
        let endless = build_job(built(100_000_000));
        let w = worker(on(4_000, 0));

        assert_eq!(
            rule.score(&ctx(&short, 0, false), &w, &inst),
            rule.points_per_sec * (rule.cap_secs - 100.0)
        );
        assert_eq!(rule.score(&ctx(&endless, 0, false), &w, &inst), 0.0);
        assert_eq!(
            rule.score(&ctx(&endless, 0, true), &w, &inst),
            rule.points_per_sec * rule.cap_secs,
            "a worker holding the outputs builds nothing"
        );
    }

    #[test]
    fn a_build_too_large_at_full_cores_is_scored_at_the_cores_it_gets() {
        let mut heavy = BuildEstimate::fixed(Some(2_000), Some(600_000), 5);
        if let (Some(ram), Some(time)) = (heavy.ram.as_mut(), heavy.build_time.as_mut()) {
            ram.per_log_core = 1.0;
            time.per_log_core = -1.0;
        }
        let job = build_job(heavy);
        let w = worker(WorkerMetricsView {
            cpu_count: 64,
            cpu_core_score: 4_000,
            ram_total_mb: 6_000,
            ram_free_mb: Some(6_000),
            ..Default::default()
        });

        let e = estimate(&ctx(&job, 0, false), &w, &InstanceContext::default());

        assert_eq!(e.cores, Some(43));
        assert!((e.build_secs - 600.0 * 16.0 / 43.0).abs() < 1e-6, "{e:?}");
    }

    #[test]
    fn a_worker_holding_the_outputs_only_uploads_them() {
        let job = build_job(BuildEstimate {
            output_nar_bytes: Some(GIGABYTE_BYTES),
            ..built(100_000)
        });
        let w = worker(WorkerMetricsView {
            upload_speed_mbps: Some(400.0),
            ..Default::default()
        });
        let e = estimate(&ctx(&job, 0, true), &w, &InstanceContext::default());
        assert!((e.upload_secs - 20.0).abs() < 1e-9);
        assert_eq!(e.total(), e.upload_secs);
        assert_eq!(e.build_secs, 0.0);
        assert!(e.fallbacks.contains(&Fallback::UploadCost), "{e:?}");
    }

    fn learned_transfer_cost() -> StorageTransferCost {
        StorageTransferCost {
            fixed_secs: Some(0.2),
            alone_secs_per_mb: Some(0.01),
            shared_storage_mbps: Some(1_000_000.0),
            most_transfers_at_once: None,
        }
    }

    #[test]
    fn a_worker_link_counts_only_when_storage_sharing_cannot_explain_its_speed() {
        let job = build_job(BuildEstimate {
            output_nar_bytes: Some(GIGABYTE_BYTES),
            output_nar_bytes_known: true,
            ..built(100_000)
        });
        let inst = InstanceContext {
            compression_ratio: Some(0.5),
            upload_cost: StorageTransferCost {
                shared_storage_mbps: Some(800.0),
                most_transfers_at_once: Some(8.0),
                ..learned_transfer_cost()
            },
            ..Default::default()
        };
        let upload = |mbps: f32| {
            let w = worker(WorkerMetricsView {
                upload_speed_mbps: Some(mbps),
                ..Default::default()
            });
            estimate(&ctx(&job, 0, true), &w, &inst)
        };

        let fast = upload(100_000.0);
        let explained_by_sharing = upload(40.0);
        let link_bound = upload(20.0);
        assert!((fast.upload_secs - 5.2).abs() < 1e-9, "{fast:?}");
        assert!(fast.fallbacks.is_empty(), "{fast:?}");
        assert_eq!(explained_by_sharing.upload_secs, fast.upload_secs);
        assert!(
            (link_bound.upload_secs - 400.2).abs() < 1e-9,
            "{link_bound:?}"
        );
    }

    fn remote_and_lan_link_history() -> StorageTransferCost {
        StorageTransferCost {
            fixed_secs: Some(0.05),
            alone_secs_per_mb: Some(0.20495),
            shared_storage_mbps: Some(8.0 / 0.20495),
            most_transfers_at_once: Some(1.0),
        }
    }

    #[test]
    fn a_remote_worker_downloads_at_its_link_speed_beside_a_lan_worker() {
        let job = build_job(BuildEstimate::default());
        let inst = InstanceContext {
            compression_ratio: Some(1.0),
            download_cost: remote_and_lan_link_history(),
            ..Default::default()
        };
        let download = |mbps: f32| {
            let w = worker(WorkerMetricsView {
                download_speed_mbps: Some(mbps),
                ..Default::default()
            });
            estimate(&ctx(&job, GIGABYTE_BYTES, false), &w, &inst).download_secs
        };

        assert!((download(20.0) - 400.05).abs() < 1e-6);
        assert!((download(800.0) - 205.0).abs() < 1e-6);
    }

    #[test]
    fn a_remote_worker_uploads_at_its_link_speed_beside_a_lan_worker() {
        let job = build_job(BuildEstimate {
            output_nar_bytes: Some(GIGABYTE_BYTES),
            output_nar_bytes_known: true,
            ..built(100_000)
        });
        let inst = InstanceContext {
            compression_ratio: Some(1.0),
            upload_cost: remote_and_lan_link_history(),
            ..Default::default()
        };
        let upload = |mbps: f32| {
            let w = worker(WorkerMetricsView {
                upload_speed_mbps: Some(mbps),
                ..Default::default()
            });
            estimate(&ctx(&job, 0, true), &w, &inst).upload_secs
        };

        assert!((upload(20.0) - 400.05).abs() < 1e-6);
        assert!((upload(800.0) - 205.0).abs() < 1e-6);
    }

    #[test]
    fn an_unlearned_alone_cost_takes_the_shared_rate_then_the_worker_link_then_the_constant() {
        let job = build_job(BuildEstimate {
            output_nar_bytes: Some(GIGABYTE_BYTES),
            output_nar_bytes_known: true,
            ..built(100_000)
        });
        let inst = |storage_mbps| InstanceContext {
            compression_ratio: Some(0.5),
            upload_cost: StorageTransferCost {
                fixed_secs: Some(0.2),
                alone_secs_per_mb: None,
                shared_storage_mbps: storage_mbps,
                most_transfers_at_once: None,
            },
            ..Default::default()
        };
        let linked = worker(WorkerMetricsView {
            upload_speed_mbps: Some(80.0),
            ..Default::default()
        });

        let by_shared_rate = estimate(&ctx(&job, 0, true), &linked, &inst(Some(2_000.0)));
        let by_link = estimate(&ctx(&job, 0, true), &linked, &inst(None));
        let by_constant = estimate(&ctx(&job, 0, true), &WorkerContext::default(), &inst(None));
        assert!(
            (by_shared_rate.upload_secs - 2.2).abs() < 1e-9,
            "{by_shared_rate:?}"
        );
        assert_eq!(by_shared_rate.fallbacks, vec![Fallback::UploadCost]);
        assert!((by_link.upload_secs - 100.2).abs() < 1e-9, "{by_link:?}");
        assert_eq!(
            by_link.fallbacks,
            vec![Fallback::StorageWriteSpeed, Fallback::UploadCost]
        );
        let constant_secs = 500.0 * secs_per_mb(weights::STORAGE_WRITE_FALLBACK_MBPS) + 0.2;
        assert!(
            (by_constant.upload_secs - constant_secs).abs() < 1e-9,
            "{by_constant:?}"
        );
        assert!(by_constant.fallbacks.contains(&Fallback::StorageWriteSpeed));
    }

    #[test]
    fn uploads_running_at_the_same_time_share_the_storage_write_rate() {
        let estimate_for = |job: &ScoredJob<'_>, outputs_present: bool, inst: InstanceContext| {
            estimate(
                &ctx(job, 0, outputs_present),
                &WorkerContext::default(),
                &inst,
            )
            .upload_secs
        };
        let job = build_job(BuildEstimate {
            output_nar_bytes: Some(GIGABYTE_BYTES),
            output_nar_bytes_known: true,
            ..built(0)
        });
        let inst = InstanceContext {
            upload_cost: StorageTransferCost {
                shared_storage_mbps: Some(80.0),
                ..learned_transfer_cost()
            },
            ..Default::default()
        };
        let beside = |large_uploads_in_flight| InstanceContext {
            large_uploads_in_flight,
            ..inst.clone()
        };

        assert!((estimate_for(&job, true, beside(0)) - 100.2).abs() < 1e-9);
        assert!((estimate_for(&job, true, beside(7)) - 800.2).abs() < 1e-9);
        let typical = InstanceContext {
            uploads_sharing_storage: Some(3.0),
            ..beside(7)
        };
        assert!((estimate_for(&job, false, typical) - 300.2).abs() < 1e-9);
    }

    #[test]
    fn earlier_uploads_of_a_package_count_only_when_its_output_size_is_not_known() {
        let inst = InstanceContext {
            upload_cost: learned_transfer_cost(),
            ..Default::default()
        };
        let w = worker(WorkerMetricsView {
            upload_speed_mbps: Some(100_000.0),
            ..Default::default()
        });
        let package = |output_nar_bytes_known| {
            build_job(BuildEstimate {
                output_nar_bytes: Some(1_000_000),
                output_nar_bytes_known,
                own_upload_time: Some(OwnUploadTime {
                    mean_log_ms: 30_000f64.ln(),
                }),
                ..built(100_000)
            })
        };

        let learned_size = estimate(&ctx(&package(false), 0, true), &w, &inst);
        let known_size = estimate(&ctx(&package(true), 0, true), &w, &inst);
        assert!(
            (learned_size.upload_secs - 30.0).abs() < 1e-9,
            "{learned_size:?}"
        );
        assert!(
            (known_size.upload_secs - 0.21).abs() < 1e-9,
            "{known_size:?}"
        );
    }

    #[test]
    fn without_any_upload_measurement_the_conservative_storage_write_rate_applies() {
        let job = build_job(BuildEstimate {
            output_nar_bytes: Some(GIGABYTE_BYTES),
            output_nar_bytes_known: true,
            ..built(100_000)
        });

        let e = estimate(
            &ctx(&job, 0, true),
            &WorkerContext::default(),
            &InstanceContext::default(),
        );
        let expected =
            GIGABYTE * BITS_PER_BYTE / BITS_PER_MEGABIT / weights::STORAGE_WRITE_FALLBACK_MBPS;
        assert!((e.upload_secs - expected).abs() < 1e-9, "{e:?}");
        for fallback in [
            Fallback::UploadCost,
            Fallback::UploadSpeed,
            Fallback::StorageWriteSpeed,
        ] {
            assert!(e.fallbacks.contains(&fallback), "{e:?}");
        }
    }

    #[test]
    fn the_estimate_records_download_build_and_upload_apart() {
        let job = build_job(BuildEstimate {
            output_nar_bytes: Some(GIGABYTE_BYTES),
            ..built(30_000)
        });
        let inst = InstanceContext::default();
        let w = worker(WorkerMetricsView {
            download_speed_mbps: Some(800.0),
            upload_speed_mbps: Some(400.0),
            ..Default::default()
        });

        let e = estimate(&ctx(&job, GIGABYTE_BYTES, false), &w, &inst);
        assert!((e.download_secs - 10.0).abs() < 1e-9, "{e:?}");
        assert!((e.build_secs - 30.0).abs() < 1e-9, "{e:?}");
        assert!((e.upload_secs - 20.0).abs() < 1e-9, "{e:?}");
        assert!((e.total() - 60.0).abs() < 1e-9, "{e:?}");
        assert_eq!(e.nar_bytes, GIGABYTE);
        assert_eq!(e.output_nar_bytes, GIGABYTE);
    }

    fn substituting(output_nar_size: u64) -> ScoredJob<'static> {
        build_job(BuildEstimate {
            output_nar_bytes: Some(output_nar_size),
            ..built(766_000)
        })
    }

    fn substitute_ctx<'a>(job: &'a ScoredJob<'a>, outputs: u32) -> JobContext<'a> {
        JobContext {
            substitute_outputs: Some(outputs),
            ..ctx(job, 0, false)
        }
    }

    #[test]
    fn a_substitute_pays_the_learned_cost_per_path_and_megabyte_without_building() {
        let job = substituting(100_000_000);
        let inst = InstanceContext {
            substitute_cost: Some(SubstituteCost {
                per_path_secs: 5.0,
                secs_per_mb: 0.2,
            }),
            ..Default::default()
        };
        let w = worker(WorkerMetricsView {
            upload_speed_mbps: Some(400.0),
            ..Default::default()
        });

        let e = estimate(&substitute_ctx(&job, 2), &w, &inst);
        assert!((e.download_secs - 30.0).abs() < 1e-9, "{e:?}");
        assert!((e.upload_secs - 2.0).abs() < 1e-9, "{e:?}");
        assert_eq!(e.build_secs, 0.0);
        assert_eq!(e.nar_bytes, 100_000_000.0);
        assert!(!e.fallbacks.contains(&Fallback::SubstituteCost), "{e:?}");
    }

    #[test]
    fn an_unlearned_substitute_cost_falls_back_to_the_download_speed() {
        let job = substituting(GIGABYTE_BYTES);
        let inst = InstanceContext {
            large_downloads_in_flight: 7,
            download_cost: StorageTransferCost {
                alone_secs_per_mb: Some(1.0),
                ..learned_transfer_cost()
            },
            ..Default::default()
        };
        let w = worker(WorkerMetricsView {
            download_speed_mbps: Some(800.0),
            ..Default::default()
        });

        let e = estimate(&substitute_ctx(&job, 1), &w, &inst);
        assert!((e.download_secs - 10.0).abs() < 1e-9, "{e:?}");
        assert!(e.fallbacks.contains(&Fallback::SubstituteCost), "{e:?}");
    }

    #[test]
    fn the_estimate_names_each_input_it_had_to_guess() {
        let job = build_job(BuildEstimate::default());
        let c = ctx(&job, 0, false);
        let w = WorkerContext::default();
        let inst = InstanceContext {
            build_time_median_ms: Windowed {
                w24h: Some(60_000.0),
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(
            estimate(&c, &w, &inst).fallbacks,
            vec![
                Fallback::BuildHistory,
                Fallback::CoreScore,
                Fallback::UploadSpeed,
                Fallback::StorageWriteSpeed,
                Fallback::CompressionRatio,
                Fallback::PerPathSecs,
                Fallback::OutputNarSize,
                Fallback::UploadCost,
                Fallback::UploadHistory,
            ]
        );
    }

    #[test]
    fn a_fully_measured_build_guesses_nothing() {
        let job = build_job(BuildEstimate {
            output_nar_bytes: Some(1),
            own_upload_time: Some(OwnUploadTime {
                mean_log_ms: 500f64.ln(),
            }),
            ..built(30_000)
        });
        let c = JobContext {
            missing_count: 3,
            ..ctx(&job, 1, false)
        };
        let w = worker(WorkerMetricsView {
            cpu_core_score: 2_000,
            download_speed_mbps: Some(100.0),
            upload_speed_mbps: Some(100.0),
            ..Default::default()
        });
        let inst = InstanceContext {
            compression_ratio: Some(0.5),
            per_path_secs: Some(0.1),
            upload_cost: learned_transfer_cost(),
            download_cost: learned_transfer_cost(),
            ..Default::default()
        };

        assert_eq!(estimate(&c, &w, &inst).fallbacks, Vec::new());
    }

    #[test]
    fn an_evaluation_timed_by_the_fleet_mean_says_so() {
        let fleet_mean = BuildEstimate::fixed(None, Some(100_000), 0);
        let own_runs = built(100_000);
        let fleet = ScoredJob::new_eval("e", ProjectId::now_v7(), true, &fleet_mean);
        let own = ScoredJob::new_eval("e", ProjectId::now_v7(), true, &own_runs);
        let w = worker(on(4_000, 0));
        let inst = InstanceContext::default();

        assert!(
            estimate(&ctx(&fleet, 0, false), &w, &inst)
                .fallbacks
                .contains(&Fallback::BuildHistory)
        );
        assert!(
            !estimate(&ctx(&own, 0, false), &w, &inst)
                .fallbacks
                .contains(&Fallback::BuildHistory)
        );
    }

    #[test]
    fn a_large_download_goes_to_the_faster_downloading_worker() {
        let rule = EstimatedTimeRule::default();
        let job = build_job(BuildEstimate::default());
        let c = ctx(&job, 4 * GIGABYTE_BYTES, false);
        let downloading = |download_speed_mbps| {
            worker(WorkerMetricsView {
                download_speed_mbps: Some(download_speed_mbps),
                ..Default::default()
            })
        };
        let inst = InstanceContext::default();

        assert!(
            rule.score(&c, &downloading(1_000.0), &inst)
                > rule.score(&c, &downloading(100.0), &inst)
        );
    }

    #[test]
    fn an_evaluation_is_estimated_by_its_run_time_alone() {
        let rule = EstimatedTimeRule::default();
        let runs = built(100_000);
        let eval = ScoredJob::new_eval("e", ProjectId::now_v7(), true, &runs);
        let unknown = ScoredJob::new_eval("e", ProjectId::now_v7(), true, &NO_ESTIMATE);
        let inst = InstanceContext {
            per_path_secs: Some(1.0),
            build_time_median_ms: Windowed {
                w1h: Some(999_000.0),
                ..Default::default()
            },
            ..Default::default()
        };
        let w = worker(on(4_000, 0));

        assert_eq!(
            rule.score(&ctx(&eval, 10, false), &w, &inst),
            rule.points_per_sec * (rule.cap_secs - 100.0)
        );
        assert_eq!(
            rule.score(&ctx(&unknown, 0, false), &w, &inst),
            rule.points_per_sec * rule.cap_secs,
            "an evaluation never takes the build time of the instance"
        );
    }
}
