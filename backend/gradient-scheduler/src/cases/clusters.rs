/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::num::NonZeroU64;
use std::time::Duration;

use gradient_db::eval_shards::MAX_SHARD_ATTEMPTS;
use gradient_db::server_instance::{ServerInstanceRow, register_server_instance};
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::{AttemptFailureReason, AttemptOutcome};
use gradient_entity::cluster_attempt::ClusterAttemptOutcome;
use gradient_entity::cluster_job::ClusterJobStatus;
use gradient_entity::dispatched_job::{DispatchedJobKind, DispatchedJobOutcome};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{
    ClusterAttemptId, ClusterJobId, DispatchedJobId, EvaluationId, ServerInstanceId,
};
use gradient_entity::{cluster_job, cluster_member, eval_shard, eval_split, eval_task_cost};
use gradient_fixtures::shape::shape;
use gradient_pool::session_port::SessionSignal;
use gradient_test_support::derivation_file_from_reported_facts::DerivationFileFromReportedFacts;
use gradient_util::shutdown::Shutdown;
use gradient_wire::types::{
    BuildFailureKind, ClusterPeer, DiscoveredDerivation, EvalAttrCost, EvalShardOutcome,
    EvalShardSpec, EvalStatsReport, EvalSubtreeCost, FinishedShard, FlakeOutputNode, Job, JobKind,
    SPLIT_COMPANION_ROLE, SPLIT_PRIMARY_ROLE,
};
use sea_orm::{ConnectionTrait, TransactionTrait};

use super::eval_queue::{drv_file, with_inline_bytes};
use super::{
    A, A_OUT, B, B_OUT, CaseShapes, ClusterAssignment, D, D_OUT, SchedulerCase, ago, attr_of, drv,
    eval_key, failure, output_nar, w_all, w_eval, w_network_eval, with_attr, with_output,
};
use crate::jobs::Assignment;

const W1: &str = "w1";
const W2: &str = "w2";
const W3: &str = "w3";
const W4: &str = "w4";
const SEEDED_MEMBERS: [&str; 2] = ["member-0", "member-1"];

