/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::ids::EvaluationId;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::shape;
use gradient_migration::{Migrator, MigratorTrait};

const MIGRATION: &str = "m20270420_000000_create_sbom_facts";

const TABLES: [&str; 13] = [
    "derivation_read_state",
    "nar_file_kind",
    "package_read_paths",
    "project_derivation_meta",
    "project_derivation_package_name_version",
    "sbom_evaluation_entry_point",
    "sbom_file",
    "sbom_file_pattern_read",
    "sbom_file_text",
    "sbom_symlink_target_paths",
    "sbom_uncached_paths",
    "short_file_hashes",
    "store_path_read_results",
];

async fn existing_tables(db: &TestDatabase) -> Vec<String> {
    let names = TABLES.map(|table| format!("'{table}'")).join(", ");
    db.texts(&format!(
        "SELECT relname::text FROM pg_class WHERE relkind = 'r' AND relname IN ({names}) ORDER BY 1"
    ))
    .await
}

#[tokio::test]
async fn the_sbom_tables_can_be_removed_and_created_again() {
    let db = shape()
        .evaluation(EvaluationId::now_v7())
        .into_database()
        .await;
    let connection = db.connection();
    let migrations = Migrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == MIGRATION)
        .expect("the migration is registered");
    let steps = u32::try_from(migrations.len() - position).expect("few migrations");
    assert_eq!(existing_tables(&db).await, TABLES);

    Migrator::down(&connection, Some(steps))
        .await
        .expect("the migration rolls back");
    assert!(existing_tables(&db).await.is_empty());

    Migrator::up(&connection, None)
        .await
        .expect("the migration applies again");
    assert_eq!(existing_tables(&db).await, TABLES);
    db.finish().await;
}

#[tokio::test]
async fn rows_are_deleted_with_the_row_they_describe() {
    let db = shape()
        .evaluation(EvaluationId::now_v7())
        .into_database()
        .await;
    let names = TABLES
        .map(|table| format!("'{table}'::regclass"))
        .join(", ");

    let without_cascade = db
        .texts(&format!(
            "SELECT conrelid::regclass::text || ' to ' || confrelid::regclass::text \
             FROM pg_constraint \
             WHERE contype = 'f' AND confdeltype <> 'c' AND conrelid IN ({names})"
        ))
        .await;

    assert_eq!(without_cascade, ["sbom_file to sbom_file_text"]);
    db.finish().await;
}
