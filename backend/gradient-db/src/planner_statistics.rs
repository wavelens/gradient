/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::{ConnectionTrait, DbErr};

pub const REFRESHED_TABLE_NAMES: [&str; 16] = [
    "derivation",
    "derivation_dependency",
    "derivation_output",
    "derivation_build",
    "build_job",
    "entry_point",
    "dispatched_job",
    "build_attempt",
    "cached_path",
    "cached_path_signature",
    "store_path_content_producer",
    "derivation_input_source",
    "derivation_text",
    "derivation_text_producer",
    "store_path_reference",
    "path_closure_completeness",
];

const MIN_CHANGED_ROWS_SINCE_ANALYZE: i64 = 1000;

crate::sql! {
    pub SELECT_STALE_STATISTICS_TABLES = "SELECT s.relname::text AS table_name \
        FROM pg_stat_user_tables s JOIN pg_class c ON c.oid = s.relid \
        WHERE s.schemaname = current_schema() AND s.relname = ANY($1::text[]) \
          AND s.n_mod_since_analyze > greatest($2::bigint, c.reltuples) \
        ORDER BY s.relname",
        params = [Texts("derivation", REFRESHED_TABLE_NAMES.len()), Int(1000)],
        tier = Hot;
}

crate::sql_fn! {
    pub ANALYZE_TABLES = || analyze_tables_sql(&REFRESHED_TABLE_NAMES),
        params = [],
        tier = Sweep;
}

// A DO block can run ANALYZE for all tables in one transaction. A bare ANALYZE of multiple tables
// can take one commit per table, plus two more commits, one before and one after.
fn analyze_tables_sql<T: AsRef<str>>(tables: &[T]) -> String {
    let tables: Vec<&str> = tables.iter().map(AsRef::as_ref).collect();
    format!("DO $$ BEGIN ANALYZE {}; END $$", tables.join(", "))
}

pub async fn tables_needing_analyze(db: &impl ConnectionTrait) -> Result<Vec<String>, DbErr> {
    let names: Vec<String> = REFRESHED_TABLE_NAMES.map(str::to_owned).to_vec();
    db.query_all_raw(
        SELECT_STALE_STATISTICS_TABLES.bind([names.into(), MIN_CHANGED_ROWS_SINCE_ANALYZE.into()]),
    )
    .await?
    .iter()
    .map(|row| row.try_get("", "table_name"))
    .collect()
}

pub async fn analyze_outdated_tables(db: &impl ConnectionTrait) -> Result<Vec<String>, DbErr> {
    let tables = tables_needing_analyze(db).await?;
    if !tables.is_empty() {
        let statement = ANALYZE_TABLES.bind_built(analyze_tables_sql(&tables), []);
        db.execute_unprepared(&statement.sql).await?;
    }
    Ok(tables)
}

#[cfg(test)]
mod tests {
    use gradient_fixtures::database::TestDatabase;

    use super::*;

    async fn insert_derivations(db: &TestDatabase, numbers: std::ops::RangeInclusive<u32>) {
        db.execute(&format!(
            "INSERT INTO derivation (id, hash, name, architecture, inputs_recorded, created_at) \
             SELECT uuidv7(), lpad(g::text, 32, '0'), 'd', '', false, now() \
             FROM generate_series({}, {}) g; \
             SELECT pg_stat_force_next_flush()",
            numbers.start(),
            numbers.end()
        ))
        .await;
    }

    #[tokio::test]
    async fn a_table_that_grew_from_empty_to_two_thousand_rows_is_analysed() {
        let db = TestDatabase::create().await;
        insert_derivations(&db, 1..=2000).await;

        let analysed = analyze_outdated_tables(&db.connection()).await.unwrap();

        assert_eq!(analysed, ["derivation"]);
        let row_estimate = db
            .texts("SELECT reltuples::bigint::text FROM pg_class WHERE relname = 'derivation'")
            .await;
        assert_eq!(row_estimate, ["2000"]);
        let again = analyze_outdated_tables(&db.connection()).await.unwrap();
        assert_eq!(again, Vec::<String>::new());
        db.finish().await;
    }

    #[tokio::test]
    async fn reference_and_source_tables_that_grew_from_empty_are_analysed() {
        let db = TestDatabase::create().await;
        insert_derivations(&db, 1..=1).await;
        db.execute(
            "INSERT INTO store_path_reference (referrer, referenced) \
             SELECT lpad(g::text, 32, '0'), lpad((g + 1)::text, 32, '0') \
             FROM generate_series(1, 2000) g; \
             INSERT INTO path_closure_completeness (hash) \
             SELECT lpad(g::text, 32, '0') FROM generate_series(1, 2000) g \
             ON CONFLICT DO NOTHING; \
             INSERT INTO derivation_input_source (derivation, hash, store_path, created_at) \
             SELECT d.id, lpad(g::text, 32, '0'), \
                    '/nix/store/' || lpad(g::text, 32, '0') || '-source', now() \
             FROM derivation d, generate_series(1, 2000) g; \
             SELECT pg_stat_force_next_flush()",
        )
        .await;

        let analysed = analyze_outdated_tables(&db.connection()).await.unwrap();

        assert_eq!(
            analysed,
            [
                "derivation_input_source",
                "path_closure_completeness",
                "store_path_reference"
            ]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn a_table_with_more_changes_than_the_floor_but_fewer_than_its_analysed_rows_is_left_alone()
     {
        let db = TestDatabase::create().await;
        insert_derivations(&db, 1..=2000).await;
        db.execute("ANALYZE derivation").await;
        insert_derivations(&db, 2001..=3500).await;

        let analysed = analyze_outdated_tables(&db.connection()).await.unwrap();

        assert_eq!(analysed, Vec::<String>::new());
        db.finish().await;
    }
}
