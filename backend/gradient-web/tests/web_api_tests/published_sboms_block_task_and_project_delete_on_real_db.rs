/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::Duration;

use axum::http::StatusCode;
use gradient_db::products::lock_project_rows;
use gradient_db::sbom::publish::lock_project_product_release_rows;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::{
    audit_log, commit, evaluation, product, product_release, project, released_sbom, task,
};
use gradient_fixtures::rows;
use gradient_fixtures::shape::shape;
use gradient_types::ids::*;
use gradient_types::permissions::Permission;
use sea_orm::sea_query::LockType;
use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, QuerySelect, TransactionTrait};
use serde_json::Value;

use super::project_cache_subscriptions_on_real_db::{
    ProjectDeleteWebApiTestSetup,
    start_graph_writer_scheduler_without_startup_recount_and_web_test_server_and_sign_in_project_admin,
};
use super::releases::insert;

struct TaskWithRelease {
    setup: ProjectDeleteWebApiTestSetup,
    evaluation: EvaluationId,
    release: ProductReleaseId,
}

impl TaskWithRelease {
    async fn start() -> Self {
        let evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Building)
            .into_database()
            .await;
        let release = db
            .insert_release_for_evaluation(evaluation, Some("1.0"))
            .await;
        let setup = start_graph_writer_scheduler_without_startup_recount_and_web_test_server_and_sign_in_project_admin(
            db, evaluation,
        )
        .await;
        Self {
            setup,
            evaluation,
            release,
        }
    }

    async fn paths(&self) -> [String; 2] {
        let db = &self.setup.db;
        let task = db
            .find::<task::Entity>(db.task_of(self.evaluation).await)
            .await
            .expect("the task");
        let project = &self.setup.project_name;
        [
            format!("/api/v1/tasks/{project}/{}", task.name),
            format!("/api/v1/projects/{project}"),
        ]
    }

    async fn path(&self, is_project: bool) -> String {
        let [task, project] = self.paths().await;
        if is_project { project } else { task }
    }

    async fn assert_deleted(&self, is_project: bool) {
        let db = &self.setup.db;
        assert!(db.rows::<released_sbom::Entity>().await.is_empty());
        assert!(db.rows::<product_release::Entity>().await.is_empty());
        assert!(db.rows::<product::Entity>().await.is_empty());
        assert!(db.rows::<task::Entity>().await.is_empty());
        assert!(db.rows::<evaluation::Entity>().await.is_empty());
        assert!(db.rows::<commit::Entity>().await.is_empty());
        assert_eq!(db.rows::<project::Entity>().await.is_empty(), is_project);
    }

    async fn assert_evaluation_not_aborted(&self) {
        let kept = self.setup.db.find::<evaluation::Entity>(self.evaluation);
        let kept = kept.await.expect("the evaluation stays");
        assert_eq!(kept.status, EvaluationStatus::Building);
    }

    async fn assert_no_delete_in_progress(&self) {
        let db = &self.setup.db;
        for task in db.rows::<task::Entity>().await {
            assert_eq!(task.deleting_server_instance, None);
        }
        for project in db.rows::<project::Entity>().await {
            assert_eq!(project.deleting_server_instance, None);
        }
    }

    async fn delete(&self, path: &str) -> axum_test::TestResponse {
        self.setup
            .server
            .delete(path)
            .add_header("authorization", self.setup.auth.clone())
            .await
    }
}

async fn delete_with_published_sboms(is_project: bool) {
    let started = TaskWithRelease::start().await;
    let db = &started.setup.db;
    let other = db
        .insert_release_for_evaluation(started.evaluation, Some("1.1"))
        .await;
    for release in [started.release, other] {
        db.insert_released_sbom(release).await;
    }
    let path = started.path(is_project).await;
    for wrong in ["", "?delete_published_sboms=1", "?delete_published_sboms=3"] {
        let response = started.delete(&format!("{path}{wrong}")).await;
        response.assert_status(StatusCode::CONFLICT);
        assert_eq!(response.json::<Value>()["published_sboms"], 2);
    }
    started
        .delete(&format!("{path}?delete_published_sboms=true"))
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(db.rows::<released_sbom::Entity>().await.len(), 2);

    started
        .delete(&format!("{path}?delete_published_sboms=2"))
        .await
        .assert_status_ok();

    started.assert_deleted(is_project).await;
    let audit = db.rows::<audit_log::Entity>().await;
    assert_eq!(audit.len(), 1);
    let metadata = serde_json::to_value(&audit[0].metadata).expect("JSON");
    assert_eq!(metadata["deleted_published_sboms"], 2);
    started.setup.db.finish().await;
}

