/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

use axum::http::StatusCode;
use axum_test::{TestResponse, TestServer};
use gradient_ci::actions::encrypt_secret_with_file;
use gradient_entity::{
    api, api_key_project_cache_permission, git_host_connection, project_git_repository,
    project_user, role, task, task_trigger, user,
};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::{project_id, task_id, user_id};
use gradient_fixtures::{rows, test_date};
use gradient_test_support::git_daemon_and_fork_repository_fixtures::{
    GitDaemonProcessGuard, start_git_daemon_on_free_loopback_port_serving_base_directory,
};
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::GitHostType;
use gradient_types::ids::*;
use gradient_types::permissions::{Permission, PermissionMask, is_builtin_role};
use gradient_types::triggers::TriggerType;
use gradient_web::authorization::hash_api_key;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::time::{Duration, Instant};

const REPOSITORIES: &str = "/api/v1/projects/test-project/task-repositories";
const WEBHOOK_SECRET: &str = "webhook-secret-plaintext";
const TWO_TASKS: &str = r#"
[tasks.main]
display_name = "Main branch"
wildcard = ["packages.x86_64-linux.*"]
[[tasks.main.triggers]]
type = "polling"

[tasks.pr]
[[tasks.pr.triggers]]
type = "reporter_pull_request"
"#;

struct ListedRepoTestSetup {
    db: TestDatabase,
    server: TestServer,
    auth: String,
    url: String,
    repository: git2::Repository,
    connection: GitHostConnectionId,
    _served: tempfile::TempDir,
    _daemon: GitDaemonProcessGuard,
}

