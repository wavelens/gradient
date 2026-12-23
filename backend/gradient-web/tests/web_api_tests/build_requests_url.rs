/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::{ids::*, task};
use gradient_fixtures::ids::{project_id, task_id, user_id};
use gradient_fixtures::mock::{mock_db, model_to_row_with_was_inserted};
use gradient_fixtures::rows::{live_session, project, project_member, user, write_role};
use gradient_fixtures::test_date;
use gradient_test_support::web::{make_test_server, make_token};
use gradient_types::consts::BASE_ROLE_WRITE_ID;
use gradient_types::{ConcurrencyPolicy, SessionId};
use sea_orm::{MockDatabase, MockExecResult};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const URL: &str = "/api/v1/build-requests/url";
const REV: &str = "9c1a2b3c4d5e6f708192a3b4c5d6e7f809a1b2c3";
const REPO: &str = "https://example.com/org/repo.git";

fn reserved_task() -> task::Model {
    task::Model {
        id: task_id(),
        project: project_id(),
        name: "build-request".into(),
        active: true,
        display_name: "Build Requests".into(),
        repository: "build-request".into(),
        wildcard: "*".into(),
        last_check_at: test_date(),
        created_by: Some(user_id()),
        created_at: test_date(),
        managed: true,
        keep_evaluations: 10,
        concurrency: ConcurrencyPolicy::All,
        ..Default::default()
    }
}

fn base_db(session_id: SessionId) -> MockDatabase {
    db_with_credential_hosts(session_id, &[])
}

fn db_with_credential_hosts(session_id: SessionId, hosts: &[&str]) -> MockDatabase {
    let hosts: Vec<String> = hosts.iter().map(|host| host.to_string()).collect();
    let session = live_session(session_id);
    mock_db()
        .append_query_results([vec![session.clone()]])
        .append_query_results([vec![session]])
        .append_query_results([vec![user()]])
        .append_query_results([vec![project()]])
        .append_query_results([vec![project_member(BASE_ROLE_WRITE_ID)]])
        .append_query_results([vec![write_role()]])
        .append_query_results([vec![BTreeMap::from([(
            "git_credential_hosts",
            sea_orm::Value::from(hosts),
        )])]])
        .append_query_results([Vec::<task::Model>::new()])
}

async fn post(db: MockDatabase, session_id: SessionId, body: Value) -> axum_test::TestResponse {
    make_test_server(db.into_connection())
        .post(URL)
        .add_header(
            "Authorization",
            format!("Bearer {}", make_token(session_id)),
        )
        .json(&body)
        .await
}

fn mock_database_for_successful_build_request_with_commit_and_evaluation_ids(
    session_id: SessionId,
    commit: CommitId,
    evaluation: EvaluationId,
) -> MockDatabase {
    base_db(session_id)
        .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
        .append_query_results([vec![model_to_row_with_was_inserted(reserved_task(), true)]])
        .append_query_results([vec![gradient_entity::commit::Model {
            id: commit,
            message: format!("Build request {REPO}@{REV}"),
            hash: vec![0x9c; 20],
            author: Some(user_id()),
            author_name: user().name,
            ..Default::default()
        }]])
        .append_query_results([vec![gradient_entity::evaluation::Model {
            id: evaluation,
            task: Some(task_id()),
            repository: REPO.into(),
            commit,
            wildcard: "packages.x86_64-linux.hello".into(),
            concurrent: true,
            created_at: test_date(),
            updated_at: test_date(),
            ..Default::default()
        }]])
        .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
}

#[tokio::test]
async fn queues_an_evaluation_against_the_remote_url() {
    let session_id = SessionId::now_v7();
    let commit = CommitId::now_v7();
    let evaluation = EvaluationId::now_v7();

    let res = post(
        mock_database_for_successful_build_request_with_commit_and_evaluation_ids(
            session_id, commit, evaluation,
        ),
        session_id,
        json!({
            "project": "test-project",
            "url": REPO,
            "rev": REV,
            "target": "packages.x86_64-linux.hello",
        }),
    )
    .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["error"], false);
    assert_eq!(body["message"]["evaluation"], evaluation.to_string());
    assert_eq!(body["message"]["task"], task_id().to_string());
    assert_eq!(body["message"]["commit"], commit.to_string());
}

