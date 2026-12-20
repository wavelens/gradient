/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context as _, Result};
use rusqlite::Connection;
use sea_orm::prelude::Uuid;
use sea_orm::{ConnectionTrait, Statement};

use crate::redact::Redactor;
use crate::schema::ManifestRow;
use crate::tables::{
    Row, TableSpec, is_pseudonym_matched_free_text, map_stored_value_to_original_form, redact_value,
};
use gradient_types::StorePathMapper;

pub fn redact_row(
    spec: &TableSpec,
    redactor: &Redactor,
    mapper: &StorePathMapper,
    row: &Row,
) -> Row {
    let row = redact_non_free_text_columns(spec, redactor, mapper, row.clone());
    redact_free_text_columns(spec, redactor, row)
}

/// Free text can match against every pseudonym generated so far. Run this pass over all tables
/// before [`redact_free_text_columns`] to generate every pseudonym first. The matcher can build
/// once instead of once per new pseudonym.
pub fn redact_non_free_text_columns(
    spec: &TableSpec,
    redactor: &Redactor,
    mapper: &StorePathMapper,
    mut row: Row,
) -> Row {
    row.resize(spec.columns.len(), None);
    for (column, cell) in spec.columns.iter().zip(row.iter_mut()) {
        let original = map_stored_value_to_original_form(mapper, spec.name, column, cell.take());
        *cell = if is_pseudonym_matched_free_text(spec.name, column) {
            original
        } else {
            redact_value(redactor, spec.name, column, original)
        };
    }
    row
}

pub fn redact_free_text_columns(spec: &TableSpec, redactor: &Redactor, mut row: Row) -> Row {
    for (column, cell) in spec.columns.iter().zip(row.iter_mut()) {
        if is_pseudonym_matched_free_text(spec.name, column) {
            *cell = redact_value(redactor, spec.name, column, cell.take());
        }
    }
    row
}

pub fn create_table(conn: &Connection, spec: &TableSpec) -> Result<()> {
    conn.execute(spec.ddl, [])
        .with_context(|| format!("create report table {}", spec.name))?;
    Ok(())
}

pub fn write_rows(conn: &Connection, spec: &TableSpec, rows: &[Row]) -> Result<()> {
    let placeholders = (1..=spec.columns.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    // Every column is quoted. `commit` is a reserved word in SQLite, and `position` is one keyword
    // away from the same problem.
    let columns = spec
        .columns
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "INSERT INTO \"{}\" ({columns}) VALUES ({placeholders})",
        spec.name
    );

    let mut stmt = conn
        .prepare(&sql)
        .with_context(|| format!("prepare insert for {}", spec.name))?;
    for row in rows {
        stmt.execute(rusqlite::params_from_iter(row.iter()))
            .with_context(|| format!("insert into {}", spec.name))?;
    }

    Ok(())
}

fn report_scope_query_sql() -> String {
    crate::tables::eval_scope_tables()
        .iter()
        .find(|s| s.name == "evaluation")
        .expect("evaluation spec always present")
        .sql
        .to_string()
}

gradient_db::sql_fn! {
    REPORT_SCOPE_QUERY = report_scope_query_sql,
        params = [EvaluationId];
}

/// The scope is bound as a uuid. Postgres has no `uuid = text` operator, and a text scope fails the
/// whole export with `42883`.
pub fn scope_statement(spec: &TableSpec, scope: Uuid) -> Statement {
    REPORT_SCOPE_QUERY.bind_built(spec.sql, [sea_orm::Value::Uuid(Some(scope))])
}

pub async fn fetch_rows<C: ConnectionTrait>(
    db: &C,
    spec: &TableSpec,
    scope: Uuid,
) -> Result<Vec<Row>> {
    let results = db
        .query_all_raw(scope_statement(spec, scope))
        .await
        .with_context(|| format!("query rows for {}", spec.name))?;

    let mut rows = Vec::with_capacity(results.len());
    for result in &results {
        let mut row = Row::with_capacity(spec.columns.len());
        for i in 0..spec.columns.len() {
            row.push(result.try_get_by_index::<Option<String>>(i).ok().flatten());
        }
        rows.push(row);
    }

    Ok(rows)
}

pub fn manifest_row(spec: &TableSpec, redactor: &Redactor, rows: i64) -> ManifestRow {
    ManifestRow {
        table: spec.name.to_owned(),
        rows_included: rows,
        rows_available: rows,
        scope: spec.scope.to_owned(),
        filter: "none".to_owned(),
        redactions: redaction_summary(spec, redactor),
    }
}

