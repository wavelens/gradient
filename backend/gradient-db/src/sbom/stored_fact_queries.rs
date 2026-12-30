/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::Hash;

use gradient_api_types::HashAlgorithm;
use gradient_entity::package_field_override::PackageField;
use gradient_sbom::{AnswerField, PackageFieldOverride, PackageFile, ProjectFilePattern};
use gradient_types::*;
use gradient_wire::constants::is_old_built_in_marker;
use gradient_wire::types::StorePathReadResult;
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult, QueryResult, Statement, Value};

use crate::evaluations::package_read_paths::{PackageReadPathRow, derivation_file_path, uuids};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DerivationRow {
    pub(super) drv_path: String,
    pub(super) name: String,
    pub(super) pname: Option<String>,
    pub(super) outputs: Vec<(String, String)>,
    pub(super) is_fixed_output: bool,
}

#[derive(Debug, Clone, Default, FromQueryResult)]
pub(super) struct DerivationPackageDescriptionRow {
    pub(super) readable: Option<bool>,
    pub(super) license: Option<serde_json::Value>,
    pub(super) copied_from_pname: Option<String>,
    pub(super) nixpkgs_source_store_path: Option<String>,
    pub(super) homepage: Option<String>,
    pub(super) source_urls: Option<Vec<String>>,
    pub(super) cpe: Option<String>,
    pub(super) purls: Option<Vec<String>>,
    pub(super) version: Option<String>,
    pub(super) build_folders: Option<String>,
    pub(super) derivation_source_urls: Option<String>,
    pub(super) build_command_hash: Option<String>,
    pub(super) has_own_pname: bool,
}

