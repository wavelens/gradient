/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum_test::TestServer;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::*;
use gradient_entity::{evaluation, project, project_user, role, session, task};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::user_id;
use gradient_fixtures::rows::{admin_role, live_session};
use gradient_fixtures::shape::shape;
use gradient_fixtures::test_date;
use gradient_graph::Graph;
use gradient_storage::NarStore;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::NarStoreKind;
use gradient_types::cli::{EffectiveConfigOption, ServerOptionValueSource};
use sea_orm::{EntityTrait, PaginatorTrait};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::Notify;

const LIB: &str = "cccccccccccccccccccccccccccccccc-lib.drv";
const LIB_OUT: &str = "5f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5f";

fn database_url_option() -> Vec<EffectiveConfigOption> {
    vec![EffectiveConfigOption {
        group: "database".into(),
        field: "url".into(),
        flag: "database-url".into(),
        env: Some("GRADIENT_DATABASE_URL".into()),
        value: None,
        secret: true,
        source: ServerOptionValueSource::Env,
    }]
}

struct StorageArea {
    db: TestDatabase,
    run_cache_maintenance_now: Arc<Notify>,
    server: TestServer,
    auth: String,
    task_path: String,
    evaluations: [EvaluationId; 2],
    _nar_dir: TempDir,
}

async fn storage_area(superuser: bool) -> StorageArea {
    storage_area_with_kind(superuser, NarStoreKind::File).await
}

async fn storage_area_with_kind(superuser: bool, kind: NarStoreKind) -> StorageArea {
    let evaluations = [EvaluationId::now_v7(), EvaluationId::now_v7()];
    let db = shape()
        .evaluation(evaluations[0])
        .evaluation_status(EvaluationStatus::Completed)
        .evaluation_option(|e| e.created_at = test_date())
        .derivation(LIB)
        .output(LIB_OUT)
        .cached_output(LIB)
        .job()
        .evaluation(evaluations[1])
        .same_task_as(evaluations[0])
        .evaluation_status(EvaluationStatus::Completed)
        .evaluation_option(|e| e.created_at = test_date() + chrono::Duration::days(2))
        .into_database()
        .await;
    db.execute(&format!(
        "UPDATE \"user\" SET superuser = {superuser}; \
         UPDATE cached_path SET file_size = 42 WHERE hash = '{LIB_OUT}'"
    ))
    .await;
    let conn = db.connection();
    let session_id = SessionId::now_v7();
    gradient_db::rows::insert::<session::Entity, _>(&conn, live_session(session_id))
        .await
        .expect("the session is written");
    gradient_db::rows::insert::<role::Entity, _>(&conn, admin_role())
        .await
        .expect("the role is written");
    let project = project::Entity::find()
        .one(&conn)
        .await
        .expect("the project reads")
        .expect("a project");
    let task = task::Entity::find()
        .one(&conn)
        .await
        .expect("the task reads")
        .expect("a task");
    gradient_db::rows::insert::<project_user::Entity, _>(
        &conn,
        project_user::Model {
            id: ProjectUserId::now_v7(),
            project: project.id,
            user: user_id(),
            role: gradient_types::consts::BASE_ROLE_ADMIN_ID,
        },
    )
    .await
    .expect("the membership is written");

    let nar_dir = TempDir::new().expect("a NAR directory");
    let graph = Graph::new();
    let state = TestState::new()
        .web_db(conn.clone())
        .worker_db(conn.clone())
        .cache_db(conn)
        .nar_storage(NarStore::local(nar_dir.path()).expect("a local NAR store"))
        .graph(Arc::clone(&graph))
        .config(move |config| {
            config.effective_options = database_url_option();
            config.nar_store_kind = kind;
        })
        .build();
    graph
        .spawn(state.db(), None, None)
        .await
        .expect("the graph writer starts");
    let server = TestServer::new(
        gradient_web::create_router(Arc::clone(&state)).expect("the router builds"),
    );
    StorageArea {
        db,
        run_cache_maintenance_now: Arc::clone(&state.wake.run_cache_maintenance_now),
        server,
        auth: bearer(session_id),
        task_path: format!("/api/v1/tasks/{}/{}/evaluations", project.name, task.name),
        evaluations,
        _nar_dir: nar_dir,
    }
}

impl StorageArea {
    async fn storage(&self) -> axum_test::TestResponse {
        self.server
            .get("/api/v1/admin/storage")
            .add_header("authorization", &self.auth)
            .await
    }

    async fn delete_before(&self, before: &str) -> axum_test::TestResponse {
        self.server
            .delete(&self.task_path)
            .add_query_param("before", before)
            .add_header("authorization", &self.auth)
            .await
    }

    async fn remaining_evaluations(&self) -> u64 {
        evaluation::Entity::find()
            .count(&self.db.connection())
            .await
            .expect("the evaluations count")
    }
}

#[tokio::test]
async fn the_storage_page_attributes_cached_bytes_to_task_and_project() {
    let area = storage_area(true).await;

    let res = area.storage().await;
    res.assert_status_ok();
    let storage = &res.json::<Value>()["message"];
    assert!(
        storage["disk_total_bytes"]
            .as_u64()
            .is_some_and(|total| total > 0)
    );
    assert_eq!(storage["tasks"][0]["bytes"], 42);
    assert_eq!(storage["tasks"][0]["evaluations"], 2);
    assert_eq!(storage["projects"][0]["bytes"], 42);
    assert_eq!(
        storage["projects"][0]["project"]["name"],
        storage["tasks"][0]["project"]["name"]
    );
    area.db.finish().await;
}

