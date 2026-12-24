/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;
use axum_test::TestServer;
use base64::Engine;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_entity::{
    api, api_key_project_cache_permission, cache, project, project_user, session, task, user,
};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::{project_id, task_id};
use gradient_fixtures::rows;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer_for_user;
use gradient_types::consts::{BASE_ROLE_ADMIN_ID, BASE_ROLE_VIEW_ID};
use gradient_types::ids::*;
use gradient_types::permissions::{CachePermission, Permission, PermissionMask};
use gradient_types::{EApi, SessionId};
use gradient_web::authorization::hash_api_key;
use sea_orm::{ActiveModelBehavior, ActiveModelTrait, EntityTrait, IntoActiveModel};
use serde_json::{Value, json};

const KEY_NAME: &str = "nixpkgs-review";

struct Instance {
    db: TestDatabase,
    server: TestServer,
    admin: String,
    viewer: String,
    key: api::Model,
    secret: String,
}

async fn insert<M: IntoActiveModel<A>, A: ActiveModelTrait + ActiveModelBehavior + Send>(
    db: &TestDatabase,
    row: M,
) -> <A::Entity as EntityTrait>::Model
where
    <A::Entity as EntityTrait>::Model: IntoActiveModel<A>,
{
    row.into_active_model()
        .insert(&db.connection())
        .await
        .expect("the row is written")
}

async fn signed_in_user(db: &TestDatabase, user: user::Model) -> String {
    let session_id = SessionId::now_v7();
    insert(
        db,
        session::Model {
            user_id: user.id,
            ..rows::live_session(session_id)
        },
    )
    .await;
    bearer_for_user(user.id, session_id)
}

async fn insert_target(
    db: &TestDatabase,
    api: ApiId,
    target: (Option<ProjectId>, Option<CacheId>),
    permission: PermissionMask,
) {
    insert(
        db,
        api_key_project_cache_permission::Model {
            id: ApiKeyProjectCachePermissionId::now_v7(),
            api,
            project: target.0,
            cache: target.1,
            permission,
        },
    )
    .await;
}

async fn instance_with_project_key() -> Instance {
    let db = TestDatabase::create().await;
    let admin = insert(&db, rows::user()).await;
    let viewer = insert(
        &db,
        user::Model {
            id: UserId::now_v7(),
            username: "viewer".into(),
            name: "Viewer".into(),
            email: "viewer@example.com".into(),
            ..rows::user()
        },
    )
    .await;
    for role in [rows::admin_role(), rows::write_role(), rows::view_role()] {
        insert(&db, role).await;
    }
    insert(&db, rows::project()).await;
    insert(
        &db,
        project::Model {
            id: ProjectId::now_v7(),
            name: "other-project".into(),
            ..rows::project()
        },
    )
    .await;
    insert(&db, rows::project_member(BASE_ROLE_ADMIN_ID)).await;
    insert(
        &db,
        project_user::Model {
            id: ProjectUserId::now_v7(),
            user: viewer.id,
            ..rows::project_member(BASE_ROLE_VIEW_ID)
        },
    )
    .await;
    insert(&db, rows::task()).await;
    insert(&db, rows::cache()).await;
    insert(
        &db,
        rows::cache_member(gradient_types::consts::BASE_CACHE_ROLE_ADMIN_ID),
    )
    .await;
    let other_cache = insert(
        &db,
        cache::Model {
            id: CacheId::now_v7(),
            name: "other-cache".into(),
            ..rows::cache()
        },
    )
    .await
    .id;
    insert(
        &db,
        rows::project_cache_link(
            ProjectCacheId::now_v7(),
            project_id(),
            rows::cache().id,
            CacheSubscriptionMode::ReadWrite,
        ),
    )
    .await;

    let secret = "p".repeat(64);
    let now = gradient_types::now();
    let key = insert(
        &db,
        api::Model {
            id: ApiId::now_v7(),
            owned_by: None,
            owned_by_project: Some(project_id()),
            name: KEY_NAME.into(),
            key: hash_api_key(&secret),
            last_used_at: now,
            created_at: now,
            ..Default::default()
        },
    )
    .await;
    insert_target(
        &db,
        key.id,
        (Some(project_id()), None),
        Permission::ViewProject.bit() | Permission::TriggerEvaluation.bit(),
    )
    .await;
    insert_target(
        &db,
        key.id,
        (None, Some(rows::cache().id)),
        CachePermission::ViewCache.bit(),
    )
    .await;
    insert_target(
        &db,
        key.id,
        (None, Some(other_cache)),
        CachePermission::ViewCache.bit(),
    )
    .await;

    let admin_auth = signed_in_user(&db, admin).await;
    let viewer_auth = signed_in_user(&db, viewer).await;
    let server = TestState::new().web_db(db.connection()).server();
    Instance {
        db,
        server,
        admin: admin_auth,
        viewer: viewer_auth,
        key,
        secret: format!("Bearer GRAD{secret}"),
    }
}

