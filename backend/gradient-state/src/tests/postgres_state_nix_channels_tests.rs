/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::postgres_state_apply_account_identity_tests::TemporaryCredentialsDirectoryAndCryptSecretWithStateApply;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_types::*;
use sea_orm::{ActiveModelTrait, IntoActiveModel};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn state_with_channels(channels: Value) -> String {
    json!({
        "users": {
            "admin": { "username": "admin", "name": "Admin", "email": "admin@x.io" }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME", "private_key_file": "k",
                "public": false, "created_by": "admin",
                "enable_nix_channels": true, "nix_channels": channels
            }
        }
    })
    .to_string()
}

#[tokio::test]
async fn declared_git_credential_hosts_are_stored_and_a_missing_list_stays_null() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    rows::admin_role()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write_project_private_key("acme");
    let declared = |hosts: Value| {
        let mut state: Value = serde_json::from_str(&state_with_channels(json!({}))).unwrap();
        state["projects"]["acme"]["git_credential_hosts"] = hosts;
        state.to_string()
    };

    state
        .apply(
            &db,
            &declared(json!(["GitHub.com", " git.example:8443 "])),
            true,
        )
        .await
        .unwrap();
    let stored = test_db.rows::<EProject>().await.remove(0);
    let exported = crate::export::export_state(&db).await.unwrap();
    let refused = state
        .apply(&db, &declared(json!(["https://github.com/acme"])), true)
        .await;
    state
        .apply(&db, &declared(Value::Null), true)
        .await
        .unwrap();
    let without_list = test_db.rows::<EProject>().await.remove(0);
    let exported_without_list = crate::export::export_state(&db).await.unwrap();
    state.apply(&db, &declared(json!([])), true).await.unwrap();
    let with_empty_list = test_db.rows::<EProject>().await.remove(0);

    let hosts = vec!["git.example:8443".to_owned(), "github.com".to_owned()];
    assert_eq!(stored.git_credential_hosts, Some(hosts.clone()));
    assert_eq!(
        exported.configuration.projects["acme"].git_credential_hosts,
        Some(hosts)
    );
    assert!(refused.is_err());
    assert_eq!(without_list.git_credential_hosts, None);
    assert_eq!(
        exported_without_list.configuration.projects["acme"].git_credential_hosts,
        None
    );
    assert_eq!(with_empty_list.git_credential_hosts, Some(Vec::new()));
    test_db.finish().await;
}

#[tokio::test]
async fn declared_nix_channels_are_stored_as_managed_and_exported_back() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    rows::admin_role()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write_project_private_key("acme");

    state
        .apply(
            &db,
            &state_with_channels(json!({
                "nixpkgs": "https://channels.nixos.org/nixos-unstable",
                "old": "https://example.com/old"
            })),
            true,
        )
        .await
        .unwrap();
    state
        .apply(
            &db,
            &state_with_channels(json!({ "nixpkgs": "https://channels.nixos.org/nixos-24.11" })),
            true,
        )
        .await
        .unwrap();

    let project = test_db.rows::<EProject>().await.remove(0);
    let channels = test_db.rows::<EProjectNixChannel>().await;
    let exported = crate::export::export_state(&db)
        .await
        .unwrap()
        .configuration;
    let exported_project = &exported.projects["acme"];

    assert!(project.enable_nix_channels);
    assert_eq!(channels.len(), 1, "{channels:?}");
    assert_eq!(channels[0].name, "nixpkgs");
    assert!(channels[0].managed);
    assert!(exported_project.enable_nix_channels);
    assert_eq!(
        exported_project.nix_channels,
        Some(BTreeMap::from([(
            "nixpkgs".to_owned(),
            "https://channels.nixos.org/nixos-24.11".to_owned()
        )]))
    );
    test_db.finish().await;
}