fn redaction_summary(spec: &TableSpec, redactor: &Redactor) -> String {
    let probe = "gradient-report-probe";
    let changed: Vec<&str> = spec
        .columns
        .iter()
        .copied()
        .filter(|c| {
            redact_value(redactor, spec.name, c, Some(probe.to_owned())).is_some_and(|v| v != probe)
        })
        .collect();

    if changed.is_empty() {
        "none".to_owned()
    } else {
        changed.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{ReportOptions, open_report};
    use crate::tables::eval_scope_tables;

    fn spec(name: &str) -> &'static TableSpec {
        eval_scope_tables()
            .iter()
            .find(|s| s.name == name)
            .expect("spec exists")
    }

    fn redactor(identities: bool, packages: bool) -> Redactor {
        Redactor::new(ReportOptions {
            anonymize_identities: identities,
            anonymize_packages: packages,
            include_logs: true,
            include_instance: true,
            include_exec: true,
        })
    }

    fn evaluation_row(repo: &str) -> Row {
        let mut row = vec![None; spec("evaluation").columns.len()];
        row[0] = Some("01a05a38-3276-7252-bc05-c139d9c8a015".into());
        row[2] = Some(repo.into());
        row[5] = Some("7".into());
        row
    }

    #[test]
    fn a_written_row_survives_the_round_trip_with_its_types() {
        let dir = tempfile::tempdir().expect("tempdir");
        let conn = open_report(&dir.path().join("r.db")).expect("open");
        let spec = spec("evaluation");
        create_table(&conn, spec).expect("ddl");
        write_rows(
            &conn,
            spec,
            &[evaluation_row("https://example.invalid/r.git")],
        )
        .expect("write");

        let status: i64 = conn
            .query_row("SELECT status FROM evaluation", [], |r| r.get(0))
            .expect("status");
        assert_eq!(status, 7);
    }

    #[test]
    fn a_table_named_after_a_reserved_word_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let conn = open_report(&dir.path().join("r.db")).expect("open");
        let spec = eval_scope_tables()
            .iter()
            .find(|s| s.name == "commit")
            .expect("commit spec");

        create_table(&conn, spec).expect("ddl");
        write_rows(
            &conn,
            spec,
            &[vec![
                Some("01a05a38-3276-7252-bc05-c139d9c8a015".into()),
                Some("dead".into()),
                None,
                Some("Ada".into()),
                Some("fix the build".into()),
            ]],
        )
        .expect("write");

        let hash: String = conn
            .query_row("SELECT hash FROM \"commit\"", [], |r| r.get(0))
            .expect("hash");
        assert_eq!(hash, "dead");
    }

    #[test]
    fn the_manifest_declares_each_table_s_own_scope() {
        let shared_build_scoped = eval_scope_tables()
            .iter()
            .find(|s| s.name == "build_attempt")
            .expect("spec");
        let row = manifest_row(shared_build_scoped, &redactor(false, false), 7);

        assert_eq!(row.scope, shared_build_scoped.scope);
        assert!(row.scope.contains("other evaluations"), "{}", row.scope);
        assert_eq!(row.filter, "none", "nothing is dropped from the scope");
    }

    #[test]
    fn redact_row_rewrites_only_the_columns_with_a_policy() {
        let spec = spec("evaluation");
        let row = evaluation_row("git@git.supersandro.de:sandro/nixos-config.git");
        let out = redact_row(
            spec,
            &redactor(true, false),
            &crate::tables::identity_store_path_mapper(),
            &row,
        );

        assert_eq!(out[0], row[0], "the id is not identifying");
        assert_eq!(out[5], row[5], "the status is not identifying");
        assert_ne!(out[2], row[2], "the repository is");
        assert!(
            !out[2]
                .as_deref()
                .unwrap_or_default()
                .contains("supersandro")
        );
    }

    #[test]
    fn the_scope_is_bound_as_a_uuid_not_its_text_form() {
        let id = Uuid::now_v7();
        let stmt = scope_statement(spec("evaluation"), id);
        let values = stmt.values.expect("the scope is bound").0;

        assert_eq!(values, vec![sea_orm::Value::Uuid(Some(id))]);
    }

    #[test]
    fn the_manifest_reports_what_was_rewritten_not_what_was_asked() {
        let spec = spec("derivation");
        assert_eq!(redaction_summary(spec, &redactor(true, false)), "none");
        assert_eq!(
            redaction_summary(spec, &redactor(false, true)),
            "name, pname"
        );
    }
}
