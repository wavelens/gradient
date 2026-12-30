/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap};

use async_trait::async_trait;
use gradient_types::*;
use gradient_util::store_path::strip_store_prefix;
use gradient_wire::constants::{BUILT_IN_PATTERNS, BUILT_IN_PATTERNS_MARKER};
use gradient_wire::types::{ComputeStep, OutputFile, OutputFileReport};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, QueryFilter,
    QuerySelect, TransactionTrait, Value,
};
use tracing::warn;

use super::compute_pipeline::ComputePipeline;
use super::sbom_store_paths::{SbomStorePath, StorePathRole, trusted_report_copy_ids};

const FLAKE_LOCK: &str = "flake.lock";
const FLAKE_SOURCE_PACKAGE: &str = "source";

crate::sql! {
    FULLY_READ_FILE_NAME_PATTERNS_QUERY =
        "SELECT cached_path, pattern FROM sbom_file_pattern_read WHERE cached_path = ANY($1::uuid[])",
        params = [CachedPathIds(64)],
        tier = Sweep;

    WRITE_NAR_FILE_KIND_ROWS_SQL =
        "INSERT INTO nar_file_kind (cached_path, file_path, size, executable, archive, structured, \
                                    static_library, static_binary, compiled_program, windows_program, \
                                    python_packaged, compiler, interpreter) \
         SELECT DISTINCT ON (file.path) \
                $1, file.path, file.size, file.executable, file.archive, file.structured, \
                file.static_library, file.static_binary, file.compiled_program, file.windows_program, \
                file.python_packaged, nullif(file.compiler, ''), nullif(file.interpreter, '') \
         FROM unnest($2::text[], $3::int8[], $4::bool[], $5::bool[], $6::bool[], $7::bool[], $8::bool[], \
                     $9::bool[], $10::bool[], $11::bool[], $12::text[], $13::text[]) \
           AS file(path, size, executable, archive, structured, static_library, static_binary, \
                   compiled_program, windows_program, python_packaged, compiler, interpreter) \
         ORDER BY file.path \
         ON CONFLICT (cached_path, file_path) DO UPDATE SET \
           size = excluded.size, executable = excluded.executable, archive = excluded.archive, \
           structured = excluded.structured, static_library = excluded.static_library, \
           static_binary = excluded.static_binary, compiled_program = excluded.compiled_program, \
           windows_program = excluded.windows_program, \
           python_packaged = excluded.python_packaged, compiler = excluded.compiler, \
           interpreter = excluded.interpreter \
         WHERE nar_file_kind.* IS DISTINCT FROM excluded.*",
        params = [
            CachedPathId, Texts("bin/hello", 64), Ints(1, 64), Bools(true, 64), Bools(false, 64),
            Bools(false, 64), Bools(false, 64), Bools(false, 64), Bools(true, 64), Bools(false, 64),
            Bools(false, 64), Texts("", 64), Texts("", 64),
        ];

    INSERT_SBOM_FILE_TEXT_AND_FILE_SQL =
        "WITH file AS MATERIALIZED ( \
           SELECT DISTINCT ON (reported.path) reported.path, reported.text, sha256(reported.text) AS sha256 \
           FROM unnest($2::text[], $3::bytea[]) AS reported(path, text) ORDER BY reported.path), \
         stored_text AS ( \
           INSERT INTO sbom_file_text (sha256, text) \
           SELECT DISTINCT ON (file.sha256) file.sha256, file.text FROM file ORDER BY file.sha256 \
           ON CONFLICT (sha256) DO UPDATE SET sha256 = excluded.sha256) \
         INSERT INTO sbom_file (cached_path, file_path, sha256, size) \
         SELECT $1, file.path, file.sha256, octet_length(file.text) FROM file \
         ON CONFLICT (cached_path, file_path) DO UPDATE SET sha256 = excluded.sha256, size = excluded.size \
         WHERE sbom_file.sha256 IS DISTINCT FROM excluded.sha256",
        params = [CachedPathId, Texts("LICENSE", 8), Byteas("license", 8)];

    INSERT_SKIPPED_FILE_SQL =
        "INSERT INTO sbom_file (cached_path, file_path, sha256, size) \
         SELECT $1, skipped.path, NULL, kind.size \
         FROM unnest($2::text[]) AS skipped(path) \
         LEFT JOIN nar_file_kind kind ON kind.cached_path = $1 AND kind.file_path = skipped.path \
         ON CONFLICT DO NOTHING",
        params = [CachedPathId, Texts("LICENSE", 8)];

    INSERT_SYMLINK_TARGET_PATH_HASHES_SQL =
        "INSERT INTO sbom_symlink_target_paths (cached_path, hash) \
         SELECT $1, target.hash FROM unnest($2::text[]) AS target(hash) ON CONFLICT DO NOTHING",
        params = [CachedPathId, CachedPathHashes(64)];

    INSERT_READ_FILE_PATTERNS_SQL =
        "INSERT INTO sbom_file_pattern_read (cached_path, pattern, read_stopped_at_size_limit) \
         SELECT DISTINCT $1::uuid, read.pattern, $3::bool FROM unnest($2::text[]) AS read(pattern) \
         ORDER BY read.pattern \
         ON CONFLICT (cached_path, pattern) DO UPDATE \
         SET read_stopped_at_size_limit = excluded.read_stopped_at_size_limit",
        params = [CachedPathId, Texts("flake.lock", 2), Bool(false)];

    INSERT_SHORT_HASHES_IF_NOT_DERIVED_SQL =
        "INSERT INTO short_file_hashes (cached_path, hashes) \
         SELECT cp.id, $2 FROM cached_path cp \
         WHERE cp.id = $1 AND NOT EXISTS (SELECT 1 FROM derivation_output o WHERE o.hash = cp.hash) \
         ON CONFLICT (cached_path) DO UPDATE SET hashes = excluded.hashes",
        params = [CachedPathId, Bytea("12345678")];

    INSERT_STORE_PATH_READ_RESULT_SQL =
        "INSERT INTO store_path_read_results \
           (cached_path, has_regular_files, may_contain_windows_program, \
            has_unopened_package_files, ecosystems, extra_source_ecosystems) \
         VALUES ($1, $2, $3, $4, $5::text[], $6::text[]) \
         ON CONFLICT (cached_path) DO UPDATE SET has_regular_files = excluded.has_regular_files, \
           may_contain_windows_program = excluded.may_contain_windows_program, \
           has_unopened_package_files = excluded.has_unopened_package_files, \
           ecosystems = excluded.ecosystems, \
           extra_source_ecosystems = excluded.extra_source_ecosystems",
        params = [
            CachedPathId,
            Bool(true),
            Bool(false),
            Bool(false),
            Texts("npm", 4),
            Texts("npm", 4),
        ];
}

