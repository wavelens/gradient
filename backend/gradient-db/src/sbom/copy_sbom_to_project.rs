/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use gradient_types::*;
use sea_orm::prelude::Uuid;
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder,
};

use crate::chunked::{fetch_in_chunks, insert_in_chunks};
use crate::evaluations::sbom_store_paths::sbom_store_paths;
use crate::lookup::by_id;
use crate::sbom::settings_reads::{
    MAX_SBOM_ENTRIES_PER_KIND, load_lock_reader_wasm_checksums_by_id, load_project_custom_licenses,
    load_project_file_patterns, load_project_lock_file_parsers_by_name,
};

const ROWS_PER_INSERT: usize = 1000;

#[derive(Debug, Default)]
pub struct SbomCopyResult {
    pub answer_group_ids: Vec<Uuid>,
    pub manufacturer_before_after: Option<(Option<MManufacturer>, MManufacturer)>,
    pub licenses: Vec<MCustomLicense>,
    pub readers: Vec<LockFileReaderCopy>,
    pub conflicting_license_ids: Vec<String>,
    pub reader_conflict_patterns: Vec<String>,
    pub missing_file_patterns: Vec<String>,
    pub conflicting_package_names: BTreeSet<String>,
}

#[derive(Debug)]
pub struct LockFileReaderCopy {
    pub source_reader_id: LockFileParserId,
    pub program_sha256: Option<String>,
    pub reader: MLockFileParser,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "The target project can have at most {MAX_SBOM_ENTRIES_PER_KIND} {kind}. It has {existing} and the move adds {added} more. Delete some in either project first."
)]
pub struct MoveExceedsMaximumError {
    pub kind: &'static str,
    pub existing: usize,
    pub added: usize,
}

impl MoveExceedsMaximumError {
    fn check(kind: &'static str, existing: usize, added: usize) -> Result<(), Self> {
        if added > 0 && existing + added > MAX_SBOM_ENTRIES_PER_KIND {
            return Err(Self {
                kind,
                existing,
                added,
            });
        }
        Ok(())
    }
}

pub async fn move_product_answers_to_project<C: ConnectionTrait>(
    db: &C,
    releases: &[ProductReleaseId],
    to: ProjectId,
) -> Result<(), DbErr> {
    for chunk in releases.chunks(crate::IN_CHUNK_SIZE) {
        EPackageFieldOverride::update_many()
            .col_expr(CPackageFieldOverride::Project, Expr::value(to))
            .filter(CPackageFieldOverride::Release.is_in(chunk.iter().copied()))
            .exec(db)
            .await?;
    }
    Ok(())
}

/// Answers the other project already has for the same question stay valid there.
pub async fn copy_answers_to_project<C: ConnectionTrait>(
    db: &C,
    from: ProjectId,
    to: ProjectId,
    result: &mut SbomCopyResult,
) -> Result<(), DbErr> {
    let mut existing: HashMap<_, Vec<MPackageFieldOverride>> = HashMap::new();
    for answer in load_project_answers(db, to).await? {
        let of_question = existing.entry(answered_question(&answer)).or_default();
        of_question.push(answer);
    }
    let contents = |answer: &MPackageFieldOverride| {
        let answer = answer.clone();
        (answer.value, answer.reason, answer.expected_text)
    };
    let mut missing = Vec::new();
    for answer in load_project_answers(db, from).await? {
        match existing.get(&answered_question(&answer)) {
            Some(others)
                if others
                    .iter()
                    .any(|other| contents(other) == contents(&answer)) => {}
            Some(_) => {
                result.conflicting_package_names.insert(answer.answer_key);
            }
            None => missing.push(answer),
        }
    }
    let mut groups = BTreeMap::new();
    let copies: Vec<APackageFieldOverride> = missing
        .into_iter()
        .map(|answer| {
            MPackageFieldOverride {
                id: PackageFieldOverrideId::now_v7(),
                project: to,
                answer_group_id: *groups
                    .entry(answer.answer_group_id)
                    .or_insert_with(Uuid::now_v7),
                replaced_by: None,
                ..answer
            }
            .into_active_model()
        })
        .collect();
    result.answer_group_ids = groups.into_values().collect();
    insert_in_chunks(db, copies, ROWS_PER_INSERT, None).await
}

