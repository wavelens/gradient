/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_fixtures::database::TestDatabase;
use gradient_migration::{Migrator, MigratorTrait};

const MIGRATION: &str = "m20270418_000000_disable_vacuum_truncate_on_churn_tables";
const INSERTED_ROWS: [(&str, &str); 4] = [
    (
        "derivation_build_pending_missing_runtime_deps_recheck",
        "(derivation) VALUES (gen_random_uuid())",
    ),
    (
        "evaluation_shared_build_delta",
        "(evaluation, named, active, failed, queued, building) \
         VALUES (gen_random_uuid(), 1, 1, 0, 0, 0)",
    ),
    (
        "nar_awaiting_store_path",
        "(cached_path_id) VALUES (gen_random_uuid())",
    ),
    (
        "store_path_pending_runtime_dependency_recheck",
        "(hash) VALUES (repeat('a', 32))",
    ),
];

async fn tables_with_file_shortened_by_vacuum(db: &TestDatabase) -> Vec<&'static str> {
    let mut shortened = Vec::new();
    for (table, row) in INSERTED_ROWS {
        db.execute(&format!("INSERT INTO {table} {row}; DELETE FROM {table}"))
            .await;
        db.execute(&format!("VACUUM {table}")).await;
        if db
            .texts(&format!("SELECT pg_relation_size('{table}')::text"))
            .await
            == ["0"]
        {
            shortened.push(table);
        }
    }
    shortened
}

#[tokio::test]
async fn vacuum_keeps_the_file_size_of_emptied_tables_until_the_migration_is_rolled_back() {
    let db = TestDatabase::create().await;
    for (table, _) in INSERTED_ROWS {
        let foreign_keys = format!(
            "SELECT quote_ident(conname) FROM pg_constraint \
             WHERE conrelid = '{table}'::regclass AND contype = 'f'"
        );
        for foreign_key in db.texts(&foreign_keys).await {
            db.execute(&format!(
                "ALTER TABLE {table} DROP CONSTRAINT {foreign_key}"
            ))
            .await;
        }
    }

    assert_eq!(
        tables_with_file_shortened_by_vacuum(&db).await,
        Vec::<&str>::new()
    );

    let migrations = Migrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == MIGRATION)
        .expect("the migration is registered");
    let steps = u32::try_from(migrations.len() - position).expect("few migrations");
    Migrator::down(&db.connection(), Some(steps))
        .await
        .expect("the migrations roll back");

    assert_eq!(
        tables_with_file_shortened_by_vacuum(&db).await,
        INSERTED_ROWS.map(|(table, _)| table)
    );
    db.finish().await;
}
