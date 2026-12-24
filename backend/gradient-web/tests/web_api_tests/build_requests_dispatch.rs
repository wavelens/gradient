/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use chrono::Utc;
use gradient_entity::ids::*;
use gradient_fixtures::mock::model_to_row_with_was_inserted;
use gradient_fixtures::rows::{
    build_request_commit, build_request_task, project_member, queued_evaluation, upload_session,
    write_role,
};
use gradient_test_support::web::{make_test_server, signed_in};
use gradient_types::consts::BASE_ROLE_WRITE_ID;
use sea_orm::MockExecResult;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

fn dispatch_url(session: UploadSessionId) -> String {
    format!("/api/v1/build-requests/{}/dispatch", session)
}

#[tokio::test]
async fn rejects_already_dispatched_session() {
    let (db, auth) = signed_in();
    let upload = UploadSessionId::now_v7();

    let db = db
        .append_query_results([vec![upload_session(upload, vec![], true, false)]])
        .append_query_results([vec![project_member(BASE_ROLE_WRITE_ID)]])
        .append_query_results([vec![write_role()]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post(&dispatch_url(upload))
        .add_header("authorization", auth)
        .json(&json!({}))
        .await;

    res.assert_status(StatusCode::CONFLICT);
}

#[tokio::test]
async fn rejects_expired_session() {
    let (db, auth) = signed_in();
    let upload = UploadSessionId::now_v7();

    let db = db
        .append_query_results([vec![upload_session(upload, vec![], false, true)]])
        .append_query_results([vec![project_member(BASE_ROLE_WRITE_ID)]])
        .append_query_results([vec![write_role()]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post(&dispatch_url(upload))
        .add_header("authorization", auth)
        .json(&json!({}))
        .await;

    res.assert_status(StatusCode::GONE);
}

#[tokio::test]
async fn rejects_session_with_missing_blobs() {
    let (db, auth) = signed_in();
    let upload = UploadSessionId::now_v7();

    let missing = vec!["a".repeat(64)];

    let db = db
        .append_query_results([vec![upload_session(upload, missing, false, false)]])
        .append_query_results([vec![project_member(BASE_ROLE_WRITE_ID)]])
        .append_query_results([vec![write_role()]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post(&dispatch_url(upload))
        .add_header("authorization", auth)
        .json(&json!({}))
        .await;

    res.assert_status(StatusCode::CONFLICT);
}

#[tokio::test]
async fn rejects_session_not_found() {
    let (db, auth) = signed_in();
    let upload = UploadSessionId::now_v7();

    let db = db.append_query_results([Vec::<gradient_entity::upload_session::Model>::new()]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post(&dispatch_url(upload))
        .add_header("authorization", auth)
        .json(&json!({}))
        .await;

    res.assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn happy_path_creates_task_commit_and_evaluation() {
    let (db, auth) = signed_in();
    let upload = UploadSessionId::now_v7();

    let task_id = TaskId::now_v7();
    let task_model = build_request_task(task_id);
    let commit_model = build_request_commit();
    let eval_model = queued_evaluation(task_id, commit_model.id);

    let updated = gradient_entity::upload_session::Model {
        dispatched_at: Some(Utc::now().naive_utc()),
        ..upload_session(upload, vec![], false, false)
    };

    let db = db
        .append_query_results([vec![upload_session(upload, vec![], false, false)]])
        .append_query_results([vec![project_member(BASE_ROLE_WRITE_ID)]])
        .append_query_results([vec![write_role()]])
        .append_query_results([vec![gradient_fixtures::rows::project()]])
        .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
        .append_query_results([vec![model_to_row_with_was_inserted(
            task_model.clone(),
            true,
        )]])
        .append_query_results([vec![commit_model.clone()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .append_query_results([vec![eval_model.clone()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
        .append_query_results([vec![updated]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post(&dispatch_url(upload))
        .add_header("authorization", auth)
        .json(&json!({}))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["error"], false);
    assert_eq!(
        body["message"]["task"].as_str().unwrap(),
        task_id.to_string()
    );
    assert_eq!(
        body["message"]["commit"].as_str().unwrap(),
        commit_model.id.to_string()
    );
    assert_eq!(
        body["message"]["evaluation"].as_str().unwrap(),
        eval_model.id.to_string()
    );
    assert!(
        body["message"].as_object().unwrap().contains_key("cache"),
        "DispatchResponse must carry a `cache` field"
    );
    assert!(body["message"]["cache"].is_null());
}

#[tokio::test]
async fn rejects_local_input_override() {
    let (db, auth) = signed_in();
    let upload = UploadSessionId::now_v7();

    let db = db
        .append_query_results([vec![upload_session(upload, vec![], false, false)]])
        .append_query_results([vec![project_member(BASE_ROLE_WRITE_ID)]])
        .append_query_results([vec![write_role()]])
        .append_query_results([vec![gradient_fixtures::rows::project()]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post(&dispatch_url(upload))
        .add_header("authorization", auth)
        .json(&json!({
            "input_overrides": [{ "input_name": "nixpkgs", "url": "/home/u/np" }]
        }))
        .await;

    res.assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn happy_path_reuses_existing_build_request_task() {
    let (db, auth) = signed_in();
    let upload = UploadSessionId::now_v7();

    let task_id = TaskId::now_v7();
    let task_model = build_request_task(task_id);
    let commit_model = build_request_commit();
    let eval_model = queued_evaluation(task_id, commit_model.id);

    let updated = gradient_entity::upload_session::Model {
        dispatched_at: Some(Utc::now().naive_utc()),
        ..upload_session(upload, vec![], false, false)
    };

    let db = db
        .append_query_results([vec![upload_session(upload, vec![], false, false)]])
        .append_query_results([vec![project_member(BASE_ROLE_WRITE_ID)]])
        .append_query_results([vec![write_role()]])
        .append_query_results([vec![gradient_fixtures::rows::project()]])
        .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
        .append_query_results([vec![model_to_row_with_was_inserted(
            task_model.clone(),
            false,
        )]])
        .append_query_results([vec![commit_model.clone()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .append_query_results([vec![eval_model.clone()]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
        .append_query_results([vec![updated]])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);

    let server = make_test_server(db.into_connection());
    let res = server
        .post(&dispatch_url(upload))
        .add_header("authorization", auth)
        .json(&json!({}))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(
        body["message"]["task"].as_str().unwrap(),
        task_id.to_string()
    );
}

pub(crate) const JOB_TOKEN: &str =
    "Bearer GRJ_0123456789012345678901234567890123456789012345678901234567890123";

pub(crate) fn job_id() -> ExecJobId {
    ExecJobId::new(uuid::Uuid::from_u128(0x7a))
}

fn job_token_auth() -> sea_orm::MockDatabase {
    use gradient_fixtures::ids::{project_id, task_id};
    use sea_orm::Value as Column;

    let resolved = std::collections::BTreeMap::from([
        ("job", Column::from(job_id().into_inner())),
        ("attempt", Column::from(uuid::Uuid::from_u128(0xa1))),
        ("project", Column::from(project_id().into_inner())),
        ("task", Column::from(task_id().into_inner())),
        ("project_name", Column::from("test-project")),
        ("task_name", Column::from("test-task")),
        (
            "allows_project_credentials_and_privileged_actions",
            Column::from(allows_project_credentials_and_privileged_actions),
        ),
        ("is_from_fork_pull_request", Column::from(false)),
        ("abort_requested", Column::from(false)),
    ]);
    gradient_fixtures::mock::mock_db().append_query_results([vec![resolved]])
}

fn starter() -> UserId {
    UserId::new(uuid::Uuid::from_u128(0x5a))
}

async fn dispatched_parent(
    db: sea_orm::MockDatabase,
    auth: &str,
    from_job: bool,
    body: Value,
) -> HashMap<String, sea_orm::Value> {
    let upload = UploadSessionId::now_v7();
    let task_id = TaskId::now_v7();
    let commit_model = build_request_commit();
    let updated = gradient_entity::upload_session::Model {
        dispatched_at: Some(Utc::now().naive_utc()),
        ..upload_session(upload, vec![], false, false)
    };
    let executed = || MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    };
    let db = db.append_query_results([vec![upload_session(upload, vec![], false, false)]]);
    let db = match parent_exec_job_allows_project_credentials_and_privileged_actions {
        Some(_) => db,
        None => db
            .append_query_results([vec![project_member(BASE_ROLE_WRITE_ID)]])
            .append_query_results([vec![write_role()]]),
    };
    let db = db
        .append_query_results([vec![gradient_fixtures::rows::project()]])
        .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
        .append_query_results([vec![model_to_row_with_was_inserted(
            build_request_task(task_id),
            true,
        )]]);
    let db = match parent_exec_job_allows_project_credentials_and_privileged_actions {
        Some(allowed) => {
            let parent_evaluation = gradient_entity::evaluation::Model {
                allows_project_credentials_and_privileged_actions: allowed,
                is_from_fork_pull_request: true,
                started_by: Some(starter()),
                ..queued_evaluation(task_id, commit_model.id)
            };
            db.append_query_results([vec![commit_model.clone()]])
                .append_query_results([vec![gradient_entity::exec_job::Model {
                    id: job_id(),
                    evaluation: parent_evaluation.id,
                    ..Default::default()
                }]])
                .append_query_results([vec![parent_evaluation]])
                .append_query_results([vec![count_row("levels", 1)]])
                .append_query_results([vec![count_row("num_items", 0)]])
        }
        None => db.append_query_results([vec![commit_model.clone()]]),
    };
    let db = db
        .append_exec_results([executed()])
        .append_query_results([vec![queued_evaluation(task_id, commit_model.id)]])
        .append_exec_results([executed()])
        .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
        .append_query_results([vec![updated]])
        .append_exec_results([executed()])
        .into_connection();

    let res = make_test_server(db.clone())
        .post(&dispatch_url(upload))
        .add_header("authorization", auth)
        .json(&body)
        .await;
    res.assert_status_ok();

    let log = gradient_fixtures::mock::raw_statements(db.into_transaction_log());
    let insert = log
        .iter()
        .find(|s| s.sql.starts_with(r#"INSERT INTO "evaluation""#))
        .expect("the evaluation is inserted");
    let columns = insert.sql[insert.sql.find('(').expect("column list") + 1
        ..insert.sql.find(')').expect("column list end")]
        .split(", ")
        .map(|column| column.trim_matches('"').to_owned());
    columns
        .zip(
            insert
                .values
                .as_ref()
                .expect("bound values")
                .0
                .iter()
                .cloned(),
        )
        .collect()
}

#[tokio::test]
async fn a_build_request_from_a_job_names_its_parent_job() {
    let from_job = dispatched_parent(job_token_auth(true), JOB_TOKEN, true, json!({})).await;
    assert_eq!(
        from_job["parent_exec_job"],
        sea_orm::Value::Uuid(Some(job_id().into_inner()))
    );
    assert_eq!(
        from_job["started_by"],
        sea_orm::Value::Uuid(Some(starter().into_inner()))
    );
    assert_eq!(
        from_job["allows_project_credentials_and_privileged_actions"],
        sea_orm::Value::Bool(Some(true))
    );

    assert_eq!(
        from_job["is_from_fork_pull_request"],
        sea_orm::Value::Bool(Some(true))
    );

    let (db, auth) = signed_in();
    let from_user = dispatched_parent(db, &auth, false, json!({})).await;
    assert_eq!(from_user["parent_exec_job"], sea_orm::Value::Uuid(None));
    assert_eq!(
        from_user["is_from_fork_pull_request"],
        sea_orm::Value::Bool(Some(false))
    );
    assert_eq!(
        from_user["started_by"],
        sea_orm::Value::Uuid(Some(gradient_fixtures::ids::user_id().into_inner()))
    );
    assert_eq!(
        from_user["allows_project_credentials_and_privileged_actions"],
        sea_orm::Value::Bool(Some(true))
    );
}

#[tokio::test]
async fn exec_job_build_request_without_project_credentials_creates_evaluation_without_project_credentials()
 {
    let inserted = dispatched_parent(job_token_auth(false), JOB_TOKEN, true, json!({})).await;
    assert_eq!(
        inserted["allows_project_credentials_and_privileged_actions"],
        sea_orm::Value::Bool(Some(false))
    );
}

fn count_row(column: &'static str, count: i64) -> BTreeMap<&'static str, sea_orm::Value> {
    BTreeMap::from([(column, count.into())])
}

#[tokio::test]
async fn build_requests_of_a_job_stop_at_the_depth_limit_and_the_count_limit() {
    let cases = [
        (true, 3, 9, StatusCode::OK),
        (true, 3, 10, StatusCode::CONFLICT),
        (true, 4, 0, StatusCode::CONFLICT),
        (false, 1, 0, StatusCode::OK),
        (false, 2, 0, StatusCode::CONFLICT),
    ];
    for (allowed, levels, unfinished, expected) in cases {
        let (upload, task_id) = (UploadSessionId::now_v7(), TaskId::now_v7());
        let commit = build_request_commit();
        let evaluation = queued_evaluation(task_id, commit.id);
        let parent_job = gradient_entity::exec_job::Model {
            id: job_id(),
            ..Default::default()
        };
        let dispatched = gradient_entity::upload_session::Model {
            dispatched_at: Some(Utc::now().naive_utc()),
            ..upload_session(upload, vec![], false, false)
        };
        let executed = || MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let task = model_to_row_with_was_inserted(build_request_task(task_id), true);
        let mut db = job_token_auth(allowed)
            .append_query_results([vec![upload_session(upload, vec![], false, false)]])
            .append_query_results([vec![gradient_fixtures::rows::project()]])
            .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
            .append_query_results([vec![task]])
            .append_query_results([vec![commit]])
            .append_query_results([vec![parent_job]])
            .append_query_results([vec![count_row("levels", levels)]]);
        if expected == StatusCode::OK || unfinished > 0 {
            db = db.append_query_results([vec![count_row("num_items", unfinished)]]);
        }
        let db = db
            .append_exec_results([executed()])
            .append_query_results([vec![evaluation]])
            .append_exec_results([executed()])
            .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
            .append_query_results([vec![dispatched]])
            .append_exec_results([executed()])
            .into_connection();

        let res = make_test_server(db)
            .post(&dispatch_url(upload))
            .add_header("authorization", JOB_TOKEN)
            .json(&json!({}))
            .await;

        assert_eq!(
            res.status_code(),
            expected,
            "allowed = {allowed}, levels = {levels}, unfinished = {unfinished}: {}",
            res.text()
        );
    }
}

#[tokio::test]
async fn a_build_request_stores_the_remote_commit_its_files_build_on() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let (db, auth) = signed_in();
    let inserted = dispatched_parent(
        db,
        &auth,
        false,
        json!({ "source": { "repository": "https://example.com/o/r.git", "commit": commit } }),
    )
    .await;
    assert_eq!(
        inserted["base_repository"],
        sea_orm::Value::String(Some("git+https://example.com/o/r.git".into()))
    );
    assert_eq!(
        inserted["base_commit_hash"],
        sea_orm::Value::Bytes(Some(hex::decode(commit).unwrap()))
    );

    let (db, auth) = signed_in();
    let without_source = dispatched_parent(db, &auth, false, json!({})).await;
    assert_eq!(
        without_source["base_repository"],
        sea_orm::Value::String(None)
    );
}

#[tokio::test]
async fn rejects_a_source_commit_that_is_no_full_hash() {
    for source in [
        json!({ "repository": "https://example.com/o/r.git", "commit": "abc123" }),
        json!({ "repository": "/home/u/repo", "commit": "0123456789abcdef0123456789abcdef01234567" }),
    ] {
        let (db, auth) = signed_in();
        let upload = UploadSessionId::now_v7();
        let db = db
            .append_query_results([vec![upload_session(upload, vec![], false, false)]])
            .append_query_results([vec![project_member(BASE_ROLE_WRITE_ID)]])
            .append_query_results([vec![write_role()]])
            .append_query_results([vec![gradient_fixtures::rows::project()]]);

        let res = make_test_server(db.into_connection())
            .post(&dispatch_url(upload))
            .add_header("authorization", auth)
            .json(&json!({ "source": source }))
            .await;

        res.assert_status(StatusCode::BAD_REQUEST);
    }
}