pub struct ReadOutputFilesPipeline;

#[async_trait]
impl<C: ConnectionTrait> ComputePipeline<C> for ReadOutputFilesPipeline {
    async fn missing_steps(
        &self,
        db: &C,
        project: ProjectId,
        paths: &[SbomStorePath],
    ) -> Result<Vec<Vec<ComputeStep>>, DbErr> {
        let cached: Vec<CachedPathId> = paths.iter().filter_map(|path| path.cached_path).collect();
        let read = read_completed_patterns_by_path(db, &cached).await?;
        let own_patterns: BTreeSet<String> = load_lock_file_patterns(db, project)
            .await?
            .into_iter()
            .map(|(pattern, _)| pattern)
            .collect();
        let unread = BTreeSet::new();
        Ok(paths
            .iter()
            .map(|path| {
                let read = path
                    .cached_path
                    .and_then(|copy| read.get(&copy))
                    .unwrap_or(&unread);
                let missing =
                    missing_file_patterns(&extra_patterns_for_role(path, &own_patterns), read);
                if missing.is_empty() {
                    Vec::new()
                } else {
                    vec![ComputeStep::ReadOutputFiles(missing)]
                }
            })
            .collect())
    }
}

/// A flake source can also be a shipped path. All flake sources have the name `source`.
fn extra_patterns_for_role<'p>(
    path: &SbomStorePath,
    own_patterns: &'p BTreeSet<String>,
) -> Vec<&'p str> {
    let has_lock_files = matches!(
        path.role,
        StorePathRole::Shipped | StorePathRole::Source | StorePathRole::FlakeSource
    );
    let may_be_flake_source = path.role == StorePathRole::FlakeSource
        || path.role == StorePathRole::Shipped && path.package == FLAKE_SOURCE_PACKAGE;
    let own = own_patterns.iter().map(String::as_str);
    let own = own.filter(|pattern| has_lock_files && *pattern != FLAKE_LOCK);
    may_be_flake_source
        .then_some(FLAKE_LOCK)
        .into_iter()
        .chain(own)
        .collect()
}

pub(crate) async fn load_lock_file_patterns<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<(String, Option<String>)>, DbErr> {
    let readers: Vec<(String, Option<String>)> = ELockFileParser::find()
        .filter(CLockFileParser::Project.eq(project))
        .select_only()
        .columns([CLockFileParser::FilePattern, CLockFileParser::Pname])
        .into_tuple()
        .all(db)
        .await?;
    Ok(readers
        .into_iter()
        .map(|(pattern, pname)| (pattern.to_lowercase(), pname))
        .collect())
}

fn missing_file_patterns(extra: &[&str], read: &BTreeSet<String>) -> Vec<String> {
    let built_in = if read.contains(BUILT_IN_PATTERNS_MARKER) {
        &[]
    } else {
        BUILT_IN_PATTERNS
    };
    let extra = extra.iter().filter(|pattern| !read.contains(**pattern));
    built_in
        .iter()
        .chain(extra)
        .map(|pattern| (*pattern).to_owned())
        .collect()
}

