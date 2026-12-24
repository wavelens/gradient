/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::{AttemptFailureReason, AttemptOutcome};
use gradient_entity::ids::*;
use gradient_fixtures::ids::{project_id, task_id};
use gradient_fixtures::mock::mock_db;
use gradient_fixtures::rows::{admin_role, eval_at, project, project_member, public_project};
use gradient_test_support::log_storage::{InMemoryLogStorage, ReadErrorLogStorage};
use gradient_test_support::state::TestState;
use gradient_test_support::web::{make_token, with_auth};
use gradient_types::SessionId;
use gradient_types::consts::BASE_ROLE_ADMIN_ID;
use sea_orm::{DatabaseConnection, MockDatabase};
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

fn build_job_id() -> BuildJobId {
    BuildJobId::new(Uuid::from_u128(0xb1))
}
fn shared_build_id() -> DerivationBuildId {
    DerivationBuildId::new(Uuid::from_u128(0xa1))
}
fn evaluation_id() -> EvaluationId {
    EvaluationId::new(Uuid::from_u128(0xe1))
}
fn attempt_id() -> BuildAttemptId {
    BuildAttemptId::new(Uuid::from_u128(0xc1))
}
fn retry_attempt_id() -> BuildAttemptId {
    BuildAttemptId::new(Uuid::from_u128(0xc2))
}

const FAILED_NIX_LOG: &str = "\x1b[31;1merror:\x1b[0m builder failed\nFor full logs, run:\n  nix log /nix/store/abc-hello.drv\n";

fn mock_database_connection_with_build_access_check_rows(status: BuildStatus) -> MockDatabase {
    mock_database_connection_with_build_access_check_rows_and_project(status, public_project())
}

fn mock_database_connection_with_build_access_check_rows_and_project(
    status: BuildStatus,
    project: gradient_entity::project::Model,
) -> MockDatabase {
    with_build_access_check_rows(mock_db(), status, project)
}

fn with_build_access_check_rows(
    db: MockDatabase,
    status: BuildStatus,
    project: gradient_entity::project::Model,
) -> MockDatabase {
    db.append_query_results([vec![gradient_entity::build_job::Model {
        id: build_job_id(),
        evaluation: evaluation_id(),
        derivation_build: shared_build_id(),
        ..Default::default()
    }]])
    .append_query_results([vec![gradient_entity::derivation_build::Model {
        id: shared_build_id(),
        status,
        ..Default::default()
    }]])
    .append_query_results([vec![eval_at(evaluation_id(), 0)]])
    .append_query_results([vec![gradient_entity::task::Model {
        id: task_id(),
        project: project_id(),
        ..Default::default()
    }]])
    .append_query_results([vec![project]])
}

fn mock_database_connection_with_build_log_endpoint_rows(
    status: BuildStatus,
) -> DatabaseConnection {
    mock_database_connection_with_build_access_check_rows(status)
        .append_query_results([vec![gradient_entity::build_attempt::Model {
            id: attempt_id(),
            derivation_build: shared_build_id(),
            ..Default::default()
        }]])
        .append_query_results([const { Vec::<gradient_entity::build_log_chunk::Model>::new() }; 4])
        .into_connection()
}

fn failed_and_retried_attempts() -> Vec<gradient_entity::build_attempt::Model> {
    let at = |seconds: i64| {
        chrono::DateTime::from_timestamp(1_800_000_000 + seconds, 0)
            .expect("a valid timestamp")
            .naive_utc()
    };
    vec![
        gradient_entity::build_attempt::Model {
            id: attempt_id(),
            derivation_build: shared_build_id(),
            outcome: AttemptOutcome::Failed,
            reason: Some(AttemptFailureReason::BuilderNonzero),
            build_started_at: Some(at(0)),
            build_finished_at: Some(at(60)),
            created_at: at(0),
            ..Default::default()
        },
        gradient_entity::build_attempt::Model {
            id: retry_attempt_id(),
            derivation_build: shared_build_id(),
            dispatched_job: Some(DispatchedJobId::new(Uuid::from_u128(0xd2))),
            outcome: AttemptOutcome::Built,
            build_started_at: Some(at(120)),
            build_finished_at: Some(at(180)),
            created_at: at(120),
            ..Default::default()
        },
    ]
}

