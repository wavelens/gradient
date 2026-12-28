/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use serde::{Deserialize, Serialize};

use crate::estimate::{BuildEstimate, CoreChoice, MILLISECONDS_PER_SECOND};
use crate::score::context::{
    InstanceContext, TransferTimings, WorkerMetricsView, WorkerTransferCosts,
};
use crate::score::rule::{CandidateEstimate, JobContext, ScoreRule, WorkerContext};
use crate::score::weights;

pub const BYTES_PER_MB: f64 = 1_000_000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fallback {
    BuildHistory,
    CoreScore,
    OutputNarSize,
    SubstituteCost,
    DownloadCost,
    UploadCost,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TimeEstimate {
    #[serde(default)]
    pub start_delay_secs: f64,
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

    pub fn known_total_secs(&self) -> Option<f64> {
        (self.build_secs > 0.0).then(|| self.start_delay_secs + self.total())
    }
}

pub fn contention_factor(other_builds: u32, slowdown_per_extra_build: f64) -> f64 {
    1.0 + slowdown_per_extra_build * f64::from(other_builds)
}

fn known<T>(value: Option<T>, fallback: Fallback, fallbacks: &mut Vec<Fallback>) -> Option<T> {
    if value.is_none() {
        fallbacks.push(fallback);
    }
    value
}

fn output_nar_bytes(estimate: &BuildEstimate, fallbacks: &mut Vec<Fallback>) -> f64 {
    known(
        estimate.output_nar_bytes,
        Fallback::OutputNarSize,
        fallbacks,
    )
    .unwrap_or(0) as f64
}

fn transfer_timings(
    costs: &WorkerTransferCosts,
    worker_id: Option<&str>,
    initial: TransferTimings,
    fallback: Fallback,
    fallbacks: &mut Vec<Fallback>,
) -> TransferTimings {
    let own = worker_id.and_then(|id| costs.timings_by_worker.get(id).copied());
    known(own, fallback, fallbacks)
        .or(costs.combined_timings)
        .unwrap_or(initial)
}

fn upload_secs(
    output_nar_bytes: f64,
    worker_id: Option<&str>,
    instance: &InstanceContext,
    fallbacks: &mut Vec<Fallback>,
) -> f64 {
    let timings = transfer_timings(
        &instance.output_upload_costs,
        worker_id,
        weights::INITIAL_UPLOAD_TIMINGS,
        Fallback::UploadCost,
        fallbacks,
    );
    timings.estimated_seconds(1.0, output_nar_bytes / BYTES_PER_MB)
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

pub fn expected_build_ms(
    estimate: &BuildEstimate,
    cores: u32,
    worker: Option<&WorkerMetricsView>,
    worker_id: &str,
    instance: &InstanceContext,
) -> f64 {
    let ignored_fallbacks = &mut Vec::new();
    let build_secs = run_secs(
        estimate,
        cores,
        worker,
        Some(worker_id),
        instance,
        None,
        ignored_fallbacks,
    );
    build_secs * MILLISECONDS_PER_SECOND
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
    worker_id: Option<&str>,
    instance: &InstanceContext,
    fallbacks: &mut Vec<Fallback>,
) -> TimeEstimate {
    let output_nar_bytes = output_nar_bytes(estimate, fallbacks);
    TimeEstimate {
        upload_secs: upload_secs(output_nar_bytes, worker_id, instance, fallbacks),
        output_nar_bytes,
        ..Default::default()
    }
}

fn substitute_estimate(
    estimate: &BuildEstimate,
    outputs: u32,
    worker_id: Option<&str>,
    instance: &InstanceContext,
    fallbacks: &mut Vec<Fallback>,
) -> TimeEstimate {
    let timings = transfer_timings(
        &instance.substitute_transfer_costs_by_bytes,
        worker_id,
        weights::INITIAL_DOWNLOAD_TIMINGS,
        Fallback::SubstituteCost,
        fallbacks,
    );
    let upload = upload_estimate(estimate, worker_id, instance, fallbacks);
    let paths = f64::from(outputs);
    TimeEstimate {
        download_secs: upload.output_nar_bytes / BYTES_PER_MB * timings.secs_per_mb,
        path_secs: timings.estimated_seconds(paths, 0.0),
        nar_bytes: upload.output_nar_bytes,
        paths,
        ..upload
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
    let upload = upload_estimate(estimate, worker_id, instance, fallbacks);
    let nar_bytes = job.missing_nar_size as f64;
    let paths = f64::from(job.missing_count);
    let (download_secs, path_secs) = if job.missing_count == 0 {
        (0.0, 0.0)
    } else {
        let timings = transfer_timings(
            &instance.input_download_costs_by_bytes,
            worker_id,
            weights::INITIAL_DOWNLOAD_TIMINGS,
            Fallback::DownloadCost,
            fallbacks,
        );
        let download_mb = job.missing_download_size as f64 / BYTES_PER_MB;
        (
            download_mb * timings.secs_per_mb,
            timings.estimated_seconds(paths, 0.0),
        )
    };
    TimeEstimate {
        download_secs,
        path_secs,
        build_secs,
        nar_bytes,
        paths,
        cores: Some(cores),
        ..upload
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
        upload_estimate(
            job.job.estimate(),
            worker.worker_id,
            instance,
            &mut fallbacks,
        )
    } else if let Some(outputs) = job.substitute_outputs {
        substitute_estimate(
            job.job.estimate(),
            outputs,
            worker.worker_id,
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
    estimate.start_delay_secs = instance.seconds_until_job_start(
        worker.worker_id,
        metrics.and_then(|m| m.first_assignment_durations),
    );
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
    use crate::estimate::NO_ESTIMATE;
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
        assert!((build_secs(Some("w2")) - 140.0).abs() < 1e-9);
        assert!((build_secs(None) - 140.0).abs() < 1e-9);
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
            missing_download_size: missing_nar_size / 2,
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
    fn the_score_is_the_capped_time_left_unspent() {
        let rule = EstimatedTimeRule::default();
        let inst = InstanceContext::default();
        let short = build_job(built(100_000));
        let endless = build_job(built(100_000_000));
        let w = worker(on(4_000, 0));

        assert_eq!(
            rule.score(&ctx(&short, 0, false), &w, &inst),
            rule.points_per_sec
                * (rule.cap_secs
                    - 100.0
                    - weights::INITIAL_UPLOAD_TIMINGS.estimated_seconds(1.0, 0.0))
        );
        assert_eq!(rule.score(&ctx(&endless, 0, false), &w, &inst), 0.0);
        assert_eq!(
            rule.score(&ctx(&endless, 0, true), &w, &inst),
            rule.points_per_sec
                * (rule.cap_secs - weights::INITIAL_UPLOAD_TIMINGS.estimated_seconds(1.0, 0.0)),
            "a worker holding the outputs builds nothing"
        );
    }

    #[test]
    fn a_build_too_large_at_full_cores_is_scored_at_the_cores_it_gets() {
        let mut heavy = BuildEstimate::fixed(Some(2_000), Some(600_000), 5);
        if let (Some(ram), Some(time)) = (heavy.ram.as_mut(), heavy.build_time.as_mut()) {
            ram.core_effect = crate::estimate::CoreEffect::Exponent(1.0);
            time.core_effect = crate::estimate::CoreEffect::Exponent(-1.0);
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

    fn costs(own: (f64, f64), of_other_workers: (f64, f64)) -> WorkerTransferCosts {
        let timings = |(secs_per_path, secs_per_mb)| TransferTimings {
            secs_per_transfer: 0.1,
            secs_per_path,
            secs_per_mb,
        };
        WorkerTransferCosts {
            timings_by_worker: [("w1".to_owned(), timings(own))].into(),
            combined_timings: Some(timings(of_other_workers)),
        }
    }

    fn measured_instance() -> InstanceContext {
        InstanceContext {
            input_download_costs_by_bytes: costs((0.5, 0.01), (1.0, 0.1)),
            output_upload_costs: costs((0.2, 0.02), (0.4, 0.2)),
            substitute_transfer_costs_by_bytes: costs((5.0, 0.03), (6.0, 0.3)),
            ..Default::default()
        }
    }

    fn on_worker(worker_id: &str) -> WorkerContext<'_> {
        WorkerContext {
            worker_id: Some(worker_id),
            ..worker(on(4_000, 0))
        }
    }

    fn gigabyte_output() -> ScoredJob<'static> {
        build_job(BuildEstimate {
            output_nar_bytes: Some(GIGABYTE_BYTES),
            ..built(30_000)
        })
    }

    fn parts(e: &TimeEstimate) -> [f64; 4] {
        [e.path_secs, e.download_secs, e.build_secs, e.upload_secs]
            .map(|secs| (secs * 1_000.0).round() / 1_000.0)
    }

    #[test]
    fn a_build_pays_the_measured_transfer_costs_of_its_worker() {
        let job = gigabyte_output();
        let c = JobContext {
            missing_count: 6,
            ..ctx(&job, GIGABYTE_BYTES, false)
        };
        let inst = measured_instance();

        let e = estimate(&c, &on_worker("w1"), &inst);
        assert_eq!(parts(&e), [3.1, 5.0, 30.0, 20.3]);
        assert_eq!(e.nar_bytes, GIGABYTE);
        assert_eq!(e.output_nar_bytes, GIGABYTE);
        assert_eq!(e.fallbacks, Vec::new());

        let unmeasured = estimate(&c, &on_worker("w2"), &inst);
        assert_eq!(parts(&unmeasured), [6.1, 50.0, 30.0, 200.5]);
        assert_eq!(
            unmeasured.fallbacks,
            vec![Fallback::DownloadCost, Fallback::UploadCost]
        );
    }

    #[test]
    fn a_worker_holding_the_outputs_only_uploads_them() {
        let job = gigabyte_output();
        let e = estimate(&ctx(&job, 0, true), &on_worker("w1"), &measured_instance());

        assert_eq!(parts(&e), [0.0, 0.0, 0.0, 20.3]);
    }

    #[test]
    fn a_substitute_fetches_and_uploads_its_outputs_without_building() {
        let job = gigabyte_output();
        let c = JobContext {
            substitute_outputs: Some(2),
            ..ctx(&job, 0, false)
        };
        let e = estimate(&c, &on_worker("w1"), &measured_instance());

        assert_eq!(parts(&e), [10.1, 30.0, 0.0, 20.3]);
        assert_eq!(e.nar_bytes, GIGABYTE);
        assert_eq!(e.fallbacks, Vec::new());
    }

    #[test]
    fn the_estimate_names_each_input_it_had_to_guess() {
        let job = build_job(BuildEstimate::default());
        let c = JobContext {
            missing_count: 1,
            ..ctx(&job, 1, false)
        };
        let inst = InstanceContext {
            build_time_median_ms: Windowed {
                w24h: Some(60_000.0),
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(
            estimate(&c, &WorkerContext::default(), &inst).fallbacks,
            vec![
                Fallback::BuildHistory,
                Fallback::CoreScore,
                Fallback::OutputNarSize,
                Fallback::DownloadCost,
                Fallback::UploadCost,
            ]
        );
    }

    #[test]
    fn a_large_download_goes_to_the_worker_with_the_cheaper_megabyte() {
        let rule = EstimatedTimeRule::default();
        let job = gigabyte_output();
        let c = JobContext {
            missing_count: 1,
            ..ctx(&job, 4 * GIGABYTE_BYTES, false)
        };
        let inst = measured_instance();

        assert!(rule.score(&c, &on_worker("w1"), &inst) > rule.score(&c, &on_worker("w2"), &inst));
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
    fn an_evaluation_is_estimated_by_its_run_time_alone() {
        let rule = EstimatedTimeRule::default();
        let runs = built(100_000);
        let eval = ScoredJob::new_eval("e", ProjectId::now_v7(), true, &runs);
        let unknown = ScoredJob::new_eval("e", ProjectId::now_v7(), true, &NO_ESTIMATE);
        let inst = InstanceContext {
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
