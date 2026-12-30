/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::channel_updates::{channel_tasks_with_latest_state, latest_evaluation};
use gradient_db::dashboard::{
    StarKind, Viewer, activity, rail_projects, search_commits, star, task_facts,
};
use gradient_db::evaluation_channel_pins::list_newest_pins_for_projects;
use gradient_db::evaluations::branch::{
    evaluation_for_commit_on_branch, has_newer_unaborted_evaluation, newest_on_branch,
};
use gradient_db::evaluations::expected_thunks::expected_thunks;
use gradient_db::evaluations::sbom::start_sbom_evaluation;
use gradient_db::evaluations::{
    TaskEvaluationFilter, get_newest_completed_or_failed_task_evaluations, latest_of_task,
    page_of_task,
};
use gradient_db::maintenance::gc::{
    evaluation_gc_plan, finished_evaluations_of_task_created_before,
    tasks_with_evaluations_to_delete,
};
use gradient_db::maintenance::storage_usage::task_stored_bytes;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::task::TaskKind;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_fixtures::shape::{Shape, shape};
use gradient_types::*;

fn build(id: EvaluationId) -> Shape {
    shape()
        .evaluation(id)
        .evaluation_status(EvaluationStatus::Completed)
        .branch(&branch_key::branch("main"))
}

async fn insert_sbom_evaluation(
    db: &TestDatabase,
    source: EvaluationId,
    status: EvaluationStatus,
) -> EvaluationId {
    let sbom = start_sbom_evaluation(&db.connection(), source, &[])
        .await
        .expect("the sbom evaluation starts");
    db.execute(&format!(
        "UPDATE evaluation sbom SET status = {status}, created_at = source.created_at + interval '1 hour' \
         FROM evaluation source WHERE source.id = '{source}' AND sbom.id = '{sbom}'",
        status = i32::from(status),
    ))
    .await;
    sbom
}

fn ids(evaluations: Vec<MEvaluation>) -> Vec<EvaluationId> {
    evaluations.into_iter().map(|e| e.id).collect()
}

#[tokio::test]
async fn a_channel_shows_its_newest_build_and_not_the_sbom_evaluation() {
    let source = EvaluationId::now_v7();
    let db = build(source)
        .task_option(|task| {
            task.kind = TaskKind::BuildAndPublishChannel;
            task.channel_branch = Some("main".into());
        })
        .into_database()
        .await;
    insert_sbom_evaluation(&db, source, EvaluationStatus::Failed).await;
    let conn = db.connection();

    let latest = latest_evaluation(&conn, db.task_of(source).await, "main")
        .await
        .expect("the newest evaluation is readable");
    assert_eq!(latest.map(|e| e.id), Some(source));
    let shown = channel_tasks_with_latest_state(&conn, db.project_of(source).await)
        .await
        .expect("the channels are readable");
    assert_eq!(
        shown.iter().map(|c| c.evaluation_id).collect::<Vec<_>>(),
        [Some(source)]
    );
    db.finish().await;
}

#[tokio::test]
async fn the_pinned_channel_of_a_project_comes_from_its_newest_build() {
    let (older, newer) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let db = build(older)
        .evaluation(newer)
        .same_task_as(older)
        .evaluation_status(EvaluationStatus::Completed)
        .evaluation_option(|e| e.created_at += chrono::TimeDelta::minutes(1))
        .into_database()
        .await;
    let project = db.project_of(older).await;
    db.execute(&format!(
        "INSERT INTO project_nix_channel (id, project, name, url, managed, created_at) \
         VALUES (uuidv7(), '{project}', 'nixpkgs', 'https://channel', false, now()); \
         INSERT INTO evaluation_channel_pin (evaluation, name, url, locked_url, nar_hash, last_modified) \
         VALUES ('{older}', 'nixpkgs', 'https://channel', 'https://older', 'sha256-a', 1), \
                ('{newer}', 'nixpkgs', 'https://channel', 'https://newer', 'sha256-b', 2)"
    ))
    .await;
    insert_sbom_evaluation(&db, older, EvaluationStatus::Completed).await;

    let pins = list_newest_pins_for_projects(&db.connection(), &[project])
        .await
        .expect("the pins are readable");
    assert_eq!(
        pins.into_iter().map(|p| p.locked_url).collect::<Vec<_>>(),
        ["https://newer"]
    );
    db.finish().await;
}

#[tokio::test]
async fn searching_a_commit_opens_its_build_and_not_the_sbom_evaluation() {
    let source = EvaluationId::now_v7();
    let db = build(source).commit_hash(&[0xAB; 20]).into_database().await;
    insert_sbom_evaluation(&db, source, EvaluationStatus::Completed).await;
    db.execute("UPDATE project SET public = true").await;
    let user = rows::user().id;
    let viewer = Viewer {
        user,
        public_listing: true,
    };
    let hash = "ab".repeat(20);

    let hits = search_commits(&db.connection(), &hash, &hash, viewer)
        .await
        .expect("the search runs");
    assert_eq!(
        hits.iter().map(|hit| hit.evaluation).collect::<Vec<_>>(),
        [source]
    );
    db.finish().await;
}