async fn get(instance: &Instance, path: &str, auth: &str) -> axum_test::TestResponse {
    instance
        .server
        .get(&format!("/api/v1{path}"))
        .add_header("authorization", auth.to_owned())
        .await
}

#[tokio::test]
async fn an_account_with_created_objects_is_kept_and_the_answer_lists_the_objects() {
    let instance = instance_with_project_key().await;
    instance
        .db
        .execute("UPDATE \"user\" SET password = NULL WHERE username = 'viewer'")
        .await;
    instance
        .db
        .execute("UPDATE task SET created_by = (SELECT id FROM \"user\" WHERE username = 'viewer')")
        .await;
    let delete = || {
        instance
            .server
            .delete("/api/v1/user")
            .add_header("authorization", instance.viewer.clone())
            .json(&json!({ "confirm_username": "viewer" }))
    };

    let refused = delete().await;
    refused.assert_status(StatusCode::CONFLICT);
    let message = refused.json::<Value>()["message"].to_string();
    assert!(message.contains("task test-task"), "{message}");

    instance
        .db
        .execute("UPDATE task SET created_by = (SELECT id FROM \"user\" WHERE username <> 'viewer' LIMIT 1)")
        .await;
    delete().await.assert_status_ok();
    instance.db.finish().await;
}

#[tokio::test]
async fn a_project_key_reaches_the_task_evaluation_of_its_project() {
    let instance = instance_with_project_key().await;

    let response = instance
        .server
        .post("/api/v1/tasks/test-project/test-task/evaluate")
        .add_header("authorization", instance.secret.clone())
        .json(&json!({ "commit": "a".repeat(40) }))
        .await;

    response.assert_status_bad_request();
    assert_eq!(response.json::<Value>()["code"], "repository_unreachable");
    instance.db.finish().await;
}

#[tokio::test]
async fn a_project_key_is_refused_without_an_active_evaluator() {
    let instance = instance_with_project_key().await;
    let server = TestState::new()
        .web_db(instance.db.connection())
        .config(|config| config.trust.require_active_evaluator = true)
        .server();
    let read = async || {
        server
            .get("/api/v1/projects/test-project")
            .add_header("authorization", instance.secret.clone())
            .await
    };
    let evaluate = async || {
        server
            .post("/api/v1/tasks/test-project/test-task/evaluate")
            .add_header("authorization", instance.secret.clone())
            .json(&json!({ "commit": "a".repeat(40) }))
            .await
    };
    read().await.assert_status_ok();

    instance
        .db
        .execute("UPDATE \"user\" SET active = false WHERE username <> 'viewer'")
        .await;

    read().await.assert_status_forbidden();
    let refused = evaluate().await;
    refused.assert_status_forbidden();
    assert!(
        refused.json::<Value>()["message"]
            .as_str()
            .is_some_and(|message| message.contains("active account"))
    );
    instance.db.finish().await;
}

