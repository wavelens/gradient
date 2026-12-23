/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::{cache, cache_role, cache_user, ids::*};
use gradient_fixtures::ids::{cache_id, user_id};
use gradient_fixtures::rows::{cache_admin_role, cache_member, cache_view_role};
use gradient_fixtures::test_date;
use gradient_test_support::web::{make_test_server, signed_in};
use gradient_types::consts::BASE_CACHE_ROLE_ADMIN_ID;
use gradient_types::permissions::CachePermission;
use serde_json::{Value, json};

fn cache_row() -> cache::Model {
    cache::Model {
        id: cache_id(),
        name: "test-cache".into(),
        display_name: "Test Cache".into(),
        active: true,
        priority: 30,
        public_key: "pk".into(),
        private_key: "sk".into(),
        created_by: Some(user_id()),
        created_at: test_date(),
        ..Default::default()
    }
}

fn custom_role_row(id: RoleId, name: &str, permission: i64) -> cache_role::Model {
    cache_role::Model {
        id,
        name: name.into(),
        cache: Some(cache_id()),
        permission,
        ..Default::default()
    }
}

#[tokio::test]
async fn list_returns_builtins_and_available_permissions() {
    let (db, auth) = signed_in();
    let custom_id = RoleId::now_v7();

    let db = db
        .append_query_results([vec![cache_row()]])
        .append_query_results([vec![cache_member(BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![
            cache_admin_role(),
            cache_view_role(),
            custom_role_row(custom_id, "pusher", 0),
        ]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .get("/api/v1/caches/test-cache/roles")
        .add_header("authorization", auth)
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["error"], false);
    let roles = body["message"]["roles"].as_array().expect("roles");
    assert!(roles.len() >= 2);
    assert!(
        roles
            .iter()
            .any(|r| r["name"] == "Admin" && r["builtin"] == true)
    );
    assert!(
        roles
            .iter()
            .any(|r| r["name"] == "pusher" && r["builtin"] == false)
    );
    let perms = body["message"]["available_permissions"]
        .as_array()
        .expect("available_permissions");
    assert!(perms.iter().any(|p| p["id"] == "manageCacheMembers"));
    let read_cache = perms
        .iter()
        .find(|p| p["id"] == "readStore")
        .expect("readStore entry");
    assert_eq!(
        read_cache["permission_explanation"],
        CachePermission::ReadStore.permission_explanation()
    );
}

#[tokio::test]
async fn create_role_rejects_duplicate_name() {
    let (db, auth) = signed_in();
    let existing = custom_role_row(RoleId::now_v7(), "pusher", 0);

    let db = db
        .append_query_results([vec![cache_row()]])
        .append_query_results([vec![cache_member(BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![cache_member(BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![existing]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post("/api/v1/caches/test-cache/roles")
        .add_header("authorization", auth)
        .json(&json!({"name": "pusher", "permissions": []}))
        .await;

    res.assert_status(axum::http::StatusCode::CONFLICT);
}

#[tokio::test]
async fn create_role_rejects_unknown_permission() {
    let (db, auth) = signed_in();

    let db = db
        .append_query_results([vec![cache_row()]])
        .append_query_results([vec![cache_member(BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post("/api/v1/caches/test-cache/roles")
        .add_header("authorization", auth)
        .json(&json!({"name": "pusher", "permissions": ["notARealPermission"]}))
        .await;

    res.assert_status(axum::http::StatusCode::BAD_REQUEST);
    let body: Value = res.json();
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("notARealPermission")
    );
}

#[tokio::test]
async fn patch_role_rejects_builtin() {
    let (db, auth) = signed_in();

    let db = db
        .append_query_results([vec![cache_row()]])
        .append_query_results([vec![cache_member(BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![cache_admin_role()]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .patch(&format!(
            "/api/v1/caches/test-cache/roles/{}",
            BASE_CACHE_ROLE_ADMIN_ID
        ))
        .add_header("authorization", auth)
        .json(&json!({"permissions": []}))
        .await;

    res.assert_status(axum::http::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn patch_role_rejects_managed() {
    let (db, auth) = signed_in();
    let custom_id = RoleId::now_v7();
    let managed_custom = cache_role::Model {
        managed: true,
        ..custom_role_row(custom_id, "pusher", 0)
    };

    let db = db
        .append_query_results([vec![cache_row()]])
        .append_query_results([vec![cache_member(BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![managed_custom]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .patch(&format!("/api/v1/caches/test-cache/roles/{}", custom_id))
        .add_header("authorization", auth)
        .json(&json!({"permissions": []}))
        .await;

    res.assert_status(axum::http::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn delete_role_rejects_a_role_granted_to_a_team() {
    let (db, auth) = signed_in();
    let custom_id = RoleId::now_v7();
    let custom = custom_role_row(custom_id, "pusher", 0);

    let db = db
        .append_query_results([vec![cache_row()]])
        .append_query_results([vec![cache_member(BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![custom]])
        .append_query_results([vec![cache_member(BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([Vec::<cache_user::Model>::new()])
        .append_query_results([vec![gradient_entity::team_cache::Model {
            id: TeamCacheId::now_v7(),
            team: TeamId::now_v7(),
            cache: cache_id(),
            role: custom_id,
            grant_source: Default::default(),
            created_at: chrono::Utc::now().naive_utc(),
        }]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .delete(&format!("/api/v1/caches/test-cache/roles/{}", custom_id))
        .add_header("authorization", auth)
        .await;

    res.assert_status(axum::http::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn delete_role_rejects_role_in_use() {
    let (db, auth) = signed_in();
    let custom_id = RoleId::now_v7();
    let custom = custom_role_row(custom_id, "pusher", 0);

    let in_use = cache_user::Model {
        id: CacheUserId::now_v7(),
        cache: cache_id(),
        user: user_id(),
        role: custom_id,
    };

    let db = db
        .append_query_results([vec![cache_row()]])
        .append_query_results([vec![cache_member(BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![custom]])
        .append_query_results([vec![cache_member(BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![in_use]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .delete(&format!("/api/v1/caches/test-cache/roles/{}", custom_id))
        .add_header("authorization", auth)
        .await;

    res.assert_status(axum::http::StatusCode::BAD_REQUEST);
}
