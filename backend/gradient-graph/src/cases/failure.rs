/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::status::BuildRefusal;
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::{AttemptFailureReason, AttemptOutcome};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::EvaluationId;
use gradient_fixtures::shape::{Shape, shape};
use gradient_wire::types::BuildFailureKind;

use super::{
    A, A_OUT, A1, A1_OUT, A2, A2_OUT, B, B_OUT, B_OUT2, BUILDER_EXIT, C, C_OUT, Case, D, D_OUT,
    F_OUT, F1, F2, G, G_OUT, H, H_OUT, P, P_OUT, Q, Q_OUT, R, R_OUT, S, S_OUT, X, X_OUT, Y, Y_OUT,
    chain, diamond, nar, with_references,
};

#[tokio::test]
async fn f01_a_permanent_failure_below_a_diamond_fails_both_middles_and_the_top_once_each() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        diamond(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(D)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment(),
    )
    .await;
    let version = case.gv(e1).await;

    case.build_failed(D, BuildFailureKind::Permanent, &[]).await;

    assert_eq!(
        case.sb(D).await.status,
        BuildStatus::FailedPermanent,
        "after 1: sb(D)"
    );
    for path in [B, C, A] {
        assert_eq!(
            case.sb(path).await.status,
            BuildStatus::DependencyFailed,
            "after 1: sb({path})"
        );
    }
    for path in [A, B, C, D] {
        assert!(!case.sb(path).await.wanted, "after 1: sb({path}).wanted");
    }
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Failed,
        "after 1: evaluation(E1)"
    );
    assert_eq!(
        case.counters(e1).await,
        [4, 0, 4, 0, 0],
        "after 1: counters(E1)"
    );
    assert!(case.gv(e1).await > version, "after 1: gv(E1) rose");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn f02_a_build_edge_into_a_passthrough_does_not_spread_the_failure_and_skips_it() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(X)
            .inputs_recorded()
            .entry_point("pkg.x")
            .job()
            .probed()
            .drv_cached()
            .output(X_OUT)
            .depends_on(A)
            .depends_on(B)
            .derivation(A)
            .inputs_recorded()
            .job()
            .probed()
            .output(A_OUT)
            .cache_available()
            .depends_on(B)
            .build_status(BuildStatus::Queued)
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment(),
    )
    .await;

    case.build_failed(B, BuildFailureKind::Permanent, &[]).await;

    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::FailedPermanent,
        "after 1: sb(B)"
    );
    assert_eq!(
        case.sb(X).await.status,
        BuildStatus::DependencyFailed,
        "after 1: sb(X)"
    );
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available, a.wanted),
        (BuildStatus::Skipped, true, false),
        "after 1: sb(A), not failed and no longer wanted"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Failed,
        "after 1: evaluation(E1)"
    );
    assert_eq!(
        case.counters(e1).await,
        [3, 0, 2, 0, 0],
        "after 1: counters(E1)"
    );
    case.zero_drift("step 1").await;

    let assignment = case.assigned(e1, A, true).await;

    assert!(assignment.is_none(), "after 2: Assigned(E1, A) is refused");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn f03_a_runtime_edge_spreads_the_failure_into_a_passthrough() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .output(A_OUT)
            .cache_available()
            .runtime_depends_on(B)
            .build_status(BuildStatus::Queued)
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment(),
    )
    .await;

    case.build_failed(B, BuildFailureKind::Permanent, &[]).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available),
        (BuildStatus::DependencyFailed, true),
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
async fn f04_a_retry_thaws_the_shared_build_and_only_the_dependents_of_its_evaluation() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A1)
            .inputs_recorded()
            .entry_point("pkg.a1")
            .job()
            .probed()
            .drv_cached()
            .output(A1_OUT)
            .depends_on(B)
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment()
            .evaluation(e2)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A2)
            .inputs_recorded()
            .entry_point("pkg.a2")
            .job()
            .probed()
            .drv_cached()
            .output(A2_OUT)
            .depends_on(B)
            .derivation(B)
            .job()
            .derivation(Y)
            .inputs_recorded()
            .entry_point("pkg.y")
            .job()
            .probed()
            .drv_cached()
            .output(Y_OUT)
            .build_status(BuildStatus::Queued),
    )
    .await;

    case.build_failed(B, BuildFailureKind::Permanent, &[]).await;

    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::FailedPermanent,
        "after 1: sb(B)"
    );
    for path in [A1, A2] {
        assert_eq!(
            case.sb(path).await.status,
            BuildStatus::DependencyFailed,
            "after 1: sb({path})"
        );
    }
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Failed,
        "after 1: evaluation(E1)"
    );
    assert_eq!(
        case.evaluation(e2).await.status,
        EvaluationStatus::Building,
        "after 1: evaluation(E2), Y is still Queued"
    );
    case.zero_drift("step 1").await;
    let (rows, version) = (case.rows().await, case.gv(e1).await);

    let report = case.retry_build(e1, B).await;

    assert_eq!(
        report.refusal,
        Some(BuildRefusal::EvaluationFinished),
        "after 2: RetryBuild(E1, B)"
    );
    assert_eq!(case.rows().await, rows, "after 2: nothing changes");
    assert_eq!(case.gv(e1).await, version, "after 2: gv(E1)");
    case.zero_drift("step 2").await;

    let report = case.retry_build(e2, B).await;

    assert_eq!(report.refusal, None, "after 3: RetryBuild(E2, B)");
    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.attempt, b.probed, b.wanted),
        (BuildStatus::Skipped, 0, false, false),
        "after 3: sb(B)"
    );
    let a2 = case.sb(A2).await;
    assert_eq!(
        (a2.status, a2.attempt, a2.probed, a2.wanted),
        (BuildStatus::Created, 0, false, true),
        "after 3: sb(A2)"
    );
    assert_eq!(
        case.sb(A1).await.status,
        BuildStatus::DependencyFailed,
        "after 3: sb(A1)"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Failed,
        "after 3: evaluation(E1)"
    );
    assert_eq!(
        case.evaluation(e2).await.status,
        EvaluationStatus::Building,
        "after 3: evaluation(E2)"
    );
    assert_eq!(
        case.counters(e2).await,
        [3, 2, 0, 1, 0],
        "after 3: counters(E2)"
    );
    case.zero_drift("step 3").await;
    case.finish().await;
}

