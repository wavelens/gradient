/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;

use chrono::DateTime;
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::{AttemptFailureReason, AttemptOutcome};
use gradient_entity::dispatched_job::DispatchedJobOutcome;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{CacheId, EvaluationId};
use gradient_fixtures::shape::{Shape, build_assignment, shape};
use gradient_wire::types::{BuildFailureKind, BuildMetrics};
use sea_orm::{ActiveModelTrait, ConnectionTrait, IntoActiveModel};
use serde_json::json;

use super::{
    A, A_OUT, A2, A2_OUT, B, B_OUT, C, Case, D, I, I_OUT, NOTE_TRANSACTIONS, P, P_OUT, Q, Q_OUT, R,
    R_OUT, chain, chain_done, diamond, drv, nar, store_path, transactions_writing, with_attr,
    with_output, with_references,
};
use crate::messages::BuildClaimResult::{BuildAborted, Claimed};
use crate::messages::{
    BuildCompleted, BuildStart, FailedBuildDispatchReport, OrphanCause, SubstituteLog, Transition,
};
use crate::transition::find_worker_project_and_credentials_for_dispatched_job;

fn building(shape: Shape, path: &str) -> Shape {
    shape
        .derivation(path)
        .build_status(BuildStatus::Building)
        .attempt(AttemptOutcome::Running, None)
        .open_assignment()
}

#[tokio::test]
async fn t01_a_claim_moves_queued_to_building_with_a_running_attempt() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;
    let version = case.gv(e1).await;

    let assignment = case.assigned(e1, B, false).await;

    assert!(assignment.is_some(), "after 1: the claim of B is accepted");
    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.wanted),
        (BuildStatus::Building, true),
        "after 1: sb(B)"
    );
    assert_eq!(
        case.latest_attempt(B).await.outcome,
        AttemptOutcome::Running,
        "after 1: attempt(B, latest)"
    );
    assert!(case.gv(e1).await > version, "after 1: gv(E1) rose");
    assert_eq!(
        case.counters(e1).await,
        [2, 2, 0, 0, 1],
        "after 1: counters(E1)"
    );
    case.zero_drift("step 1").await;

    case.build_started(B).await;

    assert_eq!(
        case.status(B).await,
        BuildStatus::Building,
        "after 2: sb(B)"
    );
    assert_eq!(case.attempts(B).await.len(), 1, "after 2: attempts(B)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn t02_stored_output_does_not_make_build_fetchable_until_completion_report_queues_parent() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(chain(e1), B)).await;

    case.commit_nar(with_references(nar(B_OUT, "b"), &[(B_OUT, "b")]))
        .await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.fetchable, b.wanted),
        (BuildStatus::Building, false, true),
        "after 1: sb(B)"
    );
    assert!(
        case.output_stored(B, "out").await,
        "after 1: cached_path(output(B,out).hash) stored"
    );
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.blocking_deps),
        (BuildStatus::Created, 1),
        "after 1: sb(A)"
    );
    assert_eq!(
        case.counters(e1).await,
        [2, 2, 0, 0, 1],
        "after 1: counters(E1)"
    );
    case.zero_drift("step 1").await;

    case.build_completed(B).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.fetchable, b.wanted),
        (BuildStatus::Completed, true, false),
        "after 2: sb(B)"
    );
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.blocking_deps),
        (BuildStatus::Queued, 0),
        "after 2: sb(A)"
    );
    assert_eq!(
        case.counters(e1).await,
        [2, 1, 0, 1, 0],
        "after 2: counters(E1)"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn t19_a_completed_report_without_the_output_uploaded_to_the_store_becomes_a_transient_failure_scheduled_for_retry_that_names_the_store_path_and_leaves_the_referencing_evaluation_not_completed()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(
        chain_done(e1).evaluation_status(EvaluationStatus::Building),
        A,
    ))
    .await;
    let output = case.output_of(A, "out").await;
    let path = store_path(A_OUT, output.package.as_deref().unwrap_or_default());

    case.build_completed(A).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.attempt, a.wanted),
        (BuildStatus::FailedTransient, 1, true),
        "after 1: sb(A)"
    );
    let attempt = case.latest_attempt(A).await;
    assert_eq!(
        attempt.outcome,
        AttemptOutcome::Failed,
        "after 1: attempt(A, latest)"
    );
    let message = attempt.failure_message.unwrap_or_default();
    assert!(
        message.contains(&path),
        "after 1: attempt(A, latest).failure_message names {path}: {message}"
    );
    assert_ne!(
        case.evaluation_status(e1).await,
        EvaluationStatus::Completed,
        "after 1: evaluation(E1).status"
    );
    case.finish().await;
}

#[tokio::test]
async fn t03_a_transient_failure_stays_a_wanted_builder_and_requeues_only_after_the_backoff() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(chain(e1), B)).await;

    case.build_failed(B, BuildFailureKind::Transient, &[]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.wanted),
        (BuildStatus::FailedTransient, true),
        "after 1: sb(B)"
    );
    assert_eq!(
        case.latest_attempt(B).await.outcome,
        AttemptOutcome::Failed,
        "after 1: attempt(B, latest)"
    );
    assert!(case.sb(A).await.wanted, "after 1: sb(A).wanted");
    assert_eq!(
        case.counters(e1).await,
        [2, 2, 0, 0, 0],
        "after 1: counters(E1)"
    );
    case.zero_drift("step 1").await;

    let requeued = case.requeue().await;

    assert_eq!(requeued, 0, "after 2: result inside the backoff of B");
    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::FailedTransient,
        "after 2: sb(B)"
    );
    case.zero_drift("step 2").await;

    case.advance_clock(B).await;
    let requeued = case.requeue().await;

    assert_eq!(requeued, 1, "after 3: result past the backoff of B");
    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::Queued,
        "after 3: sb(B)"
    );
    assert_eq!(
        case.counters(e1).await,
        [2, 2, 0, 1, 0],
        "after 3: counters(E1)"
    );
    case.zero_drift("step 3").await;
    case.finish().await;
}

