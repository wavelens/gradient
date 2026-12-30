/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::package_field_override::{self, PackageField};
use gradient_entity::released_sbom::{ReleaseAttachmentStatus, ReleasedSbomListRow};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::shape;
use gradient_migration::{Migrator, MigratorTrait};
use gradient_types::*;
use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel};
use uuid::Uuid;

const MIGRATION: &str = "m20270420_000001_create_products_and_releases";

const TABLES: [&str; 8] = [
    "custom_license",
    "lock_file_parser",
    "manufacturer",
    "package_field_override",
    "product",
    "product_release",
    "project_file_pattern",
    "released_sbom",
];

async fn existing_tables(db: &TestDatabase) -> Vec<String> {
    let names = TABLES.map(|table| format!("'{table}'")).join(", ");
    db.texts(&format!(
        "SELECT relname::text FROM pg_class WHERE relkind = 'r' AND relname IN ({names}) ORDER BY 1"
    ))
    .await
}

async fn insert_a_row_in_every_table(
    db: &TestDatabase,
    evaluation: EvaluationId,
    question: Option<String>,
) {
    let project = db.project_of(evaluation).await;
    let release = db
        .insert_release_for_evaluation(evaluation, Some("1.0"))
        .await;
    db.insert_released_sbom(release).await;
    package_field_override::Model {
        id: PackageFieldOverrideId::now_v7(),
        project,
        release: Some(release),
        answer_key: "gateway".into(),
        field: PackageField::License,
        question,
        expected_text: None,
        other_package_questions: serde_json::json!([]),
        value: serde_json::json!("MIT"),
        reason: None,
        answer_group_id: Uuid::now_v7(),
        replaced_by: None,
        created_at: gradient_types::now(),
        created_by: None,
        undone_at: None,
        undone_by: None,
    }
    .into_active_model()
    .insert(&db.connection())
    .await
    .expect("the answer is inserted");
    db.execute(&format!(
        "INSERT INTO manufacturer (project, name, managed) VALUES ('{project}', 'ACME', false); \
         INSERT INTO custom_license (id, project, license_ref, name, text, managed) \
         VALUES (uuidv7(), '{project}', 'LicenseRef-acme', 'ACME', 'text', false); \
         INSERT INTO lock_file_parser (id, project, name, file_pattern, revision, managed) \
         VALUES (uuidv7(), '{project}', 'deps', '*.deps', 1, false); \
         INSERT INTO project_file_pattern (project, file_pattern, executable, archive, managed) \
         VALUES ('{project}', '*.fw', true, false, false)"
    ))
    .await;
}

#[tokio::test]
async fn tables_with_rows_can_be_removed_and_created_again() {
    let evaluation = EvaluationId::now_v7();
    let db = shape().evaluation(evaluation).into_database().await;
    let connection = db.connection();
    let migrations = Migrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == MIGRATION)
        .expect("the migration is registered");
    let steps = u32::try_from(migrations.len() - position).expect("few migrations");
    let indexes = "SELECT indexname::text FROM pg_indexes WHERE schemaname = 'public' ORDER BY 1";
    let indexes_before = db.texts(indexes).await;
    insert_a_row_in_every_table(&db, evaluation, None).await;
    assert_eq!(existing_tables(&db).await, TABLES);

    Migrator::down(&connection, Some(steps))
        .await
        .expect("the migration rolls back");
    assert!(existing_tables(&db).await.is_empty());

    Migrator::up(&connection, None)
        .await
        .expect("the migration applies again");
    assert_eq!(existing_tables(&db).await, TABLES);
    assert_eq!(db.texts(indexes).await, indexes_before);
    insert_a_row_in_every_table(&db, evaluation, None).await;
    db.finish().await;
}

#[tokio::test]
async fn an_answer_to_a_question_of_8_kb_can_be_stored() {
    let evaluation = EvaluationId::now_v7();
    let db = shape().evaluation(evaluation).into_database().await;
    let question: String = (0..256)
        .map(|_| Uuid::now_v7().simple().to_string())
        .collect();
    assert_eq!(question.len(), 8192);

    insert_a_row_in_every_table(&db, evaluation, Some(question.clone())).await;

    let stored = db
        .texts("SELECT question FROM package_field_override")
        .await;
    assert_eq!(stored, [question]);
    db.finish().await;
}

