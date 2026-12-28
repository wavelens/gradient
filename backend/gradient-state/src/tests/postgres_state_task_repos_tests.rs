/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::postgres_state_apply_account_identity_tests::TemporaryCredentialsDirectoryAndCryptSecretWithStateApply;
use crate::config::StateConfiguration;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_types::triggers::{TriggerConfig, TriggerType};
use gradient_types::*;
use sea_orm::{ActiveModelTrait, IntoActiveModel};
use serde_json::{Value, json};

const REPOSITORY: &str = "https://git.example.com/acme/web";

fn state_with_repositories(task_repositories: Value, tasks: Value) -> String {
    json!({
        "users": {
            "admin": { "username": "admin", "name": "Admin", "email": "admin@x.io" }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME", "private_key_file": "k",
                "public": false, "created_by": "admin", "task_repositories": task_repositories
            }
        },
        "tasks": tasks
    })
    .to_string()
}

async fn database_with_admin_role() -> (
    TestDatabase,
    TemporaryCredentialsDirectoryAndCryptSecretWithStateApply,
) {
    let test_db = TestDatabase::create().await;
    rows::admin_role()
        .into_active_model()
        .insert(&test_db.connection())
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write_project_private_key("acme");
    (test_db, state)
}

async fn insert_task_of_first_repository(test_db: &TestDatabase, name: &str) -> MTask {
    let entry = test_db.rows::<EProjectGitRepository>().await.remove(0);
    MTask {
        name: name.into(),
        project: entry.project,
        repository: entry.repository,
        source_repository: Some(entry.id),
        created_by: entry.created_by,
        ..rows::task()
    }
    .into_active_model()
    .insert(&test_db.connection())
    .await
    .unwrap()
}

#[tokio::test]
async fn declared_repositories_are_stored_as_managed_and_exported_without_their_tasks() {
    let (test_db, state) = database_with_admin_role().await;
    let db = test_db.connection();
    let declared = state_with_repositories(json!([{ "repository": REPOSITORY }]), json!({}));

    state.apply(&db, &declared, true).await.unwrap();
    let first = test_db.rows::<EProjectGitRepository>().await;
    let task = insert_task_of_first_repository(&test_db, "web-main").await;
    state.apply(&db, &declared, true).await.unwrap();

    assert_eq!(first.len(), 1);
    assert!(first[0].managed);
    assert!(first[0].created_by.is_some());
    assert_eq!(test_db.rows::<EProjectGitRepository>().await, first);
    assert_eq!(test_db.rows::<ETask>().await, vec![task]);
    let exported = crate::export::export_state(&db)
        .await
        .unwrap()
        .configuration;
    assert_eq!(
        exported.projects["acme"].task_repositories[0].repository,
        REPOSITORY
    );
    assert!(exported.tasks.is_empty());
    test_db.finish().await;
}

#[tokio::test]
async fn an_undeclared_repository_is_deleted_and_its_tasks_remain() {
    for delete_state in [true, false] {
        let (test_db, state) = database_with_admin_role().await;
        let db = test_db.connection();
        let apply = async |repositories: Value| {
            state
                .apply(
                    &db,
                    &state_with_repositories(repositories, json!({})),
                    delete_state,
                )
                .await
                .unwrap();
        };
        apply(json!([{ "repository": REPOSITORY }])).await;
        insert_task_of_first_repository(&test_db, "web-main").await;

        apply(json!([])).await;

        let entries = test_db.rows::<EProjectGitRepository>().await;
        let tasks = test_db.rows::<ETask>().await;
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].source_repository, None);
        assert!(entries.is_empty());
        test_db.finish().await;
    }
}

#[tokio::test]
async fn a_project_kept_after_its_declaration_ended_keeps_its_repositories_as_editable_entries() {
    let (test_db, state) = database_with_admin_role().await;
    let db = test_db.connection();
    let declared = state_with_repositories(json!([{ "repository": REPOSITORY }]), json!({}));
    state.apply(&db, &declared, false).await.unwrap();
    let task = insert_task_of_first_repository(&test_db, "web-main").await;
    let mut without_project: Value = serde_json::from_str(&declared).unwrap();
    without_project["projects"] = json!({});

    state
        .apply(&db, &without_project.to_string(), false)
        .await
        .unwrap();

    assert!(!test_db.rows::<EProject>().await[0].managed);
    let entries = test_db.rows::<EProjectGitRepository>().await;
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].managed);
    assert_eq!(test_db.rows::<ETask>().await, vec![task]);
    test_db.finish().await;
}

#[tokio::test]
async fn another_spelling_of_the_same_url_keeps_the_entry_and_its_tasks() {
    for delete_state in [true, false] {
        let (test_db, state) = database_with_admin_role().await;
        let db = test_db.connection();
        let respelled = format!("{REPOSITORY}.git");
        for repository in [REPOSITORY, &respelled] {
            let declared =
                state_with_repositories(json!([{ "repository": repository }]), json!({}));
            state.apply(&db, &declared, delete_state).await.unwrap();
            if repository == REPOSITORY {
                insert_task_of_first_repository(&test_db, "web-main").await;
            }
        }

        let entries = test_db.rows::<EProjectGitRepository>().await;
        assert_eq!(entries.len(), 1);
        assert!(entries[0].managed);
        assert_eq!(entries[0].repository, respelled);
        let task = test_db.rows::<ETask>().await.remove(0);
        assert_eq!(
            (task.source_repository, task.repository),
            (Some(entries[0].id), respelled)
        );
        test_db.finish().await;
    }
}

