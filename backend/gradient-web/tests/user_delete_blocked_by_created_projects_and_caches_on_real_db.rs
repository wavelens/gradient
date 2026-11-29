/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum_test::{TestResponse, TestServer};
use gradient_entity::{cache, project, user};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows;
use gradient_test_support::state::TestState;
use gradient_test_support::web::bearer;
use gradient_types::SessionId;
use gradient_types::ids::*;
use sea_orm::{ActiveModelBehavior, ActiveModelTrait, EntityTrait, IntoActiveModel};
use serde_json::{Value, json};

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

async fn delete_account(server: &TestServer, session: SessionId) -> TestResponse {
    server
        .delete("/api/v1/user")
        .add_header("authorization", bearer(session))
        .json(&json!({ "confirm_username": "testuser" }))
        .await
}

#[tokio::test]
async fn delete_account_conflict_names_own_projects_and_caches_then_succeeds_after_they_are_deleted()
 {
    let db = TestDatabase::create().await;
    insert(
        &db,
        user::Model {
            password: None,
            ..rows::user()
        },
    )
    .await;
    let other = insert(
        &db,
        user::Model {
            id: UserId::now_v7(),
            username: "other".into(),
            email: "other@example.com".into(),
            ..rows::user()
        },
    )
    .await;
    let own_project = insert(&db, rows::project_with_id(ProjectId::now_v7(), "pa")).await;
    let own_cache = insert(
        &db,
        rows::cache_with_id(CacheId::now_v7(), "ca", rows::user().id),
    )
    .await;
    insert(
        &db,
        project::Model {
            created_by: other.id,
            ..rows::project_with_id(ProjectId::now_v7(), "pb")
        },
    )
    .await;
    let session_id = SessionId::now_v7();
    insert(&db, rows::live_session(session_id)).await;
    let server = TestState::new().web_db(db.connection()).server();

    let refused = delete_account(&server, session_id).await;
    assert_eq!(refused.status_code(), 409, "{}", refused.text());
    let message = refused.json::<Value>()["message"]
        .as_str()
        .expect("the refusal has a message")
        .to_owned();
    assert!(message.contains("`pa`"), "{message}");
    assert!(message.contains("`ca`"), "{message}");
    assert!(!message.contains("pb"), "{message}");

    project::Entity::delete_by_id(own_project.id)
        .exec(&db.connection())
        .await
        .expect("the project is deleted");
    cache::Entity::delete_by_id(own_cache.id)
        .exec(&db.connection())
        .await
        .expect("the cache is deleted");

    let deleted = delete_account(&server, session_id).await;
    assert_eq!(deleted.status_code(), 200, "{}", deleted.text());
    assert_eq!(db.rows::<user::Entity>().await, vec![other]);
    db.finish().await;
}
