/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

use gradient_entity::team_project::TeamGrantSource;
use gradient_entity::team_user::TeamRole;
use gradient_entity::{cache, cache_invitation, cache_user, ids::*, team_cache, team_user, user};
use gradient_fixtures::ids::{team_id, user_id};
use gradient_fixtures::mock::mock_db;
use gradient_fixtures::rows::{
    cache_admin_role, cache_member_in, cache_view_role, live_session, superuser, team_member, user,
};
use gradient_fixtures::test_date;
use gradient_test_support::web::{make_test_server, make_token, signed_in};
use gradient_types::SessionId;
use gradient_types::consts::{BASE_CACHE_ROLE_ADMIN_ID, BASE_CACHE_ROLE_VIEW_ID};
use sea_orm::{MockDatabase, MockExecResult};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

fn cache_id() -> CacheId {
    CacheId::new(Uuid::parse_str("c0000000-0000-0000-0000-000000000001").unwrap())
}

fn other_user_id() -> UserId {
    UserId::new(Uuid::parse_str("c0000000-0000-0000-0000-000000000002").unwrap())
}

fn cache_row(managed: bool) -> cache::Model {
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
        managed,
        ..Default::default()
    }
}

fn count_row(num: i64) -> BTreeMap<&'static str, sea_orm::Value> {
    let mut row = BTreeMap::new();
    row.insert("num_items", sea_orm::Value::BigInt(Some(num)));
    row
}

fn other_user_row() -> user::Model {
    user::Model {
        id: other_user_id(),
        username: "otheruser".into(),
        name: "Other User".into(),
        email: "other@example.com".into(),
        last_login_at: test_date(),
        created_at: test_date(),
        email_verified: true,
        ..Default::default()
    }
}

fn with_superuser_auth(db: MockDatabase, session_id: SessionId) -> MockDatabase {
    let session = live_session(session_id);
    db.append_query_results([vec![session.clone()]])
        .append_query_results([vec![session]])
        .append_query_results([vec![superuser()]])
}

fn pending_invitation() -> cache_invitation::Model {
    cache_invitation::Model {
        id: CacheInvitationId::now_v7(),
        cache: cache_id(),
        user: other_user_id(),
        role: BASE_CACHE_ROLE_VIEW_ID,
        invited_by: user_id(),
        token: "tok".into(),
        created_at: test_date(),
        expires_at: test_date(),
    }
}

#[tokio::test]
async fn list_members_requires_view_cache() {
    let (db, auth) = signed_in();

    let db = db
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![(
            cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID),
            Some(user()),
        )]])
        .append_query_results([vec![cache_admin_role()]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .get("/api/v1/caches/test-cache/members")
        .add_header("authorization", auth)
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["error"], false);
    let members = body["message"].as_array().expect("members array");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0]["id"], "testuser");
    assert_eq!(members[0]["name"], "Admin");
}

