/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "Test scaffolding: Fixture helpers that cannot construct their own value fail the test loudly."
)]

use axum::http::StatusCode;
use base64::Engine;
use gradient_entity::{
    api, api_key_project_cache_permission as key_permission, cache, ids::*, task,
};
use gradient_fixtures::ids::{cache_id, project_id, user_id};
use gradient_fixtures::mock::{exec_ok, mock_db};
use gradient_fixtures::rows::{
    cache_member, cache_member_in, cache_view_role, cache_with_id, project_with_id, user,
};
use gradient_test_support::state::TestState;
use gradient_test_support::web::{
    api_key_project_permission_rows, make_test_server, make_token,
    mock_api_key_cache_permission_rows, with_auth,
};
use gradient_types::consts::{BASE_CACHE_ROLE_VIEW_ID, BASE_ROLE_ADMIN_ID};
use gradient_types::permissions::{
    CachePermission, Permission, admin_mask, cache_mask_from, mask_from,
};
use sea_orm::MockDatabase;
use serde_json::json;
use sha2::{Digest, Sha256};

fn hash_api_key(raw: &str) -> String {
    let mut h = Sha256::new();
    h.update(raw.as_bytes());
    let mut out = String::with_capacity(64);
    for b in h.finalize() {
        use std::fmt::Write as _;
        write!(&mut out, "{:02x}", b).unwrap();
    }
    out
}

fn key_row(raw: &str, permission: i64) -> api::Model {
    let now = chrono::Utc::now().naive_utc();
    api::Model {
        id: ApiId::now_v7(),
        owned_by: Some(user_id()),
        name: "key".into(),
        key: hash_api_key(raw),
        last_used_at: now,
        created_at: now,
        permission,
        ..Default::default()
    }
}

fn cache_permission_key_row(raw: &str, cache_permission: i64) -> api::Model {
    api::Model {
        cache_permission,
        ..key_row(raw, 0)
    }
}

type KeyWithRows = (api::Model, Vec<key_permission::Model>);

fn api_key_with_one_cache_permission_row(raw: &str, mask: i64) -> KeyWithRows {
    let key = key_row(raw, 0);
    let rows = mock_api_key_cache_permission_rows(key.id, cache_id(), mask);
    (key, rows)
}

fn project_key_row(raw: &str, mask: i64) -> KeyWithRows {
    let key = key_row(raw, 0);
    let rows = api_key_project_permission_rows(key.id, Some(project_id()), mask);
    (key, rows)
}

fn view_project_key(raw: &str) -> api::Model {
    key_row(raw, mask_from(&[Permission::ViewProject]))
}

fn with_key_scope(db: MockDatabase, (key, rows): &KeyWithRows) -> MockDatabase {
    db.append_query_results([vec![key.clone()]])
        .append_query_results([rows.clone()])
        .append_exec_results([exec_ok()])
        .append_query_results([vec![key.clone()]])
        .append_query_results([vec![user()]])
}

fn with_key(db: MockDatabase, key: &api::Model) -> MockDatabase {
    with_key_scope(db, &(key.clone(), Vec::new()))
}

fn private_cache() -> cache::Model {
    gradient_fixtures::rows::cache()
}

fn bearer_key(raw: &str) -> String {
    format!("Bearer GRAD{raw}")
}

fn basic(password: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("nix:{password}"));
    format!("Basic {encoded}")
}

async fn refused_with_key(
    db: MockDatabase,
    raw: &str,
    request: impl FnOnce(&axum_test::TestServer) -> axum_test::TestRequest,
) -> StatusCode {
    let server = make_test_server(db.into_connection());
    request(&server)
        .add_header("authorization", bearer_key(raw))
        .await
        .status_code()
}