#[tokio::test]
async fn f05_abort_build_is_refused_on_a_terminal_build_a_finished_evaluation_and_a_shared_build() {
    let (e1, e2, e3) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(X)
            .inputs_recorded()
            .entry_point("pkg.x")
            .job()
            .probed()
            .drv_cached()
            .output(X_OUT)
            .depends_on(A)
            .depends_on(B)
            .depends_on(C)
            .depends_on(S)
            .derivation(A)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .build_status(BuildStatus::Queued)
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment()
            .derivation(C)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(C_OUT)
            .build_status(BuildStatus::Completed)
            .cached_output(C)
            .derivation(S)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(S_OUT)
            .build_status(BuildStatus::Queued)
            .evaluation(e2)
            .derivation(S)
            .job()
            .evaluation(e3)
            .evaluation_status(EvaluationStatus::Completed)
            .derivation(Y)
            .inputs_recorded()
            .entry_point("pkg.y")
            .job()
            .probed()
            .drv_cached()
            .output(Y_OUT)
            .build_status(BuildStatus::Completed)
            .cached_output(Y),
    )
    .await;
    let c = case.sb(C).await;

    let report = case.abort_build(e1, C).await;

    assert_eq!(
        report.refusal,
        Some(BuildRefusal::WrongStatus(BuildStatus::Completed)),
        "after 1: AbortBuild(E1, C)"
    );
    assert_eq!(case.sb(C).await, c, "after 1: sb(C)");
    case.zero_drift("step 1").await;

    let report = case.abort_build(e1, S).await;

    assert_eq!(
        report.refusal,
        Some(BuildRefusal::NeededByOtherEvaluation),
        "after 2: AbortBuild(E1, S)"
    );
    assert_eq!(
        case.sb(S).await.status,
        BuildStatus::Queued,
        "after 2: sb(S)"
    );
    case.zero_drift("step 2").await;

    let report = case.abort_build(e3, Y).await;

    assert_eq!(
        report.refusal,
        Some(BuildRefusal::EvaluationFinished),
        "after 3: AbortBuild(E3, Y)"
    );
    case.zero_drift("step 3").await;

    case.abort_build(e1, A).await;

    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Aborted,
        "after 4: sb(A)"
    );
    assert!(
        case.job(e1, A).await.is_some_and(|job| job.aborted),
        "after 4: build_job(E1, A).aborted"
    );
    assert_eq!(
        case.sb(X).await.status,
        BuildStatus::DependencyFailed,
        "after 4: sb(X)"
    );
    case.zero_drift("step 4").await;

    case.abort_build(e1, B).await;

    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::Aborted,
        "after 5: sb(B)"
    );
    assert_eq!(
        case.latest_attempt(B).await.outcome,
        AttemptOutcome::Aborted,
        "after 5: attempt(B, latest)"
    );
    assert!(
        case.job(e1, B).await.is_some_and(|job| job.aborted),
        "after 5: build_job(E1, B).aborted"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Aborted,
        "after 5: evaluation(E1), S lost its need at step 4"
    );
    assert_eq!(
        case.counters(e1).await,
        [5, 0, 3, 0, 0],
        "after 5: counters(E1)"
    );
    case.zero_drift("step 5").await;
    case.finish().await;
}