#[tokio::test]
async fn rejects_ref_and_rev_together() {
    let session_id = SessionId::now_v7();
    let res = post(
        base_db(session_id),
        session_id,
        json!({"project": "test-project", "url": REPO, "rev": REV, "ref": "main"}),
    )
    .await;

    res.assert_status_bad_request();
    let body: Value = res.json();
    assert!(
        body["message"].as_str().unwrap().contains("at most one"),
        "unexpected message: {}",
        body["message"]
    );
}

#[tokio::test]
async fn rejects_a_rev_that_is_not_a_full_hash() {
    let session_id = SessionId::now_v7();
    let res = post(
        base_db(session_id),
        session_id,
        json!({"project": "test-project", "url": REPO, "rev": "9c1a2b3"}),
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
async fn ssh_url_needs_a_host_in_the_project_setting() {
    for (hosts, expected) in [
        (&[][..], "git_credential_hosts"),
        (&["other.example"][..], "git_credential_hosts"),
        (&["git.example"][..], "40-character"),
    ] {
        let session_id = SessionId::now_v7();
        let res = post(
            db_with_credential_hosts(session_id, hosts),
            session_id,
            json!({"project": "test-project", "url": "git@git.example:org/repo.git", "rev": "9c1a2b3"}),
        )
        .await;

        res.assert_status_bad_request();
        let body: Value = res.json();
        assert!(
            body["message"].as_str().unwrap().contains(expected),
            "{hosts:?}: unexpected message: {}",
            body["message"]
        );
    }
}

#[tokio::test]
async fn rejects_an_empty_url() {
    let session_id = SessionId::now_v7();
    let res = post(
        base_db(session_id),
        session_id,
        json!({"project": "test-project", "url": "   ", "rev": REV}),
    )
    .await;

    res.assert_status_bad_request();
}

#[tokio::test]
async fn rejects_a_local_file_url() {
    let session_id = SessionId::now_v7();
    let res = post(
        base_db(session_id),
        session_id,
        json!({"project": "test-project", "url": "file:///etc", "rev": REV}),
    )
    .await;

    res.assert_status_bad_request();
    let body: Value = res.json();
    assert!(
        body["message"].as_str().unwrap().contains("repository URL"),
        "unexpected message: {}",
        body["message"]
    );
}

#[tokio::test]
async fn build_request_with_local_repository_url_and_branch_but_no_commit_is_refused_before_any_git_command_runs()
 {
    for url in ["git+file:/tmp/x", "path:/etc"] {
        let session_id = SessionId::now_v7();
        let res = post(
            base_db(session_id),
            session_id,
            json!({"project": "test-project", "url": url, "ref": "main"}),
        )
        .await;

        res.assert_status_bad_request();
        let body: Value = res.json();
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .starts_with("Invalid repository URL"),
            "{url}: unexpected message: {}",
            body["message"]
        );
    }
}

#[tokio::test]
async fn build_request_with_local_repository_url_and_commit_is_refused_and_stores_no_evaluation() {
    for url in ["path:/etc", "file:///x"] {
        let session_id = SessionId::now_v7();
        let res = post(
            mock_database_for_successful_build_request_with_commit_and_evaluation_ids(
                session_id,
                CommitId::now_v7(),
                EvaluationId::now_v7(),
            ),
            session_id,
            json!({"project": "test-project", "url": url, "rev": REV}),
        )
        .await;

        res.assert_status_bad_request();
        let body: Value = res.json();
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .starts_with("Invalid repository URL"),
            "{url}: unexpected message: {}",
            body["message"]
        );
    }
}

#[tokio::test]
async fn rejects_a_local_input_override() {
    let session_id = SessionId::now_v7();
    let res = post(
        base_db(session_id),
        session_id,
        json!({
            "project": "test-project",
            "url": REPO,
            "rev": REV,
            "input_overrides": [{"input_name": "nixpkgs", "url": "/home/me/nixpkgs"}],
        }),
    )
    .await;

    res.assert_status_bad_request();
}
