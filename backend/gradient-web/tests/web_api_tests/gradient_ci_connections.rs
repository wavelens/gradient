/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_fixtures::mock::mock_db;
use gradient_test_support::state::TestState;
use gradient_types::consts::BASE_ROLE_VIEW_ID;
use std::sync::Arc;

use gradient_entity::team_user::TeamRole;
use gradient_entity::{
    ids::*, project_user, proxy_added_workers, role, team_user, team_worker, worker_registration,
};
use gradient_fixtures::ids::user_id;
use gradient_fixtures::rows::{project, project_member, team, view_role};
use gradient_test_support::web::{make_test_server, make_token, signed_in, with_auth};
use gradient_types::SessionId;
use gradient_types::permissions::{Permission, mask_from};
use sea_orm::{DbErr, MockDatabase, RuntimeErr, sqlx};
use serde_json::{Value, json};

const URL: &str = "/api/v1/gradient-ci/connections";
const WORKER_ID: &str = "0199a0b1-c2d3-7e4f-8a6b-9c0d1e2f3a4b";
const TOKEN: &str = "gci1_0199a0b1-c2d3-7e4f-8a6b-9c0d1e2f3a4b_s3cret";

#[derive(Debug)]
struct UniqueViolation;

impl std::fmt::Display for UniqueViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("duplicate key value violates unique constraint")
    }
}

impl std::error::Error for UniqueViolation {}

impl sqlx::error::DatabaseError for UniqueViolation {
    fn message(&self) -> &str {
        "duplicate key value violates unique constraint"
    }

    fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self
    }

    fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
        self
    }

    fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
        self
    }

    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::UniqueViolation
    }
}

fn unique_violation() -> DbErr {
    DbErr::Query(RuntimeErr::SqlxError(Arc::new(sqlx::Error::Database(
        Box::new(UniqueViolation),
    ))))
}

fn temp_crypt_file() -> String {
    let path = std::env::temp_dir().join(format!("gradient-test-crypt-{}", uuid::Uuid::now_v7()));
    std::fs::write(&path, "this-is-a-32-byte-crypt-key!!!!").expect("write temp secret");
    path.to_string_lossy().into_owned()
}

fn mock_database_with_signed_in_project_member_whose_role_grants_manage_workers(
    session_id: SessionId,
) -> MockDatabase {
    let role = role::Model {
        id: RoleId::now_v7(),
        name: "Workers".into(),
        project: Some(project().id),
        permission: mask_from(&[Permission::ViewProject, Permission::ManageWorkers]),
        managed: false,
    };
    with_auth(mock_db(), session_id)
        .append_query_results([vec![project()]])
        .append_query_results([vec![project_member(role.id)]])
        .append_query_results([vec![role]])
}

async fn connect_project(
    server: &axum_test::TestServer,
    session_id: SessionId,
) -> axum_test::TestResponse {
    server
        .post(URL)
        .add_header(
            "authorization",
            format!("Bearer {}", make_token(session_id)),
        )
        .json(&json!({ "scope": "project", "project": "test-project", "token": TOKEN }))
        .await
}

#[tokio::test]
async fn connecting_is_refused_while_gradient_ci_is_turned_off() {
    let (db, auth) = signed_in();
    let server = TestState::new()
        .web_db(db.into_connection())
        .cli(|cli| cli.gradient_ci.enable = false)
        .server();

    let res = server
        .post(URL)
        .add_header("authorization", auth)
        .json(&json!({ "scope": "project", "project": "test-project", "token": TOKEN }))
        .await;

    res.assert_status_forbidden();
}

#[tokio::test]
async fn a_team_connection_needs_a_team_admin() {
    let (db, auth) = signed_in();
    let db = db
        .append_query_results([vec![team()]])
        .append_query_results([vec![team_user::Model {
            id: TeamUserId::now_v7(),
            team: team().id,
            user: user_id(),
            role: TeamRole::Member,
            ..Default::default()
        }]]);
    let server = make_test_server(db.into_connection());

    let res = server
        .post(URL)
        .add_header("authorization", auth)
        .json(&json!({ "scope": "team", "team": "platform", "token": TOKEN }))
        .await;

    res.assert_status_forbidden();
}

#[tokio::test]
async fn a_project_connection_is_hidden_from_non_members() {
    let (db, auth) = signed_in();
    let db = db
        .append_query_results([vec![project()]])
        .append_query_results([Vec::<project_user::Model>::new()]);
    let server = make_test_server(db.into_connection());

    let res = server
        .post(URL)
        .add_header("authorization", auth)
        .json(&json!({ "scope": "project", "project": "test-project", "token": TOKEN }))
        .await;

    res.assert_status_not_found();
}

#[tokio::test]
async fn project_member_with_view_role_cannot_connect_project_to_gradient_ci() {
    let (db, auth) = signed_in();
    let db = db
        .append_query_results([vec![project()]])
        .append_query_results([vec![project_member(BASE_ROLE_VIEW_ID)]])
        .append_query_results([vec![view_role()]]);
    let server = make_test_server(db.into_connection());

    let res = server
        .post(URL)
        .add_header("authorization", auth)
        .json(&json!({ "scope": "project", "project": "test-project", "token": TOKEN }))
        .await;

    res.assert_status_forbidden();
}

#[tokio::test]
async fn a_misplaced_paste_is_a_bad_request_naming_the_prefix() {
    let session_id = SessionId::now_v7();
    let db =
        mock_database_with_signed_in_project_member_whose_role_grants_manage_workers(session_id);
    let server = make_test_server(db.into_connection());

    let res = server
        .post(URL)
        .add_header(
            "authorization",
            format!("Bearer {}", make_token(session_id)),
        )
        .json(&json!({ "scope": "project", "project": "test-project", "token": "GRADabc" }))
        .await;

    res.assert_status_bad_request();
    let body: Value = res.json();
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("gci1_")
    );
}

#[tokio::test]
async fn a_worker_connected_by_another_project_cannot_be_claimed() {
    let session_id = SessionId::now_v7();
    let db =
        mock_database_with_signed_in_project_member_whose_role_grants_manage_workers(session_id)
            .append_query_results([vec![worker_registration::Model {
                peer_id: ProjectId::now_v7(),
                worker_id: WORKER_ID.into(),
                gradient_ci: true,
                ..Default::default()
            }]])
            .append_query_results([Vec::<team_worker::Model>::new()]);
    let server = make_test_server(db.into_connection());

    let res = connect_project(&server, session_id).await;

    res.assert_status(axum::http::StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_concurrent_second_connection_is_a_conflict() {
    let session_id = SessionId::now_v7();
    let db =
        mock_database_with_signed_in_project_member_whose_role_grants_manage_workers(session_id)
            .append_query_results([Vec::<worker_registration::Model>::new()])
            .append_query_results([Vec::<team_worker::Model>::new()])
            .append_query_results([Vec::<proxy_added_workers::Model>::new()])
            .append_query_errors([unique_violation()]);
    let server = TestState::new()
        .web_db(db.into_connection())
        .cli(|cli| cli.secrets.crypt_file = temp_crypt_file())
        .server();

    let res = connect_project(&server, session_id).await;

    res.assert_status(axum::http::StatusCode::CONFLICT);
}
