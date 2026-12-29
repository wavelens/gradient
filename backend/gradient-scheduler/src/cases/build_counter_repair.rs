/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Active builds always have an unfinished row in `dispatched_job`. An absent row means wrong
//! counters or a build that finished a moment ago, so recount.
//! A lock can skip the recount. Retry on the next pass, every 5 seconds.

use gradient_db::evaluations::counters::recount_evaluations;
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{DispatchedJobId, EvaluationId};
use gradient_entity::task;
use gradient_fixtures::shape::{Shape, shape};
use gradient_wire::types::JobKind;
use sea_orm::{ConnectionTrait, TransactionTrait};
use std::time::Duration;

use super::{A, A_OUT, B, B_OUT, CaseShapes, SchedulerCase, output_nar, w_all};

const W1: &str = "w1";

async fn start_with_running_builds(shape: Shape, count: usize) -> (SchedulerCase, Vec<Running>) {
    let case = SchedulerCase::start(shape).await;
    case.connect(W1, w_all().slots(4)).await;
    case.admit_startable_moves().await;
    let mut running = Vec::new();
    while let Some(assignment) = case.request_job(W1, JobKind::Build).await {
        let key = assignment.job_id().to_owned();
        case.report_building(W1, &key).await;
        running.push((key, assignment.assignment_id()));
    }
    assert_eq!(running.len(), count, "running builds");
    (case, running)
}

type Running = (String, DispatchedJobId);

async fn complete(case: &SchedulerCase, running: &[Running], path: &str) {
    let key = case.key(path).await;
    let (_, assignment) = running
        .iter()
        .find(|(running_key, _)| *running_key == key)
        .expect("the build runs");
    case.complete(W1, &key, *assignment, Vec::new(), 1).await;
    assert_eq!(case.sb(path).await.status, BuildStatus::Completed);
}

async fn until_a_transaction_waits(case: &SchedulerCase) {
    let waiting = "SELECT pid::text FROM pg_stat_activity \
         WHERE datname = current_database() AND wait_event_type = 'Lock' \
         AND query LIKE '%graph_version%'";
    tokio::time::timeout(Duration::from_secs(8), async {
        while case.db.texts(waiting).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the end of the build waits for the open retry");
}

async fn change_counters(case: &SchedulerCase, evaluation: EvaluationId, changes: &str) {
    case.db
        .execute(&format!(
            "UPDATE evaluation SET {changes} WHERE id = '{evaluation}'"
        ))
        .await;
}

async fn status(case: &SchedulerCase, evaluation: EvaluationId) -> EvaluationStatus {
    case.evaluation(evaluation).await.status
}

const ONE_RUNNING_BUILD_TOO_MANY: &str = "active_shared_builds = active_shared_builds + 1, \
     building_shared_builds = building_shared_builds + 1";

#[tokio::test]
async fn retry_that_copies_a_build_job_during_build_end_leaves_building_on_next_pass() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let (case, running) = start_with_running_builds(shape().shared(e1, e2), 1).await;
    case.abort_evaluation(e1).await;
    let aborted = case.evaluation(e1).await;
    let task = case
        .db
        .find::<task::Entity>(case.db.task_of(e1).await)
        .await
        .expect("the task of E1");

    case.commit_nar(output_nar(A, A_OUT)).await;
    let connection = case.db.connection();
    let open_retry = connection.begin().await.unwrap();
    let retry = gradient_ci::trigger_evaluation_retry(
        &open_retry,
        &task,
        &aborted,
        gradient_fixtures::rows::user().id,
        EvaluationId::now_v7(),
        &case.scheduler.db.config.exec,
    )
    .await
    .expect("the retry is created");
    tokio::join!(complete(&case, &running, A), async {
        until_a_transaction_waits(&case).await;
        open_retry.commit().await.unwrap();
    });
    assert_eq!(
        (status(&case, retry.id).await, case.counters(retry.id).await),
        (EvaluationStatus::Building, [1, 1, 0, 0, 1]),
        "the copied job counts a build that has ended"
    );

    case.build_timer_pass(false).await;
    assert_eq!(status(&case, retry.id).await, EvaluationStatus::Completed);

    case.check("the pass").await;
    case.finish().await;
}

#[tokio::test]
async fn job_insert_that_commits_after_the_recount_leaves_building_on_next_pass() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let (case, running) =
        start_with_running_builds(shape().one(e1, A, A_OUT).one(e2, B, B_OUT), 2).await;
    let connection = case.db.connection();
    let open_insert = connection.begin().await.unwrap();
    open_insert
        .execute_unprepared(&format!(
            "INSERT INTO build_job (id, evaluation, derivation, derivation_build, created_at) \
             SELECT uuidv7(), '{e2}', derivation, id, now() FROM derivation_build \
             WHERE id = '{}'",
            case.sb(A).await.id
        ))
        .await
        .unwrap();
    case.commit_nar(output_nar(A, A_OUT)).await;
    complete(&case, &running, A).await;
    recount_evaluations(&connection, &[e2]).await.unwrap();
    open_insert.commit().await.unwrap();
    case.commit_nar(output_nar(B, B_OUT)).await;
    complete(&case, &running, B).await;
    assert_eq!(
        (status(&case, e2).await, case.counters(e2).await),
        (EvaluationStatus::Building, [2, 1, 0, 0, 1]),
        "the late job counts a build that has ended"
    );

    case.build_timer_pass(false).await;
    assert_eq!(status(&case, e2).await, EvaluationStatus::Completed);

    case.check("the pass").await;
    case.finish().await;
}

