/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::{Method, StatusCode};
use gradient_entity::api;
use gradient_fixtures::ids::{project_id, user_id};
use gradient_fixtures::mock::{exec_ok, mock_db};
use gradient_fixtures::rows::{live_session, superuser, user};
use gradient_test_support::web::{api_key_project_permission_rows, make_test_server, make_token};
use gradient_types::permissions::{Permission, PermissionMask, mask_from};
use gradient_types::{
    ApiId, MCustomLicense, MLockFileParser, MManufacturer, MProduct, MProjectFilePattern,
    ProjectId, SessionId,
};
use gradient_web::authorization::hash_api_key;
use sea_orm::MockDatabase;
use serde_json::Value;

const RAW_KEY: &str = "superuser-key";

type KeyWithRows = (
    api::Model,
    Vec<gradient_entity::api_key_project_cache_permission::Model>,
);

fn superuser_key(permission: PermissionMask, project: Option<ProjectId>) -> KeyWithRows {
    let now = chrono::Utc::now().naive_utc();
    let key = api::Model {
        id: ApiId::now_v7(),
        owned_by: Some(user_id()),
        name: "key".into(),
        key: hash_api_key(RAW_KEY),
        last_used_at: now,
        created_at: now,
        permission: if project.is_some() { 0 } else { permission },
        ..Default::default()
    };
    let rows = api_key_project_permission_rows(key.id, project, permission);
    (key, rows)
}

fn with_superuser_key(db: MockDatabase, (key, rows): KeyWithRows) -> MockDatabase {
    db.append_query_results([vec![key.clone()]])
        .append_query_results([rows])
        .append_exec_results([exec_ok()])
        .append_query_results([vec![key]])
        .append_query_results([vec![superuser()]])
}

async fn export_state_status_with_key(key: KeyWithRows) -> StatusCode {
    let db = with_empty_export(with_superuser_key(mock_db(), key));
    make_test_server(db.into_connection())
        .get("/api/v1/admin/state?format=json")
        .add_header("authorization", format!("Bearer GRAD{RAW_KEY}"))
        .await
        .status_code()
}

