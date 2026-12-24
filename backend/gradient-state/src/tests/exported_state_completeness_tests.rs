/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::postgres_state_apply_account_identity_tests::{
    TemporaryCredentialsDirectoryAndCryptSecretWithStateApply,
    insert_publicly_registered_account_with_password_hash,
};
use crate::StateConfiguration;
use crate::export::{CREDENTIAL_FILE_PLACEHOLDER, PATH_PLACEHOLDER, export_state};
use gradient_db::rows::insert;
use gradient_entity::cache_upstream::{CacheUpstreamKind, UpstreamCredentialScheme};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_types::consts::BASE_ROLE_ADMIN_ID;
use gradient_types::*;
use sea_orm::DatabaseConnection;
use serde_json::{Value, json};

async fn insert_projects(db: &DatabaseConnection, creator: UserId) -> [MProject; 2] {
    let project = |name: &str| MProject {
        id: ProjectId::now_v7(),
        name: name.into(),
        created_by: Some(creator),
        ..rows::project()
    };
    [
        insert::<EProject, _>(db, project("api")).await.unwrap(),
        insert::<EProject, _>(db, project("web")).await.unwrap(),
    ]
}

#[tokio::test]
async fn tasks_and_roles_with_one_name_in_two_projects_are_all_exported() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    let founder =
        insert_publicly_registered_account_with_password_hash(&db, "founder", "founder@x.io").await;
    for project in insert_projects(&db, founder.id).await {
        insert::<ETask, _>(
            &db,
            MTask {
                id: TaskId::now_v7(),
                project: project.id,
                name: "main".into(),
                created_by: Some(founder.id),
                ..rows::task()
            },
        )
        .await
        .unwrap();
        insert::<ERole, _>(
            &db,
            MRole {
                id: RoleId::now_v7(),
                name: "deployer".into(),
                project: Some(project.id),
                ..rows::view_role()
            },
        )
        .await
        .unwrap();
    }

    let exported = export_state(&db).await.unwrap().configuration;

    let mut tasks: Vec<_> = exported.tasks.keys().collect();
    tasks.sort();
    assert_eq!(tasks, ["api-main", "web-main"]);
    assert_eq!(exported.tasks["api-main"].name, "main");
    let mut roles: Vec<_> = exported.roles.keys().collect();
    roles.sort();
    assert_eq!(roles, ["api-deployer", "web-deployer"]);
    test_db.finish().await;
}

#[tokio::test]
async fn members_and_keys_of_accounts_outside_the_state_file_are_named_in_notes() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    insert::<ERole, _>(&db, rows::admin_role()).await.unwrap();
    let founder =
        insert_publicly_registered_account_with_password_hash(&db, "founder", "founder@x.io").await;
    let [project, _] = insert_projects(&db, founder.id).await;
    insert::<EProjectUser, _>(
        &db,
        MProjectUser {
            project: project.id,
            user: founder.id,
            ..rows::project_member(BASE_ROLE_ADMIN_ID)
        },
    )
    .await
    .unwrap();
    insert::<EApi, _>(
        &db,
        MApi {
            id: ApiId::now_v7(),
            owned_by: Some(founder.id),
            name: "deploy".into(),
            key: "hash".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let exported = export_state(&db).await.unwrap();

    assert!(exported.configuration.projects["api"].members.is_none());
    assert!(exported.configuration.api_keys.is_empty());
    let notes = exported.omission_notes_for_admin;
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes[0].starts_with("projects.api.members") && notes[0].contains("founder"));
    assert!(notes[1].contains("'deploy'") && notes[1].contains("'founder'"));
    test_db.finish().await;
}

