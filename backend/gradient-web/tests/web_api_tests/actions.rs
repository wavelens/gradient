/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

use axum_test::TestServer;
use gradient_entity::git_host_connection_repository_grant::RepositoryGrantSource;
use gradient_entity::{
    audit_log, evaluation, git_host_connection, git_host_connection_repository_grant, ids::*,
    task_action, task_action_delivery, team, user,
};
use gradient_fixtures::ids::{project_id, task_id, user_id};
use gradient_fixtures::mock::mock_db;
use gradient_fixtures::rows::{admin_role, project, project_member, task};
use gradient_fixtures::test_date;
use gradient_notify::EmailSender;
use gradient_test_support::fakes::email::{InMemoryEmailSender, SentEmail};
use gradient_test_support::state::TestState;
use gradient_test_support::web::make_token;
use gradient_test_support::web::{make_test_server, with_auth};
use gradient_types::consts::BASE_ROLE_ADMIN_ID;
use gradient_types::{ActionType, GitHostType, SessionId};
use sea_orm::MockDatabase;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

fn action_id() -> TaskActionId {
    TaskActionId::new(Uuid::parse_str("00000000-0000-0000-0000-0000000000a1").unwrap())
}

fn send_mail_action_row() -> task_action::Model {
    task_action::Model {
        id: action_id(),
        task: task_id(),
        name: "ops-mail".into(),
        config: json!({
            "type": "send_mail",
            "recipients": ["ops@example.com"],
        }),
        events: json!(["build.completed"]),
        active: true,
        created_by: Some(user_id()),
        created_at: test_date(),
        updated_at: test_date(),
        ..Default::default()
    }
}

fn ops_account() -> user::Model {
    user::Model {
        email: "ops@example.com".into(),
        ..Default::default()
    }
}

fn one_updated_row() -> sea_orm::MockExecResult {
    sea_orm::MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    }
}

fn web_request_action_row() -> task_action::Model {
    task_action::Model {
        id: action_id(),
        task: task_id(),
        name: "hook".into(),
        action_type: ActionType::SendWebRequest,
        config: json!({
            "type": "send_web_request",
            "url": "https://example.com/hook",
            "token": "ENCRYPTED_BLOB",
        }),
        events: json!(["build.completed"]),
        active: true,
        created_by: Some(user_id()),
        created_at: test_date(),
        updated_at: test_date(),
        ..Default::default()
    }
}

fn temp_crypt_secret_file() -> String {
    let path = std::env::temp_dir().join(format!("gradient-test-crypt-{}", Uuid::now_v7()));
    std::fs::write(&path, "this-is-a-32-byte-crypt-key!!!!").expect("write temp secret");
    path.to_string_lossy().into_owned()
}

