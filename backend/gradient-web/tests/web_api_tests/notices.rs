/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use gradient_entity::audit_log;
use gradient_entity::ids::NoticeId;
use gradient_entity::notice::{self, NoticeSeverity};
use gradient_fixtures::ids::{project_id, user_id};
use gradient_fixtures::mock::{all_statements, mock_db};
use gradient_fixtures::rows::{
    admin_role, cache, cache_member, cache_view_role, project, project_member, public_project,
    user, view_role,
};
use gradient_fixtures::test_date;
use gradient_test_support::web::{bearer, make_test_server, with_auth};
use gradient_types::SessionId;
use gradient_types::consts::{BASE_CACHE_ROLE_VIEW_ID, BASE_ROLE_ADMIN_ID, BASE_ROLE_VIEW_ID};
use sea_orm::MockDatabase;
use serde_json::{Value, json};

const PROJECT_NOTICES_URL: &str = "/api/v1/projects/test-project/notices";

fn project_notice_row() -> notice::Model {
    notice::Model {
        id: NoticeId::now_v7(),
        project: Some(project_id()),
        cache: None,
        level: NoticeSeverity::Warning,
        title: "Maintenance".into(),
        message: "Builds pause tonight.".into(),
        show_from: test_date(),
        show_until: Some(test_date() + chrono::TimeDelta::hours(2)),
        created_by: Some(user_id()),
        created_at: test_date(),
        updated_at: test_date(),
    }
}

