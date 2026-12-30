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
use gradient_entity::{git_host_connection, task, task_action, task_trigger};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::{project_id, task_id, user_id};
use gradient_fixtures::rows;
use gradient_fixtures::test_date;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::consts::{BASE_ROLE_ADMIN_ID, BASE_ROLE_VIEW_ID};
use gradient_types::ids::*;
use gradient_types::triggers::{ChangedFilePathFilter, TriggerConfig, TriggerType};
use gradient_types::{GitHostType, RoleId, TaskKind};
use serde_json::{Value, json};
use uuid::Uuid;

struct Seeded {
    db: TestDatabase,
    server: TestServer,
    auth: String,
}

async fn seeded(role: RoleId) -> Seeded {
    let db = TestDatabase::create().await;
    let conn = db.connection();
    let session = SessionId::now_v7();
    gradient_db::rows::insert::<gradient_entity::user::Entity, _>(&conn, rows::user())
        .await
        .unwrap();
    gradient_db::rows::insert::<gradient_entity::session::Entity, _>(
        &conn,
        rows::live_session(session),
    )
    .await
    .unwrap();
    gradient_db::rows::insert::<gradient_entity::project::Entity, _>(&conn, rows::project())
        .await
        .unwrap();
    for role in [rows::admin_role(), rows::view_role()] {
        gradient_db::rows::insert::<gradient_entity::role::Entity, _>(&conn, role)
            .await
            .unwrap();
    }
    gradient_db::rows::insert::<gradient_entity::project_user::Entity, _>(
        &conn,
        rows::project_member(role),
    )
    .await
    .unwrap();

    let crypt = std::env::temp_dir().join(format!("gradient-test-crypt-{}", Uuid::now_v7()));
    std::fs::write(&crypt, "this-is-a-32-byte-crypt-key!!!!").unwrap();
    let server = TestState::new()
        .web_db(conn)
        .cli(|cli| cli.secrets.crypt_file = crypt.to_string_lossy().into_owned())
        .server();
    Seeded {
        db,
        server,
        auth: bearer(session),
    }
}

fn new_task(triggers: Option<Value>) -> Value {
    let mut body = json!({
        "name": "app",
        "display_name": "App",
        "description": "",
        "repository": "git@gitea.example.com:acme/app.git",
        "wildcard": "packages.x86_64-linux.**",
        "exec_enabled": true,
    });
    if let Some(triggers) = triggers {
        body["triggers"] = triggers;
    }
    body
}

fn test_project_gitea_git_host_connection_for_webhook_events() -> git_host_connection::Model {
    git_host_connection::Model {
        id: GitHostConnectionId::now_v7(),
        project: Some(project_id()),
        name: "gitea".into(),
        display_name: "Gitea".into(),
        git_host_type: GitHostType::Gitea,
        base_url: Some("https://gitea.example.com".into()),
        secret: Some("encrypted".into()),
        receives_events: true,
        created_by: Some(user_id()),
        created_at: test_date(),
        ..Default::default()
    }
}

fn configs(rows: &[task_trigger::Model]) -> Vec<(TriggerConfig, bool)> {
    let mut rows = rows.to_vec();
    rows.sort_by_key(|t| t.id);
    rows.iter()
        .map(|t| {
            (
                TriggerConfig::parse_row(t.trigger_type, &t.config).unwrap(),
                t.is_default,
            )
        })
        .collect()
}

#[tokio::test]
async fn triggers_above_the_limits_are_refused() {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    let hourly = json!({ "type": "time", "cron": "0 * * * *" });
    let refused = [
        (
            json!([{ "type": "time", "cron": "* * * * * *" }]),
            "every 10 seconds",
        ),
        (
            json!([{ "type": "time", "cron": "0,5 0 3 * * *" }]),
            "every 10 seconds",
        ),
        (
            json!([{ "type": "polling", "interval_secs": 60, "branch": "a..b" }]),
            "valid name",
        ),
        (json!(vec![hourly.clone(); 51]), "at most 50 triggers"),
    ];
    for (triggers, message) in refused {
        let res = s
            .server
            .put("/api/v1/tasks/test-project")
            .add_header("authorization", &s.auth)
            .json(&new_task(Some(triggers)))
            .await;
        assert!(res.status_code().is_client_error());
        assert!(res.text().contains(message), "{}", res.text());
    }
    assert!(s.db.rows::<task::Entity>().await.is_empty());

    s.server
        .put("/api/v1/tasks/test-project")
        .add_header("authorization", &s.auth)
        .json(&new_task(Some(json!(vec![hourly.clone(); 50]))))
        .await
        .assert_status_ok();
    s.server
        .post("/api/v1/tasks/test-project/app/triggers")
        .add_header("authorization", &s.auth)
        .json(&json!({ "config": hourly }))
        .await
        .assert_status_conflict();
    s.db.finish().await;
}