#[tokio::test]
async fn secrets_in_urls_are_left_out_of_the_export_and_named_in_notes() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    let founder =
        insert_publicly_registered_account_with_password_hash(&db, "founder", "founder@x.io").await;
    let [project, _] = insert_projects(&db, founder.id).await;
    let task = MTask {
        project: project.id,
        created_by: Some(founder.id),
        ..rows::task()
    };
    insert::<ETask, _>(&db, task.clone()).await.unwrap();
    for (name, url) in [
        ("chat", "https://chat.example/hooks/hunter2"),
        ("plain", "https://plain.example/"),
    ] {
        insert::<ETaskAction, _>(
            &db,
            MTaskAction {
                id: TaskActionId::now_v7(),
                task: task.id,
                name: name.into(),
                action_type: gradient_types::actions::ActionType::SendWebRequest,
                config: json!({ "type": "send_web_request", "url": url }),
                events: json!([]),
                active: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    insert::<EWorkerRegistration, _>(
        &db,
        MWorkerRegistration {
            id: WorkerRegistrationId::now_v7(),
            peer_id: project.id,
            worker_id: "builder".into(),
            token_hash: "hash".into(),
            url: Some("wss://ci:hunter2@worker.example/proto".into()),
            active: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let exported = export_state(&db).await.unwrap();

    let state = &exported.configuration;
    let url = |name: &str| {
        let actions = &state.tasks[&task.name].actions;
        let action = actions.iter().find(|action| action.name == name).unwrap();
        action.config["url"].as_str().unwrap().to_owned()
    };
    assert_eq!(
        url("chat"),
        format!("https://chat.example/{PATH_PLACEHOLDER}")
    );
    assert_eq!(url("plain"), "https://plain.example/");
    let worker_url = state.workers["builder"].url.as_deref();
    assert_eq!(worker_url, Some("wss://worker.example/proto"));
    let notes = exported.omission_notes_for_admin;
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes[0].contains("'chat'") && notes[1].starts_with("workers.builder"));
    test_db.finish().await;
}

#[tokio::test]
async fn a_worker_with_different_settings_per_project_exports_only_the_shared_ones() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    let founder =
        insert_publicly_registered_account_with_password_hash(&db, "founder", "founder@x.io").await;
    for (project, secrets) in insert_projects(&db, founder.id)
        .await
        .into_iter()
        .zip([true, false])
    {
        insert::<EWorkerRegistration, _>(
            &db,
            MWorkerRegistration {
                id: WorkerRegistrationId::now_v7(),
                peer_id: project.id,
                worker_id: "builder".into(),
                token_hash: "hash".into(),
                display_name: "Builder".into(),
                active: true,
                enable_network: true,
                enable_secrets: secrets,
                enable_build: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    let exported = export_state(&db).await.unwrap();

    let worker = &exported.configuration.workers["builder"];
    assert_eq!(worker.projects.len(), 2);
    assert!(worker.enabled && worker.enable_build);
    assert!(!worker.enable_secrets);
    assert!(exported.omission_notes_for_admin[0].starts_with("workers.builder"));
    test_db.finish().await;
}

#[tokio::test]
async fn stored_credentials_are_exported_as_placeholders_and_missing_ones_as_null() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    let founder =
        insert_publicly_registered_account_with_password_hash(&db, "founder", "founder@x.io").await;
    let cache = insert::<ECache, _>(
        &db,
        MCache {
            created_by: Some(founder.id),
            ..rows::cache()
        },
    )
    .await
    .unwrap();
    for scheme in [
        None,
        Some(UpstreamCredentialScheme::Basic),
        Some(UpstreamCredentialScheme::Bearer),
    ] {
        insert::<ECacheUpstream, _>(
            &db,
            MCacheUpstream {
                id: CacheUpstreamId::now_v7(),
                cache: cache.id,
                kind: CacheUpstreamKind::Http,
                display_name: format!("{scheme:?}"),
                url: Some(format!("https://{}.example", scheme.is_some())),
                public_key: Some("cache.example-1:abc".into()),
                encrypted_credential: scheme.is_some().then(|| "ciphertext".into()),
                credential_scheme: scheme,
                active: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    let exported = serde_json::to_value(export_state(&db).await.unwrap().configuration).unwrap();

    let upstreams = exported["caches"][&cache.name]["upstream_caches"]
        .as_array()
        .unwrap();
    let credentials_of = |name: &str| {
        let upstream = upstreams
            .iter()
            .find(|upstream| upstream["display_name"] == name)
            .unwrap();
        (
            upstream["basic_auth_password_file"].clone(),
            upstream["bearer_token_file"].clone(),
        )
    };
    let placeholder = json!(CREDENTIAL_FILE_PLACEHOLDER);
    assert_eq!(credentials_of("None"), (Value::Null, Value::Null));
    assert_eq!(
        credentials_of("Some(Basic)"),
        (placeholder.clone(), Value::Null)
    );
    assert_eq!(credentials_of("Some(Bearer)"), (Value::Null, placeholder));
    assert!(!exported.to_string().contains("ciphertext"));
    test_db.finish().await;
}

fn teams_state(name: &str) -> String {
    json!({ "teams": { name: { "name": name, "display_name": "Ops", "scim_group": "ops" } } })
        .to_string()
}

#[tokio::test]
async fn a_scim_group_moves_to_a_team_with_a_new_name() {
    for delete_state in [true, false] {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
        state
            .apply(&db, &teams_state("ops"), delete_state)
            .await
            .unwrap();

        state
            .apply(&db, &teams_state("platform"), delete_state)
            .await
            .unwrap();

        let holders: Vec<_> = test_db
            .rows::<ETeam>()
            .await
            .into_iter()
            .filter(|team| team.scim_group.is_some())
            .map(|team| team.name)
            .collect();
        assert_eq!(holders, ["platform"]);
        test_db.finish().await;
    }
}

fn validation_messages(state: Value) -> Vec<String> {
    serde_json::from_value::<StateConfiguration>(state)
        .unwrap()
        .validate()
        .errors
        .into_iter()
        .map(|error| error.to_string())
        .collect()
}

#[test]
fn a_project_listed_twice_in_a_cache_is_refused() {
    let messages = validation_messages(json!({
        "projects": { "acme": {
            "name": "acme", "display_name": "Acme", "private_key_file": "k",
            "public": false, "created_by": ""
        } },
        "caches": { "main": {
            "name": "main", "display_name": "Main", "signing_key_file": "k",
            "public": false, "created_by": "",
            "projects": [{ "name": "acme" }, { "name": "acme", "mode": "ReadOnly" }]
        } }
    }));
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(messages[0].contains("listed more than once"));
}
