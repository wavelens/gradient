/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use axum_test::TestServer;
use gradient_entity::{project, role, ssh_key};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::project_id;
use gradient_fixtures::rows;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::ids::*;
use gradient_types::permissions::{Permission, mask_from};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, ModelTrait, QueryFilter,
};
use serde_json::{Value, json};

const ED25519: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHfwJ61+Nu5yJhfB3PfAyywWMtpJcwybHAVPzGWnPQ6v test";
const ED25519_FINGERPRINT: &str = "SHA256:oriknbp5Jg0jqvSVYJ2XG6wWsyBelapZTV+AMQTOowo";
const PROJECT_KEYS: &str = "/api/v1/projects/test-project/ssh-keys";

struct Instance {
    db: TestDatabase,
    server: TestServer,
    auth: String,
}

async fn start_with_caller_project_permissions(permissions: &[Permission]) -> Instance {
    let db = TestDatabase::create().await;
    let conn = db.connection();
    rows::user()
        .into_active_model()
        .insert(&conn)
        .await
        .expect("the test step works");
    let session = SessionId::now_v7();
    rows::live_session(session)
        .into_active_model()
        .insert(&conn)
        .await
        .expect("the test step works");
    rows::project()
        .into_active_model()
        .insert(&conn)
        .await
        .expect("the test step works");
    let caller_role = role::Model {
        id: RoleId::now_v7(),
        name: "Caller".into(),
        project: Some(project_id()),
        permission: mask_from(permissions),
        managed: false,
    }
    .into_active_model()
    .insert(&conn)
    .await
    .expect("the test step works");
    rows::project_member(caller_role.id)
        .into_active_model()
        .insert(&conn)
        .await
        .expect("the test step works");
    let server = TestState::new()
        .web_db(conn.clone())
        .worker_db(conn)
        .cli(|cli| cli.ssh.enable = true)
        .server();
    Instance {
        db,
        server,
        auth: bearer(session),
    }
}

async fn add_project_key(instance: &Instance, permissions: &[&str]) -> axum_test::TestResponse {
    instance
        .server
        .post(PROJECT_KEYS)
        .add_header("authorization", instance.auth.clone())
        .json(&json!({ "name": "deploy", "public_key": ED25519, "permissions": permissions }))
        .await
}

async fn project_keys(instance: &Instance) -> Vec<ssh_key::Model> {
    ssh_key::Entity::find()
        .filter(ssh_key::Column::OwnedByProject.is_not_null())
        .all(&instance.db.connection())
        .await
        .expect("the test step works")
}

#[tokio::test]
async fn a_member_without_login_key_permission_gets_403_on_project_login_keys() {
    let instance = start_with_caller_project_permissions(&[
        Permission::ViewProject,
        Permission::TriggerEvaluation,
        Permission::ManageSshKey,
    ])
    .await;

    let listed = instance
        .server
        .get(PROJECT_KEYS)
        .add_header("authorization", instance.auth.clone())
        .await;
    let added = add_project_key(&instance, &["triggerEvaluation"]).await;

    listed.assert_status(StatusCode::FORBIDDEN);
    added.assert_status(StatusCode::FORBIDDEN);
    assert!(project_keys(&instance).await.is_empty());
    instance.db.finish().await;
}

#[tokio::test]
async fn a_project_ssh_key_holds_only_permissions_of_its_creator_and_is_listed() {
    let instance = start_with_caller_project_permissions(&[
        Permission::ViewProject,
        Permission::ManageProjectApiAndLoginKeys,
        Permission::TriggerEvaluation,
    ])
    .await;

    let refused = add_project_key(&instance, &["openJobTerminal"]).await;
    let unchecked_over_ssh = add_project_key(&instance, &["manageProjectApiAndLoginKeys"]).await;
    let server_wide = add_project_key(&instance, &["createProject"]).await;
    let added = add_project_key(&instance, &["triggerEvaluation"]).await;
    let listed = instance
        .server
        .get(PROJECT_KEYS)
        .add_header("authorization", instance.auth.clone())
        .await;

    refused.assert_status(StatusCode::FORBIDDEN);
    server_wide.assert_status(StatusCode::BAD_REQUEST);
    unchecked_over_ssh.assert_status(StatusCode::BAD_REQUEST);
    added.assert_status_ok();
    let keys = listed.json::<Value>()["message"].clone();
    assert_eq!(keys[0]["fingerprint"], ED25519_FINGERPRINT);
    assert_eq!(
        keys[0]["permissions"],
        json!(["viewProject", "triggerEvaluation"])
    );
    let stored = project_keys(&instance).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(
        stored[0].permission,
        Some(mask_from(&[
            Permission::ViewProject,
            Permission::TriggerEvaluation
        ]))
    );
    instance.db.finish().await;
}

#[tokio::test]
async fn a_fingerprint_of_a_user_key_is_refused_for_a_project_key_and_the_reverse() {
    let instance = start_with_caller_project_permissions(&[
        Permission::ViewProject,
        Permission::ManageProjectApiAndLoginKeys,
        Permission::TriggerEvaluation,
    ])
    .await;

    let user_key = instance
        .server
        .post("/api/v1/user/ssh-keys")
        .add_header("authorization", instance.auth.clone())
        .json(&json!({ "name": "laptop", "public_key": ED25519 }))
        .await;
    let project_key = add_project_key(&instance, &["triggerEvaluation"]).await;

    user_key.assert_status_ok();
    project_key.assert_status(StatusCode::CONFLICT);
    assert!(project_keys(&instance).await.is_empty());

    let conn = instance.db.connection();
    ssh_key::Entity::delete_many()
        .filter(ssh_key::Column::OwnedBy.is_not_null())
        .exec(&conn)
        .await
        .expect("the test step works");
    add_project_key(&instance, &["triggerEvaluation"])
        .await
        .assert_status_ok();
    let user_key = instance
        .server
        .post("/api/v1/user/ssh-keys")
        .add_header("authorization", instance.auth.clone())
        .json(&json!({ "name": "laptop", "public_key": ED25519 }))
        .await;

    user_key.assert_status(StatusCode::CONFLICT);
    assert!(
        ssh_key::Entity::find()
            .filter(ssh_key::Column::OwnedBy.is_not_null())
            .all(&conn)
            .await
            .expect("the test step works")
            .is_empty()
    );
    instance.db.finish().await;
}

#[tokio::test]
async fn deleting_a_project_ssh_key_or_its_project_removes_the_key() {
    let instance = start_with_caller_project_permissions(&[
        Permission::ViewProject,
        Permission::ManageProjectApiAndLoginKeys,
        Permission::TriggerEvaluation,
    ])
    .await;
    let added = add_project_key(&instance, &["triggerEvaluation"]).await;
    let id = added.json::<Value>()["message"]["id"]
        .as_str()
        .expect("the test step works")
        .to_owned();

    instance
        .server
        .delete(&format!("{PROJECT_KEYS}/{id}"))
        .add_header("authorization", instance.auth.clone())
        .await
        .assert_status_ok();
    assert!(project_keys(&instance).await.is_empty());

    add_project_key(&instance, &["triggerEvaluation"])
        .await
        .assert_status_ok();
    let conn = instance.db.connection();
    project::Entity::find_by_id(project_id())
        .one(&conn)
        .await
        .expect("the test step works")
        .expect("the test step works")
        .delete(&conn)
        .await
        .expect("the test step works");

    assert!(project_keys(&instance).await.is_empty());
    instance.db.finish().await;
}
