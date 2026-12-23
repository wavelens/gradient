/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

use axum::http::StatusCode;
use axum_test::TestServer;
use gradient_entity::pending_delivery::PendingDeliveryKind;
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_entity::{
    cache, cache_upstream, cache_user, pending_delivery, project, project_cache, project_user,
    task, task_trigger,
};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_fixtures::test_date;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::consts::{
    BASE_CACHE_ROLE_ADMIN_ID, BASE_ROLE_ADMIN_ID, DEFAULT_TASK_WILDCARD, NIXOS_CACHE_URL,
};
use gradient_types::ids::*;
use gradient_types::triggers::{ChangedFilePathFilter, TriggerConfig};
use sea_orm::{ActiveModelBehavior, ActiveModelTrait, EntityTrait, IntoActiveModel};
use serde_json::{Value, json};
use uuid::Uuid;

struct Instance {
    db: TestDatabase,
    server: TestServer,
    auth: String,
}

async fn insert<M: IntoActiveModel<A>, A: ActiveModelTrait + ActiveModelBehavior + Send>(
    db: &TestDatabase,
    row: M,
) where
    <A::Entity as EntityTrait>::Model: IntoActiveModel<A>,
{
    row.into_active_model()
        .insert(&db.connection())
        .await
        .unwrap();
}

async fn instance() -> Instance {
    let db = TestDatabase::create().await;
    insert(&db, rows::user()).await;
    insert(&db, rows::admin_role()).await;
    let session = SessionId::now_v7();
    insert(&db, rows::live_session(session)).await;

    let crypt = std::env::temp_dir().join(format!("gradient-test-crypt-{}", Uuid::now_v7()));
    std::fs::write(&crypt, "this-is-a-32-byte-crypt-key!!!!").unwrap();
    let server = TestState::new()
        .web_db(db.connection())
        .cli(|cli| cli.secrets.crypt_file = crypt.to_string_lossy().into_owned())
        .server();
    Instance {
        db,
        server,
        auth: bearer(session),
    }
}

async fn create_project(instance: &Instance, body: Value) -> axum_test::TestResponse {
    instance
        .server
        .put("/api/v1/projects")
        .add_header("authorization", &instance.auth)
        .json(&body)
        .await
}

#[tokio::test]
async fn a_repository_url_creates_project_task_triggers_cache_subscription_and_queued_evaluation() {
    let instance = instance().await;

    let res = create_project(
        &instance,
        json!({ "repository_url": "https://github.com/numtide/treefmt-nix.git" }),
    )
    .await;

    res.assert_status_ok();
    let projects = instance.db.rows::<project::Entity>().await;
    assert_eq!(projects.len(), 1);
    let project = &projects[0];
    assert_eq!(
        (project.name.as_str(), project.display_name.as_str()),
        ("treefmt-nix", "treefmt-nix")
    );
    assert_eq!(res.json::<Value>()["message"]["id"], project.id.to_string());
    assert_eq!(
        instance.db.rows::<project_user::Entity>().await[0].role,
        BASE_ROLE_ADMIN_ID
    );

    let tasks = instance.db.rows::<task::Entity>().await;
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert_eq!(task.project, project.id);
    assert_eq!(task.name, "treefmt-nix");
    assert_eq!(
        task.repository,
        "https://github.com/numtide/treefmt-nix.git"
    );
    assert_eq!(task.wildcard, DEFAULT_TASK_WILDCARD);

    let triggers = instance.db.rows::<task_trigger::Entity>().await;
    assert_eq!(triggers.len(), 1);
    assert!(triggers[0].is_default);
    assert_eq!(
        TriggerConfig::parse_row(triggers[0].trigger_type, &triggers[0].config).unwrap(),
        TriggerConfig::Polling {
            interval_secs: 300,
            branch: None,
            path_filter: ChangedFilePathFilter::default(),
        }
    );

    let caches = instance.db.rows::<cache::Entity>().await;
    assert_eq!(caches.len(), 1);
    assert_eq!(caches[0].name, "testuser");
    assert_eq!(caches[0].created_by, Some(rows::user().id));
    let cache_admins = instance.db.rows::<cache_user::Entity>().await;
    assert_eq!(
        cache_admins
            .iter()
            .map(|member| (member.cache, member.user, member.role))
            .collect::<Vec<_>>(),
        vec![(caches[0].id, rows::user().id, BASE_CACHE_ROLE_ADMIN_ID)]
    );
    let upstreams = instance.db.rows::<cache_upstream::Entity>().await;
    assert_eq!(upstreams.len(), 1);
    assert_eq!(upstreams[0].url.as_deref(), Some(NIXOS_CACHE_URL));

    let subscriptions = instance.db.rows::<project_cache::Entity>().await;
    assert_eq!(subscriptions.len(), 1);
    assert_eq!(
        (subscriptions[0].project, subscriptions[0].cache),
        (project.id, caches[0].id)
    );
    assert_eq!(subscriptions[0].mode, CacheSubscriptionMode::ReadWrite);

    let queued: Vec<_> = instance
        .db
        .rows::<pending_delivery::Entity>()
        .await
        .into_iter()
        .filter(|delivery| delivery.kind == PendingDeliveryKind::TriggerFire)
        .collect();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].payload["trigger"], triggers[0].id.to_string());
    instance.db.finish().await;
}

