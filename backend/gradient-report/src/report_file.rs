/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::path::Path;

use anyhow::{Context as _, Result};
use gradient_types::{RuntimeConfig, StorePathMapper};
use rusqlite::Connection;

use crate::config_snapshot::write_config_snapshot;
use crate::extract::{ExportAccess, create_table, manifest_row, write_rows};
use crate::logs::{FetchedLogs, write_failed_logs};
use crate::redact::Redactor;
use crate::schema::{ManifestRow, ReportOptions, open_report, write_manifest, write_meta};
use crate::tables::{ColumnValueChange, Row, TableSpec};

pub struct ReportFileWriter {
    conn: Connection,
    opts: ReportOptions,
    superuser: bool,
    config: RuntimeConfig,
    mapper: StorePathMapper,
    redactor: Redactor,
    pending: Vec<(&'static TableSpec, Vec<Row>)>,
    manifest: Vec<ManifestRow>,
}

impl ReportFileWriter {
    pub fn create(
        path: &Path,
        access: &ExportAccess,
        opts: ReportOptions,
        config: RuntimeConfig,
        mapper: StorePathMapper,
        names: &[(String, String)],
    ) -> Result<Self> {
        let conn = open_report(path)?;
        conn.execute_batch("BEGIN")
            .context("begin report transaction")?;
        write_meta(
            &conn,
            &access.evaluation.to_string(),
            config.server.source_commit_hash.as_deref(),
            &opts,
        )?;
        let mut redactor = Redactor::new(opts);
        for (kind, name) in names {
            redactor.identity(name, kind);
        }
        Ok(Self {
            conn,
            opts,
            superuser: access.superuser,
            config,
            mapper,
            redactor,
            pending: Vec::new(),
            manifest: Vec::new(),
        })
    }

    pub fn write_table(&mut self, spec: &'static TableSpec, mut rows: Vec<Row>) -> Result<()> {
        create_table(&self.conn, spec)?;
        for row in &mut rows {
            for ((column, change), cell) in spec.columns.iter().zip(row.iter_mut()) {
                *cell = cell
                    .take()
                    .filter(|_| change.is_exported(&self.opts, self.superuser))
                    .map(|value| change.apply(&mut self.redactor, &self.mapper, column, value));
            }
        }
        let mut manifest = manifest_row(spec, &self.opts, self.superuser, rows.len());
        if self.config.trust.isolate_projects && !self.superuser {
            manifest.filter = format!("{}, data of other projects removed", manifest.filter);
        }
        self.manifest.push(manifest);
        if spec.has_free_text() {
            self.pending.push((spec, rows));
            return Ok(());
        }
        write_rows(&self.conn, spec, &rows)
    }

    /// A log can be the first to name a package that an earlier row holds without a store path.
    /// The writer can output no text until all names become known.
    pub fn write_pending_and_commit(mut self, logs: Option<&FetchedLogs>) -> Result<()> {
        for (_, log) in logs.iter().flat_map(|logs| &logs.entries) {
            self.redactor.register_tokens_from_text(log);
        }
        let replacer = self.redactor.into_text_rewriter()?;
        for (spec, mut rows) in self.pending {
            for row in &mut rows {
                for ((_, change), cell) in spec.columns.iter().zip(row.iter_mut()) {
                    if *change == ColumnValueChange::FreeText {
                        *cell = cell.take().map(|text| replacer.text(&text));
                    }
                }
            }
            write_rows(&self.conn, spec, &rows)?;
        }
        if self.opts.include_instance {
            write_config_snapshot(&self.conn, &self.config)?;
        }
        if let Some(logs) = logs {
            self.manifest
                .push(write_failed_logs(&self.conn, &replacer, logs)?);
        }
        write_manifest(&self.conn, &self.manifest)?;
        self.conn
            .execute_batch("COMMIT")
            .context("commit report transaction")
    }
}
