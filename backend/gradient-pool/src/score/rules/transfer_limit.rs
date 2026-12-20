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

pub const WAITED_LIMITS_UNTIL_OWN_TRANSFER_IS_IGNORED: u64 = 10;

fn waits_for_storage_backlog(
    job: &JobContext<'_>,
    instance: &InstanceContext,
    secs_until_upload: f64,
) -> bool {
    let limit = instance.storage_backlog_limit_secs;
    if limit == 0 || job.job.build().is_none() {
        return false;
    }
    let download_bytes = if job.outputs_present || job.substitute_outputs.is_some() {
        0
    } else {
        job.missing_nar_size
    };
    let output_bytes = job.job.estimate().output_nar_bytes;
    if download_bytes <= SMALL_TRANSFER_BYTES && !is_large_transfer(output_bytes) {
        return false;
    }
    let waited_secs = u64::try_from((job.now - job.ready_at).num_seconds()).unwrap_or(0);
    let (own_download_bytes, own_upload_bytes) =
        if waited_secs >= limit.saturating_mul(WAITED_LIMITS_UNTIL_OWN_TRANSFER_IS_IGNORED) {
            (0, 0)
        } else {
            (download_bytes, output_bytes.unwrap_or(0))
        };
    let limit_secs = limit as f64;
    let backlog = &instance.storage_backlog;
    let downloads_overflow = backlog.download_secs > 0.0
        && backlog.download_secs + instance.download_storage_secs(own_download_bytes) > limit_secs;
    let due_upload_bytes = backlog.upload_bytes_starting_near(secs_until_upload, limit_secs);
    let uploads_overflow = instance.upload_storage_secs(due_upload_bytes) > 0.0
        && instance.upload_storage_secs(due_upload_bytes.saturating_add(own_upload_bytes))
            > limit_secs;
    downloads_overflow || uploads_overflow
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
    pub const NAME: &'static str = "TransferLimitRule";
}