#[tokio::test]
async fn list_members_non_member_gets_not_found() {
    let (db, auth) = signed_in();

    let db = db
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([Vec::<cache_user::Model>::new()]);

    let server = make_test_server(db.into_connection());
    let res = server
        .get("/api/v1/caches/test-cache/members")
        .add_header("authorization", auth)
        .await;

    res.assert_status(axum::http::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn add_member_requires_manage_cache_members() {
    let (db, auth) = signed_in();

    let db = db
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_VIEW_ID)]])
        .append_query_results([vec![cache_view_role()]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post("/api/v1/caches/test-cache/members")
        .add_header("authorization", auth)
        .json(&json!({"user": "otheruser", "role": "View"}))
        .await;

    res.assert_status(axum::http::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn add_member_admin_creates_a_pending_invitation() {
    let (db, auth) = signed_in();

    let db = db
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![other_user_row()]])
        .append_query_results([Vec::<cache_user::Model>::new()])
        .append_query_results([Vec::<cache_invitation::Model>::new()])
        .append_query_results([vec![cache_view_role()]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![pending_invitation()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post("/api/v1/caches/test-cache/members")
        .add_header("authorization", auth)
        .json(&json!({"user": "otheruser", "role": "View"}))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(
        body["message"], "Invitation sent",
        "an admin invites; membership waits on the user accepting"
    );
}

#[tokio::test]
async fn add_member_superuser_skips_the_invitation() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let new_member = cache_user::Model {
        id: CacheUserId::now_v7(),
        cache: cache_id(),
        user: other_user_id(),
        role: BASE_CACHE_ROLE_VIEW_ID,
    };

    let db = with_superuser_auth(mock_db(), session_id)
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![other_user_row()]])
        .append_query_results([Vec::<cache_user::Model>::new()])
        .append_query_results([Vec::<cache_invitation::Model>::new()])
        .append_query_results([vec![cache_view_role()]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![new_member]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post("/api/v1/caches/test-cache/members")
        .add_header("authorization", format!("Bearer {}", token))
        .json(&json!({"user": "otheruser", "role": "View", "add_as_member_immediately": true}))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["message"], "User added");
}

#[tokio::test]
async fn add_member_superuser_without_add_as_member_immediately_creates_a_pending_invitation() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_superuser_auth(mock_db(), session_id)
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![other_user_row()]])
        .append_query_results([Vec::<cache_user::Model>::new()])
        .append_query_results([Vec::<cache_invitation::Model>::new()])
        .append_query_results([vec![cache_view_role()]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![pending_invitation()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post("/api/v1/caches/test-cache/members")
        .add_header("authorization", format!("Bearer {}", token))
        .json(&json!({"user": "otheruser", "role": "View"}))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["message"], "Invitation sent");
}

fn admin_adding_other_user_immediately(
    team_grants: Vec<team_cache::Model>,
    team_members: Vec<team_user::Model>,
) -> (MockDatabase, String) {
    let (db, auth) = signed_in();
    let db = db
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![other_user_row()]])
        .append_query_results([Vec::<cache_user::Model>::new()])
        .append_query_results([Vec::<cache_invitation::Model>::new()])
        .append_query_results([vec![cache_view_role()]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([team_grants])
        .append_query_results([team_members]);
    (db, auth)
}

#[tokio::test]
async fn cache_admin_add_member_immediately_is_forbidden_when_user_is_not_in_owner_team_or_granted_team()
 {
    let (db, auth) = admin_adding_other_user_immediately(Vec::new(), Vec::new());

    let server = make_test_server(db.into_connection());
    let res = server
        .post("/api/v1/caches/test-cache/members")
        .add_header("authorization", auth)
        .json(&json!({"user": "otheruser", "role": "View", "add_as_member_immediately": true}))
        .await;

    res.assert_status(axum::http::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn add_member_cache_admin_adds_immediately_when_user_already_reaches_cache_through_team_grant()
 {
    let grant = team_cache::Model {
        id: TeamCacheId::now_v7(),
        team: team_id(),
        cache: cache_id(),
        role: BASE_CACHE_ROLE_VIEW_ID,
        grant_source: TeamGrantSource::Manual,
        created_at: test_date(),
    };
    let membership = team_user::Model {
        user: other_user_id(),
        ..team_member(TeamRole::Member)
    };
    let new_member = cache_user::Model {
        id: CacheUserId::now_v7(),
        cache: cache_id(),
        user: other_user_id(),
        role: BASE_CACHE_ROLE_VIEW_ID,
    };
    let (db, auth) = admin_adding_other_user_immediately(vec![grant], vec![membership]);
    let db = db
        .append_query_results([vec![new_member]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post("/api/v1/caches/test-cache/members")
        .add_header("authorization", auth)
        .json(&json!({"user": "otheruser", "role": "View", "add_as_member_immediately": true}))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["message"], "User added");
}

#[tokio::test]
async fn update_member_changes_role() {
    let (db, auth) = signed_in();

    let target_member = cache_user::Model {
        id: CacheUserId::now_v7(),
        cache: cache_id(),
        user: other_user_id(),
        role: BASE_CACHE_ROLE_VIEW_ID,
    };
    let updated_member = cache_user::Model {
        role: BASE_CACHE_ROLE_ADMIN_ID,
        ..target_member.clone()
    };

    let db = db
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![other_user_row()]])
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([vec![target_member]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![cache_view_role()]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![updated_member]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);

    let server = make_test_server(db.into_connection());
    let res = server
        .patch("/api/v1/caches/test-cache/members")
        .add_header("authorization", auth)
        .json(&json!({"user": "otheruser", "role": "Admin"}))
        .await;

    res.assert_status_ok();
}

#[tokio::test]
async fn update_member_blocks_demoting_last_admin() {
    let (db, auth) = signed_in();

    let db = db
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![user()]])
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_view_role()]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![count_row(1)]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .patch("/api/v1/caches/test-cache/members")
        .add_header("authorization", auth)
        .json(&json!({"user": "testuser", "role": "View"}))
        .await;

    res.assert_status(axum::http::StatusCode::CONFLICT);
}

#[tokio::test]
async fn remove_member_blocks_last_admin() {
    let (db, auth) = signed_in();

    let db = db
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![user()]])
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![count_row(1)]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .delete("/api/v1/caches/test-cache/members")
        .add_header("authorization", auth)
        .json(&json!({"user": "testuser"}))
        .await;

    res.assert_status(axum::http::StatusCode::CONFLICT);
}

#[tokio::test]
async fn remove_member_view_role_succeeds() {
    let (db, auth) = signed_in();

    let target_member = cache_user::Model {
        id: CacheUserId::now_v7(),
        cache: cache_id(),
        user: other_user_id(),
        role: BASE_CACHE_ROLE_VIEW_ID,
    };

    let db = db
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_query_results([vec![other_user_row()]])
        .append_query_results([vec![cache_row(false)]])
        .append_query_results([vec![target_member]])
        .append_query_results([vec![cache_view_role()]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);

    let server = make_test_server(db.into_connection());
    let res = server
        .delete("/api/v1/caches/test-cache/members")
        .add_header("authorization", auth)
        .json(&json!({"user": "otheruser"}))
        .await;

    res.assert_status_ok();
}

#[tokio::test]
async fn managed_cache_blocks_member_mutations() {
    let (db, auth) = signed_in();

    let db = db
        .append_query_results([vec![cache_row(true)]])
        .append_query_results([vec![cache_member_in(cache_id(), BASE_CACHE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![cache_admin_role()]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .patch("/api/v1/caches/test-cache/members")
        .add_header("authorization", auth)
        .json(&json!({"user": "otheruser", "role": "View"}))
        .await;

    res.assert_status(axum::http::StatusCode::FORBIDDEN);
}
