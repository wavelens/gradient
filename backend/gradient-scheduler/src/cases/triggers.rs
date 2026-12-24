/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_ci::ApplyOutcome;
use gradient_db::deliveries::pending::{self, Outcome};
use gradient_db::deliveries::trigger_fire::{
    TriggerFire, enqueue_or_increment_trigger_fire_for_post_request,
};
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::{self, AbortReason, EvaluationKind, EvaluationStatus};
use gradient_entity::ids::{CacheId, EvaluationId, ProjectNixChannelId, TaskTriggerId};
use gradient_entity::pending_delivery::{self, DeliveryLocation, PendingDeliveryKind};
use gradient_entity::task::ConcurrencyPolicy;
use gradient_entity::task_trigger::TriggerType;
use gradient_entity::{channel_trigger_version, commit, task};
use gradient_fixtures::rows;
use gradient_fixtures::shape::{Shape, shape};
use gradient_pool::session_port::SessionSignal;
use gradient_types::WaitingReason;
use gradient_types::branch_key;
use gradient_wire::types::{BuildFailureKind, JobKind};
use sea_orm::{ConnectionTrait, EntityTrait, IntoActiveModel};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{
    A, A_OUT, B, B_OUT, C, C_OUT, CaseShapes, D, D_OUT, GitRepo, N, N_OUT, P, P_OUT, S, S_OUT,
    SchedulerCase, ago, attr_of, computed_out_output_path_hash, drv, drv_path, eval_key, failure,
    is_recent, output_nar, polling, test_derivation_store_file_name, time_trigger, w_all,
    with_attr, with_output,
};

const W1: &str = "w1";
const W2: &str = "w2";
const W3: &str = "w3";

