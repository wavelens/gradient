/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::postgres_state_apply_account_identity_tests::{
    TemporaryCredentialsDirectoryAndCryptSecretWithStateApply,
    insert_publicly_registered_account_with_password_hash,
};
use base64::prelude::{BASE64_STANDARD, Engine};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_types::*;
use sea_orm::{ActiveModelTrait, IntoActiveModel};
use serde_json::{Value, json};

fn state_json(members: Option<Value>) -> String {
    let mut state = json!({
        "users": {
            "admin": { "username": "admin", "name": "Admin", "email": "admin@x.io" },
            "bob": { "username": "bob", "name": "Bob", "email": "bob@x.io" }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME", "private_key_file": "k",
                "public": false, "created_by": "admin"
            }
        }
    });
    if let Some(members) = members {
        state["projects"]["acme"]["members"] = members;
    }
    state.to_string()
}

async fn load_member_names_after_applies(member_lists: [Option<Value>; 2]) -> Vec<String> {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    rows::admin_role()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write_project_private_key("acme");
    for members in member_lists {
        state.apply(&db, &state_json(members), true).await.unwrap();
    }
    let users = test_db.rows::<EUser>().await;
    let mut names: Vec<String> = test_db
        .rows::<EProjectUser>()
        .await
        .into_iter()
        .map(|member| {
            let user = users.iter().find(|user| user.id == member.user).unwrap();
            user.username.clone()
        })
        .collect();
    names.sort();
    test_db.finish().await;
    names
}

#[tokio::test]
async fn test_empty_members_removes_project_memberships() {
    let bob = json!([{ "user": "bob", "role": "Admin" }]);
    let names = load_member_names_after_applies([Some(bob), Some(json!([]))]).await;
    assert!(names.is_empty(), "{names:?}");
}

#[tokio::test]
async fn test_state_without_members_keeps_memberships_and_creator_admin() {
    let bob = json!([{ "user": "bob", "role": "Admin" }]);
    for unset in [None, Some(Value::Null)] {
        let names = load_member_names_after_applies([Some(bob.clone()), unset]).await;
        assert_eq!(names, ["admin", "bob"]);
    }
}

#[tokio::test]
async fn exported_project_member_list_none_for_undeclared_and_empty_for_no_memberships() {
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
        .apply(&db, &state_json(Some(json!([]))), true)
        .await
        .unwrap();

    let exported = crate::export::export_state(&db)
        .await
        .unwrap()
        .configuration;
    assert!(
        exported.projects["acme"]
            .members
            .as_ref()
            .unwrap()
            .is_empty()
    );

    let carol =
        insert_publicly_registered_account_with_password_hash(&db, "carol", "carol@x.io").await;
    MProjectUser {
        project: test_db.rows::<EProject>().await[0].id,
        user: carol.id,
        ..rows::project_member(BASE_ROLE_ADMIN_ID)
    }
    .into_active_model()
    .insert(&db)
    .await
    .unwrap();

    let exported = crate::export::export_state(&db)
        .await
        .unwrap()
        .configuration;
    assert!(exported.projects["acme"].members.is_none());
    test_db.finish().await;
}

#[tokio::test]
async fn cached_members_and_channels_stay_without_state_list_and_clear_on_empty_list() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    rows::admin_role()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write_project_private_key("acme");
    state.write(
        "cache",
        "store",
        "signing_key",
        &BASE64_STANDARD.encode([7u8; 64]),
    );
    let state_with = |members: Option<Value>, channels: Option<Value>| {
        let mut state: Value = serde_json::from_str(&state_json(None)).unwrap();
        state["caches"] = json!({ "store": {
            "name": "store", "display_name": "Store", "signing_key_file": "k",
            "public": false, "created_by": "admin", "upstream_caches": []
        } });
        if let Some(members) = members {
            state["caches"]["store"]["members"] = members;
        }
        if let Some(channels) = channels {
            state["projects"]["acme"]["nix_channels"] = channels;
        }
        state.to_string()
    };
    let bob = json!([{ "user": "bob", "role": "View" }]);
    let channels = json!({ "nixpkgs": "https://example.com/nixpkgs" });

    for (members, channel_list, expected) in [
        (Some(bob), Some(channels), (2, 1)),
        (None, None, (2, 1)),
        (Some(Value::Null), Some(Value::Null), (2, 1)),
        (Some(json!([])), Some(json!({})), (1, 0)),
    ] {
        state
            .apply(&db, &state_with(members, channel_list), true)
            .await
            .unwrap();
        let counts = (
            test_db.rows::<ECacheUser>().await.len(),
            test_db.rows::<EProjectNixChannel>().await.len(),
        );
        assert_eq!(counts, expected);
    }
    test_db.finish().await;
}