#[tokio::test]
async fn only_published_sboms_users_evaluations_and_caches_have_another_delete_rule_than_cascade() {
    let db = shape()
        .evaluation(EvaluationId::now_v7())
        .into_database()
        .await;
    let names = TABLES
        .map(|table| format!("'{table}'::regclass"))
        .join(", ");

    let without_cascade = db
        .texts(&format!(
            "SELECT conrelid::regclass::text || '.' || a.attname || ' ' || confdeltype::text \
             FROM pg_constraint \
             JOIN pg_attribute a ON a.attrelid = conrelid AND a.attnum = conkey[1] \
             WHERE contype = 'f' AND confdeltype <> 'c' AND conrelid IN ({names}) ORDER BY 1"
        ))
        .await;

    assert_eq!(
        without_cascade,
        [
            "manufacturer.signing_cache n",
            "package_field_override.created_by n",
            "package_field_override.replaced_by n",
            "package_field_override.undone_by n",
            "product_release.created_by n",
            "product_release.created_by_api_key_id n",
            "product_release.evaluation n",
            "product_release.next_release_build n",
            "product_release.sbom_evaluation n",
            "released_sbom.published_by n",
            "released_sbom.published_by_api_key_id n",
            "released_sbom.release r",
        ]
    );
    db.finish().await;
}

#[tokio::test]
async fn every_foreign_key_of_the_new_tables_has_an_index() {
    let db = shape()
        .evaluation(EvaluationId::now_v7())
        .into_database()
        .await;
    let names = TABLES
        .map(|table| format!("'{table}'::regclass"))
        .join(", ");

    let without_index = db
        .texts(&format!(
            "SELECT conrelid::regclass::text || '.' || a.attname FROM pg_constraint \
             JOIN pg_attribute a ON a.attrelid = conrelid AND a.attnum = conkey[1] \
             WHERE contype = 'f' AND conrelid IN ({names}) \
               AND NOT EXISTS (SELECT 1 FROM pg_index i \
                               WHERE i.indrelid = conrelid AND i.indkey[0] = conkey[1] \
                                 AND coalesce(pg_get_expr(i.indpred, i.indrelid) \
                                              = format('(%s IS NOT NULL)', a.attname), true)) \
             ORDER BY 1"
        ))
        .await;

    assert_eq!(without_index, Vec::<String>::new());
    db.finish().await;
}

#[tokio::test]
async fn a_list_of_published_sboms_reads_without_the_documents() {
    let evaluation = EvaluationId::now_v7();
    let db = shape().evaluation(evaluation).into_database().await;
    let release = db
        .insert_release_for_evaluation(evaluation, Some("1.0"))
        .await;
    let sbom = db.insert_released_sbom(release).await;
    db.execute("UPDATE released_sbom SET attachment_status = 2")
        .await;

    let rows = EReleasedSbom::find()
        .into_partial_model::<ReleasedSbomListRow>()
        .all(&db.connection())
        .await
        .expect("the list is readable");

    assert_eq!(
        rows.iter()
            .map(|row| (row.id, row.attachment_status))
            .collect::<Vec<_>>(),
        [(sbom, Some(ReleaseAttachmentStatus::Attached))]
    );
    db.finish().await;
}

#[tokio::test]
async fn a_product_has_one_next_release_and_no_version_twice() {
    let evaluation = EvaluationId::now_v7();
    let db = shape().evaluation(evaluation).into_database().await;
    db.insert_release_for_evaluation(evaluation, None).await;
    db.insert_release_for_evaluation(evaluation, Some("1.0"))
        .await;

    let copy = "INSERT INTO product_release (id, product, version, packages, serial, created_at) \
                SELECT uuidv7(), product, version, packages, uuidv7(), created_at FROM product_release";
    for filter in ["version IS NULL", "version = '1.0'"] {
        let copied = sea_orm::ConnectionTrait::execute_unprepared(
            &db.connection(),
            &format!("{copy} WHERE {filter}"),
        )
        .await;
        let error = copied.expect_err("a second row is refused").to_string();
        assert!(error.contains("duplicate key"), "{filter}: {error}");
    }
    db.finish().await;
}