#[tokio::test]
async fn the_storage_page_requires_a_superuser() {
    let area = storage_area(false).await;

    area.storage().await.assert_status(StatusCode::FORBIDDEN);
    area.server
        .post("/api/v1/admin/maintenance/gc")
        .add_header("authorization", &area.auth)
        .await
        .assert_status(StatusCode::FORBIDDEN);
    area.db.finish().await;
}

#[tokio::test]
async fn run_gc_now_wakes_the_cache_maintenance() {
    let area = storage_area(true).await;
    let wake = Arc::clone(&area.run_cache_maintenance_now);

    area.server
        .post("/api/v1/admin/maintenance/gc")
        .add_header("authorization", &area.auth)
        .await
        .assert_status(StatusCode::ACCEPTED);
    tokio::time::timeout(Duration::from_secs(1), wake.notified())
        .await
        .expect("the maintenance is woken");
    let events = area.db.texts("SELECT event FROM audit_log").await;
    assert_eq!(events, ["instance.gc.start"]);
    area.db.finish().await;
}

#[tokio::test]
async fn deleting_old_evaluations_keeps_the_newest_finished_one() {
    let area = storage_area(false).await;

    let res = area.delete_before("2030-01-01T00:00:00Z").await;
    res.assert_status_ok();
    assert_eq!(res.json::<Value>()["message"], 1);
    assert_eq!(area.remaining_evaluations().await, 1);
    assert!(
        evaluation::Entity::find_by_id(area.evaluations[1])
            .one(&area.db.connection())
            .await
            .expect("the evaluation reads")
            .is_some()
    );
    area.db.finish().await;
}

#[tokio::test]
async fn deleting_evaluations_needs_permission_to_edit_the_task() {
    let area = storage_area(false).await;
    area.db.execute("DELETE FROM project_user").await;

    let res = area.delete_before("2030-01-01T00:00:00Z").await;
    assert!(res.status_code().is_client_error(), "{}", res.status_code());
    assert_eq!(area.remaining_evaluations().await, 2);
    area.db.finish().await;
}

#[tokio::test]
async fn the_settings_page_shows_option_sources_to_superusers_only() {
    let area = storage_area(true).await;

    let res = area
        .server
        .get("/api/v1/admin/config")
        .add_header("authorization", &area.auth)
        .await;
    res.assert_status_ok();
    let option = &res.json::<Value>()["message"][0];
    assert_eq!(option["source"], "env");
    assert_eq!(option["secret"], true);
    assert!(option.get("value").is_none());

    area.db
        .execute("UPDATE \"user\" SET superuser = false")
        .await;
    area.server
        .get("/api/v1/admin/config")
        .add_header("authorization", &area.auth)
        .await
        .assert_status(StatusCode::FORBIDDEN);
    area.db.finish().await;
}

#[tokio::test]
async fn admin_storage_reports_kind_and_import_status() {
    let area = storage_area_with_kind(true, NarStoreKind::NixStore).await;
    area.db
        .execute(
            "INSERT INTO cached_path (id, hash, nar_object_storage_key, package, nar_hash, nar_size, created_at) VALUES \
             ('93d55136-0ff4-4612-9f2c-2492646929af', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1', 'k1', 'p', 'sha256:x', 1, now()), \
             ('977904de-5ac3-438c-be30-dc75f963fb60', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2', 'k2', 'p', 'sha256:x', 1, now()), \
             ('a71c6a7b-6853-40cb-a759-b4031c9b2734', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa3', 'k3', 'p', 'sha256:x', 1, now()); \
             INSERT INTO nar_awaiting_store_path (cached_path_id, last_error, next_attempt_at, created_at) VALUES \
             ('93d55136-0ff4-4612-9f2c-2492646929af', NULL, now(), '2030-01-02 00:00:00'), \
             ('977904de-5ac3-438c-be30-dc75f963fb60', 'daemon unreachable', now(), '2030-01-01 00:00:00'), \
             ('a71c6a7b-6853-40cb-a759-b4031c9b2734', 'host holds another variant', NULL, '2030-01-03 00:00:00')",
        )
        .await;

    let res = area.storage().await;
    res.assert_status_ok();
    let storage = &res.json::<Value>()["message"];
    assert_eq!(storage["backend"], "nix-store");
    assert_eq!(storage["nix_store"]["waiting"], 2);
    assert_eq!(storage["nix_store"]["blocked"], 1);
    assert_eq!(
        storage["nix_store"]["oldest_waiting_since"],
        "2030-01-01T00:00:00"
    );
    assert_eq!(
        storage["nix_store"]["latest_error"],
        "host holds another variant"
    );

    area.db
        .execute("DELETE FROM nar_awaiting_store_path WHERE next_attempt_at IS NULL")
        .await;
    let res = area.storage().await;
    res.assert_status_ok();
    let storage = &res.json::<Value>()["message"];
    assert_eq!(storage["nix_store"]["blocked"], 0);
    assert!(storage["nix_store"].get("latest_error").is_none());
    area.db.finish().await;
}

#[tokio::test]
async fn admin_storage_omits_import_status_for_file_backend() {
    let area = storage_area(true).await;

    let res = area.storage().await;
    res.assert_status_ok();
    let storage = &res.json::<Value>()["message"];
    assert_eq!(storage["backend"], "file");
    assert!(storage.get("nix_store").is_none());
    area.db.finish().await;
}