#[tokio::test]
async fn the_task_list_and_the_latest_evaluation_skip_sbom_evaluations() {
    let source = EvaluationId::now_v7();
    let db = build(source).commit_hash(&[0xAB; 20]).into_database().await;
    insert_sbom_evaluation(&db, source, EvaluationStatus::Failed).await;
    let (conn, task, branch) = (
        db.connection(),
        db.task_of(source).await,
        branch_key::branch("main"),
    );

    let page = page_of_task(&conn, task, TaskEvaluationFilter::default(), 10).await;
    assert_eq!(ids(page.expect("the list")), [source]);
    let latest = latest_of_task(&conn, task, 10).await;
    assert_eq!(ids(latest.expect("the latest evaluations")), [source]);
    let measured = get_newest_completed_or_failed_task_evaluations(&conn, task, 10).await;
    assert_eq!(ids(measured.expect("the finished evaluations")), [source]);

    let newest = newest_on_branch(&conn, task, &branch)
        .await
        .expect("the newest evaluation")
        .expect("the build");
    assert_eq!(newest.id, source);
    let of_commit = evaluation_for_commit_on_branch(&conn, task, &branch, &[0xAB; 20])
        .await
        .expect("the evaluation of the commit");
    assert_eq!(of_commit.map(|e| e.id), Some(source));
    let replaced = has_newer_unaborted_evaluation(&conn, &newest, &[0xAB; 20])
        .await
        .expect("a newer evaluation");
    assert!(!replaced, "the build still reports its status");
    db.finish().await;
}

#[tokio::test]
async fn the_dashboard_shows_the_build_status_and_counts_a_push_once() {
    let source = EvaluationId::now_v7();
    let db = build(source)
        .evaluation_option(|e| {
            e.created_at = gradient_types::now() - chrono::TimeDelta::hours(2);
        })
        .into_database()
        .await;
    let sbom = insert_sbom_evaluation(&db, source, EvaluationStatus::Failed).await;
    db.execute(&format!(
        "UPDATE evaluation SET fetch_started_at = created_at, finished_at = created_at + \
         CASE WHEN id = '{sbom}' THEN interval '30 minutes' ELSE interval '1 minute' END"
    ))
    .await;
    db.execute("UPDATE project SET public = true").await;
    let user = rows::user().id;
    let conn = db.connection();
    let (project, task) = (db.project_of(source).await, db.task_of(source).await);
    for (kind, target) in [
        (StarKind::Project, project.into_inner()),
        (StarKind::Task, task.into_inner()),
    ] {
        star(&conn, user, kind, target).await.expect("the star");
    }

    let projects = rail_projects(&conn, user).await.expect("the projects");
    assert_eq!(
        projects
            .iter()
            .map(|p| (p.status, p.recent_14d))
            .collect::<Vec<_>>(),
        [(Some(EvaluationStatus::Completed), 1)]
    );
    let tasks = task_facts(&conn, user).await.expect("the tasks");
    assert_eq!(
        tasks
            .iter()
            .map(|t| (t.latest.as_ref().map(|l| l.id), t.recent_14d, t.speed_ms))
            .collect::<Vec<_>>(),
        [(Some(source), 1, Some(60_000))]
    );
    let days = activity(&conn, None, 0).await.expect("the activity");
    assert_eq!(
        (
            days.iter().map(|day| day.evaluations).sum::<i64>(),
            days.iter().map(|day| day.failed).sum::<i64>()
        ),
        (1, 0)
    );
    db.finish().await;
}

#[tokio::test]
async fn keep_evaluations_does_not_count_sbom_evaluations_and_removes_them_with_their_source() {
    let (older, newer) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let db = build(older)
        .task_option(|task| task.keep_evaluations = 2)
        .evaluation(newer)
        .same_task_as(older)
        .evaluation_status(EvaluationStatus::Completed)
        .evaluation_option(|e| e.created_at += chrono::TimeDelta::minutes(1))
        .into_database()
        .await;
    let sbom_of_older = insert_sbom_evaluation(&db, older, EvaluationStatus::Completed).await;
    let sbom_of_newer = insert_sbom_evaluation(&db, newer, EvaluationStatus::Completed).await;
    let (conn, task) = (db.connection(), db.task_of(older).await);

    let exceeding = tasks_with_evaluations_to_delete(&conn).await;
    assert_eq!(exceeding.expect("the tasks"), []);
    let nothing = evaluation_gc_plan(&conn, task, 2).await;
    assert_eq!(nothing.expect("the plan"), []);

    db.execute("UPDATE task SET keep_evaluations = 1").await;
    let exceeding = tasks_with_evaluations_to_delete(&conn).await;
    assert_eq!(exceeding.expect("the tasks"), [(task, 1)]);
    let plan = evaluation_gc_plan(&conn, task, 1).await;
    assert_eq!(plan.expect("the plan"), [older, sbom_of_older]);

    db.execute(&format!("DELETE FROM evaluation WHERE id = '{newer}'"))
        .await;
    let plan = evaluation_gc_plan(&conn, task, 2).await;
    assert_eq!(
        plan.expect("the plan"),
        [sbom_of_newer],
        "an sbom evaluation without its source"
    );
    db.finish().await;
}

