/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::postgres_state_apply_account_identity_tests::{
    TemporaryCredentialsDirectoryAndCryptSecretWithStateApply,
    insert_publicly_registered_account_with_password_hash,
};
use gradient_db::users::{ValidatedNewUser, by_username, insert_user_account};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_types::*;
use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
use serde_json::{Value, json};

fn user(username: &str, email: &str) -> Value {
    json!({ "username": username, "name": username, "email": email })
}

#[tokio::test]
async fn test_username_change_keeps_account_keys_and_memberships() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    rows::admin_role()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write_project_private_key("acme");
    let state_json = |username: &str| {
        json!({
            "users": { "bob": user(username, "bob@x.io") },
            "projects": { "acme": {
                "name": "acme", "display_name": "ACME", "private_key_file": "k",
                "public": false, "created_by": username,
                "members": [{ "user": username, "role": "Admin" }]
            } }
        })
        .to_string()
    };
    state.apply(&db, &state_json("bob"), true).await.unwrap();
    let bob = by_username(&db, "bob").await.unwrap().unwrap();
    let memberships = test_db.rows::<EProjectUser>().await;
    let key = MApi {
        id: ApiId::now_v7(),
        owned_by: Some(bob.id),
        name: "laptop".into(),
        key: "0".repeat(64),
        ..Default::default()
    }
    .into_active_model()
    .insert(&db)
    .await
    .unwrap();

    state.apply(&db, &state_json("robert"), true).await.unwrap();

    let renamed = MUser {
        username: "robert".into(),
        name: "robert".into(),
        ..bob
    };
    assert_eq!(test_db.rows::<EUser>().await, vec![renamed]);
    assert_eq!(test_db.rows::<EApi>().await, vec![key]);
    assert_eq!(test_db.rows::<EProjectUser>().await, memberships);
    test_db.finish().await;
}

#[tokio::test]
async fn test_apply_swaps_emails_and_updates_both_rows() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    let state_json = |alice: &str, bob: &str| {
        json!({ "users": { "alice": user("alice", alice), "bob": user("bob", bob) } }).to_string()
    };
    state
        .apply(&db, &state_json("one@x.io", "two@x.io"), true)
        .await
        .unwrap();
    let alice = by_username(&db, "alice").await.unwrap().unwrap();
    let bob = by_username(&db, "bob").await.unwrap().unwrap();

    state
        .apply(&db, &state_json("two@x.io", "one@x.io"), true)
        .await
        .unwrap();

    let after = |id| test_db.find::<EUser>(id);
    assert_eq!(after(alice.id).await.unwrap().email, "two@x.io");
    assert_eq!(after(bob.id).await.unwrap().email, "one@x.io");
    assert_eq!(test_db.rows::<EUser>().await.len(), 2);
    test_db.finish().await;
}

#[tokio::test]
async fn test_superuser_flag_cleared_but_taken_email_kept() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    let other =
        insert_publicly_registered_account_with_password_hash(&db, "other", "new@x.io").await;
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    let mut alice = user("alice", "old@x.io");
    alice["superuser"] = json!(true);
    state
        .apply(
            &db,
            &json!({ "users": { "alice": alice } }).to_string(),
            true,
        )
        .await
        .unwrap();
    let before = by_username(&db, "alice").await.unwrap().unwrap();
    assert!(before.superuser);

    let alice = user("alice", "new@x.io");
    state
        .apply(
            &db,
            &json!({ "users": { "alice": alice } }).to_string(),
            true,
        )
        .await
        .unwrap();

    let expected = MUser {
        superuser: false,
        ..before
    };
    assert_eq!(by_username(&db, "alice").await.unwrap().unwrap(), expected);
    assert_eq!(by_username(&db, "other").await.unwrap().unwrap(), other);
    test_db.finish().await;
}

#[tokio::test]
async fn test_apply_replaces_unverified_registration_with_declared_user() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    for (username, email) in [("bob", "squatter@x.io"), ("squatter", "Bob@x.io")] {
        let registration = ValidatedNewUser::new(
            AccountOrigin::PublicRegistration,
            username,
            username,
            Some(email),
        )
        .unwrap()
        .with_email_verified(false);
        insert_user_account(&db, registration).await.unwrap();
    }

    let bob = user("bob", "bob@x.io");
    state
        .apply(&db, &json!({ "users": { "bob": bob } }).to_string(), true)
        .await
        .unwrap();

    let users = test_db.rows::<EUser>().await;
    assert_eq!(users.len(), 1, "{users:?}");
    assert_eq!(users[0].account_origin, AccountOrigin::DeclaredInStateFile);
    assert_eq!(users[0].email, "bob@x.io");
    test_db.finish().await;
}