#[tokio::test]
async fn an_evaluation_started_by_a_project_key_names_the_key() {
    let instance = instance_with_project_key().await;
    let commit = insert(&instance.db, rows::build_request_commit()).await;
    let evaluation = insert(
        &instance.db,
        gradient_entity::evaluation::Model {
            status: EvaluationStatus::Completed,
            started_by: None,
            started_by_api_key_id: Some(instance.key.id),
            ..rows::queued_evaluation(task_id(), commit.id)
        },
    )
    .await;

    let response = get(
        &instance,
        &format!("/evals/{}", evaluation.id),
        &instance.secret,
    )
    .await;
    response.assert_status_ok();
    assert_eq!(
        response.json::<Value>()["message"]["started_by_key"],
        json!({ "kind": "api_key", "name": KEY_NAME })
    );

    let response = get(
        &instance,
        "/tasks/test-project/test-task/evaluations",
        &instance.admin,
    )
    .await;
    response.assert_status_ok();
    let listed = response.json::<Value>();
    assert_eq!(
        listed["message"][0]["started_by_key"],
        json!({ "kind": "api_key", "name": KEY_NAME }),
        "{listed}"
    );
    instance.db.finish().await;
}

#[tokio::test]
async fn an_evaluation_aborted_by_a_project_key_names_the_key() {
    let instance = instance_with_project_key().await;
    let commit = insert(&instance.db, rows::build_request_commit()).await;
    let evaluation = insert(
        &instance.db,
        gradient_entity::evaluation::Model {
            status: EvaluationStatus::Aborted,
            abort_reason: Some(gradient_entity::evaluation::AbortReason::User),
            aborted_by_api_key_id: Some(instance.key.id),
            ..rows::queued_evaluation(task_id(), commit.id)
        },
    )
    .await;

    let response = get(
        &instance,
        &format!("/evals/{}", evaluation.id),
        &instance.admin,
    )
    .await;
    response.assert_status_ok();
    assert_eq!(response.json::<Value>()["message"]["aborted_by"], KEY_NAME);

    let response = get(
        &instance,
        "/tasks/test-project/test-task/evaluations",
        &instance.admin,
    )
    .await;
    response.assert_status_ok();
    let listed = response.json::<Value>();
    assert_eq!(listed["message"][0]["aborted_by"], KEY_NAME, "{listed}");
    instance.db.finish().await;
}

#[tokio::test]
async fn a_project_key_gets_403_on_user_routes() {
    let instance = instance_with_project_key().await;

    let response = get(&instance, "/user", &instance.secret).await;

    response.assert_status(StatusCode::FORBIDDEN);
    instance.db.finish().await;
}

#[tokio::test]
async fn a_project_key_gets_403_on_every_method_its_routes_leave_out() {
    let instance = instance_with_project_key().await;
    let build = gradient_types::DerivationBuildId::now_v7();
    let refused = [
        instance.server.delete("/api/v1/projects/test-project"),
        instance.server.patch("/api/v1/caches/test-cache"),
        instance.server.post(&format!("/api/v1/builds/{build}/log")),
    ];
    for request in refused {
        let response = request
            .add_header("authorization", instance.secret.clone())
            .json(&json!({}))
            .await;
        response.assert_status(StatusCode::FORBIDDEN);
        assert!(
            response.text().contains("not a user"),
            "{}",
            response.text()
        );
    }

    get(&instance, &format!("/builds/{build}/log"), &instance.secret)
        .await
        .assert_status_not_found();

    let key_id = json!(instance.db.rows::<EApi>().await[0].id);
    let refusals = instance.db.rows::<gradient_types::EAuditLog>().await;
    let refusals = refusals
        .iter()
        .filter(|row| row.event == "auth.deny")
        .collect::<Vec<_>>();
    assert_eq!(refusals.len(), 3);
    for row in refusals {
        assert_eq!(row.user_id, None);
        assert_eq!(row.metadata.as_ref().unwrap()["api_key_id"], key_id);
    }
    instance.db.finish().await;
}

