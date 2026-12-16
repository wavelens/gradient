/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows::{cache, project, user};
use gradient_migration::{Migrator, MigratorTrait};
use sea_orm::{ActiveModelTrait, IntoActiveModel};
use uuid::Uuid;

const MIGRATION: &str =
    "m20270228_000000_add_api_key_permissions_ssh_keys_and_evaluation_start_key";

async fn roll_back_to_before_migration(db: &TestDatabase) {
    let migrations = Migrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == MIGRATION)
        .expect("the migration is registered");
    let steps = u32::try_from(migrations.len() - position).expect("few migrations");
    Migrator::down(&db.connection(), Some(steps))
        .await
        .expect("the migrations roll back");
}

#[tokio::test]
async fn pinned_api_keys_become_per_target_permission_rows_with_identical_reach() {
    let db = TestDatabase::create().await;
    let (unpinned, project_pinned, cache_pinned) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let owner = user()
        .into_active_model()
        .insert(&db.connection())
        .await
        .unwrap();
    let project = project()
        .into_active_model()
        .insert(&db.connection())
        .await
        .unwrap();
    let cache = cache()
        .into_active_model()
        .insert(&db.connection())
        .await
        .unwrap();
    roll_back_to_before_migration(&db).await;
    db.execute(&format!(
        "INSERT INTO api (id, owned_by, name, key, last_used_at, created_at, permission, cache_permission, project, cache) VALUES \
         ('{unpinned}', '{owner}', 'all', 'h1', now(), now(), 8191, 3, NULL, NULL), \
         ('{project_pinned}', '{owner}', 'project', 'h2', now(), now(), 5, 3, '{project}', NULL), \
         ('{cache_pinned}', '{owner}', 'cache', 'h3', now(), now(), 0, 7, NULL, '{cache}')",
        owner = owner.id,
        project = project.id,
        cache = cache.id,
    ))
    .await;

    Migrator::up(&db.connection(), None)
        .await
        .expect("the migrations apply");

    assert_eq!(
        db.texts(
            "SELECT concat_ws(' ', name, permission, cache_permission) FROM api ORDER BY name"
        )
        .await,
        vec!["all 8191 3", "cache 0 0", "project 0 3"],
    );
    assert_eq!(
        db.texts(
            "SELECT concat_ws(' ', api, coalesce(project::text, '-'), coalesce(cache::text, '-'), permission) \
             FROM api_key_project_cache_permission ORDER BY permission"
        )
        .await,
        vec![
            format!("{project_pinned} {} - 5", project.id),
            format!("{cache_pinned} - {} 7", cache.id),
        ],
    );
    db.finish().await;
}