#[tokio::test]
async fn deleting_a_task_with_published_sboms_needs_the_confirmed_count() {
    delete_with_published_sboms(false).await;
}

#[tokio::test]
async fn deleting_a_project_with_published_sboms_needs_the_confirmed_count() {
    delete_with_published_sboms(true).await;
}

async fn a_failed_delete_keeps_the_published_sboms(is_project: bool) {
    let started = TaskWithRelease::start().await;
    let db = &started.setup.db;
    db.insert_released_sbom(started.release).await;
    let path = started.path(is_project).await;
    let path = format!("{path}?delete_published_sboms=1");
    db.execute(
        "CREATE FUNCTION refuse_change() RETURNS trigger LANGUAGE plpgsql \
         AS $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$",
    )
    .await;
    let deleted_row = if is_project { "project" } else { "task" };
    for (change, table) in [("DELETE", deleted_row), ("INSERT", "audit_log")] {
        db.execute(&format!(
            "CREATE TRIGGER refuse_change BEFORE {change} ON {table} \
             FOR EACH ROW EXECUTE FUNCTION refuse_change()"
        ))
        .await;
        started
            .delete(&path)
            .await
            .assert_status(StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(db.rows::<released_sbom::Entity>().await.len(), 1, "{table}");
        assert_eq!(db.rows::<product::Entity>().await.len(), 1, "{table}");
        assert_eq!(db.rows::<task::Entity>().await.len(), 1, "{table}");
        assert_eq!(db.rows::<project::Entity>().await.len(), 1, "{table}");
        assert!(
            db.rows::<audit_log::Entity>().await.is_empty(),
            "{table}: no entry for a deletion that did not happen"
        );
        started.assert_no_delete_in_progress().await;
        db.execute(&format!("DROP TRIGGER refuse_change ON {table}"))
            .await;
    }

    db.execute(&format!(
        "UPDATE {deleted_row} SET deleting_server_instance = gen_random_uuid()"
    ))
    .await;
    started.delete(&path).await.assert_status_ok();
    started.assert_deleted(is_project).await;
    assert_eq!(db.rows::<audit_log::Entity>().await.len(), 1);
    started.setup.db.finish().await;
}

#[tokio::test]
async fn a_failed_task_delete_keeps_the_published_sboms() {
    a_failed_delete_keeps_the_published_sboms(false).await;
}

#[tokio::test]
async fn a_failed_project_delete_keeps_the_published_sboms() {
    a_failed_delete_keeps_the_published_sboms(true).await;
}

async fn a_second_delete_is_refused_while_the_first_runs(is_project: bool) {
    let started = TaskWithRelease::start().await;
    let db = &started.setup.db;
    let path = started.path(is_project).await;
    let blocked = db.connection().begin().await.expect("a transaction");
    evaluation::Entity::find_by_id(started.evaluation)
        .lock(LockType::Update)
        .one(&blocked)
        .await
        .expect("the evaluation is locked");
    let second_delete = async {
        db.wait_for_row_lock_waiter().await;
        for _ in 0..2 {
            let second = tokio::time::timeout(Duration::from_secs(10), started.delete(&path));
            let second = second.await.expect("the second delete does not wait");
            second.assert_status(StatusCode::CONFLICT);
            assert_eq!(second.json::<Value>()["code"], "delete_in_progress");
        }
        blocked.commit().await.expect("the lock is released");
    };
    let (first, ()) = tokio::join!(started.delete(&path), second_delete);
    first.assert_status_ok();
    started.assert_deleted(is_project).await;
    started.setup.db.finish().await;
}

#[tokio::test]
async fn a_second_delete_of_a_task_is_refused_while_the_first_runs() {
    a_second_delete_is_refused_while_the_first_runs(false).await;
}

#[tokio::test]
async fn a_second_delete_of_a_project_is_refused_while_the_first_runs() {
    a_second_delete_is_refused_while_the_first_runs(true).await;
}

#[tokio::test]
async fn a_failed_delete_ends_its_mark_later_when_the_database_refuses_it_at_first() {
    let started = TaskWithRelease::start().await;
    let db = &started.setup.db;
    db.execute(
        "CREATE FUNCTION refuse_change() RETURNS trigger LANGUAGE plpgsql \
         AS $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$; \
         CREATE TRIGGER refuse_delete BEFORE DELETE ON task \
         FOR EACH ROW EXECUTE FUNCTION refuse_change(); \
         CREATE TRIGGER refuse_clearing BEFORE UPDATE ON task FOR EACH ROW \
         WHEN (NEW.deleting_server_instance IS NULL) EXECUTE FUNCTION refuse_change()",
    )
    .await;
    let path = started.path(false).await;
    let failed = started.delete(&path).await;
    failed.assert_status(StatusCode::INTERNAL_SERVER_ERROR);
    let is_marked = async || {
        let task = db.rows::<task::Entity>().await.remove(0);
        task.deleting_server_instance.is_some()
    };
    assert!(is_marked().await);

    db.execute("DROP TRIGGER refuse_delete ON task; DROP TRIGGER refuse_clearing ON task")
        .await;
    let mark_ends = async {
        while is_marked().await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), mark_ends)
        .await
        .expect("the mark ends");
    started.assert_no_delete_in_progress().await;
    started.delete(&path).await.assert_status_ok();
    started.setup.db.finish().await;
}