#[tokio::test]
async fn a_project_key_reaches_only_its_project_and_linked_caches() {
    let instance = instance_with_project_key().await;

    get(&instance, "/projects/test-project", &instance.secret)
        .await
        .assert_status_ok();
    get(&instance, "/caches/test-cache", &instance.secret)
        .await
        .assert_status_ok();
    get(&instance, "/projects/other-project", &instance.secret)
        .await
        .assert_status_not_found();
    get(&instance, "/caches/other-cache", &instance.secret)
        .await
        .assert_status_not_found();
    instance.db.finish().await;
}

#[tokio::test]
async fn a_project_key_reads_badges_downloads_and_channels_of_its_project_only() {
    let instance = instance_with_project_key().await;
    instance
        .db
        .execute("UPDATE public.task SET kind = 1, channel_branch = 'main'")
        .await;
    let key = instance.secret.trim_start_matches("Bearer ");
    let basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("gradient:{key}"))
    );

    instance
        .server
        .get(&format!(
            "/api/v1/tasks/test-project/test-task/badge?token={key}"
        ))
        .await
        .assert_status_ok();
    let download = instance
        .server
        .get(&format!(
            "/api/v1/tasks/test-project/test-task/entry-point-downloads?eval=a&filename=b&token={key}"
        ))
        .await;
    download.assert_status_not_found();
    assert!(
        download.text().contains("Evaluation"),
        "{}",
        download.text()
    );
    let channel = instance
        .server
        .get("/channel/test-project/test-task")
        .add_header("authorization", basic.clone())
        .await;
    assert!(channel.text().contains("Channel updates don't exist yet"));

    instance
        .server
        .get(&format!(
            "/api/v1/tasks/other-project/test-task/badge?token={key}"
        ))
        .await
        .assert_status_not_found();
    let other_channel = instance
        .server
        .get("/channel/other-project/test-task")
        .add_header("authorization", basic)
        .await;
    other_channel.assert_status_not_found();
    assert!(!other_channel.text().contains("Channel updates"));
    instance.db.finish().await;
}

#[tokio::test]
async fn deleting_the_project_deletes_its_keys() {
    let instance = instance_with_project_key().await;
    instance
        .db
        .execute(&format!(
            "DELETE FROM public.project WHERE id = '{}'",
            project_id()
        ))
        .await;

    assert!(instance.db.rows::<EApi>().await.is_empty());
    instance.db.finish().await;
}

#[tokio::test]
async fn only_members_who_manage_project_api_keys_list_project_keys() {
    let instance = instance_with_project_key().await;

    get(
        &instance,
        "/projects/test-project/api-keys",
        &instance.viewer,
    )
    .await
    .assert_status(StatusCode::FORBIDDEN);
    let response = get(
        &instance,
        "/projects/test-project/api-keys",
        &instance.admin,
    )
    .await;
    response.assert_status_ok();
    let keys = response.json::<Value>();
    assert_eq!(keys["message"][0]["name"], KEY_NAME, "{keys}");
    instance.db.finish().await;
}

async fn create_project_key(instance: &Instance, body: Value) -> axum_test::TestResponse {
    instance
        .server
        .post("/api/v1/projects/test-project/api-keys")
        .add_header("authorization", instance.admin.clone())
        .json(&body)
        .await
}

