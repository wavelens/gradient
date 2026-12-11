/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::{AttemptFailureReason, AttemptOutcome};
use gradient_wire::types::{BuildFailureKind, BuildMetrics};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Substitution {
    pub cache_available: bool,
    pub misses: i64,
    pub threshold: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureOutcome {
    Retry,
    RetryWithFewerCores,
    Permanent,
    Timeout,
    Requeue,
    Exhausted,
    Aborted,
    Canceled,
}

pub(crate) fn decide_failure_outcome(
    kind: BuildFailureKind,
    attempt: i32,
    max_attempts: u32,
    substitution: Substitution,
) -> FailureOutcome {
    let cache_available = substitution.cache_available;
    match kind {
        BuildFailureKind::Timeout => FailureOutcome::Timeout,
        BuildFailureKind::Permanent | BuildFailureKind::CacheFull => FailureOutcome::Permanent,
        BuildFailureKind::Aborted => FailureOutcome::Aborted,
        BuildFailureKind::Canceled => FailureOutcome::Canceled,
        BuildFailureKind::SubstituteUnavailable => requeue_or_exhaust(substitution),
        BuildFailureKind::InputsUnavailable
        | BuildFailureKind::Transient
        | BuildFailureKind::GuestBoot => {
            if (attempt + 1) < max_attempts as i32 {
                FailureOutcome::Retry
            } else if cache_available {
                requeue_or_exhaust(substitution)
            } else {
                FailureOutcome::Permanent
            }
        }
        BuildFailureKind::CorruptEvalCache => FailureOutcome::Permanent,
    }
}

/// Both re-queuing arms are recording the same reason and must read the same budget here.
/// A re-queue is deliberately not bumping the attempt counter.
/// Reading the budget on one arm only let a failing passthrough loop forever.
const fn requeue_or_exhaust(substitution: Substitution) -> FailureOutcome {
    if substitution.misses + 1 < substitution.threshold {
        FailureOutcome::Requeue
    } else {
        FailureOutcome::Exhausted
    }
}

pub(crate) const fn spends_substitute_budget(kind: BuildFailureKind) -> bool {
    matches!(
        kind,
        BuildFailureKind::SubstituteUnavailable
            | BuildFailureKind::InputsUnavailable
            | BuildFailureKind::Transient
    )
}

pub(crate) fn terminal_success_status(outputs_already_valid: bool) -> BuildStatus {
    if outputs_already_valid {
        BuildStatus::Substituted
    } else {
        BuildStatus::Completed
    }
}

pub(crate) fn terminal_success_outcome(outputs_already_valid: bool) -> AttemptOutcome {
    if outputs_already_valid {
        AttemptOutcome::Substituted
    } else {
        AttemptOutcome::Built
    }
}

/// A `Requeue` and its closing `Exhausted` always have the reason `SubstituteUnavailable`.
/// Only those rows count against the miss budget, the single stop of the re-queue loop.
pub(crate) fn attempt_reason_for(
    kind: BuildFailureKind,
    outcome: FailureOutcome,
    out_of_memory: bool,
) -> Option<AttemptFailureReason> {
    match outcome {
        FailureOutcome::Requeue | FailureOutcome::Exhausted => {
            Some(AttemptFailureReason::SubstituteUnavailable)
        }
        _ if out_of_memory => Some(AttemptFailureReason::Oom),
        _ => attempt_reason(kind),
    }
}

pub(crate) fn out_of_memory(kind: BuildFailureKind, metrics: Option<&BuildMetrics>) -> bool {
    matches!(
        kind,
        BuildFailureKind::Permanent | BuildFailureKind::Transient
    ) && metrics.is_some_and(|m| m.oom_killed)
}

pub(crate) const OUT_OF_MEMORY_AT_ONE_CORE: &str = "ran out of memory with 1 core";

/// A free retry needs fewer cores than every earlier kill. A worker ignoring the sent cores
/// would otherwise retry at the same count without end.
pub(crate) const fn out_of_memory_outcome(
    cores: Option<u32>,
    fewest_before: Option<u32>,
) -> Option<FailureOutcome> {
    match (cores, fewest_before) {
        (Some(0 | 1), _) => Some(FailureOutcome::Permanent),
        (Some(cores), Some(fewest)) if cores >= fewest => None,
        (Some(_), _) => Some(FailureOutcome::RetryWithFewerCores),
        (None, _) => None,
    }
}

pub(crate) const fn retried_as(kind: BuildFailureKind, out_of_memory: bool) -> BuildFailureKind {
    if out_of_memory {
        BuildFailureKind::Transient
    } else {
        kind
    }
}

pub(crate) fn attempt_reason(kind: BuildFailureKind) -> Option<AttemptFailureReason> {
    match kind {
        BuildFailureKind::SubstituteUnavailable => {
            Some(AttemptFailureReason::SubstituteUnavailable)
        }
        BuildFailureKind::InputsUnavailable => Some(AttemptFailureReason::InputsUnavailable),
        BuildFailureKind::Permanent => Some(AttemptFailureReason::BuilderNonzero),
        BuildFailureKind::CacheFull => Some(AttemptFailureReason::DiskFull),
        BuildFailureKind::Timeout => Some(AttemptFailureReason::WallClockTimeout),
        BuildFailureKind::Transient
        | BuildFailureKind::GuestBoot
        | BuildFailureKind::CorruptEvalCache
        | BuildFailureKind::Aborted
        | BuildFailureKind::Canceled => None,
    }
}

pub(crate) fn attempt_outcome(kind: BuildFailureKind) -> AttemptOutcome {
    match kind {
        BuildFailureKind::Aborted | BuildFailureKind::Canceled => AttemptOutcome::Aborted,
        _ => AttemptOutcome::Failed,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuildEnd {
    Built,
    Substituted,
    Failed,
}

/// A failed build is only joining the history when it ran out of memory. Its time and CPU are
/// partial, but its peak memory is what the scheduler must not repeat.
pub(crate) fn history_sample(metrics: Option<BuildMetrics>, end: BuildEnd) -> Option<BuildMetrics> {
    metrics.filter(|m| match end {
        BuildEnd::Built => true,
        BuildEnd::Substituted => false,
        BuildEnd::Failed => m.oom_killed,
    })
}

pub(crate) const MAX_WORKER_LOSSES: i64 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrphanedBuild {
    Requeue,
    Exhausted,
}

/// A build is losing its worker without any fault of its own, so the budget is wider than the
/// attempt budget. It still ends a build that takes every worker down with it.
pub(crate) const fn orphaned_build_outcome(losses: i64, budget: i64) -> OrphanedBuild {
    if losses >= budget {
        OrphanedBuild::Exhausted
    } else {
        OrphanedBuild::Requeue
    }
}

pub(crate) fn inputs_unavailable_circuit_open(prior_failures: i64, max_loops: u32) -> bool {
    prior_failures >= max_loops as i64
}

pub(crate) fn failure_log_entry(message: &str) -> String {
    format!(
        "\nerror: build failed: {}\n",
        gradient_util::http_base_url::remove_user_name_and_password_from_urls_in_error_text(
            message.trim()
        )
    )
}

pub(crate) fn retry_failed_eval(kind: BuildFailureKind, attempts: u64, max_attempts: u32) -> bool {
    kind == BuildFailureKind::Transient && attempts < u64::from(max_attempts)
}

pub fn retry_backoff_elapsed(
    attempt: i32,
    failed_at: chrono::NaiveDateTime,
    now: chrono::NaiveDateTime,
    base_secs: u64,
) -> bool {
    let shift = (attempt.max(1) - 1).min(16) as u32;
    let window = base_secs.saturating_mul(1u64 << shift);
    (now - failed_at).num_seconds() >= window as i64
}

pub(crate) fn strip_url_credentials_and_truncate_failure_message(error: &str) -> String {
    const MAX: usize = 8 * 1024;
    let error =
        gradient_util::http_base_url::remove_user_name_and_password_from_urls_in_error_text(error);
    if error.len() <= MAX {
        return error;
    }

    let end = (0..=MAX)
        .rev()
        .find(|&i| error.is_char_boundary(i))
        .unwrap_or(0);
    format!("{} [truncated]", &error[..end])
}

#[cfg(test)]
mod tests {
    fn sub(cache_available: bool, misses: i64) -> Substitution {
        Substitution {
            cache_available,
            misses,
            threshold: 2,
        }
    }
    use super::{
        BuildEnd, FailureOutcome, Substitution, attempt_outcome, attempt_reason,
        attempt_reason_for, decide_failure_outcome, failure_log_entry, history_sample,
        inputs_unavailable_circuit_open, out_of_memory, out_of_memory_outcome, retried_as,
        retry_backoff_elapsed, retry_failed_eval, spends_substitute_budget,
        strip_url_credentials_and_truncate_failure_message, terminal_success_outcome,
        terminal_success_status,
    };
    use gradient_entity::build::BuildStatus;
    use gradient_entity::build_attempt::{AttemptFailureReason, AttemptOutcome};
    use gradient_wire::types::{BuildFailureKind, BuildMetrics};

    #[test]
    fn history_keeps_real_builds_and_out_of_memory_failures_only() {
        let measured = BuildMetrics {
            peak_ram_mb: Some(512),
            ..Default::default()
        };
        let killed = BuildMetrics {
            oom_killed: true,
            ..measured.clone()
        };

        assert_eq!(
            history_sample(Some(measured.clone()), BuildEnd::Built),
            Some(measured.clone())
        );
        assert_eq!(
            history_sample(Some(measured.clone()), BuildEnd::Substituted),
            None
        );
        assert_eq!(history_sample(Some(measured), BuildEnd::Failed), None);
        assert_eq!(
            history_sample(Some(killed.clone()), BuildEnd::Failed),
            Some(killed)
        );
        assert_eq!(history_sample(None, BuildEnd::Built), None);
    }

    #[test]
    fn abort_is_not_a_deterministic_build_failure() {
        for attempt in [0, 1, 99] {
            assert_eq!(
                decide_failure_outcome(BuildFailureKind::Aborted, attempt, 3, sub(false, 0)),
                FailureOutcome::Aborted,
                "an abort is never a build verdict, at any attempt count"
            );
        }
        assert_eq!(
            attempt_outcome(BuildFailureKind::Aborted),
            AttemptOutcome::Aborted
        );
        assert_eq!(attempt_reason(BuildFailureKind::Aborted), None);
    }

    #[test]
    fn a_canceled_job_requeues_without_spending_the_attempt_or_substitution_budget() {
        for attempt in [0, 2, 99] {
            for misses in [0, 1, 7] {
                assert_eq!(
                    decide_failure_outcome(
                        BuildFailureKind::Canceled,
                        attempt,
                        3,
                        sub(true, misses)
                    ),
                    FailureOutcome::Canceled,
                    "attempt {attempt}, misses {misses}"
                );
            }
        }
        assert!(!spends_substitute_budget(BuildFailureKind::Canceled));
        assert_eq!(
            attempt_reason_for(BuildFailureKind::Canceled, FailureOutcome::Canceled, false),
            None,
            "no reason, so the attempt counts as no substitution miss"
        );
        assert_eq!(
            attempt_outcome(BuildFailureKind::Canceled),
            AttemptOutcome::Aborted
        );
    }

    #[test]
    fn only_a_real_builder_exit_records_builder_nonzero() {
        assert_eq!(
            attempt_reason(BuildFailureKind::Permanent),
            Some(AttemptFailureReason::BuilderNonzero)
        );
        assert_eq!(
            attempt_outcome(BuildFailureKind::Permanent),
            AttemptOutcome::Failed
        );
        for kind in [
            BuildFailureKind::Transient,
            BuildFailureKind::Timeout,
            BuildFailureKind::SubstituteUnavailable,
            BuildFailureKind::InputsUnavailable,
            BuildFailureKind::CorruptEvalCache,
            BuildFailureKind::Aborted,
            BuildFailureKind::Canceled,
            BuildFailureKind::CacheFull,
        ] {
            assert_ne!(
                attempt_reason(kind),
                Some(AttemptFailureReason::BuilderNonzero),
                "{kind:?} must not poison the shared build as a deterministic failure"
            );
        }
    }

    #[test]
    fn a_build_the_kernel_killed_for_memory_ran_out_of_memory_whatever_the_worker_reported() {
        let killed = BuildMetrics {
            oom_killed: true,
            ..Default::default()
        };
        for kind in [BuildFailureKind::Permanent, BuildFailureKind::Transient] {
            assert!(out_of_memory(kind, Some(&killed)), "{kind:?}");
            assert!(
                !out_of_memory(kind, Some(&BuildMetrics::default())),
                "{kind:?}"
            );
            assert!(!out_of_memory(kind, None), "{kind:?}");
        }
        for kind in [
            BuildFailureKind::Timeout,
            BuildFailureKind::Aborted,
            BuildFailureKind::Canceled,
            BuildFailureKind::SubstituteUnavailable,
            BuildFailureKind::InputsUnavailable,
            BuildFailureKind::CorruptEvalCache,
        ] {
            assert!(
                !out_of_memory(kind, Some(&killed)),
                "{kind:?} keeps its own verdict"
            );
        }
    }

    #[test]
    fn an_out_of_memory_kill_with_fewer_cores_than_before_retries_outside_the_budget() {
        assert_eq!(
            out_of_memory_outcome(Some(64), None),
            Some(FailureOutcome::RetryWithFewerCores)
        );
        assert_eq!(
            out_of_memory_outcome(Some(2), Some(3)),
            Some(FailureOutcome::RetryWithFewerCores)
        );
    }

    #[test]
    fn an_out_of_memory_kill_at_one_core_is_final() {
        assert_eq!(
            out_of_memory_outcome(Some(1), Some(2)),
            Some(FailureOutcome::Permanent)
        );
    }

    #[test]
    fn an_out_of_memory_kill_without_a_core_count_keeps_the_attempt_budget() {
        assert_eq!(out_of_memory_outcome(None, Some(64)), None);
    }

    #[test]
    fn a_kill_at_no_fewer_cores_than_before_keeps_the_attempt_budget() {
        assert_eq!(out_of_memory_outcome(Some(64), Some(64)), None);
        assert_eq!(out_of_memory_outcome(Some(64), Some(43)), None);
    }

    #[test]
    fn an_out_of_memory_kill_is_retried_until_the_attempt_budget_is_spent() {
        let kind = retried_as(BuildFailureKind::Permanent, true);
        for (attempt, outcome) in [
            (0, FailureOutcome::Retry),
            (1, FailureOutcome::Retry),
            (2, FailureOutcome::Permanent),
        ] {
            assert_eq!(
                decide_failure_outcome(kind, attempt, 3, sub(false, 0)),
                outcome,
                "attempt {attempt}"
            );
            assert_eq!(
                attempt_reason_for(kind, outcome, true),
                Some(AttemptFailureReason::Oom),
                "attempt {attempt}"
            );
        }
        assert_eq!(
            retried_as(BuildFailureKind::Permanent, false),
            BuildFailureKind::Permanent,
            "a builder exit with enough memory stays a verdict on the derivation"
        );
    }

    #[test]
    fn an_out_of_memory_substitution_still_counts_as_a_substitution_miss() {
        let kind = retried_as(BuildFailureKind::Transient, true);
        for outcome in [FailureOutcome::Requeue, FailureOutcome::Exhausted] {
            assert_eq!(
                attempt_reason_for(kind, outcome, true),
                Some(AttemptFailureReason::SubstituteUnavailable),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn permanent_is_terminal_regardless_of_attempt() {
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::Permanent, 0, 3, sub(false, 0)),
            FailureOutcome::Permanent
        );
    }

    #[test]
    fn a_full_cache_fails_at_once_as_disk_full() {
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::CacheFull, 0, 3, sub(true, 0)),
            FailureOutcome::Permanent
        );
        assert_eq!(
            attempt_reason(BuildFailureKind::CacheFull),
            Some(AttemptFailureReason::DiskFull)
        );
    }

    #[test]
    fn timeout_is_terminal() {
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::Timeout, 0, 3, sub(false, 0)),
            FailureOutcome::Timeout
        );
    }

    #[test]
    fn transient_retries_until_budget_then_permanent() {
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::Transient, 0, 3, sub(false, 0)),
            FailureOutcome::Retry
        );
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::Transient, 1, 3, sub(false, 0)),
            FailureOutcome::Retry
        );
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::Transient, 2, 3, sub(false, 0)),
            FailureOutcome::Permanent
        );
    }

    #[test]
    fn substitute_unavailable_requeues_penalty_free() {
        for attempt in [0, 5, 100] {
            assert_eq!(
                decide_failure_outcome(
                    BuildFailureKind::SubstituteUnavailable,
                    attempt,
                    3,
                    sub(true, 0)
                ),
                FailureOutcome::Requeue
            );
        }
    }

    #[test]
    fn a_substitute_miss_requeues_below_the_threshold_and_exhausts_at_it() {
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::SubstituteUnavailable, 0, 3, sub(true, 0)),
            FailureOutcome::Requeue
        );
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::SubstituteUnavailable, 0, 3, sub(true, 1)),
            FailureOutcome::Exhausted
        );
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::SubstituteUnavailable, 99, 3, sub(true, 5)),
            FailureOutcome::Exhausted
        );
    }

    #[test]
    fn a_transient_passthrough_requeue_is_bounded_by_the_same_budget() {
        for kind in [
            BuildFailureKind::Transient,
            BuildFailureKind::InputsUnavailable,
        ] {
            assert_eq!(
                decide_failure_outcome(kind, 2, 3, sub(true, 0)),
                FailureOutcome::Requeue,
                "{kind:?} must still get its first penalty-free re-queue"
            );
            assert_eq!(
                decide_failure_outcome(kind, 2, 3, sub(true, 1)),
                FailureOutcome::Exhausted,
                "{kind:?} re-queued past the budget"
            );
            assert_eq!(
                decide_failure_outcome(kind, 2, 3, sub(true, 5)),
                FailureOutcome::Exhausted,
                "{kind:?} re-queued past the budget"
            );
        }
    }

    #[test]
    fn exactly_the_kinds_that_can_requeue_spend_the_budget() {
        for kind in [
            BuildFailureKind::Transient,
            BuildFailureKind::InputsUnavailable,
            BuildFailureKind::SubstituteUnavailable,
        ] {
            assert!(spends_substitute_budget(kind), "{kind:?}");
            assert_eq!(
                decide_failure_outcome(kind, 99, 3, sub(true, 0)),
                FailureOutcome::Requeue,
                "{kind:?} cannot reach a re-queue at all"
            );
        }

        for kind in [
            BuildFailureKind::Permanent,
            BuildFailureKind::Timeout,
            BuildFailureKind::Aborted,
            BuildFailureKind::CorruptEvalCache,
        ] {
            assert!(!spends_substitute_budget(kind), "{kind:?}");
            assert!(
                !matches!(
                    decide_failure_outcome(kind, 99, 3, sub(true, 0)),
                    FailureOutcome::Requeue | FailureOutcome::Exhausted
                ),
                "{kind:?} re-queues against a budget nothing counts for it"
            );
        }
    }

    #[test]
    fn backoff_grows_per_attempt() {
        let t0 = chrono::NaiveDateTime::default();
        assert!(!retry_backoff_elapsed(
            1,
            t0,
            t0 + chrono::Duration::seconds(29),
            30
        ));
        assert!(retry_backoff_elapsed(
            1,
            t0,
            t0 + chrono::Duration::seconds(30),
            30
        ));
        assert!(!retry_backoff_elapsed(
            2,
            t0,
            t0 + chrono::Duration::seconds(59),
            30
        ));
        assert!(retry_backoff_elapsed(
            2,
            t0,
            t0 + chrono::Duration::seconds(60),
            30
        ));
    }

    #[test]
    fn inputs_unavailable_retries_like_transient_then_permanent() {
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::InputsUnavailable, 0, 3, sub(false, 0)),
            FailureOutcome::Retry
        );
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::InputsUnavailable, 1, 3, sub(false, 0)),
            FailureOutcome::Retry
        );
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::InputsUnavailable, 2, 3, sub(false, 0)),
            FailureOutcome::Permanent
        );
    }

    #[test]
    fn a_build_is_failed_once_it_lost_as_many_workers_in_a_row_as_the_budget() {
        use super::{OrphanedBuild, orphaned_build_outcome};
        assert_eq!(orphaned_build_outcome(0, 3), OrphanedBuild::Requeue);
        assert_eq!(orphaned_build_outcome(2, 3), OrphanedBuild::Requeue);
        assert_eq!(orphaned_build_outcome(3, 3), OrphanedBuild::Exhausted);
        assert_eq!(orphaned_build_outcome(40, 3), OrphanedBuild::Exhausted);
    }

    #[test]
    fn inputs_unavailable_circuit_opens_after_max_loops() {
        assert!(!inputs_unavailable_circuit_open(0, 3));
        assert!(!inputs_unavailable_circuit_open(1, 3));
        assert!(!inputs_unavailable_circuit_open(2, 3));
        assert!(inputs_unavailable_circuit_open(3, 3));
        assert!(inputs_unavailable_circuit_open(7, 3));
    }

    #[test]
    fn strip_url_credentials_and_truncate_failure_message_removes_presigned_s3_query_and_truncates_long_text()
     {
        let stored = strip_url_credentials_and_truncate_failure_message(
            "error sending request for url (https://s3.example.com/bucket/nars/a.nar.zst?X-Amz-Credential=AKIAEXAMPLE&X-Amz-Signature=secret-signature)",
        );
        assert_eq!(
            stored,
            "error sending request for url (https://s3.example.com/bucket/nars/a.nar.zst)"
        );
        let url_across_the_cut = format!(
            "{} https://s3.example.com/k?X-Amz-Credential=AKIAEXAMPLE&X-Amz-Signature=secret-signature {}",
            "x".repeat(8 * 1024 - 40),
            "y".repeat(1024)
        );
        let stored = strip_url_credentials_and_truncate_failure_message(&url_across_the_cut);
        assert!(stored.ends_with(" [truncated]"));
        assert!(!stored.contains("X-Amz"), "{stored}");
    }

    #[test]
    fn truncate_failure_message_bounds_long_input_on_char_boundary() {
        assert_eq!(
            strip_url_credentials_and_truncate_failure_message("short error"),
            "short error"
        );
        let long = "é".repeat(8 * 1024);
        let out = strip_url_credentials_and_truncate_failure_message(&long);
        assert!(out.len() <= 8 * 1024 + " [truncated]".len());
        assert!(out.ends_with(" [truncated]"));
        assert!(std::str::from_utf8(out.as_bytes()).is_ok());
    }

    #[test]
    fn an_exhausted_substitute_requeues_instead_of_failing_the_derivation() {
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::Transient, 2, 3, sub(true, 0)),
            FailureOutcome::Requeue
        );
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::Transient, 2, 3, sub(false, 0)),
            FailureOutcome::Permanent
        );
    }

    #[test]
    fn a_cache_available_shared_build_still_retries_before_its_budget_is_spent() {
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::Transient, 0, 3, sub(true, 0)),
            FailureOutcome::Retry
        );
        assert_eq!(
            decide_failure_outcome(BuildFailureKind::Transient, 1, 3, sub(true, 0)),
            FailureOutcome::Retry
        );
    }

    #[test]
    fn every_requeue_records_the_reason_its_miss_budget_counts() {
        for kind in [
            BuildFailureKind::Transient,
            BuildFailureKind::InputsUnavailable,
            BuildFailureKind::SubstituteUnavailable,
        ] {
            for outcome in [FailureOutcome::Requeue, FailureOutcome::Exhausted] {
                assert_eq!(
                    attempt_reason_for(kind, outcome, false),
                    Some(AttemptFailureReason::SubstituteUnavailable),
                    "{kind:?} as {outcome:?} recorded no counted reason"
                );
            }
        }
        assert_eq!(
            attempt_reason_for(
                BuildFailureKind::Permanent,
                FailureOutcome::Permanent,
                false
            ),
            attempt_reason(BuildFailureKind::Permanent)
        );
    }

    #[test]
    fn terminal_status_is_substituted_only_when_outputs_were_already_valid() {
        assert_eq!(terminal_success_status(true), BuildStatus::Substituted);
        assert_eq!(terminal_success_status(false), BuildStatus::Completed);
    }

    #[test]
    fn terminal_outcome_records_success_and_never_stays_running() {
        assert_eq!(terminal_success_outcome(true), AttemptOutcome::Substituted);
        assert_eq!(terminal_success_outcome(false), AttemptOutcome::Built);
        for already_valid in [true, false] {
            assert_ne!(
                terminal_success_outcome(already_valid),
                AttemptOutcome::Running
            );
            assert_ne!(
                terminal_success_outcome(already_valid),
                AttemptOutcome::Aborted
            );
        }
    }

    #[test]
    fn a_multi_line_failure_ends_the_log_without_a_trailing_marker() {
        let message = "hash mismatch in fixed-output derivation 'x.drv':\n  specified: sha256-A\n     got:    sha256-B\n";
        assert_eq!(
            failure_log_entry(message),
            "\nerror: build failed: hash mismatch in fixed-output derivation 'x.drv':\n  specified: sha256-A\n     got:    sha256-B\n"
        );
    }

    #[test]
    fn an_outage_requeues_an_evaluation_until_its_attempts_run_out() {
        assert!(retry_failed_eval(BuildFailureKind::Transient, 1, 3));
        assert!(retry_failed_eval(BuildFailureKind::Transient, 2, 3));
        assert!(!retry_failed_eval(BuildFailureKind::Transient, 3, 3));
        assert!(!retry_failed_eval(BuildFailureKind::Permanent, 1, 3));
    }
}