#[tokio::test]
async fn t04_a_permanent_failure_fails_the_dependents_and_the_evaluation() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(
        chain(e1).evaluation_status(EvaluationStatus::Building),
        B,
    ))
    .await;
    let version = case.gv(e1).await;

    case.build_failed(B, BuildFailureKind::Permanent, &[]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.wanted),
        (BuildStatus::FailedPermanent, false),
        "after 1: sb(B)"
    );
    let attempt = case.latest_attempt(B).await;
    assert_eq!(
        (attempt.outcome, attempt.failure_message.is_some()),
        (AttemptOutcome::Failed, true),
        "after 1: attempt(B, latest): {attempt:?}"
    );
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.wanted),
        (BuildStatus::DependencyFailed, false),
        "after 1: sb(A)"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Failed,
        "after 1: evaluation(E1)"
    );
    assert_eq!(
        case.counters(e1).await,
        [2, 0, 2, 0, 0],
        "after 1: counters(E1)"
    );
    assert!(case.gv(e1).await > version, "after 1: gv(E1) rose");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn t05_a_timeout_is_a_terminal_failure_and_spreads_like_a_permanent_failure() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(
        chain(e1).evaluation_status(EvaluationStatus::Building),
        B,
    ))
    .await;

    case.build_failed(B, BuildFailureKind::Timeout, &[]).await;

    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::FailedTimeout,
        "after 1: sb(B)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::DependencyFailed,
        "after 1: sb(A)"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Failed,
        "after 1: evaluation(E1)"
    );
    assert_eq!(
        case.counters(e1).await,
        [2, 0, 2, 0, 0],
        "after 1: counters(E1)"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn t06_inputs_unavailable_with_the_object_in_storage_deletes_nothing_and_retries() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(
        chain_done(e1).evaluation_status(EvaluationStatus::Building),
        A,
    ))
    .await;
    let stored = case
        .find_cached_path(B_OUT)
        .await
        .expect("cached_path(B_OUT) is seeded");
    case.store_object(&stored.nar_object_storage_key).await;

    case.build_failed(
        A,
        BuildFailureKind::InputsUnavailable,
        &[store_path(B_OUT, "b")],
    )
    .await;

    assert!(
        case.find_cached_path(B_OUT).await.is_some(),
        "after 1: cached_path(B_OUT) present"
    );
    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.fetchable),
        (BuildStatus::Completed, true),
        "after 1: sb(B)"
    );
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.blocking_deps, a.wanted),
        (BuildStatus::FailedTransient, 0, true),
        "after 1: sb(A)"
    );
    assert_eq!(
        case.counters(e1).await,
        [2, 1, 0, 0, 0],
        "after 1: counters(E1)"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn t07_inputs_unavailable_with_the_object_gone_drops_the_path_and_resets_the_producer() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(
        chain_done(e1).evaluation_status(EvaluationStatus::Building),
        A,
    ))
    .await;

    case.build_failed(
        A,
        BuildFailureKind::InputsUnavailable,
        &[store_path(B_OUT, "b")],
    )
    .await;

    assert!(
        case.find_cached_path(B_OUT).await.is_none(),
        "after 1: cached_path(B_OUT) gone"
    );
    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.fetchable, b.wanted),
        (BuildStatus::Queued, false, true),
        "after 1: sb(B)"
    );
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.blocking_deps),
        (BuildStatus::FailedTransient, 1),
        "after 1: sb(A)"
    );
    assert_eq!(
        case.counters(e1).await,
        [2, 2, 0, 1, 0],
        "after 1: counters(E1)"
    );
    case.zero_drift("step 1").await;

    case.advance_clock(A).await;
    case.requeue().await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.blocking_deps),
        (BuildStatus::Created, 1),
        "after 2: sb(A)"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn t15_requeue_thaws_permanently_failed_producer_and_evaluation_stays_building_until_both_complete()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(
        chain_done(e1).evaluation_status(EvaluationStatus::Building),
        A,
    ))
    .await;
    case.override_sb(B, |build| build.status = BuildStatus::FailedPermanent)
        .await;

    case.build_failed(
        A,
        BuildFailureKind::InputsUnavailable,
        &[store_path(B_OUT, "b")],
    )
    .await;
    case.close_assignment(A).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.wanted),
        (BuildStatus::Queued, true),
        "after 1: requeue thaws B to Queued and wanted"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::FailedTransient,
        "sb(A) is FailedTransient after 1."
    );
    assert!(
        case.counters(e1).await[1] > 0,
        "After 1: active builds still stay in E1's count."
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "E1 remains Building after 1"
    );
    case.zero_drift("step 1").await;

    case.assigned(e1, B, false)
        .await
        .expect("a worker claims B");
    case.build_started(B).await;
    case.build_output(B, false).await;
    case.commit_nar(with_references(nar(B_OUT, "b"), &[(B_OUT, "b")]))
        .await;
    case.build_completed(B).await;
    case.advance_clock(A).await;
    case.requeue().await;
    case.assigned(e1, A, false)
        .await
        .expect("a worker claims A");
    case.build_started(A).await;
    case.build_output(A, false).await;
    case.commit_nar(with_references(nar(A_OUT, "a"), &[(B_OUT, "b")]))
        .await;
    case.build_completed(A).await;

    assert_ne!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "E1 left Building after B and A complete."
    );
    case.finish().await;
}

#[tokio::test]
async fn t15b_inputs_unavailable_after_the_evaluation_is_aborted_thaws_the_producer_to_skipped_and_leaves_building()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(
        chain_done(e1).evaluation_status(EvaluationStatus::Building),
        A,
    ))
    .await;
    case.override_sb(B, |build| build.status = BuildStatus::Aborted)
        .await;

    case.abort_build(e1, A).await;
    case.build_failed(
        A,
        BuildFailureKind::InputsUnavailable,
        &[store_path(B_OUT, "b")],
    )
    .await;

    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::Skipped,
        "After 1: thaw of B against cancelled build A ends in Skipped"
    );
    assert_ne!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "After 1: E1 left Building"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn t17_late_permanent_worker_failure_after_evaluation_abort_keeps_build_aborted_and_sends_no_consumer_status_event()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(
        chain_done(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .build_status(BuildStatus::FailedTransient),
        B,
    ))
    .await;
    let consumer_shared_build_a_id = case.sb(A).await.id;

    case.set_evaluation_status(e1, EvaluationStatus::Aborted)
        .await;
    case.transition(Transition::AbortEvaluationSharedBuilds {
        evaluation: e1,
        hard: true,
    })
    .await;
    let mut build_status_event_receiver = case.ctx.events.subscribe();
    case.build_failed(B, BuildFailureKind::Permanent, &[]).await;

    let mut statuses_announced_for_consumer_shared_build_a_after_late_failure_report = Vec::new();
    while let Ok(envelope) = build_status_event_receiver.try_recv() {
        if let gradient_types::events::Event::BuildStatusChanged(changed) = &envelope.event
            && changed.derivation_build == consumer_shared_build_a_id
        {
            statuses_announced_for_consumer_shared_build_a_after_late_failure_report
                .push(changed.status);
        }
    }
    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::Aborted,
        "after 2: B is still Aborted"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::FailedTransient,
        "After 2: waiting consumer A still in FailedTransient state"
    );
    assert!(
        statuses_announced_for_consumer_shared_build_a_after_late_failure_report.is_empty(),
        "No status event for A after 2 rounds"
    );
    case.finish().await;
}