async fn create_member_with_gradient_toml(
    member_role: role::Model,
    contents: &str,
) -> ListedRepoTestSetup {
    let db = TestDatabase::create().await;
    let conn = db.connection();
    let session = SessionId::now_v7();
    gradient_db::rows::insert::<user::Entity, _>(&conn, rows::user())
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
    let mut roles = vec![rows::admin_role(), rows::write_role(), rows::view_role()];
    if !is_builtin_role(member_role.id) {
        roles.push(member_role.clone());
    }
    for role in roles {
        gradient_db::rows::insert::<role::Entity, _>(&conn, role)
            .await
            .unwrap();
    }
    gradient_db::rows::insert::<project_user::Entity, _>(
        &conn,
        rows::project_member(member_role.id),
    )
    .await
    .unwrap();

    let served = tempfile::tempdir().unwrap();
    let crypt = served.path().join("crypt-secret");
    std::fs::write(&crypt, "this-is-a-32-byte-crypt-key!!!!").unwrap();
    let crypt = crypt.to_string_lossy().into_owned();
    let connection = gradient_db::rows::insert::<git_host_connection::Entity, _>(
        &conn,
        git_host_connection::Model {
            id: GitHostConnectionId::now_v7(),
            project: Some(project_id()),
            name: "gitea".into(),
            display_name: "Gitea".into(),
            git_host_type: GitHostType::Gitea,
            base_url: Some("http://127.0.0.1".into()),
            secret: Some(encrypt_secret_with_file(&crypt, WEBHOOK_SECRET).unwrap()),
            receives_events: true,
            created_by: Some(user_id()),
            created_at: test_date(),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .id;

    let directory = served.path().join("test-org/web");
    let repository = git2::Repository::init(&directory).unwrap();
    repository.set_head("refs/heads/main").unwrap();
    let (daemon, daemon_url) =
        start_git_daemon_on_free_loopback_port_serving_base_directory(served.path());
    let server = TestState::new()
        .web_db(conn.clone())
        .worker_db(conn)
        .cli(|cli| cli.secrets.crypt_file = crypt)
        .server();
    let setup = ListedRepoTestSetup {
        db,
        server,
        auth: bearer(session),
        url: format!("{daemon_url}/test-org/web"),
        repository,
        connection,
        _served: served,
        _daemon: daemon,
    };
    setup.commit_gradient_toml(contents);
    setup
}

impl ListedRepoTestSetup {
    fn commit_gradient_toml(&self, contents: &str) -> String {
        let author = git2::Signature::now("Test User", "test@example.invalid").unwrap();
        let mut tree = self.repository.treebuilder(None).unwrap();
        tree.insert(
            "gradient.toml",
            self.repository.blob(contents.as_bytes()).unwrap(),
            0o100_644,
        )
        .unwrap();
        let tree = self.repository.find_tree(tree.write().unwrap()).unwrap();
        let parent = self
            .repository
            .head()
            .ok()
            .map(|head| head.peel_to_commit().unwrap());
        self.repository
            .commit(
                Some("HEAD"),
                &author,
                &author,
                "change tasks",
                &tree,
                &parent.iter().collect::<Vec<_>>(),
            )
            .unwrap()
            .to_string()
    }

    async fn send(&self, method: axum::http::Method, path: &str, body: Value) -> TestResponse {
        self.server
            .method(method, path)
            .add_header("authorization", self.auth.clone())
            .json(&body)
            .await
    }

    async fn add_repository(&self, connection: Option<GitHostConnectionId>) -> TestResponse {
        self.send(
            axum::http::Method::POST,
            REPOSITORIES,
            json!({ "repository": self.url, "git_host_connection": connection }),
        )
        .await
    }

    async fn start_manual_sync(&self) -> TestResponse {
        let id = self.db.rows::<project_git_repository::Entity>().await[0].id;
        self.send(
            axum::http::Method::POST,
            &format!("{REPOSITORIES}/{id}/sync"),
            json!({}),
        )
        .await
    }

    async fn load_task_by_name(&self, name: &str) -> Option<task::Model> {
        self.db
            .rows::<task::Entity>()
            .await
            .into_iter()
            .find(|task| task.name == name)
    }

    async fn send_push_and_wait_for_sync(&self, branch: &str) -> project_git_repository::Model {
        self.db
            .execute("UPDATE project_git_repository SET gradient_sync_finished_at = NULL")
            .await;
        let body = json!({
            "ref": format!("refs/heads/{branch}"),
            "after": self.repository.head().unwrap().target().unwrap().to_string(),
            "repository": {
                "clone_url": self.url,
                "ssh_url": self.url,
                "default_branch": "main",
            },
        })
        .to_string();
        let mut mac = Hmac::<Sha256>::new_from_slice(WEBHOOK_SECRET.as_bytes()).unwrap();
        mac.update(body.as_bytes());
        self.server
            .post(&format!("/api/v1/hooks/{}", self.connection))
            .add_header("X-Gitea-Event", "push")
            .add_header(
                "X-Gitea-Signature",
                hex::encode(mac.finalize().into_bytes()),
            )
            .bytes(body.into_bytes().into())
            .await
            .assert_status_ok();
        self.wait_for_finished_sync(Duration::from_secs(if branch == "main" { 20 } else { 1 }))
            .await
    }

    async fn wait_for_finished_sync(
        &self,
        longest_wait: Duration,
    ) -> project_git_repository::Model {
        let deadline = Instant::now() + longest_wait;
        loop {
            let row = self
                .db
                .rows::<project_git_repository::Entity>()
                .await
                .remove(0);
            if row.gradient_sync_finished_at.is_some() || Instant::now() > deadline {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

fn custom_role(permission: PermissionMask) -> role::Model {
    role::Model {
        id: RoleId::now_v7(),
        name: "custom".into(),
        permission,
        ..Default::default()
    }
}

fn error_message(response: &TestResponse) -> String {
    response.json::<Value>()["message"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn adding_a_repository_creates_every_task_of_the_file_with_the_repository_name_in_front() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;

    let response = s.add_repository(None).await;

    response.assert_status_ok();
    let added = response.json::<Value>()["message"].clone();
    assert_eq!(added["last_sync_error"], Value::Null, "{added}");
    assert_eq!(added["sync_on_push"], true);
    assert_eq!(added["git_host_connection_display_name"], "Gitea");
    assert_eq!(added["last_sync_failed"], false);
    assert_eq!(
        added["tasks"],
        json!([
            { "name": "web-main", "display_name": "Main branch", "active": true },
            { "name": "web-pr", "display_name": "web-pr", "active": true },
        ])
    );
    let main = s.load_task_by_name("web-main").await.unwrap();
    assert_eq!(main.repository, s.url);
    assert_eq!(main.wildcard, "packages.x86_64-linux.*");
    assert!(!main.managed);
    assert!(!main.exec_enabled);
    let pr = s.load_task_by_name("web-pr").await.unwrap();
    let triggers: Vec<_> =
        s.db.rows::<task_trigger::Entity>()
            .await
            .into_iter()
            .map(|trigger| (trigger.task, trigger.trigger_type, trigger.is_default))
            .collect();
    assert_eq!(triggers.len(), 2);
    assert!(triggers.contains(&(main.id, TriggerType::Polling, true)));
    assert!(triggers.contains(&(pr.id, TriggerType::ReporterPullRequest, true)));
    let events: Vec<String> =
        s.db.rows::<gradient_entity::audit_log::Entity>()
            .await
            .into_iter()
            .map(|row| row.event)
            .collect();
    assert_eq!(
        events
            .iter()
            .filter(|event| *event == "task.create")
            .count(),
        2,
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("project.task_repository.")),
        "{events:?}"
    );
    s.db.finish().await;
}

#[tokio::test]
async fn a_name_conflict_changes_no_task_and_names_the_existing_task() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    gradient_db::rows::insert::<task::Entity, _>(
        &s.db.connection(),
        task::Model {
            name: "web-pr".into(),
            ..rows::task()
        },
    )
    .await
    .unwrap();

    let added = s.add_repository(None).await;
    let synced = s.start_manual_sync().await;

    added.assert_status_ok();
    let shown = added.json::<Value>()["message"]["last_sync_error"].clone();
    assert!(shown.as_str().unwrap().contains("web-pr"), "{shown}");
    synced.assert_status_conflict();
    assert!(error_message(&synced).contains("web-pr"));
    let tasks = s.db.rows::<task::Entity>().await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, task_id());
    assert_eq!(tasks[0].source_repository, None);
    assert_eq!(tasks[0].repository, rows::task().repository);
    s.db.finish().await;
}

#[tokio::test]
async fn a_sync_updates_deactivates_and_reactivates_tasks_and_keeps_settings_made_by_people() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    s.add_repository(None).await.assert_status_ok();
    let original = s.load_task_by_name("web-pr").await.unwrap();
    s.db.execute("UPDATE task SET exec_enabled = true, keep_evaluations = 7")
        .await;

    let commit = s.commit_gradient_toml(
        "[tasks.main]\nwildcard = [\"checks.x86_64-linux.*\"]\nauto_learn_wildcards = [\"checks.**\"]\nenable_compile_cache = true\n\
         [[tasks.main.skip_path_rules]]\nattributes = [\"checks.**\"]\npath = \"docs\"\nrule = \"ignore_path_changes\"\n",
    );
    let shorter = s.start_manual_sync().await;
    let main = s.load_task_by_name("web-main").await.unwrap();
    let removed = s.load_task_by_name("web-pr").await.unwrap();
    s.commit_gradient_toml(TWO_TASKS);
    let restored = s.start_manual_sync().await;
    let unchanged = s.start_manual_sync().await;

    shorter.assert_status_ok();
    assert_eq!(
        shorter.json::<Value>()["message"],
        json!({
            "commit_hash": commit,
            "created_tasks": [],
            "updated_tasks": ["web-main"],
            "deactivated_tasks": ["web-pr"],
        })
    );
    assert_eq!(main.wildcard, "checks.x86_64-linux.*");
    assert!(original.auto_learn_wildcards.is_empty());
    assert_eq!(main.auto_learn_wildcards, ["checks.**"]);
    assert!(!original.enable_compile_cache);
    assert!(main.enable_compile_cache);
    assert_eq!(main.skip_path_rules.0[0].path, "docs");
    assert!(main.exec_enabled);
    assert_eq!(main.keep_evaluations, 7);
    assert!(!removed.active);
    assert_eq!(removed.id, original.id);
    restored.assert_status_ok();
    let reactivated = s.load_task_by_name("web-pr").await.unwrap();
    assert!(reactivated.active);
    assert_eq!(reactivated.id, original.id);
    assert_eq!(
        unchanged.json::<Value>()["message"]["updated_tasks"],
        json!([])
    );
    s.db.finish().await;
}

#[tokio::test]
async fn a_broken_or_missing_file_leaves_the_tasks_and_reports_the_reason() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    s.add_repository(None).await.assert_status_ok();
    let before = s.db.rows::<task::Entity>().await;

    let commit =
        s.commit_gradient_toml("[tasks.main]\nrepository = \"https://example.com/other\"\n");
    let response = s.start_manual_sync().await;

    response.assert_status_conflict();
    let message = error_message(&response);
    assert!(message.contains("unknown field `repository`"), "{message}");
    let after = s.db.rows::<task::Entity>().await;
    assert_eq!(before.len(), after.len());
    assert!(after.iter().all(|task| task.active));
    let row =
        s.db.rows::<project_git_repository::Entity>()
            .await
            .remove(0);
    assert!(row.last_sync_error.unwrap().contains("repository"));
    assert!(row.last_applied_commit_hash.is_some());
    assert_eq!(row.last_failed_commit_hash, Some(commit));
    s.db.finish().await;
}

#[tokio::test]
async fn a_connection_change_reaches_every_task_although_the_file_is_broken() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    s.add_repository(None).await.assert_status_ok();
    s.commit_gradient_toml("[tasks.main]\n");
    s.start_manual_sync().await.assert_status_ok();
    s.commit_gradient_toml("[tasks.main");
    s.db.execute("UPDATE git_host_connection SET reports_status = true")
        .await;
    let id = s.db.rows::<project_git_repository::Entity>().await[0].id;

    for (connection, reports_status) in [(None, false), (Some(s.connection), true)] {
        let response = s
            .send(
                axum::http::Method::PATCH,
                &format!("{REPOSITORIES}/{id}"),
                json!({ "git_host_connection": connection }),
            )
            .await;

        response.assert_status_ok();
        assert!(response.json::<Value>()["message"]["last_sync_error"].is_string());
        let tasks = s.db.rows::<task::Entity>().await;
        assert_eq!(tasks.iter().filter(|task| task.active).count(), 1);
        assert_eq!(tasks.len(), 2);
        for task in tasks {
            assert_eq!(
                (task.git_host_connection, task.report_status),
                (connection, reports_status)
            );
        }
    }
    s.db.finish().await;
}

#[tokio::test]
async fn webhook_only_tasks_poll_while_the_repository_receives_no_events() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    s.add_repository(None).await.assert_status_ok();
    let id = s.db.rows::<project_git_repository::Entity>().await[0].id;
    let trigger_types_of_pr_task = async || {
        let pr = s.load_task_by_name("web-pr").await.unwrap().id;
        let mut triggers = s.db.rows::<task_trigger::Entity>().await;
        triggers.retain(|trigger| trigger.task == pr && trigger.active);
        triggers.sort_by_key(|trigger| trigger.id);
        triggers
            .into_iter()
            .map(|trigger| trigger.trigger_type)
            .collect::<Vec<_>>()
    };
    let with_polling = vec![TriggerType::ReporterPullRequest, TriggerType::Polling];

    for (connection, expected) in [
        (None, with_polling.clone()),
        (Some(s.connection), vec![TriggerType::ReporterPullRequest]),
    ] {
        let response = s
            .send(
                axum::http::Method::PATCH,
                &format!("{REPOSITORIES}/{id}"),
                json!({ "git_host_connection": connection }),
            )
            .await;
        response.assert_status_ok();
        assert_eq!(
            response.json::<Value>()["message"]["last_sync_error"],
            Value::Null
        );
        assert_eq!(trigger_types_of_pr_task().await, expected);

        s.start_manual_sync().await.assert_status_ok();
        assert_eq!(trigger_types_of_pr_task().await, expected);
    }

    for (receives_events, expected) in [
        (false, with_polling.clone()),
        (true, vec![TriggerType::ReporterPullRequest]),
    ] {
        s.db.execute("UPDATE project_git_repository SET gradient_sync_finished_at = NULL")
            .await;
        s.send(
            axum::http::Method::PATCH,
            &format!(
                "/api/v1/projects/test-project/git-host-connections/{}",
                s.connection
            ),
            json!({
                "receives_events": receives_events,
                "reports_status": true,
                "access_token": "token",
            }),
        )
        .await
        .assert_status_ok();
        if receives_events {
            s.wait_for_finished_sync(Duration::from_secs(20)).await;
        }
        assert_eq!(trigger_types_of_pr_task().await, expected);
    }

    for (table, column, blocked, expected) in [
        (
            "project_git_repository",
            "github_app_has_no_access",
            true,
            with_polling.clone(),
        ),
        (
            "git_host_connection",
            "installation_suspended",
            true,
            with_polling.clone(),
        ),
        (
            "project_git_repository",
            "github_app_has_no_access",
            false,
            with_polling,
        ),
        (
            "git_host_connection",
            "installation_suspended",
            false,
            vec![TriggerType::ReporterPullRequest],
        ),
    ] {
        s.db.execute(&format!("UPDATE {table} SET {column} = {blocked}"))
            .await;
        let receives_events = !expected.contains(&TriggerType::Polling);
        s.start_manual_sync().await.assert_status_ok();
        assert_eq!(trigger_types_of_pr_task().await, expected);
        let listed = s
            .send(axum::http::Method::GET, REPOSITORIES, Value::Null)
            .await
            .json::<Value>();
        assert_eq!(listed["message"][0]["sync_on_push"], json!(receives_events));
    }
    s.db.finish().await;
}