#[tokio::test]
async fn any_project_key_cannot_create_a_cache() {
    let raw = "a".repeat(64);
    let db = with_key(mock_db(), &view_project_key(&raw));
    let status = refused_with_key(db, &raw, |s| {
        s.put("/api/v1/caches").json(&json!({
            "name": "new-cache",
            "display_name": "New",
            "description": "",
            "priority": 30,
        }))
    })
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn any_project_key_cannot_change_or_delete_a_member_cache() {
    for method in ["PATCH", "DELETE"] {
        let raw = "b".repeat(64);
        let db = with_key(mock_db(), &key_row(&raw, i64::MAX))
            .append_query_results([vec![private_cache()]]);
        let status = refused_with_key(db, &raw, |s| match method {
            "PATCH" => s
                .patch("/api/v1/caches/test-cache")
                .json(&json!({ "display_name": "Renamed" })),
            _ => s.delete("/api/v1/caches/test-cache"),
        })
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
    }
}

#[tokio::test]
async fn api_keys_cannot_create_list_change_or_delete_teams() {
    let any_project = "d".repeat(64);
    let cache_scope = "e".repeat(64);
    let keys = [
        (
            any_project.clone(),
            (key_row(&any_project, i64::MAX), Vec::new()),
        ),
        (cache_scope.clone(), cache_scope_key(&cache_scope)),
    ];
    for (raw, key) in keys {
        for method in ["PUT", "GET", "PATCH", "DELETE"] {
            let db = with_key_scope(mock_db(), &key);
            let status = refused_with_key(db, &raw, |s| match method {
                "PUT" => s
                    .put("/api/v1/teams")
                    .json(&json!({ "name": "platform", "display_name": "Platform" })),
                "GET" => s.get("/api/v1/teams"),
                "PATCH" => s
                    .patch("/api/v1/teams/platform")
                    .json(&json!({ "display_name": "Renamed" })),
                _ => s.delete("/api/v1/teams/platform"),
            })
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} with {:?}", key.1);
        }
    }
}

fn cache_scope_key(raw: &str) -> KeyWithRows {
    api_key_with_one_cache_permission_row(raw, cache_mask_from(CachePermission::ALL))
}

#[tokio::test]
async fn api_key_without_create_project_permission_cache_pinned_key_and_project_pinned_key_cannot_create_project()
 {
    let without_permission = "h".repeat(64);
    let cache_scope = "i".repeat(64);
    let project_scope = "k".repeat(64);
    for (raw, key) in [
        (
            without_permission.clone(),
            (key_row(&without_permission, admin_mask()), Vec::new()),
        ),
        (cache_scope.clone(), cache_scope_key(&cache_scope)),
        (
            project_scope.clone(),
            project_key_row(&project_scope, mask_from(Permission::ALL)),
        ),
    ] {
        let db = with_key_scope(mock_db(), &key);
        let status = refused_with_key(db, &raw, |s| {
            s.put("/api/v1/projects").json(&json!({
                "name": "new-project",
                "display_name": "New",
                "description": "",
            }))
        })
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{:?}", key.1);
    }
}

#[tokio::test]
async fn unpinned_api_key_without_create_project_permission_cannot_create_project_and_403_body_lists_create_project_missing_permission()
 {
    let raw = "m".repeat(64);
    let db = with_key(mock_db(), &key_row(&raw, admin_mask()));
    let res = make_test_server(db.into_connection())
        .put("/api/v1/projects")
        .add_header("authorization", bearer_key(&raw))
        .json(&json!({
            "name": "new-project",
            "display_name": "New",
            "description": "",
        }))
        .await;
    res.assert_status(StatusCode::FORBIDDEN);
    let body: serde_json::Value = res.json();
    assert_eq!(
        body["missing_permissions"],
        json!(["createProject"]),
        "{body}"
    );
}