#[tokio::test]
async fn t18_late_permanent_failure_report_from_old_dispatch_after_thaw_keeps_build_queued_and_second_evaluation_consumer_status()
 {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        chain(e1)
            .evaluation_status(EvaluationStatus::Building)
            .evaluation(e2),
    )
    .await;
    let dispatch_row_id_for_evaluation_before_abort = case
        .assigned(e1, B, false)
        .await
        .expect("Tests allow Assigned(E1, B).");
    case.build_started(B).await;

    case.set_evaluation_status(e1, EvaluationStatus::Aborted)
        .await;
    case.transition(Transition::AbortEvaluationSharedBuilds {
        evaluation: e1,
        hard: true,
    })
    .await;

    let e2_walk_batch = case
        .tasked(
            e2,
            vec![with_attr(with_output(drv(A2, &[B]), A2_OUT), "pkg.a2")],
        )
        .await;
    case.walk(e2_walk_batch).await;
    case.upstream_probed(&[A2]).await;
    assert_eq!(
        case.status(B).await,
        BuildStatus::Queued,
        "After 3: B Queued again for E2"
    );
    let a2_build_status_before_late_failure_report = case.status(A2).await;

    case.transition(Transition::BuildFailed {
        shared_build: case.sb(B).await.id,
        error: String::new(),
        log_banner: String::new(),
        kind: BuildFailureKind::Permanent,
        missing_paths: Vec::new(),
        dispatch_that_reported_failure: Some(FailedBuildDispatchReport {
            dispatched_job: dispatch_row_id_for_evaluation_before_abort,
            received_at: gradient_types::now(),
            outcome: DispatchedJobOutcome::Failed,
            substitute: false,
            build_context: serde_json::json!({}),
            metrics: None,
            max_memory_mb: None,
        }),
    })
    .await;

    assert_eq!(
        case.status(B).await,
        BuildStatus::Queued,
        "After 4: B can stay in Queued due to a late failure report from the old dispatch."
    );
    assert_eq!(
        case.status(A2).await,
        a2_build_status_before_late_failure_report,
        "Consumer A2 in E2 is still Created after step 4."
    );
    case.finish().await;
}

#[tokio::test]
async fn failed_build_closes_dispatched_job() {
    let e1 = EvaluationId::now_v7();
    for (kind, outcome) in [
        (BuildFailureKind::Permanent, DispatchedJobOutcome::Failed),
        (BuildFailureKind::Canceled, DispatchedJobOutcome::Abandoned),
    ] {
        let case = Case::start(chain(e1).evaluation_status(EvaluationStatus::Building)).await;
        let dispatched_job = case
            .assigned(e1, B, false)
            .await
            .expect("the claim of B is accepted");
        case.build_started(B).await;
        let received_at = DateTime::from_timestamp(1_700_000_000, 0)
            .unwrap()
            .naive_utc();

        case.transition(Transition::BuildFailed {
            shared_build: case.sb(B).await.id,
            error: "the builder exited with code 1".into(),
            log_banner: String::new(),
            kind,
            missing_paths: Vec::new(),
            dispatch_that_reported_failure: Some(FailedBuildDispatchReport {
                dispatched_job,
                received_at,
                outcome,
                substitute: false,
                build_context: json!({}),
                metrics: None,
                max_memory_mb: None,
            }),
        })
        .await;

        let rows = case
            .db
            .rows::<gradient_entity::dispatched_job::Entity>()
            .await;
        let closed: Vec<_> = rows
            .iter()
            .filter(|row| row.id == dispatched_job)
            .map(|row| (row.finished_at, row.outcome))
            .collect();
        assert_eq!(closed, [(Some(received_at), Some(outcome))], "{kind:?}");
        case.finish().await;
    }
}