#[tokio::test]
async fn t01_a_due_polling_trigger_gets_a_single_undelivered_firing() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(due_polling(e0, t1, &repo)).await;
    let evaluations = case.evaluations().await;

    case.fire_once().await;
    let deliveries = case.deliveries().await;
    let [row] = deliveries.as_slice() else {
        panic!("after 1: a single pending_delivery row, got {deliveries:?}");
    };
    let firing = TriggerFire {
        trigger: t1,
        last_fired_at: None,
        requires_force_evaluation: false,
    };
    assert_eq!(
        (
            row.kind,
            row.key.clone(),
            row.payload.clone(),
            row.attempts,
            row.delivered_at,
        ),
        (
            PendingDeliveryKind::TriggerFire,
            firing.key(),
            serde_json::to_value(firing).expect("a trigger fire payload"),
            0,
            None,
        ),
        "after 1: pending_delivery"
    );
    assert!(
        is_recent(row.next_attempt_at),
        "after 1: next_attempt_at ~now"
    );
    assert_eq!(
        case.trigger(t1).await.last_fired_at,
        None,
        "after 1: task_trigger(T1).last_fired_at"
    );
    assert_eq!(
        case.evaluations().await,
        evaluations,
        "after 1: evaluation rows unchanged"
    );
    case.check("step 1").await;

    case.fire_once().await;
    assert_eq!(
        case.deliveries().await.len(),
        1,
        "after 2: pending_delivery rows"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn t02_two_instances_firing_a_due_trigger_leave_a_single_delivery() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(due_polling(e0, t1, &repo)).await;
    let second = case.second_instance().await;

    case.fire_once().await;
    second.fire_once().await;
    let key = TriggerFire {
        trigger: t1,
        last_fired_at: None,
        requires_force_evaluation: false,
    }
    .key();
    let firings: Vec<_> = case
        .deliveries()
        .await
        .into_iter()
        .filter(|d| d.kind == PendingDeliveryKind::TriggerFire && d.key == key)
        .collect();
    assert_eq!(firings.len(), 1, "after 1: TriggerFire rows of T1");
    case.check("step 1").await;
    second.check("step 1").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn t03_only_the_due_time_trigger_fires() {
    let e0 = EvaluationId::now_v7();
    let [t1, t2, t3, t4] = [(); 4].map(|()| TaskTriggerId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .evaluation(e0)
            .evaluation_status(EvaluationStatus::Completed)
            .trigger(
                t1,
                TriggerType::Polling,
                polling(3600, None),
                true,
                Some(ago(600)),
            )
            .trigger(
                t2,
                TriggerType::Time,
                time_trigger("0 0 0 1 1 *"),
                true,
                Some(ago(3600)),
            )
            .trigger(
                t3,
                TriggerType::Time,
                time_trigger("not a cron"),
                true,
                None,
            )
            .trigger(
                t4,
                TriggerType::Time,
                time_trigger("0 * * * * *"),
                true,
                Some(ago(120)),
            ),
    )
    .await;
    let key = TriggerFire {
        trigger: t4,
        last_fired_at: case.trigger(t4).await.last_fired_at,
        requires_force_evaluation: false,
    }
    .key();

    case.fire_once().await;
    let firings: Vec<_> = case
        .deliveries()
        .await
        .into_iter()
        .map(|d| (d.kind, d.key))
        .collect();
    assert_eq!(
        firings,
        vec![(PendingDeliveryKind::TriggerFire, key)],
        "after 1: pending_delivery"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t04_an_inactive_trigger_or_task_does_not_fire() {
    let (e0, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let (t1, t2) = (TaskTriggerId::now_v7(), TaskTriggerId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .evaluation(e0)
            .evaluation_status(EvaluationStatus::Completed)
            .trigger(t1, TriggerType::Polling, polling(60, None), false, None)
            .evaluation(e2)
            .evaluation_status(EvaluationStatus::Completed)
            .task_option(|t| t.active = false)
            .trigger(t2, TriggerType::Polling, polling(60, None), true, None),
    )
    .await;

    case.fire_once().await;
    assert_eq!(case.deliveries().await, vec![], "after 1: pending_delivery");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t05_a_delivery_with_an_outdated_last_fired_at_applies_nothing() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(
        shape()
            .evaluation(e0)
            .evaluation_status(EvaluationStatus::Completed)
            .repository(&repo.url())
            .trigger(
                t1,
                TriggerType::Polling,
                polling(60, Some("main")),
                true,
                Some(ago(600)),
            ),
    )
    .await;
    let fired_at = case.trigger(t1).await.last_fired_at;
    let evaluations = case.evaluations().await;
    case.enqueue_trigger_fire(t1, Some(ago(1200))).await;

    assert_eq!(
        case.deliver_trigger_fires().await,
        1,
        "after 1: delivered firings"
    );
    assert_eq!(
        case.evaluations().await,
        evaluations,
        "after 1: evaluation rows unchanged"
    );
    assert_eq!(
        case.trigger(t1).await.last_fired_at,
        fired_at,
        "after 1: task_trigger(T1).last_fired_at"
    );
    let deliveries = case.deliveries().await;
    let [row] = deliveries.as_slice() else {
        panic!("after 1: a single pending_delivery row, got {deliveries:?}");
    };
    assert!(row.delivered_at.is_some(), "after 1: delivered_at set");
    assert_eq!(
        (row.attempts, row.last_error.as_deref()),
        (0, None),
        "after 1: attempts, last_error"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t06_a_delivery_on_a_new_commit_creates_a_queued_evaluation() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(polled(
        e0,
        t1,
        &repo,
        &c0,
        EvaluationStatus::Completed,
        ConcurrencyPolicy::SoftAbort,
    ))
    .await;

    case.fire_once().await;
    case.check("step 1").await;

    case.deliver_trigger_fires().await;
    let task = case.db.task_of(e0).await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    let [e1] = fresh.as_slice() else {
        panic!("after 2: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(
        (
            e1.task,
            e1.status,
            e1.trigger,
            e1.kind,
            e1.concurrent,
            e1.previous,
        ),
        (
            Some(task),
            EvaluationStatus::Queued,
            Some(t1),
            EvaluationKind::Normal,
            false,
            Some(e0),
        ),
        "after 2: E1"
    );
    assert_eq!(commit_of(&case, e1).await, c1, "after 2: E1.commit");
    let last_evaluation = case
        .db
        .find::<task::Entity>(task)
        .await
        .expect("the task of E0")
        .last_evaluation;
    assert_eq!(
        last_evaluation,
        Some(e1.id),
        "after 2: task.last_evaluation"
    );
    assert!(
        case.trigger(t1).await.last_fired_at.is_some_and(is_recent),
        "after 2: task_trigger(T1).last_fired_at ~now"
    );
    let deliveries = firings(&case).await;
    let [row] = deliveries.as_slice() else {
        panic!("after 2: a single TriggerFire row, got {deliveries:?}");
    };
    assert!(row.delivered_at.is_some(), "after 2: delivered_at set");
    assert_eq!(row.attempts, 0, "after 2: attempts");
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn t07_a_head_already_evaluated_creates_nothing_and_still_stamps() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    repo.commit("c0");
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(polled(
        e0,
        t1,
        &repo,
        &c1,
        EvaluationStatus::Completed,
        ConcurrencyPolicy::SoftAbort,
    ))
    .await;
    let evaluations = case.evaluations().await.len();

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    assert_eq!(
        case.evaluations().await.len(),
        evaluations,
        "after 1: no new evaluation"
    );
    assert!(
        case.trigger(t1).await.last_fired_at.is_some_and(is_recent),
        "after 1: task_trigger(T1).last_fired_at ~now"
    );
    assert_eq!(
        undelivered(&case).await,
        vec![],
        "after 1: delivery delivered"
    );
    case.check("step 1").await;

    case.fire_once().await;
    assert_eq!(
        undelivered(&case).await,
        vec![],
        "after 2: undelivered pending_delivery rows"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn a_project_without_an_active_evaluator_starts_nothing_and_still_stamps() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c1 = repo.commit("c1");
    let c2 = repo.commit("c2");
    repo.push("main", &c2);
    let seed = polled(
        e0,
        t1,
        &repo,
        &c1,
        EvaluationStatus::Completed,
        ConcurrencyPolicy::SoftAbort,
    );
    let case =
        SchedulerCase::start_with(seed, |config| config.trust.require_active_evaluator = true)
            .await;
    let db = &case.scheduler.db.worker_db;
    let project = gradient_types::EProject::find()
        .one(db)
        .await
        .expect("the project loads")
        .expect("a project")
        .id;
    gradient_db::rows::insert::<gradient_types::ERole, _>(db, rows::admin_role())
        .await
        .expect("the role is written");
    gradient_db::rows::insert::<gradient_types::EProjectUser, _>(
        db,
        gradient_types::MProjectUser {
            project,
            ..rows::project_member(gradient_types::consts::BASE_ROLE_ADMIN_ID)
        },
    )
    .await
    .expect("the owner joins");
    db.execute_unprepared("UPDATE \"user\" SET active = false")
        .await
        .expect("the owner is deactivated");
    let evaluations = case.evaluations().await.len();

    case.fire_once().await;
    case.deliver_trigger_fires().await;

    assert_eq!(case.evaluations().await.len(), evaluations);
    assert!(case.trigger(t1).await.last_fired_at.is_some_and(is_recent));

    db.execute_unprepared("UPDATE \"user\" SET active = true")
        .await
        .expect("the owner is activated");
    db.execute_unprepared("UPDATE task_trigger SET last_fired_at = NULL")
        .await
        .expect("the trigger is due");
    db.execute_unprepared("DELETE FROM pending_delivery")
        .await
        .expect("the earlier firing is gone");
    case.fire_once().await;
    case.deliver_trigger_fires().await;
    assert_eq!(case.evaluations().await.len(), evaluations + 1);
    case.finish().await;
}

#[tokio::test]
async fn t08_a_failed_head_resolution_still_stamps_the_trigger() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .evaluation(e0)
            .evaluation_status(EvaluationStatus::Completed)
            .repository("/nonexistent/repository")
            .trigger(
                t1,
                TriggerType::Polling,
                polling(60, Some("main")),
                true,
                None,
            ),
    )
    .await;
    let evaluations = case.evaluations().await.len();

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fired_at = case.trigger(t1).await.last_fired_at;
    assert!(
        fired_at.is_some_and(is_recent),
        "after 1: task_trigger(T1).last_fired_at ~now"
    );
    assert_eq!(
        case.evaluations().await.len(),
        evaluations,
        "after 1: no evaluation"
    );
    let deliveries = case.deliveries().await;
    let [row] = deliveries.as_slice() else {
        panic!("after 1: a single pending_delivery row, got {deliveries:?}");
    };
    assert!(row.delivered_at.is_some(), "after 1: delivered_at set");
    assert_eq!(
        (row.attempts, row.last_error.as_deref()),
        (0, None),
        "after 1: attempts, last_error"
    );
    case.check("step 1").await;

    case.fire_once().await;
    assert_eq!(
        undelivered(&case).await,
        vec![],
        "after 2: undelivered pending_delivery rows"
    );
    case.check("step 2").await;

    assert_eq!(
        case.deliver_trigger_fires().await,
        0,
        "after 3: delivered firings"
    );
    assert_eq!(
        case.trigger(t1).await.last_fired_at,
        fired_at,
        "after 3: task_trigger(T1).last_fired_at"
    );
    assert_eq!(
        case.evaluations().await.len(),
        evaluations,
        "after 3: no evaluation"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn t09_the_second_consumer_of_a_firing_finds_the_stamp_moved() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(polled(
        e0,
        t1,
        &repo,
        &c0,
        EvaluationStatus::Completed,
        ConcurrencyPolicy::SoftAbort,
    ))
    .await;
    let second = case.second_instance().await;

    case.fire_once().await;
    case.check("step 1").await;
    second.check("step 1").await;

    second.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    let [e1] = fresh.as_slice() else {
        panic!("after 2: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(commit_of(&case, e1).await, c1, "after 2: E1.commit");
    let fired_at = case.trigger(t1).await.last_fired_at;
    assert!(
        fired_at.is_some_and(is_recent),
        "after 2: task_trigger(T1).last_fired_at ~now"
    );
    case.check("step 2").await;
    second.check("step 2").await;

    let deliveries = firings(&case).await;
    let [row] = deliveries.as_slice() else {
        panic!("after 2: a single TriggerFire row, got {deliveries:?}");
    };
    case.deliver_trigger_fire_again(row).await;
    assert_eq!(
        evaluations_besides(&case, &[e0]).await.len(),
        1,
        "after 3: new evaluations"
    );
    assert_eq!(
        case.trigger(t1).await.last_fired_at,
        fired_at,
        "after 3: task_trigger(T1).last_fired_at"
    );
    case.check("step 3").await;
    second.check("step 3").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn t10_soft_abort_aborts_the_eval_job_and_leaves_the_running_build() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(
        polled(
            e0,
            t1,
            &repo,
            &c0,
            EvaluationStatus::Queued,
            ConcurrencyPolicy::SoftAbort,
        )
        .startable(A, A_OUT),
    )
    .await;
    let a = evaluate_and_build_a(&case, e0).await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    let [e1] = fresh.as_slice() else {
        panic!("after 1: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(
        (commit_of(&case, e1).await, e1.status),
        (c1, EvaluationStatus::Queued),
        "after 1: E1"
    );
    let signals = case.signals(W1);
    assert!(
        matches!(signals.as_slice(), [SessionSignal::Abort { job_id, .. }] if *job_id == eval_key(e0)),
        "after 1: signals(W1) == [Abort{{eval:E0}}], got {signals:?}"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 1: sb(A).status"
    );
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "after 1: active(build:A)"
    );
    assert_eq!(
        case.evaluation(e0).await.status,
        EvaluationStatus::Aborted,
        "after 1: evaluation(E0).status"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t11_hard_abort_aborts_the_older_evaluation_like_the_api() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(hard_abort_seed(e0, t1, &repo, &c0)).await;
    let [a, b, c] = hard_abort_prefix(&case, e0).await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let aborted = case.evaluation(e0).await;
    assert_eq!(
        aborted.status,
        EvaluationStatus::Aborted,
        "after 1: evaluation(E0).status"
    );
    assert!(
        aborted.finished_at.is_some(),
        "after 1: evaluation(E0).finished_at set"
    );
    let fresh = evaluations_besides(&case, &[e0]).await;
    let [e1] = fresh.as_slice() else {
        panic!("after 1: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(
        (commit_of(&case, e1).await, e1.status),
        (c1, EvaluationStatus::Queued),
        "after 1: E1"
    );
    let signals = case.signals(W1);
    for key in [eval_key(e0), a] {
        assert!(
            signals
                .iter()
                .any(|s| matches!(s, SessionSignal::Abort { job_id, .. } if *job_id == key)),
            "after 1: signals(W1) contains Abort{{{key}}}, got {signals:?}"
        );
    }
    let signals = case.signals(W2);
    assert!(
        signals
            .iter()
            .any(|s| matches!(s, SessionSignal::Abort { job_id, .. } if *job_id == c)),
        "after 1: signals(W2) contains Abort{{build:C}}, got {signals:?}"
    );
    assert!(!case.pending(&b).await, "after 1: pending(build:B)");
    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::Aborted,
        "after 1: sb(B).status"
    );
    assert_eq!(case.import_waits(), 0, "after 1: import waits of r1");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t12_skip_drops_the_event_and_moves_the_stamp() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(
        polled(
            e0,
            t1,
            &repo,
            &c0,
            EvaluationStatus::Building,
            ConcurrencyPolicy::Skip,
        )
        .startable(A, A_OUT),
    )
    .await;
    let evaluations = case.evaluations().await.len();

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    assert_eq!(
        case.evaluations().await.len(),
        evaluations,
        "after 1: no new evaluation"
    );
    assert_eq!(
        case.evaluation(e0).await.status,
        EvaluationStatus::Building,
        "after 1: evaluation(E0).status"
    );
    assert!(
        case.trigger(t1).await.last_fired_at.is_some_and(is_recent),
        "after 1: task_trigger(T1).last_fired_at ~now"
    );
    assert_eq!(
        undelivered(&case).await,
        vec![],
        "after 1: delivery delivered"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t13_all_runs_the_new_evaluation_beside_the_old_one() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(
        polled(
            e0,
            t1,
            &repo,
            &c0,
            EvaluationStatus::Building,
            ConcurrencyPolicy::All,
        )
        .startable(A, A_OUT),
    )
    .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    let [e1] = fresh.as_slice() else {
        panic!("after 1: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(
        (e1.status, e1.concurrent),
        (EvaluationStatus::Queued, true),
        "after 1: E1"
    );
    assert_eq!(
        case.evaluation(e0).await.status,
        EvaluationStatus::Building,
        "after 1: evaluation(E0).status"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t14_push_and_pull_request_triggers_do_not_fire_from_the_pass() {
    let e0 = EvaluationId::now_v7();
    let (t1, t2) = (TaskTriggerId::now_v7(), TaskTriggerId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .evaluation(e0)
            .evaluation_status(EvaluationStatus::Completed)
            .trigger(
                t1,
                TriggerType::ReporterPush,
                serde_json::json!({}),
                true,
                None,
            )
            .trigger(
                t2,
                TriggerType::ReporterPullRequest,
                serde_json::json!({}),
                true,
                None,
            ),
    )
    .await;

    case.fire_once().await;
    assert_eq!(case.deliveries().await, vec![], "after 1: pending_delivery");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t15_a_hard_abort_spares_a_build_a_live_third_evaluation_wants() {
    let (e0, e9, t1) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        TaskTriggerId::now_v7(),
    );
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(
        hard_abort_seed(e0, t1, &repo, &c0)
            .evaluation(e9)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .entry_point(&attr_of(A))
            .job(),
    )
    .await;
    hard_abort_prefix(&case, e0).await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let signals = case.signals(W1);
    assert!(
        matches!(signals.as_slice(), [SessionSignal::Abort { job_id, .. }] if *job_id == eval_key(e0)),
        "after 1: signals(W1) == [Abort{{eval:E0}}], got {signals:?}"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 1: sb(A).status"
    );
    assert_eq!(
        case.evaluation(e9).await.status,
        EvaluationStatus::Building,
        "after 1: evaluation(E9).status"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t16_auto_aborts_the_older_evaluation_once_the_new_one_builds() {
    let (e1, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let test_derivation_drv_store_path =
        test_derivation_store_file_name(&with_attr(with_output(drv(S, &[]), S_OUT), &attr_of(S)));
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(
        polled(
            e1,
            t1,
            &repo,
            &c0,
            EvaluationStatus::Queued,
            ConcurrencyPolicy::Auto,
        )
        .startable(A, A_OUT)
        .startable(
            &test_derivation_drv_store_path,
            &computed_out_output_path_hash(&with_output(drv(S, &[]), S_OUT)),
        )
        .add_missing_cached_build_input(A, D, D_OUT),
    )
    .await;
    case.write_drv_nar_to_seeded_content_variant_object_key(&with_attr(
        with_output(drv(S, &[]), S_OUT),
        &attr_of(S),
    ))
    .await;
    let [a, s] = auto_prefix(&case, e1, &test_derivation_drv_store_path).await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e1]).await;
    let [e2] = fresh.as_slice() else {
        panic!("after 1: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(
        (commit_of(&case, e2).await, e2.status, e2.concurrent),
        (c1, EvaluationStatus::Queued, true),
        "after 1: E2"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::EvaluatingDerivation,
        "after 1: evaluation(E1).status"
    );
    let signals = case.signals(W1);
    assert!(
        !signals
            .iter()
            .any(|s| matches!(s, SessionSignal::Abort { .. })),
        "after 1: signals(W1) without Abort, got {signals:?}"
    );
    case.check("step 1").await;

    let (e2, k2) = (e2.id, eval_key(e2.id));
    let a2 = case.evalrun(W3, e2).await;
    case.advance_evaluation(W3, &k2, EvaluationStatus::EvaluatingDerivation)
        .await;
    case.report_eval_result(
        W3,
        &k2,
        vec![with_attr(with_output(drv(S, &[]), S_OUT), &attr_of(S))],
    )
    .await;
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::EvaluatingDerivation,
        "after 2: evaluation(E1).status"
    );
    case.signals(W3);
    case.check("step 2").await;

    case.complete(W3, &k2, a2, Vec::new(), 1).await;
    assert_eq!(
        case.evaluation(e2).await.status,
        EvaluationStatus::Building,
        "after 3: evaluation(E2).status"
    );
    let superseded = case.evaluation(e1).await;
    assert_eq!(
        (
            superseded.status,
            superseded.abort_reason,
            superseded.superseded_by
        ),
        (
            EvaluationStatus::Aborted,
            Some(AbortReason::Superseded),
            Some(e2)
        ),
        "after 3: evaluation(E1)"
    );
    let signals = case.signals(W1);
    for key in [eval_key(e1), a] {
        assert!(
            signals
                .iter()
                .any(|s| matches!(s, SessionSignal::Abort { job_id, .. } if *job_id == key)),
            "after 3: signals(W1) contains Abort{{{key}}}, got {signals:?}"
        );
    }
    let signals = case.signals(W2);
    assert!(
        !signals
            .iter()
            .any(|s| matches!(s, SessionSignal::Abort { .. })),
        "after 3: signals(W2) without Abort, got {signals:?}"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Aborted,
        "after 3: sb(A).status"
    );
    assert_eq!(
        case.sb(&test_derivation_drv_store_path).await.status,
        BuildStatus::Building,
        "after 3: sb(S).status"
    );
    assert_eq!(
        case.active(&s).await.as_deref(),
        Some(W2),
        "after 3: active(build:S)"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn t17_auto_keeps_the_older_evaluation_when_the_new_one_fails_to_evaluate() {
    let (e1, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(
        polled(
            e1,
            t1,
            &repo,
            &c0,
            EvaluationStatus::Queued,
            ConcurrencyPolicy::Auto,
        )
        .startable(A, A_OUT),
    )
    .await;
    case.connect(W1, w_all().slots(2)).await;
    let k1 = eval_key(e1);
    let a1 = case.evalrun(W1, e1).await;
    case.advance_evaluation(W1, &k1, EvaluationStatus::EvaluatingDerivation)
        .await;
    case.admit_startable_moves().await;
    let a = case.key(A).await;
    let build = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("step 0: W1 takes build:A");
    assert_eq!(build.job_id(), a, "step 0: W1 takes build:A");
    case.report_building(W1, &a).await;
    case.signals(W1);
    case.check("step 0").await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e1]).await;
    let [e2] = fresh.as_slice() else {
        panic!("after 1: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(
        (e2.status, e2.concurrent),
        (EvaluationStatus::Queued, true),
        "after 1: E2"
    );
    case.check("step 1").await;

    let (e2, k2) = (e2.id, eval_key(e2.id));
    let a2 = case.evalrun(W2, e2).await;
    case.advance_evaluation(W2, &k2, EvaluationStatus::EvaluatingFlake)
        .await;
    case.fail(
        W2,
        &k2,
        a2,
        failure(BuildFailureKind::Permanent).error("evaluation error"),
    )
    .await;
    assert_eq!(
        case.evaluation(e2).await.status,
        EvaluationStatus::Failed,
        "after 2: evaluation(E2).status"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::EvaluatingDerivation,
        "after 2: evaluation(E1).status"
    );
    let signals = case.signals(W1);
    assert!(
        !signals
            .iter()
            .any(|s| matches!(s, SessionSignal::Abort { .. })),
        "after 2: signals(W1) without Abort, got {signals:?}"
    );
    case.signals(W2);
    case.check("step 2").await;

    case.complete(W1, &k1, a1, Vec::new(), 1).await;
    case.commit_nar(output_nar(A, A_OUT)).await;
    case.complete(W1, &a, build.assignment_id(), Vec::new(), 1)
        .await;
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Completed,
        "after 3: evaluation(E1).status"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn t40_auto_pushes_abort_older_queued_evaluations_of_same_pull_request() {
    let (e1, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let pull_request = branch_key::pull_request(1);
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .branch(&pull_request)
            .task_option(|t| t.concurrency = ConcurrencyPolicy::Auto)
            .trigger(
                t1,
                TriggerType::ReporterPullRequest,
                serde_json::json!({}),
                true,
                None,
            )
            .into_cache(CacheId::now_v7())
            .worker_registration("w-reg")
            .startable(A, A_OUT),
    )
    .await;

    let created = |outcome: ApplyOutcome, step: &str| match outcome {
        ApplyOutcome::Created {
            evaluation,
            aborted_evaluations,
        } => (
            evaluation.id,
            aborted_evaluations
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
        ),
        other => panic!("{step}: the trigger creates an evaluation, got {other:?}"),
    };

    let (e2, aborted) = created(
        case.apply_trigger(t1, &pull_request, &[1; 20]).await,
        "after 1",
    );
    assert_eq!(aborted, [], "after 1: E1 builds and stays");
    let k2 = eval_key(e2);
    case.evalrun(W1, e2).await;
    assert_eq!(
        case.evaluation(e2).await.status,
        EvaluationStatus::Queued,
        "after 1: E2 is handed to W1 and not started yet"
    );
    case.signals(W1);
    case.check("step 1").await;

    let (other, aborted) = created(
        case.apply_trigger(t1, &branch_key::pull_request(2), &[9; 20])
            .await,
        "after 2",
    );
    assert_eq!(aborted, [], "after 2: another pull request aborts nothing");
    case.check("step 2").await;

    let mut pushed = vec![e2];
    for n in 2..=5 {
        let step = format!("after push {n}");
        let (newest, aborted) =
            created(case.apply_trigger(t1, &pull_request, &[n; 20]).await, &step);
        let previous = *pushed.last().expect("an earlier push");
        assert_eq!(aborted, [previous], "{step}: the queued evaluation before");
        pushed.push(newest);
    }
    let signals = case.signals(W1);
    assert!(
        signals
            .iter()
            .any(|s| matches!(s, SessionSignal::Abort { job_id, .. } if *job_id == k2)),
        "after pushes: signals(W1) contains Abort{{{k2}}}, got {signals:?}"
    );
    for pair in pushed.windows(2) {
        let superseded = case.evaluation(pair[0]).await;
        assert_eq!(
            (
                superseded.status,
                superseded.abort_reason,
                superseded.superseded_by
            ),
            (
                EvaluationStatus::Aborted,
                Some(AbortReason::Superseded),
                Some(pair[1])
            ),
            "after pushes: evaluation({})",
            pair[0]
        );
    }
    let latest = *pushed.last().expect("the latest push");
    for (evaluation, status) in [
        (e1, EvaluationStatus::Building),
        (other, EvaluationStatus::Queued),
        (latest, EvaluationStatus::Queued),
    ] {
        assert_eq!(
            case.evaluation(evaluation).await.status,
            status,
            "after pushes: evaluation({evaluation}).status"
        );
    }
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn t18_hard_abort_leaves_the_evaluation_of_another_pull_request_running() {
    let (e1, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .branch(&branch_key::pull_request(1))
            .task_option(|t| t.concurrency = ConcurrencyPolicy::HardAbort)
            .trigger(
                t1,
                TriggerType::ReporterPullRequest,
                serde_json::json!({}),
                true,
                None,
            )
            .into_cache(CacheId::now_v7())
            .worker_registration("w-reg")
            .startable(A, A_OUT),
    )
    .await;

    let outcome = case
        .apply_trigger(t1, &branch_key::pull_request(2), &[2u8; 20])
        .await;
    assert!(
        matches!(
            outcome,
            ApplyOutcome::Created {
                ref aborted_evaluations,
                ..
            } if aborted_evaluations.is_empty()
        ),
        "after 1: the trigger creates an evaluation and aborts none, got {outcome:?}"
    );
    let fresh = evaluations_besides(&case, &[e1]).await;
    let [e2] = fresh.as_slice() else {
        panic!("after 1: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(
        (e2.branch.as_str(), e2.status, e2.concurrent),
        (
            branch_key::pull_request(2).as_str(),
            EvaluationStatus::Queued,
            false
        ),
        "after 1: E2"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "after 1: evaluation(E1).status"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t19_skip_on_a_branch_lets_another_branch_start() {
    let (e1, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(
        polled(
            e1,
            t1,
            &repo,
            &c0,
            EvaluationStatus::Building,
            ConcurrencyPolicy::Skip,
        )
        .branch(&branch_key::branch("feature"))
        .startable(A, A_OUT),
    )
    .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e1]).await;
    let [e2] = fresh.as_slice() else {
        panic!("after 1: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(
        (
            commit_of(&case, e2).await,
            e2.branch.clone(),
            e2.status,
            e2.concurrent
        ),
        (
            c1,
            branch_key::branch("main"),
            EvaluationStatus::Queued,
            false
        ),
        "after 1: E2"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "after 1: evaluation(E1).status"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t20_a_poll_of_the_default_branch_and_a_push_to_it_abort_each_other() {
    let (e0, t1, t2) = (
        EvaluationId::now_v7(),
        TaskTriggerId::now_v7(),
        TaskTriggerId::now_v7(),
    );
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let main = branch_key::branch("main");
    let case = SchedulerCase::start(
        shape()
            .evaluation(e0)
            .evaluation_status(EvaluationStatus::Building)
            .repository(&repo.url())
            .commit_hash(&c0)
            .branch(&main)
            .last_evaluation(e0)
            .task_option(|t| t.concurrency = ConcurrencyPolicy::HardAbort)
            .trigger(t1, TriggerType::Polling, polling(60, None), true, None)
            .trigger(
                t2,
                TriggerType::ReporterPush,
                serde_json::json!({}),
                true,
                None,
            )
            .into_cache(CacheId::now_v7())
            .worker_registration("w-reg")
            .startable(A, A_OUT),
    )
    .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    let [e1] = fresh.as_slice() else {
        panic!("after 1: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(
        (
            commit_of(&case, e1).await,
            e1.branch.clone(),
            e1.status,
            e1.concurrent
        ),
        (c1, main.clone(), EvaluationStatus::Queued, false),
        "after 1: E1"
    );
    assert_eq!(
        case.evaluation(e0).await.status,
        EvaluationStatus::Aborted,
        "after 1: evaluation(E0).status"
    );
    case.check("step 1").await;

    let outcome = case.apply_trigger(t2, &main, &[2u8; 20]).await;
    assert!(
        matches!(
            outcome,
            ApplyOutcome::Created {
                ref aborted_evaluations,
                ..
            } if aborted_evaluations.iter().map(|(id, _)| *id).collect::<Vec<_>>() == [e1.id]
        ),
        "after 2: the push aborts E1, got {outcome:?}"
    );
    assert_eq!(
        case.evaluation(e1.id).await.status,
        EvaluationStatus::Aborted,
        "after 2: evaluation(E1).status"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn t21_a_flake_update_task_evaluates_a_new_head_next_to_its_input_update() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(
        polled(
            e0,
            t1,
            &repo,
            &c0,
            EvaluationStatus::Completed,
            ConcurrencyPolicy::SoftAbort,
        )
        .flake_update_pull_request(&["nixpkgs"]),
    )
    .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;

    let fresh = evaluations_besides(&case, &[e0]).await;
    let kinds: Vec<_> = fresh.iter().map(|e| (e.kind, e.trigger)).collect();
    assert_eq!(
        kinds,
        vec![
            (EvaluationKind::InputUpdate, Some(t1)),
            (EvaluationKind::Normal, Some(t1)),
        ],
        "{fresh:?}"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t40_a_flake_update_task_fires_only_its_input_update_on_an_evaluated_head() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    repo.push("main", &c0);
    let case = SchedulerCase::start(
        polled(
            e0,
            t1,
            &repo,
            &c0,
            EvaluationStatus::Completed,
            ConcurrencyPolicy::SoftAbort,
        )
        .flake_update_pull_request(&["nixpkgs"]),
    )
    .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;

    let fresh = evaluations_besides(&case, &[e0]).await;
    let kinds: Vec<_> = fresh.iter().map(|e| (e.kind, e.trigger)).collect();
    assert_eq!(kinds, vec![(EvaluationKind::InputUpdate, Some(t1))]);
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t41_a_settings_change_evaluates_the_same_head_again_after_the_running_evaluation() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    repo.push("main", &c0);
    let case = SchedulerCase::start(
        polled(
            e0,
            t1,
            &repo,
            &c0,
            EvaluationStatus::EvaluatingDerivation,
            ConcurrencyPolicy::Skip,
        )
        .task_option(|t| t.force_evaluation = true),
    )
    .await;
    let task = case.trigger(t1).await.task;
    let db = &case.scheduler.db.worker_db;
    gradient_db::deliveries::trigger_fire::enqueue_default_trigger_fire_for_settings_change(
        db, task,
    )
    .await
    .expect("the firing is queued");

    case.deliver_trigger_fires().await;

    assert!(evaluations_besides(&case, &[e0]).await.is_empty());
    let waiting = case.deliveries().await;
    assert!(
        waiting.iter().any(|row| row.delivered_at.is_none()),
        "a later firing is queued, got {waiting:?}"
    );

    case.finish().await;
}

#[tokio::test]
async fn t22_a_poll_onto_a_head_commit_asking_to_skip_creates_no_evaluation() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    let c1 = repo.commit("docs: fix typo\n\nskip-checks: true");
    repo.push("main", &c1);
    let case = SchedulerCase::start(polled(
        e0,
        t1,
        &repo,
        &c0,
        EvaluationStatus::Completed,
        ConcurrencyPolicy::SoftAbort,
    ))
    .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;

    let fresh = evaluations_besides(&case, &[e0]).await;
    assert!(
        fresh.is_empty(),
        "after 1: no new evaluation, got {fresh:?}"
    );
    assert!(
        case.trigger(t1).await.last_fired_at.is_some_and(is_recent),
        "after 1: task_trigger(T1).last_fired_at ~now"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t23_a_new_commit_replaces_the_waiting_evaluation_of_its_branch() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let main = branch_key::branch("main");
    let case =
        SchedulerCase::start(waiting_no_cache_evaluation_with_push_trigger(e0, t1, &main)).await;

    let outcome = case.apply_trigger(t1, &main, &[2u8; 20]).await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    let [e1] = fresh.as_slice() else {
        panic!("after 1: a single new evaluation, got {fresh:?}");
    };
    assert!(
        matches!(
            outcome,
            ApplyOutcome::Created {
                ref aborted_evaluations,
                ..
            } if aborted_evaluations.iter().map(|(id, _)| *id).collect::<Vec<_>>() == [e0]
        ),
        "after 1: the trigger aborts E0, got {outcome:?}"
    );
    let replaced = case.evaluation(e0).await;
    assert_eq!(
        (
            replaced.status,
            replaced.abort_reason,
            replaced.superseded_by
        ),
        (
            EvaluationStatus::Aborted,
            Some(AbortReason::Superseded),
            Some(e1.id)
        ),
        "after 1: evaluation(E0)"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t24_a_new_commit_on_another_branch_keeps_the_waiting_evaluation() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let case = SchedulerCase::start(waiting_no_cache_evaluation_with_push_trigger(
        e0,
        t1,
        &branch_key::branch("main"),
    ))
    .await;

    case.apply_trigger(t1, &branch_key::branch("feature"), &[2u8; 20])
        .await;
    let waiting = case.evaluation(e0).await;
    assert_eq!(
        (waiting.status, waiting.abort_reason, waiting.superseded_by),
        (EvaluationStatus::Waiting, None, None),
        "after 1: evaluation(E0)"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t25_a_docs_only_head_commit_outside_include_paths_creates_no_evaluation_but_stamps_last_fired_at_and_the_next_src_commit_creates_one()
 {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit_files("c0", &["src/main.rs"]);
    let c1 = repo.commit_files("c1", &["docs/guide.md"]);
    repo.push("main", &c1);
    let case = SchedulerCase::start(polled_with_src_only_path_filter(e0, t1, &repo, &c0)).await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    assert!(
        fresh.is_empty(),
        "after 1: no new evaluation, got {fresh:?}"
    );
    assert!(
        case.trigger(t1).await.last_fired_at.is_some_and(is_recent),
        "after 1: task_trigger(T1).last_fired_at ~now"
    );
    case.check("step 1").await;
    case.finish().await;

    let c2 = repo.commit_files("c2", &["src/lib.rs"]);
    repo.push("main", &c2);
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let case = SchedulerCase::start(polled_with_src_only_path_filter(e0, t1, &repo, &c0)).await;
    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    let [e1] = fresh.as_slice() else {
        panic!("after 2: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(commit_of(&case, e1).await, c2, "after 2: E1.commit");
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn t26_a_poll_onto_a_missing_base_commit_creates_an_evaluation_even_when_only_docs_changed() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c1 = repo.commit_files("c1", &["docs/guide.md"]);
    repo.push("main", &c1);
    let case =
        SchedulerCase::start(polled_with_src_only_path_filter(e0, t1, &repo, &[7u8; 20])).await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    let [e1] = fresh.as_slice() else {
        panic!("after 1: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(commit_of(&case, e1).await, c1, "after 1: E1.commit");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t27_second_poll_of_skipped_docs_only_head_does_not_list_changed_files_again_and_creates_no_evaluation()
 {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit_files("c0", &["src/main.rs"]);
    let c1 = repo.commit_files("c1", &["docs/guide.md"]);
    repo.push("main", &c1);
    let case = SchedulerCase::start(polled_with_src_only_path_filter(e0, t1, &repo, &c0)).await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    assert!(
        fresh.is_empty(),
        "after 1: no new evaluation, got {fresh:?}"
    );
    case.check("step 1").await;

    repo.delete_commit_object(&c0);
    // The git daemon strips the trailing slash, so the URL still names the same repository and the
    // record of skipped comparisons, which holds no URL, still matches. The store of changed-file
    // listings is keyed by the URL as written, so the new listing misses it and fails on the
    // deleted c0.
    case.db
        .execute(&format!("UPDATE task SET repository = '{}/'", repo.url()))
        .await;
    let polling_trigger_row = case.trigger(t1).await;
    let trigger_owner_task = case
        .db
        .find::<task::Entity>(polling_trigger_row.task)
        .await
        .expect("the task of the trigger");
    assert!(
        gradient_sources::get_changed_file_path_pairs_between_commits(
            &case.scheduler.db,
            &trigger_owner_task,
            gradient_sources::ComparisonBaseCommit::CommitHashBytes(c0.clone()),
            &c1,
            None,
        )
        .await
        .is_err(),
        "after 2: a listing of changed files can fail, so the trigger can fire anyway"
    );
    case.enqueue_trigger_fire(t1, polling_trigger_row.last_fired_at)
        .await;
    assert_eq!(
        case.deliver_trigger_fires().await,
        1,
        "after 2: deliver the second poll"
    );
    let fresh = evaluations_besides(&case, &[e0]).await;
    assert!(
        fresh.is_empty(),
        "after 2: the remembered skip produced no evaluation. The new evaluations are in {fresh:?}."
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn t28_forced_evaluation_on_docs_only_head_outside_include_path_still_creates_evaluation() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit_files("c0", &["src/main.rs"]);
    let c1 = repo.commit_files("c1", &["docs/guide.md"]);
    repo.push("main", &c1);
    let case = SchedulerCase::start(polled_with_src_only_path_filter(e0, t1, &repo, &c0)).await;
    case.db
        .execute("UPDATE task SET force_evaluation = true")
        .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    let [e1] = fresh.as_slice() else {
        panic!("after 1: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(commit_of(&case, e1).await, c1, "after 1: E1.commit");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t29_second_poll_to_docs_only_head_outside_include_path_creates_no_evaluation_after_src_evaluation()
 {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit_files("c0", &["src/main.rs"]);
    let c1 = repo.commit_files("c1", &["src/lib.rs"]);
    repo.push("main", &c1);
    let case = SchedulerCase::start(
        polled_with_src_only_path_filter(e0, t1, &repo, &c0)
            .task_option(|t| t.concurrency = ConcurrencyPolicy::SoftAbort),
    )
    .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    let [e1] = fresh.as_slice() else {
        panic!("after 1: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(commit_of(&case, e1).await, c1, "after 1: E1.commit");
    case.check("step 1").await;

    let c2 = repo.commit_files("c2", &["docs/guide.md"]);
    repo.push("main", &c2);
    case.enqueue_trigger_fire(t1, case.trigger(t1).await.last_fired_at)
        .await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0, e1.id]).await;
    assert!(
        fresh.is_empty(),
        "after 2: no new evaluation, got {fresh:?}"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn a_failed_repository_check_of_a_cron_trigger_is_retried_until_the_last_attempt() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .evaluation(e0)
            .evaluation_status(EvaluationStatus::Completed)
            .repository("/nonexistent/repository")
            .trigger(
                t1,
                TriggerType::Time,
                serde_json::json!({ "cron": "0 * * * * *", "branch": "main" }),
                true,
                None,
            ),
    )
    .await;
    case.fire_once().await;
    assert_eq!(case.deliver_trigger_fires().await, 1);
    assert_eq!(case.trigger(t1).await.last_fired_at, None);

    case.scheduler
        .db
        .worker_db
        .execute_unprepared(&format!(
            "UPDATE pending_delivery SET attempts = {}, next_attempt_at = created_at",
            crate::trigger_firing::MAX_CHECK_ATTEMPTS
        ))
        .await
        .expect("the last attempt is due");
    assert_eq!(case.deliver_trigger_fires().await, 1);
    assert!(case.trigger(t1).await.last_fired_at.is_some());
    case.finish().await;
}

#[tokio::test]
async fn t30_a_post_request_while_a_firing_is_in_flight_creates_another_firing_at_the_newer_commit()
{
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit("c0");
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(
        shape()
            .evaluation(e0)
            .evaluation_status(EvaluationStatus::Completed)
            .repository(&repo.url())
            .commit_hash(&c0)
            .branch(&branch_key::branch("main"))
            .last_evaluation(e0)
            .task_option(|t| t.concurrency = ConcurrencyPolicy::All)
            .trigger(
                t1,
                TriggerType::PostRequest,
                serde_json::json!({ "branch": "main" }),
                true,
                None,
            )
            .into_cache(CacheId::now_v7())
            .worker_registration("w-reg"),
    )
    .await;
    let db = &case.scheduler.db.worker_db;
    let fire = TriggerFire {
        trigger: t1,
        last_fired_at: None,
        requires_force_evaluation: false,
    };

    for _ in 0..2 {
        enqueue_or_increment_trigger_fire_for_post_request(db, &fire)
            .await
            .expect("the post request firing is queued");
    }
    let claimed = pending::claim_due(
        db,
        DeliveryLocation::Internal,
        8,
        gradient_types::ServerInstanceId::now_v7(),
    )
    .await
    .expect("the firings claim");
    let [in_flight] = claimed.as_slice() else {
        panic!("after 1: a single claimed firing, got {claimed:?}");
    };
    crate::trigger_firing::fire(&case.scheduler, &fire, 0)
        .await
        .expect("the firing applies");
    let c2 = repo.commit("c2");
    repo.push("main", &c2);
    enqueue_or_increment_trigger_fire_for_post_request(db, &fire)
        .await
        .expect("the post request firing is queued");
    pending::mark(db, &[(in_flight.clone(), Outcome::Delivered)])
        .await
        .expect("the firing is marked");

    assert_eq!(
        case.deliver_trigger_fires().await,
        1,
        "after 2: delivered firings"
    );
    let mut commits = Vec::new();
    for evaluation in evaluations_besides(&case, &[e0]).await {
        commits.push(commit_of(&case, &evaluation).await);
    }
    commits.sort();
    let mut expected = vec![c1, c2];
    expected.sort();
    assert_eq!(commits, expected, "after 2: commits of the new evaluations");
    assert!(
        firings(&case)
            .await
            .iter()
            .all(|row| row.delivered_at.is_some()),
        "after 2: every firing delivered"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn t31_post_request_trigger_with_src_include_paths_on_docs_only_head_commit_creates_no_evaluation_and_next_post_after_src_commit_creates_one_at_that_commit()
 {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c0 = repo.commit_files("c0", &["src/main.rs"]);
    let c1 = repo.commit_files("c1", &["docs/guide.md"]);
    repo.push("main", &c1);
    let case = SchedulerCase::start(
        shape()
            .evaluation(e0)
            .evaluation_status(EvaluationStatus::Completed)
            .repository(&repo.url())
            .commit_hash(&c0)
            .branch(&branch_key::branch("main"))
            .last_evaluation(e0)
            .trigger(
                t1,
                TriggerType::PostRequest,
                serde_json::json!({ "branch": "main", "include_paths": ["src/*"] }),
                true,
                None,
            )
            .into_cache(CacheId::now_v7())
            .worker_registration("w-reg"),
    )
    .await;
    let db = &case.scheduler.db.worker_db;
    let fire = TriggerFire {
        trigger: t1,
        last_fired_at: None,
        requires_force_evaluation: false,
    };

    enqueue_or_increment_trigger_fire_for_post_request(db, &fire)
        .await
        .expect("the post request firing is queued");
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    assert!(
        fresh.is_empty(),
        "after 1: no new evaluation, got {fresh:?}"
    );
    case.check("step 1").await;

    let c2 = repo.commit_files("c2", &["src/lib.rs"]);
    repo.push("main", &c2);
    let fire = TriggerFire {
        trigger: t1,
        last_fired_at: case.trigger(t1).await.last_fired_at,
        requires_force_evaluation: false,
    };
    enqueue_or_increment_trigger_fire_for_post_request(db, &fire)
        .await
        .expect("the post request firing is queued");
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    let [e1] = fresh.as_slice() else {
        panic!("after 2: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(commit_of(&case, e1).await, c2, "after 2: E1.commit");
    case.check("step 2").await;

    case.finish().await;
}

fn polled_with_src_only_path_filter(
    e0: EvaluationId,
    t1: TaskTriggerId,
    repo: &GitRepo,
    commit: &[u8],
) -> Shape {
    shape()
        .evaluation(e0)
        .evaluation_status(EvaluationStatus::Completed)
        .repository(&repo.url())
        .commit_hash(commit)
        .branch(&branch_key::branch("main"))
        .last_evaluation(e0)
        .trigger(
            t1,
            TriggerType::Polling,
            serde_json::json!({ "interval_secs": 60, "branch": "main", "include_paths": ["src/*"] }),
            true,
            None,
        )
        .into_cache(CacheId::now_v7())
        .worker_registration("w-reg")
}

fn waiting_no_cache_evaluation_with_push_trigger(
    e0: EvaluationId,
    t1: TaskTriggerId,
    branch: &str,
) -> Shape {
    shape()
        .evaluation(e0)
        .evaluation_status(EvaluationStatus::Waiting)
        .evaluation_option(|e| e.waiting_reason = Some(WaitingReason::NoCache.to_json()))
        .branch(branch)
        .last_evaluation(e0)
        .task_option(|t| t.concurrency = ConcurrencyPolicy::All)
        .trigger(
            t1,
            TriggerType::ReporterPush,
            serde_json::json!({}),
            true,
            None,
        )
        .worker_registration("w-reg")
}

fn due_polling(e0: EvaluationId, t1: TaskTriggerId, repo: &GitRepo) -> Shape {
    shape()
        .evaluation(e0)
        .evaluation_status(EvaluationStatus::Completed)
        .repository(&repo.url())
        .trigger(
            t1,
            TriggerType::Polling,
            polling(60, Some("main")),
            true,
            None,
        )
}

fn polled(
    e0: EvaluationId,
    t1: TaskTriggerId,
    repo: &GitRepo,
    commit: &[u8],
    status: EvaluationStatus,
    policy: ConcurrencyPolicy,
) -> Shape {
    shape()
        .evaluation(e0)
        .evaluation_status(status)
        .repository(&repo.url())
        .commit_hash(commit)
        .branch(&branch_key::branch("main"))
        .last_evaluation(e0)
        .task_option(|t| t.concurrency = policy)
        .trigger(
            t1,
            TriggerType::Polling,
            polling(60, Some("main")),
            true,
            None,
        )
        .into_cache(CacheId::now_v7())
        .worker_registration("w-reg")
}

fn hard_abort_seed(e0: EvaluationId, t1: TaskTriggerId, repo: &GitRepo, c0: &[u8]) -> Shape {
    polled(
        e0,
        t1,
        repo,
        c0,
        EvaluationStatus::Queued,
        ConcurrencyPolicy::HardAbort,
    )
    .startable(A, A_OUT)
    .startable(B, B_OUT)
    .startable(C, C_OUT)
    .add_missing_cached_build_input(A, D, D_OUT)
    .add_missing_cached_build_input(B, N, N_OUT)
    .add_missing_cached_build_input(C, P, P_OUT)
}

async fn start_eval_job(case: &SchedulerCase, e0: EvaluationId) {
    case.evalrun(W1, e0).await;
    case.advance_evaluation(W1, &eval_key(e0), EvaluationStatus::EvaluatingDerivation)
        .await;
    case.admit_startable_moves().await;
}

async fn take_build(case: &SchedulerCase, worker: &str, key: &str) {
    let taken = case.request_job(worker, JobKind::Build).await;
    assert_eq!(
        taken.as_ref().map(|j| j.job_id().to_owned()),
        Some(key.to_owned()),
        "step 0: {worker} takes {key}"
    );
    case.report_building(worker, key).await;
}

async fn evaluate_and_build_a(case: &SchedulerCase, e0: EvaluationId) -> String {
    case.connect(W1, w_all().slots(2)).await;
    start_eval_job(case, e0).await;
    let a = case.key(A).await;
    take_build(case, W1, &a).await;
    case.signals(W1);
    case.check("step 0").await;
    a
}

async fn hard_abort_prefix(case: &SchedulerCase, e0: EvaluationId) -> [String; 3] {
    case.connect(W1, w_all().slots(2)).await;
    case.connect(W2, w_all()).await;
    start_eval_job(case, e0).await;
    let (a, b, c) = (case.key(A).await, case.key(B).await, case.key(C).await);
    case.install_worker_local_store_bloom_filter(W1, &[D_OUT])
        .await;
    case.install_worker_local_store_bloom_filter(W2, &[P_OUT])
        .await;
    take_build(case, W1, &a).await;
    take_build(case, W2, &c).await;
    case.import_request(W1, &eval_key(e0), "r1", &[drv_path(C)])
        .await;
    case.signals(W1);
    case.signals(W2);
    case.check("step 0").await;
    [a, b, c]
}

async fn auto_prefix(
    case: &SchedulerCase,
    e1: EvaluationId,
    test_derivation_drv_store_path: &str,
) -> [String; 2] {
    case.connect(W1, w_all().slots(2)).await;
    case.connect(W2, w_all()).await;
    start_eval_job(case, e1).await;
    let (a, s) = (
        case.key(A).await,
        case.key(test_derivation_drv_store_path).await,
    );
    take_build(case, W2, &s).await;
    take_build(case, W1, &a).await;
    case.signals(W1);
    case.signals(W2);
    case.check("step 0").await;
    [a, s]
}

async fn evaluations_besides(
    case: &SchedulerCase,
    known: &[EvaluationId],
) -> Vec<evaluation::Model> {
    case.evaluations()
        .await
        .into_iter()
        .filter(|e| !known.contains(&e.id))
        .collect()
}

async fn commit_of(case: &SchedulerCase, evaluation: &evaluation::Model) -> Vec<u8> {
    case.db
        .find::<commit::Entity>(evaluation.commit)
        .await
        .expect("the commit of the evaluation")
        .hash
}

async fn firings(case: &SchedulerCase) -> Vec<pending_delivery::Model> {
    case.deliveries()
        .await
        .into_iter()
        .filter(|d| d.kind == PendingDeliveryKind::TriggerFire)
        .collect()
}

async fn undelivered(case: &SchedulerCase) -> Vec<pending_delivery::Model> {
    case.deliveries()
        .await
        .into_iter()
        .filter(|d| d.delivered_at.is_none())
        .collect()
}

#[tokio::test]
async fn t32_the_first_look_at_a_nix_channel_stores_its_version_and_creates_no_evaluation() {
    let (e0, t1, ch) = (
        EvaluationId::now_v7(),
        TaskTriggerId::now_v7(),
        ProjectNixChannelId::now_v7(),
    );
    let server = MockServer::start().await;
    mock_head_with_etag(&server, "/unstable/nixexprs.tar.xz", "v1").await;
    let repo = GitRepo::new();
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(polling_trigger_shape(
        e0,
        t1,
        &repo,
        &c1,
        EvaluationStatus::Completed,
        ConcurrencyPolicy::SoftAbort,
        (ch, &format!("{}/unstable", server.uri())),
    ))
    .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    assert_eq!(
        evaluations_besides(&case, &[e0]).await,
        vec![],
        "after 1: no new evaluation"
    );
    assert_eq!(
        stored_channel_trigger_versions(&case).await,
        vec![channel_trigger_version::Model {
            trigger: t1,
            channel: ch,
            final_url: format!("{}/unstable/nixexprs.tar.xz", server.uri()),
            tarball_etag: Some("v1".into()),
            last_modified_header: None,
        }],
        "after 1: the observed version"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t33_a_newer_nix_channel_tarball_evaluates_the_unchanged_head_once() {
    let (e0, t1, ch) = (
        EvaluationId::now_v7(),
        TaskTriggerId::now_v7(),
        ProjectNixChannelId::now_v7(),
    );
    let server = MockServer::start().await;
    mock_head_with_etag(&server, "/unstable/nixexprs.tar.xz", "v2").await;
    let repo = GitRepo::new();
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let tarball = format!("{}/unstable/nixexprs.tar.xz", server.uri());
    let case = SchedulerCase::start_with_then(
        polling_trigger_shape(
            e0,
            t1,
            &repo,
            &c1,
            EvaluationStatus::Completed,
            ConcurrencyPolicy::SoftAbort,
            (ch, &format!("{}/unstable", server.uri())),
        ),
        |_| {},
        async |case| insert_observed_channel_version(case, t1, ch, &tarball, "v1").await,
    )
    .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    let [e1] = fresh.as_slice() else {
        panic!("after 1: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(
        (e1.trigger, e1.kind, e1.status),
        (Some(t1), EvaluationKind::Normal, EvaluationStatus::Queued),
        "after 1: E1"
    );
    assert_eq!(commit_of(&case, e1).await, c1, "after 1: E1.commit");
    assert_eq!(
        stored_channel_trigger_versions(&case)
            .await
            .iter()
            .map(|v| v.tarball_etag.clone())
            .collect::<Vec<_>>(),
        vec![Some("v2".to_owned())],
        "after 1: the stored version moves to v2"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t34_an_unchanged_nix_channel_creates_no_evaluation() {
    let (e0, t1, ch) = (
        EvaluationId::now_v7(),
        TaskTriggerId::now_v7(),
        ProjectNixChannelId::now_v7(),
    );
    let server = MockServer::start().await;
    mock_head_with_etag(&server, "/unstable/nixexprs.tar.xz", "v1").await;
    let repo = GitRepo::new();
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let tarball = format!("{}/unstable/nixexprs.tar.xz", server.uri());
    let case = SchedulerCase::start_with_then(
        polling_trigger_shape(
            e0,
            t1,
            &repo,
            &c1,
            EvaluationStatus::Completed,
            ConcurrencyPolicy::SoftAbort,
            (ch, &format!("{}/unstable", server.uri())),
        ),
        |_| {},
        async |case| insert_observed_channel_version(case, t1, ch, &tarball, "v1").await,
    )
    .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    assert_eq!(
        evaluations_besides(&case, &[e0]).await,
        vec![],
        "after 1: no new evaluation"
    );
    assert!(
        case.trigger(t1).await.last_fired_at.is_some_and(is_recent),
        "after 1: task_trigger(T1).last_fired_at ~now"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t35_a_skipped_nix_channel_evaluation_leaves_the_old_version_stored() {
    let (e0, t1, ch) = (
        EvaluationId::now_v7(),
        TaskTriggerId::now_v7(),
        ProjectNixChannelId::now_v7(),
    );
    let server = MockServer::start().await;
    mock_head_with_etag(&server, "/unstable/nixexprs.tar.xz", "v2").await;
    let repo = GitRepo::new();
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let tarball = format!("{}/unstable/nixexprs.tar.xz", server.uri());
    let case = SchedulerCase::start_with_then(
        polling_trigger_shape(
            e0,
            t1,
            &repo,
            &c1,
            EvaluationStatus::Building,
            ConcurrencyPolicy::Skip,
            (ch, &format!("{}/unstable", server.uri())),
        )
        .startable(A, A_OUT),
        |_| {},
        async |case| insert_observed_channel_version(case, t1, ch, &tarball, "v1").await,
    )
    .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    assert_eq!(
        evaluations_besides(&case, &[e0]).await,
        vec![],
        "after 1: no new evaluation"
    );
    assert_eq!(
        stored_channel_trigger_versions(&case)
            .await
            .iter()
            .map(|v| v.tarball_etag.clone())
            .collect::<Vec<_>>(),
        vec![Some("v1".to_owned())],
        "after 1: the stored version stays v1"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t36_a_redirected_nix_channel_stores_the_final_url() {
    let (e0, t1, ch) = (
        EvaluationId::now_v7(),
        TaskTriggerId::now_v7(),
        ProjectNixChannelId::now_v7(),
    );
    let server = MockServer::start().await;
    let release = format!("{}/releases/nixos-123/nixexprs.tar.xz", server.uri());
    Mock::given(method("HEAD"))
        .and(path("/unstable/nixexprs.tar.xz"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", release.as_str()))
        .mount(&server)
        .await;
    mock_head_with_etag(&server, "/releases/nixos-123/nixexprs.tar.xz", "v1").await;
    let repo = GitRepo::new();
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(polling_trigger_shape(
        e0,
        t1,
        &repo,
        &c1,
        EvaluationStatus::Completed,
        ConcurrencyPolicy::SoftAbort,
        (ch, &format!("{}/unstable", server.uri())),
    ))
    .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    assert_eq!(
        stored_channel_trigger_versions(&case)
            .await
            .iter()
            .map(|v| v.final_url.clone())
            .collect::<Vec<_>>(),
        vec![release],
        "after 1: the final URL after the redirect"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t37_a_failing_nix_channel_keeps_its_version_and_another_channel_still_fires() {
    let (e0, t1, broken, advanced) = (
        EvaluationId::now_v7(),
        TaskTriggerId::now_v7(),
        ProjectNixChannelId::now_v7(),
        ProjectNixChannelId::now_v7(),
    );
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/broken/nixexprs.tar.xz"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    mock_head_with_etag(&server, "/advanced/nixexprs.tar.xz", "v2").await;
    let repo = GitRepo::new();
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let (broken_tarball, advanced_tarball) = (
        format!("{}/broken/nixexprs.tar.xz", server.uri()),
        format!("{}/advanced/nixexprs.tar.xz", server.uri()),
    );
    let case = SchedulerCase::start_with_then(
        polling_trigger_shape(
            e0,
            t1,
            &repo,
            &c1,
            EvaluationStatus::Completed,
            ConcurrencyPolicy::SoftAbort,
            (broken, &format!("{}/broken", server.uri())),
        )
        .nix_channel(advanced, "advanced", &format!("{}/advanced", server.uri())),
        |_| {},
        async |case| {
            insert_observed_channel_version(case, t1, broken, &broken_tarball, "v1").await;
            insert_observed_channel_version(case, t1, advanced, &advanced_tarball, "v1").await;
        },
    )
    .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    assert_eq!(
        evaluations_besides(&case, &[e0]).await.len(),
        1,
        "after 1: a single new evaluation"
    );
    let mut versions = stored_channel_trigger_versions(&case)
        .await
        .into_iter()
        .map(|v| (v.channel, v.tarball_etag))
        .collect::<Vec<_>>();
    versions.sort();
    let mut expected = vec![
        (broken, Some("v1".to_owned())),
        (advanced, Some("v2".to_owned())),
    ];
    expected.sort();
    assert_eq!(versions, expected, "after 1: stored versions");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t38_a_nix_channel_trigger_of_a_project_without_nix_channels_never_fires() {
    let (e0, t1) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
    let repo = GitRepo::new();
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let case = SchedulerCase::start(
        shape()
            .evaluation(e0)
            .evaluation_status(EvaluationStatus::Completed)
            .repository(&repo.url())
            .commit_hash(&c1)
            .trigger(
                t1,
                TriggerType::NixChannelPolling,
                polling(60, Some("main")),
                true,
                None,
            ),
    )
    .await;

    case.fire_once().await;
    assert_eq!(firings(&case).await, vec![], "after 1: no firing");
    assert_eq!(
        case.trigger(t1).await.last_fired_at,
        None,
        "after 1: task_trigger(T1).last_fired_at"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn t39_a_forced_evaluation_is_honored_by_a_nix_channel_trigger_with_unchanged_channels() {
    let (e0, t1, ch) = (
        EvaluationId::now_v7(),
        TaskTriggerId::now_v7(),
        ProjectNixChannelId::now_v7(),
    );
    let server = MockServer::start().await;
    mock_head_with_etag(&server, "/unstable/nixexprs.tar.xz", "v1").await;
    let repo = GitRepo::new();
    let c1 = repo.commit("c1");
    repo.push("main", &c1);
    let tarball = format!("{}/unstable/nixexprs.tar.xz", server.uri());
    let case = SchedulerCase::start_with_then(
        polling_trigger_shape(
            e0,
            t1,
            &repo,
            &c1,
            EvaluationStatus::Completed,
            ConcurrencyPolicy::SoftAbort,
            (ch, &format!("{}/unstable", server.uri())),
        )
        .task_option(|t| t.force_evaluation = true),
        |_| {},
        async |case| insert_observed_channel_version(case, t1, ch, &tarball, "v1").await,
    )
    .await;

    case.fire_once().await;
    case.deliver_trigger_fires().await;
    let fresh = evaluations_besides(&case, &[e0]).await;
    let [e1] = fresh.as_slice() else {
        panic!("after 1: a single new evaluation, got {fresh:?}");
    };
    assert_eq!(commit_of(&case, e1).await, c1, "after 1: E1.commit");
    case.check("step 1").await;

    case.finish().await;
}

fn polling_trigger_shape(
    e0: EvaluationId,
    t1: TaskTriggerId,
    repo: &GitRepo,
    commit: &[u8],
    status: EvaluationStatus,
    policy: ConcurrencyPolicy,
    (channel, channel_url): (ProjectNixChannelId, &str),
) -> Shape {
    shape()
        .evaluation(e0)
        .evaluation_status(status)
        .repository(&repo.url())
        .commit_hash(commit)
        .branch(&branch_key::branch("main"))
        .last_evaluation(e0)
        .task_option(|t| t.concurrency = policy)
        .trigger(
            t1,
            TriggerType::NixChannelPolling,
            polling(60, Some("main")),
            true,
            None,
        )
        .nix_channel(channel, "unstable", channel_url)
        .into_cache(CacheId::now_v7())
        .worker_registration("w-reg")
}

async fn mock_head_with_etag(server: &MockServer, at: &str, etag: &str) {
    Mock::given(method("HEAD"))
        .and(path(at))
        .respond_with(ResponseTemplate::new(200).insert_header("ETag", etag))
        .mount(server)
        .await;
}

async fn stored_channel_trigger_versions(
    case: &SchedulerCase,
) -> Vec<channel_trigger_version::Model> {
    case.db.rows::<channel_trigger_version::Entity>().await
}

async fn insert_observed_channel_version(
    case: &SchedulerCase,
    trigger: TaskTriggerId,
    channel: ProjectNixChannelId,
    final_url: &str,
    etag: &str,
) {
    channel_trigger_version::Entity::insert(
        channel_trigger_version::Model {
            trigger,
            channel,
            final_url: final_url.into(),
            tarball_etag: Some(etag.into()),
            last_modified_header: None,
        }
        .into_active_model(),
    )
    .exec_without_returning(&case.db.connection())
    .await
    .expect("the observed channel version inserts");
}
