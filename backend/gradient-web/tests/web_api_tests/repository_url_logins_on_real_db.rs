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
use gradient_db::rows::insert;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::*;
use serde_json::{Value, json};

const SECRET: &str = "s3cr3tvalue";
const STORED: &str = "https://bot:s3cr3tvalue@git.example/acme/app";
const SHOWN: &str = "https://git.example/acme/app";
const TASK: &str = "/api/v1/tasks/test-project/test-task";

struct Instance {
    db: TestDatabase,
    server: TestServer,
    auth: String,
}

async fn instance() -> Instance {
    let db = TestDatabase::create().await;
    let conn = db.connection();
    let session = SessionId::now_v7();
    insert::<EUser, _>(&conn, rows::user()).await.unwrap();
    insert::<ESession, _>(&conn, rows::live_session(session))
        .await
        .unwrap();
    insert::<EProject, _>(&conn, rows::project()).await.unwrap();
    insert::<ERole, _>(&conn, rows::admin_role()).await.unwrap();
    insert::<EProjectUser, _>(&conn, rows::project_member(rows::admin_role().id))
        .await
        .unwrap();
    insert::<ETask, _>(
        &conn,
        MTask {
            repository: STORED.into(),
            ..rows::task()
        },
    )
    .await
    .unwrap();
    let server = TestState::new()
        .web_db(conn.clone())
        .worker_db(conn)
        .server();
    Instance {
        db,
        server,
        auth: bearer(session),
    }
}

#[tokio::test]
async fn stored_login_is_never_shown_and_survives_an_edit_that_sends_the_shown_url_back() {
    let i = instance().await;

    let shown = i
        .server
        .get(TASK)
        .add_header("authorization", i.auth.clone())
        .await;
    shown.assert_status_ok();
    assert!(!shown.text().contains(SECRET));
    assert_eq!(shown.json::<Value>()["message"]["repository"], SHOWN);

    i.server
        .patch(TASK)
        .add_header("authorization", i.auth.clone())
        .json(&json!({ "repository": SHOWN, "description": "changed" }))
        .await
        .assert_status_ok();

    let task = i.db.rows::<ETask>().await.remove(0);
    assert_eq!(task.description, "changed");
    assert_eq!(task.repository, STORED);
    i.db.finish().await;
}

#[tokio::test]
async fn new_urls_with_a_login_are_refused_and_the_answer_leaves_the_login_out() {
    let i = instance().await;
    let url = format!("https://bot:{SECRET}@git.example/acme/new");
    let task = json!({
        "name": "new", "display_name": "New", "description": "", "repository": url, "wildcard": "*",
    });

    let answers = [
        i.server
            .put("/api/v1/tasks/test-project")
            .add_header("authorization", i.auth.clone())
            .json(&task)
            .await,
        i.server
            .patch(TASK)
            .add_header("authorization", i.auth.clone())
            .json(&json!({ "repository": url }))
            .await,
        i.server
            .post(&format!("{TASK}/flake-inputs"))
            .add_header("authorization", i.auth.clone())
            .json(&json!({ "input_name": "lib", "url": format!("git+{url}") }))
            .await,
        i.server
            .put("/api/v1/projects")
            .add_header("authorization", i.auth.clone())
            .json(&json!({ "repository_url": url }))
            .await,
        i.server
            .post("/api/v1/build-requests/url")
            .add_header("authorization", i.auth.clone())
            .json(&json!({ "project": "test-project", "url": url }))
            .await,
    ];

    for (index, answer) in answers.iter().enumerate() {
        assert_eq!(
            answer.status_code().as_u16(),
            400,
            "{index}: {}",
            answer.text()
        );
        assert!(
            answer.text().contains("login information"),
            "{index}: {}",
            answer.text()
        );
        assert!(!answer.text().contains(SECRET), "{index}");
    }
    assert_eq!(i.db.rows::<ETask>().await.len(), 1);
    i.db.finish().await;
}
