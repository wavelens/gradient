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

fn build_state_json() -> Value {
    json!({
        "users": {
            "admin": { "username": "admin", "name": "Admin", "email": "admin@x.io" },
            "bob": {
                "username": "bob", "name": "Bob", "email": "bob@x.io", "superuser": true
            }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME", "private_key_file": "k",
                "public": false, "created_by": "admin"
            }
        },
        "roles": {
            "releaser": {
                "name": "releaser", "project": "acme", "permissions": ["viewProject"]
            }
        }
    })
}

fn state_json_without_bob() -> String {
    let mut state = build_state_json();
    state["users"].as_object_mut().unwrap().remove("bob");
    state.to_string()
}

async fn setup_bob_removal_test(
    state_json: &Value,
) -> (
    TestDatabase,
    TemporaryCredentialsDirectoryAndCryptSecretWithStateApply,
    MUser,
) {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    rows::admin_role()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    for project in ["acme", "bobs"] {
        state.write_project_private_key(project);
    }
    state
        .apply(&db, &state_json.to_string(), true)
        .await
        .unwrap();
    let bob = load_user_by_username(&test_db, "bob").await;
    (test_db, state, bob)
}

async fn load_user_by_username(test_db: &TestDatabase, username: &str) -> MUser {
    test_db
        .rows::<EUser>()
        .await
        .into_iter()
        .find(|user| user.username == username)
        .unwrap()
}

async fn insert_acme_task(test_db: &TestDatabase, created_by: UserId) -> MTask {
    let project = test_db.rows::<EProject>().await.remove(0);
    MTask {
        project: project.id,
        created_by,
        ..rows::task()
    }
    .into_active_model()
    .insert(&test_db.connection())
    .await
    .unwrap()
}

async fn assert_user_inactive_unmanaged_not_superuser(test_db: &TestDatabase, id: UserId) {
    let user = test_db.find::<EUser>(id).await.unwrap();
    assert_eq!(
        (user.active, user.managed, user.superuser),
        (false, false, false)
    );
}

#[tokio::test]
async fn start_succeeds_and_deletes_removed_user_with_their_project() {
    let mut with_project_of_bob = build_state_json();
    with_project_of_bob["projects"]["bobs"] = json!({
        "name": "bobs", "display_name": "Bobs", "private_key_file": "k",
        "public": false, "created_by": "bob"
    });
    let (test_db, state, bob) = setup_bob_removal_test(&with_project_of_bob).await;

    state
        .apply(&test_db.connection(), &state_json_without_bob(), true)
        .await
        .unwrap();

    assert_eq!(test_db.find::<EUser>(bob.id).await, None);
    let projects = test_db.rows::<EProject>().await;
    assert_eq!(projects.len(), 1, "{projects:?}");
    assert_eq!(projects[0].name, "acme");
    test_db.finish().await;
}

#[tokio::test]
async fn start_deactivates_removed_user_with_outside_task() {
    let (test_db, state, bob) = setup_bob_removal_test(&build_state_json()).await;
    let task = insert_acme_task(&test_db, bob.id).await;

    for _ in 0..2 {
        state
            .apply(&test_db.connection(), &state_json_without_bob(), true)
            .await
            .unwrap();
        assert_user_inactive_unmanaged_not_superuser(&test_db, bob.id).await;
    }

    assert_eq!(test_db.rows::<ETask>().await, vec![task]);
    let exported = crate::export::export_state(&test_db.connection())
        .await
        .unwrap();
    assert_eq!(exported.users.keys().collect::<Vec<_>>(), ["admin"]);
    test_db.finish().await;
}

#[tokio::test]
async fn start_deletes_deactivated_user_after_task_removed() {
    let (test_db, state, bob) = setup_bob_removal_test(&build_state_json()).await;
    let task = insert_acme_task(&test_db, bob.id).await;
    let db = test_db.connection();
    state
        .apply(&db, &state_json_without_bob(), true)
        .await
        .unwrap();
    task.into_active_model().delete(&db).await.unwrap();

    state
        .apply(&db, &state_json_without_bob(), true)
        .await
        .unwrap();

    assert_eq!(test_db.find::<EUser>(bob.id).await, None);
    test_db.finish().await;
}