fn as_project_admin() -> (MockDatabase, String) {
    let session = SessionId::now_v7();
    let db = with_auth(mock_db(), session)
        .append_query_results([vec![project()]])
        .append_query_results([vec![project_member(BASE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![admin_role()]]);
    (db, bearer(session))
}

async fn post_project_notice_as_admin(body: Value) -> axum_test::TestResponse {
    let (db, auth) = as_project_admin();
    make_test_server(db.into_connection())
        .post(PROJECT_NOTICES_URL)
        .add_header("authorization", auth)
        .json(&body)
        .await
}

#[tokio::test]
async fn a_member_without_notice_permission_cannot_post_a_project_notice() {
    let session = SessionId::now_v7();
    let db = with_auth(mock_db(), session)
        .append_query_results([vec![project()]])
        .append_query_results([vec![project_member(BASE_ROLE_VIEW_ID)]])
        .append_query_results([vec![view_role()]]);
    let server = make_test_server(db.into_connection());

    let res = server
        .post(PROJECT_NOTICES_URL)
        .add_header("authorization", bearer(session))
        .json(&json!({ "level": "info", "title": "Hello" }))
        .await;

    res.assert_status(StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_cache_member_without_notice_permission_cannot_list_cache_notices() {
    let session = SessionId::now_v7();
    let db = with_auth(mock_db(), session)
        .append_query_results([vec![cache()]])
        .append_query_results([vec![cache_member(BASE_CACHE_ROLE_VIEW_ID)]])
        .append_query_results([vec![cache_view_role()]]);
    let server = make_test_server(db.into_connection());

    let res = server
        .get(&format!("/api/v1/caches/{}/notices", cache().name))
        .add_header("authorization", bearer(session))
        .await;

    res.assert_status(StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn server_notice_routes_reject_users_who_are_not_superusers() {
    for method in ["GET", "POST"] {
        let session = SessionId::now_v7();
        let server = make_test_server(with_auth(mock_db(), session).into_connection());
        let request = match method {
            "GET" => server.get("/api/v1/admin/notices"),
            _ => server
                .post("/api/v1/admin/notices")
                .json(&json!({ "level": "urgent", "title": "Upgrade" })),
        };

        let res = request.add_header("authorization", bearer(session)).await;

        res.assert_status(StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn posting_a_notice_with_invalid_fields_is_rejected() {
    let past = (test_date() - chrono::TimeDelta::days(1))
        .to_string()
        .replace(' ', "T");
    let cases = [
        json!({ "level": "info", "title": "   " }),
        json!({ "level": "info", "title": "x".repeat(81) }),
        json!({ "level": "info", "title": "Ok", "message": "x".repeat(501) }),
        json!({
            "level": "info",
            "title": "Ok",
            "show_from": "2099-01-02T00:00:00",
            "show_until": "2099-01-01T00:00:00",
        }),
        json!({ "level": "info", "title": "Ok", "show_from": past, "show_until": past }),
        json!({ "level": "info", "title": "Ok", "show_from": "2000-01-01T00:00:00", "show_until": past }),
    ];
    for body in cases {
        let res = post_project_notice_as_admin(body.clone()).await;
        assert_eq!(res.status_code(), StatusCode::BAD_REQUEST, "{body}");
    }
}

#[tokio::test]
async fn posting_a_project_notice_stores_the_trimmed_title_and_names_the_creator() {
    let (db, auth) = as_project_admin();
    let db = db
        .append_query_results([vec![project_notice_row()]])
        .append_query_results([Vec::<audit_log::Model>::new()])
        .append_query_results([vec![user()]])
        .into_connection();
    let server = make_test_server(db.clone());

    let res = server
        .post(PROJECT_NOTICES_URL)
        .add_header("authorization", auth)
        .json(&json!({ "level": "warning", "title": "  Maintenance  " }))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["message"]["scope"], "project");
    assert_eq!(body["message"]["level"], "warning");
    assert_eq!(body["message"]["created_by"], "testuser");
    let insert = all_statements(db.into_transaction_log())
        .into_iter()
        .find(|s| s.sql.starts_with(r#"INSERT INTO "notice""#))
        .expect("insert statement");
    let texts: Vec<String> = insert
        .values
        .iter()
        .flat_map(|values| values.0.iter())
        .filter_map(|value| match value {
            sea_orm::Value::String(Some(s)) => Some(s.to_string()),
            _ => None,
        })
        .collect();
    assert!(texts.iter().any(|s| s == "Maintenance"), "{texts:?}");
}

#[tokio::test]
async fn editing_a_notice_of_another_project_is_not_found() {
    let (db, auth) = as_project_admin();
    let db = db.append_query_results([Vec::<notice::Model>::new()]);
    let server = make_test_server(db.into_connection());

    let res = server
        .patch(&format!("{PROJECT_NOTICES_URL}/{}", NoticeId::now_v7()))
        .add_header("authorization", auth)
        .json(&json!({ "title": "Changed" }))
        .await;

    res.assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn editing_a_notice_with_null_end_time_clears_it() {
    let saved = project_notice_row();
    let cleared = notice::Model {
        show_until: None,
        ..saved.clone()
    };
    let (db, auth) = as_project_admin();
    let db = db
        .append_query_results([vec![saved.clone()]])
        .append_query_results([vec![cleared]])
        .append_query_results([Vec::<audit_log::Model>::new()])
        .append_query_results([vec![user()]])
        .into_connection();
    let server = make_test_server(db.clone());

    let res = server
        .patch(&format!("{PROJECT_NOTICES_URL}/{}", saved.id))
        .add_header("authorization", auth)
        .json(&json!({ "show_until": null }))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["message"]["show_until"], Value::Null);
    let update = all_statements(db.into_transaction_log())
        .into_iter()
        .find(|s| s.sql.starts_with(r#"UPDATE "notice""#))
        .expect("update statement");
    assert!(
        update
            .values
            .iter()
            .flat_map(|values| values.0.iter())
            .any(|value| matches!(value, sea_orm::Value::ChronoDateTime(None))),
        "{update:?}"
    );
}

#[tokio::test]
async fn anyone_can_read_the_active_notices_of_a_public_project() {
    let shown = notice::Model {
        created_by: None,
        ..project_notice_row()
    };
    let db = mock_db()
        .append_query_results([vec![public_project()]])
        .append_query_results([vec![shown]]);
    let server = make_test_server(db.into_connection());

    let res = server.get(&format!("{PROJECT_NOTICES_URL}/active")).await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["message"][0]["title"], "Maintenance");
    assert_eq!(body["message"][0]["created_by"], Value::Null);
}