#[tokio::test]
async fn a_repository_needs_a_name_that_no_other_listed_repository_has() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    s.add_repository(None).await.assert_status_ok();

    let same = s.add_repository(None).await;
    let same_name = s
        .send(
            axum::http::Method::POST,
            REPOSITORIES,
            json!({ "repository": "https://git.example.com/other-org/web.git" }),
        )
        .await;

    same.assert_status_conflict();
    assert!(error_message(&same).contains("already in this project"));
    same_name.assert_status_conflict();
    assert!(error_message(&same_name).contains("`web`"));
    s.db.finish().await;
}

#[tokio::test]
async fn every_change_needs_all_three_task_permissions() {
    let all = [
        Permission::CreateTask,
        Permission::EditTask,
        Permission::ManageTriggers,
    ];
    for missing in all {
        let mask = all
            .into_iter()
            .filter(|permission| *permission != missing)
            .fold(Permission::ViewProject.bit(), |mask, permission| {
                mask | permission.bit()
            });
        let s = create_member_with_gradient_toml(custom_role(mask), TWO_TASKS).await;
        s.add_repository(None).await.assert_status_forbidden();
        assert!(
            s.db.rows::<project_git_repository::Entity>()
                .await
                .is_empty()
        );
        let entry = gradient_db::project_git_repository::insert(
            &s.db.connection(),
            project_id(),
            &s.url,
            None,
            false,
            Some(user_id()),
        )
        .await
        .unwrap();
        let path = format!("{REPOSITORIES}/{}", entry.id);

        s.start_manual_sync().await.assert_status_forbidden();
        s.send(
            axum::http::Method::PATCH,
            &path,
            json!({ "git_host_connection": s.connection }),
        )
        .await
        .assert_status_forbidden();
        s.send(axum::http::Method::DELETE, &path, json!({}))
            .await
            .assert_status_forbidden();

        assert!(s.db.rows::<task::Entity>().await.is_empty());
        assert_eq!(s.db.rows::<project_git_repository::Entity>().await.len(), 1);
        s.db.finish().await;
    }
}