#[tokio::test]
async fn a_project_key_holds_only_its_project_and_linked_caches_without_server_wide_permissions() {
    let instance = instance_with_project_key().await;
    let refused = [
        json!({ "name": "a", "projects": [{ "project": "other-project", "permissions": ["viewProject"] }] }),
        json!({ "name": "b", "caches": [{ "cache": "other-cache", "permissions": ["viewCache"] }] }),
        json!({ "name": "c", "permissions": ["viewProject"] }),
        json!({ "name": "d", "cache_permissions": ["viewCache"] }),
        json!({ "name": "e", "projects": [{ "project": "test-project", "permissions": ["createProject"] }] }),
    ];
    for body in refused {
        create_project_key(&instance, body.clone())
            .await
            .assert_status_bad_request();
    }

    let created = create_project_key(
        &instance,
        json!({
            "name": "deploy",
            "projects": [{ "project": "test-project", "permissions": ["triggerEvaluation"] }],
            "caches": [{ "cache": "test-cache", "permissions": ["viewCache"] }],
        }),
    )
    .await;
    created.assert_status_ok();
    let secret = created.json::<Value>()["message"]
        .as_str()
        .expect("the new key")
        .to_owned();
    get(
        &instance,
        "/projects/test-project",
        &format!("Bearer {secret}"),
    )
    .await
    .assert_status_ok();
    assert!(
        instance
            .db
            .rows::<EApi>()
            .await
            .iter()
            .all(|key| key.owned_by.is_none() && key.owned_by_project == Some(project_id()))
    );
    instance.db.finish().await;
}

#[tokio::test]
async fn a_project_key_gets_no_cache_permission_the_project_lacks_on_that_cache() {
    let instance = instance_with_project_key().await;
    let write_only = insert(
        &instance.db,
        cache::Model {
            id: CacheId::now_v7(),
            name: "write-only-cache".into(),
            ..rows::cache()
        },
    )
    .await
    .id;
    insert(
        &instance.db,
        rows::cache_member_in(write_only, gradient_types::consts::BASE_CACHE_ROLE_ADMIN_ID),
    )
    .await;
    insert(
        &instance.db,
        rows::project_cache_link(
            ProjectCacheId::now_v7(),
            project_id(),
            write_only,
            CacheSubscriptionMode::WriteOnly,
        ),
    )
    .await;

    let refused = create_project_key(
        &instance,
        json!({ "name": "pull", "caches": [{ "cache": "write-only-cache", "permissions": ["viewCache", "readStore"] }] }),
    )
    .await;
    refused.assert_status_bad_request();
    assert!(refused.text().contains("write-only-cache"));
    create_project_key(
        &instance,
        json!({ "name": "push", "caches": [{ "cache": "write-only-cache", "permissions": ["viewCache", "writeStore"] }] }),
    )
    .await
    .assert_status_ok();
    instance.db.finish().await;
}

#[tokio::test]
async fn a_cache_key_holds_only_its_cache() {
    let instance = instance_with_project_key().await;
    let create = |body: Value| {
        instance
            .server
            .post("/api/v1/caches/test-cache/api-keys")
            .add_header("authorization", instance.admin.clone())
            .json(&body)
    };
    for body in [
        json!({ "name": "a", "projects": [{ "project": "test-project", "permissions": ["viewProject"] }] }),
        json!({ "name": "b", "caches": [{ "cache": "other-cache", "permissions": ["viewCache"] }] }),
        json!({ "name": "c", "cache_permissions": ["viewCache"] }),
    ] {
        create(body).await.assert_status_bad_request();
    }

    create(json!({ "name": "push", "caches": [{ "cache": "test-cache", "permissions": ["viewCache", "writeStore"] }] }))
        .await
        .assert_status_ok();
    let listed = get(&instance, "/caches/test-cache/api-keys", &instance.admin).await;
    listed.assert_status_ok();
    assert_eq!(listed.json::<Value>()["message"][0]["name"], "push");
    assert!(
        instance
            .db
            .rows::<EApi>()
            .await
            .iter()
            .any(|key| key.name == "push"
                && key.owned_by.is_none()
                && key.cache_id == Some(rows::cache().id))
    );
    instance.db.finish().await;
}

