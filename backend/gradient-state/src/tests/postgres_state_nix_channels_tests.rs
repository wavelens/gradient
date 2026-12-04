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
    let exported = crate::export::export_state(&db).await.unwrap();
    let exported_project = &exported.projects["acme"];

    assert!(project.enable_nix_channels);
    assert_eq!(channels.len(), 1, "{channels:?}");
    assert_eq!(channels[0].name, "nixpkgs");
    assert!(channels[0].managed);
    assert!(exported_project.enable_nix_channels);
    assert_eq!(
        exported_project.nix_channels,
        BTreeMap::from([(
            "nixpkgs".to_owned(),
            "https://channels.nixos.org/nixos-24.11".to_owned()
        )])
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
    let exported = crate::export::export_state(&db).await.unwrap();
    state.apply(&db, &declared, true).await.unwrap();
    let names: Vec<String> = test_db
        .rows::<EProjectNixChannel>()
        .await
        .into_iter()
        .map(|channel| channel.name)
        .collect();

    assert_eq!(
        exported.projects["acme"].nix_channels,
        BTreeMap::from([("nixpkgs".to_owned(), "https://example.com".to_owned())])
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
