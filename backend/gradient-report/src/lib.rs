/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod config_snapshot;
mod extract;
mod guarantee;
mod isolation;
mod json_values;
mod logs;
mod redact;
mod report_file;
mod schema;
mod tables;

pub use extract::{ExportAccess, create_table, fetch_rows, write_rows};
pub use schema::{ReportOptions, SCHEMA_VERSION, open_report};
pub use tables::{Row, TableSpec, eval_scope_tables, exec_tables, instance_tables};

use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result};
use gradient_storage::LogStorage;
use gradient_types::{RuntimeConfig, StorePathMapper};
use sea_orm::{AccessMode, ConnectionTrait, DatabaseConnection, IsolationLevel, TransactionTrait};

use crate::extract::load_names_for_text_replacement;
use crate::logs::{fetch_failed_attempts, fetch_failed_logs};
use crate::report_file::ReportFileWriter;

const QUERY_TIMEOUT: Duration = Duration::from_secs(120);

pub struct ReportContext<'a> {
    pub logs: &'a dyn LogStorage,
    pub config: &'a RuntimeConfig,
    pub mapper: &'a StorePathMapper,
}

/// Reads the tables one after another on one connection. The report then holds one table in
/// memory and the other database connections stay free for other requests.
pub async fn generate_report(
    db: &DatabaseConnection,
    ctx: &ReportContext<'_>,
    access: ExportAccess,
    opts: ReportOptions,
    out: &Path,
) -> Result<()> {
    let access = ExportAccess {
        superuser: access.superuser && opts.include_instance,
        ..access
    };
    let snapshot = db
        .begin_with_config(
            Some(IsolationLevel::RepeatableRead),
            Some(AccessMode::ReadOnly),
        )
        .await
        .context("begin report snapshot")?;
    snapshot
        .execute_unprepared(&format!(
            "SET LOCAL statement_timeout = {}",
            QUERY_TIMEOUT.as_millis()
        ))
        .await
        .context("limit the time of report queries")?;

    let names = load_names_for_text_replacement(&snapshot, &access).await?;
    let mut writer = {
        let (path, access) = (out.to_path_buf(), access.clone());
        let (config, mapper) = (ctx.config.clone(), ctx.mapper.clone());
        run_blocking(move || ReportFileWriter::create(&path, &access, opts, config, mapper, &names))
            .await?
    };
    for spec in requested_tables(&opts) {
        let mut rows = fetch_rows(&snapshot, spec, &access).await?;
        if ctx.config.trust.isolate_projects && !access.superuser {
            isolation::remove_other_projects(&snapshot, &access, spec, &mut rows).await?;
        }
        writer = run_blocking(move || {
            writer.write_table(spec, rows)?;
            Ok(writer)
        })
        .await?;
    }
    let attempts = match opts.include_logs {
        true => Some(fetch_failed_attempts(&snapshot, access.evaluation).await?),
        false => None,
    };
    snapshot.commit().await.context("end report snapshot")?;

    let logs = match attempts {
        Some(attempts) => Some(fetch_failed_logs(ctx.logs, &attempts).await),
        None => None,
    };
    run_blocking(move || writer.write_pending_and_commit(logs.as_ref())).await
}

async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .context("report writer panicked")?
}

fn requested_tables(opts: &ReportOptions) -> impl Iterator<Item = &'static TableSpec> {
    let exec = exec_tables().iter().filter(|_| opts.include_exec);
    let instance = instance_tables().iter().filter(|_| opts.include_instance);
    eval_scope_tables().iter().chain(exec).chain(instance)
}

/// A linker is dropping an rlib nothing mentions, registry entries included. Calling this is
/// pulling the `gradient_db::sql!` statements into the plan gate registry.
pub const fn link() {}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(include_exec: bool, include_instance: bool) -> Vec<&'static str> {
        requested_tables(&ReportOptions {
            anonymize_identities: true,
            anonymize_packages: false,
            include_logs: false,
            include_instance,
            include_exec,
        })
        .map(|spec| spec.name)
        .collect()
    }

    #[test]
    fn exec_tables_are_exported_only_on_request() {
        for spec in exec_tables() {
            assert!(!names(false, true).contains(&spec.name), "{}", spec.name);
            assert!(names(true, false).contains(&spec.name), "{}", spec.name);
        }
    }

    #[test]
    fn cluster_jobs_are_exported_without_any_option() {
        for name in ["cluster_job", "cluster_member", "cluster_attempt"] {
            assert!(names(false, false).contains(&name), "{name}");
        }
    }
}