#[tokio::test]
async fn a_member_cannot_regenerate_or_change_addresses_of_a_project_key_holding_permissions_the_member_lacks()
 {
    let instance = instance_with_project_key().await;
    let writer = insert(
        &instance.db,
        user::Model {
            id: UserId::now_v7(),
            username: "writer".into(),
            name: "Writer".into(),
            email: "writer@example.com".into(),
            ..rows::user()
        },
    )
    .await;
    insert(
        &instance.db,
        project_user::Model {
            id: ProjectUserId::now_v7(),
            user: writer.id,
            ..rows::project_member(gradient_types::consts::BASE_ROLE_WRITE_ID)
        },
    )
    .await;
    let writer = signed_in_user(&instance.db, writer).await;
    create_project_key(
        &instance,
        json!({ "name": "push", "caches": [{ "cache": "test-cache", "permissions": ["viewCache", "writeStore"] }] }),
    )
    .await
    .assert_status_ok();
    let push_key = instance
        .db
        .rows::<EApi>()
        .await
        .into_iter()
        .find(|key| key.name == "push")
        .expect("the push key exists");
    let regenerate = |auth: String| {
        instance
            .server
            .post(&format!(
                "/api/v1/projects/test-project/api-keys/{}/regenerate",
                push_key.id
            ))
            .add_header("authorization", auth)
    };

    let allow_every_address = |auth: String| {
        instance
            .server
            .patch(&format!(
                "/api/v1/projects/test-project/api-keys/{}",
                push_key.id
            ))
            .json(&json!({ "allowed_ips": [] }))
            .add_header("authorization", auth)
    };
    let limit_address = instance
        .server
        .patch(&format!(
            "/api/v1/projects/test-project/api-keys/{}",
            push_key.id
        ))
        .json(&json!({ "allowed_ips": ["203.0.113.7"] }))
        .add_header("authorization", instance.admin.clone())
        .await;
    limit_address.assert_status_ok();

    allow_every_address(writer.clone())
        .await
        .assert_status_forbidden();
    allow_every_address(instance.admin.clone())
        .await
        .assert_status_ok();
    regenerate(writer).await.assert_status_forbidden();
    regenerate(instance.admin.clone()).await.assert_status_ok();
    instance.db.finish().await;
}

#[tokio::test]
async fn rename_api_key_keeps_permissions_when_database_changed_during_request() {
    let instance = instance_with_project_key().await;
    instance
        .db
        .execute(
            "CREATE FUNCTION refuse_write() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'permissions must stay'; END $$; \
             CREATE TRIGGER keep_masks BEFORE UPDATE OF permission, cache_permission ON api \
             FOR EACH ROW EXECUTE FUNCTION refuse_write(); \
             CREATE TRIGGER keep_targets BEFORE INSERT OR UPDATE OR DELETE \
             ON api_key_project_cache_permission \
             FOR EACH ROW EXECUTE FUNCTION refuse_write()",
        )
        .await;

    instance
        .server
        .patch(&format!(
            "/api/v1/projects/test-project/api-keys/{}",
            instance.key.id
        ))
        .json(&json!({ "name": "renamed" }))
        .add_header("authorization", instance.admin.clone())
        .await
        .assert_status_ok();
    assert_eq!(instance.db.rows::<EApi>().await[0].name, "renamed");
    instance.db.finish().await;
}

#[tokio::test]
async fn a_project_key_keeps_no_task_access_outside_its_project() {
    let instance = instance_with_project_key().await;
    insert(
        &instance.db,
        task::Model {
            id: TaskId::now_v7(),
            project: instance
                .db
                .rows::<gradient_types::EProject>()
                .await
                .into_iter()
                .find(|project| project.name == "other-project")
                .expect("the other project")
                .id,
            ..rows::task()
        },
    )
    .await;

    get(
        &instance,
        "/tasks/other-project/test-task",
        &instance.secret,
    )
    .await
    .assert_status_not_found();
    instance.db.finish().await;
}