#[tokio::test]
async fn an_api_key_limits_the_sync_of_its_owner() {
    let mut s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    let secret = "k".repeat(64);
    let conn = s.db.connection();
    let key = gradient_db::rows::insert::<api::Entity, _>(
        &conn,
        api::Model {
            id: ApiId::now_v7(),
            owned_by: Some(user_id()),
            name: "limited".into(),
            key: hash_api_key(&secret),
            last_used_at: gradient_types::now(),
            created_at: gradient_types::now(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    gradient_db::rows::insert::<api_key_project_cache_permission::Entity, _>(
        &conn,
        api_key_project_cache_permission::Model {
            id: ApiKeyProjectCachePermissionId::now_v7(),
            api: key.id,
            project: Some(project_id()),
            cache: None,
            permission: Permission::ViewProject.bit()
                | Permission::CreateTask.bit()
                | Permission::EditTask.bit(),
        },
    )
    .await
    .unwrap();
    s.auth = format!("Bearer GRAD{secret}");

    s.add_repository(None).await.assert_status_forbidden();

    assert!(s.db.rows::<task::Entity>().await.is_empty());
    s.db.finish().await;
}

#[tokio::test]
async fn members_without_the_edit_permission_see_that_a_sync_failed_but_not_the_reason() {
    let s =
        create_member_with_gradient_toml(rows::admin_role(), "[tasks.main]\nsecret = 1\n").await;
    s.add_repository(None).await.assert_status_ok();
    let list = async || {
        s.send(axum::http::Method::GET, REPOSITORIES, json!({}))
            .await
            .json::<Value>()["message"][0]
            .clone()
    };

    let editor = list().await;
    s.db.execute(&format!(
        "UPDATE project_user SET role = '{}'",
        gradient_types::consts::BASE_ROLE_VIEW_ID
    ))
    .await;
    let viewer = list().await;

    let shown = editor["last_sync_error"].as_str().unwrap();
    assert!(shown.contains("secret"), "{editor}");
    assert_eq!(viewer["last_sync_error"], Value::Null);
    assert_eq!(viewer["last_sync_failed"], true);
    s.db.finish().await;
}

#[tokio::test]
async fn a_push_to_the_default_branch_updates_the_tasks() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    let added = s.add_repository(Some(s.connection)).await;
    added.assert_status_ok();
    assert_eq!(added.json::<Value>()["message"]["sync_on_push"], true);
    let commit = s.commit_gradient_toml("[tasks.main]\n[tasks.release]\n");

    let other_branch = s.send_push_and_wait_for_sync("feature").await;
    let before = s.load_task_by_name("web-release").await;
    let synced = s.send_push_and_wait_for_sync("main").await;

    assert_eq!(other_branch.gradient_sync_finished_at, None);
    assert_eq!(before, None);
    assert_eq!(synced.last_sync_error, None);
    assert_eq!(synced.last_applied_commit_hash, Some(commit));
    let release = s.load_task_by_name("web-release").await.unwrap();
    assert_eq!(release.git_host_connection, Some(s.connection));
    assert_eq!(release.created_by, Some(user_id()));
    assert!(!s.load_task_by_name("web-pr").await.unwrap().active);
    s.db.finish().await;
}

#[tokio::test]
async fn a_push_ends_a_block_that_the_git_host_never_reported_as_over() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    s.add_repository(Some(s.connection))
        .await
        .assert_status_ok();
    s.db.execute("UPDATE git_host_connection SET installation_suspended = true")
        .await;
    s.db.execute("UPDATE project_git_repository SET github_app_has_no_access = true")
        .await;
    s.start_manual_sync().await.assert_status_ok();
    let pr_task = s.load_task_by_name("web-pr").await.unwrap().id;
    let pr_task_polls = async || {
        s.db.rows::<task_trigger::Entity>()
            .await
            .into_iter()
            .any(|trigger| {
                trigger.task == pr_task
                    && trigger.active
                    && trigger.trigger_type == TriggerType::Polling
            })
    };
    assert!(pr_task_polls().await);

    let synced = s.send_push_and_wait_for_sync("main").await;

    assert_eq!(synced.last_sync_error, None);
    assert!(!synced.github_app_has_no_access);
    let connections = s.db.rows::<git_host_connection::Entity>().await;
    assert!(!connections[0].installation_suspended);
    assert!(!pr_task_polls().await);
    s.db.finish().await;
}

#[tokio::test]
async fn a_push_changes_nothing_when_the_adding_account_lost_its_permissions() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    s.add_repository(Some(s.connection))
        .await
        .assert_status_ok();
    s.commit_gradient_toml("[tasks.added]\n");
    let steps = [
        (
            format!(
                "UPDATE project_user SET role = '{}'",
                gradient_types::consts::BASE_ROLE_VIEW_ID
            ),
            "`createTask`",
        ),
        (
            "UPDATE \"user\" SET active = false".to_owned(),
            "is inactive",
        ),
        (
            "UPDATE project_git_repository SET created_by = NULL".to_owned(),
            "disappeared",
        ),
    ];

    for (change, reason) in steps {
        s.db.execute(&change).await;
        let row = s.send_push_and_wait_for_sync("main").await;
        let error = row.last_sync_error.unwrap();
        assert!(error.contains(reason), "{error}");
        assert_eq!(s.load_task_by_name("web-added").await, None);
        assert!(s.load_task_by_name("web-main").await.unwrap().active);
    }
    s.db.finish().await;
}