#[tokio::test]
async fn test_rename_declared_user_to_registered_username_keeps_old_username() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    let other =
        insert_publicly_registered_account_with_password_hash(&db, "robert", "robert@y.io").await;
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    let state_json =
        |username: &str| json!({ "users": { "bob": user(username, "bob@x.io") } }).to_string();
    state.apply(&db, &state_json("bob"), true).await.unwrap();
    let bob = by_username(&db, "bob").await.unwrap().unwrap();

    for _ in 0..2 {
        state.apply(&db, &state_json("robert"), true).await.unwrap();

        let expected = MUser {
            name: "robert".into(),
            ..bob.clone()
        };
        assert_eq!(test_db.find::<EUser>(bob.id).await, Some(expected));
        assert_eq!(
            by_username(&db, "robert").await.unwrap(),
            Some(other.clone())
        );
    }
    test_db.finish().await;
}

#[tokio::test]
async fn test_removes_user_and_moves_email() {
    for delete_state in [true, false] {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
        let before = json!({ "users": {
            "alice": user("alice", "alice@x.io"), "bob": user("bob", "team@x.io")
        } });
        state
            .apply(&db, &before.to_string(), delete_state)
            .await
            .unwrap();
        let alice = by_username(&db, "alice").await.unwrap().unwrap();

        let after = json!({ "users": { "alice": user("alice", "team@x.io") } });
        state
            .apply(&db, &after.to_string(), delete_state)
            .await
            .unwrap();

        let updated = test_db.find::<EUser>(alice.id).await.unwrap();
        assert_eq!(updated.email, "team@x.io");
        let bob = by_username(&db, "bob").await.unwrap();
        assert_eq!(bob.is_none(), delete_state);
        assert!(bob.is_none_or(|bob| !bob.active));
        test_db.finish().await;
    }
}

#[tokio::test]
async fn test_rename_declared_user_to_outside_username_is_refused_and_keeps_access() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    rows::admin_role()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();
    insert_publicly_registered_account_with_password_hash(&db, "robert", "robert@y.io").await;
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    for project in ["acme", "later"] {
        state.write_project_private_key(project);
    }
    state.write("api", "laptop", "key", &"0".repeat(64));
    let project = |name: &str, username: &str| {
        json!({
            "name": name, "display_name": name, "private_key_file": "k",
            "public": false, "created_by": username,
            "members": [{ "user": username, "role": "Admin" }]
        })
    };
    let state_json = |username: &str| {
        json!({
            "users": { "bob": user(username, "bob@x.io") },
            "projects": { "acme": project("acme", username) },
            "api_keys": { "laptop": {
                "name": "laptop", "key_file": "k", "owned_by": username,
                "permissions": ["viewProject"]
            } }
        })
    };
    state
        .apply(&db, &state_json("bob").to_string(), true)
        .await
        .unwrap();
    let bob = by_username(&db, "bob").await.unwrap().unwrap();
    let memberships = test_db.rows::<EProjectUser>().await;
    let keys = test_db.rows::<EApi>().await;
    assert_eq!((memberships.len(), keys.len()), (1, 1));

    let mut renamed = state_json("robert");
    renamed["projects"]["later"] = project("later", "robert");
    state.apply(&db, &renamed.to_string(), true).await.unwrap();

    assert_eq!(by_username(&db, "bob").await.unwrap().unwrap().id, bob.id);
    let after = test_db.rows::<EProjectUser>().await;
    assert!(after.contains(&memberships[0]), "{after:?}");
    assert_eq!(after.len(), 2);
    assert!(after.iter().all(|member| member.user == bob.id));
    assert_eq!(test_db.rows::<EApi>().await[0].id, keys[0].id);
    let projects = test_db.rows::<EProject>().await;
    assert!(
        projects
            .iter()
            .all(|project| project.created_by == Some(bob.id))
    );
    test_db.finish().await;
}