fn with_task_member(db: MockDatabase) -> MockDatabase {
    db.append_query_results([vec![project()]])
        .append_query_results([vec![task()]])
        .append_query_results([vec![project_member(BASE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![admin_role()]])
}

fn with_task_edit(db: MockDatabase) -> MockDatabase {
    with_given_task_edit(db, task())
}

fn with_given_task_edit(db: MockDatabase, task: gradient_entity::task::Model) -> MockDatabase {
    db.append_query_results([vec![project()]])
        .append_query_results([vec![task]])
        .append_query_results([vec![project_member(BASE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![admin_role()]])
}

fn server_with_email(
    db: sea_orm::DatabaseConnection,
    email: Arc<dyn EmailSender>,
    crypt_secret_file: Option<String>,
) -> TestServer {
    TestState::new()
        .web_db(db)
        .email(email)
        .cli(|cli| {
            if let Some(path) = crypt_secret_file {
                cli.secrets.crypt_file = path;
            }
        })
        .server()
}

const BASE_URL: &str = "/api/v1/tasks/test-project/test-task/actions";

#[tokio::test]
async fn list_actions_empty() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_member(with_auth(mock_db(), session_id))
        .append_query_results([Vec::<task_action::Model>::new()]);

    let server = make_test_server(db.into_connection());
    let res = server
        .get(BASE_URL)
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["error"], false);
    let items = body["message"].as_array().expect("array");
    assert!(items.is_empty());
}

#[tokio::test]
async fn create_send_mail_returns_201_when_smtp_enabled() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_edit(with_auth(mock_db(), session_id))
        .append_query_results([vec![ops_account()]])
        .append_query_results([Vec::<task_action::Model>::new()])
        .append_query_results([vec![send_mail_action_row()]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post(BASE_URL)
        .add_header("authorization", format!("Bearer {}", token))
        .json(&json!({
            "name": "ops-mail",
            "config": {
                "type": "send_mail",
                "recipients": ["ops@example.com"],
            },
            "events": ["build.completed"],
        }))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["error"], false);
    assert_eq!(body["message"]["action"]["action_type"], "send_mail");
    assert_eq!(body["message"]["action"]["name"], "ops-mail");
    assert!(body["message"]["token"].is_null());
}

async fn create_mail_action_with_config(config: Value) -> (axum::http::StatusCode, String) {
    let session_id = SessionId::now_v7();
    let db = with_task_edit(with_auth(mock_db(), session_id))
        .append_query_results([Vec::<user::Model>::new()]);

    let res = make_test_server(db.into_connection())
        .post(BASE_URL)
        .add_header(
            "authorization",
            format!("Bearer {}", make_token(session_id)),
        )
        .json(&json!({
            "name": "ops-mail",
            "config": config,
            "events": ["build.completed"],
        }))
        .await;
    let body: Value = res.json();
    (
        res.status_code(),
        body["message"].as_str().unwrap_or_default().to_string(),
    )
}

#[tokio::test]
async fn a_mail_action_is_refused_for_strangers_bad_addresses_and_oversized_settings() {
    let many: Vec<String> = (0..51).map(|n| format!("ops{n}@example.com")).collect();
    for (config, reason) in [
        (
            json!({ "type": "send_mail", "recipients": ["stranger@example.net"] }),
            "stranger@example.net",
        ),
        (
            json!({ "type": "send_mail", "recipients": ["not an address"] }),
            "valid email address",
        ),
        (
            json!({ "type": "send_mail", "recipients": many }),
            "at most 50 recipients",
        ),
        (
            json!({
                "type": "send_mail",
                "recipients": ["ops@example.com"],
                "subject_template": "x".repeat(201),
            }),
            "at most 200 characters",
        ),
    ] {
        let (status, message) = create_mail_action_with_config(config).await;
        assert_eq!(
            status,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "{message}"
        );
        assert!(message.contains(reason), "{message}");
    }
}

#[tokio::test]
async fn a_mail_action_cannot_address_a_team_without_access() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_edit(with_auth(mock_db(), session_id))
        .append_query_results([Vec::<team::Model>::new()]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post(BASE_URL)
        .add_header("authorization", format!("Bearer {}", token))
        .json(&json!({
            "name": "team-mail",
            "config": {
                "type": "send_mail",
                "recipients": ["team:ghosts"],
            },
            "events": ["build.completed"],
        }))
        .await;

    res.assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn create_send_mail_422_when_smtp_disabled() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_edit(with_auth(mock_db(), session_id));

    let server = server_with_email(
        db.into_connection(),
        Arc::new(InMemoryEmailSender::disabled()) as Arc<dyn EmailSender>,
        None,
    );
    let res = server
        .post(BASE_URL)
        .add_header("authorization", format!("Bearer {}", token))
        .json(&json!({
            "name": "ops-mail",
            "config": {
                "type": "send_mail",
                "recipients": ["ops@example.com"],
            },
        }))
        .await;

    res.assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = res.json();
    assert_eq!(body["error"], true);
    assert!(
        body["message"].as_str().unwrap().contains("SMTP"),
        "expected SMTP mention, got: {}",
        body["message"]
    );
}

#[tokio::test]
async fn create_send_web_request_returns_token_once() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_edit(with_auth(mock_db(), session_id))
        .append_query_results([Vec::<task_action::Model>::new()])
        .append_query_results([vec![web_request_action_row()]]);

    let server = TestState::new()
        .web_db(db.into_connection())
        .cli(|cli| cli.secrets.crypt_file = temp_crypt_secret_file())
        .server();
    let res = server
        .post(BASE_URL)
        .add_header("authorization", format!("Bearer {}", token))
        .json(&json!({
            "name": "hook",
            "config": {
                "type": "send_web_request",
                "url": "https://example.com/hook",
                "token": "supersecret",
            },
            "events": ["build.completed"],
        }))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["error"], false);
    assert_eq!(body["message"]["action"]["action_type"], "send_web_request");
    assert_eq!(body["message"]["token"], "supersecret");
    assert!(
        body["message"]["action"]["config"].get("token").is_none(),
        "stored config must not echo the token back: {}",
        body["message"]["action"]["config"]
    );
}

fn matrix_action_row() -> task_action::Model {
    task_action::Model {
        id: action_id(),
        task: task_id(),
        name: "matrix".into(),
        action_type: ActionType::SendMatrixMessage,
        config: json!({
            "type": "send_matrix_message",
            "homeserver": "https://matrix.example.org",
            "room_id": "!ops:example.org",
            "access_token": "ENCRYPTED_BLOB",
        }),
        events: json!(["build.failed"]),
        active: true,
        created_by: Some(user_id()),
        created_at: test_date(),
        updated_at: test_date(),
        ..Default::default()
    }
}