#[tokio::test]
async fn removed_user_and_custom_role_delete_both_rows() {
    let mut config = build_state_json();
    config["projects"]["acme"]["members"] = json!([{ "user": "bob", "role": "releaser" }]);
    let (test_db, state, bob) = setup_bob_removal_test(&config).await;

    let without_both = json!({
        "users": { "admin": config["users"]["admin"] },
        "projects": { "acme": build_state_json()["projects"]["acme"] }
    });
    state
        .apply(&test_db.connection(), &without_both.to_string(), true)
        .await
        .unwrap();

    assert_eq!(test_db.find::<EUser>(bob.id).await, None);
    let roles = test_db.rows::<ERole>().await;
    assert!(roles.iter().all(|role| role.name != "releaser"));
    test_db.finish().await;
}

#[tokio::test]
async fn start_deactivates_removed_user_who_created_task_action() {
    let (test_db, state, bob) = setup_bob_removal_test(&build_state_json()).await;
    let admin = load_user_by_username(&test_db, "admin").await;
    let task = insert_acme_task(&test_db, admin.id).await;
    let action = MTaskAction {
        id: TaskActionId::now_v7(),
        task: task.id,
        name: "notify".into(),
        action_type: ActionType::SendMail,
        config: json!({}),
        events: json!([]),
        active: true,
        last_fired_at: None,
        created_by: bob.id,
        created_at: task.created_at,
        updated_at: task.created_at,
    };
    action
        .into_active_model()
        .insert(&test_db.connection())
        .await
        .unwrap();

    state
        .apply(&test_db.connection(), &state_json_without_bob(), true)
        .await
        .unwrap();

    assert_user_inactive_unmanaged_not_superuser(&test_db, bob.id).await;
    assert_eq!(test_db.rows::<ETaskAction>().await.len(), 1);
    test_db.finish().await;
}

#[tokio::test]
async fn removed_role_with_member_stays_unmanaged_on_start() {
    let mut config = build_state_json();
    let (test_db, state, bob) = setup_bob_removal_test(&config).await;
    let releaser = test_db
        .rows::<ERole>()
        .await
        .into_iter()
        .find(|role| role.name == "releaser")
        .unwrap();
    let project = test_db.rows::<EProject>().await.remove(0);
    MProjectUser {
        project: project.id,
        user: bob.id,
        ..rows::project_member(releaser.id)
    }
    .into_active_model()
    .insert(&test_db.connection())
    .await
    .unwrap();
    config["roles"] = json!({});

    state
        .apply(&test_db.connection(), &config.to_string(), true)
        .await
        .unwrap();

    let kept = test_db.find::<ERole>(releaser.id).await.unwrap();
    assert!(!kept.managed);
    assert!(
        test_db
            .rows::<EProjectUser>()
            .await
            .iter()
            .any(|member| member.user == bob.id && member.role == releaser.id)
    );
    test_db.finish().await;
}

#[tokio::test]
async fn referenced_user_removal_clears_credentials_and_logins() {
    let (test_db, state, bob) = setup_bob_removal_test(&build_state_json()).await;
    let db = test_db.connection();
    insert_acme_task(&test_db, bob.id).await;
    MSession {
        user_id: bob.id,
        ..rows::live_session(SessionId::now_v7())
    }
    .into_active_model()
    .insert(&db)
    .await
    .unwrap();
    MApi {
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
    MSshKey {
        id: SshKeyId::now_v7(),
        owned_by: Some(bob.id),
        name: "laptop".into(),
        public_key: "ssh-ed25519 AAAA laptop".into(),
        fingerprint: "SHA256:laptop".into(),
        ..Default::default()
    }
    .into_active_model()
    .insert(&db)
    .await
    .unwrap();

    state
        .apply(&db, &state_json_without_bob(), true)
        .await
        .unwrap();

    assert_user_inactive_unmanaged_not_superuser(&test_db, bob.id).await;
    assert_eq!(test_db.rows::<ESession>().await, vec![]);
    assert_eq!(test_db.rows::<EApi>().await, vec![]);
    assert_eq!(test_db.rows::<ESshKey>().await, vec![]);
    test_db.finish().await;
}