#[tokio::test]
async fn f06_aborting_dependency_build_fails_entry_point_and_aborts_evaluation() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1).evaluation_status(EvaluationStatus::Building)).await;

    case.abort_build(e1, B).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.wanted),
        (BuildStatus::Aborted, false),
        "after 1: sb(B)"
    );
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.wanted),
        (BuildStatus::DependencyFailed, false),
        "after 1: sb(A)"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Aborted,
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
async fn f07_retrying_a_dependency_failed_build_retries_the_failed_dependencies_below_it() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(X)
            .inputs_recorded()
            .entry_point("pkg.x")
            .job()
            .probed()
            .drv_cached()
            .output(X_OUT)
            .build_status(BuildStatus::Queued)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .depends_on(B)
            .depends_on(D)
            .depends_on(G)
            .build_status(BuildStatus::DependencyFailed)
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .depends_on(C)
            .build_status(BuildStatus::DependencyFailed)
            .derivation(C)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(C_OUT)
            .build_status(BuildStatus::FailedPermanent)
            .attempt(AttemptOutcome::Failed, BUILDER_EXIT)
            .derivation(D)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(D_OUT)
            .build_status(BuildStatus::FailedTimeout)
            .attempt(
                AttemptOutcome::Failed,
                Some(AttemptFailureReason::WallClockTimeout),
            )
            .derivation(G)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(G_OUT)
            .build_status(BuildStatus::Completed)
            .cached_output(G)
            .depends_on(H)
            .derivation(H)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(H_OUT)
            .build_status(BuildStatus::FailedPermanent)
            .attempt(AttemptOutcome::Failed, BUILDER_EXIT),
    )
    .await;
    let g = case.sb(G).await;

    let report = case.retry_build(e1, A).await;

    assert_eq!(report.refusal, None, "after 1: RetryBuild(E1, A)");
    for path in [B, C, D] {
        let build = case.sb(path).await;
        assert_eq!(
            (build.status, build.attempt, build.probed, build.wanted),
            (BuildStatus::Skipped, 0, false, false),
            "after 1: sb({path})"
        );
    }
    assert_eq!(
        case.sb(H).await.status,
        BuildStatus::FailedPermanent,
        "after 1: sb(H), behind the fetchable G"
    );
    assert_eq!(case.sb(G).await, g, "after 1: sb(G)");
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.attempt, a.probed, a.wanted),
        (BuildStatus::Created, 0, false, true),
        "after 1: sb(A)"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "after 1: evaluation(E1)"
    );
    assert_eq!(
        case.counters(e1).await,
        [7, 2, 1, 1, 0],
        "after 1: counters(E1)"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn f08_retry_build_is_refused_outside_the_four_failed_statuses() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        diamond(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(C)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment()
            .derivation(B)
            .build_status(BuildStatus::Completed)
            .cached_output(B),
    )
    .await;
    let (rows, version) = (case.rows().await, case.gv(e1).await);

    for (step, path, status) in [
        (1, A, BuildStatus::Created),
        (2, D, BuildStatus::Queued),
        (3, C, BuildStatus::Building),
        (4, B, BuildStatus::Completed),
    ] {
        let report = case.retry_build(e1, path).await;

        assert_eq!(
            report.refusal,
            Some(BuildRefusal::WrongStatus(status)),
            "after {step}: RetryBuild(E1, {path})"
        );
        assert_eq!(case.rows().await, rows, "after {step}: nothing changes");
        assert_eq!(case.gv(e1).await, version, "after {step}: gv(E1)");
        case.zero_drift(&format!("step {step}")).await;
    }
    case.finish().await;
}

