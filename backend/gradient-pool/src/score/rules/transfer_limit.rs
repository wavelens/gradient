/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_wire::messages::SMALL_UPLOAD_BYTES;

use crate::score::context::InstanceContext;
use crate::score::rule::{CandidateEstimate, JobContext, ScoreRule, WorkerContext};
use crate::score::rules::estimated_time::TimeEstimate;
use crate::score::weights::{SMALL_TRANSFER_BYTES, is_large_transfer};

const BYTES_PER_MIB: f64 = 1_048_576.0;

fn slots_full(in_flight: u32, slots: u32) -> bool {
    slots > 0 && in_flight >= slots
}

fn holds_download(job: &JobContext<'_>, instance: &InstanceContext) -> bool {
    let mean_bytes = instance.nar_size_mb.w1h.unwrap_or(0.0) * BYTES_PER_MIB;
    !job.outputs_present
        && slots_full(instance.downloads_in_flight, instance.download_slots)
        && job.missing_nar_size as f64 > mean_bytes
}

fn holds_upload(job: &JobContext<'_>, instance: &InstanceContext) -> bool {
    slots_full(instance.uploads_in_flight, instance.upload_slots)
        && job
            .job
            .estimate()
            .output_nar_bytes
            .is_some_and(|bytes| bytes > SMALL_UPLOAD_BYTES)
}

pub fn secs_until_upload(time: &TimeEstimate) -> f64 {
    time.download_secs + time.path_secs + time.build_secs
}

fn holds_for_storage_backlog(
    job: &JobContext<'_>,
    instance: &InstanceContext,
    secs_until_upload: impl FnOnce() -> f64,
) -> bool {
    let limit_secs = instance.storage_backlog_limit_secs as f64;
    let due_secs = instance.storage_backlog.total_secs();
    if limit_secs <= 0.0 || due_secs <= 0.0 {
        return false;
    }
    let download_bytes = if job.outputs_present || job.substitute_outputs.is_some() {
        0
    } else {
        job.missing_nar_size
    };
    let output_bytes = job.job.estimate().output_nar_bytes;
    let large_download = download_bytes > SMALL_TRANSFER_BYTES;
    let large_upload = is_large_transfer(output_bytes);
    if !large_download && !large_upload {
        return false;
    }
    let mut own_secs = if large_download {
        instance.download_storage_secs(download_bytes)
    } else {
        0.0
    };
    if large_upload && secs_until_upload() < limit_secs {
        own_secs += instance.upload_storage_secs(output_bytes.unwrap_or(0));
    }
    due_secs + own_secs > limit_secs
}

#[derive(Debug)]
pub struct TransferLimitRule {
    pub hold: f64,
}

impl Default for TransferLimitRule {
    fn default() -> Self {
        Self {
            hold: crate::score::weights::TRANSFER_LIMIT_HOLD,
        }
    }
}

impl TransferLimitRule {
    fn hold_score(
        &self,
        job: &JobContext<'_>,
        instance: &InstanceContext,
        secs_until_upload: impl FnOnce() -> f64,
    ) -> f64 {
        if job.job.build().is_none() {
            return 0.0;
        }

        if holds_download(job, instance)
            || holds_upload(job, instance)
            || holds_for_storage_backlog(job, instance, secs_until_upload)
        {
            -self.hold
        } else {
            0.0
        }
    }
}