#[tokio::test]
async fn deleting_published_sboms_with_a_task_or_project_needs_edit_products() {
    let started = TaskWithRelease::start().await;
    let db = &started.setup.db;
    db.insert_released_sbom(started.release).await;
    db.execute(&format!(
        "UPDATE role SET permission = permission & ~{}::bigint",
        Permission::EditProducts.bit()
    ))
    .await;
    for path in started.paths().await {
        for confirmed in ["", "?delete_published_sboms=1"] {
            let response = started.delete(&format!("{path}{confirmed}")).await;
            response.assert_status(StatusCode::FORBIDDEN);
            assert_eq!(
                response.json::<Value>()["missing_permissions"],
                serde_json::json!(["editProducts"]),
                "{path}"
            );
        }
    }
    let kept = db
        .find::<evaluation::Entity>(started.evaluation)
        .await
        .expect("the evaluation stays");
    assert_eq!(kept.status, EvaluationStatus::Building);
    assert_eq!(db.rows::<released_sbom::Entity>().await.len(), 1);

    db.execute("DELETE FROM released_sbom").await;
    let [task, _] = started.paths().await;
    started.delete(&task).await.assert_status_ok();
    started.setup.db.finish().await;
}

async fn an_sbom_published_during_the_delete_is_kept(is_project: bool) {
    let started = TaskWithRelease::start().await;
    let db = &started.setup.db;
    db.insert_released_sbom(started.release).await;
    let path = started.path(is_project).await;
    let connection = db.connection();
    let project = db.project_of(started.evaluation).await;
    let publishing = connection.begin().await.expect("a transaction");
    lock_project_product_release_rows(&publishing, project, started.release)
        .await
        .expect("the rows are locked")
        .expect("the release exists");
    let publish_while_deleting = async {
        db.wait_for_row_lock_waiter().await;
        released_sbom::Model {
            id: ReleasedSbomId::now_v7(),
            release: started.release,
            document_version: 2,
            published_at: gradient_types::now(),
            ..Default::default()
        }
        .into_active_model()
        .insert(&publishing)
        .await
        .expect("the second SBOM is stored");
        publishing.commit().await.expect("the SBOM is published");
    };
    let confirmed = format!("{path}?delete_published_sboms=1");
    let (response, ()) = tokio::join!(started.delete(&confirmed), publish_while_deleting);
    response.assert_status(StatusCode::CONFLICT);
    assert_eq!(response.json::<Value>()["published_sboms"], 2);
    assert_eq!(db.rows::<released_sbom::Entity>().await.len(), 2);
    assert_eq!(db.rows::<task::Entity>().await.len(), 1);
    started.assert_evaluation_not_aborted().await;
    started.assert_no_delete_in_progress().await;
    assert!(db.rows::<audit_log::Entity>().await.is_empty());

    started
        .delete(&format!("{path}?delete_published_sboms=2"))
        .await
        .assert_status_ok();
    started.assert_deleted(is_project).await;
    started.setup.db.finish().await;
}