#[tokio::test]
async fn a_repository_start_subscribes_to_the_oldest_administered_cache_and_suffixes_a_taken_name()
{
    let instance = instance().await;
    insert(&instance.db, rows::project()).await;
    let newer = CacheId::now_v7();
    let older = CacheId::now_v7();
    insert(
        &instance.db,
        cache::Model {
            created_at: test_date() + chrono::Duration::days(1),
            ..rows::cache_with_id(newer, "newer", rows::user().id)
        },
    )
    .await;
    insert(
        &instance.db,
        rows::cache_with_id(older, "older", rows::user().id),
    )
    .await;
    for cache in [newer, older] {
        insert(
            &instance.db,
            rows::cache_member_in(cache, BASE_CACHE_ROLE_ADMIN_ID),
        )
        .await;
    }

    create_project(
        &instance,
        json!({ "repository_url": "git@github.com:acme/test-project.git" }),
    )
    .await
    .assert_status_ok();

    let created = instance
        .db
        .rows::<project::Entity>()
        .await
        .into_iter()
        .find(|project| project.id != rows::project().id)
        .unwrap();
    assert_eq!(created.name, "test-project-2");
    assert_eq!(instance.db.rows::<cache::Entity>().await.len(), 2);
    let subscriptions = instance.db.rows::<project_cache::Entity>().await;
    assert_eq!(
        subscriptions
            .iter()
            .map(|subscription| (subscription.project, subscription.cache))
            .collect::<Vec<_>>(),
        vec![(created.id, older)]
    );
    instance.db.finish().await;
}

#[tokio::test]
async fn a_failing_repository_start_leaves_nothing_behind() {
    let instance = instance().await;
    for attempt in 1..=100 {
        let name = match attempt {
            1 => "testuser".to_owned(),
            _ => format!("testuser-{attempt}"),
        };
        insert(
            &instance.db,
            cache::Model {
                active: false,
                ..rows::cache_with_id(CacheId::now_v7(), &name, rows::user().id)
            },
        )
        .await;
    }

    create_project(&instance, json!({ "repository_url": "not a repository" }))
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    create_project(
        &instance,
        json!({ "repository_url": "https://github.com/acme/app" }),
    )
    .await
    .assert_status(StatusCode::CONFLICT);

    assert!(instance.db.rows::<project::Entity>().await.is_empty());
    assert!(instance.db.rows::<project_user::Entity>().await.is_empty());
    assert!(instance.db.rows::<task::Entity>().await.is_empty());
    assert_eq!(instance.db.rows::<cache::Entity>().await.len(), 100);
    assert!(
        instance
            .db
            .rows::<pending_delivery::Entity>()
            .await
            .is_empty()
    );
    instance.db.finish().await;
}

#[tokio::test]
async fn project_from_repository_with_reserved_task_name() {
    let instance = instance().await;

    create_project(
        &instance,
        json!({ "repository_url": "https://github.com/acme/build-request" }),
    )
    .await
    .assert_status_ok();

    assert_eq!(
        instance.db.rows::<project::Entity>().await[0].name,
        "build-request"
    );
    assert_eq!(
        instance.db.rows::<task::Entity>().await[0].name,
        "build-request-2"
    );
    instance.db.finish().await;
}

#[tokio::test]
async fn a_task_without_name_takes_the_next_free_repository_name() {
    let instance = instance().await;
    let created = create_project(
        &instance,
        json!({ "repository_url": "https://github.com/numtide/treefmt-nix.git" }),
    )
    .await;
    assert_eq!(
        created.json::<Value>()["message"]["repository_task_name"],
        "treefmt-nix"
    );

    let res = instance
        .server
        .put("/api/v1/tasks/treefmt-nix")
        .add_header("authorization", &instance.auth)
        .json(&json!({
            "description": "",
            "repository": "https://github.com/numtide/treefmt-nix.git",
            "wildcard": DEFAULT_TASK_WILDCARD,
        }))
        .await;

    res.assert_status_ok();
    assert_eq!(res.json::<Value>()["message"]["name"], "treefmt-nix-2");
    let mut names: Vec<_> = instance
        .db
        .rows::<task::Entity>()
        .await
        .into_iter()
        .map(|task| (task.name, task.display_name))
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            ("treefmt-nix".to_owned(), "treefmt-nix".to_owned()),
            ("treefmt-nix-2".to_owned(), "treefmt-nix".to_owned()),
        ]
    );
    instance.db.finish().await;
}

#[tokio::test]
async fn a_project_without_repository_url_needs_name_and_display_name() {
    let instance = instance().await;

    create_project(&instance, json!({ "display_name": "Only Display" }))
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    assert!(instance.db.rows::<project::Entity>().await.is_empty());
    instance.db.finish().await;
}
