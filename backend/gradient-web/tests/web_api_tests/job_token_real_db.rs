/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum_test::TestServer;
use base64::Engine;
use gradient_db::exec_jobs::{attempts, tokens};
use gradient_db::rows::insert;
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_test_support::state::TestState;
use gradient_types::*;
use gradient_web::authorization::hash_api_key;

const JOB_TOKEN: &str = "GRJ_0123456789012345678901234567890123456789012345678901234567890123";
const PROJECT_KEY_SECRET: &str = "0123456789012345678901234567890123456789012345678901234567890123";

async fn create_evaluation_with_exec_job() -> (TestDatabase, TestServer, EvaluationId) {
    let evaluation = EvaluationId::now_v7();
    let db = gradient_fixtures::shape::shape()
        .evaluation(evaluation)
        .evaluation_option(|evaluation| evaluation.started_by = Some(rows::user().id))
        .derivation(&format!("{}-program.drv", "a".repeat(32)))
        .entry_point("program")
        .into_database()
        .await;
    db.execute(
        "INSERT INTO exec_job (id, evaluation, entry_point, program_derivation, requirement, \
         spec, retries_left, status, created_at) \
         SELECT gen_random_uuid(), e.evaluation, e.id, e.derivation, '{}'::jsonb, '{}'::jsonb, \
         3, 0, now() AT TIME ZONE 'UTC' FROM entry_point e",
    )
    .await;
    let conn = db.connection();
    let job = db.rows::<EExecJob>().await.remove(0).id;
    let attempt = ExecJobAttemptId::now_v7();
    let assignment = DispatchedJobId::now_v7();
    assert!(
        attempts::open(&conn, job, attempt, 1, assignment, "w1", 2, None)
            .await
            .expect("the attempt opens")
    );
    let expires_at = now() + chrono::Duration::hours(1);
    assert!(
        tokens::insert(&conn, attempt, &hash_api_key(JOB_TOKEN), expires_at)
            .await
            .expect("the token is written")
    );
    let server = TestState::new()
        .web_db(conn.clone())
        .worker_db(conn)
        .server();
    (db, server, evaluation)
}

#[tokio::test]
async fn job_token_reads_evaluation_after_starter_deactivated_and_left_project() {
    let (db, server, evaluation) = create_evaluation_with_exec_job().await;
    db.execute("UPDATE \"user\" SET active = false").await;
    assert!(db.rows::<EProjectUser>().await.is_empty());

    server
        .get(&format!("/api/v1/evals/{evaluation}"))
        .add_header("authorization", format!("Bearer {JOB_TOKEN}"))
        .await
        .assert_status_ok();
    db.finish().await;
}

#[tokio::test]
async fn job_token_and_project_key_download_subscribed_cache_only() {
    let (db, server, _) = create_evaluation_with_exec_job().await;
    let conn = db.connection();
    let project = db.rows::<EProject>().await.remove(0).id;
    let subscribed = rows::cache();
    let other = MCache {
        id: CacheId::now_v7(),
        name: "other-cache".into(),
        ..rows::cache()
    };
    for cache in [&subscribed, &other] {
        insert::<ECache, _>(&conn, cache.clone())
            .await
            .expect("the cache is written");
    }
    let link = rows::project_cache_link(
        ProjectCacheId::now_v7(),
        project,
        subscribed.id,
        CacheSubscriptionMode::ReadOnly,
    );
    insert::<EProjectCache, _>(&conn, link)
        .await
        .expect("the subscription is written");
    let key = insert::<EApi, _>(
        &conn,
        MApi {
            id: ApiId::now_v7(),
            name: "deploy".into(),
            key: hash_api_key(PROJECT_KEY_SECRET),
            created_at: now(),
            last_used_at: now(),
            ..Default::default()
        }
        .set_owner_columns(ApiKeyOwner::Project(project)),
    )
    .await
    .expect("the key is written");
    insert::<EApiKeyProjectCachePermission, _>(
        &conn,
        MApiKeyProjectCachePermission {
            id: ApiKeyProjectCachePermissionId::now_v7(),
            api: key.id,
            project: Some(project),
            cache: None,
            permission: permissions::Permission::ViewProject.bit(),
        },
    )
    .await
    .expect("the key permission is written");

    for password in [JOB_TOKEN.to_owned(), format!("GRAD{PROJECT_KEY_SECRET}")] {
        let login = base64::engine::general_purpose::STANDARD.encode(format!("nix:{password}"));
        for (cache, readable) in [(&subscribed, true), (&other, false)] {
            let status = server
                .get(&format!("/cache/{}/nix-cache-info", cache.name))
                .add_header("authorization", format!("Basic {login}"))
                .await
                .status_code();
            assert_eq!(status.is_success(), readable, "{} {status}", cache.name);
        }
    }
    db.finish().await;
}

#[tokio::test]
async fn job_token_sets_the_comment_of_its_own_job_and_queues_one_pull_request_comment() {
    let (db, server, evaluation) = create_evaluation_with_exec_job().await;
    db.execute("UPDATE evaluation SET branch = 'pull/7'").await;
    let task = db.task_of(evaluation).await;
    let job = db.rows::<EExecJob>().await.remove(0).id;
    let set_comment = |job: ExecJobId, text: String| {
        server
            .put(&format!("/api/v1/exec/{job}/comment"))
            .add_header("authorization", format!("Bearer {JOB_TOKEN}"))
            .json(&serde_json::json!({ "text": text }))
    };

    for text in ["1 of 2 done", "2 of 2 done"] {
        set_comment(job, text.to_owned()).await.assert_status_ok();
    }
    set_comment(ExecJobId::now_v7(), "other".to_owned())
        .await
        .assert_status_forbidden();
    set_comment(job, " \n".to_owned())
        .await
        .assert_status_bad_request();
    set_comment(job, "a".repeat(40_001))
        .await
        .assert_status_bad_request();

    let shown = server
        .get(&format!("/api/v1/exec/{job}"))
        .add_header("authorization", format!("Bearer {JOB_TOKEN}"))
        .await
        .json::<serde_json::Value>();
    assert_eq!(shown["message"]["latest_comment"], "2 of 2 done");
    let queued = db.rows::<EPendingDelivery>().await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].revision, 1);
    assert_eq!(
        queued[0].payload,
        serde_json::json!({ "task": task, "pr_number": 7, "entry_point_name": "program" })
    );
    db.finish().await;
}

#[tokio::test]
async fn a_comment_of_a_job_outside_a_pull_request_queues_nothing() {
    let (db, server, _) = create_evaluation_with_exec_job().await;
    let job = db.rows::<EExecJob>().await.remove(0).id;

    server
        .put(&format!("/api/v1/exec/{job}/comment"))
        .add_header("authorization", format!("Bearer {JOB_TOKEN}"))
        .json(&serde_json::json!({ "text": "done" }))
        .await
        .assert_status_ok();

    assert_eq!(db.rows::<EExecJobComment>().await[0].text, "done");
    assert!(db.rows::<EPendingDelivery>().await.is_empty());
    db.finish().await;
}
