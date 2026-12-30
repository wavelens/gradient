/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::score::context::{ExpectedUpload, InstanceContext};
use crate::score::rule::{CandidateEstimate, JobContext, ScoreRule, WorkerContext};
use crate::score::rules::estimated_time::TimeEstimate;
use crate::score::weights::{
    ESTIMATED_TIME_POINTS_PER_SEC, HELD_BUILD_EXTRA_TRANSFER_WAIT_SECS, MAX_TRANSFER_PENALTY,
    SMALL_TRANSFER_BYTES, UPLOAD_TIME_MARGIN_SECS, is_large_transfer,
};

pub fn secs_until_upload(time: &TimeEstimate) -> f64 {
    time.download_secs + time.path_secs + time.build_secs
}

fn can_hold_back_job(job: &JobContext<'_>, worker: &WorkerContext<'_>) -> bool {
    job.job
        .build()
        .is_some_and(|build| !build.chain.is_chain_step)
        && worker.waiting_build_id != Some(job.job.job_id)
}

fn missing_inputs_exceed_size_limit(job: &JobContext<'_>) -> bool {
    !job.only_copies_outputs() && job.missing_nar_size > SMALL_TRANSFER_BYTES
}

fn nearby_other_uploads<'a>(
    job: &JobContext<'_>,
    instance: &'a InstanceContext,
    estimate: &CandidateEstimate,
) -> &'a [ExpectedUpload] {
    if is_large_transfer(instance.expected_upload_bytes(job.job.estimate())) {
        instance
            .storage_backlog
            .uploads_active_near(secs_until_upload(&estimate.time))
    } else {
        &[]
    }
}

fn seconds_since_ready(job: &JobContext<'_>) -> u32 {
    u32::try_from((job.now - job.ready_at).num_seconds().max(0)).unwrap_or(u32::MAX)
}