#[tokio::test]
async fn k01_members_join_the_book_and_are_not_handed_out_as_single_jobs() {
    let (c, e1, e2) = cluster_ids();
    let case = SchedulerCase::start(shape().cl2(c, e1, e2, A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);

    case.assign_queued_evals().await;
    assert!(case.tracked(&eval).await, "after 1: tracked(eval:E1)");
    assert!(!case.pending(&eval).await, "after 1: pending(eval:E1)");
    assert_eq!(
        present_members(&case, c).await,
        vec![eval.clone()],
        "after 1: members_present"
    );
    case.signals(W1);
    case.check("step 1").await;

    case.limit_above_used_returns_none(W1, JobKind::Flake).await;
    assert!(
        case.assignments_of(W1).await.is_empty(),
        "after 2: dj == []"
    );
    assert_eq!(
        case.remaining_capacity(W1, JobKind::Flake).await,
        1,
        "after 2: remaining_capacity(W1, Flake)"
    );
    case.check("step 2").await;

    case.admit_startable_moves().await;
    assert!(case.tracked(&build).await, "after 3: tracked(build:A)");
    assert!(!case.pending(&build).await, "after 3: pending(build:A)");
    assert!(
        case.waiting_cluster(c).await.is_some_and(|w| w.ready()),
        "after 3: can_start"
    );
    case.signals(W1);
    case.check("step 3").await;

    let assignment = case.request_job(W1, JobKind::Build).await;
    assert!(assignment.is_none(), "after 4: result == nothing");
    assert!(
        case.assignments(&eval).await.is_empty() && case.assignments(&build).await.is_empty(),
        "after 4: dj == []"
    );
    case.check("step 4").await;

    case.finish().await;
}

#[tokio::test]
async fn k02_a_planning_pass_claims_the_attempt_and_both_member_rows() {
    let (c, e1, e2) = cluster_ids();
    let case = SchedulerCase::start_with(shape().cl2(c, e1, e2, A, A_OUT), |config| {
        config.scheduler.cluster_prepare_timeout_secs = seconds(30);
    })
    .await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);

    case.assign_queued_evals().await;
    case.admit_startable_moves().await;
    case.check("step 1").await;

    case.limit_above_used_returns_none(W1, JobKind::Flake).await;
    case.limit_above_used_returns_none(W2, JobKind::Build).await;
    case.signals(W1);
    case.signals(W2);
    case.check("step 2").await;

    case.plan_clusters().await;
    let attempts = case.cluster_attempts(c).await;
    let [attempt] = attempts.as_slice() else {
        panic!("after 3: cluster_attempt(C) has a single row, got {attempts:?}");
    };
    assert_eq!(
        (attempt.started_at, attempt.finished_at, attempt.outcome),
        (None, None, None),
        "after 3: cluster_attempt(C)"
    );
    let t1 = attempt.id;
    let rows = case.assignments(&eval).await;
    let [eval_row] = rows.as_slice() else {
        panic!("after 3: dj(eval:E1) has a single row, got {rows:?}");
    };
    assert_eq!(
        (
            eval_row.finished_at,
            eval_row.worker_id.as_str(),
            eval_row.cluster_attempt,
            eval_row.kind,
            eval_row.project,
            eval_row.task,
        ),
        (
            None,
            W1,
            Some(t1),
            DispatchedJobKind::Eval,
            case.db.project_of(e1).await,
            Some(case.db.task_of(e1).await),
        ),
        "after 3: dj(eval:E1)"
    );
    let rows = case.assignments(&build).await;
    let [build_row] = rows.as_slice() else {
        panic!("after 3: dj(build:A) has a single row, got {rows:?}");
    };
    assert_eq!(
        (
            build_row.finished_at,
            build_row.worker_id.as_str(),
            build_row.cluster_attempt
        ),
        (None, W2, Some(t1)),
        "after 3: dj(build:A)"
    );
    assert_eq!(
        case.attempt_outcomes(A).await,
        vec![AttemptOutcome::Running],
        "after 3: att(A) == [Running]"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 3: sb(A).status"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Queued,
        "after 3: evaluation(E1).status"
    );
    assert_eq!(
        cluster_state(&case, c).await,
        (ClusterJobStatus::Queued, 0),
        "after 3: cluster_job(C)"
    );
    assert_eq!(
        case.signals(W1),
        vec![SessionSignal::ClusterAssign {
            job_id: eval.clone()
        }],
        "after 3: signals(W1)"
    );
    assert_eq!(
        case.signals(W2),
        vec![SessionSignal::ClusterAssign {
            job_id: build.clone()
        }],
        "after 3: signals(W2)"
    );
    assert_eq!(
        case.take_cluster_assignment(W1, &eval).await,
        ClusterAssignment {
            assignment_id: eval_row.id,
            attempt: t1.to_string(),
            role: "head".into(),
            index: 0,
            prepare_secs: 40,
        },
        "after 3: AssignJob of W1"
    );
    assert_eq!(
        case.take_cluster_assignment(W2, &build).await,
        ClusterAssignment {
            assignment_id: build_row.id,
            attempt: t1.to_string(),
            role: "node".into(),
            index: 0,
            prepare_secs: 40,
        },
        "after 3: AssignJob of W2"
    );
    assert_eq!(
        (
            case.remaining_capacity(W1, JobKind::Flake).await,
            case.remaining_capacity(W2, JobKind::Build).await,
        ),
        (0, 0),
        "after 3: remaining_capacity of both seats"
    );
    assert!(
        case.tracked(&eval).await && case.tracked(&build).await,
        "after 3: tracked(eval:E1) and tracked(build:A)"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn k03_the_last_acceptance_starts_the_attempt_and_sends_the_roster() {
    let (c, e1, e2) = cluster_ids();
    let case = SchedulerCase::start(shape().cl2(c, e1, e2, A, A_OUT)).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);
    let claimed = claim(&case, c, e1).await;
    let t1 = claimed.attempt;

    case.accept(W1, &eval).await;
    assert_eq!(
        only_attempt(&case, c).await.started_at,
        None,
        "after 1: cluster_attempt(t1).started_at"
    );
    assert_eq!(
        case.cluster(c).await.status,
        ClusterJobStatus::Queued,
        "after 1: cluster_job(C).status"
    );
    assert_eq!(case.signals(W1), vec![], "after 1: signals(W1)");
    assert_eq!(case.signals(W2), vec![], "after 1: signals(W2)");
    case.check("step 1").await;

    case.accept(W2, &build).await;
    assert!(
        only_attempt(&case, c).await.started_at.is_some(),
        "after 2: cluster_attempt(t1).started_at set"
    );
    assert_eq!(
        cluster_state(&case, c).await,
        (ClusterJobStatus::Running, 1),
        "after 2: cluster_job(C)"
    );
    let start = SessionSignal::StartCluster {
        attempt: t1.to_string(),
        roster: vec![peer("head", W1), peer("node", W2)],
    };
    assert_eq!(
        case.signals(W1),
        vec![start.clone()],
        "after 2: signals(W1)"
    );
    assert_eq!(case.signals(W2), vec![start], "after 2: signals(W2)");
    case.check("step 2").await;

    let before = cluster_rows(&case, c, &[&eval, &build]).await;
    case.accept(W2, &build).await;
    assert_eq!(
        cluster_rows(&case, c, &[&eval, &build]).await,
        before,
        "after 3: nothing changes"
    );
    assert_eq!(case.signals(W1), vec![], "after 3: signals(W1)");
    assert_eq!(case.signals(W2), vec![], "after 3: signals(W2)");
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn k04_a_member_reject_fails_the_prepare_and_leaves_the_budget() {
    let (c, e1, e2) = cluster_ids();
    let case = SchedulerCase::start(shape().cl2(c, e1, e2, A, A_OUT)).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);
    let claimed = claim(&case, c, e1).await;
    let t1 = claimed.attempt;

    case.accept(W1, &eval).await;
    case.check("step 1").await;

    case.reject(W2, &build).await;
    let attempt = only_attempt(&case, c).await;
    assert_eq!(
        (
            attempt.finished_at.is_some(),
            attempt.outcome,
            attempt.started_at
        ),
        (true, Some(ClusterAttemptOutcome::PrepareFailed), None),
        "after 2: cluster_attempt(t1)"
    );
    assert_eq!(
        cluster_state(&case, c).await,
        (ClusterJobStatus::Queued, 0),
        "after 2: cluster_job(C)"
    );
    assert_eq!(
        row_outcomes(&case, &eval).await,
        vec![Some(DispatchedJobOutcome::Abandoned)],
        "after 2: dj(eval:E1)"
    );
    assert_eq!(
        row_outcomes(&case, &build).await,
        vec![Some(DispatchedJobOutcome::Abandoned)],
        "after 2: dj(build:A)"
    );
    assert_eq!(
        case.attempt_outcomes(A).await,
        vec![AttemptOutcome::Aborted],
        "after 2: att(A) == [Aborted]"
    );
    assert!(
        aborts_cluster(&case.signals(W1), t1),
        "after 2: signals(W1) == [AbortCluster{{t1, _}}]"
    );
    assert!(
        aborts_cluster(&case.signals(W2), t1),
        "after 2: signals(W2) == [AbortCluster{{t1, _}}]"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 2: sb(A).status"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Queued,
        "after 2: evaluation(E1).status"
    );
    assert!(
        case.tracked(&eval).await && case.tracked(&build).await,
        "after 2: tracked(eval:E1) and tracked(build:A)"
    );
    assert_eq!(
        (case.active(&eval).await, case.active(&build).await),
        (None, None),
        "after 2: active == none"
    );
    case.check("step 2").await;

    let before = cluster_rows(&case, c, &[&eval, &build]).await;
    let member = case.reject(W2, &build).await;
    assert!(!member, "after 3: result == false");
    assert_eq!(
        cluster_rows(&case, c, &[&eval, &build]).await,
        before,
        "after 3: nothing touched"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn k05_a_prepare_that_times_out_is_closed_by_the_next_planning_pass() {
    let (c, e1, e2) = cluster_ids();
    let case = SchedulerCase::start_with(shape().cl2(c, e1, e2, A, A_OUT), |config| {
        config.scheduler.cluster_prepare_timeout_secs = seconds(1);
    })
    .await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);

    case.assign_queued_evals().await;
    case.admit_startable_moves().await;
    case.limit_above_used_returns_none(W1, JobKind::Flake).await;
    case.limit_above_used_returns_none(W2, JobKind::Build).await;
    case.signals(W1);
    case.signals(W2);
    case.plan_clusters().await;
    assert_eq!(
        case.signals(W1),
        vec![SessionSignal::ClusterAssign {
            job_id: eval.clone()
        }],
        "after 1: signals(W1)"
    );
    assert_eq!(
        case.signals(W2),
        vec![SessionSignal::ClusterAssign {
            job_id: build.clone()
        }],
        "after 1: signals(W2)"
    );
    let prepare_secs = (
        case.take_cluster_assignment(W1, &eval).await.prepare_secs,
        case.take_cluster_assignment(W2, &build).await.prepare_secs,
    );
    assert_eq!(prepare_secs, (11, 11), "after 1: prepare_secs 11");
    let t1 = only_attempt(&case, c).await.id;
    case.check("step 1").await;

    case.accept(W1, &eval).await;
    tokio::time::sleep(Duration::from_secs_f64(1.2)).await;
    case.check("step 2").await;

    case.plan_clusters().await;
    let attempts = case.cluster_attempts(c).await;
    assert_eq!(
        attempts
            .iter()
            .map(|a| (a.id, a.outcome))
            .collect::<Vec<_>>(),
        vec![(t1, Some(ClusterAttemptOutcome::PrepareFailed))],
        "after 3: cluster_attempt(C), no new attempt in the same pass"
    );
    for key in [&eval, &build] {
        assert_eq!(
            row_outcomes(&case, key).await,
            vec![Some(DispatchedJobOutcome::Abandoned)],
            "after 3: dj({key})"
        );
    }
    assert!(
        aborts_cluster(&case.signals(W1), t1),
        "after 3: signals(W1) == [AbortCluster{{t1, _}}]"
    );
    assert!(
        aborts_cluster(&case.signals(W2), t1),
        "after 3: signals(W2) == [AbortCluster{{t1, _}}]"
    );
    assert_eq!(
        cluster_state(&case, c).await,
        (ClusterJobStatus::Queued, 0),
        "after 3: cluster_job(C)"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn k07_a_member_open_as_a_single_assignment_makes_the_whole_claim_lose() {
    let (c, e1, e2) = cluster_ids();
    let case = SchedulerCase::start(shape().cl2(c, e1, e2, A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);

    case.assign_queued_evals().await;
    case.admit_startable_moves().await;
    case.limit_above_used_returns_none(W1, JobKind::Flake).await;
    case.limit_above_used_returns_none(W2, JobKind::Build).await;
    case.check("step 1").await;

    let seeded = case.open_build_row(e2, A, "other", ago(60)).await;
    case.signals(W1);
    case.signals(W2);
    case.plan_clusters().await;
    assert_eq!(
        case.cluster_attempts(c).await,
        vec![],
        "after 2: cluster_attempt(C)"
    );
    assert_eq!(
        case.assignments(&eval).await,
        vec![],
        "after 2: dj(eval:E1)"
    );
    let rows = case.assignments(&build).await;
    assert!(
        matches!(rows.as_slice(), [row] if row.id == seeded && row.finished_at.is_none()),
        "after 2: dj(build:A) == [the seeded open row], got {rows:?}"
    );
    assert_eq!(case.signals(W1), vec![], "after 2: signals(W1)");
    assert_eq!(case.signals(W2), vec![], "after 2: signals(W2)");
    assert_eq!(
        cluster_state(&case, c).await,
        (ClusterJobStatus::Queued, 0),
        "after 2: cluster_job(C)"
    );
    assert!(!case.tracked(&eval).await, "after 2: tracked(eval:E1)");
    case.check("step 2").await;

    case.assign_queued_evals().await;
    assert!(case.tracked(&eval).await, "after 3: tracked(eval:E1)");
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn k08_an_attempt_of_a_second_instance_makes_the_local_claim_insert_nothing() {
    let (c, e1, e2) = cluster_ids();
    let case = SchedulerCase::start(shape().cl2(c, e1, e2, A, A_OUT)).await;
    let second = case.second_instance().await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    second.connect(W3, w_all()).await;
    second.connect(W4, w_all()).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);

    case.assign_queued_evals().await;
    case.admit_startable_moves().await;
    second.assign_queued_evals().await;
    second.resync_startable_set().await;
    case.limit_above_used_returns_none(W1, JobKind::Flake).await;
    case.limit_above_used_returns_none(W2, JobKind::Build).await;
    second
        .limit_above_used_returns_none(W3, JobKind::Flake)
        .await;
    second
        .limit_above_used_returns_none(W4, JobKind::Build)
        .await;
    case.signals(W1);
    case.signals(W2);
    case.check("step 1").await;
    second.check("step 1").await;

    second.plan_clusters().await;
    let attempts = case.cluster_attempts(c).await;
    assert!(
        matches!(attempts.as_slice(), [attempt] if attempt.finished_at.is_none()),
        "after 2: cluster_attempt(C) has a single open row, got {attempts:?}"
    );
    let workers = (
        case.open_assignment(&eval).await.map(|r| r.worker_id),
        case.open_assignment(&build).await.map(|r| r.worker_id),
    );
    assert_eq!(
        workers,
        (Some(W3.to_owned()), Some(W4.to_owned())),
        "after 2: rows for E1 and A on W3, W4"
    );
    case.check("step 2").await;
    second.check("step 2").await;

    case.plan_clusters().await;
    assert_eq!(
        case.cluster_attempts(c).await,
        attempts,
        "after 3: cluster_attempt(C) still a single row"
    );
    for worker in [W1, W2] {
        assert_eq!(
            case.assignments_of(worker).await,
            vec![],
            "after 3: no rows on {worker}"
        );
        assert_eq!(case.signals(worker), vec![], "after 3: signals({worker})");
    }
    case.check("step 3").await;
    second.check("step 3").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn k12_member_transitions_wait_for_the_complete_verdict_then_apply() {
    let (c, e1, e2) = cluster_ids();
    let given = shape()
        .evalq(e1)
        .evaluation_member_of(c, "head", false, None)
        .one(e2, A, A_OUT)
        .build_member_of(c, "node", false, None)
        .cluster(c, false, 2, ClusterJobStatus::Queued, 0, ago(0));
    let case = SchedulerCase::start(given).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);
    let started = start(&case, c, e1).await;

    case.report_status(W1, &eval, EvaluationStatus::EvaluatingFlake)
        .await;
    case.report_status(W1, &eval, EvaluationStatus::EvaluatingDerivation)
        .await;
    case.complete(W1, &eval, started.eval.assignment_id, Vec::new(), 10)
        .await;
    assert_eq!(
        case.assignment_outcomes(&eval).await,
        vec![(
            started.eval.assignment_id,
            Some(DispatchedJobOutcome::Completed)
        )],
        "after 1: dj(eval:E1)"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::EvaluatingDerivation,
        "after 1: evaluation(E1).status waits for the verdict"
    );
    assert_eq!(
        only_attempt(&case, c).await.outcome,
        None,
        "after 1: cluster_attempt(t1).outcome"
    );
    case.check("step 1").await;

    case.report_building(W2, &build).await;
    case.commit_nar(output_nar(A, A_OUT)).await;
    case.complete(W2, &build, started.build.assignment_id, Vec::new(), 20)
        .await;
    assert_eq!(
        case.assignment_outcomes(&build).await,
        vec![(
            started.build.assignment_id,
            Some(DispatchedJobOutcome::Completed)
        )],
        "after 2: dj(build:A)"
    );
    let attempt = only_attempt(&case, c).await;
    assert_eq!(
        (attempt.outcome, attempt.finished_at.is_some()),
        (Some(ClusterAttemptOutcome::Succeeded), true),
        "after 2: cluster_attempt(t1)"
    );
    assert_eq!(
        case.cluster(c).await.status,
        ClusterJobStatus::Completed,
        "after 2: cluster_job(C).status"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Completed,
        "after 2: sb(A).status"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Completed,
        "after 2: evaluation(E1).status"
    );
    assert_eq!(
        case.evaluation(e2).await.status,
        EvaluationStatus::Completed,
        "after 2: evaluation(E2).status"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn k12b_the_last_member_report_keeps_its_outcome_while_its_timeline_waits() {
    let (c, e1, e2) = cluster_ids();
    let given = shape()
        .evalq(e1)
        .evaluation_member_of(c, "head", false, None)
        .one(e2, A, A_OUT)
        .build_member_of(c, "node", false, None)
        .cluster(c, false, 2, ClusterJobStatus::Queued, 0, ago(0));
    let case = SchedulerCase::start(given).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);
    let started = start(&case, c, e1).await;
    case.report_status(W1, &eval, EvaluationStatus::EvaluatingFlake)
        .await;
    case.report_status(W1, &eval, EvaluationStatus::EvaluatingDerivation)
        .await;
    case.complete(W1, &eval, started.eval.assignment_id, Vec::new(), 10)
        .await;
    case.report_building(W2, &build).await;
    case.commit_nar(output_nar(A, A_OUT)).await;

    case.pause_timeline_writer().await;
    let resume_later = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        case.resume_timeline_writer();
    };
    tokio::join!(
        case.complete(W2, &build, started.build.assignment_id, Vec::new(), 20),
        resume_later
    );
    case.wait_for_timelines().await;

    assert_eq!(
        case.assignment_outcomes(&build).await,
        vec![(
            started.build.assignment_id,
            Some(DispatchedJobOutcome::Completed)
        )],
        "after 1: dj(build:A)"
    );
    assert_eq!(
        case.cluster(c).await.status,
        ClusterJobStatus::Completed,
        "after 1: cluster_job(C).status"
    );

    case.finish().await;
}

#[tokio::test]
async fn k14_a_transient_member_failure_with_budget_left_requeues_the_cluster() {
    let (c, e1, e2) = cluster_ids();
    let case = SchedulerCase::start(shape().cl2(c, e1, e2, A, A_OUT)).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);
    let started = start(&case, c, e1).await;
    case.report_building(W2, &build).await;
    let build_attempt_before = case.sb(A).await.attempt;
    case.check("step 0").await;

    case.fail(
        W2,
        &build,
        started.build.assignment_id,
        failure(BuildFailureKind::Transient).elapsed_ms(2),
    )
    .await;
    let attempt = only_attempt(&case, c).await;
    assert_eq!(
        (attempt.outcome, attempt.finished_at.is_some()),
        (Some(ClusterAttemptOutcome::Failed), true),
        "after 1: cluster_attempt(t1)"
    );
    assert_eq!(
        cluster_state(&case, c).await,
        (ClusterJobStatus::Queued, 1),
        "after 1: cluster_job(C)"
    );
    assert_eq!(
        case.assignment_outcomes(&build).await,
        vec![(
            started.build.assignment_id,
            Some(DispatchedJobOutcome::Failed)
        )],
        "after 1: dj(build:A)"
    );
    assert_eq!(
        row_outcomes(&case, &eval).await,
        vec![Some(DispatchedJobOutcome::Abandoned)],
        "after 1: dj(eval:E1)"
    );
    assert!(
        aborts_cluster(&case.signals(W1), started.attempt),
        "after 1: signals(W1) == [AbortCluster{{t1, _}}]"
    );
    let shared = case.sb(A).await;
    assert_eq!(
        (shared.status, shared.attempt),
        (BuildStatus::Queued, build_attempt_before),
        "after 1: sb(A) Queued, attempt unchanged"
    );
    let attempts = case.attempts(A).await;
    assert!(
        attempts
            .first()
            .is_some_and(|a| a.outcome == AttemptOutcome::Aborted
                && a.reason != Some(AttemptFailureReason::WorkerLost)),
        "after 1: att(A)[0] == {{Aborted, reason != WorkerLost}}, got {attempts:?}"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Queued,
        "after 1: evaluation(E1).status"
    );
    assert!(
        !case.tracked(&eval).await && !case.tracked(&build).await,
        "after 1: tracked(eval:E1) and tracked(build:A) are false"
    );
    case.check("step 1").await;

    case.assign_queued_evals().await;
    case.admit_startable_moves().await;
    assert_members_return(&case, c, &eval, &build, "after 2").await;
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn k15_a_retry_budget_of_1_still_allows_a_retry() {
    let (c, e1, e2) = cluster_ids();
    let given = shape()
        .cl2(c, e1, e2, A, A_OUT)
        .cluster_option(c, |cluster| cluster.retry_budget = 1);
    let case = SchedulerCase::start(given).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);
    let started = start(&case, c, e1).await;
    case.report_building(W2, &build).await;
    case.check("step 0").await;

    case.fail(
        W2,
        &build,
        started.build.assignment_id,
        failure(BuildFailureKind::Transient).elapsed_ms(2),
    )
    .await;
    assert_eq!(
        only_attempt(&case, c).await.outcome,
        Some(ClusterAttemptOutcome::Failed),
        "after 1: cluster_attempt(t1).outcome"
    );
    assert_eq!(
        cluster_state(&case, c).await,
        (ClusterJobStatus::Queued, 1),
        "after 1: cluster_job(C)"
    );
    case.check("step 1").await;

    case.assign_queued_evals().await;
    case.admit_startable_moves().await;
    assert_members_return(&case, c, &eval, &build, "after 2").await;
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn k16_a_retry_budget_of_0_fails_the_cluster_on_the_first_member_failure() {
    let (c, e1, e2) = cluster_ids();
    let given = shape()
        .cl2(c, e1, e2, A, A_OUT)
        .cluster_option(c, |cluster| cluster.retry_budget = 0);
    let case = SchedulerCase::start(given).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);
    let started = start(&case, c, e1).await;
    case.report_building(W2, &build).await;
    case.check("step 0").await;

    case.fail(
        W2,
        &build,
        started.build.assignment_id,
        failure(BuildFailureKind::Transient).elapsed_ms(2),
    )
    .await;
    assert_eq!(
        only_attempt(&case, c).await.outcome,
        Some(ClusterAttemptOutcome::Failed),
        "after 1: cluster_attempt(t1).outcome"
    );
    assert_eq!(
        case.cluster(c).await.status,
        ClusterJobStatus::Failed,
        "after 1: cluster_job(C).status"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::FailedPermanent,
        "after 1: sb(A).status"
    );
    assert_eq!(
        case.attempt_outcomes(A).await.first(),
        Some(&AttemptOutcome::Failed),
        "after 1: att(A)[0]"
    );
    assert!(
        aborts_cluster(&case.signals(W1), started.attempt),
        "after 1: signals(W1) == [AbortCluster{{t1, _}}]"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Aborted,
        "after 1: evaluation(E1).status"
    );
    assert_eq!(
        row_outcomes(&case, &eval).await,
        vec![Some(DispatchedJobOutcome::Abandoned)],
        "after 1: dj(eval:E1)"
    );
    assert_eq!(
        case.evaluation(e2).await.status,
        EvaluationStatus::Failed,
        "after 1: evaluation(E2).status"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn k17_aborting_a_member_evaluation_aborts_the_attempt_and_the_survivors() {
    let (c, e1, e2) = cluster_ids();
    let case = SchedulerCase::start(shape().cl2(c, e1, e2, A, A_OUT)).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);
    let started = start(&case, c, e1).await;
    case.report_building(W2, &build).await;
    case.report_status(W1, &eval, EvaluationStatus::EvaluatingFlake)
        .await;
    case.signals(W1);
    case.signals(W2);
    case.check("step 0").await;

    case.abort_evaluation(e1).await;
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Aborted,
        "after 1: evaluation(E1).status"
    );
    let signals = case.signals(W1);
    assert!(
        matches!(signals.as_slice(), [SessionSignal::Abort { job_id, .. }] if *job_id == eval),
        "after 1: signals(W1) == [Abort{{eval:E1, _}}], got {signals:?}"
    );
    let attempt = only_attempt(&case, c).await;
    assert_eq!(
        (attempt.outcome, attempt.finished_at),
        (None, None),
        "after 1: cluster_attempt(t1) open"
    );
    assert_eq!(
        case.cluster(c).await.status,
        ClusterJobStatus::Running,
        "after 1: cluster_job(C).status"
    );
    assert_eq!(case.signals(W2), vec![], "after 1: signals(W2)");
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 1: sb(A).status"
    );
    case.check("step 1").await;

    case.fail(
        W1,
        &eval,
        started.eval.assignment_id,
        failure(BuildFailureKind::Aborted).elapsed_ms(1),
    )
    .await;
    assert_eq!(
        only_attempt(&case, c).await.outcome,
        Some(ClusterAttemptOutcome::Aborted),
        "after 2: cluster_attempt(t1).outcome"
    );
    assert_eq!(
        case.cluster(c).await.status,
        ClusterJobStatus::Aborted,
        "after 2: cluster_job(C).status"
    );
    assert!(
        aborts_cluster(&case.signals(W2), started.attempt),
        "after 2: signals(W2) == [AbortCluster{{t1, _}}]"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Aborted,
        "after 2: sb(A).status"
    );
    assert_eq!(
        case.evaluation(e2).await.status,
        EvaluationStatus::Aborted,
        "after 2: evaluation(E2).status"
    );
    assert_eq!(
        row_outcomes(&case, &build).await,
        vec![Some(DispatchedJobOutcome::Abandoned)],
        "after 2: dj(build:A)"
    );
    case.check("step 2").await;

    let before = (
        cluster_rows(&case, c, &[&eval, &build]).await,
        case.sb(A).await,
        case.attempts(A).await,
    );
    case.fail(
        W2,
        &build,
        started.build.assignment_id,
        failure(BuildFailureKind::Aborted).elapsed_ms(1),
    )
    .await;
    let after = (
        cluster_rows(&case, c, &[&eval, &build]).await,
        case.sb(A).await,
        case.attempts(A).await,
    );
    assert_eq!(after, before, "after 2: the fail of W2 moves nothing");
    for key in [&eval, &build] {
        let rows = case.assignments(key).await;
        assert!(
            rows.iter().all(|r| r.finished_at.is_some()),
            "after 2: dj({key}) closed, got {rows:?}"
        );
        assert_eq!(case.active(key).await, None, "after 2: active({key})");
    }
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn k17b_the_last_acceptance_does_not_start_an_aborted_cluster() {
    let (c, e1, e2) = cluster_ids();
    let case = SchedulerCase::start(shape().cl2(c, e1, e2, A, A_OUT)).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);
    claim(&case, c, e1).await;

    case.abort_evaluation(e2).await;
    case.check("step 1").await;

    case.plan_clusters().await;
    assert_eq!(
        case.cluster(c).await.status,
        ClusterJobStatus::Aborted,
        "after 2: cluster_job(C).status"
    );
    case.signals(W1);
    case.signals(W2);
    case.check("step 2").await;

    case.accept(W1, &eval).await;
    case.accept(W2, &build).await;
    assert_eq!(
        case.cluster(c).await.status,
        ClusterJobStatus::Aborted,
        "after 3: cluster_job(C).status"
    );
    for worker in [W1, W2] {
        let signals = case.signals(worker);
        assert!(
            !signals
                .iter()
                .any(|s| matches!(s, SessionSignal::StartCluster { .. })),
            "after 3: no StartCluster to {worker}, got {signals:?}"
        );
    }
    let attempt = only_attempt(&case, c).await;
    assert_eq!(
        (attempt.started_at, attempt.finished_at.is_some()),
        (None, true),
        "after 3: cluster_attempt(t1) closed without a start"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn k27_a_cluster_created_long_ago_but_only_now_able_to_start_is_not_aged_at_once() {
    let (c, e1, e2) = cluster_ids();
    let e4 = EvaluationId::now_v7();
    let given = shape()
        .cl2(c, e1, e2, A, A_OUT)
        .cluster_option(c, |cluster| {
            cluster.created_at = ago(700);
            cluster.updated_at = ago(700);
        })
        .one(e4, D, D_OUT);
    let case = SchedulerCase::start_with(given, |config| {
        config.scheduler.cluster_reserve_after_secs = seconds(600);
    })
    .await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let d = case.key(D).await;

    case.assign_queued_evals().await;
    case.admit_startable_moves().await;
    let busy = case.request_job(W2, JobKind::Build).await;
    assert_eq!(
        busy.as_ref().map(|a| a.job_id().to_owned()),
        Some(d),
        "after 1: W2 runs the single build D"
    );
    case.check("step 1").await;

    case.limit_above_used_returns_none(W1, JobKind::Flake).await;
    case.plan_clusters().await;
    assert!(
        case.reservation().await.is_none(),
        "after 2: cluster_snapshot.reservation == none"
    );
    assert_eq!(
        case.cluster_attempts(c).await,
        vec![],
        "after 2: cluster_attempt(C)"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn k28_startup_recovery_requeues_a_running_cluster_and_aborts_a_finished_one() {
    let (c1, c2) = (ClusterJobId::now_v7(), ClusterJobId::now_v7());
    let (e1, e2, e5, e6) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );
    let given = shape()
        .cl2(c1, e1, e2, A, A_OUT)
        .cluster_option(c1, |cluster| {
            cluster.retry_budget = 1;
            cluster.status = ClusterJobStatus::Running;
            cluster.attempts = 1;
            cluster.created_at = ago(60);
            cluster.updated_at = ago(60);
        })
        .cluster_attempt(c1, ClusterAttemptId::now_v7(), Some(ago(60)), None, None)
        .cl2(c2, e5, e6, B, B_OUT)
        .cluster_option(c2, |cluster| {
            cluster.status = ClusterJobStatus::Running;
            cluster.attempts = 1;
        })
        .cluster_attempt(c2, ClusterAttemptId::now_v7(), Some(ago(60)), None, None)
        .evaluation(e5)
        .evaluation_status(EvaluationStatus::Completed);
    let case = SchedulerCase::start(given).await;

    case.startup_recovery().await;
    assert_eq!(
        only_attempt(&case, c1).await.outcome,
        Some(ClusterAttemptOutcome::Aborted),
        "after 1: cluster_attempt(C1)[0].outcome"
    );
    assert_eq!(
        case.cluster(c1).await.status,
        ClusterJobStatus::Queued,
        "after 1: cluster_job(C1).status"
    );
    assert_eq!(
        only_attempt(&case, c2).await.outcome,
        Some(ClusterAttemptOutcome::Aborted),
        "after 1: cluster_attempt(C2)[0].outcome"
    );
    assert_eq!(
        case.cluster(c2).await.status,
        ClusterJobStatus::Aborted,
        "after 1: cluster_job(C2).status"
    );
    assert_eq!(
        seeded_member_outcomes(&case).await,
        vec![Some(DispatchedJobOutcome::Abandoned); 4],
        "after 1: all member rows Abandoned"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn k29_startup_recovery_closes_an_unstarted_attempt_as_prepare_failed() {
    let (c, e1, e2) = cluster_ids();
    let given = shape().cl2(c, e1, e2, A, A_OUT).cluster_attempt(
        c,
        ClusterAttemptId::now_v7(),
        None,
        None,
        None,
    );
    let case = SchedulerCase::start(given).await;

    case.startup_recovery().await;
    let attempt = only_attempt(&case, c).await;
    assert_eq!(
        (attempt.outcome, attempt.finished_at.is_some()),
        (Some(ClusterAttemptOutcome::PrepareFailed), true),
        "after 1: cluster_attempt(C)[0]"
    );
    assert_eq!(
        cluster_state(&case, c).await,
        (ClusterJobStatus::Queued, 0),
        "after 1: cluster_job(C)"
    );
    assert_eq!(
        seeded_member_outcomes(&case).await,
        vec![Some(DispatchedJobOutcome::Abandoned); 2],
        "after 1: member rows Abandoned"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn k30_a_split_cluster_shrinks_to_the_free_seats() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    set_split_creator(&case, case.scheduler.db.server_instance_id).await;
    case.connect(W1, w_network_eval()).await;
    case.connect(W2, w_eval()).await;
    case.assign_queued_evals().await;
    assert_eq!(
        present_members(&case, c).await.len(),
        3,
        "after 1: members_present"
    );
    let wake = case.scheduler.cluster.wake.notified();
    tokio::time::timeout(Duration::ZERO, wake)
        .await
        .expect("after 1: queued members wake the placement pass");
    case.check("step 1").await;

    case.limit_above_used_returns_none(W1, JobKind::Flake).await;
    case.limit_above_used_returns_none(W2, JobKind::Flake).await;
    case.plan_clusters().await;
    assert_eq!(
        split_indexes(&case, c).await,
        vec![0, 1],
        "after 2: cluster_member(C) lost the companion with index 2"
    );
    only_attempt(&case, c).await;
    let seated = [eval_key(e1), format!("{}:1", eval_key(e1))];
    for key in &seated {
        assert_eq!(case.assignments(key).await.len(), 1, "after 2: dj({key})");
    }
    case.signals(W1);
    case.signals(W2);
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn an_instance_without_seats_keeps_the_split_of_another_running_instance() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let shutdown = Shutdown::new();
    let creator = register_server_instance(
        &case.db.connection(),
        ServerInstanceRow {
            host_name: "creator".into(),
            version: "test".into(),
            storage_identity: "s3:bucket".into(),
            secrets_fingerprint: "fingerprint".into(),
            state_file_hash: None,
            shared_database_settings: Default::default(),
        },
        &shutdown,
    )
    .await
    .expect("the creator of the split starts");
    set_split_creator(&case, creator.id()).await;
    let second = case.second_instance().await;
    second.connect(W1, w_eval()).await;
    second.assign_queued_evals().await;
    second
        .limit_above_used_returns_none(W1, JobKind::Flake)
        .await;

    second.plan_clusters().await;

    assert_eq!(split_indexes(&case, c).await, vec![0, 1, 2]);
    assert!(second.waiting_cluster(c).await.is_some());

    expire_split_evaluations(&case).await;
    second.plan_clusters().await;

    assert_eq!(split_indexes(&case, c).await, vec![0, 1, 2]);

    creator
        .release_lock_and_close_connection()
        .await
        .expect("the creator of the split stops");
    second.plan_clusters().await;

    assert!(split_indexes(&case, c).await.is_empty());
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn an_assigned_evaluation_split_decision_records_no_worker_count() {
    let (_, e1, _) = cluster_ids();
    let case = SchedulerCase::start(shape().evalq(e1).eval_assignment()).await;
    case.db
        .execute("UPDATE task SET multi_node_evaluation = true")
        .await;
    case.db
        .execute(
            "INSERT INTO eval_task_cost \
                 (task, worker_count, recent_eval_ms, evaluations_since_chosen) \
             SELECT id, count, ARRAY[time_ms]::float8[], 3 \
             FROM task, (VALUES (1, 20000), (2, 10000)) AS measured (count, time_ms)",
        )
        .await;
    case.connect(W1, w_network_eval()).await;
    case.connect(W2, w_eval()).await;
    case.limit_above_used_returns_none(W1, JobKind::Flake).await;
    case.limit_above_used_returns_none(W2, JobKind::Flake).await;
    let evaluation = case.evaluation(e1).await;

    let split = case.scheduler.decide_split(&evaluation).await;

    assert_eq!(split.expect("the decision is made"), None);
    let recorded = "SELECT count(*) FROM eval_task_cost WHERE evaluations_since_chosen <> 3";
    assert_eq!(case.count(recorded).await, 0);
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn a_split_with_finished_wait_and_two_free_workers_is_placed_on_first_pass() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    set_split_creator(&case, case.scheduler.db.server_instance_id).await;
    case.connect(W1, w_network_eval()).await;
    case.connect(W2, w_eval()).await;
    case.assign_queued_evals().await;
    case.limit_above_used_returns_none(W1, JobKind::Flake).await;
    case.limit_above_used_returns_none(W2, JobKind::Flake).await;
    expire_split_evaluations(&case).await;

    case.plan_clusters().await;

    assert_eq!(split_indexes(&case, c).await, vec![0, 1]);
    only_attempt(&case, c).await;
    case.signals(W1);
    case.signals(W2);
    case.finish().await;
}

#[tokio::test]
async fn expired_split_without_placement_dissolves_same_pass() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    set_split_creator(&case, case.scheduler.db.server_instance_id).await;
    expire_split_evaluations(&case).await;

    case.plan_clusters().await;

    assert!(case.db.rows::<cluster_job::Entity>().await.is_empty());
    case.assign_queued_evals().await;
    assert!(case.pending(&eval_key(e1)).await);
    case.finish().await;
}

#[tokio::test]
async fn k31_a_split_cluster_with_one_free_seat_dissolves_at_once() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    set_split_creator(&case, case.scheduler.db.server_instance_id).await;
    case.connect(W1, w_eval()).await;
    case.assign_queued_evals().await;
    case.limit_above_used_returns_none(W1, JobKind::Flake).await;
    case.check("step 1").await;

    case.plan_clusters().await;
    assert!(
        case.db.rows::<cluster_job::Entity>().await.is_empty(),
        "after 2: cluster_job == []"
    );
    assert!(
        split_indexes(&case, c).await.is_empty(),
        "after 2: cluster_member == []"
    );
    assert!(
        case.db.rows::<eval_split::Entity>().await.is_empty(),
        "after 2: eval_split == []"
    );
    assert!(
        case.waiting_cluster(c).await.is_none(),
        "after 2: waiting_cluster(C)"
    );
    case.check("step 2").await;

    case.assign_queued_evals().await;
    assert!(
        case.pending(&eval_key(e1)).await,
        "after 3: eval:E1 routes as a single job"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn k32_an_oldest_cluster_pinned_to_an_offline_worker_lets_a_younger_one_reserve() {
    let (c1, e1, e2) = cluster_ids();
    let (c2, e3, e4) = cluster_ids();
    let given = shape()
        .evalq(e1)
        .evaluation_member_of(c1, "head", true, Some("offline"))
        .one(e2, A, A_OUT)
        .build_member_of(c1, "node", false, None)
        .cluster(c1, false, 2, ClusterJobStatus::Queued, 0, ago(900))
        .cl2(c2, e3, e4, B, B_OUT)
        .cluster_option(c2, |cluster| {
            cluster.created_at = ago(700);
            cluster.updated_at = ago(700);
        });
    let case = SchedulerCase::start_with(given, |config| {
        config.scheduler.cluster_reserve_after_secs = seconds(1);
    })
    .await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;

    case.assign_queued_evals().await;
    case.admit_startable_moves().await;
    case.plan_clusters().await;
    assert!(
        case.reservation().await.is_none(),
        "after 1: cluster_snapshot.reservation == none"
    );
    case.check("step 1").await;

    tokio::time::sleep(Duration::from_secs_f64(1.2)).await;
    case.plan_clusters().await;
    assert_eq!(
        case.reservation().await.map(|r| r.cluster()),
        Some(c2),
        "after 2: cluster_snapshot.reservation == C2"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn k33_a_resolve_retried_after_its_write_committed_still_requeues_the_cluster() {
    let (c, e1, e2) = cluster_ids();
    let case = SchedulerCase::start(shape().cl2(c, e1, e2, A, A_OUT)).await;
    let (eval, build) = (eval_key(e1), case.key(A).await);
    let started = start(&case, c, e1).await;
    case.report_building(W2, &build).await;
    let requeued = gradient_db::scheduling::cluster::resolve_cluster_attempt(
        &case.db.connection(),
        c,
        started.attempt,
        ClusterAttemptOutcome::Failed,
        gradient_db::scheduling::cluster::Requeue::WithinBudget,
        ClusterJobStatus::Failed,
    )
    .await
    .expect("the first resolve commits");
    assert!(requeued, "after 0: the committed write requeued C");

    case.fail(
        W2,
        &build,
        started.build.assignment_id,
        failure(BuildFailureKind::Transient).elapsed_ms(2),
    )
    .await;
    assert_eq!(
        cluster_state(&case, c).await,
        (ClusterJobStatus::Queued, 1),
        "after 1: cluster_job(C)"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Queued,
        "after 1: evaluation(E1).status"
    );
    assert!(
        !case.tracked(&eval).await && !case.tracked(&build).await,
        "after 1: tracked(eval:E1) and tracked(build:A) are false"
    );
    case.check("step 1").await;

    case.assign_queued_evals().await;
    case.admit_startable_moves().await;
    assert_members_return(&case, c, &eval, &build, "after 2").await;
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn k34_a_planned_split_cluster_retried_after_its_place_deadline_is_not_dissolved() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let seated = two_workers_accept_member_jobs(&case).await;
    case.signals(W1);
    case.signals(W2);
    expire_split_evaluations(&case).await;
    case.db
        .execute("UPDATE eval_split SET planned_at = now() AT TIME ZONE 'UTC'")
        .await;
    case.check("step 1").await;

    let primary = eval_key(e1);
    let (worker, key, assignment) = seated
        .iter()
        .find(|(_, key, _)| *key == primary)
        .expect("the primary member is seated");
    case.fail(
        worker,
        key,
        *assignment,
        failure(BuildFailureKind::Transient).elapsed_ms(2),
    )
    .await;
    assert_eq!(
        cluster_state(&case, c).await,
        (ClusterJobStatus::Queued, 1),
        "after 2: cluster_job(C)"
    );
    case.check("step 2").await;

    case.plan_clusters().await;
    let row = case.cluster(c).await;
    assert!(
        row.dissolve_after
            .is_some_and(|deadline| deadline > gradient_types::now()),
        "after 3: cluster_job(C) kept with a fresh dissolve_after, got {row:?}"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn k35_rejected_member_report_aborts_every_member_job_and_ends_cluster_job_and_attempt_as_aborted_with_all_dispatch_rows_closed()
 {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let seated = two_workers_accept_member_jobs(&case).await;
    let primary = eval_key(e1);
    let (primary_worker, _, _) = seated
        .iter()
        .find(|(_, key, _)| *key == primary)
        .expect("the primary member is seated");
    case.advance_evaluation(
        primary_worker,
        &primary,
        EvaluationStatus::EvaluatingDerivation,
    )
    .await;
    case.signals(W1);
    case.signals(W2);
    case.check("step 1").await;

    let never_uploaded = DiscoveredDerivation {
        drv_path: "/nix/store/00000000000000000000000000000000-never-uploaded.drv".into(),
        ..with_attr(with_output(drv(B, &[]), B_OUT), &attr_of(B))
    };
    case.scheduler
        .handle_eval_result(
            primary_worker,
            &primary,
            vec![never_uploaded],
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("the eval result is handled");
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Failed,
        "after 2: evaluation(E1).status"
    );
    for (worker, key, _) in &seated {
        let aborts: Vec<_> = case
            .signals(worker)
            .into_iter()
            .filter_map(|signal| match signal {
                SessionSignal::Abort { job_id, .. } => Some(job_id),
                _ => None,
            })
            .collect();
        assert_eq!(
            aborts,
            vec![key.clone()],
            "after 2: aborts sent to {worker}"
        );
    }
    case.check("step 2").await;

    for (worker, key, assignment) in &seated {
        case.fail(
            worker,
            key,
            *assignment,
            failure(BuildFailureKind::Aborted).error("aborted by server"),
        )
        .await;
    }
    assert_eq!(
        case.cluster(c).await.status,
        ClusterJobStatus::Aborted,
        "after 3: cluster_job(C).status"
    );
    let attempt = only_attempt(&case, c).await;
    assert_eq!(
        (attempt.outcome, attempt.finished_at.is_some()),
        (Some(ClusterAttemptOutcome::Aborted), true),
        "after 3: cluster_attempt(C)[0]"
    );
    for (_, key, assignment) in &seated {
        assert_eq!(
            case.assignment_outcomes(key).await,
            vec![(*assignment, Some(DispatchedJobOutcome::Abandoned))],
            "after 3: dj({key})"
        );
    }
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn split_evaluation_runs_again_without_its_plan_when_a_result_of_the_first_job_is_dropped() {
    for disconnects in [false, true] {
        let (c, e1, _) = cluster_ids();
        let case = SchedulerCase::start(split_of_three(c, e1)).await;
        let primary = eval_key(e1);
        let seated = two_workers_accept_member_jobs(&case).await;
        let (worker, _, assignment) = seated
            .iter()
            .find(|(_, key, _)| *key == primary)
            .expect("a worker holds the first job");
        record_single_shard_eval(&case, &primary).await;
        assert_eq!(has_split_plan_and_shard_count(&case).await, (true, 1));

        case.scheduler
            .shards_taken_after_drop
            .record_dropped_result(worker, &primary);
        if disconnects {
            case.disconnect(worker).await;
        } else {
            case.complete(worker, &primary, *assignment, Vec::new(), 0)
                .await;
            assert_eq!(
                case.assignment_outcomes(&primary).await,
                [(*assignment, Some(DispatchedJobOutcome::Failed))]
            );
        }

        assert_eq!(cluster_state(&case, c).await, (ClusterJobStatus::Queued, 1));
        assert_eq!(
            case.evaluation(e1).await.status,
            EvaluationStatus::Queued,
            "disconnects: {disconnects}"
        );
        assert_eq!(has_split_plan_and_shard_count(&case).await, (false, 0));
        assert!(
            !case
                .scheduler
                .shards_taken_after_drop
                .has_dropped_for_job(&primary)
        );
        case.signals(W1);
        case.signals(W2);
        case.finish().await;
    }
}

#[tokio::test]
async fn split_plan_is_deleted_again_when_the_first_try_to_close_the_attempt_fails() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let primary = eval_key(e1);
    let seated = two_workers_accept_member_jobs(&case).await;
    let (worker, _, assignment) = seated
        .iter()
        .find(|(_, key, _)| *key == primary)
        .expect("a worker holds the first job");
    record_single_shard_eval(&case, &primary).await;
    let records = &case.scheduler.shards_taken_after_drop;
    records.record_dropped_result(worker, &primary);

    case.db
        .execute("ALTER TABLE cluster_attempt RENAME TO hidden_cluster_attempt")
        .await;
    case.complete(worker, &primary, *assignment, Vec::new(), 0)
        .await;
    case.db
        .execute("ALTER TABLE hidden_cluster_attempt RENAME TO cluster_attempt")
        .await;
    assert_eq!(only_attempt(&case, c).await.outcome, None);
    assert_eq!(has_split_plan_and_shard_count(&case).await, (false, 0));
    assert!(records.has_dropped_for_job(&primary));

    record_single_shard_eval(&case, &primary).await;
    assert_eq!(has_split_plan_and_shard_count(&case).await, (true, 1));
    case.plan_clusters().await;

    assert_eq!(has_split_plan_and_shard_count(&case).await, (false, 0));
    assert!(!records.has_dropped_for_job(&primary));
    case.signals(W1);
    case.signals(W2);
    case.finish().await;
}

#[tokio::test]
async fn result_dropped_while_the_attempt_closes_stays_recorded_until_the_job_is_unassigned() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let primary = eval_key(e1);
    let seated = two_workers_accept_member_jobs(&case).await;
    let (worker, _, assignment) = seated
        .iter()
        .find(|(_, key, _)| *key == primary)
        .expect("a worker holds the first job");
    let records = &case.scheduler.shards_taken_after_drop;

    let attempt_lock = case.db.connection().begin().await.expect("begin");
    attempt_lock
        .execute_unprepared("SELECT id FROM cluster_attempt FOR NO KEY UPDATE")
        .await
        .expect("the attempt row is locked");
    let lock_waits = format!(
        "SELECT wait_event_type FROM pg_stat_activity WHERE datname = '{}' AND wait_event_type = 'Lock'",
        case.db.name()
    );
    let drop_result_while_the_attempt_closes = async {
        let mut polls = 0;
        while case.db.texts(&lock_waits).await.is_empty() {
            polls += 1;
            assert!(polls < 500, "closing the attempt never waited");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        records.record_dropped_result(worker, &primary);
        attempt_lock.commit().await.expect("commit");
    };
    let failed = case.fail(
        worker,
        &primary,
        *assignment,
        failure(BuildFailureKind::Transient),
    );
    tokio::join!(failed, drop_result_while_the_attempt_closes);

    assert_eq!(cluster_state(&case, c).await, (ClusterJobStatus::Queued, 1));
    assert!(records.has_dropped_result(worker, &primary));

    case.assign_queued_evals().await;
    assert!(!records.has_dropped_for_job(&primary));
    case.signals(W1);
    case.signals(W2);
    case.finish().await;
}

#[tokio::test]
async fn split_primary_stores_no_plan_while_its_attempt_is_being_closed() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let primary = eval_key(e1);
    two_workers_accept_member_jobs(&case).await;
    let attempt = only_attempt(&case, c).await.id;

    case.scheduler.cluster.book.begin_resolving(attempt).await;
    record_single_shard_eval(&case, &primary).await;
    assert_eq!(has_split_plan_and_shard_count(&case).await, (false, 0));

    case.scheduler.cluster.book.abort_resolving(attempt).await;
    record_single_shard_eval(&case, &primary).await;
    assert_eq!(has_split_plan_and_shard_count(&case).await, (true, 1));
    case.signals(W1);
    case.signals(W2);
    case.finish().await;
}

#[tokio::test]
async fn split_evaluation_keeps_its_plan_when_a_result_of_a_companion_job_is_dropped() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let primary = eval_key(e1);
    let seated = two_workers_accept_member_jobs(&case).await;
    let (worker, companion, assignment) = seated
        .iter()
        .find(|(_, key, _)| *key != primary)
        .expect("a worker holds a companion job");
    record_single_shard_eval(&case, &primary).await;

    case.scheduler
        .shards_taken_after_drop
        .record_dropped_result(worker, companion);
    case.complete(worker, companion, *assignment, Vec::new(), 0)
        .await;

    assert_eq!(
        cluster_state(&case, c).await,
        (ClusterJobStatus::Running, 1)
    );
    assert_eq!(
        case.assignment_outcomes(companion).await,
        [(*assignment, Some(DispatchedJobOutcome::Completed))]
    );
    assert_eq!(has_split_plan_and_shard_count(&case).await, (true, 1));
    case.signals(W1);
    case.signals(W2);
    case.finish().await;
}

#[tokio::test]
async fn a_refused_result_of_any_split_member_fails_the_evaluation_after_a_failed_status_write() {
    for (refused, lost) in [(0, false), (1, false), (0, true), (1, true)] {
        let (c, e1, _) = cluster_ids();
        let case = SchedulerCase::start(split_of_three(c, e1)).await;
        let seated = two_workers_accept_member_jobs(&case).await;
        record_single_shard_eval(&case, &eval_key(e1)).await;
        report_refused_without_status_write(&case, &seated[refused]).await;
        assert_ne!(case.evaluation(e1).await.status, EvaluationStatus::Failed);

        for (index, (worker, key, assignment)) in seated.iter().enumerate() {
            if lost && index == refused {
                let canceled = failure(BuildFailureKind::Canceled);
                case.fail(worker, key, *assignment, canceled).await;
            } else {
                case.complete(worker, key, *assignment, Vec::new(), 0).await;
            }
        }

        assert_eq!(
            case.evaluation(e1).await.status,
            EvaluationStatus::Failed,
            "member {refused}, lost {lost}"
        );
        case.signals(W1);
        case.signals(W2);
        case.finish().await;
    }
}

#[tokio::test]
async fn two_workers_same_derivation_keeps_one_text_with_both_senders() {
    let (c, e1, _) = cluster_ids();
    let shape = split_of_three(c, e1)
        .worker_registration(W1)
        .worker_registration(W2)
        .projects_isolated(true);
    let case =
        SchedulerCase::start_with(shape, |config| config.trust.isolate_projects = true).await;
    let seated = two_workers_accept_member_jobs(&case).await;
    move_to_evaluating_derivation(&case, &seated).await;
    let file = drv_file(A, A_OUT);

    let reports = seated.iter().map(|(worker, key, _)| {
        let reported = vec![with_inline_bytes(&file, &file.text)];
        case.scheduler
            .handle_eval_result(worker, key, reported, Vec::new(), Vec::new())
    });
    for reported in futures::future::join_all(reports).await {
        reported.expect("the result is saved");
    }

    assert_ne!(case.evaluation(e1).await.status, EvaluationStatus::Failed);
    assert_eq!(derivation_text_and_producer_count(&case).await, (1, 2));
    case.signals(W1);
    case.signals(W2);
    case.finish().await;
}

#[tokio::test]
async fn split_evaluation_fails_when_a_worker_has_no_active_registration() {
    for refused in [0, 1] {
        let (c, e1, _) = cluster_ids();
        let case = SchedulerCase::start(
            split_of_three(c, e1)
                .worker_registration(W1)
                .worker_registration(W2),
        )
        .await;
        let seated = two_workers_accept_member_jobs(&case).await;
        move_to_evaluating_derivation(&case, &seated).await;
        case.signals(W1);
        case.signals(W2);
        let (kept, late) = (drv_file(A, A_OUT), drv_file(B, B_OUT));
        let report = |(worker, key, _): &AcceptedJob, file: &DerivationFileFromReportedFacts| {
            let (worker, key) = (worker.to_owned(), key.clone());
            let reported = vec![with_inline_bytes(file, &file.text)];
            let scheduler = &case.scheduler;
            async move {
                scheduler
                    .handle_eval_result(worker, &key, reported, Vec::new(), Vec::new())
                    .await
                    .expect("the result is handled");
            }
        };
        report(&seated[1 - refused], &kept).await;
        case.db
            .execute(&format!(
                "UPDATE worker_registration SET active = false WHERE worker_id = '{}'",
                seated[refused].0
            ))
            .await;

        report(&seated[refused], &late).await;

        assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Failed);
        for (worker, key, _) in &seated {
            let signals = case.signals(worker);
            assert!(
                matches!(&signals[..], [SessionSignal::Abort { job_id, .. }] if job_id == key),
                "{signals:?}"
            );
        }
        for member in &seated {
            report(member, &late).await;
        }
        assert_eq!(derivation_text_and_producer_count(&case).await, (1, 1));
        for (worker, key, assignment) in &seated {
            let aborted = failure(BuildFailureKind::Aborted);
            case.fail(worker, key, *assignment, aborted).await;
        }
        assert_eq!(case.cluster(c).await.status, ClusterJobStatus::Aborted);
        case.assign_queued_evals().await;
        assert!(!case.pending(&eval_key(e1)).await);
        assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Failed);
        case.finish().await;
    }
}

#[tokio::test]
async fn split_without_retries_left_is_evaluated_once_more_on_one_worker() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let primary = eval_key(e1);
    store_only_task_one_worker_time(&case).await;
    let mut seated = two_workers_accept_member_jobs(&case).await;
    for _ in 0..2 {
        seated = fail_primary_then_two_workers_accept_member_jobs(&case, &seated).await;
        assert!(recent_eval_ms_for_worker_count(&case, 3).await.is_empty());
    }
    let companion = find_other_job(&seated, &primary);
    let stats = eval_stats_report_with_one_entry_and_node();
    case.report_eval_stats(companion.0, &companion.1, stats.clone())
        .await;

    let (worker, _, assignment) = seated.iter().find(|(_, key, _)| *key == primary).unwrap();
    case.report_eval_result(worker, &primary, reported_derivations(&[A]))
        .await;
    let transient = failure(BuildFailureKind::Transient);
    case.fail(worker, &primary, *assignment, transient).await;
    assert_eq!(cluster_state(&case, c).await, (ClusterJobStatus::Failed, 3));
    assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Queued);
    let slow_times = recent_eval_ms_for_worker_count(&case, 3).await;
    assert!(
        matches!(slow_times[..], [ms] if ms >= 20_000.0),
        "{slow_times:?}"
    );
    assert_eq!(case.count("SELECT count(*) FROM eval_cost_report").await, 0);
    case.signals(W1);
    case.signals(W2);
    case.disconnect(W2).await;

    let assignment = assign_one_normal_job_to_w1(&case).await;
    assert_eq!(assignment.job_id(), primary);
    case.advance_evaluation(W1, &primary, EvaluationStatus::EvaluatingDerivation)
        .await;
    case.report_eval_stats(W1, &primary, stats).await;
    case.report_eval_result(W1, &primary, reported_derivations(&[A, B]))
        .await;
    case.complete(W1, &primary, assignment.assignment_id(), Vec::new(), 0)
        .await;

    assert_evaluation_building_without_error(&case, e1).await;
    for (table, expected) in [
        ("evaluation_attr_cost", 1),
        ("flake_output_node", 1),
        ("cluster_job", 1),
        ("entry_point", 2),
        ("derivation", 2),
    ] {
        let rows = case.count(&format!("SELECT count(*) FROM {table}")).await;
        assert_eq!(rows, expected, "{table}");
    }
    assert_eq!(
        recent_eval_ms_for_worker_count(&case, 3).await,
        slow_times,
        "the evaluation on one worker stores no time for the split"
    );
    assert_eq!(recent_eval_ms_for_worker_count(&case, 1).await.len(), 2);
    case.finish().await;
}

#[tokio::test]
async fn split_shrink_on_retry_stores_time_for_original_workers() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    case.db
        .execute(
            "INSERT INTO eval_task_cost \
                 (task, worker_count, recent_eval_ms, evaluations_since_chosen) \
             SELECT id, workers, ARRAY[ms, ms]::float8[], 0 \
             FROM task, (VALUES (1, 60000), (3, 10000)) AS stored (workers, ms)",
        )
        .await;

    let attempts: [&[&str]; 3] = [&[W1, W2, W3], &[W1, W2], &[W2, W3]];
    for (lost_attempts, workers) in (1..).zip(attempts) {
        for worker in workers {
            case.connect(worker, w_network_eval()).await;
        }
        accept_member_jobs(&case, workers).await;
        assert_eq!(split_indexes(&case, c).await.len(), workers.len());
        for worker in workers {
            case.disconnect(worker).await;
        }
        assert_eq!(case.cluster(c).await.attempts, lost_attempts);
    }

    assert_eq!(cluster_state(&case, c).await, (ClusterJobStatus::Failed, 3));
    assert!(recent_eval_ms_for_worker_count(&case, 2).await.is_empty());
    let times = recent_eval_ms_for_worker_count(&case, 3).await;
    assert!(
        matches!(times[..], [failed, 10_000.0, 10_000.0] if failed > 60_000.0),
        "{times:?}"
    );
    assert_eq!(
        recent_eval_ms_for_worker_count(&case, 1).await,
        [60_000.0, 60_000.0]
    );
    case.finish().await;
}

#[tokio::test]
async fn split_with_one_worker_waits_until_place_deadline_then_stores_slow_time() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    store_only_task_one_worker_time(&case).await;
    two_workers_accept_member_jobs(&case).await;
    record_single_shard_eval(&case, &eval_key(e1)).await;
    for worker in [W1, W2] {
        case.disconnect(worker).await;
    }

    case.connect(W1, w_network_eval()).await;
    case.assign_queued_evals().await;
    case.limit_above_used_returns_none(W1, JobKind::Flake).await;
    case.plan_clusters().await;
    assert_eq!(split_indexes(&case, c).await, [0, 1]);
    assert_eq!(cluster_state(&case, c).await, (ClusterJobStatus::Queued, 1));

    expire_split_evaluations(&case).await;
    case.plan_clusters().await;
    assert!(split_indexes(&case, c).await.is_empty());
    let times = recent_eval_ms_for_worker_count(&case, 3).await;
    assert!(matches!(times[..], [ms] if ms >= 20_000.0), "{times:?}");
    case.finish().await;
}

#[tokio::test]
async fn split_retry_budget_across_restarts() {
    for planned in [false, true] {
        let (c, e1, _) = cluster_ids();
        let mut case = SchedulerCase::start(split_of_three(c, e1)).await;
        let mut stopped = Vec::new();
        store_only_task_one_worker_time(&case).await;
        for attempts in 1..=3 {
            two_workers_accept_member_jobs(&case).await;
            if planned && attempts == 1 {
                record_single_shard_eval(&case, &eval_key(e1)).await;
            }
            expire_split_evaluations(&case).await;
            let next = case.second_instance().await;
            case.write_stopped_instance_unlocked().await;
            next.run_dead_instance_pass().await;
            stopped.push(std::mem::replace(&mut case, next));
            case.assign_queued_evals().await;
            case.plan_clusters().await;

            let waiting = case
                .db
                .rows::<cluster_job::Entity>()
                .await
                .into_iter()
                .find(|row| row.dissolve_after > Some(gradient_types::now()))
                .map(|row| (row.status, row.attempts));
            let expected = (attempts < 3).then_some((ClusterJobStatus::Queued, attempts));
            assert_eq!(waiting, expected, "planned {planned}");
        }

        assert!(split_indexes(&case, c).await.is_empty());
        case.connect(W1, w_network_eval()).await;
        let assignment = assign_one_normal_job_to_w1(&case).await;
        assert_eq!(assignment.job_id(), eval_key(e1));
        case.finish().await;
        for server in stopped {
            server.finish().await;
        }
    }
}

#[tokio::test]
async fn failed_split_starts_again_on_one_worker_with_all_database_writes_or_none() {
    for (block_write, allow_write) in [
        (
            "ALTER TABLE flake_output_node RENAME TO hidden_flake_output_node",
            "ALTER TABLE hidden_flake_output_node RENAME TO flake_output_node",
        ),
        (
            "ALTER TABLE evaluation ADD CONSTRAINT status_locked \
             CHECK (waiting_reason IS NULL) NOT VALID",
            "ALTER TABLE evaluation DROP CONSTRAINT status_locked",
        ),
    ] {
        let (c, e1, _) = cluster_ids();
        let given = split_of_three(c, e1).cluster_option(c, |cluster| cluster.retry_budget = 0);
        let case = SchedulerCase::start(given).await;
        let primary = eval_key(e1);
        let seated = two_workers_accept_member_jobs(&case).await;
        let (worker, _, assignment) = seated.iter().find(|(_, key, _)| *key == primary).unwrap();
        case.advance_evaluation(worker, &primary, EvaluationStatus::EvaluatingDerivation)
            .await;
        case.report_eval_stats(
            worker,
            &primary,
            eval_stats_report_with_one_entry_and_node(),
        )
        .await;
        let reported_rows = || async {
            case.count(
                "SELECT (SELECT count(*) FROM eval_cost_report) \
                     + (SELECT count(*) FROM evaluation_attr_cost) \
                     + (SELECT count(*) FROM flake_output_node)",
            )
            .await
        };
        assert_eq!(reported_rows().await, 3);

        case.db.execute(block_write).await;
        let transient = failure(BuildFailureKind::Transient);
        case.fail(worker, &primary, *assignment, transient).await;
        case.db.execute(allow_write).await;
        assert_eq!(
            cluster_state(&case, c).await,
            (ClusterJobStatus::Running, 1),
            "{block_write}"
        );
        assert_eq!(reported_rows().await, 3, "{block_write}");
        assert_eq!(
            case.evaluation(e1).await.status,
            EvaluationStatus::EvaluatingDerivation
        );

        case.plan_clusters().await;
        case.refresh_waiting_state().await;
        assert_eq!(cluster_state(&case, c).await, (ClusterJobStatus::Failed, 1));
        assert_eq!(reported_rows().await, 0, "{block_write}");
        assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Queued);
        case.signals(W1);
        case.signals(W2);
        case.finish().await;
    }
}

#[tokio::test]
async fn split_evaluation_with_lost_result_messages_is_planned_and_evaluated_again() {
    for first_job_lost in [false, true] {
        let (c, e1, _) = cluster_ids();
        let case = SchedulerCase::start(split_of_three(c, e1)).await;
        let primary = eval_key(e1);
        let mut seated = two_workers_accept_member_jobs(&case).await;
        record_single_shard_eval(&case, &primary).await;
        seated.sort_by_key(|(_, key, _)| (*key == primary) == first_job_lost);
        let (worker, lost, assignment) = seated.pop().expect("a worker holds the job");

        for (worker, key, assignment) in &seated {
            case.report_eval_stats(worker, key, eval_stats_report_with_one_entry_and_node())
                .await;
            case.complete(worker, key, *assignment, Vec::new(), 0).await;
        }
        assert_eq!(case.count("SELECT count(*) FROM eval_cost_report").await, 1);
        case.scheduler
            .shards_taken_after_drop
            .record_dropped_result(worker, &primary);
        let transient = failure(BuildFailureKind::Transient);
        case.fail(worker, &lost, assignment, transient).await;

        assert_eq!(
            cluster_state(&case, c).await,
            (ClusterJobStatus::Queued, 1),
            "first job lost: {first_job_lost}"
        );
        assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Queued);
        assert_eq!(has_split_plan_and_shard_count(&case).await, (false, 0));
        assert_eq!(case.count("SELECT count(*) FROM eval_cost_report").await, 0);
        case.signals(W1);
        case.signals(W2);
        case.finish().await;
    }
}

#[tokio::test]
async fn split_evaluation_with_retry_write_rejected_by_database_is_planned_and_evaluated_again() {
    for first_job_lost in [false, true] {
        let (c, e1, _) = cluster_ids();
        let case = SchedulerCase::start(split_of_three(c, e1)).await;
        let primary = eval_key(e1);
        let mut seated = two_workers_accept_member_jobs(&case).await;
        record_single_shard_eval(&case, &primary).await;
        let (first_worker, _, _) = seated.iter().find(|(_, key, _)| *key == primary).unwrap();
        case.advance_evaluation(
            first_worker,
            &primary,
            EvaluationStatus::EvaluatingDerivation,
        )
        .await;
        seated.sort_by_key(|(_, key, _)| (*key == primary) == first_job_lost);
        let (worker, lost, assignment) = seated.pop().expect("a worker holds the job");
        for (worker, key, assignment) in &seated {
            case.complete(worker, key, *assignment, Vec::new(), 0).await;
        }
        case.scheduler
            .shards_taken_after_drop
            .record_dropped_result(worker, &primary);

        case.db
            .execute(
                "ALTER TABLE evaluation ADD CONSTRAINT status_locked \
                 CHECK (waiting_reason IS NULL) NOT VALID",
            )
            .await;
        let transient = failure(BuildFailureKind::Transient);
        case.fail(worker, &lost, assignment, transient).await;
        case.db
            .execute("ALTER TABLE evaluation DROP CONSTRAINT status_locked")
            .await;
        assert_eq!(
            cluster_state(&case, c).await,
            (ClusterJobStatus::Running, 1),
            "first job lost: {first_job_lost}"
        );

        case.plan_clusters().await;
        case.refresh_waiting_state().await;
        assert_eq!(
            case.evaluation(e1).await.status,
            EvaluationStatus::Queued,
            "first job lost: {first_job_lost}"
        );
        assert_eq!(cluster_state(&case, c).await, (ClusterJobStatus::Queued, 1));
        assert_eq!(has_split_plan_and_shard_count(&case).await, (false, 0));
        case.signals(W1);
        case.signals(W2);
        case.finish().await;
    }
}

#[tokio::test]
async fn failed_evaluation_on_one_worker_after_a_failed_split_starts_no_third_way() {
    let (c, e1, _) = cluster_ids();
    let given = split_of_three(c, e1).cluster_option(c, |cluster| cluster.retry_budget = 0);
    let case = SchedulerCase::start(given).await;
    let primary = eval_key(e1);
    for worker in two_workers_accept_member_jobs(&case).await {
        case.disconnect(worker.0).await;
    }
    assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Queued);
    case.connect(W1, w_network_eval()).await;

    let assignment = assign_one_normal_job_to_w1(&case).await;
    let permanent = failure(BuildFailureKind::Permanent).error("attribute 'a' missing");
    case.fail(W1, &primary, assignment.assignment_id(), permanent)
        .await;

    assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Failed);
    case.assign_queued_evals().await;
    assert!(!case.pending(&primary).await);
    case.finish().await;
}

#[tokio::test]
async fn permanent_error_of_the_first_split_job_fails_the_evaluation_at_once() {
    for planned in [false, true] {
        let (c, e1, _) = cluster_ids();
        let case = SchedulerCase::start(split_of_three(c, e1)).await;
        let primary = eval_key(e1);
        store_only_task_one_worker_time(&case).await;
        let mut seated = two_workers_accept_member_jobs(&case).await;
        if planned {
            record_single_shard_eval(&case, &primary).await;
            seated.sort_by_key(|(_, key, _)| *key == primary);
        } else {
            seated.retain(|(_, key, _)| *key == primary);
        }

        for (worker, key, assignment) in &seated {
            let reported = if *key == primary {
                failure(BuildFailureKind::Permanent).error("attribute 'a' missing")
            } else {
                failure(BuildFailureKind::Transient).error("out of memory")
            };
            case.fail(worker, key, *assignment, reported).await;
        }

        assert_eq!(cluster_state(&case, c).await, (ClusterJobStatus::Failed, 1));
        assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Failed);
        let messages = case.messages(e1).await;
        assert!(
            matches!(&messages[..], [only] if only.message.contains("attribute 'a' missing")),
            "planned {planned}: {messages:?}"
        );
        case.assign_queued_evals().await;
        assert!(!case.pending(&primary).await);
        assert_eq!(
            recent_eval_ms_for_worker_count(&case, 3).await.len(),
            usize::from(planned)
        );
        case.signals(W1);
        case.signals(W2);
        case.finish().await;
    }
}

#[tokio::test]
async fn aborted_split_evaluation_starts_nothing_and_stores_no_time() {
    let (c, e1, _) = cluster_ids();
    let given = split_of_three(c, e1).cluster_option(c, |cluster| cluster.retry_budget = 0);
    let case = SchedulerCase::start(given).await;
    store_only_task_one_worker_time(&case).await;
    let seated = two_workers_accept_member_jobs(&case).await;

    case.abort_evaluation(e1).await;
    for (worker, key, assignment) in &seated {
        let transient = failure(BuildFailureKind::Transient);
        case.fail(worker, key, *assignment, transient).await;
    }
    case.assign_queued_evals().await;

    assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Aborted);
    assert!(!case.pending(&eval_key(e1)).await);
    assert!(recent_eval_ms_for_worker_count(&case, 3).await.is_empty());
    case.signals(W1);
    case.signals(W2);
    case.finish().await;
}