#[tokio::test]
async fn recount_skipped_on_a_locked_evaluation_runs_again_on_next_pass() {
    let e1 = EvaluationId::now_v7();
    let (case, running) = start_with_running_builds(shape().one(e1, A, A_OUT), 1).await;
    change_counters(&case, e1, ONE_RUNNING_BUILD_TOO_MANY).await;
    case.commit_nar(output_nar(A, A_OUT)).await;
    complete(&case, &running, A).await;
    let connection = case.db.connection();
    let lock = connection.begin().await.unwrap();
    lock.execute_unprepared(&format!(
        "SELECT 1 FROM evaluation WHERE id = '{e1}' FOR NO KEY UPDATE"
    ))
    .await
    .unwrap();
    case.refresh_waiting_state().await;
    assert_eq!(status(&case, e1).await, EvaluationStatus::Building);

    lock.rollback().await.unwrap();
    case.refresh_waiting_state().await;
    assert_eq!(status(&case, e1).await, EvaluationStatus::Completed);

    case.check("the second pass").await;
    case.finish().await;
}

#[tokio::test]
async fn too_low_counters_neither_end_nor_park_an_evaluation_with_a_running_build() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let (case, running) =
        start_with_running_builds(shape().one(e1, A, A_OUT).one(e2, B, B_OUT), 2).await;
    change_counters(
        &case,
        e1,
        "active_shared_builds = 0, building_shared_builds = 0",
    )
    .await;
    change_counters(
        &case,
        e2,
        "queued_shared_builds = 1, building_shared_builds = 0",
    )
    .await;

    for _ in 0..2 {
        case.refresh_waiting_state().await;
        for evaluation in [e1, e2] {
            let row = case.evaluation(evaluation).await;
            assert_eq!(
                (row.status, row.waiting_reason),
                (EvaluationStatus::Building, None)
            );
        }
    }
    assert_eq!(case.counters(e1).await, [1, 1, 0, 0, 1]);

    case.commit_nar(output_nar(A, A_OUT)).await;
    complete(&case, &running, A).await;
    case.commit_nar(output_nar(B, B_OUT)).await;
    complete(&case, &running, B).await;
    case.refresh_waiting_state().await;
    for evaluation in [e1, e2] {
        assert_eq!(status(&case, evaluation).await, EvaluationStatus::Completed);
    }
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn evaluation_without_worker_ends_on_next_pass_when_the_counters_miss_its_last_build_end() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    case.refresh_waiting_state().await;
    assert_eq!(status(&case, e1).await, EvaluationStatus::Waiting);
    let substituted = gradient_db::sql::status::build(BuildStatus::Substituted);
    case.db
        .execute(&format!(
            "UPDATE derivation_build SET status = {substituted}, substituted = true; \
             DELETE FROM evaluation_shared_build_delta"
        ))
        .await;

    case.refresh_waiting_state().await;
    assert_eq!(status(&case, e1).await, EvaluationStatus::Completed);

    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn pass_does_not_recount_evaluations_that_share_a_running_build() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let (case, _running) = start_with_running_builds(shape().shared(e1, e2), 1).await;
    for evaluation in [e1, e2] {
        change_counters(&case, evaluation, "failed_shared_builds = 5").await;
    }

    case.refresh_waiting_state().await;
    for evaluation in [e1, e2] {
        assert_eq!(
            (
                status(&case, evaluation).await,
                case.counters(evaluation).await
            ),
            (EvaluationStatus::Building, [1, 1, 5, 0, 1])
        );
    }

    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn wrong_counters_do_not_end_an_evaluation_that_is_still_recording() {
    let e1 = EvaluationId::now_v7();
    let (case, running) = start_with_running_builds(shape().one(e1, A, A_OUT), 1).await;
    let recording = i32::from(EvaluationStatus::EvaluatingDerivation);
    change_counters(
        &case,
        e1,
        &format!("status = {recording}, {ONE_RUNNING_BUILD_TOO_MANY}"),
    )
    .await;
    case.commit_nar(output_nar(A, A_OUT)).await;
    complete(&case, &running, A).await;

    for _ in 0..3 {
        case.refresh_waiting_state().await;
        assert_ne!(status(&case, e1).await, EvaluationStatus::Building);
        assert!(!status(&case, e1).await.is_terminal());
    }

    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}
