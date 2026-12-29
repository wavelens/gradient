/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use gradient_entity::{commit, project, task, task_trigger};
use gradient_fixtures::ids::{project_id, task_id, user_id};
use gradient_fixtures::mock::mock_db;
use gradient_fixtures::rows::{admin_role, live_session, project_member, task, user};
use gradient_fixtures::test_date;
use gradient_test_support::web::{make_test_server, make_token};
use gradient_types::SessionId;
use gradient_types::consts::BASE_ROLE_ADMIN_ID;
use sea_orm::{MockDatabase, MockExecResult};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn authorized_db(session_id: SessionId) -> MockDatabase {
    authorized_db_with_task(session_id, task())
}

fn authorized_db_with_task(session_id: SessionId, task: task::Model) -> MockDatabase {
    let session = live_session(session_id);
    mock_db()
        .append_query_results([vec![session.clone()]])
        .append_query_results([vec![session]])
        .append_query_results([vec![user()]])
        .append_query_results([vec![project::Model {
            id: project_id(),
            name: "test-project".into(),
            display_name: "Test Project".into(),
            public_key: "ssh-ed25519 AAAA test".into(),
            private_key: "encrypted".into(),
            created_by: Some(user_id()),
            created_at: test_date(),
            ..Default::default()
        }]])
        .append_query_results([vec![task]])
        .append_query_results([vec![project_member(BASE_ROLE_ADMIN_ID)]])
        .append_query_results([vec![admin_role()]])
}

async fn evaluate(db: MockDatabase, session_id: SessionId, body: Value) -> axum_test::TestResponse {
    make_test_server(db.into_connection())
        .post("/api/v1/tasks/test-project/test-task/evaluate")
        .add_header(
            "Authorization",
            format!("Bearer {}", make_token(session_id)),
        )
        .json(&body)
        .await
}

#[tokio::test]
async fn rejects_a_commit_that_is_not_a_full_hash() {
    let session_id = SessionId::now_v7();
    let res = evaluate(
        authorized_db(session_id),
        session_id,
        json!({ "commit": "9c1a2b3" }),
    )
    .await;

    res.assert_status_bad_request();
    let body: Value = res.json();
    assert!(
        body["message"].as_str().unwrap().contains("40-character"),
        "unexpected message: {}",
        body["message"]
    );
}

#[tokio::test]
async fn answers_400_without_raw_git_error_when_commit_cannot_be_fetched() {
    let session_id = SessionId::now_v7();
    let missing_repository = "/nonexistent/gradient-missing-repository";
    let task = task::Model {
        repository: missing_repository.into(),
        ..task()
    };
    let res = evaluate(
        authorized_db_with_task(session_id, task)
            .append_query_results([Vec::<commit::Model>::new()])
            .append_query_results([vec![BTreeMap::from([(
                "num_items",
                sea_orm::Value::BigInt(Some(0)),
            )])]]),
        session_id,
        json!({ "commit": "a".repeat(40) }),
    )
    .await;

    res.assert_status_bad_request();
    let body: Value = res.json();
    assert_eq!(body["code"], "repository_unreachable");
    assert_eq!(
        body["message"],
        "The repository has no such commit. Check the commit hash and confirm that Gradient can read the repository."
    );
    assert!(!res.text().contains(missing_repository));
}

async fn authorized_db_with_task_and_default_trigger_then_post_evaluate_empty_body(
    repository: &str,
) -> axum_test::TestResponse {
    let session_id = SessionId::now_v7();
    let task = task::Model {
        repository: repository.into(),
        ..task()
    };
    let default_trigger = task_trigger::Model {
        task: task_id(),
        is_default: true,
        active: true,
        created_at: test_date(),
        updated_at: test_date(),
        ..Default::default()
    };
    evaluate(
        authorized_db_with_task(session_id, task)
            .append_query_results([vec![default_trigger]])
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }]),
        session_id,
        json!({}),
    )
    .await
}

#[tokio::test]
async fn answers_400_without_raw_git_error_when_head_commit_cannot_be_fetched() {
    let git_repository_url_on_loopback_port_1 = "git://127.0.0.1:1/gradient-missing-repository";
    let res = authorized_db_with_task_and_default_trigger_then_post_evaluate_empty_body(
        git_repository_url_on_loopback_port_1,
    )
    .await;

    res.assert_status_bad_request();
    let body: Value = res.json();
    assert_eq!(body["code"], "repository_unreachable");
    assert_eq!(
        body["message"],
        "Gradient can't read the latest commit of the repository. Gradient can't list branches of the Git repository at this URL. Check the URL and port. Make sure Gradient can reach the server. Check the repository URL and branch. Verify the access key of the project (deploy key). Then retry."
    );
    assert!(!res.text().contains(git_repository_url_on_loopback_port_1));
}

#[tokio::test]
async fn answers_400_with_repository_unreachable_and_no_path_when_repository_url_is_local_path() {
    let missing_repository = "/nonexistent/gradient-missing-repository";
    let res = authorized_db_with_task_and_default_trigger_then_post_evaluate_empty_body(
        missing_repository,
    )
    .await;

    res.assert_status_bad_request();
    let body: Value = res.json();
    assert_eq!(body["code"], "repository_unreachable");
    assert_eq!(
        body["message"],
        "Gradient can't read the latest commit of the repository. Invalid repository URL; use ssh://git@host/path, git@host:path, https://host/path or git://host/path. Check the repository URL and branch. Verify the access key of the project (deploy key). Then retry."
    );
    assert!(!res.text().contains(missing_repository));
}

#[tokio::test]
async fn rejects_an_unparsable_attr() {
    let session_id = SessionId::now_v7();
    let res = evaluate(
        authorized_db(session_id),
        session_id,
        json!({ "attr": ".packages" }),
    )
    .await;

    res.assert_status_bad_request();
    let body: Value = res.json();
    assert!(
        body["message"].as_str().unwrap().contains("attr"),
        "unexpected message: {}",
        body["message"]
    );
}

#[tokio::test]
async fn accepts_json_null_body_as_empty_object() {
    let session_id = SessionId::now_v7();
    let without_default_trigger =
        || authorized_db(session_id).append_query_results([Vec::<task_trigger::Model>::new()]);

    let empty = evaluate(without_default_trigger(), session_id, json!({})).await;
    let null = evaluate(without_default_trigger(), session_id, Value::Null).await;

    assert_eq!(empty.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(null.status_code(), empty.status_code());
    assert_eq!(null.json::<Value>(), empty.json::<Value>());
}