#[tokio::test]
async fn t08_the_fourth_inputs_unavailable_fails_the_build_permanently_without_a_self_heal() {
    let e1 = EvaluationId::now_v7();
    let unavailable = Some(AttemptFailureReason::InputsUnavailable);
    let case = Case::start(
        chain_done(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Failed, unavailable)
            .attempt(AttemptOutcome::Failed, unavailable)
            .attempt(AttemptOutcome::Failed, unavailable)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment(),
    )
    .await;

    case.build_failed(
        A,
        BuildFailureKind::InputsUnavailable,
        &[store_path(B_OUT, "b")],
    )
    .await;

    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::FailedPermanent,
        "after 1: sb(A)"
    );
    assert!(
        case.find_cached_path(B_OUT).await.is_some(),
        "after 1: cached_path(B_OUT) present, no self-heal"
    );
    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::Completed,
        "after 1: sb(B)"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Failed,
        "after 1: evaluation(E1)"
    );
    assert_eq!(
        case.counters(e1).await,
        [2, 0, 1, 0, 0],
        "after 1: counters(E1)"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn last_allowed_attempt_inputs_unavailable_ends_build_with_final_failed_status_and_keeps_referenced_uploaded_output()
 {
    let (e1, e2, unread_cache) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        CacheId::now_v7(),
    );
    let unavailable = Some(AttemptFailureReason::InputsUnavailable);
    let case = Case::start(
        chain_done(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .build_status(BuildStatus::Building)
            .shared_build_option(|b| b.attempt = 2)
            .attempt(AttemptOutcome::Failed, unavailable)
            .attempt(AttemptOutcome::Failed, unavailable)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment()
            .evaluation(e2)
            .evaluation_status(EvaluationStatus::Completed)
            .into_cache(unread_cache)
            .cached_path(R_OUT, "r")
            .mark_uploaded_by_user(),
    )
    .await;
    assert_eq!(case.sb(A).await.attempt, 2, "seed: sb(A).attempt");
    let upload = case
        .find_cached_path(R_OUT)
        .await
        .expect("cached_path(R_OUT) is seeded");
    case.store_object(&upload.nar_object_storage_key).await;

    case.build_failed(
        A,
        BuildFailureKind::InputsUnavailable,
        &[store_path(R_OUT, "r")],
    )
    .await;

    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::FailedPermanent,
        "after 1: sb(A)"
    );
    assert_eq!(
        case.latest_attempt(A).await.reason,
        unavailable,
        "after 1: latest attempt(A).reason"
    );
    assert!(
        case.find_cached_path(R_OUT).await.is_some(),
        "after 1: cached_path(R_OUT) present"
    );
    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::Completed,
        "after 1: sb(B)"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Failed,
        "after 1: evaluation(E1)"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn t07b_inputs_unavailable_retires_only_the_content_variant_whose_object_is_gone() {
    use gradient_entity::cached_path::{Column as CCachedPath, Entity as ECachedPath};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(
        chain_done(e1).evaluation_status(EvaluationStatus::Building),
        A,
    ))
    .await;
    let present_key = format!("{B_OUT}-presentc0ntent");
    case.sql(&format!(
        "INSERT INTO cached_path (id, hash, nar_object_storage_key, package, file_hash, file_size, \
             nar_size, nar_hash, debug_info_indexed, server_computed_hashes_and_sizes, \
             created_at) \
         SELECT uuidv7(), hash, '{present_key}', package, 'sha256:other', file_size, nar_size, \
             'sha256:othernar', false, true, created_at \
         FROM cached_path WHERE hash = '{B_OUT}';"
    ))
    .await;
    case.store_object(&present_key).await;

    case.build_failed(
        A,
        BuildFailureKind::InputsUnavailable,
        &[store_path(B_OUT, "b")],
    )
    .await;

    let kept: Vec<String> = ECachedPath::find()
        .filter(CCachedPath::Hash.eq(B_OUT))
        .all(&case.db.connection())
        .await
        .expect("the stored contents are read")
        .into_iter()
        .map(|row| row.nar_object_storage_key)
        .collect();
    assert_eq!(
        kept,
        vec![present_key],
        "after 1: cached_path(B_OUT) keeps only the variant with an object"
    );
    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.fetchable),
        (BuildStatus::Completed, true),
        "after 1: sb(B)"
    );
    case.finish().await;
}

#[tokio::test]
async fn t09_a_lost_worker_closes_only_the_running_attempt_and_requeues_only_building_rows() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        diamond(e1)
            .derivation(D)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Failed, None)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment(),
    )
    .await;

    case.builds_lost(&[D, C], OrphanCause::WorkerLost).await;

    assert_eq!(
        case.attempt(D, 1).await.outcome,
        AttemptOutcome::Failed,
        "after 1: attempt(D, 1)"
    );
    let closed = case.attempt(D, 2).await;
    assert_eq!(
        (closed.outcome, closed.reason),
        (
            AttemptOutcome::Aborted,
            Some(AttemptFailureReason::WorkerLost)
        ),
        "after 1: attempt(D, 2)"
    );
    assert_eq!(
        case.sb(D).await.status,
        BuildStatus::Queued,
        "after 1: sb(D)"
    );
    assert_eq!(
        case.sb(C).await.status,
        BuildStatus::Created,
        "after 1: sb(C)"
    );
    assert_eq!(
        case.counters(e1).await,
        [4, 4, 0, 1, 0],
        "after 1: counters(E1)"
    );
    case.zero_drift("step 1").await;
    let (rows, version) = (case.rows().await, case.gv(e1).await);

    case.builds_lost(&[D], OrphanCause::WorkerLost).await;

    assert_eq!(case.rows().await, rows, "after 2: nothing changes");
    assert_eq!(case.gv(e1).await, version, "after 2: gv(E1)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn t10_a_build_lost_with_its_worker_goes_to_created_when_its_conditions_regressed() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(chain_done(e1), A)).await;

    case.report_missing_nar_of_every_content_variant(B_OUT)
        .await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.blocking_deps),
        (BuildStatus::Building, 1),
        "after 1: sb(A)"
    );
    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::Queued,
        "after 1: sb(B)"
    );
    case.zero_drift("step 1").await;

    case.builds_lost(&[A], OrphanCause::WorkerLost).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.blocking_deps),
        (BuildStatus::Created, 1),
        "after 2: sb(A)"
    );
    let closed = case.latest_attempt(A).await;
    assert_eq!(
        (closed.outcome, closed.reason),
        (
            AttemptOutcome::Aborted,
            Some(AttemptFailureReason::WorkerLost)
        ),
        "after 2: attempt(A, latest)"
    );
    assert_eq!(
        case.counters(e1).await,
        [2, 2, 0, 1, 0],
        "after 2: counters(E1)"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn t12_worker_failure_report_after_build_regressed_from_queued_to_created_closes_one_attempt_and_latest_attempt_has_message()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        chain_done(e1)
            .derivation(A)
            .attempt(AttemptOutcome::Failed, None),
    )
    .await;
    let dispatched_job_id = case
        .assigned(e1, A, false)
        .await
        .expect("Assigned(E1, A) is accepted");

    case.override_sb(A, |a| a.status = BuildStatus::Created)
        .await;
    case.build_started(A).await;

    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Created,
        "after 2: the Building update of sb(A) is dropped"
    );

    let dispatch_worker_failure_message = "the builder of A exited with code 1";
    case.transition(Transition::BuildFailed {
        shared_build: case.sb(A).await.id,
        error: dispatch_worker_failure_message.into(),
        log_banner: String::new(),
        kind: BuildFailureKind::Transient,
        missing_paths: Vec::new(),
        dispatch_that_reported_failure: Some(FailedBuildDispatchReport {
            dispatched_job: dispatched_job_id,
            received_at: gradient_types::now(),
            outcome: DispatchedJobOutcome::Failed,
            substitute: false,
            build_context: serde_json::json!({}),
            metrics: None,
            max_memory_mb: None,
        }),
    })
    .await;

    let dispatch_attempt_rows: Vec<_> = case
        .attempts(A)
        .await
        .into_iter()
        .filter(|attempt| attempt.dispatched_job == Some(dispatched_job_id))
        .collect();
    assert_eq!(
        dispatch_attempt_rows
            .iter()
            .map(|attempt| (
                attempt.outcome,
                attempt.failure_message.as_deref(),
                attempt.build_finished_at.is_some()
            ))
            .collect::<Vec<_>>(),
        [(
            AttemptOutcome::Failed,
            Some(dispatch_worker_failure_message),
            true
        )],
        "after 3: one closed attempt of this dispatch with the reported reason"
    );
    assert_eq!(
        case.latest_attempt(A).await.failure_message.as_deref(),
        Some(dispatch_worker_failure_message),
        "after 3: the user reads the reason of this failure"
    );
    case.finish().await;
}

