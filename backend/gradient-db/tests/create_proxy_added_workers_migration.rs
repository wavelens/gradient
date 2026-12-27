/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::ids::EvaluationId;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::shape;
use gradient_migration::{Migrator, MigratorTrait};

const MIGRATION: &str = "m20270411_000000_create_proxy_added_workers";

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
async fn rollback_replaces_only_the_close_reason_that_older_servers_do_not_know() {
    let db = TestDatabase::create().await;
    for (worker, reason) in [("moved", 1), ("removed-by-proxy", 3)] {
        db.ensure_open_worker_connection_id(worker).await;
        db.execute(&format!(
            "UPDATE worker_connection SET reason = {reason}, disconnected_at = now() \
             WHERE worker_id = '{worker}'"
        ))
        .await;
    }

    roll_back_to_before_migration(&db).await;

    assert_eq!(
        db.texts(
            "SELECT concat_ws(' ', worker_id, reason) FROM worker_connection ORDER BY worker_id"
        )
        .await,
        ["moved 1", "removed-by-proxy 0"]
    );
    db.finish().await;
}

#[tokio::test]
async fn only_existing_gradient_ci_registrations_can_manage_workers_after_the_migration() {
    let db = shape()
        .evaluation(EvaluationId::now_v7())
        .worker_registration("gradient-ci")
        .worker_registration("builder")
        .into_database()
        .await;
    let connection = db.connection();
    db.execute("UPDATE worker_registration SET gradient_ci = true WHERE worker_id = 'gradient-ci'")
        .await;
    roll_back_to_before_migration(&db).await;

    Migrator::up(&connection, Some(1))
        .await
        .expect("the migration applies");

    assert_eq!(
        db.texts(
            "SELECT concat_ws(' ', worker_id, can_manage_workers, max_added_workers) \
             FROM worker_registration ORDER BY worker_id"
        )
        .await,
        ["builder f 50", "gradient-ci t 50"]
    );
    db.finish().await;
}
