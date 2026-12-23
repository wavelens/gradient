/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::postgres_state_apply_account_identity_tests::TemporaryCredentialsDirectoryAndCryptSecretWithStateApply;
use base64::prelude::{BASE64_STANDARD, Engine};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_types::*;
use sea_orm::{ActiveModelTrait, IntoActiveModel};
use serde_json::{Value, json};

fn declared_state() -> Value {
    json!({
        "users": {
            "admin": { "username": "admin", "name": "Admin", "email": "admin@x.io" }
        },
        "teams": {
            "platform": {
                "name": "platform", "display_name": "Platform",
                "members": [{ "user": "admin", "role": "admin" }],
                "new_projects": { "users": true, "role": "Write" }
            }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME", "private_key_file": "k",
                "public": false, "created_by": "admin", "owner_team": "platform",
                "teams": [{ "team": "platform", "role": "View" }]
            }
        },
        "caches": {
            "store": {
                "name": "store", "display_name": "Store", "signing_key_file": "k",
                "public": false, "created_by": "admin", "upstream_caches": [],
                "roles": [{ "name": "reader", "permissions": ["viewCache"] }],
                "teams": [{ "team": "platform", "role": "View" }]
            }
        }
    })
}

async fn apply_declared_state() -> (
    TestDatabase,
    TemporaryCredentialsDirectoryAndCryptSecretWithStateApply,
) {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    for role in [rows::admin_role(), rows::write_role(), rows::view_role()] {
        role.into_active_model().insert(&db).await.unwrap();
    }
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write_project_private_key("acme");
    write_cache_signing_key(&state, 7);
    state
        .apply(&db, &declared_state().to_string(), true)
        .await
        .unwrap();
    (test_db, state)
}

fn write_cache_signing_key(
    state: &TemporaryCredentialsDirectoryAndCryptSecretWithStateApply,
    key_byte: u8,
) {
    state.write(
        "cache",
        "store",
        "signing_key",
        &BASE64_STANDARD.encode([key_byte; 64]),
    );
}

#[tokio::test]
async fn owner_team_keeps_owner_grant_after_project_teams_removal() {
    let (test_db, state) = apply_declared_state().await;
    let mut without_grant = declared_state();
    without_grant["projects"]["acme"]["teams"] = json!([]);

    state
        .apply(&test_db.connection(), &without_grant.to_string(), true)
        .await
        .unwrap();

    let grants: Vec<_> = test_db
        .rows::<ETeamProject>()
        .await
        .into_iter()
        .map(|grant| (grant.role, grant.grant_source))
        .collect();
    assert_eq!(
        grants,
        [(Some(consts::BASE_ROLE_WRITE_ID), TeamGrantSource::Owner)]
    );
    test_db.finish().await;
}

#[tokio::test]
async fn keep_state_file_makes_team_grants_manual_and_members_api() {
    let (test_db, state) = apply_declared_state().await;
    let only_users = json!({ "users": declared_state()["users"] });

    state
        .apply(&test_db.connection(), &only_users.to_string(), false)
        .await
        .unwrap();

    let project_grants = test_db.rows::<ETeamProject>().await;
    let cache_grants = test_db.rows::<ETeamCache>().await;
    let members = test_db.rows::<ETeamUser>().await;
    assert_eq!(
        (
            project_grants[0].grant_source,
            cache_grants[0].grant_source,
            members[0].source
        ),
        (
            TeamGrantSource::Manual,
            TeamGrantSource::Manual,
            TeamMemberSource::Api
        )
    );
    test_db.finish().await;
}

#[tokio::test]
async fn cache_role_unmanaged_when_team_grant_holds_state() {
    let (test_db, state) = apply_declared_state().await;
    let db = test_db.connection();
    let reader = test_db
        .rows::<ECacheRole>()
        .await
        .into_iter()
        .find(|role| role.name == "reader")
        .unwrap();
    let guests = MTeam {
        id: TeamId::now_v7(),
        name: "guests".into(),
        created_by: None,
        ..rows::team()
    }
    .into_active_model()
    .insert(&db)
    .await
    .unwrap();
    let grant = MTeamCache {
        id: TeamCacheId::now_v7(),
        team: guests.id,
        cache: reader.cache.unwrap(),
        role: reader.id,
        created_at: gradient_types::now(),
        ..Default::default()
    }
    .into_active_model()
    .insert(&db)
    .await
    .unwrap();
    let mut without_role = declared_state();
    without_role["caches"]["store"]["roles"] = json!([]);

    state
        .apply(&db, &without_role.to_string(), true)
        .await
        .unwrap();

    assert!(!test_db.find::<ECacheRole>(reader.id).await.unwrap().managed);
    assert!(test_db.find::<ETeamCache>(grant.id).await.is_some());
    test_db.finish().await;
}

#[tokio::test]
async fn custom_cache_role_with_no_holders_is_deleted_from_state_file() {
    let (test_db, state) = apply_declared_state().await;
    let mut without_role = declared_state();
    without_role["caches"]["store"]["roles"] = json!([]);

    state
        .apply(&test_db.connection(), &without_role.to_string(), true)
        .await
        .unwrap();

    let roles = test_db.rows::<ECacheRole>().await;
    assert!(roles.iter().all(|role| role.name != "reader"));
    test_db.finish().await;
}

#[tokio::test]
async fn apply_state_twice_with_same_signing_key_writes_nothing() {
    let (test_db, state) = apply_declared_state().await;
    let db = test_db.connection();
    let first = test_db.rows::<ECache>().await.remove(0);

    state
        .apply(&db, &declared_state().to_string(), true)
        .await
        .unwrap();
    let unchanged = test_db.rows::<ECache>().await.remove(0);
    assert_eq!(unchanged.private_key, first.private_key);
    assert!(
        test_db
            .rows::<gradient_entity::retired_cache_signing_key::Entity>()
            .await
            .is_empty()
    );

    write_cache_signing_key(&state, 9);
    state
        .apply(&db, &declared_state().to_string(), true)
        .await
        .unwrap();
    let changed = test_db.rows::<ECache>().await.remove(0);
    assert_eq!(changed.public_key, BASE64_STANDARD.encode([9u8; 32]));
    let retired: Vec<String> = test_db
        .rows::<gradient_entity::retired_cache_signing_key::Entity>()
        .await
        .into_iter()
        .map(|key| key.public_key)
        .collect();
    assert_eq!(
        retired,
        [format!("gradient.example.com-store:{}", first.public_key)]
    );
    test_db.finish().await;
}