#[tokio::test]
async fn create_webhook_task_action_with_empty_event_list_is_rejected() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_edit(with_auth(mock_db(), session_id));
    let server = make_test_server(db.into_connection());
    let res = server
        .post(BASE_URL)
        .add_header("authorization", format!("Bearer {}", token))
        .json(&json!({
            "name": "hook",
            "config": { "type": "send_web_request", "url": "https://example.com/hook" },
            "events": [],
        }))
        .await;

    res.assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = res.json();
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("at least one event"),
        "{}",
        body["message"]
    );
}

#[tokio::test]
async fn create_matrix_action_never_echoes_the_access_token() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_edit(with_auth(mock_db(), session_id))
        .append_query_results([Vec::<task_action::Model>::new()])
        .append_query_results([vec![matrix_action_row()]]);

    let server = TestState::new()
        .web_db(db.into_connection())
        .cli(|cli| cli.secrets.crypt_file = temp_crypt_secret_file())
        .server();
    let res = server
        .post(BASE_URL)
        .add_header("authorization", format!("Bearer {}", token))
        .json(&json!({
            "name": "matrix",
            "config": {
                "type": "send_matrix_message",
                "homeserver": "https://matrix.example.org",
                "room_id": "!ops:example.org",
                "access_token": "syt_plain",
            },
            "events": ["build.failed"],
        }))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(
        body["message"]["action"]["action_type"],
        "send_matrix_message"
    );
    assert!(body["message"].get("token").is_none());
    assert!(
        body["message"]["action"]["config"]
            .get("access_token")
            .is_none()
    );
}

async fn create_rejected(config: Value) -> Value {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_edit(with_auth(mock_db(), session_id));

    let server = TestState::new()
        .web_db(db.into_connection())
        .cli(|cli| cli.secrets.crypt_file = temp_crypt_secret_file())
        .server();
    let res = server
        .post(BASE_URL)
        .add_header("authorization", format!("Bearer {}", token))
        .json(&json!({ "name": "chat", "config": config, "events": ["build.failed"] }))
        .await;

    res.assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    res.json()
}

#[tokio::test]
async fn create_chat_action_invalid_config_returns_422() {
    let cases: &[(Value, &str)] = &[
        (
            json!({
                "type": "send_matrix_message",
                "homeserver": "https://matrix.example.org",
                "room_id": "!ops:example.org",
            }),
            "access_token",
        ),
        (
            json!({
                "type": "send_matrix_message",
                "homeserver": "https://matrix.example.org",
                "room_id": "!ops:example.org",
                "access_token": " ",
            }),
            "access_token",
        ),
        (
            json!({
                "type": "send_matrix_message",
                "homeserver": "https://matrix.example.org",
                "room_id": "#ops:example.org",
                "access_token": "t",
            }),
            "room_id",
        ),
        (
            json!({
                "type": "send_slack_message",
                "webhook_url": "http://10.0.0.5/hook",
            }),
            "private address",
        ),
    ];

    for (config, expected) in cases {
        let body = create_rejected(config.clone()).await;
        assert!(
            body["message"].as_str().unwrap().contains(expected),
            "{config}: {body}"
        );
    }
}

#[tokio::test]
async fn read_action_secret_config_field_is_stripped() {
    let slack_row = task_action::Model {
        action_type: ActionType::SendSlackMessage,
        config: json!({ "type": "send_slack_message", "webhook_url": "ENCRYPTED_BLOB" }),
        ..matrix_action_row()
    };
    let cases = [
        (web_request_action_row(), "send_web_request", "token"),
        (slack_row, "send_slack_message", "webhook_url"),
    ];

    for (row, action_type, secret_field) in cases {
        let session_id = SessionId::now_v7();
        let token = make_token(session_id);
        let permission_results = usize::from(action_type == "send_web_request");
        let db = with_task_member(with_auth(mock_db(), session_id))
            .append_query_results([vec![row]])
            .append_query_results(vec![Vec::<task_action::Model>::new(); permission_results])
            .append_query_results([vec![task_action_delivery::Model {
                success: false,
                response_status: Some(503),
                ..delivery_row()
            }]]);

        let server = make_test_server(db.into_connection());
        let res = server
            .get(&format!("{}/{}", BASE_URL, action_id()))
            .add_header("authorization", format!("Bearer {}", token))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(body["error"], false);
        assert_eq!(body["message"]["action_type"], action_type);
        assert!(
            body["message"]["config"].get(secret_field).is_none(),
            "{action_type}: {}",
            body["message"]["config"]
        );
        assert_eq!(body["message"]["last_delivery"]["success"], false);
        assert_eq!(body["message"]["last_delivery"]["response_status"], 503);
    }
}