#[tokio::test]
async fn evaluations_of_a_requested_commit_are_reused_and_limited() {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    let conn = s.db.connection();
    gradient_db::rows::insert::<task::Entity, _>(&conn, rows::task())
        .await
        .unwrap();
    for byte in 1..=51u8 {
        gradient_db::commits::insert(
            &conn,
            gradient_types::MCommit {
                id: CommitId::now_v7(),
                message: "stored".into(),
                hash: vec![byte; 20],
                author_name: "author".into(),
                project: Some(project_id()),
                fetched_at: Some(test_date()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let evaluate = |byte: u8| {
        s.server
            .post("/api/v1/tasks/test-project/test-task/evaluate")
            .add_header("authorization", &s.auth)
            .json(&json!({ "commit": format!("{byte:02x}").repeat(20) }))
    };

    let first = evaluate(1).await.json::<Value>();
    let second = evaluate(1).await.json::<Value>();
    assert_eq!(first["message"]["id"], second["message"]["id"], "{second}");
    for byte in 2..=50 {
        evaluate(byte).await.assert_status_ok();
    }
    let refused = evaluate(51).await;

    refused.assert_status_conflict();
    assert!(refused.text().contains("50 unfinished"));
    assert_eq!(
        s.db.rows::<gradient_entity::evaluation::Entity>()
            .await
            .len(),
        50
    );
    s.db.finish().await;
}

#[tokio::test]
async fn start_evaluation_actions_refuse_cycles_and_build_events() {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    let conn = s.db.connection();
    let second = TaskId::now_v7();
    gradient_db::rows::insert::<task::Entity, _>(&conn, rows::task())
        .await
        .unwrap();
    gradient_db::rows::insert::<task::Entity, _>(
        &conn,
        task::Model {
            id: second,
            name: "second".into(),
            ..rows::task()
        },
    )
    .await
    .unwrap();
    let create = |owner: &str, target: TaskId, event: &str| {
        s.server
            .post(&format!("/api/v1/tasks/test-project/{owner}/actions"))
            .add_header("authorization", &s.auth)
            .json(&json!({
                "name": format!("start-{target}"),
                "config": { "type": "start_evaluation", "task": target },
                "events": [event],
            }))
    };

    let own = create("test-task", task_id(), "evaluation.completed").await;
    own.assert_status_bad_request();
    assert!(own.text().contains("start the same task again"));
    create("test-task", second, "build.completed")
        .await
        .assert_status_unprocessable_entity();
    create("test-task", second, "evaluation.completed")
        .await
        .assert_status_ok();
    create("second", task_id(), "evaluation.completed")
        .await
        .assert_status_bad_request();
    s.db.finish().await;
}

#[tokio::test]
async fn a_repository_change_clears_the_fetch_error_and_queues_an_evaluation_for_a_push_only_task()
{
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    s.server
        .put("/api/v1/tasks/test-project")
        .add_header("authorization", &s.auth)
        .json(&new_task(Some(
            json!([{ "type": "polling", "interval_secs": 60 }]),
        )))
        .await
        .assert_status_ok();
    s.db.execute("DELETE FROM pending_delivery").await;
    s.db.execute("UPDATE task_trigger SET trigger_type = 1, config = '{}'")
        .await;
    s.db.execute("UPDATE task SET last_fetch_error = 'not found'")
        .await;

    s.server
        .patch("/api/v1/tasks/test-project/app")
        .add_header("authorization", &s.auth)
        .json(&json!({ "repository": "https://github.com/test/other" }))
        .await
        .assert_status_ok();

    let trigger = s.db.rows::<task_trigger::Entity>().await.remove(0);
    let queued =
        s.db.rows::<gradient_entity::pending_delivery::Entity>()
            .await;
    let keys: Vec<_> = queued.iter().map(|row| row.key.clone()).collect();
    assert_eq!(keys, [format!("{}:never:forced", trigger.id)]);
    assert_eq!(s.db.rows::<task::Entity>().await[0].last_fetch_error, None);
    s.db.finish().await;
}

#[tokio::test]
async fn creating_a_task_with_triggers_stores_exactly_those_triggers() {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    let triggers = json!([
        { "type": "polling", "interval_secs": 120, "branch": "release" },
        { "type": "time", "cron": "0 3 * * *", "branch": "nightly" },
    ]);

    let res = s
        .server
        .put("/api/v1/tasks/test-project")
        .add_header("authorization", &s.auth)
        .json(&new_task(Some(triggers)))
        .await;

    res.assert_status_ok();
    let tasks = s.db.rows::<task::Entity>().await;
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].exec_enabled);
    assert_eq!(
        res.json::<Value>()["message"]["id"],
        tasks[0].id.to_string()
    );
    assert_eq!(
        configs(&s.db.rows::<task_trigger::Entity>().await),
        vec![
            (
                TriggerConfig::Polling {
                    interval_secs: 120,
                    branch: Some("release".into()),
                    path_filter: ChangedFilePathFilter::default(),
                },
                true
            ),
            (
                TriggerConfig::Time {
                    cron: "0 0 3 * * *".into(),
                    branch: Some("nightly".into()),
                },
                false
            ),
        ]
    );
    s.db.finish().await;
}

#[tokio::test]
async fn creating_a_task_without_triggers_adds_one_default_polling_trigger() {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;

    s.server
        .put("/api/v1/tasks/test-project")
        .add_header("authorization", &s.auth)
        .json(&new_task(None))
        .await
        .assert_status_ok();
    s.server
        .put("/api/v1/tasks/test-project")
        .add_header("authorization", &s.auth)
        .json(&{
            let mut body = new_task(Some(json!([])));
            body["name"] = json!("bare");
            body
        })
        .await
        .assert_status_ok();

    let rows = s.db.rows::<task_trigger::Entity>().await;
    assert_eq!(
        configs(&rows),
        vec![(
            TriggerConfig::Polling {
                interval_secs: 300,
                branch: None,
                path_filter: ChangedFilePathFilter::default(),
            },
            true
        )]
    );
    s.db.finish().await;
}

fn test_project_github_app_installation_git_host_connection_for_webhook_events()
-> git_host_connection::Model {
    git_host_connection::Model {
        id: GitHostConnectionId::now_v7(),
        project: Some(project_id()),
        name: "github".into(),
        display_name: "GitHub".into(),
        git_host_type: GitHostType::GitHub,
        receives_events: true,
        github_installation_id: Some(9999),
        account_login: Some("acme".into()),
        created_by: Some(user_id()),
        created_at: test_date(),
        ..Default::default()
    }
}

#[tokio::test]
async fn the_compile_cache_switch_is_stored_on_create_and_change() {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    let mut body = new_task(None);
    body["enable_compile_cache"] = json!(true);
    let created = s
        .server
        .put("/api/v1/tasks/test-project")
        .add_header("authorization", &s.auth)
        .json(&body)
        .await;
    created.assert_status_ok();
    let url = format!(
        "/api/v1/tasks/test-project/{}",
        body["name"].as_str().unwrap()
    );
    let shown = async || {
        let task = s
            .server
            .get(&url)
            .add_header("authorization", &s.auth)
            .await;
        task.json::<Value>()["message"]["enable_compile_cache"].clone()
    };
    assert_eq!(shown().await, json!(true));

    for enabled in [false, true] {
        s.server
            .patch(&url)
            .add_header("authorization", &s.auth)
            .json(&json!({ "enable_compile_cache": enabled }))
            .await
            .assert_status_ok();
        assert_eq!(shown().await, json!(enabled));
    }
    s.db.finish().await;
}

async fn create_task_and_read_triggers(
    s: &Seeded,
    connection: git_host_connection::Model,
    repository: &str,
) -> Vec<(TriggerType, bool)> {
    gradient_db::rows::insert::<git_host_connection::Entity, _>(
        &s.db.connection(),
        connection.clone(),
    )
    .await
    .unwrap();
    let mut body = new_task(None);
    body["repository"] = json!(repository);

    s.server
        .put("/api/v1/tasks/test-project")
        .add_header("authorization", &s.auth)
        .json(&body)
        .await
        .assert_status_ok();

    assert_eq!(
        s.db.rows::<task::Entity>().await[0].git_host_connection,
        Some(connection.id)
    );
    let mut rows = s.db.rows::<task_trigger::Entity>().await;
    rows.sort_by_key(|t| t.id);
    rows.iter()
        .map(|t| (t.trigger_type, t.is_default))
        .collect()
}

#[tokio::test]
async fn creating_a_task_without_triggers_on_github_app_installation_adds_push_and_pull_request_triggers()
 {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    let triggers = create_task_and_read_triggers(
        &s,
        test_project_github_app_installation_git_host_connection_for_webhook_events(),
        "https://github.com/acme/app",
    )
    .await;

    assert_eq!(
        triggers,
        vec![
            (TriggerType::ReporterPush, true),
            (TriggerType::ReporterPullRequest, false)
        ]
    );
    s.db.finish().await;
}

#[tokio::test]
async fn new_task_without_triggers_on_gitea_webhooks_gets_polling_trigger() {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    let triggers = create_task_and_read_triggers(
        &s,
        test_project_gitea_git_host_connection_for_webhook_events(),
        "git@gitea.example.com:acme/app.git",
    )
    .await;

    assert_eq!(triggers, vec![(TriggerType::Polling, true)]);
    s.db.finish().await;
}

#[tokio::test]
async fn connecting_a_git_host_adds_no_triggers_to_existing_tasks() {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    s.server
        .put("/api/v1/tasks/test-project")
        .add_header("authorization", &s.auth)
        .json(&new_task(Some(json!([]))))
        .await
        .assert_status_ok();

    let res = s
        .server
        .put("/api/v1/projects/test-project/git-host-connections")
        .add_header("authorization", &s.auth)
        .json(&json!({
            "name": "gitea",
            "git_host_type": "gitea",
            "base_url": "https://gitea.example.com",
            "access_token": "token",
            "reports_status": true,
        }))
        .await;

    res.assert_status_ok();
    assert_eq!(s.db.rows::<git_host_connection::Entity>().await.len(), 1);
    assert!(s.db.rows::<task_trigger::Entity>().await.is_empty());
    assert!(s.db.rows::<task_action::Entity>().await.is_empty());
    s.db.finish().await;
}

#[tokio::test]
async fn suggestions_offer_push_and_pull_request_triggers_of_the_matching_webhook_receiver() {
    let s = seeded(BASE_ROLE_VIEW_ID).await;
    gradient_db::rows::insert::<git_host_connection::Entity, _>(
        &s.db.connection(),
        test_project_gitea_git_host_connection_for_webhook_events(),
    )
    .await
    .unwrap();

    let suggest = |repository: &'static str| {
        s.server
            .get("/api/v1/projects/test-project/trigger-suggestions")
            .add_query_param("repository", repository)
            .add_header("authorization", &s.auth)
    };

    let res = suggest("git@gitea.example.com:acme/app.git").await;
    res.assert_status_ok();
    let suggested: Vec<TriggerConfig> =
        serde_json::from_value(res.json::<Value>()["message"].clone()).unwrap();
    assert_eq!(
        suggested
            .iter()
            .map(TriggerConfig::trigger_type)
            .collect::<Vec<_>>(),
        vec![TriggerType::ReporterPush, TriggerType::ReporterPullRequest]
    );

    let other = suggest("https://codeberg.org/acme/app.git").await;
    other.assert_status_ok();
    assert_eq!(other.json::<Value>()["message"], json!([]));

    s.db.execute("UPDATE git_host_connection SET installation_suspended = true")
        .await;
    let suspended = suggest("git@gitea.example.com:acme/app.git").await;
    assert_eq!(suspended.json::<Value>()["message"], json!([]));
    assert!(s.db.rows::<task_trigger::Entity>().await.is_empty());
    s.db.finish().await;
}

#[tokio::test]
async fn duplicating_a_task_copies_settings_triggers_and_actions_onto_the_new_branch() {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    let conn = s.db.connection();
    let source = task::Model {
        exec_enabled: true,
        wait_for_workers: true,
        enable_compile_cache: true,
        managed: true,
        skip_path_rules: task::SkipPathRules(vec![task::ConfiguredPathRule {
            attributes: vec![],
            path: "nixos/modules".into(),
            rule: task::PathChangeRule::AlwaysBuildAttributeOnPathChange,
        }]),
        ..rows::task()
    };
    gradient_db::rows::insert::<task::Entity, _>(&conn, source.clone())
        .await
        .unwrap();
    for (config, is_default) in [
        (
            TriggerConfig::Polling {
                interval_secs: 300,
                branch: None,
                path_filter: ChangedFilePathFilter::default(),
            },
            true,
        ),
        (
            TriggerConfig::ReporterPush {
                branches: vec!["main".into()],
                tags: vec![],
                releases_only: false,
                include_flake_inputs: false,
                path_filter: ChangedFilePathFilter::default(),
            },
            false,
        ),
    ] {
        gradient_db::triggers::insert(
            &conn,
            task_trigger::Model {
                id: TaskTriggerId::now_v7(),
                task: task_id(),
                trigger_type: config.trigger_type(),
                config: config.to_db_json(),
                active: true,
                is_default,
                last_fired_at: Some(test_date()),
                rate_limit_reset_at: None,
                created_at: test_date(),
                updated_at: test_date(),
                encrypted_secret: None,
            },
        )
        .await
        .unwrap();
    }
    gradient_db::actions::insert(
        &conn,
        task_action::Model {
            id: TaskActionId::now_v7(),
            task: task_id(),
            name: "notify".into(),
            action_type: gradient_types::actions::ActionType::SendWebRequest,
            config: json!({ "type": "send_web_request", "url": "https://hooks.example.com" }),
            events: json!(["evaluation.failed"]),
            active: true,
            created_by: Some(user_id()),
            created_at: test_date(),
            updated_at: test_date(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let res = s
        .server
        .post("/api/v1/tasks/test-project/test-task/duplicate")
        .add_header("authorization", &s.auth)
        .json(
            &json!({ "name": "test-task-release", "display_name": "Release", "branch": "release" }),
        )
        .await;

    res.assert_status_ok();
    let created = res.json::<Value>()["message"].clone();
    assert_eq!(created["name"], "test-task-release");
    assert!(
        created["url"]
            .as_str()
            .unwrap()
            .ends_with("/project/test-project/task/test-task-release")
    );
    let copy_id: TaskId = created["id"].as_str().unwrap().parse().unwrap();
    let copy = s.db.find::<task::Entity>(copy_id).await.unwrap();
    assert_eq!(copy.name, "test-task-release");
    assert!(copy.exec_enabled && copy.wait_for_workers && copy.enable_compile_cache);
    assert_eq!(copy.repository, source.repository);
    assert_eq!(copy.skip_path_rules.0[0].path, "nixos/modules");

    let triggers: Vec<_> =
        s.db.rows::<task_trigger::Entity>()
            .await
            .into_iter()
            .filter(|t| t.task == copy_id)
            .collect();
    assert!(triggers.iter().all(|t| t.last_fired_at.is_none()));
    let mut copied = configs(&triggers);
    copied.sort_by_key(|(c, _)| c.trigger_type() as i16);
    assert!(
        copied
            .iter()
            .all(|(c, _)| c.trigger_branch() == Some("release"))
    );
    assert_eq!(copied.iter().filter(|(_, default)| *default).count(), 1);

    let actions: Vec<_> =
        s.db.rows::<task_action::Entity>()
            .await
            .into_iter()
            .filter(|a| a.task == copy_id)
            .collect();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].name, "notify");
    s.db.finish().await;
}

#[tokio::test]
async fn duplicating_task_copies_post_request_trigger_with_new_id_and_without_secret() {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    let conn = s.db.connection();
    gradient_db::rows::insert::<task::Entity, _>(&conn, rows::task())
        .await
        .unwrap();
    let source = gradient_db::triggers::insert(
        &conn,
        task_trigger::Model {
            id: TaskTriggerId::now_v7(),
            task: task_id(),
            trigger_type: TriggerType::PostRequest,
            config: TriggerConfig::PostRequest {
                branch: None,
                path_filter: Default::default(),
            }
            .to_db_json(),
            active: true,
            is_default: true,
            last_fired_at: None,
            rate_limit_reset_at: None,
            created_at: test_date(),
            updated_at: test_date(),
            encrypted_secret: Some("ciphertext".into()),
        },
    )
    .await
    .unwrap();

    let res = s
        .server
        .post("/api/v1/tasks/test-project/test-task/duplicate")
        .add_header("authorization", &s.auth)
        .json(
            &json!({ "name": "test-task-release", "display_name": "Release", "branch": "release" }),
        )
        .await;
    res.assert_status_ok();

    let listed = s
        .server
        .get("/api/v1/tasks/test-project/test-task-release/triggers")
        .add_header("authorization", &s.auth)
        .await;
    listed.assert_status_ok();
    let copies = listed.json::<Value>()["message"].clone();
    assert_eq!(copies.as_array().unwrap().len(), 1);
    assert_eq!(copies[0]["type"], "post_request");
    assert_eq!(copies[0]["has_secret"], false);
    assert_ne!(copies[0]["id"], source.id.to_string());
    assert!(
        copies[0]["post_request_url"]
            .as_str()
            .unwrap()
            .ends_with(&format!(
                "/api/v1/hooks/trigger/{}",
                copies[0]["id"].as_str().unwrap()
            ))
    );
    s.db.finish().await;
}

#[tokio::test]
async fn create_task_trigger_over_http_with_65_path_filter_patterns_returns_bad_request_and_stores_no_trigger()
 {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    let conn = s.db.connection();
    gradient_db::rows::insert::<task::Entity, _>(&conn, rows::task())
        .await
        .unwrap();
    let include_paths: Vec<String> = (0..65).map(|i| format!("src/{i}/*")).collect();

    let res = s
        .server
        .post("/api/v1/tasks/test-project/test-task/triggers")
        .add_header("authorization", &s.auth)
        .json(&json!({
            "config": { "type": "polling", "interval_secs": 60, "include_paths": include_paths }
        }))
        .await;

    res.assert_status_bad_request();
    assert!(res.text().contains("at most 64 patterns"), "{}", res.text());
    assert!(
        gradient_db::triggers::of_task(&conn, task_id())
            .await
            .unwrap()
            .is_empty()
    );
    s.db.finish().await;
}

#[tokio::test]
async fn a_nix_channel_trigger_is_refused_until_the_project_enables_nix_channels() {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, IntoActiveModel};
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    let conn = s.db.connection();
    gradient_db::rows::insert::<task::Entity, _>(&conn, rows::task())
        .await
        .unwrap();
    let create = || {
        s.server
            .post("/api/v1/tasks/test-project/test-task/triggers")
            .add_header("authorization", &s.auth)
            .json(&json!({
                "config": { "type": "nix_channel_polling", "interval_secs": 3600, "branch": "main" }
            }))
    };

    create()
        .await
        .assert_status(axum::http::StatusCode::CONFLICT);
    assert!(
        gradient_db::triggers::of_task(&conn, task_id())
            .await
            .unwrap()
            .is_empty()
    );

    let mut project = rows::project().into_active_model();
    project.enable_nix_channels = Set(true);
    project.update(&conn).await.unwrap();
    create().await.assert_status_success();
    assert_eq!(
        gradient_db::triggers::of_task(&conn, task_id())
            .await
            .unwrap()
            .iter()
            .map(|t| t.trigger_type)
            .collect::<Vec<_>>(),
        vec![TriggerType::NixChannelPolling]
    );
    s.db.finish().await;
}

#[tokio::test]
async fn the_repository_check_refuses_invalid_urls_and_view_members() {
    let admin = seeded(BASE_ROLE_ADMIN_ID).await;
    admin
        .server
        .post("/api/v1/projects/test-project/repository-check")
        .add_header("authorization", &admin.auth)
        .json(&json!({ "repository": "not a url" }))
        .await
        .assert_status_bad_request();
    admin.db.finish().await;

    let viewer = seeded(BASE_ROLE_VIEW_ID).await;
    let res = viewer
        .server
        .post("/api/v1/projects/test-project/repository-check")
        .add_header("authorization", &viewer.auth)
        .json(&json!({ "repository": "https://gitea.example.com/acme/app.git" }))
        .await;
    assert!(res.status_code().is_client_error());
    assert_ne!(res.status_code(), 400);
    viewer.db.finish().await;
}

#[tokio::test]
async fn the_task_names_the_branches_of_its_active_triggers_and_its_next_poll() {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    s.server
        .put("/api/v1/tasks/test-project")
        .add_header("authorization", &s.auth)
        .json(&new_task(Some(json!([
            { "type": "polling", "interval_secs": 120, "branch": "release" },
            { "type": "time", "cron": "0 3 * * *" },
        ]))))
        .await
        .assert_status_ok();

    let res = s
        .server
        .get("/api/v1/tasks/test-project/app")
        .add_header("authorization", &s.auth)
        .await;

    res.assert_status_ok();
    let body = res.json::<Value>();
    assert_eq!(body["message"]["branches"], json!([null, "release"]));
    assert!(body["message"]["next_polling_trigger_check_at"].is_string());

    let list = s
        .server
        .get("/api/v1/tasks/test-project")
        .add_header("authorization", &s.auth)
        .await;
    list.assert_status_ok();
    assert_eq!(
        list.json::<Value>()["message"]["items"][0]["branches"],
        json!([null, "release"])
    );

    let details = s
        .server
        .get("/api/v1/tasks/test-project/app/details")
        .add_header("authorization", &s.auth)
        .await;
    details.assert_status_ok();
    let details = details.json::<Value>();
    assert_eq!(details["message"]["branches"], json!([null, "release"]));
    assert!(details["message"]["next_polling_trigger_check_at"].is_string());
    s.db.finish().await;
}

#[tokio::test]
async fn creating_a_channel_task_without_channel_branch_is_refused() {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    let mut body = new_task(None);
    body["kind"] = json!("build_and_publish_channel");
    body["channel_branch"] = json!("  ");

    let res = s
        .server
        .put("/api/v1/tasks/test-project")
        .add_header("authorization", &s.auth)
        .json(&body)
        .await;

    res.assert_status_bad_request();
    assert!(s.db.rows::<task::Entity>().await.is_empty());
    s.db.finish().await;
}

#[tokio::test]
async fn a_channel_task_reports_its_branch_until_patched_back_to_build_only() {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    let mut body = new_task(None);
    body["kind"] = json!("build_and_publish_channel");
    body["channel_branch"] = json!(" stable ");
    s.server
        .put("/api/v1/tasks/test-project")
        .add_header("authorization", &s.auth)
        .json(&body)
        .await
        .assert_status_ok();

    let task = s
        .server
        .get("/api/v1/tasks/test-project/app")
        .add_header("authorization", &s.auth)
        .await
        .json::<Value>();
    let details = s
        .server
        .get("/api/v1/tasks/test-project/app/details")
        .add_header("authorization", &s.auth)
        .await
        .json::<Value>();
    s.server
        .patch("/api/v1/tasks/test-project/app")
        .add_header("authorization", &s.auth)
        .json(&json!({ "kind": "build_only" }))
        .await
        .assert_status_ok();
    let switching_back_without_branch = s
        .server
        .patch("/api/v1/tasks/test-project/app")
        .add_header("authorization", &s.auth)
        .json(&json!({ "kind": "build_and_publish_channel" }))
        .await;

    assert_eq!(task["message"]["kind"], "build_and_publish_channel");
    assert_eq!(task["message"]["channel_branch"], "stable");
    assert_eq!(details["message"]["kind"], "build_and_publish_channel");
    assert_eq!(details["message"]["channel_branch"], "stable");
    switching_back_without_branch.assert_status_bad_request();
    let stored = s.db.rows::<task::Entity>().await.remove(0);
    assert_eq!(stored.kind, TaskKind::BuildOnly);
    assert_eq!(stored.channel_branch, None);
    s.db.finish().await;
}

#[tokio::test]
async fn duplicating_a_channel_task_publishes_the_requested_branch() {
    let s = seeded(BASE_ROLE_ADMIN_ID).await;
    gradient_db::rows::insert::<task::Entity, _>(
        &s.db.connection(),
        task::Model {
            kind: TaskKind::BuildAndPublishChannel,
            channel_branch: Some("main".into()),
            ..rows::task()
        },
    )
    .await
    .unwrap();

    let res = s
        .server
        .post("/api/v1/tasks/test-project/test-task/duplicate")
        .add_header("authorization", &s.auth)
        .json(&json!({ "name": "stable", "display_name": "Stable", "branch": "release-25.11" }))
        .await;

    res.assert_status_ok();
    let copy_id: TaskId = res.json::<Value>()["message"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let copy = s.db.find::<task::Entity>(copy_id).await.unwrap();
    assert_eq!(copy.kind, TaskKind::BuildAndPublishChannel);
    assert_eq!(copy.channel_branch.as_deref(), Some("release-25.11"));
    s.db.finish().await;
}