#[tokio::test]
async fn split_with_failed_shards_is_evaluated_once_more_on_one_worker() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let primary = eval_key(e1);
    store_only_task_one_worker_time(&case).await;
    let seated = two_workers_accept_member_jobs(&case).await;
    record_single_shard_eval(&case, &primary).await;
    request_shard_until_failed(&case, find_other_job(&seated, &primary)).await;
    assert!(case.messages(e1).await.is_empty());
    for (worker, key, assignment) in &seated {
        case.report_eval_stats(worker, key, eval_stats_report_with_one_entry_and_node())
            .await;
        case.complete(worker, key, *assignment, Vec::new(), 0).await;
    }

    assert_eq!(cluster_state(&case, c).await, (ClusterJobStatus::Failed, 1));
    assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Queued);
    assert_eq!(recent_eval_ms_for_worker_count(&case, 3).await.len(), 1);
    for table in [
        "eval_cost_report",
        "evaluation_attr_cost",
        "flake_output_node",
    ] {
        let rows = case.count(&format!("SELECT count(*) FROM {table}")).await;
        assert_eq!(rows, 0, "{table}");
    }
    case.signals(W1);
    case.signals(W2);
    case.disconnect(W2).await;

    let assignment = assign_one_normal_job_to_w1(&case).await;
    case.advance_evaluation(W1, &primary, EvaluationStatus::EvaluatingDerivation)
        .await;
    case.report_eval_result(W1, &primary, reported_derivations(&[A]))
        .await;
    case.complete(W1, &primary, assignment.assignment_id(), Vec::new(), 0)
        .await;
    assert_evaluation_building_without_error(&case, e1).await;
    case.finish().await;
}