#[tokio::test]
async fn f09_a_build_retry_never_reopens_a_finished_evaluation() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Failed)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .build_status(BuildStatus::FailedPermanent)
            .attempt(AttemptOutcome::Failed, BUILDER_EXIT)
            .evaluation(e2)
            .same_task_as(e1)
            .derivation(A)
            .entry_point("pkg.a")
            .job(),
    )
    .await;
    let attempts = case.attempts(A).await;

    let report = case.retry_build(e1, A).await;

    assert_eq!(
        report.refusal,
        Some(BuildRefusal::EvaluationFinished),
        "after 1: RetryBuild(E1, A)"
    );
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.wanted),
        (BuildStatus::FailedPermanent, false),
        "after 1: sb(A)"
    );
    assert_eq!(case.attempts(A).await, attempts, "after 1: attempts of A");
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Failed,
        "after 1: evaluation(E1)"
    );
    assert_eq!(
        case.evaluation(e2).await.status,
        EvaluationStatus::EvaluatingDerivation,
        "after 1: evaluation(E2)"
    );
    assert_eq!(
        case.counters(e2).await,
        [1, 0, 1, 0, 0],
        "after 1: counters(E2)"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn f10_the_failure_spread_marks_only_created_queued_and_failed_transient_dependents() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(X)
            .inputs_recorded()
            .entry_point("pkg.x")
            .job()
            .probed()
            .drv_cached()
            .output(X_OUT)
            .depends_on(P)
            .depends_on(Q)
            .depends_on(R)
            .derivation(P)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(P_OUT)
            .depends_on(D)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment()
            .derivation(Q)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(Q_OUT)
            .depends_on(D)
            .build_status(BuildStatus::Completed)
            .cached_output(Q)
            .derivation(R)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(R_OUT)
            .depends_on(D)
            .build_status(BuildStatus::FailedTransient)
            .attempt(AttemptOutcome::Failed, None)
            .derivation(D)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(D_OUT)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment(),
    )
    .await;

    case.build_failed(D, BuildFailureKind::Permanent, &[]).await;

    assert_eq!(
        case.sb(D).await.status,
        BuildStatus::FailedPermanent,
        "after 1: sb(D)"
    );
    assert_eq!(
        case.sb(R).await.status,
        BuildStatus::DependencyFailed,
        "after 1: sb(R)"
    );
    assert_eq!(
        case.sb(P).await.status,
        BuildStatus::Building,
        "after 1: sb(P)"
    );
    assert_eq!(
        case.sb(Q).await.status,
        BuildStatus::Completed,
        "after 1: sb(Q)"
    );
    assert_eq!(
        case.sb(X).await.status,
        BuildStatus::DependencyFailed,
        "after 1: sb(X)"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "after 1: evaluation(E1), P is still Building"
    );
    assert_eq!(
        case.counters(e1).await,
        [5, 1, 3, 0, 1],
        "after 1: counters(E1)"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn f11_a_dependency_failure_leaves_a_dispatched_substitution_to_its_report() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .output(A_OUT)
            .cache_available()
            .runtime_depends_on(B)
            .build_status(BuildStatus::Queued)
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment(),
    )
    .await;
    case.assigned(e1, A, true)
        .await
        .expect("step 1: a worker claims the passthrough A");

    case.build_failed(B, BuildFailureKind::Permanent, &[]).await;

    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 2: sb(A), its substitution is out"
    );
    case.zero_drift("step 2").await;

    case.build_started(A).await;
    case.build_output(A, true).await;
    case.commit_nar(with_references(nar(A_OUT, "a"), &[(A_OUT, "a")]))
        .await;
    case.build_completed(A).await;

    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Substituted,
        "after 3: sb(A)"
    );
    case.zero_drift("step 3").await;
    case.finish().await;
}

