/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows::{project, user};
use gradient_migration::{Migrator, MigratorTrait};
use gradient_types::permissions::{Permission, view_mask, write_mask};
use sea_orm::{ActiveModelTrait, IntoActiveModel};
use uuid::Uuid;

const MIGRATION: &str = "m20270420_000002_grant_edit_products";

async fn roll_back_migration(db: &TestDatabase) {
    let migrations = Migrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == MIGRATION)
        .expect("the migration is registered");
    let steps = u32::try_from(migrations.len() - position).expect("few migrations");
    Migrator::down(&db.connection(), Some(steps))
        .await
        .expect("the migration rolls back");
}

async fn database_with_roles(roles: &[(&str, i64)]) -> TestDatabase {
    let db = TestDatabase::create().await;
    user()
        .into_active_model()
        .insert(&db.connection())
        .await
        .expect("the owner is inserted");
    let project = project()
        .into_active_model()
        .insert(&db.connection())
        .await
        .expect("the project is inserted");
    for (name, permission) in roles {
        db.execute(&format!(
            "INSERT INTO role (id, name, project, permission) \
             VALUES ('{}', '{name}', '{}', {permission})",
            Uuid::now_v7(),
            project.id,
        ))
        .await;
    }
    db
}

async fn role_permissions(db: &TestDatabase) -> Vec<String> {
    db.texts(
        "SELECT concat_ws(' ', name, permission) FROM role WHERE project IS NOT NULL ORDER BY name",
    )
    .await
}

fn without_edit_products(permission: i64) -> i64 {
    permission & !Permission::EditProducts.bit()
}

#[tokio::test]
async fn every_role_with_edit_task_gets_edit_products() {
    let (edit_task, write) = (
        Permission::EditTask.bit(),
        without_edit_products(write_mask()),
    );
    let db = database_with_roles(&[("edit", edit_task), ("write", write)]).await;
    roll_back_migration(&db).await;

    Migrator::up(&db.connection(), None)
        .await
        .expect("the migration applies");

    assert_eq!(
        role_permissions(&db).await,
        [
            format!("edit {}", edit_task | Permission::EditProducts.bit()),
            format!("write {}", write_mask()),
        ]
    );
    db.finish().await;
}

#[tokio::test]
async fn a_view_role_does_not_get_edit_products() {
    let db = database_with_roles(&[("view", view_mask())]).await;
    roll_back_migration(&db).await;

    Migrator::up(&db.connection(), None)
        .await
        .expect("the migration applies");

    assert_eq!(
        role_permissions(&db).await,
        [format!("view {}", view_mask())]
    );
    db.finish().await;
}

#[tokio::test]
async fn an_api_key_keeps_its_permissions_on_upgrade() {
    let db = database_with_roles(&[]).await;
    db.execute(&format!(
        "INSERT INTO api (id, owned_by, name, key, last_used_at, created_at, permission, cache_permission) \
         SELECT '{}', id, 'deploy', 'hash', now(), now(), {}, 0 FROM \"user\"",
        Uuid::now_v7(),
        without_edit_products(write_mask()),
    ))
    .await;
    roll_back_migration(&db).await;

    Migrator::up(&db.connection(), None)
        .await
        .expect("the migration applies");

    assert_eq!(
        db.texts("SELECT permission::text FROM api").await,
        [without_edit_products(write_mask()).to_string()]
    );
    db.finish().await;
}

#[tokio::test]
async fn down_removes_the_edit_products_bit() {
    let db = database_with_roles(&[("write", write_mask())]).await;
    let key = Uuid::now_v7();
    db.execute(&format!(
        "INSERT INTO api (id, owned_by, name, key, last_used_at, created_at, permission, cache_permission) \
         SELECT '{key}', id, 'deploy', 'hash', now(), now(), {mask}, 0 FROM \"user\"; \
         INSERT INTO api_key_project_cache_permission (id, api, project, permission) \
         SELECT '{row}', '{key}', id, {mask} FROM project",
        row = Uuid::now_v7(),
        mask = write_mask(),
    ))
    .await;

    roll_back_migration(&db).await;

    let without = without_edit_products(write_mask());
    assert_eq!(role_permissions(&db).await, [format!("write {without}")]);
    assert_eq!(
        db.texts(
            "SELECT permission::text FROM api \
             UNION ALL SELECT permission::text FROM api_key_project_cache_permission"
        )
        .await,
        [without.to_string(), without.to_string()]
    );
    db.finish().await;
}