#[tokio::test]
async fn a_limited_api_key_of_a_superuser_is_refused_on_admin_routes() {
    let view_only = superuser_key(mask_from(&[Permission::ViewProject]), None);
    let pinned = superuser_key(mask_from(Permission::ALL), Some(project_id()));

    assert_eq!(
        export_state_status_with_key(view_only).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        export_state_status_with_key(pinned).await,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn a_full_api_key_of_a_superuser_reaches_admin_routes() {
    let full = superuser_key(mask_from(Permission::ALL), None);

    assert_eq!(export_state_status_with_key(full).await, StatusCode::OK);
}

fn with_user(
    db: MockDatabase,
    session_id: SessionId,
    caller: gradient_entity::user::Model,
) -> MockDatabase {
    let session = live_session(session_id);
    db.append_query_results([vec![session.clone()]])
        .append_query_results([vec![session]])
        .append_query_results([vec![caller]])
}

fn with_empty_export(db: MockDatabase) -> MockDatabase {
    db.append_query_results([Vec::<gradient_entity::user::Model>::new()])
        .append_query_results([Vec::<gradient_entity::project::Model>::new()])
        .append_query_results([Vec::<gradient_entity::task::Model>::new()])
        .append_query_results([Vec::<gradient_entity::cache::Model>::new()])
        .append_query_results([Vec::<gradient_entity::role::Model>::new()])
        .append_query_results([Vec::<gradient_entity::cache_role::Model>::new()])
        .append_query_results([Vec::<gradient_entity::api::Model>::new()])
        .append_query_results([Vec::<
            gradient_entity::api_key_project_cache_permission::Model,
        >::new()])
        .append_query_results([Vec::<gradient_entity::worker_registration::Model>::new()])
        .append_query_results([Vec::<gradient_entity::team::Model>::new()])
        .append_query_results([Vec::<gradient_entity::team_user::Model>::new()])
        .append_query_results([Vec::<gradient_entity::team_project::Model>::new()])
        .append_query_results([Vec::<gradient_entity::team_cache::Model>::new()])
        .append_query_results([Vec::<gradient_entity::team_worker::Model>::new()])
        .append_query_results([Vec::<gradient_entity::git_host_connection::Model>::new()])
        .append_query_results([Vec::<gradient_entity::project_user::Model>::new()])
        .append_query_results([Vec::<gradient_entity::cache_user::Model>::new()])
        .append_query_results([Vec::<gradient_entity::user_identity::Model>::new()])
        .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
        .append_query_results([Vec::<gradient_entity::cache_upstream::Model>::new()])
        .append_query_results([Vec::<gradient_entity::task_trigger::Model>::new()])
        .append_query_results([Vec::<gradient_entity::task_action::Model>::new()])
        .append_query_results([Vec::<gradient_entity::task_flake_input_override::Model>::new()])
        .append_query_results([Vec::<gradient_entity::project_secret::Model>::new()])
        .append_query_results([Vec::<gradient_entity::project_git_https_credential::Model>::new()])
        .append_query_results([Vec::<gradient_entity::project_nix_channel::Model>::new()])
        .append_query_results([Vec::<MManufacturer>::new()])
        .append_query_results([Vec::<MCustomLicense>::new()])
        .append_query_results([Vec::<MLockFileParser>::new()])
        .append_query_results([Vec::<MProjectFilePattern>::new()])
        .append_query_results([Vec::<MProduct>::new()])
        .append_query_results([Vec::<gradient_entity::project_git_repository::Model>::new()])
}

#[tokio::test]
async fn admin_routes_reject_non_superuser() {
    let routes = [
        (Method::GET, "/state"),
        (Method::POST, "/github-app/manifest"),
        (Method::POST, "/github-app/credentials"),
        (Method::POST, "/maintenance/deep-gc"),
        (Method::POST, "/draining"),
        (Method::PATCH, "/workers"),
        (Method::GET, "/tasks"),
        (Method::GET, "/tasks/00000000-0000-0000-0000-000000000000"),
        (Method::GET, "/webhooks"),
    ];

    for (method, route) in routes {
        let session_id = SessionId::now_v7();
        let db = with_user(mock_db(), session_id, user());

        let server = make_test_server(db.into_connection());
        let res = server
            .method(method, &format!("/api/v1/admin{route}"))
            .add_header(
                "authorization",
                format!("Bearer {}", make_token(session_id)),
            )
            .await;

        assert_eq!(res.status_code(), StatusCode::FORBIDDEN, "{route}");
    }
}

#[tokio::test]
async fn export_state_rejects_unknown_format() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);
    let db = with_user(mock_db(), session_id, superuser());

    let server = make_test_server(db.into_connection());
    let res = server
        .get("/api/v1/admin/state?format=yaml")
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status_bad_request();
}

#[tokio::test]
async fn export_state_json_returns_empty_shape() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);
    let db = with_empty_export(with_user(mock_db(), session_id, superuser()));

    let server = make_test_server(db.into_connection());
    let res = server
        .get("/api/v1/admin/state?format=json")
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["error"], false);
    for key in [
        "users",
        "projects",
        "tasks",
        "caches",
        "roles",
        "api_keys",
        "workers",
        "git_host_connections",
        "teams",
    ] {
        assert!(
            body["message"][key].is_object(),
            "missing key '{key}' in export"
        );
    }
}

#[tokio::test]
async fn export_state_defaults_to_nix() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);
    let db = with_empty_export(with_user(mock_db(), session_id, superuser()));

    let server = make_test_server(db.into_connection());
    let res = server
        .get("/api/v1/admin/state")
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status_ok();
    assert!(
        res.header("content-type")
            .to_str()
            .unwrap()
            .starts_with("text/plain"),
    );
    let body = res.text();
    assert!(body.starts_with("# `GET /admin/state` generated"));
    assert!(body.contains("users = { };"));
}