#[tokio::test]
async fn deleting_old_evaluations_keeps_the_newest_build_when_an_sbom_evaluation_is_newer() {
    let (older, newest) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let db = build(older)
        .evaluation(newest)
        .same_task_as(older)
        .evaluation_status(EvaluationStatus::Failed)
        .evaluation_option(|e| e.created_at += chrono::TimeDelta::minutes(1))
        .into_database()
        .await;
    db.execute(&format!(
        "UPDATE evaluation SET status = {} WHERE id = '{older}'",
        i32::from(EvaluationStatus::Failed)
    ))
    .await;
    let sbom_of_older = insert_sbom_evaluation(&db, older, EvaluationStatus::Completed).await;
    insert_sbom_evaluation(&db, newest, EvaluationStatus::Completed).await;
    let conn = db.connection();

    let deletable = finished_evaluations_of_task_created_before(
        &conn,
        db.task_of(older).await,
        gradient_types::now(),
    )
    .await;
    assert_eq!(deletable.expect("the evaluations"), [older, sbom_of_older]);
    db.finish().await;
}

#[tokio::test]
async fn an_sbom_evaluation_without_its_source_is_deleted_without_a_newer_push() {
    let (source, other) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let db = build(source)
        .evaluation(other)
        .same_task_as(source)
        .evaluation_status(EvaluationStatus::Completed)
        .into_database()
        .await;
    let finished = insert_sbom_evaluation(&db, source, EvaluationStatus::Failed).await;
    let running = insert_sbom_evaluation(&db, source, EvaluationStatus::Building).await;
    let (conn, task) = (db.connection(), db.task_of(source).await);
    let with_source = insert_sbom_evaluation(&db, other, EvaluationStatus::Completed).await;
    db.execute(&format!("DELETE FROM evaluation WHERE id = '{source}'"))
        .await;

    for keep in [0, 5] {
        db.execute(&format!("UPDATE task SET keep_evaluations = {keep}"))
            .await;
        let tasks = tasks_with_evaluations_to_delete(&conn).await;
        assert_eq!(tasks.expect("the tasks"), [(task, keep)], "keep {keep}");
        let plan = evaluation_gc_plan(&conn, task, keep).await;
        assert_eq!(plan.expect("the plan"), [finished], "keep {keep}");
    }

    db.execute(&format!("DELETE FROM evaluation WHERE id = '{finished}'"))
        .await;
    let tasks = tasks_with_evaluations_to_delete(&conn).await;
    assert!(
        tasks.expect("the tasks").is_empty(),
        "only {running} and {with_source}"
    );
    db.finish().await;
}

#[tokio::test]
async fn the_storage_usage_counts_the_evaluations_that_keep_evaluations_counts() {
    let source = EvaluationId::now_v7();
    let db = build(source).into_database().await;
    let sbom = insert_sbom_evaluation(&db, source, EvaluationStatus::Completed).await;
    db.execute(&format!(
        "UPDATE evaluation SET created_at = created_at - interval '2 days' WHERE id = '{sbom}'"
    ))
    .await;
    let oldest = db
        .find::<EEvaluation>(source)
        .await
        .expect("the build")
        .created_at;

    let usage = task_stored_bytes(&db.connection())
        .await
        .expect("the storage usage");
    assert_eq!(
        usage
            .iter()
            .map(|task| (task.evaluations, task.oldest_evaluation_at))
            .collect::<Vec<_>>(),
        [(1, Some(oldest))]
    );
    db.finish().await;
}

#[tokio::test]
async fn the_expected_thunks_of_a_task_come_from_its_builds() {
    let source = EvaluationId::now_v7();
    let db = build(source).into_database().await;
    let sbom = insert_sbom_evaluation(&db, source, EvaluationStatus::Completed).await;
    let conn = db.connection();
    for (evaluation, total_thunks) in [(source, 1_000), (sbom, 10)] {
        gradient_db::rows::insert::<gradient_entity::evaluation_metric::Entity, _>(
            &conn,
            MEvaluationMetric {
                id: gradient_entity::ids::EvaluationMetricId::now_v7(),
                evaluation,
                total_thunks,
                ..Default::default()
            },
        )
        .await
        .expect("the metric");
    }

    let expected = expected_thunks(&conn, db.task_of(source).await).await;
    assert_eq!(expected.expect("the thunks"), Some(1_000));
    db.finish().await;
}