pub(super) async fn read_completed_patterns_by_path<C: ConnectionTrait>(
    db: &C,
    cached_paths: &[CachedPathId],
) -> Result<HashMap<CachedPathId, BTreeSet<String>>, DbErr> {
    let ids: Vec<uuid::Uuid> = cached_paths.iter().map(|id| id.into_inner()).collect();
    let mut patterns: HashMap<CachedPathId, BTreeSet<String>> = HashMap::new();
    for row in db
        .query_all_raw(FULLY_READ_FILE_NAME_PATTERNS_QUERY.bind([ids.into()]))
        .await?
    {
        patterns
            .entry(CachedPathId::new(row.try_get("", "cached_path")?))
            .or_default()
            .insert(row.try_get("", "pattern")?);
    }
    Ok(patterns)
}

pub async fn insert_output_file_report<C>(
    db: &C,
    evaluation: EvaluationId,
    derivation: DerivationId,
    reports: &[OutputFileReport],
) -> Result<(), DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    for report in reports {
        let transaction = db.begin().await?;
        let copies = trusted_report_copy_ids(
            &transaction,
            evaluation,
            derivation,
            &report.store_path,
            &report.nar_hash,
        )
        .await?;
        if copies.is_empty() {
            warn!(%evaluation, %derivation, store_path = %report.store_path, "A worker reported a file for a store path. That path doesn't belong to this job, or the project can't read a stored copy with this NAR hash. The server didn't save the file.");
        }
        for copy in copies {
            write_output_report_piece(&transaction, copy, report).await?;
        }
        transaction.commit().await?;
    }
    Ok(())
}

fn column<T, V>(rows: &[T], value: impl Fn(&T) -> V) -> Value
where
    Vec<V>: Into<Value>,
{
    rows.iter().map(value).collect::<Vec<V>>().into()
}

async fn write_output_report_piece(
    transaction: &DatabaseTransaction,
    copy: uuid::Uuid,
    report: &OutputFileReport,
) -> Result<(), DbErr> {
    if !report.files.is_empty() {
        let flag = |value: fn(&OutputFile) -> bool| column(&report.files, value);
        let text = |value: fn(&OutputFile) -> &Option<String>| {
            column(&report.files, |file| {
                value(file).as_deref().unwrap_or_default().replace('\0', "")
            })
        };
        transaction
            .execute_raw(WRITE_NAR_FILE_KIND_ROWS_SQL.bind([
                copy.into(),
                column(&report.files, |file| file.path.clone()),
                column(&report.files, |file| {
                    i64::try_from(file.size).unwrap_or(i64::MAX)
                }),
                flag(|file| file.executable),
                flag(|file| file.archive),
                flag(|file| file.structured),
                flag(|file| file.static_library),
                flag(|file| file.static_binary),
                flag(|file| file.compiled_program),
                flag(|file| file.windows_program),
                flag(|file| file.python_packaged),
                text(|file| &file.compiler),
                text(|file| &file.interpreter),
            ]))
            .await?;
    }
    if !report.texts.is_empty() {
        transaction
            .execute_raw(INSERT_SBOM_FILE_TEXT_AND_FILE_SQL.bind([
                copy.into(),
                column(&report.texts, |file| file.path.clone()),
                column(&report.texts, |file| file.text.clone()),
            ]))
            .await?;
    }
    if !report.skipped.is_empty() {
        transaction
            .execute_raw(INSERT_SKIPPED_FILE_SQL.bind([copy.into(), report.skipped.clone().into()]))
            .await?;
    }
    let links: Vec<String> = report
        .linked_store_paths
        .iter()
        .filter_map(|path| strip_store_prefix(path).split_once('-'))
        .map(|(hash, _)| hash.to_owned())
        .collect();
    if !links.is_empty() {
        transaction
            .execute_raw(INSERT_SYMLINK_TARGET_PATH_HASHES_SQL.bind([copy.into(), links.into()]))
            .await?;
    }
    if !report.short_file_hashes.is_empty() {
        transaction
            .execute_raw(
                INSERT_SHORT_HASHES_IF_NOT_DERIVED_SQL
                    .bind([copy.into(), report.short_file_hashes.clone().into()]),
            )
            .await?;
    }
    if let Some(result) = &report.read_result {
        transaction
            .execute_raw(INSERT_STORE_PATH_READ_RESULT_SQL.bind([
                copy.into(),
                result.has_regular_files.into(),
                result.may_contain_windows_program.into(),
                result.has_unopened_package_files.into(),
                result.ecosystems.clone().into(),
                result.extra_source_ecosystems.clone().into(),
            ]))
            .await?;
    }
    if !report.complete_patterns.is_empty() {
        transaction
            .execute_raw(INSERT_READ_FILE_PATTERNS_SQL.bind([
                copy.into(),
                report.complete_patterns.clone().into(),
                report.read_stopped_at_size_limit.into(),
            ]))
            .await?;
    }
    Ok(())
}