#[tokio::test]
async fn update_rejects_action_type_change() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_edit(with_auth(mock_db(), session_id))
        .append_query_results([vec![send_mail_action_row()]]);

    let server = make_test_server(db.into_connection());
    let url = format!("{}/{}", BASE_URL, action_id());
    let res = server
        .patch(&url)
        .add_header("authorization", format!("Bearer {}", token))
        .json(&json!({
            "config": {
                "type": "send_web_request",
                "url": "https://example.com/hook",
            },
        }))
        .await;

    res.assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = res.json();
    assert_eq!(body["error"], true);
    assert!(
        body["message"].as_str().unwrap().contains("action_type"),
        "expected action_type mention, got: {}",
        body["message"]
    );
}

async fn patch_stored_matrix_action_with_config_and_read_response_status_body_and_database_transaction_log(
    config: Value,
    accepted: bool,
) -> (axum::http::StatusCode, Value, String) {
    let session_id = SessionId::now_v7();
    let mut db = with_task_edit(with_auth(mock_db(), session_id))
        .append_query_results([vec![matrix_action_row()]]);
    if accepted {
        db = db
            .append_query_results([vec![matrix_action_row()]])
            .append_query_results([Vec::<task_action_delivery::Model>::new()])
            .append_query_results([Vec::<task_action_delivery::Model>::new()]);
    }
    let db = db.into_connection();

    let res = TestState::new()
        .web_db(db.clone())
        .cli(|cli| cli.secrets.crypt_file = temp_crypt_secret_file())
        .server()
        .patch(&format!("{BASE_URL}/{}", action_id()))
        .add_header(
            "authorization",
            format!("Bearer {}", make_token(session_id)),
        )
        .json(&json!({ "config": config }))
        .await;

    (
        res.status_code(),
        res.json(),
        format!("{:?}", db.into_transaction_log()),
    )
}