#[tokio::test]
async fn split_with_failed_shards_keeps_its_result_after_a_permanent_or_refused_first_job() {
    for refused in [false, true] {
        let (c, e1, _) = cluster_ids();
        let case = SchedulerCase::start(split_of_three(c, e1)).await;
        let primary = eval_key(e1);
        let seated = two_workers_accept_member_jobs(&case).await;
        let companion = find_other_job(&seated, &primary);
        let first = seated.iter().find(|(_, key, _)| *key == primary).unwrap();
        record_single_shard_eval(&case, &primary).await;
        request_shard_until_failed(&case, companion).await;
        case.advance_evaluation(first.0, &primary, EvaluationStatus::EvaluatingDerivation)
            .await;

        if refused {
            report_refused_without_status_write(&case, first).await;
            case.complete(first.0, &primary, first.2, Vec::new(), 0)
                .await;
        } else {
            let permanent = failure(BuildFailureKind::Permanent).error("attribute 'a' missing");
            case.fail(first.0, &primary, first.2, permanent).await;
        }
        case.complete(companion.0, &companion.1, companion.2, Vec::new(), 0)
            .await;

        let (cluster, evaluation) = (cluster_state(&case, c).await, case.evaluation(e1).await);
        assert_eq!(cluster, (ClusterJobStatus::Completed, 1));
        assert_eq!(evaluation.status, EvaluationStatus::Failed);
        let messages = case.messages(e1).await;
        assert!(
            messages
                .iter()
                .any(|m| m.message.contains("evaluation lost its worker")),
            "refused {refused}: {messages:?}"
        );
        case.signals(W1);
        case.signals(W2);
        case.finish().await;
    }
}