#[tokio::test]
async fn a_manual_sync_replaces_only_an_account_that_can_not_update_tasks_anymore() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    s.add_repository(Some(s.connection))
        .await
        .assert_status_ok();
    let conn = s.db.connection();
    let colleague = UserId::now_v7();
    gradient_db::rows::insert::<user::Entity, _>(
        &conn,
        user::Model {
            id: colleague,
            username: "colleague".into(),
            email: "colleague@example.invalid".into(),
            ..rows::user()
        },
    )
    .await
    .unwrap();
    gradient_db::rows::insert::<project_user::Entity, _>(
        &conn,
        project_user::Model {
            id: ProjectUserId::now_v7(),
            user: colleague,
            ..rows::project_member(rows::admin_role().id)
        },
    )
    .await
    .unwrap();
    let steps = [
        (String::new(), colleague),
        (
            format!(
                "UPDATE project_user SET role = '{}' WHERE \"user\" = '{colleague}'",
                gradient_types::consts::BASE_ROLE_VIEW_ID
            ),
            user_id(),
        ),
        (
            format!("UPDATE \"user\" SET active = false WHERE id = '{colleague}'"),
            user_id(),
        ),
        (
            format!("DELETE FROM \"user\" WHERE id = '{colleague}'"),
            user_id(),
        ),
    ];
    for (change, expected) in steps {
        s.db.execute(&format!(
            "UPDATE project_git_repository SET created_by = '{colleague}'; {change}"
        ))
        .await;
        s.start_manual_sync().await.assert_status_ok();
        let row =
            s.db.rows::<project_git_repository::Entity>()
                .await
                .remove(0);
        assert_eq!(row.created_by, Some(expected), "{change}");
    }

    s.commit_gradient_toml("[tasks.added]\n");
    let synced = s.send_push_and_wait_for_sync("main").await;

    assert_eq!(synced.created_by, Some(user_id()));
    assert_eq!(synced.last_sync_error, None);
    assert!(s.load_task_by_name("web-added").await.is_some());
    s.db.finish().await;
}