#[tokio::test]
async fn patch_task_action_without_access_token_from_other_homeserver_is_refused_and_stored_action_is_not_updated()
 {
    let (status, body, log) =
        patch_stored_matrix_action_with_config_and_read_response_status_body_and_database_transaction_log(
            json!({
                "type": "send_matrix_message",
                "homeserver": "https://chat.example.net",
                "room_id": "!ops:example.org",
            }),
            false,
        )
        .await;

    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("access_token"),
        "{body}"
    );
    assert!(!log.contains(r#"UPDATE \"task_action\""#), "{log}");
}

#[tokio::test]
async fn test_patch_task_action_without_token_rejects_https_to_http_homeserver_url_change() {
    let (status, body, log) =
        patch_stored_matrix_action_with_config_and_read_response_status_body_and_database_transaction_log(
            json!({
                "type": "send_matrix_message",
                "homeserver": "http://matrix.example.org",
                "room_id": "!ops:example.org",
            }),
            false,
        )
        .await;

    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
    assert!(!log.contains(r#"UPDATE \"task_action\""#), "{log}");
}

#[tokio::test]
async fn test_patch_matrix_task_action_with_different_host_homeserver_and_new_access_token_is_accepted_and_stores_new_token()
 {
    let (status, body, log) =
        patch_stored_matrix_action_with_config_and_read_response_status_body_and_database_transaction_log(
            json!({
                "type": "send_matrix_message",
                "homeserver": "https://chat.example.net",
                "room_id": "!ops:example.org",
                "access_token": "syt_new_plain",
            }),
            true,
        )
        .await;

    assert_eq!(status, axum::http::StatusCode::OK, "{body} {log}");
    assert!(log.contains(r#"UPDATE \"task_action\""#), "{log}");
    assert!(log.contains("https://chat.example.net"), "{log}");
    assert!(log.contains("access_token"), "{log}");
    assert!(!log.contains("ENCRYPTED_BLOB"), "{log}");
    assert!(!log.contains("syt_new_plain"), "{log}");
}

#[tokio::test]
async fn test_patch_task_action_changing_only_homeserver_url_path_without_token_keeps_stored_token()
{
    let (status, body, log) =
        patch_stored_matrix_action_with_config_and_read_response_status_body_and_database_transaction_log(
            json!({
                "type": "send_matrix_message",
                "homeserver": "https://matrix.example.org/chat/",
                "room_id": "!ops:example.org",
            }),
            true,
        )
        .await;

    assert_eq!(status, axum::http::StatusCode::OK, "{body} {log}");
    assert!(log.contains("https://matrix.example.org/chat/"), "{log}");
    assert!(log.contains("ENCRYPTED_BLOB"), "{log}");
}

#[tokio::test]
async fn changing_the_host_of_a_signed_web_request_needs_the_token_again() {
    for (url, accepted) in [
        ("https://other.example.com/hook", false),
        ("https://example.com/other", true),
    ] {
        let session_id = SessionId::now_v7();
        let mut db = with_task_edit(with_auth(mock_db(), session_id))
            .append_query_results([vec![web_request_action_row()]]);
        if accepted {
            db = db
                .append_query_results([vec![web_request_action_row()]])
                .append_query_results([Vec::<task_action_delivery::Model>::new()])
                .append_query_results([Vec::<task_action_delivery::Model>::new()]);
        }

        let res = make_test_server(db.into_connection())
            .patch(&format!("{BASE_URL}/{}", action_id()))
            .add_header(
                "authorization",
                format!("Bearer {}", make_token(session_id)),
            )
            .json(&json!({ "config": { "type": "send_web_request", "url": url } }))
            .await;

        let expected = if accepted { 200 } else { 400 };
        assert_eq!(
            res.status_code().as_u16(),
            expected,
            "{url}: {}",
            res.text()
        );
    }
}

#[tokio::test]
async fn regenerate_token_returns_new_plaintext() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_edit(with_auth(mock_db(), session_id))
        .append_query_results([vec![web_request_action_row()]])
        .append_query_results([vec![web_request_action_row()]]);

    let server = TestState::new()
        .web_db(db.into_connection())
        .cli(|cli| cli.secrets.crypt_file = temp_crypt_secret_file())
        .server();
    let url = format!("{}/{}/regenerate-token", BASE_URL, action_id());
    let res = server
        .post(&url)
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["error"], false);
    let new_token = body["message"]["token"].as_str().expect("token string");
    assert!(new_token.starts_with("gat_"), "token prefix: {}", new_token);
    assert_ne!(new_token, "old", "token must be newly generated");
}

#[tokio::test]
async fn regenerate_token_rejects_non_web_request_action() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_edit(with_auth(mock_db(), session_id))
        .append_query_results([vec![send_mail_action_row()]]);

    let server = make_test_server(db.into_connection());
    let url = format!("{}/{}/regenerate-token", BASE_URL, action_id());
    let res = server
        .post(&url)
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = res.json();
    assert_eq!(body["error"], true);
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("send_web_request"),
        "expected send_web_request mention, got: {}",
        body["message"]
    );
}

#[tokio::test]
async fn test_fire_links_to_the_latest_evaluation_on_the_frontend() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);
    let evaluation_id =
        EvaluationId::new(Uuid::parse_str("00000000-0000-0000-0000-0000000000e1").unwrap());

    let web_db = with_task_edit(with_auth(mock_db(), session_id))
        .append_query_results([vec![send_mail_action_row()]])
        .append_exec_results([one_updated_row()])
        .append_query_results([Vec::<audit_log::Model>::new()])
        .append_query_results([vec![evaluation::Model {
            id: evaluation_id,
            task: Some(task_id()),
            ..Default::default()
        }]]);
    let worker_db = mock_db()
        .append_query_results([vec![task()]])
        .append_query_results([vec![ops_account()]]);
    let email = Arc::new(InMemoryEmailSender::new());

    let server = TestState::new()
        .web_db(web_db.into_connection())
        .worker_db(worker_db.into_connection())
        .email(email.clone())
        .config(|c| c.server.frontend_url = "https://ci.example.org".into())
        .server();
    let res = server
        .post(&format!("{}/{}/test", BASE_URL, action_id()))
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status_ok();
    let bodies: Vec<String> = email
        .sent()
        .into_iter()
        .filter_map(|mail| match mail {
            SentEmail::ActionMail { body, .. } => Some(body),
            _ => None,
        })
        .collect();
    let expected =
        format!("Link: https://ci.example.org/project/test-project/log/{evaluation_id}\n");
    assert!(
        bodies.iter().any(|body| body.contains(&expected)),
        "{bodies:?}"
    );
}

#[tokio::test]
async fn a_second_test_within_five_seconds_is_refused() {
    let session_id = SessionId::now_v7();
    let web_db = with_task_edit(with_auth(mock_db(), session_id))
        .append_query_results([vec![send_mail_action_row()]])
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 0,
        }]);
    let email = Arc::new(InMemoryEmailSender::new());

    let res = TestState::new()
        .web_db(web_db.into_connection())
        .email(email.clone())
        .server()
        .post(&format!("{}/{}/test", BASE_URL, action_id()))
        .add_header(
            "authorization",
            format!("Bearer {}", make_token(session_id)),
        )
        .await;

    res.assert_status(axum::http::StatusCode::TOO_MANY_REQUESTS);
    assert!(email.sent().is_empty());
}