impl ScoreRule for TransferLimitRule {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn score(
        &self,
        job: &JobContext<'_>,
        _worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> f64 {
        if job.job.build().is_some()
            && (holds_download(job, instance) || holds_upload(job, instance))
        {
            -self.hold
        } else {
            0.0
        }
    }

    fn veto(
        &self,
        job: &JobContext<'_>,
        _worker: &WorkerContext<'_>,
        instance: &InstanceContext,
        estimate: &CandidateEstimate,
    ) -> bool {
        waits_for_storage_backlog(job, instance, secs_until_upload(&estimate.time))
    }

    fn description(&self) -> &'static str {
        "Holds a build with a larger than average download, or an output over 1 MiB, below the assignment floor while the server's download or upload slots are full. Jobs with local inputs take the slot and the wait bonus releases such a held build. It vetoes a build with a transfer over 1 MiB while the downloads due now, or the uploads due around its own upload, plus its own transfer exceed the storage backlog limit. Once the build has waited ten times the limit, its own transfer no longer counts and it starts as soon as the transfers due fit the limit."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::BuildEstimate;
    use crate::score::context::{
        ExpectedUpload, ScoredBuild, ScoredJob, StorageBacklog, StorageTransferCost, Windowed,
    };
    use gradient_types::ids::ProjectId;

    fn build(output_nar_size: Option<u64>) -> ScoredJob<'static> {
        ScoredJob::new_build(
            "j",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                estimate: Box::leak(Box::new(BuildEstimate {
                    output_nar_bytes: output_nar_size,
                    ..BuildEstimate::default()
                })),
                ..Default::default()
            },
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

    fn backlog(due_download_secs: f64, uploads: &[(f64, u64)]) -> InstanceContext {
        InstanceContext {
            storage_backlog_limit_secs: 120,
            storage_backlog: StorageBacklog {
                download_secs: due_download_secs,
                expected_uploads: uploads
                    .iter()
                    .map(|&(starts_in_secs, nar_bytes)| ExpectedUpload {
                        starts_in_secs,
                        nar_bytes,
                    })
                    .collect(),
                ..Default::default()
            },
            compression_ratio: Some(1.0),
            download_cost: learned_one_mb_per_sec(),
            upload_cost: learned_one_mb_per_sec(),
            ..Default::default()
        }
    }

    fn vetoed_after(job: &JobContext<'_>, instance: &InstanceContext, build_secs: f64) -> bool {
        let estimate = CandidateEstimate {
            time: TimeEstimate {
                build_secs,
                ..Default::default()
            },
            core_choice: None,
            capacity_check: std::cell::OnceCell::new(),
        };
        TransferLimitRule::default().veto(job, &worker(), instance, &estimate)
    }

    #[test]
    fn a_large_download_waits_while_the_due_downloads_exceed_the_limit() {
        let job = build(Some(0));

        assert!(vetoed_after(&ctx(&job, 50 * MB), &backlog(100.0, &[]), 0.0));
        assert!(!vetoed_after(
            &ctx(&job, 10 * MB),
            &backlog(100.0, &[]),
            0.0
        ));
        assert!(
            !vetoed_after(&ctx(&job, 10 * MB), &backlog(60.0, &[(0.0, 70 * MB)]), 0.0),
            "downloads and uploads are judged apart"
        );
    }

    #[test]
    fn a_veto_leaves_the_score_untouched() {
        let job = build(Some(0));

        assert_eq!(
            TransferLimitRule::default().score(
                &ctx(&job, 500 * MB),
                &worker(),
                &backlog(100.0, &[])
            ),
            0.0
        );
    }

    #[test]
    fn an_empty_storage_backlog_lets_any_build_start() {
        let job = build(None);

        assert!(!vetoed_after(
            &ctx(&job, 10_000 * MB),
            &backlog(0.0, &[]),
            0.0
        ));
    }

    #[test]
    fn a_direction_without_a_learned_rate_never_holds() {
        let job = build(Some(500 * MB));
        let unlearned = InstanceContext {
            download_cost: StorageTransferCost::default(),
            upload_cost: StorageTransferCost::default(),
            ..backlog(100.0, &[(0.0, 500 * MB)])
        };

        assert!(!vetoed_after(&ctx(&job, 500 * MB), &unlearned, 0.0));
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
        let full = backlog(500.0, &[(0.0, 500 * MB)]);

        assert!(!vetoed_after(
            &ctx(&small, SMALL_TRANSFER_BYTES),
            &full,
            0.0
        ));
        assert!(!vetoed_after(&ctx(&eval, 500 * MB), &full, 0.0));
    }

    #[test]
    fn uploads_count_only_near_the_builds_own_upload() {
        let job = build(Some(50 * MB));
        let later = backlog(0.0, &[(600.0, 100 * MB)]);
        let now = backlog(0.0, &[(0.0, 100 * MB)]);

        assert!(!vetoed_after(&ctx(&job, 0), &later, 60.0));
        assert!(vetoed_after(&ctx(&job, 0), &later, 600.0));
        assert!(vetoed_after(&ctx(&job, 0), &now, 60.0));
        assert!(!vetoed_after(&ctx(&job, 0), &now, 600.0));
    }

    #[test]
    fn a_storage_backlog_limit_of_zero_turns_the_veto_off() {
        let job = build(Some(50 * MB));
        let off = InstanceContext {
            storage_backlog_limit_secs: 0,
            ..backlog(500.0, &[(0.0, 500 * MB)])
        };

        assert!(!vetoed_after(&ctx(&job, 500 * MB), &off, 0.0));
    }

    #[test]
    fn a_build_waiting_ten_limits_starts_once_the_due_transfers_fit_the_limit() {
        let job = build(Some(50 * MB));
        let (fits, full) = (backlog(100.0, &[]), backlog(500.0, &[]));
        let waited = |secs: u64| JobContext {
            ready_at: gradient_types::now()
                - chrono::Duration::seconds(i64::try_from(secs).expect("small")),
            ..ctx(&job, 500 * MB)
        };

        let long = 120 * WAITED_LIMITS_UNTIL_OWN_TRANSFER_IS_IGNORED;
        assert!(vetoed_after(&waited(long - 1), &fits, 0.0));
        assert!(!vetoed_after(&waited(long), &fits, 0.0));
        assert!(vetoed_after(&waited(long), &full, 0.0));
    }
}
