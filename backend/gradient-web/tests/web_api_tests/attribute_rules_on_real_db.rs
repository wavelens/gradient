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
use gradient_db::attribute_build_learning::save_target_learning;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::{project_id, task_id};
use gradient_fixtures::{rows, test_date};
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::consts::{BASE_ROLE_ADMIN_ID, BASE_ROLE_VIEW_ID};
use gradient_types::*;
use serde_json::{Value, json};

const URL: &str = "/api/v1/tasks/test-project/test-task/attribute-rules";
const TASK: &str = "/api/v1/tasks/test-project/test-task";

async fn database_and_server(role: RoleId) -> (TestDatabase, TestServer, String) {
    let db = TestDatabase::create().await;
    let conn = db.connection();
    let session = SessionId::now_v7();
    gradient_db::rows::insert::<EUser, _>(&conn, rows::user())
        .await
        .unwrap();
    gradient_db::rows::insert::<ESession, _>(&conn, rows::live_session(session))
        .await
        .unwrap();
    gradient_db::rows::insert::<EProject, _>(&conn, rows::project())
        .await
        .unwrap();
    for role in [rows::admin_role(), rows::view_role()] {
        gradient_db::rows::insert::<ERole, _>(&conn, role)
            .await
            .unwrap();
    }
    gradient_db::rows::insert::<EProjectUser, _>(&conn, rows::project_member(role))
        .await
        .unwrap();
    gradient_db::rows::insert::<ETask, _>(
        &conn,
        MTask {
            may_skip_attributes: vec!["checks.*".into()],
            ..rows::task()
        },
    )
    .await
    .unwrap();
    let server = TestState::new().web_db(conn).server();
    (db, server, bearer(session))
}

async fn add_learning(
    db: &TestDatabase,
    repository: &str,
    attribute: &str,
) -> AttributeBuildLearningId {
    let learning = MAttributeBuildLearning {
        id: AttributeBuildLearningId::now_v7(),
        project: project_id(),
        repository: repository.into(),
        branch: branch_key::branch("main"),
        attribute: attribute.into(),
        created_at: test_date(),
        gradient_last_counted_at: Some(gradient_types::now()),
        ..Default::default()
    };
    let id = learning.id;
    let docs = MAttributePathResult {
        attribute_build_learning: id,
        path: "docs".into(),
        successful_changes_since_failure: 12,
        path_build_break_count: 1,
        ..Default::default()
    };
    assert!(
        save_target_learning(&db.connection(), &learning, false, |_| Some((
            learning.clone(),
            vec![docs]
        )))
        .await
        .unwrap()
    );
    id
}

#[tokio::test]
async fn an_editor_sets_a_rule_and_the_list_shows_it_with_the_learned_results() {
    let (db, server, auth) = database_and_server(BASE_ROLE_ADMIN_ID).await;
    let id = add_learning(&db, "github.com/test/repo", "checks.vm").await;
    add_learning(&db, "github.com/test/repo", "packages.app").await;
    let other_repository = add_learning(&db, "github.com/test/other", "checks.vm").await;
    let put = |id: AttributeBuildLearningId, path: &'static str| {
        server
            .put(URL)
            .add_header("authorization", auth.clone())
            .json(&json!({
                "attribute_build_learning": id,
                "path": path,
                "rule": "ignore_path_changes",
            }))
    };

    put(id, "docs/").await.assert_status_ok();
    put(id, "../docs").await.assert_status_bad_request();
    put(other_repository, "docs")
        .await
        .assert_status_not_found();

    let listed = server
        .get(URL)
        .add_header("authorization", auth.clone())
        .await;
    listed.assert_status_ok();
    let mut listed = listed.json::<Value>()["message"].take();
    assert!(listed[0]["gradient_last_counted_at"].take().is_string());
    assert_eq!(
        listed,
        json!([{
            "id": id,
            "attribute": "checks.vm",
            "branch": "main",
            "latest_is_failure": false,
            "gradient_last_counted_at": null,
            "skippable_target_failures": 0,
            "paths": [{
                "path": "docs",
                "rule": "ignore_path_changes",
                "from_task": false,
                "count_children_separately": false,
                "successful_changes_since_failure": 12,
                "successful_builds_before_skip": 60,
                "skip_build_now": true,
                "path_build_break_count": 1,
                "last_build_failure_time": null,
            }],
        }])
    );

    db.execute(&format!(
        "INSERT INTO task_flake_input_override (id, task, input_name, url, created_at, updated_at) \
         VALUES (gen_random_uuid(), '{}', 'nixpkgs', 'github:NixOS/nixpkgs/master', now(), now())",
        task_id()
    ))
    .await;
    let listed = server.get(URL).add_header("authorization", auth).await;
    assert_eq!(
        listed.json::<Value>()["message"][0]["paths"][0]["skip_build_now"],
        json!(false)
    );
    db.finish().await;
}