#[tokio::test]
async fn a_project_key_reads_channels_badges_downloads_and_cache_sessions_of_its_project() {
    use base64::Engine as _;

    let instance = instance_with_project_key().await;
    let read_store = CachePermission::ViewCache.bit() | CachePermission::ReadStore.bit();
    instance
        .db
        .execute(&format!(
            "UPDATE api_key_project_cache_permission SET permission = {read_store} WHERE cache IS NOT NULL"
        ))
        .await;
    let raw_key = instance
        .secret
        .strip_prefix("Bearer ")
        .expect("a bearer header")
        .to_owned();
    let basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("gradient:{raw_key}"))
    );

    instance
        .server
        .get(&format!(
            "/api/v1/tasks/test-project/test-task/badge?token={raw_key}"
        ))
        .await
        .assert_status_ok();

    let download = get(
        &instance,
        "/tasks/test-project/test-task/entry-point-downloads?eval=hello&filename=out",
        &instance.secret,
    )
    .await;
    assert_eq!(download.json::<Value>()["message"], "Evaluation not found");

    let channel = instance
        .server
        .get("/channel/test-project/test-task")
        .add_header("authorization", basic.clone())
        .await;
    let refusal = "This task does not publish a Nix channel";
    assert!(channel.text().contains(refusal), "{}", channel.text());
    let other_channel = instance
        .server
        .get("/channel/other-project/test-task")
        .add_header("authorization", basic)
        .await;
    other_channel.assert_status_not_found();
    assert!(!other_channel.text().contains(refusal));

    let session = |cache: &str| {
        instance
            .server
            .get(&format!("/cache/{cache}/proto"))
            .add_header("authorization", instance.secret.clone())
            .add_header("connection", "upgrade")
            .add_header("upgrade", "websocket")
            .add_header("sec-websocket-version", "13")
            .add_header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
    };
    let own = session(&rows::cache().name).await.status_code();
    assert!(
        ![
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND
        ]
        .contains(&own),
        "{own}"
    );
    session("other-cache").await.assert_status_not_found();
    instance.db.finish().await;
}

async fn cache_websocket_status(instance: &Instance, cache: &str, auth: &str) -> StatusCode {
    let state = TestState::new().web_db(instance.db.connection()).build();
    let router = gradient_web::create_router(state).expect("router");
    TestServer::builder()
        .http_transport()
        .build(router)
        .get(&format!("/cache/{cache}/proto"))
        .add_header("authorization", auth)
        .add_header("connection", "upgrade")
        .add_header("upgrade", "websocket")
        .add_header("sec-websocket-version", "13")
        .add_header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .await
        .status_code()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cache_websocket_accepts_keys_of_every_owner_for_their_cache_only() {
    let instance = instance_with_project_key().await;
    let cache = rows::cache();
    let read = CachePermission::ViewCache.bit() | CachePermission::ReadStore.bit();
    let mut keys = vec![instance.secret.clone()];
    for (name, owner) in [
        ("cache-key", (None, Some(cache.id))),
        ("user-key", (Some(rows::user().id), None)),
    ] {
        let key = insert(
            &instance.db,
            api::Model {
                id: ApiId::now_v7(),
                owned_by: owner.0,
                owned_by_project: None,
                cache_id: owner.1,
                name: name.into(),
                key: hash_api_key(name),
                ..instance.key.clone()
            },
        )
        .await;
        insert_target(&instance.db, key.id, (None, Some(cache.id)), read).await;
        keys.push(format!("Bearer GRAD{name}"));
    }

    for key in &keys {
        assert_eq!(
            cache_websocket_status(&instance, &cache.name, key).await,
            StatusCode::SWITCHING_PROTOCOLS,
            "{key}"
        );
        let other = cache_websocket_status(&instance, "other-cache", key).await;
        assert!(
            [StatusCode::NOT_FOUND, StatusCode::FORBIDDEN].contains(&other),
            "{key} got {other}"
        );
    }
    instance.db.finish().await;
}