type AnsweredQuestion = (
    String,
    gradient_entity::package_field_override::PackageField,
    Option<String>,
);

fn answered_question(answer: &MPackageFieldOverride) -> AnsweredQuestion {
    (
        answer.answer_key.clone(),
        answer.field,
        answer.question.clone(),
    )
}

async fn load_project_answers<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<MPackageFieldOverride>, DbErr> {
    let mut answers = EPackageFieldOverride::find()
        .filter(CPackageFieldOverride::Project.eq(project))
        .filter(CPackageFieldOverride::Release.is_null())
        .filter(CPackageFieldOverride::UndoneAt.is_null())
        .order_by_asc(CPackageFieldOverride::CreatedAt)
        .order_by_asc(CPackageFieldOverride::Id)
        .all(db)
        .await?;
    let not_undone: HashSet<PackageFieldOverrideId> =
        answers.iter().map(|answer| answer.id).collect();
    answers.retain(|answer| {
        answer
            .replaced_by
            .is_none_or(|newer| !not_undone.contains(&newer))
    });
    Ok(answers)
}

pub async fn plan_sbom_copy<C: ConnectionTrait>(
    db: &C,
    from: ProjectId,
    to: ProjectId,
) -> Result<Result<SbomCopyResult, MoveExceedsMaximumError>, DbErr> {
    let mut result = SbomCopyResult {
        manufacturer_before_after: select_manufacturer_if_empty(db, from, to).await?,
        missing_file_patterns: source_patterns_not_matching_target(db, from, to).await?,
        ..Default::default()
    };
    let licenses = select_custom_licenses(db, from, to, &mut result).await?;
    let readers = select_lock_file_readers(db, from, to, &mut result).await?;
    Ok(licenses.and(readers).map(|()| result))
}

pub async fn write_selected_licenses_readers_manufacturer<C: ConnectionTrait>(
    db: &C,
    selected: &SbomCopyResult,
) -> Result<(), DbErr> {
    let licenses = selected.licenses.iter().cloned();
    let licenses = licenses.map(IntoActiveModel::into_active_model).collect();
    insert_in_chunks::<ACustomLicense, _>(db, licenses, ROWS_PER_INSERT, None).await?;
    for LockFileReaderCopy {
        reader,
        source_reader_id,
        ..
    } in &selected.readers
    {
        let mut reader = reader.clone();
        if reader.wasm.is_some() {
            reader.wasm = by_id::<ELockFileParser, _>(db, *source_reader_id)
                .await?
                .ok_or_else(|| DbErr::RecordNotFound(source_reader_id.to_string()))?
                .wasm;
        }
        crate::rows::insert::<ELockFileParser, _>(db, reader).await?;
    }
    if let Some((_, manufacturer)) = &selected.manufacturer_before_after {
        crate::rows::upsert_row::<EManufacturer, _>(db, manufacturer.clone()).await?;
    }
    Ok(())
}

async fn select_custom_licenses<C: ConnectionTrait>(
    db: &C,
    from: ProjectId,
    to: ProjectId,
    result: &mut SbomCopyResult,
) -> Result<Result<(), MoveExceedsMaximumError>, DbErr> {
    let existing: HashMap<String, MCustomLicense> = load_project_custom_licenses(db, to)
        .await?
        .into_iter()
        .map(|license| (license.license_ref.clone(), license))
        .collect();
    for license in load_project_custom_licenses(db, from).await? {
        match existing.get(&license.license_ref) {
            Some(other) if (&other.name, &other.text) == (&license.name, &license.text) => {}
            Some(_) => result.conflicting_license_ids.push(license.license_ref),
            None => result.licenses.push(MCustomLicense {
                id: CustomLicenseId::now_v7(),
                project: to,
                managed: false,
                ..license
            }),
        }
    }
    Ok(MoveExceedsMaximumError::check(
        "custom licenses",
        existing.len(),
        result.licenses.len(),
    ))
}