#[tokio::test]
async fn t13_prioritize_sets_the_flag_on_the_build_or_lifts_the_evaluation_and_its_builds() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;

    case.prioritize_build(B).await;

    assert!(case.sb(B).await.prioritized, "after 1: sb(B).prioritized");
    assert!(!case.sb(A).await.prioritized, "after 1: sb(A).prioritized");
    case.zero_drift("step 1").await;

    case.transition(Transition::PrioritizeEvaluation { evaluation: e1 })
        .await;

    assert!(
        case.evaluation(e1).await.prioritized,
        "after 2: evaluation(E1).prioritized"
    );
    let a = case.sb(A).await;
    assert!(!a.prioritized, "after 2: sb(A).prioritized stays unset");
    let lifted =
        gradient_db::scheduling::priority::shared_builds_with_qos(&case.ctx.worker_db, &[a.id])
            .await
            .expect("the priority read runs");
    assert!(lifted.contains(&a.id), "after 2: A is lifted through E1");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn t14_requeue_imports_thaws_the_failed_closure_except_reproducible_builder_failures() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Failed)
            .derivation(I)
            .inputs_recorded()
            .entry_point("pkg.i")
            .job()
            .probed()
            .drv_cached()
            .output(I_OUT)
            .ifd()
            .depends_on(P)
            .depends_on(Q)
            .build_status(BuildStatus::DependencyFailed)
            .derivation(P)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(P_OUT)
            .build_status(BuildStatus::FailedPermanent)
            .attempt(
                AttemptOutcome::Failed,
                Some(AttemptFailureReason::NotEnoughResources),
            )
            .derivation(Q)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(Q_OUT)
            .build_status(BuildStatus::DependencyFailed)
            .depends_on(R)
            .derivation(R)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(R_OUT)
            .build_status(BuildStatus::FailedPermanent)
            .attempt(
                AttemptOutcome::Failed,
                Some(AttemptFailureReason::BuilderNonzero),
            ),
    )
    .await;

    case.requeue_imports(e1, &[I]).await;

    let p = case.sb(P).await;
    assert_eq!(
        (p.status, p.attempt, p.probed, p.wanted),
        (BuildStatus::Skipped, 1, true, false),
        "after 1: sb(P)"
    );
    assert_eq!(
        case.sb(I).await.status,
        BuildStatus::DependencyFailed,
        "after 1: sb(I)"
    );
    assert_eq!(
        case.sb(Q).await.status,
        BuildStatus::DependencyFailed,
        "after 1: sb(Q)"
    );
    assert_eq!(
        case.sb(R).await.status,
        BuildStatus::FailedPermanent,
        "after 1: sb(R)"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Failed,
        "after 1: evaluation(E1)"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

const SECOND_WORKER_ID_FOR_SECOND_DISPATCHED_JOB: &str = "w-second";
const CORE_BUILD_KILL_STEPS: [u32; 6] = [8, 6, 4, 3, 2, 1];

#[tokio::test]
async fn t11_report_sender_from_named_dispatched_job_or_none() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(
        chain(e1).evaluation_status(EvaluationStatus::Building),
        B,
    ))
    .await;
    let project = case.db.project_of(e1).await;
    let mut second_worker_job_row = build_assignment(
        e1,
        project,
        case.db.task_of(e1).await,
        case.sb(B).await.id,
        gradient_types::now(),
    );
    second_worker_job_row.worker_id = SECOND_WORKER_ID_FOR_SECOND_DISPATCHED_JOB.into();
    second_worker_job_row.finished_at = Some(gradient_types::now());
    let other_worker_second_dispatched_job_id = second_worker_job_row
        .into_active_model()
        .insert(&case.db.connection())
        .await
        .expect("the dispatch row is written")
        .id;

    assert_eq!(
        find_worker_project_and_credentials_for_dispatched_job(
            &case.ctx,
            Some(other_worker_second_dispatched_job_id)
        )
        .await
        .ok()
        .flatten()
        .map(|sender| (sender.worker_id, sender.project)),
        Some((
            SECOND_WORKER_ID_FOR_SECOND_DISPATCHED_JOB.to_owned(),
            project
        )),
        "The report identity comes from the dispatched job, not from the latest build attempt."
    );
    assert!(
        find_worker_project_and_credentials_for_dispatched_job(&case.ctx, None)
            .await
            .ok()
            .flatten()
            .is_none(),
        "Reports with no dispatched job return no sender. No worker and no project."
    );
    case.finish().await;
}