#[tokio::test]
async fn split_members_leave_out_skipped_attributes() {
    let (c, e1, _) = cluster_ids();
    let given = split_of_three(c, e1)
        .wildcard("checks.*.*")
        .evaluation_option(|evaluation| {
            evaluation.skipped_attributes = vec!["checks.x86_64-linux.\"vm.api\"".into()];
        });
    let case = SchedulerCase::start(given).await;
    case.connect(W1, w_network_eval()).await;
    case.connect(W2, w_eval()).await;
    case.assign_queued_evals().await;
    case.limit_above_used_returns_none(W1, JobKind::Flake).await;
    case.limit_above_used_returns_none(W2, JobKind::Flake).await;
    case.plan_clusters().await;

    for (worker, key) in [(W1, eval_key(e1)), (W2, format!("{}:1", eval_key(e1)))] {
        let (_, job) = case.take_cluster_job(worker, &key).await;
        let Job::Flake(job) = job else {
            panic!("{key} is an evaluation job")
        };
        assert_eq!(
            job.wildcards,
            ["checks.*.*", "!checks.x86_64-linux.\"vm.api\""],
            "{key}"
        );
        case.signals(worker);
    }
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn a_split_member_gets_no_second_evaluation() {
    let (c, e1, e2) = cluster_ids();
    let given = split_of_three(c, e1)
        .evalq(e2)
        .evaluation_status(EvaluationStatus::Waiting);
    let case = SchedulerCase::start(given).await;
    let seated = two_workers_accept_member_jobs(&case).await;
    let queue_e2 = format!(
        "UPDATE evaluation SET status = {} WHERE id = '{e2}'",
        EvaluationStatus::Queued as i32
    );
    case.db.execute(&queue_e2).await;
    case.assign_queued_evals().await;
    assert!(
        case.pending(&eval_key(e2)).await,
        "E2 waits as a single job"
    );

    for worker in [W1, W2] {
        assert!(
            case.job_limit(worker, JobKind::Flake, 2).await.is_empty(),
            "{worker} is a split member"
        );
    }

    for (worker, key, assignment) in &seated {
        case.complete(worker, key, *assignment, Vec::new(), 0).await;
    }
    let after = case.job_limit(W1, JobKind::Flake, 2).await;
    assert_eq!(
        after.iter().map(|a| a.job_id()).collect::<Vec<_>>(),
        vec![eval_key(e2)],
        "E2 starts after the split evaluation"
    );
    case.signals(W1);
    case.signals(W2);
    case.finish().await;
}

#[tokio::test]
async fn second_instance_reports_reconnected_dispatch_row_unknown() {
    let (c, e1, e2) = cluster_ids();
    let case = SchedulerCase::start(shape().cl2(c, e1, e2, A, A_OUT)).await;
    let second = case.second_instance().await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    case.assign_queued_evals().await;
    case.admit_startable_moves().await;
    case.limit_above_used_returns_none(W1, JobKind::Flake).await;
    case.limit_above_used_returns_none(W2, JobKind::Build).await;
    case.plan_clusters().await;
    let rows = case.assignments(&eval_key(e1)).await;
    let [eval_row] = rows.as_slice() else {
        panic!("dj(eval:E1) has a single row, got {rows:?}");
    };

    second.connect_reclaiming(W1, w_all()).await;
    let reclaimed = second.reclaim(W1, &[eval_row.id]).await;

    assert!(
        reclaimed.reattached.is_empty()
            && reclaimed
                .unknown
                .iter()
                .map(|(id, _)| *id)
                .eq([eval_row.id]),
        "the member row is unknown to the second instance, got {reclaimed:?}"
    );
    let after_reclaim = case.assignments(&eval_key(e1)).await;
    assert_eq!(
        after_reclaim
            .iter()
            .map(|row| (row.id, row.worker_connection, row.finished_at))
            .collect::<Vec<_>>(),
        vec![(eval_row.id, eval_row.worker_connection, None)],
        "the member row stays on the connection of the first instance"
    );

    case.disconnect(W1).await;

    assert!(
        case.assignments(&eval_key(e1))
            .await
            .iter()
            .all(|row| row.finished_at.is_some()),
        "the disconnect on the first instance closes the member row"
    );
    second.finish().await;
    case.finish().await;
}

type AcceptedJob = (&'static str, String, DispatchedJobId);

#[tokio::test]
async fn waiting_split_member_is_answered_as_soon_as_there_is_work() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let primary = eval_key(e1);
    let seated = two_workers_accept_member_jobs(&case).await;
    let companion = find_other_job(&seated, &primary);
    let primary_job = seated
        .iter()
        .find(|(_, key, _)| *key == primary)
        .expect("a worker holds the first job");

    let source = send_request_change_check_reply(&case, companion, false, async {
        case.scheduler
            .record_eval_source(&primary, "/nix/store/source".into(), "fingerprint".into())
            .await
            .expect("the source is stored");
    });
    assert!(matches!(source.await, EvalShardOutcome::Source { .. }));

    let held = ["a shard".to_owned()];
    let busy = send_shard_request_check_reply(&case, companion, true, &held).await;
    assert!(matches!(busy, Some(EvalShardOutcome::Wait { .. })));

    let shard = send_request_change_check_reply(
        &case,
        companion,
        true,
        record_single_shard_eval(&case, &primary),
    );
    let EvalShardOutcome::Shard(shard) = shard.await else {
        panic!("the companion gets the only shard");
    };

    let finished = send_request_change_check_reply(&case, primary_job, true, async {
        let finished = FinishedShard {
            id: shard.id,
            deferred: Vec::new(),
        };
        case.scheduler
            .mark_shard_done_and_insert_deferred_shards(companion.0, &companion.1, finished)
            .await
            .expect("the shard is done");
    });
    assert_eq!(finished.await, EvalShardOutcome::Finished);

    case.signals(W1);
    case.signals(W2);
    case.finish().await;
}

#[tokio::test]
async fn waiting_request_of_a_disconnected_worker_takes_no_shard() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let primary = eval_key(e1);
    let seated = two_workers_accept_member_jobs(&case).await;
    let companion = find_other_job(&seated, &primary);

    let (reply, ()) = tokio::join!(
        send_shard_request_check_reply(&case, companion, true, &[]),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            case.disconnect(companion.0).await;
            record_single_shard_eval(&case, &primary).await;
        }
    );
    assert!(
        matches!(reply, Some(EvalShardOutcome::Wait { .. })),
        "{reply:?}"
    );
    assert_eq!(taken_shard_attempts(&case).await, Vec::<i16>::new());

    case.signals(W1);
    case.signals(W2);
    case.finish().await;
}