async fn select_lock_file_readers<C: ConnectionTrait>(
    db: &C,
    from: ProjectId,
    to: ProjectId,
    result: &mut SbomCopyResult,
) -> Result<Result<(), MoveExceedsMaximumError>, DbErr> {
    let read_files =
        |reader: &MLockFileParser| (reader.file_pattern.to_lowercase(), reader.pname.clone());
    let existing: HashMap<_, MLockFileParser> = load_project_lock_file_parsers_by_name(db, to)
        .await?
        .into_iter()
        .map(|reader| (read_files(&reader), reader))
        .collect();
    let programs = load_lock_reader_wasm_checksums_by_id(db, from).await?;
    let target_programs = load_lock_reader_wasm_checksums_by_id(db, to).await?;
    for reader in load_project_lock_file_parsers_by_name(db, from).await? {
        let program_sha256 = programs.get(&reader.id);
        match existing.get(&read_files(&reader)) {
            Some(other)
                if (&other.text_settings, target_programs.get(&other.id))
                    == (&reader.text_settings, program_sha256) => {}
            Some(_) => result.reader_conflict_patterns.push(reader.file_pattern),
            None => result.readers.push(LockFileReaderCopy {
                source_reader_id: reader.id,
                program_sha256: program_sha256.cloned(),
                reader: MLockFileParser {
                    id: LockFileParserId::now_v7(),
                    project: to,
                    managed: false,
                    ..reader
                },
            }),
        }
    }
    Ok(MoveExceedsMaximumError::check(
        "lock file readers",
        existing.len(),
        result.readers.len(),
    ))
}

async fn source_patterns_not_matching_target<C: ConnectionTrait>(
    db: &C,
    from: ProjectId,
    to: ProjectId,
) -> Result<Vec<String>, DbErr> {
    let settings = |pattern: &MProjectFilePattern| {
        let name = pattern.file_pattern.to_lowercase();
        (name, pattern.executable, pattern.archive)
    };
    let existing: HashSet<_> = load_project_file_patterns(db, to)
        .await?
        .iter()
        .map(settings)
        .collect();
    let mut missing = load_project_file_patterns(db, from).await?;
    missing.retain(|pattern| !existing.contains(&settings(pattern)));
    Ok(missing
        .into_iter()
        .map(|pattern| pattern.file_pattern)
        .collect())
}

async fn select_manufacturer_if_empty<C: ConnectionTrait>(
    db: &C,
    from: ProjectId,
    to: ProjectId,
) -> Result<Option<(Option<MManufacturer>, MManufacturer)>, DbErr> {
    let Some(copied) = EManufacturer::find_by_id(from).one(db).await? else {
        return Ok(None);
    };
    let before = EManufacturer::find_by_id(to).one(db).await?;
    let existing = before.clone().unwrap_or_default();
    let has_value = |manufacturer: &MManufacturer| {
        manufacturer.name.is_some()
            || manufacturer.contact.is_some()
            || manufacturer.security_contact.is_some()
            || manufacturer.report_encryption_key.is_some()
    };
    if existing.managed || has_value(&existing) || !has_value(&copied) {
        return Ok(None);
    }
    let after = MManufacturer {
        project: to,
        signing_cache: existing.signing_cache,
        managed: false,
        ..copied
    };
    Ok(Some((before, after)))
}

pub async fn copy_package_descriptions_to_project<C: ConnectionTrait>(
    db: &C,
    sbom_evaluations: &[EvaluationId],
    from: ProjectId,
    to: ProjectId,
) -> Result<(), DbErr> {
    let mut derivations = BTreeSet::new();
    for evaluation in sbom_evaluations {
        let paths = sbom_store_paths(db, *evaluation).await?;
        derivations.extend(paths.into_iter().map(|path| path.derivation));
    }
    let derivations: Vec<DerivationId> = derivations.into_iter().collect();
    let descriptions = fetch_in_chunks(&derivations, |chunk| async move {
        EProjectDerivationMeta::find()
            .filter(CProjectDerivationMeta::Project.eq(from))
            .filter(CProjectDerivationMeta::Derivation.is_in(chunk))
            .all(db)
            .await
    })
    .await?;
    let copies: Vec<AProjectDerivationMeta> = descriptions
        .into_iter()
        .map(|description| {
            MProjectDerivationMeta {
                project: to,
                ..description
            }
            .into_active_model()
        })
        .collect();
    let keep_existing = OnConflict::new().do_nothing().to_owned();
    insert_in_chunks(db, copies, ROWS_PER_INSERT, Some(keep_existing)).await
}