#[tokio::test]
async fn two_projects_alternate_dispatch_of_one_shared_build_each_killed_out_of_memory_at_its_next_lower_core_step_fails_permanently_after_eleven_dispatches_and_is_never_requeued()
 {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(chain(e1).evaluation(e2)).await;
    let second_alternating_project_id = case.db.project_of(e2).await;
    let alternating_evaluation_and_project_id_pairs = [
        (e1, case.db.project_of(e1).await),
        (e2, second_alternating_project_id),
    ];
    let max_build_attempts = usize::try_from(case.ctx.config.build.max_attempts.get())
        .expect("The maximum attempt count can fit in usize.");
    let mut next_core_step_index = [0_usize; 2];
    let mut dispatches_sent_until_shared_build_ended = 0_usize;

    while case.sb(B).await.status != BuildStatus::FailedPermanent {
        assert!(
            dispatches_sent_until_shared_build_ended
                < alternating_evaluation_and_project_id_pairs.len() * CORE_BUILD_KILL_STEPS.len()
                    + max_build_attempts,
            "After {} dispatches: out-of-memory retry loop does not end",
            dispatches_sent_until_shared_build_ended
        );
        let shared_build_turn_project_index = dispatches_sent_until_shared_build_ended
            % alternating_evaluation_and_project_id_pairs.len();
        let (evaluation, project) =
            alternating_evaluation_and_project_id_pairs[shared_build_turn_project_index];
        let core_count_reported_at_oom_kill = CORE_BUILD_KILL_STEPS[next_core_step_index
            [shared_build_turn_project_index]
            .min(CORE_BUILD_KILL_STEPS.len() - 1)];
        next_core_step_index[shared_build_turn_project_index] += 1;
        let dispatched_job = gradient_entity::dispatched_job::Model {
            finished_at: Some(gradient_types::now()),
            ..build_assignment(
                evaluation,
                project,
                case.db.task_of(evaluation).await,
                case.sb(B).await.id,
                gradient_types::now(),
            )
        }
        .into_active_model()
        .insert(&case.db.connection())
        .await
        .expect("the dispatch row is written")
        .id;
        case.transition(Transition::BuildFailed {
            shared_build: case.sb(B).await.id,
            error: "oom".into(),
            log_banner: String::new(),
            kind: BuildFailureKind::Transient,
            missing_paths: Vec::new(),
            dispatch_that_reported_failure: Some(FailedBuildDispatchReport {
                dispatched_job,
                received_at: gradient_types::now(),
                outcome: DispatchedJobOutcome::Failed,
                substitute: false,
                build_context: serde_json::json!({}),
                metrics: Some(BuildMetrics {
                    oom_killed: true,
                    peak_ram_mb: Some(100_000),
                    build_cores: Some(core_count_reported_at_oom_kill),
                    ..Default::default()
                }),
                max_memory_mb: None,
            }),
        })
        .await;
        case.requeue().await;
        dispatches_sent_until_shared_build_ended += 1;
    }

    assert_eq!(
        dispatches_sent_until_shared_build_ended, 11,
        "two projects that alternate on one shared build end it after their core steps, within projects times core steps plus the attempt limit"
    );
    case.finish().await;
}

#[tokio::test]
async fn memory_killed_build_retry_shows_in_failure_and_log() {
    let e1 = EvaluationId::now_v7();
    for (cores, best_worker_mb, status, next) in [
        (
            1,
            Some(12_000),
            BuildStatus::FailedTransient,
            "waiting for a worker with at least 3300 MB of free memory",
        ),
        (
            2,
            Some(2_581),
            BuildStatus::FailedTransient,
            "trying again with fewer cores because no available worker has more memory",
        ),
        (
            1,
            Some(2_581),
            BuildStatus::FailedPermanent,
            "no available worker can give the build more memory",
        ),
    ] {
        let case = Case::start(chain(e1)).await;
        let dispatched_job = case
            .assigned(e1, B, false)
            .await
            .expect("the claim of B is accepted");
        case.db
            .connection()
            .execute_unprepared(&format!(
                "UPDATE dispatched_job SET worker_context = jsonb_build_object($$ram_total_mb$$, 3000, $$ram_available_mb$$, 2581) WHERE id = $${dispatched_job}$$"
            ))
            .await
            .expect("the RAM of the worker is written");
        case.build_started(B).await;

        case.transition(Transition::BuildFailed {
            shared_build: case.sb(B).await.id,
            error: "the builder was killed".into(),
            log_banner: "the builder was killed".into(),
            kind: BuildFailureKind::Permanent,
            missing_paths: Vec::new(),
            dispatch_that_reported_failure: Some(FailedBuildDispatchReport {
                dispatched_job,
                received_at: gradient_types::now(),
                outcome: DispatchedJobOutcome::Failed,
                substitute: false,
                build_context: json!({}),
                metrics: Some(BuildMetrics {
                    oom_killed: true,
                    peak_ram_mb: Some(1_936),
                    build_cores: Some(cores),
                    ..Default::default()
                }),
                max_memory_mb: best_worker_mb,
            }),
        })
        .await;

        let unit = if cores == 1 { "core" } else { "cores" };
        let message = format!("out of memory at 1936 MB on {cores} {unit}, {next}");
        let attempt = case.latest_attempt(B).await;
        let shared = case.sb(B).await;
        assert_eq!(
            (
                shared.status,
                shared.attempt,
                attempt.reason,
                attempt.failure_message.as_deref()
            ),
            (
                status,
                0,
                Some(AttemptFailureReason::Oom),
                Some(message.as_str())
            )
        );
        let logs = &case.ctx.storage.log_storage;
        let log = [
            logs.read(attempt.id).await.unwrap_or_default(),
            logs.read_inline(attempt.id).await.unwrap_or_default(),
        ]
        .concat();
        assert!(
            log.contains(&format!("the builder was killed\n{message}")),
            "{log:?}"
        );
        case.finish().await;
    }
}

