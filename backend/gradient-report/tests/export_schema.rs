/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::disallowed_methods,
    reason = "schema export builds its statement from a table name the test owns"
)]

use gradient_fixtures::database::TestDatabase;
use gradient_report::{ExportAccess, eval_scope_tables, exec_tables, fetch_rows, instance_tables};
use sea_orm::prelude::Uuid;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

const LOG_SQL: [(&str, &str); 2] = [
    (
        "failed attempts",
        "SELECT a.id::text FROM build_attempt a \
         WHERE a.derivation_build IN (SELECT derivation_build FROM build_job WHERE evaluation = $1) \
           AND a.outcome IN (3, 4)",
    ),
    (
        "count attempts",
        "SELECT count(*)::text FROM build_attempt a \
         WHERE a.derivation_build IN (SELECT derivation_build FROM build_job WHERE evaluation = $1)",
    ),
];

#[tokio::test]
async fn every_export_query_runs_against_the_migrated_schema() {
    let database = TestDatabase::create().await;
    let db = database.connection();
    // An id matching nothing is still type-checking every predicate. That half broke before
    // because `uuid = text` is not an operator.
    let scope = Uuid::now_v7();
    let mut failures = Vec::new();

    for superuser in [false, true] {
        let access = ExportAccess {
            evaluation: scope,
            project: scope,
            superuser,
            readable_caches: vec![scope],
        };
        for spec in eval_scope_tables()
            .iter()
            .chain(exec_tables())
            .chain(instance_tables())
        {
            if let Err(e) = fetch_rows(&db, spec, &access).await {
                failures.push(format!("{} superuser={superuser}: {e:#}", spec.name));
            }
        }
    }

    for (name, sql) in LOG_SQL {
        let result = db
            .query_all_raw(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                [sea_orm::Value::Uuid(Some(scope))],
            ))
            .await;
        if let Err(e) = result {
            failures.push(format!("{name}: {e:#}"));
        }
    }

    assert!(failures.is_empty(), "{}", failures.join("\n"));
    database.finish().await;
}