#[tokio::test]
async fn an_sbom_published_during_the_delete_of_its_task_is_kept() {
    an_sbom_published_during_the_delete_is_kept(false).await;
}

#[tokio::test]
async fn an_sbom_published_during_the_delete_of_its_project_is_kept() {
    an_sbom_published_during_the_delete_is_kept(true).await;
}

#[tokio::test]
async fn a_task_that_moves_while_its_delete_waits_keeps_its_evaluations() {
    let started = TaskWithRelease::start().await;
    let db = &started.setup.db;
    let other = rows::project_with_id(ProjectId::now_v7(), "other");
    let other_id = other.id;
    insert::<project::Entity>(db, other).await;
    let path = started.path(false).await;
    let project = db.project_of(started.evaluation).await;
    let moving = db.connection().begin().await.expect("a transaction");
    lock_project_rows(&moving, &[project, other_id])
        .await
        .expect("both projects are locked");
    let move_while_deleting = async {
        db.wait_for_row_lock_waiter().await;
        db.execute(&format!("UPDATE task SET project = '{other_id}'"))
            .await;
        moving.commit().await.expect("the task is moved");
    };
    let (response, ()) = tokio::join!(started.delete(&path), move_while_deleting);
    response.assert_status(StatusCode::NOT_FOUND);
    assert_eq!(db.rows::<task::Entity>().await[0].project, other_id);
    started.assert_evaluation_not_aborted().await;
    started.assert_no_delete_in_progress().await;
    started.setup.db.finish().await;
}

#[tokio::test]
async fn a_task_and_a_project_with_published_sboms_are_not_deleted() {
    let started = TaskWithRelease::start().await;
    let db = &started.setup.db;
    db.insert_released_sbom(started.release).await;

    for path in started.paths().await {
        let response = started.delete(&path).await;
        response.assert_status(StatusCode::CONFLICT);
        let body = response.json::<Value>();
        let message = body["message"].to_string();
        assert!(
            message.contains("Number of published SBOMs: 1."),
            "{path}: {message}"
        );
        assert_eq!(body["published_sboms"], 1);
    }

    let kept = db
        .find::<evaluation::Entity>(started.evaluation)
        .await
        .expect("the evaluation stays");
    assert_eq!(kept.status, EvaluationStatus::Building);
    assert_eq!(db.rows::<product::Entity>().await.len(), 1);
    assert_eq!(db.rows::<released_sbom::Entity>().await.len(), 1);
    started.setup.db.finish().await;
}

#[tokio::test]
async fn a_task_with_unpublished_releases_is_deleted_with_them() {
    let started = TaskWithRelease::start().await;
    let [task, _] = started.paths().await;

    started.delete(&task).await.assert_status_ok();

    let db = &started.setup.db;
    assert!(db.rows::<task::Entity>().await.is_empty());
    assert!(db.rows::<evaluation::Entity>().await.is_empty());
    assert!(db.rows::<product_release::Entity>().await.is_empty());
    started.setup.db.finish().await;
}

#[tokio::test]
async fn a_project_with_unpublished_releases_is_deleted_with_them() {
    let started = TaskWithRelease::start().await;
    let [_, project] = started.paths().await;

    started.delete(&project).await.assert_status_ok();

    let db = &started.setup.db;
    assert!(db.rows::<project::Entity>().await.is_empty());
    assert!(db.rows::<product::Entity>().await.is_empty());
    assert!(db.rows::<product_release::Entity>().await.is_empty());
    started.setup.db.finish().await;
}