impl ScoreRule for TransferLimitRule {
    fn name(&self) -> &'static str {
        "TransferLimitRule"
    }

    fn score(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> f64 {
        self.hold_score(job, instance, || {
            secs_until_upload(&CandidateEstimate::new(job, worker, instance).time)
        })
    }

    fn score_with_estimate(
        &self,
        job: &JobContext<'_>,
        _worker: &WorkerContext<'_>,
        instance: &InstanceContext,
        estimate: &CandidateEstimate,
    ) -> f64 {
        self.hold_score(job, instance, || secs_until_upload(&estimate.time))
    }

    fn description(&self) -> &'static str {
        "Holds a build with a larger than average download, or an output over 1 MiB, below the assignment floor while the server's download or upload slots are full. It also holds a build with a transfer over 1 MiB while the storage backlog, the learned storage seconds of the transfers already due plus its own, exceeds the storage backlog limit. Jobs with local inputs take the slot and the wait bonus releases a held job."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::BuildEstimate;
    use crate::score::context::{ScoredJob, StorageBacklog, StorageTransferCost, Windowed};
    use gradient_types::ids::ProjectId;

    fn build(output_nar_size: Option<u64>) -> ScoredJob<'static> {
        ScoredJob::new_build(
            "j",
            ProjectId::now_v7(),
            "x86_64-linux",
            false,
            false,
            None,
            None,
            Box::leak(Box::new(BuildEstimate {
                output_nar_bytes: output_nar_size,
                ..BuildEstimate::default()
            })),
        )
    }

    fn ctx<'a>(job: &'a ScoredJob<'a>, missing_nar_size: u64) -> JobContext<'a> {
        JobContext {
            job,
            missing_count: 0,
            missing_nar_size,
            ..Default::default()
        }
    }

    fn worker() -> WorkerContext<'static> {
        WorkerContext::default()
    }

    fn downloads(in_flight: u32) -> InstanceContext {
        InstanceContext {
            downloads_in_flight: in_flight,
            download_slots: 16,
            nar_size_mb: Windowed {
                w1h: Some(100.0),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn a_large_download_waits_while_the_download_slots_are_full() {
        let rule = TransferLimitRule::default();
        let job = build(None);
        let large = 500 * 1_048_576;

        assert_eq!(
            rule.score(&ctx(&job, large), &worker(), &downloads(16)),
            -rule.hold
        );
        assert_eq!(
            rule.score(&ctx(&job, large), &worker(), &downloads(15)),
            0.0
        );
        assert_eq!(
            rule.score(&ctx(&job, 1_048_576), &worker(), &downloads(16)),
            0.0,
            "a job with local inputs takes the slot"
        );
    }

    #[test]
    fn a_large_output_waits_while_the_upload_slots_are_full() {
        let rule = TransferLimitRule::default();
        let full = InstanceContext {
            uploads_in_flight: 8,
            upload_slots: 8,
            ..Default::default()
        };
        let large = build(Some(SMALL_UPLOAD_BYTES + 1));
        let small = build(Some(SMALL_UPLOAD_BYTES));

        assert_eq!(rule.score(&ctx(&large, 0), &worker(), &full), -rule.hold);
        assert_eq!(rule.score(&ctx(&small, 0), &worker(), &full), 0.0);
    }

    const MB: u64 = 1_000_000;

    fn learned_one_mb_per_sec() -> StorageTransferCost {
        StorageTransferCost {
            shared_storage_mbps: Some(8.0),
            ..Default::default()
        }
    }

    fn backlog(due_download_secs: f64, due_upload_secs: f64) -> InstanceContext {
        InstanceContext {
            storage_backlog_limit_secs: 120,
            storage_backlog: StorageBacklog {
                download_secs: due_download_secs,
                upload_secs: due_upload_secs,
            },
            compression_ratio: Some(1.0),
            download_cost: learned_one_mb_per_sec(),
            upload_cost: learned_one_mb_per_sec(),
            ..Default::default()
        }
    }

    fn building_for(build_secs: f64) -> CandidateEstimate {
        CandidateEstimate {
            time: TimeEstimate {
                build_secs,
                ..Default::default()
            },
            core_choice: None,
        }
    }

    fn score_after(job: &JobContext<'_>, instance: &InstanceContext, build_secs: f64) -> f64 {
        TransferLimitRule::default().score_with_estimate(
            job,
            &worker(),
            instance,
            &building_for(build_secs),
        )
    }

    #[test]
    fn a_large_download_waits_while_the_storage_backlog_exceeds_the_limit() {
        let rule = TransferLimitRule::default();
        let job = build(Some(0));

        assert_eq!(
            score_after(&ctx(&job, 50 * MB), &backlog(100.0, 0.0), 0.0),
            -rule.hold
        );
        assert_eq!(
            score_after(&ctx(&job, 10 * MB), &backlog(100.0, 0.0), 0.0),
            0.0
        );
        assert_eq!(
            score_after(&ctx(&job, 10 * MB), &backlog(60.0, 70.0), 0.0),
            -rule.hold
        );
    }

    #[test]
    fn an_empty_storage_backlog_lets_any_build_start() {
        let job = build(None);

        assert_eq!(
            score_after(&ctx(&job, 10_000 * MB), &backlog(0.0, 0.0), 0.0),
            0.0
        );
    }

    #[test]
    fn a_direction_without_a_learned_rate_adds_no_storage_time() {
        let job = build(Some(0));
        let unlearned = InstanceContext {
            download_cost: StorageTransferCost::default(),
            ..backlog(100.0, 0.0)
        };

        assert_eq!(score_after(&ctx(&job, 500 * MB), &unlearned, 0.0), 0.0);
    }

    #[test]
    fn a_build_without_a_large_transfer_is_never_held_by_the_backlog() {
        let small = build(Some(SMALL_TRANSFER_BYTES));
        let eval = ScoredJob::new_eval(
            "e",
            ProjectId::now_v7(),
            false,
            &crate::estimate::NO_ESTIMATE,
        );
        let full = backlog(500.0, 500.0);

        assert_eq!(
            score_after(&ctx(&small, SMALL_TRANSFER_BYTES), &full, 0.0),
            0.0
        );
        assert_eq!(score_after(&ctx(&eval, 500 * MB), &full, 0.0), 0.0);
    }

    #[test]
    fn the_own_upload_counts_only_when_the_build_ends_inside_the_window() {
        let rule = TransferLimitRule::default();
        let job = build(Some(50 * MB));

        assert_eq!(
            score_after(&ctx(&job, 0), &backlog(0.0, 100.0), 60.0),
            -rule.hold
        );
        assert_eq!(score_after(&ctx(&job, 0), &backlog(0.0, 100.0), 200.0), 0.0);
    }

    #[test]
    fn a_storage_backlog_limit_of_zero_turns_the_backlog_hold_off() {
        let job = build(Some(50 * MB));
        let off = InstanceContext {
            storage_backlog_limit_secs: 0,
            ..backlog(500.0, 500.0)
        };

        assert_eq!(score_after(&ctx(&job, 500 * MB), &off, 0.0), 0.0);
    }
}