#[tokio::test]
async fn a_repository_added_in_the_web_ui_stays_until_the_state_file_declares_it() {
    let (test_db, state) = database_with_admin_role().await;
    let db = test_db.connection();
    let without = state_with_repositories(json!([]), json!({}));
    state.apply(&db, &without, true).await.unwrap();
    let project = test_db.rows::<EProject>().await.remove(0).id;
    let added =
        gradient_db::project_git_repository::insert(&db, project, REPOSITORY, None, false, None)
            .await
            .unwrap();

    state.apply(&db, &without, true).await.unwrap();
    let kept = test_db.rows::<EProjectGitRepository>().await;
    let declared = state_with_repositories(json!([{ "repository": REPOSITORY }]), json!({}));
    state.apply(&db, &declared, true).await.unwrap();
    let taken_over = test_db.rows::<EProjectGitRepository>().await;

    assert_eq!(kept.len(), 1);
    assert!(!kept[0].managed);
    assert_eq!(taken_over.len(), 1);
    assert_eq!(taken_over[0].id, added.id);
    assert!(taken_over[0].managed);
    test_db.finish().await;
}

#[tokio::test]
async fn webhook_only_tasks_poll_after_the_state_file_lost_their_connection() {
    let (test_db, state) = database_with_admin_role().await;
    let db = test_db.connection();
    let declared = state_with_repositories(json!([]), json!({}));
    state.apply(&db, &declared, true).await.unwrap();
    let connection = MGitHostConnection {
        id: GitHostConnectionId::now_v7(),
        name: "gitea".into(),
        display_name: "Gitea".into(),
        git_host_type: GitHostType::Gitea,
        base_url: Some("https://git.example.com".into()),
        receives_events: true,
        managed: true,
        created_at: gradient_types::now(),
        ..Default::default()
    }
    .into_active_model()
    .insert(&db)
    .await
    .unwrap();
    let project = test_db.rows::<EProject>().await.remove(0).id;
    gradient_db::project_git_repository::insert(
        &db,
        project,
        REPOSITORY,
        Some(connection.id),
        false,
        None,
    )
    .await
    .unwrap();
    let task = insert_task_of_first_repository(&test_db, "web-main").await;
    let mut linked = task.clone().into_active_model();
    linked.git_host_connection = sea_orm::ActiveValue::Set(Some(connection.id));
    linked.update(&db).await.unwrap();
    let push = TriggerConfig::ReporterPush {
        branches: vec!["main".into()],
        tags: vec![],
        releases_only: false,
        include_flake_inputs: false,
        path_filter: ChangedFilePathFilter::default(),
    };
    let trigger = gradient_db::default_task_triggers::build_task_trigger_row_from_config_and_flags(
        task.id,
        &push,
        true,
        true,
        gradient_types::now(),
    );
    gradient_db::triggers::insert(&db, trigger).await.unwrap();

    state.apply(&db, &declared, true).await.unwrap();

    assert!(test_db.rows::<EGitHostConnection>().await.is_empty());
    let mut active: Vec<TriggerType> = test_db
        .rows::<ETaskTrigger>()
        .await
        .into_iter()
        .filter(|trigger| trigger.active)
        .map(|trigger| trigger.trigger_type)
        .collect();
    active.sort_by_key(|trigger_type| i16::from(*trigger_type));
    assert_eq!(active.len(), 2);
    assert!(active.contains(&TriggerType::Polling));
    test_db.finish().await;
}

#[tokio::test]
async fn a_task_of_the_state_file_replaces_the_link_to_gradient_toml() {
    let (test_db, state) = database_with_admin_role().await;
    let db = test_db.connection();
    let repositories = json!([{ "repository": REPOSITORY }]);
    state
        .apply(
            &db,
            &state_with_repositories(repositories.clone(), json!({})),
            true,
        )
        .await
        .unwrap();
    let linked = insert_task_of_first_repository(&test_db, "web-main").await;

    let tasks = json!({
        "web-main": {
            "name": "web-main", "project": "acme", "display_name": "Main",
            "repository": REPOSITORY, "wildcard": ["*"], "created_by": "admin"
        }
    });
    state
        .apply(&db, &state_with_repositories(repositories, tasks), true)
        .await
        .unwrap();

    let task = test_db.rows::<ETask>().await.remove(0);
    assert_eq!(task.id, linked.id);
    assert!(task.managed);
    assert_eq!(task.source_repository, None);
    test_db.finish().await;
}

#[test]
fn invalid_repository_lists_are_refused_with_the_field_and_the_reason() {
    let refused = [
        (
            json!([
                { "repository": REPOSITORY },
                { "repository": "https://git.example.com/other/web.git" }
            ]),
            "same name",
        ),
        (
            json!([
                { "repository": "https://git.example.com/group/a/web.site" },
                { "repository": "https://git.example.com/group/b/web-site" }
            ]),
            "same name",
        ),
        (
            json!([{ "repository": "not a url" }]),
            "task_repositories.0",
        ),
        (
            json!([{ "repository": "https://user:secret@git.example.com/acme/web" }]),
            "task_repositories.0",
        ),
        (
            json!([{ "repository": REPOSITORY, "git_host_connection": "missing" }]),
            "missing",
        ),
        (
            (0..=100)
                .map(|number| json!({ "repository": format!("https://git.example.com/acme/r{number}") }))
                .collect(),
            "at most 100 repositories",
        ),
    ];

    for (repositories, reason) in refused {
        let errors = state_with_repositories(repositories, json!({}))
            .parse::<StateConfiguration>()
            .unwrap()
            .validate()
            .errors;
        assert_eq!(errors.len(), 1, "{errors:?}");
        let error = format!("{}: {}", errors[0].field, errors[0].message);
        assert!(error.contains(reason), "{error}");
        assert!(!error.contains("user:secret"), "{error}");
    }
}