#[tokio::test]
async fn settings_from_the_file_are_locked_and_other_settings_stay_editable() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    s.add_repository(None).await.assert_status_ok();
    let task = "/api/v1/tasks/test-project/web-main";
    let before = s.load_task_by_name("web-main").await.unwrap();
    let trigger =
        s.db.rows::<task_trigger::Entity>()
            .await
            .into_iter()
            .find(|trigger| trigger.task == before.id)
            .unwrap()
            .id;
    use axum::http::Method;
    let refused = [
        (Method::PATCH, String::new(), json!({ "name": "other" })),
        (Method::PATCH, String::new(), json!({ "wildcard": "*" })),
        (
            Method::PATCH,
            String::new(),
            json!({ "auto_learn_wildcards": ["checks.*"] }),
        ),
        (
            Method::PATCH,
            String::new(),
            json!({ "skip_path_rules": [{ "attributes": ["checks.**"], "path": "docs", "rule": "ignore_path_changes" }] }),
        ),
        (
            Method::PATCH,
            String::new(),
            json!({ "enable_compile_cache": true }),
        ),
        (
            Method::PATCH,
            String::new(),
            json!({ "display_name": "Other" }),
        ),
        (
            Method::PATCH,
            String::new(),
            json!({ "repository": "https://git.example.com/a/b" }),
        ),
        (Method::DELETE, String::new(), json!({})),
        (Method::DELETE, "/active".into(), json!({})),
        (
            Method::PATCH,
            "/repository".into(),
            json!({ "git_host_connection": null }),
        ),
        (
            Method::POST,
            "/triggers".into(),
            json!({ "config": { "type": "polling", "interval_secs": 600 } }),
        ),
        (Method::DELETE, format!("/triggers/{trigger}"), json!({})),
    ];

    for (method, path, body) in refused {
        let response = s.send(method.clone(), &format!("{task}{path}"), body).await;
        assert_eq!(
            response.status_code(),
            StatusCode::CONFLICT,
            "{method} {path}: {}",
            response.text()
        );
        assert!(
            error_message(&response).contains("gradient.toml"),
            "{method} {path}: {}",
            response.text()
        );
    }
    for (method, path, body, advice) in [
        (
            Method::PATCH,
            "",
            json!({ "repository": "https://git.example.com/a/b" }),
            "Self-Managed Repositories",
        ),
        (
            Method::DELETE,
            "/active",
            json!({}),
            "Add the task to the file",
        ),
    ] {
        let response = s.send(method, &format!("{task}{path}"), body).await;
        assert!(
            error_message(&response).contains(advice),
            "{}",
            response.text()
        );
    }
    assert_eq!(s.load_task_by_name("web-main").await.unwrap(), before);

    s.send(
        Method::PATCH,
        task,
        json!({ "display_name": "Main branch", "keep_evaluations": 5 }),
    )
    .await
    .assert_status_ok();
    let details = s.send(Method::GET, task, json!({})).await.json::<Value>();
    assert!(details["message"]["source_repository"].is_string());
    assert_eq!(
        s.load_task_by_name("web-main")
            .await
            .unwrap()
            .keep_evaluations,
        5
    );
    s.db.finish().await;
}