async fn test_fire_web_request(url: &str) -> Value {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);
    let action = task_action::Model {
        config: json!({ "type": "send_web_request", "url": url }),
        ..web_request_action_row()
    };
    let web_db = with_task_edit(with_auth(mock_db(), session_id))
        .append_query_results([vec![action]])
        .append_exec_results([one_updated_row()])
        .append_query_results([Vec::<audit_log::Model>::new()])
        .append_query_results([Vec::<evaluation::Model>::new()]);

    let server = TestState::new()
        .web_db(web_db.into_connection())
        .worker_db(mock_db().into_connection())
        .server();
    let res = server
        .post(&format!("{}/{}/test", BASE_URL, action_id()))
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    json!({ "status": res.status_code().as_u16(), "body": res.json::<Value>() })
}

#[tokio::test]
async fn a_test_fire_to_a_rejected_url_names_the_reason_as_a_bad_request() {
    let res = test_fire_web_request("http://localhost/hook").await;

    assert_eq!(res["status"], 400);
    assert!(
        res["body"]["message"]
            .as_str()
            .unwrap()
            .contains("URL rejected"),
        "{res}"
    );
}

#[tokio::test]
async fn a_test_fire_to_an_unreachable_host_names_the_reason_as_a_bad_gateway() {
    let res = test_fire_web_request("https://gradient-test.invalid/hook").await;

    assert_eq!(res["status"], 502);
    let message = res["body"]["message"].as_str().unwrap();
    assert!(message.contains("gradient-test.invalid"), "{res}");
    assert!(!message.contains("send HTTP request"), "{res}");
}

fn delivery_id() -> TaskActionDeliveryId {
    TaskActionDeliveryId::new(Uuid::parse_str("00000000-0000-0000-0000-0000000000d1").unwrap())
}

fn delivery_row() -> task_action_delivery::Model {
    task_action_delivery::Model {
        id: delivery_id(),
        action_id: action_id(),
        event: "build.completed".into(),
        request_body: r#"{"event":"build.completed"}"#.into(),
        response_status: Some(200),
        response_body: Some(r#"{"ok":true}"#.into()),
        success: true,
        duration_ms: 42,
        delivered_at: test_date(),
        ..Default::default()
    }
}

#[tokio::test]
async fn list_deliveries_excludes_bodies() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_member(with_auth(mock_db(), session_id))
        .append_query_results([vec![send_mail_action_row()]])
        .append_query_results([vec![delivery_row()]]);

    let server = make_test_server(db.into_connection());
    let url = format!("{}/{}/deliveries", BASE_URL, action_id());
    let res = server
        .get(&url)
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["error"], false);
    let items = body["message"].as_array().expect("array");
    assert_eq!(items.len(), 1);
    assert!(
        items[0].get("request_body").is_none(),
        "list must not expose request_body"
    );
    assert!(
        items[0].get("response_body").is_none(),
        "list must not expose response_body"
    );
    assert_eq!(items[0]["event"], "build.completed");
    assert_eq!(items[0]["success"], true);
}

#[tokio::test]
async fn get_delivery_detail_includes_bodies() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_member(with_auth(mock_db(), session_id))
        .append_query_results([vec![send_mail_action_row()]])
        .append_query_results([vec![delivery_row()]]);

    let server = make_test_server(db.into_connection());
    let url = format!("{}/{}/deliveries/{}", BASE_URL, action_id(), delivery_id());
    let res = server
        .get(&url)
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["error"], false);
    let msg = &body["message"];
    assert_eq!(msg["request_body"], r#"{"event":"build.completed"}"#);
    assert_eq!(msg["response_body"], r#"{"ok":true}"#);
    assert_eq!(msg["event"], "build.completed");
}

#[tokio::test]
async fn list_deliveries_404_on_unknown_action() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_member(with_auth(mock_db(), session_id))
        .append_query_results([Vec::<task_action::Model>::new()]);

    let server = make_test_server(db.into_connection());
    let unknown_id = TaskActionId::now_v7();
    let url = format!("{}/{}/deliveries", BASE_URL, unknown_id);
    let res = server
        .get(&url)
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status(axum::http::StatusCode::NOT_FOUND);
    let body: Value = res.json();
    assert_eq!(body["error"], true);
}