#[tokio::test]
async fn waiting_request_of_the_first_attempt_takes_no_shard_of_the_second_attempt() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let primary = eval_key(e1);
    let seated = two_workers_accept_member_jobs(&case).await;
    let before = find_other_job(&seated, &primary);

    let second_attempt = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let seated = fail_primary_then_two_workers_accept_member_jobs(&case, &seated).await;
        let after = find_other_job(&seated, &primary);
        assert_eq!((before.0, &before.1), (after.0, &after.1));
        assert_ne!(before.2, after.2);
        tokio::join!(
            send_shard_request_check_reply(&case, after, true, &[]),
            async {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                record_single_shard_eval(&case, &primary).await;
            }
        )
        .0
    };
    let (old, new) = tokio::join!(
        send_shard_request_check_reply(&case, before, true, &[]),
        second_attempt
    );

    assert!(!matches!(old, Some(EvalShardOutcome::Shard(_))), "{old:?}");
    assert!(matches!(new, Some(EvalShardOutcome::Shard(_))), "{new:?}");
    assert_eq!(taken_shard_attempts(&case).await, [0]);
    case.signals(W1);
    case.signals(W2);
    case.finish().await;
}

#[tokio::test]
async fn second_request_of_a_split_member_ends_its_waiting_first_request() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let primary = eval_key(e1);
    let seated = two_workers_accept_member_jobs(&case).await;
    let companion = find_other_job(&seated, &primary);

    let second_request = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        send_shard_request_check_reply(&case, companion, true, &[]).await
    };
    let plan = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        record_single_shard_eval(&case, &primary).await;
    };
    let (first, second, ()) = tokio::join!(
        send_shard_request_check_reply(&case, companion, true, &[]),
        second_request,
        plan
    );

    assert_eq!(first, None);
    assert!(
        matches!(second, Some(EvalShardOutcome::Shard(_))),
        "{second:?}"
    );
    assert_eq!(taken_shard_attempts(&case).await, [0]);
    case.signals(W1);
    case.signals(W2);
    case.finish().await;
}