#[tokio::test]
async fn a_task_removed_from_the_file_can_be_deleted() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    s.add_repository(None).await.assert_status_ok();
    s.commit_gradient_toml("[tasks.main]\n");
    s.start_manual_sync().await.assert_status_ok();

    let enabled = s
        .send(
            axum::http::Method::POST,
            "/api/v1/tasks/test-project/web-pr/active",
            json!({}),
        )
        .await;
    let deleted = s
        .send(
            axum::http::Method::DELETE,
            "/api/v1/tasks/test-project/web-pr",
            json!({}),
        )
        .await;

    enabled.assert_status_conflict();
    deleted.assert_status_ok();
    s.db.finish().await;
}

#[tokio::test]
async fn removing_the_repository_keeps_its_tasks_and_makes_them_editable() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    let id = s.add_repository(None).await.json::<Value>()["message"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    s.send(
        axum::http::Method::DELETE,
        &format!("{REPOSITORIES}/{id}"),
        json!({}),
    )
    .await
    .assert_status_ok();
    s.send(
        axum::http::Method::PATCH,
        "/api/v1/tasks/test-project/web-main",
        json!({ "wildcard": "checks.*" }),
    )
    .await
    .assert_status_ok();

    let tasks = s.db.rows::<task::Entity>().await;
    assert_eq!(tasks.len(), 2);
    assert!(
        tasks
            .iter()
            .all(|task| task.active && task.source_repository.is_none())
    );
    s.db.finish().await;
}