#[tokio::test]
async fn unpinned_api_key_with_create_project_permission_creates_project() {
    let raw = "l".repeat(64);
    let key = key_row(
        &raw,
        mask_from(&[Permission::ViewProject, Permission::CreateProject]),
    );
    let inserted = gradient_fixtures::rows::project_named("fresh");
    let membership = gradient_entity::project_user::Model {
        project: inserted.id,
        ..gradient_fixtures::rows::project_member(BASE_ROLE_ADMIN_ID)
    };
    let db = with_key(mock_db(), &key)
        .append_query_results([Vec::<gradient_entity::project::Model>::new()])
        .append_query_results([Vec::<gradient_entity::project::Model>::new()])
        .append_query_results([vec![inserted.clone()]])
        .append_query_results([vec![membership]])
        .append_query_results([Vec::<gradient_entity::team_project::Model>::new()])
        .append_query_results([Vec::<gradient_entity::team_project::Model>::new()])
        .append_query_results([Vec::<gradient_entity::team::Model>::new()])
        .append_exec_results([exec_ok(), exec_ok()]);
    let crypt_file = std::env::temp_dir().join(format!("gradient-test-crypt-{}", ApiId::now_v7()));
    std::fs::write(&crypt_file, "this-is-a-32-byte-crypt-key!!!!").unwrap();

    let res = TestState::new()
        .web_db(db.into_connection())
        .cli(|cli| cli.secrets.crypt_file = crypt_file.to_string_lossy().into_owned())
        .config(|c| c.server.frontend_url = "https://ci.example".into())
        .server()
        .put("/api/v1/projects")
        .add_header("authorization", bearer_key(&raw))
        .json(&json!({
            "name": "fresh",
            "display_name": "Fresh",
            "description": "",
        }))
        .await;

    res.assert_status_ok();
    let body: serde_json::Value = res.json();
    assert_eq!(
        body["message"],
        json!({
            "id": inserted.id.to_string(),
            "name": "fresh",
            "url": "https://ci.example/project/fresh",
        })
    );
}

#[tokio::test]
async fn api_key_needs_task_subscription_and_evaluation_permissions_to_create_project_from_repository()
 {
    let raw = "n".repeat(64);
    let key = key_row(
        &raw,
        mask_from(&[
            Permission::ViewProject,
            Permission::CreateProject,
            Permission::CreateTask,
            Permission::TriggerEvaluation,
        ]),
    );
    let res = make_test_server(with_key(mock_db(), &key).into_connection())
        .put("/api/v1/projects")
        .add_header("authorization", bearer_key(&raw))
        .json(&json!({ "repository_url": "https://github.com/acme/app" }))
        .await;

    res.assert_status(StatusCode::FORBIDDEN);
    let body: serde_json::Value = res.json();
    assert_eq!(
        body["missing_permissions"],
        json!(["manageSubscriptions"]),
        "{body}"
    );
}