#[tokio::test]
async fn waiting_request_takes_no_shard_after_the_end_of_its_evaluation() {
    for abort in [true, false] {
        let (c, e1, _) = cluster_ids();
        let case = SchedulerCase::start(split_of_three(c, e1)).await;
        let primary = eval_key(e1);
        let seated = two_workers_accept_member_jobs(&case).await;
        let companion = find_other_job(&seated, &primary);

        let end_evaluation = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if abort {
                case.abort_evaluation(e1).await;
            } else {
                case.scheduler
                    .mark_evaluation_failed_with_message(e1, "a test ends the evaluation")
                    .await
                    .expect("the evaluation fails");
            }
            record_single_shard_eval(&case, &primary).await;
        };
        let (reply, ()) = tokio::join!(
            send_shard_request_check_reply(&case, companion, true, &[]),
            end_evaluation
        );

        assert!(
            matches!(
                reply,
                Some(EvalShardOutcome::Finished | EvalShardOutcome::Wait { .. })
            ),
            "abort {abort}: {reply:?}"
        );
        assert_eq!(taken_shard_attempts(&case).await, Vec::<i16>::new());
        case.signals(W1);
        case.signals(W2);
        case.finish().await;
    }
}

#[tokio::test]
async fn waiting_request_takes_no_shard_after_a_server_restart() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let primary = eval_key(e1);
    let seated = two_workers_accept_member_jobs(&case).await;
    let companion = find_other_job(&seated, &primary);

    let restart = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        case.restart_server().await;
        record_single_shard_eval(&case, &primary).await;
    };
    let (reply, ()) = tokio::join!(
        send_shard_request_check_reply(&case, companion, true, &[]),
        restart
    );

    assert!(
        matches!(reply, Some(EvalShardOutcome::Wait { .. })),
        "{reply:?}"
    );
    assert_eq!(taken_shard_attempts(&case).await, Vec::<i16>::new());
    case.signals(W1);
    case.signals(W2);
    case.finish().await;
}

#[tokio::test]
async fn split_evaluation_reassigns_shard_after_lost_result_and_restart() {
    let (c, e1, _) = cluster_ids();
    let stopped = SchedulerCase::start(split_of_three(c, e1)).await;
    let primary = eval_key(e1);
    let seated = two_workers_accept_member_jobs(&stopped).await;
    record_single_shard_eval(&stopped, &primary).await;
    let companion = find_other_job(&seated, &primary);
    let taken = send_shard_request_check_reply(&stopped, companion, true, &[]).await;
    assert!(
        matches!(taken, Some(EvalShardOutcome::Shard(_))),
        "{taken:?}"
    );

    let case = stopped.second_instance().await;
    stopped.write_stopped_instance_unlocked().await;
    case.run_dead_instance_pass().await;
    case.assign_queued_evals().await;
    case.plan_clusters().await;
    let seated = two_workers_accept_member_jobs(&case).await;
    let companion = find_other_job(&seated, &primary);
    let first = seated
        .iter()
        .find(|(_, key, _)| *key == primary)
        .expect("a worker holds the first job");

    let of_first = send_shard_request_check_reply(&case, first, true, &[]).await;
    assert!(
        matches!(of_first, Some(EvalShardOutcome::Wait { .. })),
        "{of_first:?}"
    );
    let again = send_shard_request_check_reply(&case, companion, true, &[]).await;
    assert!(
        matches!(again, Some(EvalShardOutcome::Shard(_))),
        "{again:?}"
    );
    assert_eq!(taken_shard_attempts(&case).await, [1]);
    assert!(case.evaluation(e1).await.status.is_active());
    case.signals(W1);
    case.signals(W2);
    case.finish().await;
    stopped.finish().await;
}

#[tokio::test]
async fn waiting_request_gets_a_shard_of_a_plan_that_another_server_instance_stored() {
    let (c, e1, _) = cluster_ids();
    let case = SchedulerCase::start(split_of_three(c, e1)).await;
    let second = case.second_instance().await;
    let primary = eval_key(e1);
    let seated = two_workers_accept_member_jobs(&case).await;
    let companion = find_other_job(&seated, &primary);

    let (reply, ()) = tokio::join!(
        send_shard_request_check_reply(&case, companion, true, &[]),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            record_single_shard_eval(&second, &primary).await;
        }
    );

    assert!(
        matches!(reply, Some(EvalShardOutcome::Shard(_))),
        "{reply:?}"
    );
    assert_eq!(taken_shard_attempts(&case).await, [0]);
    case.signals(W1);
    case.signals(W2);
    second.finish().await;
    case.finish().await;
}

async fn send_shard_request_check_reply(
    case: &SchedulerCase,
    (worker, job, assignment): &AcceptedJob,
    have_source: bool,
    held: &[String],
) -> Option<EvalShardOutcome> {
    case.scheduler
        .reply_when_work_ready(worker, job, *assignment, have_source, held, Vec::new)
        .await
        .expect("a reply")
}

async fn send_request_change_check_reply(
    case: &SchedulerCase,
    member: &AcceptedJob,
    have_source: bool,
    change: impl Future<Output = ()>,
) -> EvalShardOutcome {
    let (worker, job, assignment) = member;
    let mut scheduler = case.scheduler.as_ref().clone();
    scheduler.waiting_requests_by_job.max_recheck_wait = Duration::from_secs(3600);
    let request =
        scheduler.reply_when_work_ready(worker, job, *assignment, have_source, &[], Vec::new);
    let change = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        change.await;
    };
    let answered = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(request, change).0
    });
    let reply = answered
        .await
        .expect("the change ends the wait without a look at the clock");

    reply
        .expect("a reply")
        .expect("the request was not replaced")
}