#[tokio::test]
async fn existing_account_id_links_user_to_old_account_and_removes_newer_username_account() {
    for delete_state in [true, false] {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
        let state_json = |entry: Value| json!({ "users": { "bob": entry } }).to_string();
        state
            .apply(&db, &state_json(user("bob", "bob@x.io")), false)
            .await
            .unwrap();
        let old = by_username(&db, "bob").await.unwrap().unwrap();
        state
            .apply(&db, &state_json(user("robert", "robert@x.io")), false)
            .await
            .unwrap();
        let newer = by_username(&db, "robert").await.unwrap().unwrap();
        assert_ne!(newer.id, old.id);

        let mut linked = user("robert", "robert@x.io");
        linked["existing_account_id"] = json!(old.id.to_string());
        for _ in 0..2 {
            state
                .apply(&db, &state_json(linked.clone()), delete_state)
                .await
                .unwrap();
            let account = test_db.find::<EUser>(old.id).await.unwrap();
            assert_eq!(account.username, "robert");
            assert_eq!(account.email, "robert@x.io");
            assert!(account.active && account.managed);
            let newer = test_db.find::<EUser>(newer.id).await;
            assert_eq!(newer.is_none(), delete_state);
            assert!(newer.is_none_or(|newer| !newer.active));
        }
        test_db.finish().await;
    }
}

#[tokio::test]
async fn unknown_account_id_keeps_current_account() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    let state_json = |entry: Value| json!({ "users": { "bob": entry } }).to_string();
    state
        .apply(&db, &state_json(user("bob", "bob@x.io")), true)
        .await
        .unwrap();
    let before = by_username(&db, "bob").await.unwrap().unwrap();

    for (username, email) in [("bob", "bob@x.io"), ("robert", "bob@x.io")] {
        let mut entry = user(username, email);
        entry["existing_account_id"] = json!(UserId::now_v7().to_string());
        state.apply(&db, &state_json(entry), true).await.unwrap();

        let accounts = test_db.rows::<EUser>().await;
        assert_eq!(accounts.len(), 1, "{accounts:?}");
        assert_eq!(accounts[0].id, before.id);
        assert_eq!(accounts[0].username, username);
        assert_eq!(accounts[0].email, email);
        assert!(accounts[0].active);
    }
    test_db.finish().await;
}

#[tokio::test]
async fn external_account_loses_unverified_email_for_declared_user() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    let mut outsider =
        insert_publicly_registered_account_with_password_hash(&db, "outsider", "bob@x.io")
            .await
            .into_active_model();
    outsider.account_origin = Set(AccountOrigin::CreatedOnFirstSignInWithExternalLoginProvider);
    outsider.email_verified = Set(false);
    let outsider = outsider.update(&db).await.unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();

    let bob = json!({ "users": { "bob": user("bob", "bob@x.io") } });
    state.apply(&db, &bob.to_string(), true).await.unwrap();

    let bob = by_username(&db, "bob").await.unwrap().unwrap();
    assert_eq!(bob.email, "bob@x.io");
    let outsider = test_db.find::<EUser>(outsider.id).await.unwrap();
    assert_eq!(
        (outsider.username.as_str(), outsider.email.as_str()),
        ("outsider", "")
    );
    test_db.finish().await;
}

#[tokio::test]
async fn signed_in_user_loses_only_unverified_email_for_declared_user() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    let outsider =
        insert_publicly_registered_account_with_password_hash(&db, "outsider", "bob@x.io").await;
    let mut signed_in = outsider.clone().into_active_model();
    signed_in.email_verified = Set(false);
    signed_in.email_verification_token = Set(Some("token".into()));
    signed_in.last_login_at = Set(gradient_types::now());
    let signed_in = signed_in.update(&db).await.unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();

    let bob = json!({ "users": { "bob": user("bob", "bob@x.io") } });
    state.apply(&db, &bob.to_string(), true).await.unwrap();

    let bob = by_username(&db, "bob").await.unwrap().unwrap();
    assert_eq!(bob.email, "bob@x.io");
    let expected = MUser {
        email: String::new(),
        email_verification_token: None,
        ..signed_in
    };
    assert_eq!(test_db.find::<EUser>(outsider.id).await, Some(expected));
    test_db.finish().await;
}