#[derive(Debug, Clone, FromQueryResult)]
pub(super) struct StoredPathRow {
    pub(super) references: Option<String>,
    pub(super) deriver: Option<String>,
    pub(super) ca: Option<String>,
    pub(super) created_at: chrono::NaiveDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub(super) struct StorePathFile {
    pub(super) file_path: String,
    pub(super) sha256: Option<Vec<u8>>,
    pub(super) size: Option<i64>,
}

crate::sql! {
    EFFECTIVE_ANSWERS_QUERY =
        "SELECT answer.id, answer.answer_key, answer.field, answer.question, answer.expected_text, \
                answer.other_package_questions, answer.value, answer.reason, author.username \
         FROM package_field_override answer \
         LEFT JOIN package_field_override newer ON newer.id = answer.replaced_by \
         LEFT JOIN \"user\" author ON author.id = answer.created_by \
         WHERE answer.project = $1 AND answer.undone_at IS NULL \
           AND (answer.release IS NULL OR answer.release = $2) \
           AND (answer.replaced_by IS NULL OR newer.undone_at IS NOT NULL) \
         ORDER BY answer.created_at, answer.id",
        params = [ProjectId, NewUuid],
        tier = Sweep;

    DERIVATIONS_WITH_OUTPUTS_QUERY =
        "SELECT d.id, d.hash, d.name, d.pname, d.is_fixed_output, o.name AS output, o.hash AS output_hash \
         FROM unnest($1::uuid[]) wanted(id) \
         JOIN derivation d ON d.id = wanted.id \
         LEFT JOIN derivation_output o ON o.derivation = d.id AND o.hash IS NOT NULL \
         ORDER BY d.id, o.name",
        params = [DerivationIds(64)],
        tier = Sweep;

    PACKAGE_READ_PATHS_QUERY =
        "SELECT named.derivation, named.hash, named.package, named.role, named.source_attribute \
         FROM unnest($2::uuid[]) wanted(id) \
         JOIN package_read_paths named ON named.project = $1 AND named.derivation = wanted.id \
         ORDER BY named.derivation, named.hash",
        params = [ProjectId, DerivationIds(64)],
        tier = Sweep;

    DERIVATION_DESCRIPTIONS_QUERY =
        "SELECT wanted.id, state.readable, meta.license, meta.copied_from_pname, meta.homepage, \
                meta.source_urls, meta.cpe, meta.purls, meta.nixpkgs_source_store_path, own.version, \
                own.build_folders, own.derivation_source_urls, own.build_command_hash, \
                own.derivation IS NULL OR own.pname IS NOT NULL AS has_own_pname \
         FROM unnest($2::uuid[]) wanted(id) \
         LEFT JOIN derivation_read_state state ON state.project = $1 AND state.derivation = wanted.id \
         LEFT JOIN project_derivation_meta meta ON meta.project = $1 AND meta.derivation = wanted.id \
         LEFT JOIN project_derivation_package_name_version own ON own.project = $1 AND own.derivation = wanted.id",
        params = [ProjectId, DerivationIds(64)],
        tier = Sweep;

    DIRECT_BUILD_INPUTS_QUERY =
        "SELECT d.id, input.id AS input, input.name, input.is_fixed_output, \
                ARRAY(SELECT o.hash FROM derivation_output o \
                      WHERE o.derivation = input.id AND o.hash IS NOT NULL) AS hashes \
         FROM unnest($1::uuid[]) wanted(id) \
         JOIN derivation d ON d.id = wanted.id AND d.inputs_recorded \
         LEFT JOIN derivation_dependency needed ON needed.derivation = d.id \
         LEFT JOIN derivation input ON input.id = needed.dependency",
        params = [DerivationIds(64)],
        tier = Sweep;

    LOCAL_BUILD_INPUTS_QUERY =
        "SELECT derivation AS id, store_path FROM derivation_input_source \
         WHERE derivation = ANY($1::uuid[])",
        params = [DerivationIds(64)],
        tier = Sweep;

    STORED_PATH_COPIES_QUERY =
        "SELECT cp.id, cp.\"references\", cp.deriver, cp.ca, cp.created_at \
         FROM cached_path cp WHERE cp.id = ANY($1::uuid[])",
        params = [CachedPathIds(64)],
        tier = Sweep;

    PROGRAM_AND_ARCHIVE_FILES_QUERY =
        "SELECT kind.cached_path AS id, kind.file_path, kind.size, kind.executable, kind.archive, \
                kind.structured, kind.static_binary, kind.compiled_program, \
                kind.python_packaged, kind.compiler, kind.interpreter, hash.digest \
         FROM nar_file_kind kind \
         LEFT JOIN nar_file_hash hash ON hash.cached_path = kind.cached_path \
           AND hash.file_path = kind.file_path AND hash.algorithm = $2 \
         WHERE kind.cached_path = ANY($1::uuid[]) AND (kind.executable OR kind.archive)",
        params = [CachedPathIds(64), Int(1)],
        tier = Sweep;

    FILES_OF_PROJECT_PATTERNS_QUERY =
        "SELECT hash.cached_path AS id, hash.file_path, coalesce(kind.size, 0) AS size, \
                coalesce(kind.executable, false) AS executable, coalesce(kind.archive, false) AS archive, \
                coalesce(kind.structured, false) AS structured, \
                coalesce(kind.static_binary, false) AS static_binary, \
                coalesce(kind.compiled_program, false) AS compiled_program, \
                coalesce(kind.python_packaged, false) AS python_packaged, kind.compiler, \
                kind.interpreter, \
                hash.digest \
         FROM nar_file_hash hash \
         LEFT JOIN nar_file_kind kind ON kind.cached_path = hash.cached_path \
           AND kind.file_path = hash.file_path \
         WHERE hash.cached_path = ANY($1::uuid[]) AND hash.algorithm = $2 \
           AND (hash.file_path = '' \
                OR lower(regexp_replace(hash.file_path, '^.*/', '')) LIKE ANY($3::text[])) \
           AND NOT (coalesce(kind.executable, false) OR coalesce(kind.archive, false))",
        params = [CachedPathIds(64), Int(1), Texts("%.dll", 2)],
        tier = Sweep;

    PATHS_WITH_EVERY_CHECKSUM_QUERY =
        "SELECT cached_path AS id FROM nar_file_hash_complete \
         WHERE cached_path = ANY($1::uuid[]) AND algorithm = $2",
        params = [CachedPathIds(64), Int(1)],
        tier = Sweep;

    PATHS_WITH_STATIC_LIBRARY_QUERY =
        "SELECT DISTINCT cached_path AS id FROM nar_file_kind \
         WHERE cached_path = ANY($1::uuid[]) AND static_library",
        params = [CachedPathIds(64)],
        tier = Sweep;

    BINARIES_IN_SOURCES_QUERY =
        "SELECT cached_path AS id, file_path FROM nar_file_kind \
         WHERE cached_path = ANY($1::uuid[]) AND compiled_program",
        params = [CachedPathIds(64)],
        tier = Sweep;

    WINDOWS_PROGRAMS_QUERY =
        "SELECT cached_path AS id, file_path FROM nar_file_kind \
         WHERE cached_path = ANY($1::uuid[]) AND windows_program",
        params = [CachedPathIds(64)],
        tier = Sweep;

    SBOM_FILES_QUERY =
        "SELECT cached_path AS id, file_path, sha256, size FROM sbom_file \
         WHERE cached_path = ANY($1::uuid[]) ORDER BY cached_path, file_path",
        params = [CachedPathIds(64)],
        tier = Sweep;

    FILE_PATTERN_READS_QUERY =
        "SELECT cached_path AS id, pattern, read_stopped_at_size_limit FROM sbom_file_pattern_read \
         WHERE cached_path = ANY($1::uuid[])",
        params = [CachedPathIds(64)],
        tier = Sweep;

    SYMLINK_STORE_PATHS_QUERY =
        "SELECT cached_path AS id, hash FROM sbom_symlink_target_paths \
         WHERE cached_path = ANY($1::uuid[]) ORDER BY cached_path, hash",
        params = [CachedPathIds(64)],
        tier = Sweep;

    SOURCE_FILE_HASHES_QUERY =
        "SELECT cached_path AS id, hashes FROM short_file_hashes WHERE cached_path = ANY($1::uuid[])",
        params = [CachedPathIds(64)],
        tier = Sweep;

    STORE_PATH_READ_RESULTS_QUERY =
        "SELECT cached_path AS id, has_regular_files, may_contain_windows_program, \
                has_unopened_package_files, ecosystems, extra_source_ecosystems \
         FROM store_path_read_results \
         WHERE cached_path = ANY($1::uuid[])",
        params = [CachedPathIds(64)],
        tier = Sweep;

    FILE_TEXTS_QUERY =
        "SELECT sha256, text FROM sbom_file_text WHERE sha256 = ANY($1::bytea[])",
        params = [Byteas("12345678901234567890123456789012", 64)],
        tier = Sweep;
}

fn cached_path_ids(copies: &[CachedPathId]) -> Value {
    let ids: Vec<uuid::Uuid> = copies.iter().map(|copy| copy.into_inner()).collect();
    ids.into()
}

fn sha512() -> Value {
    i64::from(HashAlgorithm::Sha512 as i16).into()
}

async fn rows_by_id<C: ConnectionTrait, T>(
    db: &C,
    query: Statement,
    read: impl Fn(&QueryResult) -> Result<T, DbErr>,
) -> Result<HashMap<CachedPathId, Vec<T>>, DbErr> {
    let mut found: HashMap<CachedPathId, Vec<T>> = HashMap::new();
    for row in db.query_all_raw(query).await? {
        found
            .entry(CachedPathId::new(row.try_get("", "id")?))
            .or_default()
            .push(read(&row)?);
    }
    Ok(found)
}

async fn one_row_by_id<C: ConnectionTrait, K: Eq + Hash, T: FromQueryResult>(
    db: &C,
    query: Statement,
    key: impl Fn(uuid::Uuid) -> K,
) -> Result<HashMap<K, T>, DbErr> {
    db.query_all_raw(query)
        .await?
        .iter()
        .map(|row| Ok((key(row.try_get("", "id")?), T::from_query_result(row, "")?)))
        .collect()
}

pub(super) fn answer_field(field: PackageField) -> AnswerField {
    match field {
        PackageField::Name => AnswerField::Name,
        PackageField::License => AnswerField::License,
        PackageField::DeclaredLicense => AnswerField::DeclaredLicense,
        PackageField::Creator => AnswerField::Creator,
        PackageField::Version => AnswerField::Version,
        PackageField::Purl => AnswerField::Purl,
        PackageField::Cpe => AnswerField::Cpe,
        PackageField::SourceUrl => AnswerField::SourceUrl,
        PackageField::Contents => AnswerField::Contents,
        PackageField::Included => AnswerField::Included,
        PackageField::AddedPackages => AnswerField::AddedPackages,
    }
}

pub fn package_field_from_answer(field: AnswerField) -> PackageField {
    match field {
        AnswerField::Name => PackageField::Name,
        AnswerField::License => PackageField::License,
        AnswerField::DeclaredLicense => PackageField::DeclaredLicense,
        AnswerField::Creator => PackageField::Creator,
        AnswerField::Version => PackageField::Version,
        AnswerField::Purl => PackageField::Purl,
        AnswerField::Cpe => PackageField::Cpe,
        AnswerField::SourceUrl => PackageField::SourceUrl,
        AnswerField::Contents => PackageField::Contents,
        AnswerField::Included => PackageField::Included,
        AnswerField::AddedPackages => PackageField::AddedPackages,
    }
}

pub(super) async fn load_effective_answers<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    release: ProductReleaseId,
) -> Result<Vec<PackageFieldOverride>, DbErr> {
    db.query_all_raw(
        EFFECTIVE_ANSWERS_QUERY.bind([project.into_inner().into(), release.into_inner().into()]),
    )
    .await?
    .iter()
    .map(|row| {
        Ok(PackageFieldOverride {
            answer_id: row.try_get("", "id")?,
            answer_key: row.try_get("", "answer_key")?,
            field: answer_field(row.try_get("", "field")?),
            question: row.try_get("", "question")?,
            expected_text: row.try_get("", "expected_text")?,
            other_package_questions: serde_json::from_value(
                row.try_get("", "other_package_questions")?,
            )
            .map_err(|error| DbErr::Json(error.to_string()))?,
            value: row.try_get("", "value")?,
            reason: row.try_get("", "reason")?,
            user: row.try_get("", "username")?,
        })
    })
    .collect()
}

