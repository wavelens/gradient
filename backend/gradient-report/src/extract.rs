/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context as _, Result};
use gradient_db::sql::Query;
use rusqlite::Connection;
use sea_orm::prelude::Uuid;
use sea_orm::{ConnectionTrait, Statement, Value};

use crate::schema::{ManifestRow, ReportOptions};
use crate::tables::{Row, SelectParameters, TableSpec};

#[derive(Clone, Debug)]
pub struct ExportAccess {
    pub evaluation: Uuid,
    pub project: Uuid,
    pub superuser: bool,
    pub readable_caches: Vec<Uuid>,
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
    let quoted_columns = spec
        .column_names()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "INSERT INTO \"{}\" ({quoted_columns}) VALUES ({placeholders})",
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

gradient_db::sql! {
    LOG_ONLY_NAMES_SELECT = "SELECT n.kind, n.name FROM ( \
         SELECT 'project' AS kind, unnest(ARRAY[p.name, p.display_name]::text[]) AS name FROM project p WHERE p.id = $2 \
         UNION SELECT 'task', unnest(ARRAY[t.name, t.display_name]::text[]) FROM task t WHERE t.project = $2 \
         UNION SELECT 'cache', unnest(ARRAY[c.name, c.display_name]::text[]) FROM cache c JOIN project_cache pc ON pc.cache = c.id WHERE pc.project = $2 \
         UNION SELECT 'user', unnest(ARRAY[u.username, u.name, u.email]::text[]) FROM \"user\" u WHERE u.id IN ( \
             SELECT e.started_by FROM evaluation e WHERE e.id = $1 \
             UNION SELECT m.\"user\" FROM project_user m WHERE m.project = $2 \
             UNION SELECT m.\"user\" FROM team_user m JOIN team_project g ON g.team = m.team AND g.includes_users WHERE g.project = $2) \
         UNION SELECT 'worker', unnest(ARRAY[w.worker_id, w.display_name]::text[]) FROM worker_registration w WHERE w.peer_id = $2 \
         UNION SELECT 'worker', unnest(ARRAY[w.worker_id, w.display_name]::text[]) FROM team_worker w WHERE w.worker_id IN (SELECT d.worker_id FROM dispatched_job d WHERE d.evaluation_id = $1) \
         UNION SELECT 'worker', unnest(ARRAY[c.proxy_worker_id, c.display_name]::text[]) FROM worker_connection c WHERE c.worker_id IN (SELECT d.worker_id FROM dispatched_job d WHERE d.evaluation_id = $1) \
     ) n WHERE n.name <> '' ORDER BY n.kind, n.name",
        params = [EvaluationId, ProjectId],
        tier = Bulk;
}

pub async fn load_names_for_text_replacement<C: ConnectionTrait>(
    db: &C,
    access: &ExportAccess,
) -> Result<Vec<(String, String)>> {
    db.query_all_raw(LOG_ONLY_NAMES_SELECT.bind([access.evaluation.into(), access.project.into()]))
        .await
        .context("query names for free text")?
        .iter()
        .map(|row| Ok((row.try_get_by_index(0)?, row.try_get_by_index(1)?)))
        .collect()
}

fn select_statement(spec: &TableSpec, access: &ExportAccess) -> Statement {
    let values: Vec<Value> = match spec.parameters {
        SelectParameters::Evaluation => vec![access.evaluation.into()],
        SelectParameters::Project => vec![access.project.into()],
        SelectParameters::EvaluationAndCaches => {
            let readable = (!access.superuser).then(|| access.readable_caches.clone());
            vec![
                access.evaluation.into(),
                readable.into(),
                access.project.into(),
            ]
        }
    };
    let (sql, _) = spec.select_and_scope(access.superuser);
    Query::bind_built(&REPORT_SCOPE_QUERY, sql, values)
}

pub async fn fetch_rows<C: ConnectionTrait>(
    db: &C,
    spec: &TableSpec,
    access: &ExportAccess,
) -> Result<Vec<Row>> {
    db.query_all_raw(select_statement(spec, access))
        .await
        .with_context(|| format!("query rows for {}", spec.name))?
        .iter()
        .map(|result| {
            (0..spec.columns.len())
                .map(|i| result.try_get_by_index::<Option<String>>(i))
                .collect::<Result<Row, _>>()
                .with_context(|| format!("decode a row of {}", spec.name))
        })
        .collect()
}

pub fn manifest_row(
    spec: &TableSpec,
    opts: &ReportOptions,
    superuser: bool,
    rows: usize,
) -> ManifestRow {
    let columns_where = |keep: &dyn Fn(crate::tables::ColumnValueChange) -> bool| {
        spec.columns
            .iter()
            .filter(|(_, change)| keep(*change))
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let none_if_empty = |text: String| match text.is_empty() {
        true => "none".to_owned(),
        false => text,
    };
    let omitted = columns_where(&|change| !change.is_exported(opts, superuser));
    let (_, scope) = spec.select_and_scope(superuser);
    ManifestRow {
        table: spec.name.to_owned(),
        rows_included: rows as i64,
        rows_available: rows as i64,
        scope: scope.to_owned(),
        filter: match omitted.is_empty() {
            true => "none".to_owned(),
            false => format!("without {omitted}"),
        },
        redactions: none_if_empty(columns_where(&|change| {
            change.is_exported(opts, superuser) && change.can_change_text(opts)
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::tests::opts;
    use crate::schema::open_report;
    use crate::tables::eval_scope_tables;

    fn spec(name: &str) -> &'static TableSpec {
        eval_scope_tables()
            .iter()
            .find(|s| s.name == name)
            .expect("spec exists")
    }

    #[test]
    fn a_written_row_survives_the_round_trip_with_its_types() {
        let dir = tempfile::tempdir().expect("tempdir");
        let conn = open_report(&dir.path().join("r.db")).expect("open");
        let spec = spec("evaluation");
        create_table(&conn, spec).expect("ddl");
        let row: Row = spec
            .column_names()
            .map(|c| (c == "status").then(|| "7".to_owned()))
            .collect();
        write_rows(&conn, spec, &[row]).expect("write");

        let status: i64 = conn
            .query_row("SELECT status FROM evaluation", [], |r| r.get(0))
            .expect("status");
        assert_eq!(status, 7);
    }

    #[test]
    fn a_table_named_after_a_reserved_word_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let conn = open_report(&dir.path().join("r.db")).expect("open");
        let spec = spec("commit");
        create_table(&conn, spec).expect("ddl");
        let row: Row = spec.columns.iter().map(|_| Some("dead".into())).collect();
        write_rows(&conn, spec, &[row]).expect("write");

        let hash: String = conn
            .query_row("SELECT hash FROM \"commit\"", [], |r| r.get(0))
            .expect("hash");
        assert_eq!(hash, "dead");
    }

    #[test]
    fn the_manifest_declares_each_table_s_own_scope() {
        let shared_build_scoped = spec("build_attempt");
        let row = manifest_row(shared_build_scoped, &opts(false, false), false, 7);

        assert_eq!(row.scope, shared_build_scoped.scope);
        assert!(row.scope.contains("other evaluations"), "{}", row.scope);
        assert_eq!(row.filter, "none", "nothing is dropped from the scope");
    }

    #[test]
    fn the_manifest_lists_changed_columns_and_omitted_ones() {
        let derivation = spec("derivation");
        let redactions =
            |identities, packages| manifest_row(derivation, &opts(identities, packages), false, 0);
        assert_eq!(redactions(true, false).redactions, "none");
        assert_eq!(redactions(false, true).redactions, "name, pname");

        let without_instance = ReportOptions {
            include_instance: false,
            ..opts(true, true)
        };
        let row = manifest_row(spec("dispatched_job"), &without_instance, false, 0);
        assert_eq!(
            row.filter,
            "without score_breakdown, worker_context, job_context, candidates, instance_context"
        );
        assert!(!row.redactions.contains("candidates"), "{}", row.redactions);
        let row = manifest_row(spec("dispatched_job"), &opts(true, true), true, 0);
        assert_eq!(row.filter, "none");
    }
}
