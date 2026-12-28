/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::rows::insert;
use gradient_entity::dispatched_job::{self, DispatchedJobKind};
use gradient_entity::session;
use gradient_fixtures::mock::mock_db;
use gradient_fixtures::rows::{live_session, project_member, superuser, user, view_role};
use gradient_fixtures::shape::shape;
use gradient_fixtures::test_date;
use gradient_test_support::web::{make_test_server, make_token};
use gradient_types::consts::BASE_ROLE_VIEW_ID;
use gradient_types::ids::{DispatchedJobId, EvaluationId};
use gradient_types::{EProject, EProjectUser, ERole, SessionId};
use sea_orm::MockDatabase;
use serde_json::{Value, json};

fn with_user(
    db: MockDatabase,
    session_id: SessionId,
    caller: gradient_entity::user::Model,
) -> MockDatabase {
    let session = live_session(session_id);
    db.append_query_results([vec![session.clone()]])
        .append_query_results([vec![session]])
        .append_query_results([vec![caller]])
}

#[tokio::test]
async fn assign_decisions_rejects_non_superuser() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);
    let db = with_user(mock_db(), session_id, user());

    let server = make_test_server(db.into_connection());
    let res = server
        .get("/api/v1/board/jobs/decisions")
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status_forbidden();
}

#[tokio::test]
async fn assign_decisions_superuser_returns_empty_ring() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);
    let db = with_user(mock_db(), session_id, superuser());

    let server = make_test_server(db.into_connection());
    let res = server
        .get("/api/v1/board/jobs/decisions")
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(body["error"], false);
    assert_eq!(body["message"].as_array().map(Vec::len), Some(0));
}

#[tokio::test]
async fn pending_jobs_of_an_idle_scheduler_are_empty() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);
    let db = with_user(mock_db(), session_id, superuser())
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()]);

    let server = make_test_server(db.into_connection());
    let res = server
        .get("/api/v1/board/jobs/pending")
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(
        body["message"],
        serde_json::json!({ "jobs": [], "other_pending": 0 })
    );
}

#[tokio::test]
async fn job_counts_hold_waiting_evaluations_and_running_jobs() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);
    let db = with_user(mock_db(), session_id, superuser())
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        .append_query_results([[std::collections::BTreeMap::from([(
            "num_items",
            sea_orm::Value::from(3_i64),
        )])]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .get("/api/v1/board/jobs/counts")
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(
        body["message"],
        serde_json::json!({ "pending": 0, "other_pending": 0, "running": 3, "other_running": 0 })
    );
}

#[tokio::test]
async fn scoring_summary_rejects_non_superuser() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);
    let db = with_user(mock_db(), session_id, user());

    let server = make_test_server(db.into_connection());
    let res = server
        .get("/api/v1/board/scoring/summary")
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status_forbidden();
}

#[tokio::test]
async fn a_pending_page_after_assignment_names_the_latest_assignment() {
    let session_id = SessionId::now_v7();
    let token = make_token(session_id);
    let (job, project) = (uuid::Uuid::now_v7(), gradient_fixtures::ids::project_id());
    let task = gradient_entity::task::Model {
        id: gradient_fixtures::ids::task_id(),
        project,
        name: "nightly".into(),
        ..Default::default()
    };
    let evaluation = gradient_entity::evaluation::Model {
        id: gradient_types::EvaluationId::now_v7(),
        task: Some(task.id),
        ..Default::default()
    };
    let db = with_user(mock_db(), session_id, superuser())
        .append_query_results([Vec::<gradient_entity::evaluation::Model>::new()])
        // Mock databases decode tuple columns by position. Row maps sort keys, so prefixes keep the selection order.
        .append_query_results([vec![std::collections::BTreeMap::from([
            ("a_id", sea_orm::Value::from(job)),
            ("b_evaluation_id", evaluation.id.into_inner().into()),
            ("c_project", project.into_inner().into()),
        ])]])
        .append_query_results([vec![evaluation.clone()]])
        .append_query_results([vec![task]])
        .append_query_results([vec![gradient_entity::project::Model {
            id: project,
            name: "acme".into(),
            ..Default::default()
        }]]);

    let server = make_test_server(db.into_connection());
    let res = server
        .get(&format!(
            "/api/v1/board/jobs/pending/{}",
            uuid::Uuid::now_v7()
        ))
        .add_header("authorization", format!("Bearer {}", token))
        .await;

    res.assert_status_ok();
    let body: Value = res.json();
    assert_eq!(
        body["message"],
        serde_json::json!({
            "pending_job": null,
            "dispatched_job_id": job,
            "evaluation_id": evaluation.id,
            "project_name": "acme",
        })
    );
}

#[tokio::test]
async fn job_details_reasoning_visible_only_to_superusers() {
    let evaluation_id = EvaluationId::now_v7();
    let db = shape().evaluation(evaluation_id).into_database().await;
    let connection = db.connection();
    let job_id = DispatchedJobId::now_v7();
    let candidates = json!([{
        "rule": "CoreSaturationRule",
        "last_worker_id": "worker of another project",
        "refusing_worker_count": 1,
        "first_refused_at": test_date(),
        "last_refused_at": test_date(),
    }]);
    let job = dispatched_job::Model {
        id: job_id,
        kind: DispatchedJobKind::Eval,
        evaluation_id,
        project: db.rows::<EProject>().await[0].id,
        worker_id: "worker".into(),
        job_id: Some(format!("eval:{evaluation_id}")),
        queued_at: test_date(),
        dispatched_at: test_date(),
        created_at: test_date(),
        score_breakdown: json!({}),
        worker_context: json!({}),
        job_context: json!({}),
        candidates: Some(candidates.clone()),
        ..Default::default()
    };
    let member = gradient_types::MProjectUser {
        project: job.project,
        ..project_member(BASE_ROLE_VIEW_ID)
    };
    let session_id = SessionId::now_v7();
    let written = async {
        insert::<dispatched_job::Entity, _>(&connection, job).await?;
        insert::<ERole, _>(&connection, view_role()).await?;
        insert::<EProjectUser, _>(&connection, member).await?;
        insert::<session::Entity, _>(&connection, live_session(session_id)).await
    };
    written.await.expect("the rows are written");
    let server = make_test_server(connection);

    for is_superuser in [false, true] {
        db.execute(&format!("UPDATE \"user\" SET superuser = {is_superuser}"))
            .await;
        let res = server
            .get(&format!("/api/v1/board/jobs/{job_id}"))
            .add_header(
                "authorization",
                format!("Bearer {}", make_token(session_id)),
            )
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        let job = &body["message"];
        assert_eq!(job["id"], json!(job_id));
        let reasoning = &job["assigned_scheduler_reasoning"];
        assert_eq!(reasoning.is_null(), !is_superuser, "{reasoning}");
        assert_eq!(
            job.to_string().contains("worker of another project"),
            is_superuser
        );
        if is_superuser {
            assert_eq!(reasoning["candidates"], candidates);
        }
    }
    drop(server);
    db.finish().await;
}