pub(super) async fn load_derivations_with_outputs<C: ConnectionTrait>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<HashMap<DerivationId, DerivationRow>, DbErr> {
    let mut found: HashMap<DerivationId, DerivationRow> = HashMap::new();
    for row in db
        .query_all_raw(DERIVATIONS_WITH_OUTPUTS_QUERY.bind([uuids(derivations)]))
        .await?
    {
        let (hash, name): (String, String) = (row.try_get("", "hash")?, row.try_get("", "name")?);
        let derivation = found
            .entry(DerivationId::new(row.try_get("", "id")?))
            .or_insert(DerivationRow {
                drv_path: derivation_file_path(&hash, &name),
                name,
                pname: row.try_get("", "pname")?,
                outputs: Vec::new(),
                is_fixed_output: row.try_get("", "is_fixed_output")?,
            });
        if let (Some(output), Some(hash)) = (
            row.try_get::<Option<String>>("", "output")?,
            row.try_get::<Option<String>>("", "output_hash")?,
        ) {
            derivation.outputs.push((output, hash));
        }
    }
    Ok(found)
}

pub(super) async fn load_package_read_paths<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    derivations: &[DerivationId],
) -> Result<HashMap<DerivationId, Vec<PackageReadPathRow>>, DbErr> {
    let mut found: HashMap<DerivationId, Vec<PackageReadPathRow>> = HashMap::new();
    for row in db
        .query_all_raw(
            PACKAGE_READ_PATHS_QUERY.bind([project.into_inner().into(), uuids(derivations)]),
        )
        .await?
    {
        found
            .entry(DerivationId::new(row.try_get("", "derivation")?))
            .or_default()
            .push(PackageReadPathRow {
                hash: row.try_get("", "hash")?,
                package: row.try_get("", "package")?,
                role: row.try_get("", "role")?,
                source_attribute: row.try_get("", "source_attribute")?,
            });
    }
    Ok(found)
}

