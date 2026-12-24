/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use gradient_db::rows::insert;
use gradient_entity::build_attempt::AttemptOutcome;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer_for_user;
use gradient_types::*;
use serde_json::json;

async fn private_project_and_cache() -> (TestDatabase, Vec<String>, String) {
    let evaluation = EvaluationId::now_v7();
    let db = gradient_fixtures::shape::shape()
        .evaluation(evaluation)
        .derivation(&format!("{}-program.drv", "a".repeat(32)))
        .job()
        .entry_point("program")
        .attempt(AttemptOutcome::Running, None)
        .into_database()
        .await;
    db.execute("UPDATE project SET public = false").await;
    let conn = db.connection();
    let owner = db.rows::<EUser>().await.remove(0);
    let cache = rows::cache_with_id(CacheId::now_v7(), "private-cache", owner.id);
    let cache = MCache {
        public: false,
        ..cache
    };
    insert::<ECache, _>(&conn, cache).await.expect("a cache");

    let project = db.rows::<EProject>().await.remove(0).name;
    let task = db.rows::<ETask>().await.remove(0).name;
    let build = db.rows::<EBuildJob>().await.remove(0).id;
    let reads = vec![
        format!("/projects/{project}"),
        format!("/tasks/{project}"),
        format!("/projects/{project}/workers"),
        format!("/tasks/{project}/{task}"),
        format!("/tasks/{project}/{task}/details"),
        format!("/tasks/{project}/{task}/triggers"),
        format!("/evals/{evaluation}"),
        format!("/builds/{build}"),
        "/caches/private-cache".into(),
        "/caches/private-cache/stats".into(),
    ];
    (db, reads, format!("/tasks/{project}/{task}/evaluate"))
}

async fn add_superuser(db: &TestDatabase, from_command_line: bool) -> String {
    let conn = db.connection();
    let user = MUser {
        id: UserId::now_v7(),
        username: "root".into(),
        email: "root@example.com".into(),
        superuser: true,
        ..rows::user()
    };
    insert::<EUser, _>(&conn, user.clone())
        .await
        .expect("a user");
    let session = MSession {
        user_id: user.id,
        is_cli_device_sign_in_session: from_command_line,
        ..rows::live_session(SessionId::now_v7())
    };
    insert::<ESession, _>(&conn, session.clone())
        .await
        .expect("a session");
    bearer_for_user(user.id, session.id)
}

#[tokio::test]
async fn superusers_read_private_projects_and_caches_but_change_nothing_without_a_role() {
    for (from_command_line, read, write) in [
        (false, StatusCode::OK, StatusCode::FORBIDDEN),
        (true, StatusCode::NOT_FOUND, StatusCode::NOT_FOUND),
    ] {
        let (db, reads, evaluate) = private_project_and_cache().await;
        let bearer = add_superuser(&db, from_command_line).await;
        let server = TestState::new()
            .web_db(db.connection())
            .worker_db(db.connection())
            .server();
        for path in reads {
            let response = server
                .get(&format!("/api/v1{path}"))
                .add_header("authorization", &bearer)
                .await;
            assert_eq!(response.status_code(), read, "{path} {}", response.text());
        }
        for (path, body) in [
            (evaluate.as_str(), json!({})),
            ("/caches/private-cache/active", json!({})),
        ] {
            let response = server
                .post(&format!("/api/v1{path}"))
                .add_header("authorization", &bearer)
                .json(&body)
                .await;
            assert_eq!(response.status_code(), write, "{path} {}", response.text());
        }
        let download = server
            .get("/cache/private-cache/nix-cache-info")
            .add_header("authorization", &bearer)
            .await;
        assert!(!download.status_code().is_success());
        db.finish().await;
    }
}