fn passthrough_referencing(e1: EvaluationId, referenced: &str) -> Shape {
    shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .inputs_recorded()
        .entry_point("pkg.a")
        .job()
        .probed()
        .output(A_OUT)
        .cache_available()
        .output_option(A_OUT, |o| o.references = Some(referenced.to_owned()))
        .build_status(BuildStatus::Queued)
        .derivation(B)
        .inputs_recorded()
        .job()
        .probed()
        .drv_cached()
        .output(B_OUT)
        .output_option(B_OUT, |o| {
            o.external_url = Some(format!("https://upstream.invalid/nar/{B_OUT}.nar"));
        })
        .named_output(B_OUT2, "dev")
        .build_status(BuildStatus::Building)
        .attempt(AttemptOutcome::Running, None)
        .open_assignment()
}

#[tokio::test]
async fn f12_a_failure_stays_below_a_passthrough_whose_referenced_outputs_are_upstream() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(passthrough_referencing(e1, &format!("{B_OUT}-b"))).await;

    case.build_failed(B, BuildFailureKind::Permanent, &[]).await;

    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::FailedPermanent,
        "after 1: sb(B)"
    );
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available),
        (BuildStatus::Queued, true),
        "after 1: sb(A), the missing dev output is nothing A references"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn f13_a_failure_spreads_into_a_passthrough_referencing_an_unavailable_output() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(passthrough_referencing(e1, &format!("{B_OUT2}-b-dev"))).await;

    case.build_failed(B, BuildFailureKind::Permanent, &[]).await;

    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::DependencyFailed,
        "after 1: sb(A)"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

fn twin_derivation_with_runtime_dependency(e1: EvaluationId) -> Shape {
    shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .inputs_recorded()
        .entry_point("pkg.a")
        .job()
        .probed()
        .output(A_OUT)
        .cache_available()
        .output_option(A_OUT, |o| o.references = Some(format!("{F_OUT}-f")))
        .build_status(BuildStatus::Queued)
        .derivation(F1)
        .inputs_recorded()
        .job()
        .probed()
        .drv_cached()
        .output(F_OUT)
        .build_status(BuildStatus::Building)
        .attempt(AttemptOutcome::Running, None)
        .open_assignment()
        .derivation(F2)
        .inputs_recorded()
        .job()
        .probed()
        .drv_cached()
        .output(F_OUT)
        .build_status(BuildStatus::Skipped)
}

#[tokio::test]
async fn f14_a_twin_takes_over_a_failed_producer_and_the_last_failure_spreads_through_the_reference()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(twin_derivation_with_runtime_dependency(e1)).await;

    let (f1, f2) = (case.sb(F1).await, case.sb(F2).await);
    assert_eq!(
        (f1.wanted, f2.wanted),
        (true, false),
        "seed: sb(F1).wanted, sb(F2).wanted"
    );
    case.zero_drift("seed").await;

    case.build_failed(F1, BuildFailureKind::Permanent, &[])
        .await;

    let f2 = case.sb(F2).await;
    assert_eq!(
        (f2.status, f2.wanted),
        (BuildStatus::Queued, true),
        "after 1: sb(F2) status, wanted"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 1: sb(A), a twin can still produce F_OUT"
    );
    case.zero_drift("step 1").await;

    case.assigned(e1, F2, false)
        .await
        .expect("step 2: a worker claims F2");
    case.build_started(F2).await;
    case.build_failed(F2, BuildFailureKind::Permanent, &[])
        .await;

    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::DependencyFailed,
        "after 2: sb(A), no producer of F_OUT is left"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}