pub(super) async fn load_package_descriptions_with_drv_read_flag<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    derivations: &[DerivationId],
) -> Result<HashMap<DerivationId, DerivationPackageDescriptionRow>, DbErr> {
    let query =
        DERIVATION_DESCRIPTIONS_QUERY.bind([project.into_inner().into(), uuids(derivations)]);
    one_row_by_id(db, query, DerivationId::new).await
}

pub(super) async fn load_stored_path_copies<C: ConnectionTrait>(
    db: &C,
    copies: &[CachedPathId],
) -> Result<HashMap<CachedPathId, StoredPathRow>, DbErr> {
    let query = STORED_PATH_COPIES_QUERY.bind([cached_path_ids(copies)]);
    one_row_by_id(db, query, CachedPathId::new).await
}

pub(super) async fn load_project_files_with_checksum<C: ConnectionTrait>(
    db: &C,
    copies: &[CachedPathId],
    patterns: &[ProjectFilePattern],
) -> Result<HashMap<CachedPathId, Vec<PackageFile>>, DbErr> {
    let read_file = |row: &QueryResult| {
        let path: String = row.try_get("", "file_path")?;
        let executable = row.try_get("", "executable")?;
        let compiled: bool = row.try_get("", "compiled_program")?;
        Ok(PackageFile {
            interpreted: executable && !compiled,
            path,
            size: u64::try_from(row.try_get::<i64>("", "size")?).unwrap_or_default(),
            executable,
            archive: row.try_get("", "archive")?,
            structured: row.try_get("", "structured")?,
            static_binary: row.try_get("", "static_binary")?,
            python_packaged: row.try_get("", "python_packaged")?,
            compiler: row.try_get("", "compiler")?,
            interpreter: row.try_get("", "interpreter")?,
            sha512: row.try_get("", "digest")?,
            download_url: None,
        })
    };
    let programs = PROGRAM_AND_ARCHIVE_FILES_QUERY.bind([cached_path_ids(copies), sha512()]);
    let mut files = rows_by_id(db, programs, read_file).await?;
    if !patterns.is_empty() {
        let patterns: Vec<String> = patterns
            .iter()
            .map(|pattern| file_pattern_to_sql_like(&pattern.file_pattern))
            .collect();
        let others = FILES_OF_PROJECT_PATTERNS_QUERY.bind([
            cached_path_ids(copies),
            sha512(),
            patterns.into(),
        ]);
        for (copy, others) in rows_by_id(db, others, read_file).await? {
            files.entry(copy).or_default().extend(others);
        }
    }
    Ok(files)
}