#[tokio::test]
async fn cache_scope_key_is_refused_outside_cache_routes() {
    let raw = "j".repeat(64);
    let key = cache_scope_key(&raw);
    for path in [
        "/api/v1/projects",
        "/api/v1/dashboard/tasks",
        "/api/v1/projects/test-project",
        "/api/v1/user/stars",
    ] {
        let db = with_key_scope(mock_db(), &key);
        let status = refused_with_key(db, &raw, |s| s.get(path)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
}

#[tokio::test]
async fn project_scope_key_is_refused_on_routes_reading_all_projects() {
    let raw = "q".repeat(64);
    let key = project_key_row(&raw, mask_from(Permission::ALL));
    for path in [
        "/api/v1/dashboard/tasks",
        "/api/v1/search?q=nightly",
        "/api/v1/board/jobs/pending",
        "/api/v1/metrics/catalog",
    ] {
        let db = with_key_scope(mock_db(), &key);
        let status = refused_with_key(db, &raw, |s| s.get(path)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
}

async fn pull_status(db: MockDatabase, password: &str) -> StatusCode {
    let server = make_test_server(db.into_connection());
    server
        .get("/cache/test-cache/nix-cache-info")
        .add_header("authorization", basic(password))
        .await
        .status_code()
}

fn api_key_row_without_project_or_cache_pin_and_with_view_cache_and_read_store_permissions(
    raw: &str,
) -> api::Model {
    cache_permission_key_row(
        raw,
        cache_mask_from(&[CachePermission::ViewCache, CachePermission::ReadStore]),
    )
}

#[tokio::test]
async fn api_key_with_no_project_or_cache_pin_and_read_store_pulls_from_two_private_caches_where_owner_is_member()
 {
    let raw = "h".repeat(64);
    let other = cache_with_id(CacheId::now_v7(), "other-cache", user_id());
    for (cache, member) in [
        (private_cache(), cache_member(BASE_CACHE_ROLE_VIEW_ID)),
        (
            other.clone(),
            cache_member_in(other.id, BASE_CACHE_ROLE_VIEW_ID),
        ),
    ] {
        let path = format!("/cache/{}/nix-cache-info", cache.name);
        let db = with_key(mock_db().append_query_results([vec![cache]]), &api_key_row_without_project_or_cache_pin_and_with_view_cache_and_read_store_permissions(&raw))
            .append_query_results([vec![member]])
            .append_query_results([vec![cache_view_role()]]);
        let res = make_test_server(db.into_connection())
            .get(&path)
            .add_header("authorization", basic(&format!("GRAD{raw}")))
            .await;
        res.assert_status(StatusCode::OK);
    }
}

#[tokio::test]
async fn api_key_without_cache_permissions_is_refused_download_from_private_cache_with_404() {
    let raw = "i".repeat(64);
    let db = with_key(
        mock_db().append_query_results([vec![private_cache()]]),
        &view_project_key(&raw),
    )
    .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()]);
    let res = make_test_server(db.into_connection())
        .get("/cache/test-cache/nix-cache-info")
        .add_header("authorization", basic(&format!("GRAD{raw}")))
        .await;
    res.assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unpinned_api_key_with_read_store_permission_is_refused_private_cache_download_when_owner_leaves_cache()
 {
    let raw = "j".repeat(64);
    let db = with_key(
        mock_db().append_query_results([vec![private_cache()]]),
        &api_key_row_without_project_or_cache_pin_and_with_view_cache_and_read_store_permissions(
            &raw,
        ),
    )
    .append_query_results([Vec::<gradient_entity::cache_user::Model>::new()]);
    assert_eq!(
        pull_status(db, &format!("GRAD{raw}")).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn unpinned_api_key_without_cache_permissions_downloads_from_public_cache() {
    let raw = "k".repeat(64);
    let public_cache = cache::Model {
        public: true,
        ..private_cache()
    };
    let db = with_key(
        mock_db().append_query_results([vec![public_cache]]),
        &view_project_key(&raw),
    );
    assert_eq!(pull_status(db, &format!("GRAD{raw}")).await, StatusCode::OK);
}

#[tokio::test]
async fn cache_scope_key_pulls_from_its_cache() {
    let raw = "g".repeat(64);
    let key = api_key_with_one_cache_permission_row(
        &raw,
        cache_mask_from(&[CachePermission::ViewCache, CachePermission::ReadStore]),
    );
    let db = with_key_scope(
        mock_db().append_query_results([vec![private_cache()]]),
        &key,
    )
    .append_query_results([vec![cache_member(BASE_CACHE_ROLE_VIEW_ID)]])
    .append_query_results([vec![cache_view_role()]]);
    assert_eq!(pull_status(db, &format!("GRAD{raw}")).await, StatusCode::OK);
}

#[tokio::test]
async fn session_token_pulls_from_a_member_cache() {
    let session_id = SessionId::now_v7();
    let db = with_auth(
        mock_db().append_query_results([vec![private_cache()]]),
        session_id,
    )
    .append_query_results([vec![cache_member(BASE_CACHE_ROLE_VIEW_ID)]])
    .append_query_results([vec![cache_view_role()]]);
    assert_eq!(
        pull_status(db, &make_token(session_id)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn api_key_without_read_cache_permission_is_refused_download_from_cache_with_404() {
    let raw = "s".repeat(64);
    let key = api_key_with_one_cache_permission_row(
        &raw,
        cache_mask_from(&[CachePermission::ViewCache, CachePermission::WriteStore]),
    );
    let db = with_key_scope(
        mock_db().append_query_results([vec![private_cache()]]),
        &key,
    )
    .append_query_results([vec![cache_member(BASE_CACHE_ROLE_VIEW_ID)]])
    .append_query_results([vec![cache_view_role()]]);
    let server = make_test_server(db.into_connection());
    let res = server
        .get("/cache/test-cache/nix-cache-info")
        .add_header("authorization", basic(&format!("GRAD{raw}")))
        .await;
    res.assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn anonymous_private_cache_request_returns_401_without_missing_permission_list() {
    let server = make_test_server(
        mock_db()
            .append_query_results([vec![private_cache()]])
            .into_connection(),
    );
    let res = server.get("/cache/test-cache/nix-cache-info").await;
    res.assert_status(StatusCode::UNAUTHORIZED);
    let body: serde_json::Value = res.json();
    assert!(body.get("missing_permissions").is_none(), "{body}");
}

fn server_for_superuser_key(raw: &str, permission: i64) -> axum_test::TestServer {
    let key = key_row(raw, permission);
    let db = mock_db()
        .append_query_results([vec![key.clone()]])
        .append_query_results([Vec::<
            gradient_entity::api_key_project_cache_permission::Model,
        >::new()])
        .append_exec_results([exec_ok()])
        .append_query_results([vec![key]])
        .append_query_results([vec![gradient_fixtures::rows::superuser()]]);
    make_test_server(db.into_connection())
}

#[tokio::test]
async fn a_superuser_without_superuser_rights_is_told_which_permission_is_missing() {
    let raw = "u".repeat(64);
    let res = server_for_superuser_key(&raw, admin_mask() | Permission::CreateProject.bit())
        .get("/api/v1/metrics/events")
        .add_header("authorization", bearer_key(&raw))
        .await;
    res.assert_status(StatusCode::FORBIDDEN);
    let body: serde_json::Value = res.json();
    assert_eq!(body["code"], "superuser_required", "{body}");
    assert_eq!(
        body["missing_permissions"],
        json!(["readSuperuser"]),
        "{body}"
    );
}

#[tokio::test]
async fn superuser_api_key_with_read_only_permission_allows_get_and_denies_post_on_admin_endpoints()
{
    let raw = "u".repeat(64);
    let read_only = Permission::ViewProject.bit() | Permission::ReadSuperuser.bit();

    let get = server_for_superuser_key(&raw, read_only)
        .get("/api/v1/metrics/events")
        .add_header("authorization", bearer_key(&raw))
        .await;
    assert_ne!(get.status_code(), StatusCode::FORBIDDEN, "{}", get.text());

    let post = server_for_superuser_key(&raw, read_only)
        .post("/api/v1/admin/maintenance/gc")
        .add_header("authorization", bearer_key(&raw))
        .await;
    post.assert_status(StatusCode::FORBIDDEN);
    let body: serde_json::Value = post.json();
    assert_eq!(body["code"], "superuser_required", "{body}");
    assert_eq!(
        body["missing_permissions"],
        json!(["writeSuperuser"]),
        "{body}"
    );
}

#[tokio::test]
async fn project_pinned_api_key_in_token_query_is_refused_on_another_private_project() {
    let raw = "v".repeat(64);
    let key = project_key_row(&raw, mask_from(&[Permission::ViewProject]));
    let other_project = project_with_id(ProjectId::now_v7(), "other-project");
    for path in [
        "/api/v1/tasks/other-project/nightly/badge",
        "/api/v1/tasks/other-project/nightly/entry-point-downloads?eval=hello&filename=out",
    ] {
        let separator = if path.contains('?') { '&' } else { '?' };
        let db = with_key_scope(mock_db(), &key)
            .append_query_results([vec![other_project.clone()]])
            .append_query_results([vec![task::Model {
                project: other_project.id,
                ..gradient_fixtures::rows::task()
            }]])
            .append_query_results([vec![gradient_entity::project_access::Model {
                project: other_project.id,
                user: user_id(),
                role: BASE_ROLE_ADMIN_ID,
                team: None,
            }]])
            .append_query_results([vec![gradient_fixtures::rows::admin_role()]]);
        let res = make_test_server(db.into_connection())
            .get(&format!("{path}{separator}token=GRAD{raw}"))
            .await;
        res.assert_status(StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn a_badge_opened_as_a_page_runs_in_a_sandbox() {
    let project = gradient_types::MProject {
        public: true,
        ..gradient_fixtures::rows::project()
    };
    let db = mock_db()
        .append_query_results([vec![project]])
        .append_query_results([vec![gradient_fixtures::rows::task()]])
        .append_query_results([Vec::<gradient_types::MEvaluation>::new()]);
    let res = make_test_server(db.into_connection())
        .get("/api/v1/tasks/test-project/nightly/badge")
        .await;
    res.assert_status_ok();
    let policy = res.header("content-security-policy");
    assert!(policy.to_str().unwrap().starts_with("sandbox"));
    assert_eq!(res.header("x-content-type-options"), "nosniff");
}

#[tokio::test]
async fn anonymous_request_for_private_project_badge_or_entry_point_download_returns_not_found() {
    for path in [
        "/api/v1/tasks/test-project/nightly/badge",
        "/api/v1/tasks/test-project/nightly/entry-point-downloads?eval=hello&filename=out",
    ] {
        let db = mock_db()
            .append_query_results([vec![gradient_fixtures::rows::project()]])
            .append_query_results([vec![gradient_fixtures::rows::task()]]);
        let private = make_test_server(db.into_connection()).get(path).await;
        private.assert_status(StatusCode::NOT_FOUND);
        let db = mock_db().append_query_results([Vec::<gradient_entity::project::Model>::new()]);
        let missing = make_test_server(db.into_connection()).get(path).await;
        missing.assert_status(StatusCode::NOT_FOUND);
        assert_eq!(private.text(), missing.text());
    }
}

#[tokio::test]
async fn project_pinned_api_key_in_token_query_is_refused_from_source_ip_outside_allow_list() {
    let raw = "w".repeat(64);
    let (key, rows) = project_key_row(&raw, mask_from(&[Permission::ViewProject]));
    let key = (
        api::Model {
            allowed_ips: Some(vec!["203.0.113.7/32".into()]),
            ..key
        },
        rows,
    );
    for path in [
        "/api/v1/tasks/test-project/nightly/badge",
        "/api/v1/tasks/test-project/nightly/entry-point-downloads?eval=hello&filename=out",
    ] {
        let separator = if path.contains('?') { '&' } else { '?' };
        let res = make_test_server(with_key_scope(mock_db(), &key).into_connection())
            .get(&format!("{path}{separator}token=GRAD{raw}"))
            .await;
        res.assert_status(StatusCode::FORBIDDEN);
        assert_eq!(
            res.json::<serde_json::Value>()["message"],
            "API key not allowed from this source IP",
            "{path}"
        );
    }
}

#[tokio::test]
async fn cache_pinned_key_in_token_query_is_refused_on_badge_and_entry_point_download() {
    let raw = "x".repeat(64);
    for path in [
        "/api/v1/tasks/test-project/nightly/badge",
        "/api/v1/tasks/test-project/nightly/entry-point-downloads?eval=hello&filename=out",
    ] {
        let separator = if path.contains('?') { '&' } else { '?' };
        let db = with_key_scope(mock_db(), &cache_scope_key(&raw));
        let res = make_test_server(db.into_connection())
            .get(&format!("{path}{separator}token=GRAD{raw}"))
            .await;
        res.assert_status(StatusCode::FORBIDDEN);
        assert_eq!(
            res.json::<serde_json::Value>()["message"],
            "This API key has only cache permissions and cannot use project endpoints.",
            "{path}"
        );
    }
}