#[tokio::test]
async fn t20_attempt_one_reports_substituted_but_storage_lacks_the_outputs_fails_transiently_then_attempt_two_builds_and_the_build_completes()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;

    case.assigned(e1, B, false).await;
    case.build_started(B).await;
    case.build_output(B, true).await;
    case.build_completed(B).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.substituted),
        (BuildStatus::FailedTransient, true),
        "after 1: sb(B)"
    );
    case.zero_drift("step 1").await;

    case.advance_clock(B).await;
    case.requeue().await;
    case.assigned(e1, B, false).await;
    case.build_started(B).await;
    case.build_output(B, false).await;
    case.commit_nar(with_references(nar(B_OUT, "b"), &[(B_OUT, "b")]))
        .await;
    case.build_completed(B).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.substituted),
        (BuildStatus::Completed, false),
        "after 2: sb(B)"
    );
    let outcomes: Vec<AttemptOutcome> = case
        .attempts(B)
        .await
        .into_iter()
        .map(|attempt| attempt.outcome)
        .collect();
    assert_eq!(
        outcomes,
        vec![AttemptOutcome::Failed, AttemptOutcome::Built],
        "after 2: attempts(B).outcome"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

fn three_queued_leaf_builds(evaluation: EvaluationId) -> Shape {
    [
        (P, P_OUT, "pkg.p"),
        (Q, Q_OUT, "pkg.q"),
        (R, R_OUT, "pkg.r"),
    ]
    .into_iter()
    .fold(
        shape().evaluation(evaluation),
        |shape, (path, output, attr)| {
            shape
                .derivation(path)
                .inputs_recorded()
                .entry_point(attr)
                .job()
                .probed()
                .drv_cached()
                .output(output)
                .build_status(BuildStatus::Queued)
        },
    )
}

#[tokio::test]
async fn a_claim_batch_is_one_writer_transaction_and_an_abort_before_it_wins() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(three_queued_leaf_builds(e1)).await;
    case.sql(NOTE_TRANSACTIONS).await;
    case.abort_build(e1, R).await;
    let distinct_transactions_writing_dispatch_rows = async || {
        transactions_writing(&case, "dispatched_job")
            .await
            .into_iter()
            .collect::<BTreeSet<_>>()
            .len()
    };
    let before = distinct_transactions_writing_dispatch_rows().await;
    let claimed = case.ids(&[P, Q]).await;
    let claimed_list = claimed
        .iter()
        .map(|id| format!("'{id}'"))
        .collect::<Vec<_>>();
    case.sql(&format!(
        "DELETE FROM build_job WHERE derivation IN ({})",
        claimed_list.join(", ")
    ))
    .await;
    let memory = &case.ctx.memory;
    memory.startable_set.take();
    memory
        .dependency_output_publish_requests
        .drain_pending_requests();

    let results = case.claim_batch(&[P, Q, R]).await;

    assert_eq!(results, [Claimed, Claimed, BuildAborted]);
    assert_eq!(
        distinct_transactions_writing_dispatch_rows().await,
        before + 1
    );
    assert_eq!(case.status(P).await, BuildStatus::Building);
    assert_eq!(case.status(R).await, BuildStatus::Aborted);
    assert!(case.latest_attempt(P).await.dispatched_job.is_some());
    assert!(case.open_assignment(R).await.is_none());
    let left_startable_set: BTreeSet<_> = memory.startable_set.take().left.into_iter().collect();
    assert_eq!(left_startable_set, claimed);
    let signature_sweep = memory
        .dependency_output_publish_requests
        .drain_pending_requests();
    assert!(claimed.iter().all(|derivation| {
        signature_sweep
            .parent_build_derivation_ids_to_check_for_dependency_outputs_to_sign
            .contains(derivation)
    }));
    case.zero_drift("after the claim").await;
    case.finish().await;
}

#[tokio::test]
async fn requeue_only_needed_without_open_deps() {
    let case = Case::start(three_queued_leaf_builds(EvaluationId::now_v7())).await;
    case.override_sb(Q, |build| build.blocking_deps = 1).await;
    case.override_sb(R, |build| build.wanted = false).await;
    let mut shared_builds = Vec::new();
    for path in [P, Q, R] {
        shared_builds.push(case.sb(path).await.id);
    }
    case.ctx.memory.startable_set.take();

    case.transition(Transition::OrphanedBuilds {
        shared_builds,
        cause: OrphanCause::WorkerLost,
        observed_peak_ram_mb: Default::default(),
    })
    .await;

    let moves = case.ctx.memory.startable_set.take();
    assert_eq!(
        moves.entered.into_iter().collect::<BTreeSet<_>>(),
        case.ids(&[P]).await
    );
    assert_eq!(
        moves.left.into_iter().collect::<BTreeSet<_>>(),
        case.ids(&[Q, R]).await
    );
    case.finish_with_drift().await;
}

#[tokio::test]
async fn t21_build_job_abort_of_a_failed_evaluation_aborts_its_builds_and_keeps_builds_another_evaluation_wants()
 {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        chain(e1)
            .evaluation_status(EvaluationStatus::Building)
            .evaluation(e2)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(B)
            .entry_point("pkg.b")
            .job(),
    )
    .await;

    case.transition(Transition::AbortEvaluationBuildJobs { evaluation: e1 })
        .await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Created,
        "after 1: a running evaluation keeps its builds"
    );

    case.set_evaluation_status(e1, EvaluationStatus::Failed)
        .await;
    case.transition(Transition::AbortEvaluationBuildJobs { evaluation: e1 })
        .await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.wanted),
        (BuildStatus::Aborted, false),
        "after 2: sb(A)"
    );
    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.wanted),
        (BuildStatus::Queued, true),
        "after 2: sb(B) stays queued for E2"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn a_building_update_writes_the_attempt_context_and_changes_no_status() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;
    let dispatch = case.assigned(e1, B, false).await.unwrap();
    let updated_at = case.sb(B).await.updated_at;

    case.graph.queue_build_context(BuildStart {
        dispatched_job: dispatch,
        substitute: true,
        build_context: json!({"k": 1}),
    });
    case.flush().await;

    let attempt = case.latest_attempt(B).await;
    assert_eq!(
        (attempt.substitute, attempt.build_context),
        (true, json!({"k": 1}))
    );
    assert_eq!(case.status(B).await, BuildStatus::Building);
    assert_eq!(case.sb(B).await.updated_at, updated_at);
    assert_eq!(case.attempts(B).await.len(), 1);
    case.finish().await;
}

const NOTE_DISPATCHED_JOB_UPDATES: &str = "
    CREATE TRIGGER note_dispatched_job_update AFTER UPDATE ON dispatched_job
        FOR EACH ROW EXECUTE FUNCTION note_transaction('dispatched_job_update');
";

fn building_with_output(shape: Shape, path: &str, output: &str) -> Shape {
    shape
        .derivation(path)
        .inputs_recorded()
        .job()
        .probed()
        .drv_cached()
        .output(output)
        .build_status(BuildStatus::Building)
        .attempt(AttemptOutcome::Running, None)
        .open_assignment()
}

#[tokio::test]
async fn a_build_with_nothing_to_upload_completes_on_job_completed() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1).cached_output(B)).await;
    case.assigned(e1, B, false)
        .await
        .expect("the claim of B is accepted");

    case.build_completed(B).await;

    assert_eq!(case.status(B).await, BuildStatus::Completed);
    assert!(case.open_assignment(B).await.is_none());
    assert_eq!(case.status(A).await, BuildStatus::Queued);
    case.zero_drift("after the report").await;
    case.finish().await;
}

