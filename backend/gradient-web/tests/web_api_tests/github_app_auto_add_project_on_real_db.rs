/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

use axum::http::StatusCode;
use axum_test::{TestResponse, TestServer};
use gradient_entity::{
    git_host_connection, incoming_webhook_delivery, project, project_user, role, session, task,
    user,
};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::{project_id, user_id};
use gradient_fixtures::{rows, test_date};
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::GitHostType;
use gradient_types::consts::BASE_ROLE_ADMIN_ID;
use gradient_types::ids::*;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use uuid::Uuid;

const WEBHOOK_SECRET: &str = "github-webhook-secret";

struct Instance {
    db: TestDatabase,
    server: TestServer,
    auth: String,
    github: git_host_connection::Model,
}

async fn instance() -> Instance {
    let db = TestDatabase::create().await;
    let conn = db.connection();
    let session = SessionId::now_v7();
    gradient_db::rows::insert::<user::Entity, _>(&conn, rows::superuser())
        .await
        .unwrap();
    gradient_db::rows::insert::<session::Entity, _>(&conn, rows::live_session(session))
        .await
        .unwrap();
    gradient_db::rows::insert::<project::Entity, _>(&conn, rows::project())
        .await
        .unwrap();
    gradient_db::rows::insert::<role::Entity, _>(&conn, rows::admin_role())
        .await
        .unwrap();
    gradient_db::rows::insert::<project_user::Entity, _>(
        &conn,
        rows::project_member(BASE_ROLE_ADMIN_ID),
    )
    .await
    .unwrap();
    gradient_db::rows::insert::<task::Entity, _>(
        &conn,
        task::Model {
            repository: "https://github.com/acme/app".into(),
            ..rows::task()
        },
    )
    .await
    .unwrap();
    let github = gradient_db::rows::insert::<git_host_connection::Entity, _>(
        &conn,
        git_host_connection::Model {
            id: GitHostConnectionId::now_v7(),
            name: "github-acme".into(),
            display_name: "GitHub".into(),
            git_host_type: GitHostType::GitHub,
            receives_events: true,
            reports_status: true,
            github_installation_id: Some(9999),
            account_login: Some("acme".into()),
            created_by: Some(user_id()),
            created_at: test_date(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let secret_file = std::env::temp_dir().join(format!("gradient-test-secret-{}", Uuid::now_v7()));
    std::fs::write(&secret_file, WEBHOOK_SECRET).unwrap();
    let secret_file = secret_file.to_string_lossy().into_owned();
    let server = TestState::new()
        .web_db(conn.clone())
        .worker_db(conn)
        .cli(|cli| {
            cli.github_app.id = std::num::NonZeroU64::new(1234);
            cli.github_app.private_key_file = Some("/dev/null".into());
            cli.github_app.webhook_secret_file = Some(secret_file);
        })
        .server();
    Instance {
        db,
        server,
        auth: bearer(session),
        github,
    }
}

async fn patch_connection(
    instance: &Instance,
    connection: GitHostConnectionId,
    body: Value,
) -> TestResponse {
    instance
        .server
        .patch(&format!("/api/v1/admin/git-host-connections/{connection}"))
        .add_header("authorization", &instance.auth)
        .json(&body)
        .await
}

async fn stored_auto_add_project(instance: &Instance) -> Option<ProjectId> {
    instance
        .db
        .rows::<git_host_connection::Entity>()
        .await
        .into_iter()
        .find(|row| row.id == instance.github.id)
        .unwrap()
        .auto_add_project_id
}

async fn send_signed_push(instance: &Instance, full_name: &str) {
    let body = serde_json::to_vec(&json!({
        "ref": "refs/heads/main",
        "after": "abcdef0123456789abcdef0123456789abcdef01",
        "repository": {
            "full_name": full_name,
            "clone_url": format!("https://github.com/{full_name}.git"),
            "ssh_url": format!("git@github.com:{full_name}.git"),
        },
        "installation": { "id": 9999 },
    }))
    .unwrap();
    let mut mac = Hmac::<Sha256>::new_from_slice(WEBHOOK_SECRET.as_bytes()).unwrap();
    mac.update(&body);
    let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
    instance
        .server
        .post("/api/v1/hooks/github")
        .add_header("X-GitHub-Event", "push")
        .add_header("X-Hub-Signature-256", signature)
        .bytes(body.into())
        .await
        .assert_status_ok();
}

#[tokio::test]
async fn an_admin_sets_reads_and_clears_the_project_for_new_repositories() {
    let instance = instance().await;

    let set = patch_connection(
        &instance,
        instance.github.id,
        json!({ "auto_add_project": "test-project" }),
    )
    .await;
    set.assert_status_ok();
    assert_eq!(
        set.json::<Value>()["message"]["auto_add_project"],
        "test-project"
    );
    assert_eq!(stored_auto_add_project(&instance).await, Some(project_id()));

    let kept = patch_connection(&instance, instance.github.id, json!({})).await;
    kept.assert_status_ok();
    assert_eq!(stored_auto_add_project(&instance).await, Some(project_id()));

    let cleared = patch_connection(
        &instance,
        instance.github.id,
        json!({ "auto_add_project": null }),
    )
    .await;
    cleared.assert_status_ok();
    assert_eq!(
        cleared.json::<Value>()["message"]["auto_add_project"],
        Value::Null
    );
    assert_eq!(stored_auto_add_project(&instance).await, None);
    instance.db.finish().await;
}

#[tokio::test]
async fn other_fields_unknown_projects_and_other_git_hosts_are_refused() {
    let instance = instance().await;
    let gitea = gradient_db::rows::insert::<git_host_connection::Entity, _>(
        &instance.db.connection(),
        git_host_connection::Model {
            id: GitHostConnectionId::now_v7(),
            name: "gitea".into(),
            display_name: "Gitea".into(),
            git_host_type: GitHostType::Gitea,
            base_url: Some("https://gitea.example.com".into()),
            reports_status: true,
            created_by: Some(user_id()),
            created_at: test_date(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let other_field = patch_connection(
        &instance,
        instance.github.id,
        json!({ "display_name": "Renamed", "auto_add_project": "test-project" }),
    )
    .await;
    let unknown = patch_connection(
        &instance,
        instance.github.id,
        json!({ "auto_add_project": "missing" }),
    )
    .await;
    let not_github = patch_connection(
        &instance,
        gitea.id,
        json!({ "auto_add_project": "test-project" }),
    )
    .await;

    other_field.assert_status(StatusCode::BAD_REQUEST);
    unknown.assert_status(StatusCode::NOT_FOUND);
    not_github.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(stored_auto_add_project(&instance).await, None);
    let rows = instance.db.rows::<git_host_connection::Entity>().await;
    assert!(rows.iter().all(|row| row.auto_add_project_id.is_none()));
    assert!(rows.iter().all(|row| row.display_name != "Renamed"));
    instance.db.finish().await;
}

#[tokio::test]
async fn a_create_request_with_settings_for_new_repositories_is_checked_before_any_row_is_written()
{
    let instance = instance().await;
    let create = |body: Value| {
        instance
            .server
            .put("/api/v1/admin/git-host-connections")
            .add_header("authorization", &instance.auth)
            .json(&body)
    };

    let gitea = create(json!({
        "name": "forge",
        "git_host_type": "gitea",
        "base_url": "https://gitea.example.com",
        "auto_add_task_defaults": { "wildcard": ["packages.*.*"], "report_status": true, "triggers": [{ "type": "reporter_push" }] },
    }))
    .await;
    let unknown_project = create(json!({
        "name": "github",
        "git_host_type": "github",
        "installation_id": 4242,
        "auto_add_project": "missing",
    }))
    .await;
    let post_request_trigger = create(json!({
        "name": "github",
        "git_host_type": "github",
        "installation_id": 4242,
        "auto_add_task_defaults": { "wildcard": ["packages.*.*"], "report_status": true, "triggers": [{ "type": "post_request" }] },
    }))
    .await;

    gitea.assert_status(StatusCode::BAD_REQUEST);
    unknown_project.assert_status(StatusCode::NOT_FOUND);
    post_request_trigger.assert_status(StatusCode::BAD_REQUEST);
    let rows = instance.db.rows::<git_host_connection::Entity>().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    instance.db.finish().await;
}

#[tokio::test]
async fn an_admin_changes_the_defaults_of_added_tasks_and_invalid_defaults_are_refused() {
    let instance = instance().await;
    let defaults = json!({
        "wildcard": ["packages.*.*"],
        "report_status": false,
        "triggers": [{ "type": "time", "cron": "0 2 * * *" }],
    });

    let changed = patch_connection(
        &instance,
        instance.github.id,
        json!({ "auto_add_task_defaults": defaults }),
    )
    .await;
    let post_request = patch_connection(
        &instance,
        instance.github.id,
        json!({ "auto_add_task_defaults": {
            "wildcard": ["packages.*.*"],
            "report_status": true,
            "triggers": [{ "type": "post_request" }],
        } }),
    )
    .await;
    let no_trigger = patch_connection(
        &instance,
        instance.github.id,
        json!({ "auto_add_task_defaults": {
            "wildcard": ["packages.*.*"],
            "report_status": true,
            "triggers": [],
        } }),
    )
    .await;

    changed.assert_status_ok();
    let summary = &changed.json::<Value>()["message"]["auto_add_task_defaults"];
    assert_eq!(summary["wildcard"], json!(["packages.*.*"]));
    assert_eq!(summary["triggers"][0]["cron"], "0 0 2 * * *");
    post_request.assert_status(StatusCode::BAD_REQUEST);
    no_trigger.assert_status(StatusCode::BAD_REQUEST);
    let stored = instance
        .db
        .rows::<git_host_connection::Entity>()
        .await
        .into_iter()
        .find(|row| row.id == instance.github.id)
        .unwrap()
        .auto_add_task_defaults;
    assert_eq!(
        (stored.wildcard, stored.report_status, stored.triggers.len()),
        (vec!["packages.*.*".to_owned()], false, 1)
    );
    instance.db.finish().await;
}

#[tokio::test]
async fn pushes_add_no_task_when_github_cannot_be_asked() {
    let instance = instance().await;
    patch_connection(
        &instance,
        instance.github.id,
        json!({ "auto_add_project": "test-project" }),
    )
    .await
    .assert_status_ok();

    send_signed_push(&instance, "acme/app").await;
    send_signed_push(&instance, "acme/new").await;

    let tasks = instance.db.rows::<task::Entity>().await;
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(tasks[0].repository, "https://github.com/acme/app");
    assert_eq!(
        instance
            .db
            .rows::<incoming_webhook_delivery::Entity>()
            .await
            .len(),
        2
    );
    instance.db.finish().await;
}