fn file_pattern_to_sql_like(pattern: &str) -> String {
    let mut like = String::with_capacity(pattern.len());
    for character in pattern.to_lowercase().chars() {
        match character {
            '*' => like.push('%'),
            '%' | '_' | '\\' => like.extend(['\\', character]),
            _ => like.push(character),
        }
    }
    like
}

async fn ids_of<C: ConnectionTrait>(
    db: &C,
    query: Statement,
) -> Result<HashSet<CachedPathId>, DbErr> {
    db.query_all_raw(query)
        .await?
        .iter()
        .map(|row| Ok(CachedPathId::new(row.try_get("", "id")?)))
        .collect()
}

#[derive(Debug, Clone)]
pub(super) struct DerivationInput {
    pub(super) id: DerivationId,
    pub(super) name: String,
    pub(super) is_fixed_output: bool,
    pub(super) hashes: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct DerivationInputs {
    pub(super) derivations: Vec<DerivationInput>,
    pub(super) local_files: BTreeMap<String, String>,
}

impl DerivationInputs {
    pub(super) fn built_from_any_source(&self, sources: &BTreeSet<&str>) -> bool {
        let outputs = self.derivations.iter().flat_map(|input| &input.hashes);
        let mut hashes = outputs.chain(self.local_files.keys());
        hashes.any(|hash| sources.contains(hash.as_str()))
    }
}

pub(super) async fn load_derivation_inputs<C: ConnectionTrait>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<HashMap<DerivationId, DerivationInputs>, DbErr> {
    let query = DIRECT_BUILD_INPUTS_QUERY.bind([uuids(derivations)]);
    let mut found: HashMap<DerivationId, DerivationInputs> = HashMap::new();
    for row in db.query_all_raw(query).await? {
        let inputs = found
            .entry(DerivationId::new(row.try_get("", "id")?))
            .or_default();
        if let Some(input) = row.try_get::<Option<uuid::Uuid>>("", "input")? {
            inputs.derivations.push(DerivationInput {
                id: DerivationId::new(input),
                name: row.try_get("", "name")?,
                is_fixed_output: row.try_get("", "is_fixed_output")?,
                hashes: row.try_get("", "hashes")?,
            });
        }
    }
    let query = LOCAL_BUILD_INPUTS_QUERY.bind([uuids(derivations)]);
    for row in db.query_all_raw(query).await? {
        let path: String = row.try_get("", "store_path")?;
        let derivation = DerivationId::new(row.try_get("", "id")?);
        if let (Some(inputs), Some((hash, name))) =
            (found.get_mut(&derivation), path.split_once('-'))
        {
            inputs.local_files.insert(hash.to_owned(), name.to_owned());
        }
    }
    Ok(found)
}

pub(super) async fn find_store_paths_with_all_sha512<C: ConnectionTrait>(
    db: &C,
    copies: &[CachedPathId],
) -> Result<HashSet<CachedPathId>, DbErr> {
    ids_of(
        db,
        PATHS_WITH_EVERY_CHECKSUM_QUERY.bind([cached_path_ids(copies), sha512()]),
    )
    .await
}

pub(super) async fn cached_paths_with_static_library<C: ConnectionTrait>(
    db: &C,
    copies: &[CachedPathId],
) -> Result<HashSet<CachedPathId>, DbErr> {
    ids_of(
        db,
        PATHS_WITH_STATIC_LIBRARY_QUERY.bind([cached_path_ids(copies)]),
    )
    .await
}

pub(super) async fn load_binary_paths_in_sources<C: ConnectionTrait>(
    db: &C,
    copies: &[CachedPathId],
) -> Result<HashMap<CachedPathId, Vec<String>>, DbErr> {
    let query = BINARIES_IN_SOURCES_QUERY.bind([cached_path_ids(copies)]);
    rows_by_id(db, query, |row| row.try_get("", "file_path")).await
}

pub(super) async fn load_windows_program_paths<C: ConnectionTrait>(
    db: &C,
    copies: &[CachedPathId],
) -> Result<HashMap<CachedPathId, Vec<String>>, DbErr> {
    let query = WINDOWS_PROGRAMS_QUERY.bind([cached_path_ids(copies)]);
    rows_by_id(db, query, |row| row.try_get("", "file_path")).await
}

pub(super) async fn load_store_path_read_results<C: ConnectionTrait>(
    db: &C,
    copies: &[CachedPathId],
) -> Result<HashMap<CachedPathId, StorePathReadResult>, DbErr> {
    db.query_all_raw(STORE_PATH_READ_RESULTS_QUERY.bind([cached_path_ids(copies)]))
        .await?
        .iter()
        .map(|row| {
            let copy = CachedPathId::new(row.try_get("", "id")?);
            let result = StorePathReadResult {
                has_regular_files: row.try_get("", "has_regular_files")?,
                may_contain_windows_program: row.try_get("", "may_contain_windows_program")?,
                has_unopened_package_files: row.try_get("", "has_unopened_package_files")?,
                ecosystems: row.try_get("", "ecosystems")?,
                extra_source_ecosystems: row.try_get("", "extra_source_ecosystems")?,
            };
            Ok((copy, result))
        })
        .collect()
}

pub(super) async fn list_sbom_files<C: ConnectionTrait>(
    db: &C,
    copies: &[CachedPathId],
) -> Result<HashMap<CachedPathId, Vec<StorePathFile>>, DbErr> {
    let query = SBOM_FILES_QUERY.bind([cached_path_ids(copies)]);
    rows_by_id(db, query, |row| StorePathFile::from_query_result(row, "")).await
}

#[derive(Debug, Clone, Default)]
pub(super) struct FullyReadFilePatternsAndSizeLimitReached {
    pub(super) patterns: BTreeSet<String>,
    pub(super) stopped_at_size_limit: bool,
}

pub(super) async fn load_file_pattern_reads<C: ConnectionTrait>(
    db: &C,
    copies: &[CachedPathId],
) -> Result<HashMap<CachedPathId, FullyReadFilePatternsAndSizeLimitReached>, DbErr> {
    let mut reads: HashMap<CachedPathId, FullyReadFilePatternsAndSizeLimitReached> = HashMap::new();
    for row in db
        .query_all_raw(FILE_PATTERN_READS_QUERY.bind([cached_path_ids(copies)]))
        .await?
    {
        let pattern: String = row.try_get("", "pattern")?;
        if is_old_built_in_marker(&pattern) {
            continue;
        }
        let read = reads
            .entry(CachedPathId::new(row.try_get("", "id")?))
            .or_default();
        read.patterns.insert(pattern);
        read.stopped_at_size_limit |= row.try_get::<bool>("", "read_stopped_at_size_limit")?;
    }
    Ok(reads)
}

pub(super) async fn load_symlink_store_paths<C: ConnectionTrait>(
    db: &C,
    copies: &[CachedPathId],
) -> Result<HashMap<CachedPathId, Vec<String>>, DbErr> {
    let query = SYMLINK_STORE_PATHS_QUERY.bind([cached_path_ids(copies)]);
    rows_by_id(db, query, |row| row.try_get("", "hash")).await
}

pub(super) async fn load_source_file_hashes<C: ConnectionTrait>(
    db: &C,
    copies: &[CachedPathId],
) -> Result<HashMap<CachedPathId, Vec<u8>>, DbErr> {
    db.query_all_raw(SOURCE_FILE_HASHES_QUERY.bind([cached_path_ids(copies)]))
        .await?
        .iter()
        .map(|row| {
            Ok((
                CachedPathId::new(row.try_get("", "id")?),
                row.try_get("", "hashes")?,
            ))
        })
        .collect()
}

pub(super) async fn load_file_texts_by_sha256<C: ConnectionTrait>(
    db: &C,
    checksums: Vec<Vec<u8>>,
) -> Result<HashMap<Vec<u8>, Vec<u8>>, DbErr> {
    if checksums.is_empty() {
        return Ok(HashMap::new());
    }
    db.query_all_raw(FILE_TEXTS_QUERY.bind([checksums.into()]))
        .await?
        .iter()
        .map(|row| Ok((row.try_get("", "sha256")?, row.try_get("", "text")?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_pattern_matches_only_with_its_stars() {
        for (pattern, like) in [
            ("*.DLL", "%.dll"),
            ("lib_*%.so", "lib\\_%\\%.so"),
            ("a\\b", "a\\\\b"),
        ] {
            assert_eq!(file_pattern_to_sql_like(pattern), like);
        }
    }
}
