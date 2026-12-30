/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows::{project, user};
use gradient_migration::{Migrator, MigratorTrait};
use sea_orm::{ActiveModelTrait, IntoActiveModel};
use uuid::Uuid;

const FIRST_MIGRATION: &str = "m20270329_000000_accounts_add_team_roles_to_access_views";
const EVERY_EARLIER_PERMISSION: i64 = 3_964_927;
const USE_SECRETS: i64 = 1 << 22;
const EDIT_PRODUCTS: i64 = 1 << 23;

async fn rollback_before_migration(db: &TestDatabase, name: &str) {
    let migrations = Migrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == name)
        .expect("the migration is registered");
    let steps = u32::try_from(migrations.len() - position).expect("few migrations");
    Migrator::down(&db.connection(), Some(steps))
        .await
        .expect("the migrations roll back");
}

#[tokio::test]
async fn only_roles_with_every_earlier_permission_may_use_secrets_after_the_upgrade() {
    let db = TestDatabase::create().await;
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
    db.execute(&format!(
        "UPDATE project SET created_by = NULL WHERE id = '{}'",
        project.id
    ))
    .await;

    rollback_before_migration(&db, FIRST_MIGRATION).await;
    assert_eq!(
        db.texts("SELECT created_by::text FROM project").await,
        vec![owner.id.to_string()],
    );
    for (name, permission) in [
        ("full", EVERY_EARLIER_PERMISSION),
        ("partial", EVERY_EARLIER_PERMISSION - 1),
    ] {
        db.execute(&format!(
            "INSERT INTO role (id, name, project, permission) VALUES ('{}', '{name}', '{}', {permission})",
            Uuid::now_v7(),
            project.id,
        ))
        .await;
    }

    Migrator::up(&db.connection(), None).await.unwrap();

    assert_eq!(
        db.texts(
            "SELECT concat_ws(' ', name, permission) FROM role WHERE project IS NOT NULL ORDER BY name"
        )
        .await,
        vec![
            format!("full {}", EVERY_EARLIER_PERMISSION | USE_SECRETS | EDIT_PRODUCTS),
            format!("partial {}", (EVERY_EARLIER_PERMISSION - 1) | EDIT_PRODUCTS),
        ],
    );
    db.finish().await;
}