fn find_other_job<'a>(seated: &'a [AcceptedJob], primary: &str) -> &'a AcceptedJob {
    seated
        .iter()
        .find(|(_, key, _)| key != primary)
        .expect("a worker holds a companion job")
}

async fn fail_primary_then_two_workers_accept_member_jobs(
    case: &SchedulerCase,
    seated: &[AcceptedJob],
) -> Vec<AcceptedJob> {
    let (worker, primary, assignment) = seated
        .iter()
        .find(|(_, key, _)| key.matches(':').count() == 1)
        .expect("a worker holds the first job");
    let transient = failure(BuildFailureKind::Transient);
    case.fail(worker, primary, *assignment, transient).await;
    case.signals(W1);
    case.signals(W2);

    accept_member_jobs(case, &[W1, W2]).await
}

async fn report_refused_without_status_write(case: &SchedulerCase, (worker, job, _): &AcceptedJob) {
    case.db
        .execute(
            "ALTER TABLE evaluation ADD CONSTRAINT refuse_failed CHECK (status <> 6) NOT VALID",
        )
        .await;
    case.scheduler
        .mark_evaluation_failed_for_refused_message(worker, job, "too large")
        .await
        .expect_err("the constraint refuses the status");
    case.db
        .execute("ALTER TABLE evaluation DROP CONSTRAINT refuse_failed")
        .await;
}

async fn move_to_evaluating_derivation(case: &SchedulerCase, seated: &[AcceptedJob]) {
    let (worker, primary, _) = seated
        .iter()
        .find(|(_, key, _)| key.matches(':').count() == 1)
        .expect("a worker holds the first job");
    case.advance_evaluation(worker, primary, EvaluationStatus::EvaluatingDerivation)
        .await;
}

async fn derivation_text_and_producer_count(case: &SchedulerCase) -> (i64, i64) {
    (
        case.count("SELECT count(*) FROM derivation_text").await,
        case.count("SELECT count(*) FROM derivation_text_producer")
            .await,
    )
}

async fn taken_shard_attempts(case: &SchedulerCase) -> Vec<i16> {
    case.db
        .rows::<eval_shard::Entity>()
        .await
        .iter()
        .filter(|shard| shard.taken_job.is_some() || shard.attempts > 0)
        .map(|shard| shard.attempts)
        .collect()
}

fn split_of_three(
    cluster: ClusterJobId,
    evaluation: EvaluationId,
) -> gradient_fixtures::shape::Shape {
    shape()
        .evalq(evaluation)
        .split_member_of(cluster, SPLIT_PRIMARY_ROLE, 0)
        .split_member_of(cluster, SPLIT_COMPANION_ROLE, 1)
        .split_member_of(cluster, SPLIT_COMPANION_ROLE, 2)
        .eval_split_of(cluster)
        .cluster(cluster, false, 2, ClusterJobStatus::Queued, 0, ago(0))
        .cluster_option(cluster, |c| {
            c.dissolve_after = Some(gradient_types::now() + chrono::TimeDelta::seconds(30));
        })
}

async fn two_workers_accept_member_jobs(case: &SchedulerCase) -> Vec<AcceptedJob> {
    case.connect(W1, w_network_eval()).await;
    case.connect(W2, w_eval()).await;
    accept_member_jobs(case, &[W1, W2]).await
}

async fn accept_member_jobs(case: &SchedulerCase, workers: &[&'static str]) -> Vec<AcceptedJob> {
    case.assign_queued_evals().await;
    for worker in workers {
        case.limit_above_used_returns_none(worker, JobKind::Flake)
            .await;
    }
    case.plan_clusters().await;
    let mut seated = Vec::new();
    for &worker in workers {
        let key = case
            .signals(worker)
            .into_iter()
            .find_map(|signal| match signal {
                SessionSignal::ClusterAssign { job_id } => Some(job_id),
                _ => None,
            })
            .expect("each worker got a split member");
        let assignment = case.take_cluster_assignment(worker, &key).await;
        case.accept(worker, &key).await;
        seated.push((worker, key, assignment.assignment_id));
    }

    seated
}

async fn record_single_shard_eval(case: &SchedulerCase, primary: &str) {
    case.scheduler
        .record_eval_source(primary, "/nix/store/source".into(), "fingerprint".into())
        .await
        .expect("the source is stored");
    let shard = EvalShardSpec {
        pattern: "packages.*".into(),
        set: vec!["packages.a".into()],
        children: None,
    };
    case.scheduler
        .record_eval_plan(primary, vec![shard])
        .await
        .expect("the plan is stored");
}

async fn request_shard_until_failed(case: &SchedulerCase, member: &AcceptedJob) {
    for _ in 0..MAX_SHARD_ATTEMPTS {
        let reply = send_shard_request_check_reply(case, member, true, &[]).await;
        assert!(
            matches!(reply, Some(EvalShardOutcome::Shard(_))),
            "{reply:?}"
        );
    }
    let reply = send_shard_request_check_reply(case, member, true, &[]).await;
    assert_eq!(reply, Some(EvalShardOutcome::Finished));
}

async fn assign_one_normal_job_to_w1(case: &SchedulerCase) -> Assignment {
    case.assign_queued_evals().await;
    let mut assignments = case.job_limit(W1, JobKind::Flake, 1).await;
    assert_eq!(assignments.len(), 1);
    assignments.remove(0)
}

fn reported_derivations(paths: &[&str]) -> Vec<DiscoveredDerivation> {
    paths
        .iter()
        .map(|path| with_attr(drv(path, &[]), &attr_of(path)))
        .collect()
}

async fn assert_evaluation_building_without_error(case: &SchedulerCase, evaluation: EvaluationId) {
    let messages = case.messages(evaluation).await;
    assert!(
        messages
            .iter()
            .all(|m| m.level != gradient_entity::evaluation_message::MessageLevel::Error),
        "{messages:?}"
    );
    assert_eq!(
        case.evaluation(evaluation).await.status,
        EvaluationStatus::Building
    );
}

async fn store_only_task_one_worker_time(case: &SchedulerCase) {
    case.db
        .execute(
            "INSERT INTO eval_task_cost \
                 (task, worker_count, recent_eval_ms, evaluations_since_chosen) \
             SELECT id, 1, ARRAY[20000]::float8[], 0 FROM task",
        )
        .await;
}

async fn recent_eval_ms_for_worker_count(case: &SchedulerCase, worker_count: i16) -> Vec<f64> {
    case.db
        .rows::<eval_task_cost::Entity>()
        .await
        .into_iter()
        .filter(|row| row.worker_count == worker_count)
        .flat_map(|row| row.recent_eval_ms)
        .collect()
}

fn eval_stats_report_with_one_entry_and_node() -> EvalStatsReport {
    EvalStatsReport {
        per_entry_point: vec![EvalAttrCost {
            attr: "packages.a".into(),
            ..Default::default()
        }],
        flake_nodes: vec![FlakeOutputNode {
            path: "packages".into(),
            name: "packages".into(),
            ..Default::default()
        }],
        subtrees: vec![EvalSubtreeCost {
            path: vec!["packages".into()],
            attrs: 1,
            eval_ms: 5,
        }],
        ..Default::default()
    }
}

async fn has_split_plan_and_shard_count(case: &SchedulerCase) -> (bool, usize) {
    let splits = case.db.rows::<eval_split::Entity>().await;
    let shards = case.db.rows::<eval_shard::Entity>().await;
    (
        splits.iter().any(|split| split.planned_at.is_some()),
        shards.len(),
    )
}

async fn set_split_creator(case: &SchedulerCase, creator: ServerInstanceId) {
    case.db
        .execute(&format!(
            "UPDATE cluster_job SET creator_server_instance = '{creator}'"
        ))
        .await;
}

async fn expire_split_evaluations(case: &SchedulerCase) {
    case.db
        .execute("UPDATE cluster_job SET dissolve_after = now() AT TIME ZONE 'UTC' - interval '1 second'")
        .await;
}

async fn split_indexes(case: &SchedulerCase, cluster: ClusterJobId) -> Vec<i16> {
    let mut indexes: Vec<i16> = case
        .db
        .rows::<cluster_member::Entity>()
        .await
        .into_iter()
        .filter(|m| m.cluster_job == cluster)
        .filter_map(|m| m.eval_index)
        .collect();
    indexes.sort_unstable();
    indexes
}

struct Claimed {
    attempt: ClusterAttemptId,
    eval: ClusterAssignment,
    build: ClusterAssignment,
}

fn cluster_ids() -> (ClusterJobId, EvaluationId, EvaluationId) {
    (
        ClusterJobId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    )
}

fn seconds(secs: u64) -> NonZeroU64 {
    NonZeroU64::new(secs).expect("a positive number of seconds")
}

async fn claim(case: &SchedulerCase, cluster: ClusterJobId, e1: EvaluationId) -> Claimed {
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    case.assign_queued_evals().await;
    case.admit_startable_moves().await;
    case.limit_above_used_returns_none(W1, JobKind::Flake).await;
    case.limit_above_used_returns_none(W2, JobKind::Build).await;
    case.plan_clusters().await;
    let attempt = only_attempt(case, cluster).await.id;
    let eval = case.take_cluster_assignment(W1, &eval_key(e1)).await;
    let build = case.take_cluster_assignment(W2, &case.key(A).await).await;
    case.signals(W1);
    case.signals(W2);
    case.check("the claim").await;
    Claimed {
        attempt,
        eval,
        build,
    }
}

async fn start(case: &SchedulerCase, cluster: ClusterJobId, e1: EvaluationId) -> Claimed {
    let claimed = claim(case, cluster, e1).await;
    case.accept(W1, &eval_key(e1)).await;
    case.accept(W2, &case.key(A).await).await;
    case.signals(W1);
    case.signals(W2);
    case.check("the start").await;
    claimed
}

async fn only_attempt(
    case: &SchedulerCase,
    cluster: ClusterJobId,
) -> gradient_entity::cluster_attempt::Model {
    let attempts = case.cluster_attempts(cluster).await;
    let [attempt] = attempts.as_slice() else {
        panic!("cluster {cluster} has a single attempt, got {attempts:?}");
    };
    attempt.clone()
}

async fn cluster_state(case: &SchedulerCase, cluster: ClusterJobId) -> (ClusterJobStatus, i32) {
    let row = case.cluster(cluster).await;
    (row.status, row.attempts)
}

async fn cluster_rows(
    case: &SchedulerCase,
    cluster: ClusterJobId,
    keys: &[&str],
) -> (
    Vec<gradient_entity::cluster_attempt::Model>,
    gradient_entity::cluster_job::Model,
    Vec<gradient_entity::dispatched_job::Model>,
) {
    let mut rows = Vec::new();
    for key in keys {
        rows.extend(case.assignments(key).await);
    }
    (
        case.cluster_attempts(cluster).await,
        case.cluster(cluster).await,
        rows,
    )
}

async fn row_outcomes(case: &SchedulerCase, key: &str) -> Vec<Option<DispatchedJobOutcome>> {
    case.assignments(key)
        .await
        .into_iter()
        .map(|r| r.outcome)
        .collect()
}

async fn seeded_member_outcomes(case: &SchedulerCase) -> Vec<Option<DispatchedJobOutcome>> {
    let mut outcomes = Vec::new();
    for worker in SEEDED_MEMBERS {
        outcomes.extend(
            case.assignments_of(worker)
                .await
                .into_iter()
                .map(|r| r.outcome),
        );
    }
    outcomes
}

async fn present_members(case: &SchedulerCase, cluster: ClusterJobId) -> Vec<String> {
    let mut keys: Vec<String> = case
        .waiting_cluster(cluster)
        .await
        .map(|w| {
            w.members
                .iter()
                .filter(|m| m.job.is_some())
                .map(|m| m.key.clone())
                .collect()
        })
        .unwrap_or_default();
    keys.sort();
    keys
}

async fn assert_members_return(
    case: &SchedulerCase,
    cluster: ClusterJobId,
    eval: &str,
    build: &str,
    after: &str,
) {
    let mut expected = vec![eval.to_owned(), build.to_owned()];
    expected.sort();
    assert_eq!(
        present_members(case, cluster).await,
        expected,
        "{after}: members in the book"
    );
    for key in [eval, build] {
        assert!(!case.pending(key).await, "{after}: pending({key})");
        assert!(case.tracked(key).await, "{after}: tracked({key})");
    }
}

fn peer(role: &str, worker: &str) -> ClusterPeer {
    ClusterPeer {
        role: role.into(),
        index: 0,
        worker: worker.into(),
        zone: None,
        endpoint: None,
    }
}

fn aborts_cluster(signals: &[SessionSignal], attempt: ClusterAttemptId) -> bool {
    let attempt = attempt.to_string();
    matches!(
        signals.to_vec().as_slice(),
        [SessionSignal::AbortCluster { attempt: aborted, .. }] if *aborted == attempt
    )
}