#[tokio::test]
async fn an_entry_of_the_state_file_can_only_be_synced() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    let entry = gradient_db::project_git_repository::insert(
        &s.db.connection(),
        project_id(),
        &s.url,
        None,
        true,
        None,
    )
    .await
    .unwrap();
    let path = format!("{REPOSITORIES}/{}", entry.id);

    let changed = s
        .send(
            axum::http::Method::PATCH,
            &path,
            json!({ "git_host_connection": s.connection }),
        )
        .await;
    let removed = s.send(axum::http::Method::DELETE, &path, json!({})).await;

    changed.assert_status_conflict();
    removed.assert_status_conflict();
    assert!(error_message(&removed).contains("state file"));
    s.start_manual_sync().await.assert_status_ok();
    assert_eq!(s.db.rows::<task::Entity>().await.len(), 2);
    s.db.finish().await;
}

#[tokio::test]
async fn an_entry_from_the_ui_in_a_project_of_the_state_file_can_be_removed_but_not_synced() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    let id = s.add_repository(Some(s.connection)).await.json::<Value>()["message"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    s.db.execute("UPDATE project SET managed = true").await;
    s.commit_gradient_toml("[tasks.main]\ndescription = \"changed\"\n");

    let synced = s.start_manual_sync().await;
    let after_push = s.send_push_and_wait_for_sync("main").await;
    let removed = s
        .send(
            axum::http::Method::DELETE,
            &format!("{REPOSITORIES}/{id}"),
            json!({}),
        )
        .await;

    synced.assert_status_conflict();
    assert!(error_message(&synced).contains("state file"));
    assert!(after_push.last_sync_error.unwrap().contains("state file"));
    removed.assert_status_ok();
    let tasks = s.db.rows::<task::Entity>().await;
    assert_eq!(tasks.len(), 2);
    assert!(
        tasks
            .iter()
            .all(|task| task.active && task.description != "changed")
    );
    s.db.finish().await;
}

#[tokio::test]
async fn two_repositories_with_the_same_name_added_at_the_same_time_leave_one_entry() {
    let s = create_member_with_gradient_toml(rows::admin_role(), TWO_TASKS).await;
    let add = |owner: &str| {
        s.send(
            axum::http::Method::POST,
            REPOSITORIES,
            json!({ "repository": format!("{}/{owner}/web", s.url), "git_host_connection": null }),
        )
    };

    let (first, second) = tokio::join!(add("one"), add("two"));

    let mut statuses = [first.status_code(), second.status_code()];
    statuses.sort();
    assert_eq!(
        statuses,
        [axum::http::StatusCode::OK, axum::http::StatusCode::CONFLICT]
    );
    assert_eq!(s.db.rows::<project_git_repository::Entity>().await.len(), 1);
    s.db.finish().await;
}