#[tokio::test]
async fn api_created_channels_are_left_out_of_the_export_and_removed_by_the_next_apply() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    rows::admin_role()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write_project_private_key("acme");
    let declared = state_with_channels(json!({ "nixpkgs": " https://example.com " }));

    state.apply(&db, &declared, true).await.unwrap();
    let project = test_db.rows::<EProject>().await.remove(0);
    gradient_db::project_nix_channels::insert(
        &db,
        project.id,
        "mine",
        "https://example.com/mine",
        None,
    )
    .await
    .unwrap();
    let exported = crate::export::export_state(&db)
        .await
        .unwrap()
        .configuration;
    state.apply(&db, &declared, true).await.unwrap();
    let names: Vec<String> = test_db
        .rows::<EProjectNixChannel>()
        .await
        .into_iter()
        .map(|channel| channel.name)
        .collect();

    assert_eq!(
        exported.projects["acme"].nix_channels,
        Some(BTreeMap::from([(
            "nixpkgs".to_owned(),
            "https://example.com".to_owned()
        )]))
    );
    assert_eq!(names, ["nixpkgs"]);
    test_db.finish().await;
}

#[tokio::test]
async fn a_declared_channel_on_a_private_address_fails_the_apply() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    rows::admin_role()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write_project_private_key("acme");

    let error = state
        .apply(
            &db,
            &state_with_channels(json!({ "local": "http://127.0.0.1/channel" })),
            true,
        )
        .await
        .unwrap_err();

    assert!(error.to_string().contains("'local'"), "{error}");
    assert!(test_db.rows::<EProjectNixChannel>().await.is_empty());
    test_db.finish().await;
}

#[test]
fn a_declared_channel_named_self_fails_validation() {
    let config: crate::StateConfiguration = serde_json::from_str(&state_with_channels(
        json!({ "self": "https://example.com/c" }),
    ))
    .unwrap();

    let validation = config.validate();

    assert!(
        validation
            .errors
            .iter()
            .any(|e| e.field == "projects.acme.nix_channels.self"),
        "{:?}",
        validation.errors
    );
}

fn state_with_web_task(task_kind_fields: Value) -> String {
    let mut task = json!({
        "name": "web", "project": "acme", "display_name": "Web",
        "repository": "https://github.com/acme/web", "created_by": "admin"
    });
    task.as_object_mut()
        .unwrap()
        .extend(task_kind_fields.as_object().unwrap().clone());
    let mut state: Value = serde_json::from_str(&state_with_channels(json!({}))).unwrap();
    state["tasks"] = json!({ "web": task });
    state.to_string()
}

#[tokio::test]
async fn task_kind_and_channel_branch_are_stored_and_exported_back() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    rows::admin_role()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write_project_private_key("acme");

    state
        .apply(
            &db,
            &state_with_web_task(
                json!({ "kind": "build_and_publish_channel", "channel_branch": " stable " }),
            ),
            true,
        )
        .await
        .unwrap();
    let stored = test_db.rows::<ETask>().await.remove(0);
    let exported = crate::export::export_state(&db)
        .await
        .unwrap()
        .configuration;
    state
        .apply(
            &db,
            &state_with_web_task(json!({ "kind": "build_only", "channel_branch": "stable" })),
            true,
        )
        .await
        .unwrap();
    let switched_back = test_db.rows::<ETask>().await.remove(0);

    assert_eq!(stored.kind, TaskKind::BuildAndPublishChannel);
    assert_eq!(stored.channel_branch.as_deref(), Some("stable"));
    assert_eq!(exported.tasks["web"].kind, TaskKind::BuildAndPublishChannel);
    assert_eq!(
        exported.tasks["web"].channel_branch.as_deref(),
        Some("stable")
    );
    assert_eq!(switched_back.kind, TaskKind::BuildOnly);
    assert_eq!(switched_back.channel_branch, None);
    test_db.finish().await;
}

#[test]
fn a_declared_channel_task_without_channel_branch_fails_validation() {
    let config: crate::StateConfiguration = serde_json::from_str(&state_with_web_task(
        json!({ "kind": "build_and_publish_channel", "channel_branch": "  " }),
    ))
    .unwrap();

    let validation = config.validate();

    assert!(
        validation
            .errors
            .iter()
            .any(|e| e.field == "tasks.web.channel_branch"),
        "{:?}",
        validation.errors
    );
}