#[tokio::test]
async fn state_file_task_refuses_action_changes() {
    let session_id = SessionId::now_v7();
    let auth = format!("Bearer {}", make_token(session_id));
    let action = format!("{}/{}", BASE_URL, action_id());
    let new_action = json!({
        "name": "hook",
        "config": { "type": "send_web_request", "url": "https://example.com/hook" },
        "events": ["build.completed"],
    });

    for (method, url, body) in [
        (axum::http::Method::POST, BASE_URL, new_action),
        (
            axum::http::Method::PATCH,
            &action,
            json!({ "active": false }),
        ),
        (axum::http::Method::DELETE, &action, Value::Null),
    ] {
        let managed_task = gradient_entity::task::Model {
            managed: true,
            ..task()
        };
        let db = with_given_task_edit(with_auth(mock_db(), session_id), managed_task);
        let res = make_test_server(db.into_connection())
            .method(method.clone(), url)
            .add_header("authorization", &auth)
            .json(&body)
            .await;

        res.assert_status_forbidden();
        let body: Value = res.json();
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .contains("state-managed Task"),
            "{method}: {body}"
        );
    }
}

#[tokio::test]
async fn delete_returns_404_when_unknown() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);

    let db = with_task_edit(with_auth(mock_db(), session_id))
        .append_query_results([Vec::<task_action::Model>::new()]);

    let server = make_test_server(db.into_connection());
    let unknown_id = TaskActionId::now_v7();
    let url = format!("{}/{}", BASE_URL, unknown_id);
    let res = server
        .delete(&url)
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status(axum::http::StatusCode::NOT_FOUND);
    let body: Value = res.json();
    assert_eq!(body["error"], true);
}

fn build_instance_gitea_connection_for_task_repository_host() -> git_host_connection::Model {
    git_host_connection::Model {
        id: GitHostConnectionId::now_v7(),
        project: None,
        name: "instance-gitea".into(),
        display_name: "Instance Gitea".into(),
        git_host_type: GitHostType::Gitea,
        base_url: Some("https://github.com".into()),
        access_token: Some("encrypted".into()),
        reports_status: true,
        created_by: Some(user_id()),
        created_at: test_date(),
        ..Default::default()
    }
}

fn build_task_repository_grant_for_git_host_connection(
    connection: GitHostConnectionId,
) -> git_host_connection_repository_grant::Model {
    git_host_connection_repository_grant::Model {
        id: GitHostConnectionRepositoryGrantId::now_v7(),
        git_host_connection: connection,
        project: project_id(),
        repository_owner: "test".into(),
        repository_name: Some("repo".into()),
        source: RepositoryGrantSource::Admin,
        created_by: Some(user_id()),
        created_at: test_date(),
    }
}

fn open_pull_request_action_request_body() -> Value {
    json!({ "name": "update-inputs", "config": { "type": "open_pr" } })
}

fn task_with_git_host_connection(connection: GitHostConnectionId) -> gradient_entity::task::Model {
    gradient_entity::task::Model {
        git_host_connection: Some(connection),
        ..task()
    }
}