fn server_with_failed_and_retried_attempts(db: MockDatabase) -> axum_test::TestServer {
    let logs = InMemoryLogStorage::new();
    logs.seed(attempt_id(), "first try failed\n");
    logs.seed(retry_attempt_id(), "second try built\n");
    TestState::new()
        .web_db(
            db.append_query_results([failed_and_retried_attempts()])
                .append_query_results([vec![gradient_entity::dispatched_job::Model {
                    id: DispatchedJobId::new(Uuid::from_u128(0xd2)),
                    worker_id: "worker-2".into(),
                    ..Default::default()
                }]])
                .into_connection(),
        )
        .log_storage(Arc::new(logs))
        .server()
}

fn server_with_failed_build_log() -> axum_test::TestServer {
    let logs = InMemoryLogStorage::new();
    logs.seed(attempt_id(), FAILED_NIX_LOG);
    TestState::new()
        .web_db(mock_database_connection_with_build_log_endpoint_rows(
            BuildStatus::FailedPermanent,
        ))
        .log_storage(Arc::new(logs))
        .server()
}

#[tokio::test]
async fn a_build_log_read_failure_is_a_server_error_not_an_empty_log() {
    let path = format!("/api/v1/builds/{}/log", build_job_id());
    let readable = TestState::new()
        .web_db(mock_database_connection_with_build_log_endpoint_rows(
            BuildStatus::Completed,
        ))
        .server()
        .get(&path)
        .await;
    let unreadable = TestState::new()
        .web_db(mock_database_connection_with_build_log_endpoint_rows(
            BuildStatus::Completed,
        ))
        .log_storage(Arc::new(ReadErrorLogStorage))
        .server()
        .get(&path)
        .await;

    readable.assert_status_ok();
    assert_eq!(unreadable.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn anonymous_build_log_stream_returns_200_and_log_text_for_public_project_and_404_for_private_project()
 {
    let path = format!("/api/v1/builds/{}/log", build_job_id());
    let logs = InMemoryLogStorage::new();
    logs.seed(attempt_id(), "built\n");
    let public = TestState::new()
        .web_db(
            mock_database_connection_with_build_access_check_rows(BuildStatus::Completed)
                .append_query_results([vec![gradient_entity::derivation_build::Model {
                    id: shared_build_id(),
                    status: BuildStatus::Completed,
                    ..Default::default()
                }]])
                .append_query_results([vec![gradient_entity::build_attempt::Model {
                    id: attempt_id(),
                    derivation_build: shared_build_id(),
                    ..Default::default()
                }]])
                .append_query_results(
                    [const { Vec::<gradient_entity::build_log_chunk::Model>::new() }; 5],
                )
                .into_connection(),
        )
        .log_storage(Arc::new(logs))
        .server()
        .post(&path)
        .await;
    let private = TestState::new()
        .web_db(
            mock_database_connection_with_build_access_check_rows_and_project(
                BuildStatus::Completed,
                project(),
            )
            .into_connection(),
        )
        .server()
        .post(&path)
        .await;

    public.assert_status_ok();
    assert_eq!(public.text(), "\"\"\n\"built\\n\"\n");
    assert_eq!(private.status_code(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn text_plain_build_log_for_failed_build_has_no_colour_codes_and_no_nix_log_pointer() {
    let res = server_with_failed_build_log()
        .get(&format!("/api/v1/builds/{}/log", build_job_id()))
        .add_header("accept", "text/plain")
        .await;

    res.assert_status_ok();
    assert!(
        res.header("content-type")
            .to_str()
            .unwrap_or_default()
            .starts_with("text/plain")
    );
    assert_eq!(res.text(), "error: builder failed\n");
}

#[tokio::test]
async fn json_log_keeps_colour_codes_unless_plain_format_is_requested() {
    let path = format!("/api/v1/builds/{}/log", build_job_id());

    let ansi: Value = server_with_failed_build_log().get(&path).await.json();
    let plain: Value = server_with_failed_build_log()
        .get(&format!("{path}?format=plain"))
        .await
        .json();

    assert_eq!(ansi["message"], "\x1b[31;1merror:\x1b[0m builder failed\n");
    assert_eq!(plain["message"], "error: builder failed\n");
}

#[tokio::test]
async fn successful_build_log_is_returned_exactly_as_stored() {
    let logs = InMemoryLogStorage::new();
    logs.seed(attempt_id(), "built\n");
    let res = TestState::new()
        .web_db(mock_database_connection_with_build_log_endpoint_rows(
            BuildStatus::Completed,
        ))
        .log_storage(Arc::new(logs))
        .server()
        .get(&format!("/api/v1/builds/{}/log", build_job_id()))
        .add_header("accept", "text/plain")
        .await;

    res.assert_status_ok();
    assert_eq!(res.text(), "built\n");
}

#[tokio::test]
async fn get_build_attempts_lists_both_attempts_oldest_first_with_outcome() {
    let res = server_with_failed_and_retried_attempts(
        mock_database_connection_with_build_access_check_rows(BuildStatus::Completed),
    )
    .get(&format!("/api/v1/builds/{}/attempts", build_job_id()))
    .await;

    res.assert_status_ok();
    let attempts: Value = res.json();
    let summary: Vec<(u64, &str, Option<&str>, Option<&str>)> = attempts["message"]
        .as_array()
        .expect("a list of attempts")
        .iter()
        .map(|a| {
            (
                a["number"].as_u64().unwrap_or_default(),
                a["outcome"].as_str().unwrap_or_default(),
                a["reason"].as_str(),
                a["worker"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (1, "Failed", Some("BuilderNonzero"), None),
            (2, "Built", None, None),
        ]
    );
}

#[tokio::test]
async fn attempts_list_hides_worker_of_hidden_project() {
    let worker_shown_to_member = async |visible_projects: Vec<ProjectId>| {
        let session_id = SessionId::now_v7();
        let res = TestState::new()
            .web_db(
                with_build_access_check_rows(
                    with_auth(mock_db(), session_id),
                    BuildStatus::Completed,
                    public_project(),
                )
                .append_query_results([vec![project_member(BASE_ROLE_ADMIN_ID)]])
                .append_query_results([vec![admin_role()]])
                .append_query_results([failed_and_retried_attempts()])
                .append_query_results([vec![gradient_entity::dispatched_job::Model {
                    id: DispatchedJobId::new(Uuid::from_u128(0xd2)),
                    worker_id: "worker-2".into(),
                    project: project_id(),
                    ..Default::default()
                }]])
                .append_query_results([Vec::<gradient_entity::project::Model>::new()])
                .append_query_results([visible_projects
                    .into_iter()
                    .map(|id| gradient_entity::project::Model {
                        id,
                        ..public_project()
                    })
                    .collect::<Vec<_>>()])
                .into_connection(),
            )
            .config(|c| c.trust.isolate_projects = true)
            .server()
            .get(&format!("/api/v1/builds/{}/attempts", build_job_id()))
            .add_header(
                "authorization",
                format!("Bearer {}", make_token(session_id)),
            )
            .await;
        res.assert_status_ok();
        let attempts: Value = res.json();
        attempts["message"][1]["worker"].as_str().map(str::to_owned)
    };

    assert_eq!(
        worker_shown_to_member(vec![ProjectId::now_v7()]).await,
        None
    );
    assert_eq!(
        worker_shown_to_member(vec![project_id()]).await,
        Some("worker-2".into())
    );
}

#[tokio::test]
async fn get_build_log_returns_requested_attempt_log_and_latest_attempt_log_without_attempt_parameter()
 {
    let path = format!("/api/v1/builds/{}/log", build_job_id());
    let log_text = async |path: &str, attempts: Vec<gradient_entity::build_attempt::Model>| {
        let logs = InMemoryLogStorage::new();
        logs.seed(attempt_id(), "first try failed\n");
        logs.seed(retry_attempt_id(), "second try built\n");
        let res = TestState::new()
            .web_db(
                mock_database_connection_with_build_access_check_rows(BuildStatus::Completed)
                    .append_query_results([attempts])
                    .append_query_results(
                        [const { Vec::<gradient_entity::build_log_chunk::Model>::new() }; 6],
                    )
                    .into_connection(),
            )
            .log_storage(Arc::new(logs))
            .server()
            .get(path)
            .add_header("accept", "text/plain")
            .await;
        res.assert_status_ok();
        res.text()
    };

    let first = log_text(&format!("{path}?attempt=1"), failed_and_retried_attempts()).await;
    let latest = log_text(&path, vec![failed_and_retried_attempts().remove(1)]).await;

    assert_eq!(
        (first.as_str(), latest.as_str()),
        ("first try failed\n", "second try built\n")
    );
}

#[tokio::test]
async fn get_build_log_with_missing_attempt_returns_404() {
    let res = server_with_failed_and_retried_attempts(
        mock_database_connection_with_build_access_check_rows(BuildStatus::Completed),
    )
    .get(&format!("/api/v1/builds/{}/log?attempt=3", build_job_id()))
    .await;

    assert_eq!(res.status_code(), StatusCode::NOT_FOUND);
}
