/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::postgres_state_apply_account_identity_tests::TemporaryCredentialsDirectoryAndCryptSecretWithStateApply;
use gradient_db::build_request_task::ensure_build_request_task;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_types::*;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, IntoActiveModel};

const STATE_WITH_PROJECT: &str = r#"{
    "users": {
        "admin": { "username": "admin", "name": "Admin", "email": "admin@x.io" }
    },
    "projects": {
        "acme": {
            "name": "acme", "display_name": "ACME", "private_key_file": "k",
            "public": false, "created_by": "admin"
        }
    }
}"#;

async fn assert_apply_keeps_build_request_task_and_evaluation(delete_state: bool) {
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
        .apply(&db, STATE_WITH_PROJECT, delete_state)
        .await
        .unwrap();
    let project = test_db.rows::<EProject>().await.remove(0);
    let task = ensure_build_request_task(&db, &project, 5).await.unwrap();
    let mut commit = rows::build_request_commit();
    commit.author = None;
    let evaluation = rows::queued_evaluation(task.id, commit.id);
    commit.into_active_model().insert(&db).await.unwrap();
    evaluation
        .clone()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();

    state
        .apply(&db, STATE_WITH_PROJECT, delete_state)
        .await
        .unwrap();

    assert_eq!(test_db.rows::<ETask>().await, vec![task]);
    let evaluations = test_db.rows::<EEvaluation>().await;
    assert_eq!(evaluations.len(), 1);
    assert_eq!(evaluations[0].id, evaluation.id);
    test_db.finish().await;
}

#[tokio::test]
async fn apply_with_delete_keeps_build_request_task_and_evaluation() {
    assert_apply_keeps_build_request_task_and_evaluation(true).await;
}

#[tokio::test]
async fn apply_without_delete_keeps_build_request_task_managed_and_evaluation() {
    assert_apply_keeps_build_request_task_and_evaluation(false).await;
}

#[tokio::test]
async fn removed_user_who_created_the_build_request_task_is_deleted_and_the_task_stays() {
    let test_db = TestDatabase::create().await;
    let db = test_db.connection();
    rows::admin_role()
        .into_active_model()
        .insert(&db)
        .await
        .unwrap();
    let state = TemporaryCredentialsDirectoryAndCryptSecretWithStateApply::new();
    state.write_project_private_key("acme");
    let with_bob = STATE_WITH_PROJECT.replacen(
        r#""users": {"#,
        r#""users": { "bob": { "username": "bob", "name": "Bob", "email": "bob@x.io" },"#,
        1,
    );
    state.apply(&db, &with_bob, true).await.unwrap();
    let project = test_db.rows::<EProject>().await.remove(0);
    let bob = test_db
        .rows::<EUser>()
        .await
        .into_iter()
        .find(|user| user.username == "bob")
        .unwrap();
    let task = ensure_build_request_task(&db, &project, 5).await.unwrap();
    let mut created_by_bob = task.clone().into_active_model();
    created_by_bob.created_by = Set(Some(bob.id));
    created_by_bob.managed = Set(false);
    created_by_bob.update(&db).await.unwrap();

    state.apply(&db, STATE_WITH_PROJECT, true).await.unwrap();

    assert_eq!(test_db.find::<EUser>(bob.id).await, None);
    assert_eq!(test_db.rows::<ETask>().await, vec![task]);
    test_db.finish().await;
}