#[tokio::test]
async fn open_pr_action_without_git_host_is_rejected() {
    let session_id = SessionId::now_v7();
    let db = with_task_edit(with_auth(mock_db(), session_id)).into_connection();

    let res = make_test_server(db.clone())
        .post(BASE_URL)
        .add_header(
            "authorization",
            format!("Bearer {}", make_token(session_id)),
        )
        .json(&open_pull_request_action_request_body())
        .await;

    res.assert_status_bad_request();
    assert_eq!(
        res.json::<Value>()["message"],
        "Select a connection to a Git host on the task before adding a pull request action."
    );
    assert!(!format!("{:?}", db.into_transaction_log()).contains(r#"INSERT INTO \"task_action\""#));
}

#[tokio::test]
async fn reactivate_open_pr_action_without_git_host_is_rejected() {
    let session_id = SessionId::now_v7();
    let paused = task_action::Model {
        action_type: ActionType::OpenPr,
        config: json!({ "type": "open_pr" }),
        events: json!([]),
        active: false,
        ..send_mail_action_row()
    };
    let db = with_task_edit(with_auth(mock_db(), session_id))
        .append_query_results([vec![paused]])
        .into_connection();

    let res = make_test_server(db.clone())
        .patch(&format!("{BASE_URL}/{}", action_id()))
        .add_header(
            "authorization",
            format!("Bearer {}", make_token(session_id)),
        )
        .json(&json!({ "active": true }))
        .await;

    res.assert_status_bad_request();
    assert!(!format!("{:?}", db.into_transaction_log()).contains(r#"UPDATE \"task_action\""#));
}

#[tokio::test]
async fn open_pr_refused_for_instance_connection_without_repository_grant() {
    let session_id = SessionId::now_v7();
    let connection = build_instance_gitea_connection_for_task_repository_host();
    let db = with_given_task_edit(
        with_auth(mock_db(), session_id),
        task_with_git_host_connection(connection.id),
    )
    .append_query_results([vec![connection.clone()]])
    .append_query_results([vec![project()]])
    .append_query_results([Vec::<git_host_connection_repository_grant::Model>::new()])
    .into_connection();

    let res = make_test_server(db.clone())
        .post(BASE_URL)
        .add_header(
            "authorization",
            format!("Bearer {}", make_token(session_id)),
        )
        .json(&open_pull_request_action_request_body())
        .await;

    res.assert_status(axum::http::StatusCode::FORBIDDEN);
    let message = res.json::<Value>()["message"].as_str().unwrap().to_owned();
    assert!(
        message.contains("has no grant for this repository"),
        "{message}"
    );
    assert!(!format!("{:?}", db.into_transaction_log()).contains(r#"INSERT INTO \"task_action\""#));
}

#[tokio::test]
async fn open_pr_action_with_instance_connection_repository_grant_succeeds() {
    let session_id = SessionId::now_v7();
    let connection = build_instance_gitea_connection_for_task_repository_host();
    let stored = task_action::Model {
        name: "update-inputs".into(),
        action_type: ActionType::OpenPr,
        config: json!({ "type": "open_pr" }),
        events: json!([]),
        ..send_mail_action_row()
    };
    let db = with_given_task_edit(
        with_auth(mock_db(), session_id),
        task_with_git_host_connection(connection.id),
    )
    .append_query_results([vec![connection.clone()]])
    .append_query_results([vec![project()]])
    .append_query_results([vec![build_task_repository_grant_for_git_host_connection(
        connection.id,
    )]])
    .append_query_results([Vec::<task_action::Model>::new()])
    .append_query_results([Vec::<task_action::Model>::new()])
    .append_query_results([vec![stored]]);

    let res = make_test_server(db.into_connection())
        .post(BASE_URL)
        .add_header(
            "authorization",
            format!("Bearer {}", make_token(session_id)),
        )
        .json(&open_pull_request_action_request_body())
        .await;

    res.assert_status_ok();
    assert_eq!(
        res.json::<Value>()["message"]["action"]["action_type"],
        "open_pr"
    );
}

#[tokio::test]
async fn a_second_active_action_for_flake_lock_updates_is_refused() {
    let session_id = SessionId::now_v7();
    let connection = build_instance_gitea_connection_for_task_repository_host();
    let first = task_action::Model {
        action_type: ActionType::OpenPr,
        config: json!({
            "type": "open_pr",
            "generator": "flake_lock",
            "granularity": "per_run",
            "verify_gate": "build",
            "branch_pattern": "gradient/other",
        }),
        events: json!([]),
        ..send_mail_action_row()
    };
    let db = with_given_task_edit(
        with_auth(mock_db(), session_id),
        task_with_git_host_connection(connection.id),
    )
    .append_query_results([vec![connection.clone()]])
    .append_query_results([vec![project()]])
    .append_query_results([vec![build_task_repository_grant_for_git_host_connection(
        connection.id,
    )]])
    .append_query_results([vec![first]]);

    let res = make_test_server(db.into_connection())
        .post(BASE_URL)
        .add_header(
            "authorization",
            format!("Bearer {}", make_token(session_id)),
        )
        .json(&open_pull_request_action_request_body())
        .await;

    assert_eq!(res.status_code(), 409);
    assert_eq!(
        res.json::<Value>()["message"],
        "the task already has an active open_pr action for flake.lock updates. Turn that action off first."
    );
}

#[tokio::test]
async fn update_open_pr_refused_without_repository_grant() {
    let session_id = SessionId::now_v7();
    let connection = build_instance_gitea_connection_for_task_repository_host();
    let existing = task_action::Model {
        action_type: ActionType::OpenPr,
        config: json!({ "type": "open_pr" }),
        events: json!([]),
        ..send_mail_action_row()
    };
    let db = with_given_task_edit(
        with_auth(mock_db(), session_id),
        task_with_git_host_connection(connection.id),
    )
    .append_query_results([vec![existing]])
    .append_query_results([vec![connection.clone()]])
    .append_query_results([vec![project()]])
    .append_query_results([Vec::<git_host_connection_repository_grant::Model>::new()])
    .into_connection();

    let res = make_test_server(db.clone())
        .patch(&format!("{BASE_URL}/{}", action_id()))
        .add_header(
            "authorization",
            format!("Bearer {}", make_token(session_id)),
        )
        .json(&json!({ "config": { "type": "open_pr", "update_existing": false } }))
        .await;

    res.assert_status(axum::http::StatusCode::FORBIDDEN);
    assert!(!format!("{:?}", db.into_transaction_log()).contains(r#"UPDATE \"task_action\""#));
}