#[tokio::test]
async fn a_task_that_stops_learning_skip_rules_keeps_only_the_skips_of_ignore_rules() {
    let (db, server, auth) = database_and_server(BASE_ROLE_ADMIN_ID).await;
    let id = add_learning(&db, "github.com/test/repo", "checks.vm").await;
    db.execute("UPDATE attribute_path_result SET successful_changes_since_failure = 60")
        .await;
    let task = async || {
        let response = server
            .get("/api/v1/tasks/test-project/test-task")
            .add_header("authorization", auth.clone())
            .await;
        response.json::<Value>()["message"]["auto_learn_skip_rules"].clone()
    };
    let docs = async || {
        let response = server
            .get(URL)
            .add_header("authorization", auth.clone())
            .await;
        let docs = response.json::<Value>()["message"][0]["paths"][0].clone();
        (
            docs["skip_build_now"].clone(),
            docs["successful_changes_since_failure"].clone(),
        )
    };
    assert_eq!(task().await, json!(true));
    assert_eq!(docs().await, (json!(true), json!(60)));

    server
        .patch("/api/v1/tasks/test-project/test-task")
        .add_header("authorization", auth.clone())
        .json(&json!({ "auto_learn_skip_rules": false }))
        .await
        .assert_status_ok();
    assert_eq!(task().await, json!(false));
    assert_eq!(docs().await, (json!(false), json!(60)));

    server
        .put(URL)
        .add_header("authorization", auth.clone())
        .json(&json!({
            "attribute_build_learning": id,
            "path": "docs",
            "rule": "ignore_path_changes",
        }))
        .await
        .assert_status_ok();
    assert_eq!(docs().await, (json!(true), json!(60)));
    db.finish().await;
}

#[tokio::test]
async fn rules_from_the_config_file_are_listed_and_cannot_be_changed() {
    let (db, server, auth) = database_and_server(BASE_ROLE_ADMIN_ID).await;
    let id = add_learning(&db, "github.com/test/repo", "checks.vm").await;
    db.execute(
        r#"UPDATE task SET managed = true, auto_learn_skip_rules = false, skip_path_rules =
           '[{"attributes": ["checks.vm"], "path": "web", "rule": "ignore_path_changes"}]'"#,
    )
    .await;
    let paths = async || {
        let response = server
            .get(URL)
            .add_header("authorization", auth.clone())
            .await;
        response.json::<Value>()["message"][0]["paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|path| {
                json!([
                    path["path"],
                    path["rule"],
                    path["from_task"],
                    path["skip_build_now"]
                ])
            })
            .collect::<Vec<_>>()
    };
    let set_rule = async |path: &str, rule: &str| {
        server
            .put(URL)
            .add_header("authorization", auth.clone())
            .json(&json!({ "attribute_build_learning": id, "path": path, "rule": rule }))
            .await
    };
    let always_build = "always_build_attribute_on_path_change";
    let docs = json!(["docs", "decide_from_learned_results", false, false]);
    assert_eq!(
        paths().await,
        [
            docs.clone(),
            json!(["web", "ignore_path_changes", true, true])
        ]
    );
    set_rule("web", always_build).await.assert_status_conflict();
    set_rule("web/src", always_build).await.assert_status_ok();

    let own_rules = async || {
        let response = server.get(TASK).add_header("authorization", &auth).await;
        response.json::<Value>()["message"]["skip_path_rules"].clone()
    };
    let replace_own_rules = async |rules: Value| {
        server
            .patch(TASK)
            .add_header("authorization", &auth)
            .json(&json!({ "skip_path_rules": rules }))
            .await
    };
    let web =
        json!([{ "attributes": ["checks.vm"], "path": "web", "rule": "ignore_path_changes" }]);
    assert_eq!(own_rules().await, web);
    replace_own_rules(json!([])).await.assert_status_forbidden();

    db.execute("UPDATE task SET managed = false").await;
    let web_src = json!(["web/src", always_build, false, false]);
    assert_eq!(
        paths().await,
        [
            docs.clone(),
            json!(["web", "ignore_path_changes", true, true]),
            web_src.clone()
        ]
    );
    set_rule("web", always_build).await.assert_status_conflict();
    replace_own_rules(json!([{ "path": "web/*", "rule": always_build }]))
        .await
        .assert_status_bad_request();
    assert_eq!(own_rules().await, web);

    replace_own_rules(json!([])).await.assert_status_ok();
    assert_eq!(own_rules().await, json!([]));
    assert_eq!(paths().await, [docs, web_src]);
    set_rule("web", always_build).await.assert_status_ok();
    db.finish().await;
}

#[tokio::test]
async fn a_member_without_edit_permission_reads_rules_but_cannot_set_them() {
    let (db, server, auth) = database_and_server(BASE_ROLE_VIEW_ID).await;
    let id = add_learning(&db, "github.com/test/repo", "checks.vm").await;

    server
        .get(URL)
        .add_header("authorization", auth.clone())
        .await
        .assert_status_ok();
    server
        .put(URL)
        .add_header("authorization", auth)
        .json(&json!({
            "attribute_build_learning": id,
            "path": "docs",
            "rule": "ignore_path_changes",
        }))
        .await
        .assert_status_forbidden();
    db.finish().await;
}