#[tokio::test]
async fn job_completed_with_a_needed_output_not_stored_fails_the_build_as_transient() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(chain(e1), B)).await;

    case.build_completed(B).await;

    assert_eq!(case.status(B).await, BuildStatus::FailedTransient);
    let message = case
        .latest_attempt(B)
        .await
        .failure_message
        .unwrap_or_default();
    assert!(
        message.starts_with(
            "The build reported completion. These required outputs have no stored copy: /nix/store/"
        ),
        "{message}"
    );
    assert!(case.open_assignment(B).await.is_none());
    case.finish().await;
}

#[tokio::test]
async fn job_completed_after_the_commit_completed_the_build_only_closes_the_dispatch_row() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(chain(e1), B).cached_output(B)).await;
    case.built_outputs(B, vec![super::reported_output(B_OUT, "b")], false)
        .await;
    assert_eq!(case.status(B).await, BuildStatus::Completed);
    assert!(case.open_assignment(B).await.is_some());
    let before = case.rows().await;

    let substitute_log = case.build_completed(B).await;

    assert_eq!(substitute_log, None);
    assert!(case.open_assignment(B).await.is_none());
    let mut after = case.rows().await;
    after.remove("dispatched_job");
    let mut expected = before;
    expected.remove("dispatched_job");
    assert_eq!(after, expected);
    case.finish().await;
}

#[tokio::test]
async fn a_thousand_job_completed_reports_commit_in_batches() {
    let e1 = EvaluationId::now_v7();
    let builds: Vec<(String, String)> = (0..1000)
        .map(|i| (format!("{i:032}-n{i}.drv"), format!("v{i:031}")))
        .collect();
    let seeded = builds.iter().fold(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building),
        |shape, (path, output)| building_with_output(shape, path, output).cached_output(path),
    );
    let case = Case::start(seeded).await;
    let mut reports = Vec::with_capacity(builds.len());
    for (path, _) in &builds {
        reports.push(BuildCompleted {
            shared_build: case.sb(path).await.id,
            dispatched_job: case.open_assignment(path).await.expect("a dispatch").id,
            received_at: gradient_types::now(),
        });
    }
    case.sql(NOTE_TRANSACTIONS).await;
    case.sql(NOTE_DISPATCHED_JOB_UPDATES).await;

    let replies = futures::future::join_all(
        reports
            .into_iter()
            .map(|report| case.graph.queue_build_result(report)),
    )
    .await;

    assert!(replies.iter().all(Result::is_ok), "every report is written");
    let transactions: BTreeSet<String> = transactions_writing(&case, "dispatched_job_update")
        .await
        .into_iter()
        .collect();
    assert!(
        transactions.len() <= 20,
        "{} transactions",
        transactions.len()
    );
    assert_eq!(
        case.count("SELECT count(*) FROM derivation_build WHERE status = 3")
            .await,
        1000
    );
    assert_eq!(
        case.count("SELECT count(*) FROM dispatched_job WHERE finished_at IS NULL")
            .await,
        0
    );
    case.finish().await;
}

#[tokio::test]
async fn a_failed_build_still_goes_through_the_single_transition() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(chain(e1), B)).await;

    let committed = case
        .record_writer_order(case.build_failed(B, BuildFailureKind::Transient, &[]))
        .await;

    assert_eq!(committed, ["transition"]);
    assert_eq!(case.status(B).await, BuildStatus::FailedTransient);
    case.finish().await;
}

#[tokio::test]
async fn a_substituted_cached_build_returns_its_substitute_log() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        building(chain(e1), B)
            .cache_available()
            .shared_build_option(|b| b.substituted = true)
            .cached_output(B),
    )
    .await;

    let substitute_log = case.build_completed(B).await;

    assert_eq!(case.status(B).await, BuildStatus::Substituted);
    assert_eq!(
        substitute_log,
        Some(SubstituteLog {
            shared_build: case.sb(B).await.id,
            derivation: case.db.id_of(B).await,
            drv_path: case.derivation(B).await.drv_path(),
        })
    );
    case.finish().await;
}

#[tokio::test]
async fn check_after_worker_report_deletes_damaged_object_and_keeps_intact_object() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        chain_done(e1)
            .evaluation_status(EvaluationStatus::Building)
            .cached_path(R_OUT, "r"),
    )
    .await;
    case.sql(&format!(
        "UPDATE cached_path SET file_hash = '{}'",
        gradient_storage::file_hash_sri(&[0])
    ))
    .await;
    let damaged = case.cached_path(B_OUT).await.nar_object_storage_key;
    let intact = case.cached_path(R_OUT).await.nar_object_storage_key;
    let nar_storage = &case.ctx.storage.nar_storage;
    nar_storage.put(&damaged, vec![1]).await.unwrap();
    case.store_object(&intact).await;

    case.graph
        .check_and_repair_store_paths(&[store_path(B_OUT, "b"), store_path(R_OUT, "r")])
        .await
        .unwrap();

    assert!(!nar_storage.exists(&damaged).await.unwrap());
    assert!(case.find_cached_path(B_OUT).await.is_none());
    assert_eq!(case.status(B).await, BuildStatus::Queued);
    assert!(nar_storage.exists(&intact).await.unwrap());
    assert!(case.find_cached_path(R_OUT).await.is_some());
    case.finish().await;
}

#[tokio::test]
async fn an_attribute_that_pull_requests_can_skip_gets_one_more_attempt_after_a_test_failure() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building(
        chain_done(e1)
            .evaluation_status(EvaluationStatus::Building)
            .task_option(|task| task.auto_learn_wildcards = vec!["pkg.*".into()]),
        A,
    ))
    .await;

    case.build_failed(A, BuildFailureKind::Permanent, &[]).await;
    case.close_assignment(A).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::FailedTransient,
        "after 1: sb(A)"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "after 1: evaluation(E1)"
    );
    case.zero_drift("step 1").await;

    case.advance_clock(A).await;
    case.requeue().await;
    case.assigned(e1, A, false)
        .await
        .expect("a worker claims A");
    case.build_started(A).await;
    case.build_failed(A, BuildFailureKind::Permanent, &[]).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::FailedPermanent,
        "after 2: sb(A)"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Failed,
        "after 2: evaluation(E1)"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}
