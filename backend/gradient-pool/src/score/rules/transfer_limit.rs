/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::score::context::InstanceContext;
use crate::score::rule::{CandidateEstimate, JobContext, ScoreRule, WorkerContext};
use crate::score::rules::estimated_time::TimeEstimate;
use crate::score::weights::{
    ESTIMATED_TIME_POINTS_PER_SEC, MAX_TRANSFER_PENALTY, SMALL_TRANSFER_BYTES, is_large_transfer,
};

pub fn secs_until_upload(time: &TimeEstimate) -> f64 {
    time.download_secs + time.path_secs + time.build_secs
}

fn used_storage_seconds(
    job: &JobContext<'_>,
    instance: &InstanceContext,
    secs_until_upload: f64,
) -> f64 {
    if job.job.build().is_none() {
        return 0.0;
    }
    let backlog = &instance.storage_backlog;
    let downloads_inputs = !job.outputs_present && job.substitute_outputs.is_none();
    let download_secs = if downloads_inputs && job.missing_nar_size > SMALL_TRANSFER_BYTES {
        backlog.download_secs
    } else {
        0.0
    };
    let upload_bytes = instance.expected_upload_bytes(job.job.estimate());
    let upload_secs = if is_large_transfer(upload_bytes) {
        let window_secs = instance.concurrent_upload_window_secs as f64;
        instance
            .upload_storage_secs(backlog.upload_bytes_starting_near(secs_until_upload, window_secs))
    } else {
        0.0
    };
    download_secs + upload_secs
}

#[derive(Debug)]
pub struct TransferLimitRule {
    pub points_per_sec: f64,
    pub max_score_deduction: f64,
}

impl Default for TransferLimitRule {
    fn default() -> Self {
        Self {
            points_per_sec: ESTIMATED_TIME_POINTS_PER_SEC,
            max_score_deduction: MAX_TRANSFER_PENALTY,
        }
    }
}

impl TransferLimitRule {
    pub const NAME: &'static str = "TransferLimitRule";
}