fn max_due_transfers(base_limit: usize, job: &JobContext<'_>) -> usize {
    base_limit + (seconds_since_ready(job) / HELD_BUILD_EXTRA_TRANSFER_WAIT_SECS) as usize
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
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
        estimate: &CandidateEstimate,
    ) -> f64 {
        if !can_hold_back_job(job, worker) {
            return 0.0;
        }
        let download_secs = if missing_inputs_exceed_size_limit(job) {
            instance.storage_backlog.download_secs
        } else {
            0.0
        };
        let used_secs = download_secs
            + instance.upload_storage_secs(nearby_other_uploads(job, instance, estimate));
        let deduction = (self.points_per_sec * used_secs).min(self.max_score_deduction);
        0.0 - (deduction - self.points_per_sec * f64::from(seconds_since_ready(job))).max(0.0)
    }

    fn veto(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
        estimate: &CandidateEstimate,
    ) -> bool {
        if !can_hold_back_job(job, worker) {
            return false;
        }
        let too_many_downloads = missing_inputs_exceed_size_limit(job)
            && instance.max_concurrent_nar_downloads.is_some_and(|limit| {
                let expected_downloads = if job.prioritized {
                    instance.storage_backlog.prioritized_downloads
                } else {
                    instance.storage_backlog.expected_downloads
                };
                expected_downloads as usize >= max_due_transfers(limit.get(), job)
            });
        let uploads = nearby_other_uploads(job, instance, estimate)
            .iter()
            .filter(|upload| !upload.is_chain_step && (upload.prioritized || !job.prioritized));
        let too_many_uploads = instance.upload_concurrency.is_some_and(|limit| {
            uploads.clone().count() >= max_due_transfers(limit.get().div_ceil(2), job)
        }) && instance.upload_storage_secs(uploads)
            > UPLOAD_TIME_MARGIN_SECS;
        too_many_downloads || too_many_uploads
    }

    fn description(&self) -> &'static str {
        "Hold a build with a large download or upload while too many other large transfers are due at the same time. Lower its score by 1 point per second of storage time that those transfers need, up to 4000 points. The cost can decrease by 1 point per second of waiting. Builds on the critical path are exempt. Only transfers of other prioritized builds can hold a prioritized build. Uploads that still wait for the storage also count."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::BuildEstimate;
    use crate::score::context::{
        ChainRank, ExpectedUpload, ScoredBuild, ScoredJob, StorageBacklog,
    };
    use gradient_types::ids::ProjectId;
    use std::num::NonZeroUsize;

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
        let mut instance = InstanceContext {
            storage_backlog: StorageBacklog {
                download_secs: due_download_secs,
                expected_uploads: uploads
                    .iter()
                    .map(|&(starts_in_secs, compressed_bytes)| ExpectedUpload {
                        starts_in_secs,
                        stored_in_secs: starts_in_secs,
                        compressed_bytes,
                        is_chain_step: false,
                        prioritized: false,
                    })
                    .collect(),
                ..Default::default()
            },
            upload_concurrency: NonZeroUsize::new(8),
            max_concurrent_nar_downloads: NonZeroUsize::new(64),
            compression_ratio: Some(0.5),
            storage_download_rate_mbps: Some(8.0),
            storage_upload_rate_mbps: Some(8.0),
            ..Default::default()
        };
        let mut uploads = std::mem::take(&mut instance.storage_backlog.expected_uploads);
        instance.compute_upload_end_times(&mut uploads);
        instance.storage_backlog.expected_uploads = uploads;
        instance
    }

    fn estimate_of(build_secs: f64) -> CandidateEstimate {
        CandidateEstimate {
            ignores_reservation: false,
            time: TimeEstimate {
                build_secs,
                ..Default::default()
            },
            core_choice: None,
            capacity_check: std::cell::OnceCell::new(),
        }
    }

    fn points(job: &JobContext<'_>, instance: &InstanceContext, build_secs: f64) -> f64 {
        TransferLimitRule::default().score_with_estimate(
            job,
            &WorkerContext::default(),
            instance,
            &estimate_of(build_secs),
        )
    }

    fn held(job: &JobContext<'_>, instance: &InstanceContext, build_secs: f64) -> bool {
        held_on(job, &WorkerContext::default(), instance, build_secs)
    }

    fn held_on(
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
        build_secs: f64,
    ) -> bool {
        TransferLimitRule::default().veto(job, worker, instance, &estimate_of(build_secs))
    }

    fn chain_step_build() -> ScoredJob<'static> {
        ScoredJob::new_build(
            "j",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                estimate: Box::leak(Box::new(BuildEstimate {
                    output_nar_bytes: Some(500 * MB),
                    ..BuildEstimate::default()
                })),
                chain: ChainRank::of(900.0, 900.0, 900.0),
                ..Default::default()
            },
        )
    }

    #[test]
    fn a_large_upload_waits_while_half_of_the_upload_slots_have_a_due_upload() {
        let (large, small) = (build(Some(500 * MB)), build(Some(1_000)));
        let three = backlog(0.0, &[(0.0, 100 * MB); 3]);
        let four = backlog(0.0, &[(0.0, 100 * MB); 4]);

        assert!(!held(&ctx(&large, 0), &three, 0.0));
        assert!(held(&ctx(&large, 0), &four, 0.0));
        assert!(!held(&ctx(&small, 0), &four, 0.0));
        assert!(!held(&ctx(&large, 0), &four, 600.0));
        let sixteen_upload_slots = InstanceContext {
            upload_concurrency: NonZeroUsize::new(16),
            ..four.clone()
        };
        assert!(!held(&ctx(&large, 0), &sixteen_upload_slots, 0.0));
        let one_upload_slot = InstanceContext {
            upload_concurrency: NonZeroUsize::new(1),
            ..backlog(0.0, &[(0.0, 200 * MB)])
        };
        assert!(held(&ctx(&large, 0), &one_upload_slot, 0.0));
    }

    #[test]
    fn older_uploads_in_storage_hold_build() {
        let job = build(Some(500 * MB));
        let one_done_every_100_secs_from_160 = backlog(0.0, &[(60.0, 100 * MB); 8]);
        let after = |build_secs| {
            let uploads = &one_done_every_100_secs_from_160;
            (
                held(&ctx(&job, 0), uploads, build_secs),
                points(&ctx(&job, 0), uploads, build_secs),
            )
        };

        assert_eq!(after(30.0), (false, 0.0));
        assert_eq!(after(450.0), (true, -500.0));
        assert_eq!(after(560.0), (false, -300.0));
        assert_eq!(after(860.0), (false, 0.0));
    }

    #[test]
    fn storage_within_twenty_seconds_holds_no_build() {
        let job = build(Some(500 * MB));
        assert!(!held(
            &ctx(&job, 0),
            &backlog(0.0, &[(0.0, 2 * MB); 10]),
            0.0
        ));
        assert!(held(
            &ctx(&job, 0),
            &backlog(0.0, &[(0.0, 2 * MB); 11]),
            0.0
        ));
    }

    #[test]
    fn a_build_on_the_critical_path_is_neither_held_nor_counted_nor_charged() {
        let mut full = backlog(500.0, &[(0.0, 500 * MB); 8]);
        full.storage_backlog.expected_downloads = 1_000;
        let critical = chain_step_build();
        let other = build(Some(500 * MB));

        assert!(!held(&ctx(&critical, 500 * MB), &full, 0.0));
        assert_eq!(points(&ctx(&critical, 500 * MB), &full, 0.0), 0.0);
        assert!(held(&ctx(&other, 0), &full, 0.0));

        full.storage_backlog.expected_uploads[..5]
            .iter_mut()
            .for_each(|upload| upload.is_chain_step = true);
        assert!(!held(&ctx(&other, 0), &full, 0.0));
    }

    #[test]
    fn a_prioritized_build_is_only_held_by_other_prioritized_large_transfers() {
        let job = build(Some(500 * MB));
        let of_user = JobContext {
            prioritized: true,
            ..ctx(&job, 500 * MB)
        };
        let mut uploads = backlog(0.0, &[(0.0, 500 * MB); 8]);
        assert!(held(&ctx(&job, 0), &uploads, 0.0));
        assert!(!held(&of_user, &uploads, 0.0));
        uploads.storage_backlog.expected_uploads[..4]
            .iter_mut()
            .for_each(|upload| upload.prioritized = true);
        assert!(held(&of_user, &uploads, 0.0));

        let mut downloads = backlog(0.0, &[]);
        downloads.storage_backlog.expected_downloads = 64;
        downloads.storage_backlog.prioritized_downloads = 63;
        assert!(held(&ctx(&job, 500 * MB), &downloads, 0.0));
        assert!(!held(&of_user, &downloads, 0.0));
        downloads.storage_backlog.prioritized_downloads = 64;
        assert!(held(&of_user, &downloads, 0.0));
    }

    #[test]
    fn a_build_with_reserved_ram_on_the_worker_is_neither_held_nor_charged() {
        let job = build(Some(500 * MB));
        let full = backlog(0.0, &[(0.0, 500 * MB); 8]);
        let waits_for = |waiting_build_id| WorkerContext {
            waiting_build_id: Some(waiting_build_id),
            ..WorkerContext::default()
        };

        assert!(held_on(&ctx(&job, 0), &waits_for("other"), &full, 0.0));
        assert!(!held_on(&ctx(&job, 0), &waits_for("j"), &full, 0.0));
        let points = TransferLimitRule::default().score_with_estimate(
            &ctx(&job, 0),
            &waits_for("j"),
            &full,
            &estimate_of(0.0),
        );
        assert_eq!(points, 0.0);
    }

    #[test]
    fn every_ten_minutes_of_waiting_allow_one_more_due_upload() {
        let job = build(Some(500 * MB));
        let six = backlog(0.0, &[(0.0, 100 * MB); 6]);
        let waited = |secs| JobContext {
            ready_at: gradient_types::now() - chrono::Duration::seconds(secs),
            ..ctx(&job, 0)
        };

        assert!(held(&waited(1_790), &six, 0.0));
        assert!(!held(&waited(1_800), &six, 0.0));
    }

    #[test]
    fn a_large_download_waits_while_the_download_slots_of_the_server_are_taken() {
        let job = build(Some(1_000));
        let due = |expected_downloads| {
            let mut storage = backlog(0.0, &[]);
            storage.storage_backlog.expected_downloads = expected_downloads;
            storage
        };

        assert!(!held(&ctx(&job, 500 * MB), &due(63), 0.0));
        assert!(held(&ctx(&job, 500 * MB), &due(64), 0.0));
        assert!(!held(&ctx(&job, 1_000), &due(64), 0.0));
        let outputs_present = JobContext {
            outputs_present: true,
            ..ctx(&job, 500 * MB)
        };
        assert!(!held(&outputs_present, &due(64), 0.0));
    }

    #[test]
    fn a_server_without_known_limits_holds_no_build() {
        let job = build(Some(500 * MB));
        let mut unknown = InstanceContext {
            upload_concurrency: None,
            max_concurrent_nar_downloads: None,
            ..backlog(0.0, &[(0.0, 500 * MB); 8])
        };
        unknown.storage_backlog.expected_downloads = 1_000;

        assert!(!held(&ctx(&job, 500 * MB), &unknown, 0.0));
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
    fn every_second_of_waiting_takes_a_point_off_the_cost_until_nothing_is_left() {
        let job = build(Some(500 * MB));
        let endless = backlog(0.0, &[(0.0, 500_000 * MB)]);
        let points_after = |secs| {
            let now = gradient_types::now();
            let waited = JobContext {
                ready_at: now - chrono::Duration::seconds(secs),
                now,
                ..ctx(&job, 0)
            };
            points(&waited, &endless, 0.0)
        };

        assert_eq!(points_after(1_000), -3_000.0);
        assert_eq!(points_after(4_000), 0.0);
        assert_eq!(points_after(8_000), 0.0);
    }

    #[test]
    fn uploads_count_only_near_the_builds_own_upload() {
        let job = build(Some(50 * MB));
        let later = backlog(0.0, &[(100.0, 10 * MB)]);
        let now = backlog(0.0, &[(0.0, 10 * MB)]);

        assert_eq!(points(&ctx(&job, 0), &later, 79.0), 0.0);
        assert_eq!(points(&ctx(&job, 0), &later, 80.0), -10.0);
        assert_eq!(points(&ctx(&job, 0), &later, 120.0), -10.0);
        assert_eq!(points(&ctx(&job, 0), &later, 121.0), 0.0);
        assert_eq!(points(&ctx(&job, 0), &now, 20.0), -10.0);
        assert_eq!(points(&ctx(&job, 0), &now, 21.0), 0.0);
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