impl ScoreRule for TransferLimitRule {
    fn name(&self) -> &'static str {
        Self::NAME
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
        job: &JobContext<'_>,
        _worker: &WorkerContext<'_>,
        instance: &InstanceContext,
        estimate: &CandidateEstimate,
    ) -> f64 {
        let used_secs = used_storage_seconds(job, instance, secs_until_upload(&estimate.time));
        0.0 - (self.points_per_sec * used_secs).min(self.max_score_deduction)
    }

    fn description(&self) -> &'static str {
        "Lower the score of builds with a large download or upload by 1 point per second of storage time that transfers of other builds need, up to 4000 points."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::BuildEstimate;
    use crate::score::context::{ExpectedUpload, ScoredBuild, ScoredJob, StorageBacklog};
    use gradient_types::ids::ProjectId;

    const MB: u64 = 1_000_000;

    fn build(output_nar_bytes: Option<u64>) -> ScoredJob<'static> {
        build_of(BuildEstimate {
            output_nar_bytes,
            ..BuildEstimate::default()
        })
    }

    fn build_of(estimate: BuildEstimate) -> ScoredJob<'static> {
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

    fn ctx<'a>(job: &'a ScoredJob<'a>, missing_nar_size: u64) -> JobContext<'a> {
        JobContext {
            job,
            missing_nar_size,
            ..Default::default()
        }
    }

    fn backlog(due_download_secs: f64, uploads: &[(f64, u64)]) -> InstanceContext {
        InstanceContext {
            concurrent_upload_window_secs: 120,
            storage_backlog: StorageBacklog {
                download_secs: due_download_secs,
                expected_uploads: uploads
                    .iter()
                    .map(|&(starts_in_secs, compressed_bytes)| ExpectedUpload {
                        starts_in_secs,
                        compressed_bytes,
                    })
                    .collect(),
                ..Default::default()
            },
            compression_ratio: Some(0.5),
            storage_download_rate_mbps: Some(8.0),
            storage_upload_rate_mbps: Some(8.0),
            ..Default::default()
        }
    }

    fn points(job: &JobContext<'_>, instance: &InstanceContext, build_secs: f64) -> f64 {
        let estimate = CandidateEstimate {
            ignores_reservation: false,
            time: TimeEstimate {
                build_secs,
                ..Default::default()
            },
            core_choice: None,
            capacity_check: std::cell::OnceCell::new(),
        };
        TransferLimitRule::default().score_with_estimate(
            job,
            &WorkerContext::default(),
            instance,
            &estimate,
        )
    }

    #[test]
    fn a_large_transfer_loses_a_point_per_second_of_due_transfers_in_its_direction() {
        let storage = backlog(100.0, &[(0.0, 70 * MB)]);
        let (small, large) = (build(Some(0)), build(Some(500 * MB)));

        assert_eq!(points(&ctx(&small, 500 * MB), &storage, 0.0), -100.0);
        assert_eq!(points(&ctx(&large, 0), &storage, 0.0), -70.0);
        assert_eq!(points(&ctx(&large, 500 * MB), &storage, 0.0), -170.0);
        assert_eq!(points(&ctx(&small, 0), &storage, 0.0), 0.0);
        assert_eq!(
            points(&ctx(&large, 500 * MB), &backlog(0.0, &[]), 0.0),
            0.0,
            "the own transfer costs time in EstimatedTimeRule"
        );
    }

    #[test]
    fn a_full_wait_bonus_outweighs_any_backlog() {
        let job = build(Some(500 * MB));
        let storage = backlog(1e9, &[(0.0, 500_000 * MB)]);

        assert_eq!(
            points(&ctx(&job, 500 * MB), &storage, 0.0),
            -crate::score::weights::WAIT_TIME_CAP
        );
    }

    #[test]
    fn uploads_count_only_near_the_builds_own_upload() {
        let job = build(Some(50 * MB));
        let later = backlog(0.0, &[(600.0, 100 * MB)]);
        let now = backlog(0.0, &[(0.0, 100 * MB)]);

        assert_eq!(points(&ctx(&job, 0), &later, 60.0), 0.0);
        assert_eq!(points(&ctx(&job, 0), &later, 600.0), -100.0);
        assert_eq!(points(&ctx(&job, 0), &now, 60.0), -100.0);
        assert_eq!(points(&ctx(&job, 0), &now, 600.0), 0.0);
    }

    #[test]
    fn a_large_output_with_little_left_to_upload_ignores_due_uploads() {
        let storage = backlog(0.0, &[(0.0, 100 * MB)]);
        let job = build_of(BuildEstimate {
            output_nar_bytes: Some(500 * MB),
            compressed_per_output_byte: Some(0.001),
            ..BuildEstimate::default()
        });

        assert_eq!(points(&ctx(&job, 0), &storage, 0.0), 0.0);
    }

    #[test]
    fn a_direction_without_a_learned_rate_costs_nothing() {
        let job = build(Some(500 * MB));
        let unlearned = InstanceContext {
            storage_upload_rate_mbps: None,
            ..backlog(0.0, &[(0.0, 500 * MB)])
        };

        assert_eq!(points(&ctx(&job, 500 * MB), &unlearned, 0.0), 0.0);
    }

    #[test]
    fn an_evaluation_ignores_due_transfers() {
        let eval = ScoredJob::new_eval(
            "e",
            ProjectId::now_v7(),
            false,
            &crate::estimate::NO_ESTIMATE,
        );

        assert_eq!(
            points(&ctx(&eval, 500 * MB), &backlog(500.0, &[]), 0.0),
            0.0
        );
    }

    #[test]
    fn expected_upload_bytes_use_the_ratio_of_the_build_before_the_instance_ratio() {
        let instance = backlog(0.0, &[]);
        let with_ratio = |compressed_per_output_byte| BuildEstimate {
            output_nar_bytes: Some(100 * MB),
            compressed_per_output_byte,
            ..BuildEstimate::default()
        };

        assert_eq!(
            instance.expected_upload_bytes(&with_ratio(Some(0.2))),
            Some(20 * MB)
        );
        assert_eq!(
            instance.expected_upload_bytes(&with_ratio(None)),
            Some(50 * MB)
        );
        assert_eq!(
            instance.expected_upload_bytes(&BuildEstimate::default()),
            None
        );
    }
}
