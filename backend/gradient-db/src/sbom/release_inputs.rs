/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use gradient_entity::entry_point::Licenses;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_sbom::{
    AnswerContent, AnswerField, CompanyProduct, CustomLicense, LOCK_FILE_QUESTION_PREFIX,
    Manufacturer, MergeSbomInput, PackageFieldOverride, ProductRelease, ProjectFilePattern,
    license_and_author_from_manifest, read_locked_input_sources,
};
use gradient_types::input::vec_to_hex;
use gradient_types::*;
use gradient_util::store_path::strip_store_prefix;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, TransactionTrait,
};

use super::license_text_recognition::resolve_license_files;
use super::lockfile_and_vendor_texts::{
    KeptLockFileReadOutcomes, LockFileReadState, LockFileToRead, UnreadLockFileChoice,
    run_blocking_and_map_panic,
};
use super::merge_input_from_rows::{
    ProjectSbomSettings, SbomInputs, add_flake_input_download_urls, build_merge_sbom_input,
    hex_text, map_store_paths_to_user_hashes,
};
use super::release_read_limits::ReleaseReadLimits;
use super::select_package_files::{collect_lock_files, collect_source_root_lock_files};
use super::store_path_rows::{StorePathRows, group_outputs_by_derivation};
use super::stored_fact_queries::*;
use crate::evaluations::package_read_paths::find_derivations_for_output_hashes;
use crate::evaluations::read_output_files_pipeline::load_lock_file_patterns;
use crate::evaluations::sbom_store_paths::{
    SbomStorePath, StorePathRole, derivation_store_paths, strip_package_version,
};
use crate::graph::sbom::load_derivation_dependencies;
use crate::store_path_content_variant_reader_choice::highest_ranked_trusted_content_variant_by_store_path_hash_for_project;

const MANIFEST_BATCH_SIZE: usize = 64;
const MAX_PACKAGE_ANSWER_ROUNDS: usize = 4;

#[derive(Debug, Clone, Copy)]
pub enum SbomPurpose<'a> {
    Release(&'a MProductRelease),
    Build {
        build: BuildJobId,
        include_build_dependencies: bool,
    },
}

enum ReleaseInputLoadResult {
    NotFound,
    UploadedProgramsPending {
        project: ProjectId,
        files: Vec<LockFileToRead>,
    },
    Loaded(Box<MergeSbomInput>),
}

impl ReleaseInputLoadResult {
    fn into_input(self) -> Option<MergeSbomInput> {
        match self {
            Self::Loaded(input) => Some(*input),
            Self::NotFound | Self::UploadedProgramsPending { .. } => None,
        }
    }
}

pub async fn load_release_inputs<C>(
    db: &C,
    mapping: &Arc<dyn StorePathMapping>,
    purpose: SbomPurpose<'_>,
) -> Result<Option<MergeSbomInput>, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let choice = UnreadLockFileChoice::RunUploadedProgramsIfPermitNotNeeded;
    let loaded =
        load_inputs_with_unread_lock_choice(db, mapping, purpose, choice, HashMap::new()).await?;
    Ok(loaded.into_input())
}

pub async fn load_release_inputs_from_earlier_runs<C>(
    db: &C,
    mapping: &Arc<dyn StorePathMapping>,
    purpose: SbomPurpose<'_>,
) -> Result<Option<MergeSbomInput>, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let choice = UnreadLockFileChoice::UseEarlierResultsOnly;
    let loaded =
        load_inputs_with_unread_lock_choice(db, mapping, purpose, choice, HashMap::new()).await?;
    Ok(loaded.into_input())
}

pub async fn load_release_inputs_with_permit<C, P, E>(
    db: &C,
    mapping: &Arc<dyn StorePathMapping>,
    purpose: SbomPurpose<'_>,
    permit: P,
    acquire: impl AsyncFnOnce() -> Result<P, E>,
) -> Result<(Option<MergeSbomInput>, P), E>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
    E: From<DbErr>,
{
    let choice = UnreadLockFileChoice::StopOnUnread;
    let loaded =
        load_inputs_with_unread_lock_choice(db, mapping, purpose, choice, HashMap::new()).await?;
    let ReleaseInputLoadResult::UploadedProgramsPending { project, files } = loaded else {
        return Ok((loaded.into_input(), permit));
    };
    drop(permit);

    let choice = UnreadLockFileChoice::RunUploadedPrograms;
    let limits = ReleaseReadLimits::default();
    let mut reads = LockFileReadState::new(project, limits, choice, HashMap::new());
    reads.load_release_lock_files(db, files).await?;
    let (outcomes, _release_guard) = reads.into_kept_reads_and_guard();

    let permit = acquire().await?;
    let choice = UnreadLockFileChoice::UseEarlierResultsOnly;
    let loaded =
        load_inputs_with_unread_lock_choice(db, mapping, purpose, choice, outcomes).await?;
    Ok((loaded.into_input(), permit))
}

async fn load_inputs_with_unread_lock_choice<C>(
    db: &C,
    mapping: &Arc<dyn StorePathMapping>,
    purpose: SbomPurpose<'_>,
    choice: UnreadLockFileChoice,
    outcomes: KeptLockFileReadOutcomes,
) -> Result<ReleaseInputLoadResult, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let Some(inputs) = load_sbom_inputs(db, purpose).await? else {
        return Ok(ReleaseInputLoadResult::NotFound);
    };
    let project = inputs.project;
    let mapper = StorePathMapper::for_project(Arc::clone(mapping), project)
        .await
        .map_err(|error| DbErr::Custom(error.to_string()))?;
    let settings = load_sbom_settings(db, project).await?;
    let rows = load_store_path_rows(db, &inputs, &settings).await?;

    let answered_lock_files: HashSet<(String, String)> = inputs
        .answers
        .iter()
        .filter(|answer| answer.field == AnswerField::Contents)
        .flat_map(|answer| {
            let own = answer.question.as_deref();
            let own = own.map(|question| (answer.answer_key.as_str(), question));
            let others = answer.other_package_questions.iter();
            own.into_iter()
                .chain(others.map(|other| (other.answer_key.as_str(), other.question.as_str())))
        })
        .map(|(answer_key, question)| {
            let path = question.strip_prefix(LOCK_FILE_QUESTION_PREFIX);
            (answer_key.to_owned(), path.unwrap_or(question).to_owned())
        })
        .collect();
    let flake_lock = rows.flake_lock().and_then(|lock| lock.sha256.clone());
    let flake_lock = load_file_texts_by_sha256(db, flake_lock.into_iter().collect()).await?;
    let flake_inputs: BTreeMap<String, String> = flake_lock
        .values()
        .flat_map(|text| read_locked_input_sources(text))
        .collect();
    let (rows, mapper, flake_inputs, packages, mut to_read) =
        run_blocking_and_map_panic(move || {
            let mut to_read = Vec::new();
            let input_source_paths = rows
                .paths
                .keys()
                .map(|hash| rows.store_path(hash))
                .filter(|path| flake_inputs.contains_key(&mapper.outbound_if_store_path(path)))
                .collect();
            let groups = group_outputs_by_derivation(&rows);
            let files: Vec<_> = groups
                .iter()
                .map(|package| {
                    collect_lock_files(&rows, package, &input_source_paths, &mut to_read)
                })
                .collect();
            collect_source_root_lock_files(&rows, &groups, &mut to_read);
            let packages: Vec<_> = groups.into_iter().zip(files).collect();
            (rows, mapper, flake_inputs, packages, to_read)
        })
        .await?;

    for file in &mut to_read {
        let name = match file.pname.as_str() {
            "" => {
                let program = file.program_drv_path.as_deref().unwrap_or_default();
                let program = strip_store_prefix(program).split_once('-');
                strip_package_version(program.unwrap_or_default().1)
            }
            pname => pname,
        };
        let place = (format!("nix:{name}"), file.path.clone());
        file.has_saved_answer = answered_lock_files.contains(&place);
    }
    let files = match choice {
        UnreadLockFileChoice::StopOnUnread => to_read.clone(),
        _ => Vec::new(),
    };
    let limits = ReleaseReadLimits::default();
    let mut reads = LockFileReadState::new(project, limits, choice, outcomes);
    let Some(lock_packages) = reads.load_release_lock_files(db, to_read).await? else {
        return Ok(ReleaseInputLoadResult::UploadedProgramsPending { project, files });
    };
    let mut input = run_blocking_and_map_panic(move || {
        let mut input = build_merge_sbom_input(inputs, settings, &rows, packages, lock_packages);
        map_store_paths_to_user_hashes(&mut input, &mapper);
        add_flake_input_download_urls(&mut input, &flake_inputs);
        input
    })
    .await?;
    fill_facts_from_package_manifests(db, &mut input).await?;
    resolve_license_files(db, &mut input).await?;
    Ok(ReleaseInputLoadResult::Loaded(Box::new(input)))
}

async fn fill_build_inputs<C: ConnectionTrait>(
    db: &C,
    rows: &mut StorePathRows,
) -> Result<(), DbErr> {
    let with_lock_files = rows.shipped_derivation_ids_with_dependency_lock_files();
    rows.inputs_by_derivation = load_derivation_inputs(db, &with_lock_files).await?;
    let direct = rows.inputs_by_derivation.values();
    let direct: Vec<&DerivationInput> = direct.flat_map(|inputs| &inputs.derivations).collect();
    let direct = rows.build_ids_with_unloaded_inputs(&direct);
    let found = load_derivation_inputs(db, &direct).await?;
    rows.inputs_by_derivation.extend(found);

    let packages = with_lock_files.iter();
    let unused: Vec<&DerivationInput> = packages
        .flat_map(|derivation| rows.unused_inputs_of_inputs(*derivation))
        .collect();
    let unused = rows.build_ids_with_unloaded_inputs(&unused);
    let found = load_derivation_inputs(db, &unused).await?;
    rows.inputs_by_derivation.extend(found);
    Ok(())
}

async fn fill_facts_from_package_manifests<C: ConnectionTrait>(
    db: &C,
    input: &mut MergeSbomInput,
) -> Result<(), DbErr> {
    let manifests = input
        .derivations
        .iter()
        .flat_map(|output| &output.source_root_manifests);
    let names: BTreeMap<String, String> = manifests
        .map(|manifest| (manifest.sha256.clone(), manifest.path.clone()))
        .collect();
    let checksums: Vec<Vec<u8>> = names
        .keys()
        .filter_map(|checksum| hex::decode(checksum).ok())
        .collect();
    let names = Arc::new(names);
    for batch in checksums.chunks(MANIFEST_BATCH_SIZE) {
        let texts = load_file_texts_by_sha256(db, batch.to_vec()).await?;
        let names = Arc::clone(&names);
        let packages: HashMap<String, _> = run_blocking_and_map_panic(move || {
            let texts = texts.iter().filter_map(|(sha256, text)| {
                let checksum = hex_text(sha256);
                let package = license_and_author_from_manifest(names.get(&checksum)?, text);
                Some((checksum, package))
            });
            texts.collect()
        })
        .await?;
        let manifests = input
            .derivations
            .iter_mut()
            .flat_map(|output| &mut output.source_root_manifests);
        for manifest in manifests {
            if let Some(package) = packages.get(&manifest.sha256) {
                manifest.package = package.clone();
            }
        }
    }
    Ok(())
}

async fn load_sbom_inputs<C: ConnectionTrait>(
    db: &C,
    purpose: SbomPurpose<'_>,
) -> Result<Option<SbomInputs>, DbErr> {
    let (evaluation, entry_points, start_derivations) = match purpose {
        SbomPurpose::Release(release) => {
            let Some(evaluation) = release.evaluation else {
                return Ok(None);
            };
            let selected = CEntryPoint::Eval.is_in(release.packages.iter().cloned());
            (evaluation, selected, Vec::new())
        }
        SbomPurpose::Build { build, .. } => {
            let Some(job) = EBuildJob::find_by_id(build).one(db).await? else {
                return Ok(None);
            };
            let selected = CEntryPoint::Derivation.eq(job.derivation);
            (job.evaluation, selected, vec![job.derivation])
        }
    };
    let Some(evaluation) = EEvaluation::find_by_id(evaluation).one(db).await? else {
        return Ok(None);
    };
    let Some(task) = evaluation.task else {
        return Ok(None);
    };
    let Some(task) = ETask::find_by_id(task).one(db).await? else {
        return Ok(None);
    };
    let entry_points = EEntryPoint::find()
        .filter(CEntryPoint::Evaluation.eq(evaluation.id))
        .filter(entry_points)
        .order_by_asc(CEntryPoint::Id)
        .all(db)
        .await?;
    let commit = ECommit::find_by_id(evaluation.commit).one(db).await?;

    let mut inputs = SbomInputs {
        project: task.project,
        start_derivations,
        licenses_by_derivation: HashMap::new(),
        packages_without_entry_point: Vec::new(),
        product: None,
        release: ProductRelease {
            version: None,
            commit: commit.map(|commit| vec_to_hex(&commit.hash)),
            repository: Some(task.repository).filter(|address| !address.is_empty()),
        },
        manufacturer: None,
        answers: Vec::new(),
        include_build_dependencies: false,
        packages_evaluation_active: false,
        evaluation,
    };
    for entry_point in &entry_points {
        if !inputs.start_derivations.contains(&entry_point.derivation) {
            inputs.start_derivations.push(entry_point.derivation);
        }
        let licenses: &mut Licenses = inputs
            .licenses_by_derivation
            .entry(entry_point.derivation)
            .or_default();
        if licenses.0.is_empty() {
            *licenses = entry_point.licenses.clone();
        }
    }
    match purpose {
        SbomPurpose::Release(release) => {
            let found: HashSet<&str> = entry_points.iter().map(|entry| &*entry.eval).collect();
            inputs.packages_without_entry_point = release
                .packages
                .iter()
                .filter(|package| !found.contains(package.as_str()))
                .cloned()
                .collect();
            inputs.release.version = release.version.clone();
            inputs.packages_evaluation_active = packages_still_being_read(db, release).await?;
            inputs.product = EProduct::find_by_id(release.product)
                .one(db)
                .await?
                .map(|product| CompanyProduct {
                    name: product.name,
                    license: None,
                });
            inputs.manufacturer = load_manufacturer_row(db, task.project).await?;
            inputs.answers = load_effective_answers(db, task.project, release.id).await?;
        }
        SbomPurpose::Build {
            include_build_dependencies,
            ..
        } => inputs.include_build_dependencies = include_build_dependencies,
    }
    Ok(Some(inputs))
}

pub async fn packages_still_being_read<C: ConnectionTrait>(
    db: &C,
    release: &MProductRelease,
) -> Result<bool, DbErr> {
    let Some(evaluation) = release.sbom_evaluation else {
        return Ok(false);
    };
    let status: Option<EvaluationStatus> = EEvaluation::find_by_id(evaluation)
        .select_only()
        .column(CEvaluation::Status)
        .into_tuple()
        .one(db)
        .await?;
    Ok(status.is_some_and(|status| status.is_active()))
}

async fn load_manufacturer_row<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Option<Manufacturer>, DbErr> {
    let manufacturer = EManufacturer::find_by_id(project).one(db).await?;
    Ok(manufacturer.and_then(|manufacturer| {
        Some(Manufacturer {
            security_contact: manufacturer.security_contact_or_contact(),
            name: manufacturer.name?,
            contact: manufacturer.contact?,
        })
    }))
}

async fn load_sbom_settings<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<ProjectSbomSettings, DbErr> {
    let patterns = EProjectFilePattern::find()
        .filter(CProjectFilePattern::Project.eq(project))
        .order_by_asc(CProjectFilePattern::FilePattern)
        .all(db)
        .await?;
    let licenses = ECustomLicense::find()
        .filter(CCustomLicense::Project.eq(project))
        .order_by_asc(CCustomLicense::LicenseRef)
        .all(db)
        .await?;
    Ok(ProjectSbomSettings {
        file_patterns: patterns
            .into_iter()
            .map(|pattern| ProjectFilePattern {
                file_pattern: pattern.file_pattern,
                executable: pattern.executable,
                archive: pattern.archive,
            })
            .collect(),
        custom_licenses: licenses
            .into_iter()
            .map(|license| CustomLicense {
                license_ref: license.license_ref,
                name: license.name,
                text: license.text,
            })
            .collect(),
    })
}

fn release_answer_package_names(answers: &[PackageFieldOverride]) -> Vec<(&str, String)> {
    answers
        .iter()
        .filter(|answer| answer.field == AnswerField::Contents)
        .filter_map(|answer| match AnswerContent::from_json(&answer.value)? {
            AnswerContent::Package(name) => Some((answer.answer_key.as_str(), name)),
            _ => None,
        })
        .collect()
}

fn find_package_keys(rows: &StorePathRows) -> HashSet<String> {
    let shipped = rows
        .paths
        .values()
        .filter(|path| path.role == StorePathRole::Shipped);
    let names = shipped.flat_map(|path| {
        let derivation = rows.derivations.get(&path.derivation);
        let pname = derivation.and_then(|derivation| derivation.pname.as_deref());
        [Some(strip_package_version(&path.package)), pname]
    });
    names.flatten().map(|name| format!("nix:{name}")).collect()
}

async fn load_store_paths<C: ConnectionTrait>(
    db: &C,
    inputs: &SbomInputs,
) -> Result<StorePathRows, DbErr> {
    let mut rows = StorePathRows::default();
    let mut started: HashSet<DerivationId> = inputs.start_derivations.iter().copied().collect();
    add_closure_store_paths(
        db,
        inputs.evaluation.id,
        &inputs.start_derivations,
        &mut rows,
    )
    .await?;

    let mut answers = release_answer_package_names(&inputs.answers);
    for _ in 0..MAX_PACKAGE_ANSWER_ROUNDS {
        if answers.is_empty() {
            break;
        }
        let keys = find_package_keys(&rows);
        let (used, others): (Vec<_>, Vec<_>) = answers
            .into_iter()
            .partition(|(key, _)| keys.contains(*key));
        answers = others;
        let names: BTreeSet<String> = used
            .into_iter()
            .map(|(_, name)| name)
            .filter(|name| !rows.named_packages.contains_key(name))
            .collect();
        if names.is_empty() {
            break;
        }
        let entry_points = EEntryPoint::find()
            .filter(CEntryPoint::Evaluation.eq(inputs.evaluation.id))
            .filter(CEntryPoint::Eval.is_in(names))
            .order_by_asc(CEntryPoint::Id)
            .all(db)
            .await?;
        let mut added = Vec::new();
        for entry_point in entry_points {
            if started.insert(entry_point.derivation) {
                added.push(entry_point.derivation);
            }
            let named = rows.named_packages.entry(entry_point.eval).or_default();
            named.push(entry_point.derivation);
        }
        add_closure_store_paths(db, inputs.evaluation.id, &added, &mut rows).await?;
    }
    Ok(rows)
}

async fn add_closure_store_paths<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    start_derivations: &[DerivationId],
    rows: &mut StorePathRows,
) -> Result<(), DbErr> {
    if start_derivations.is_empty() {
        return Ok(());
    }
    let paths = derivation_store_paths(db, evaluation, start_derivations).await?;
    let missing: BTreeSet<DerivationId> = paths
        .iter()
        .map(|path| path.derivation)
        .chain(start_derivations.iter().copied())
        .filter(|derivation| !rows.derivations.contains_key(derivation))
        .collect();
    let missing: Vec<DerivationId> = missing.into_iter().collect();
    rows.derivations
        .extend(load_derivations_with_outputs(db, &missing).await?);
    for path in paths {
        insert_path_with_lowest_role(&mut rows.paths, path);
    }
    Ok(())
}

fn insert_path_with_lowest_role(paths: &mut BTreeMap<String, SbomStorePath>, path: SbomStorePath) {
    let known = paths.get(&path.hash);
    if known.is_none_or(|known| path.role < known.role) {
        paths.insert(path.hash.clone(), path);
    }
}

async fn load_store_path_rows<C>(
    db: &C,
    inputs: &SbomInputs,
    settings: &ProjectSbomSettings,
) -> Result<StorePathRows, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let mut rows = load_store_paths(db, inputs).await?;
    if inputs.include_build_dependencies
        && let Some(root) = inputs.start_derivations.first()
    {
        rows.build_graph = load_derivation_dependencies(db, *root).await?;
        let build_tools: Vec<String> = rows
            .build_graph
            .derivations
            .values()
            .flat_map(|derivation| derivation.outputs.values())
            .map(|output| output.hash.clone())
            .filter(|hash| !rows.paths.contains_key(hash))
            .collect();
        rows.not_shipped_first_stored_dates =
            highest_ranked_trusted_content_variant_by_store_path_hash_for_project(
                db,
                inputs.project,
                &build_tools,
            )
            .await?
            .into_iter()
            .map(|(hash, copy)| (hash, copy.created_at.and_utc()))
            .collect();
    }

    let copies_of = |roles: &[StorePathRole]| -> Vec<CachedPathId> {
        let paths = rows
            .paths
            .values()
            .filter(|path| roles.contains(&path.role));
        paths.filter_map(|path| path.cached_path).collect()
    };
    let shipped = copies_of(&[StorePathRole::Shipped]);
    let libraries = copies_of(&[StorePathRole::LinkedLibrary, StorePathRole::Source]);
    let compared = copies_of(&[
        StorePathRole::Shipped,
        StorePathRole::Source,
        StorePathRole::FlakeSource,
    ]);
    let all: Vec<CachedPathId> = rows
        .paths
        .values()
        .filter_map(|path| path.cached_path)
        .collect();

    let shipped_derivations: BTreeSet<DerivationId> = rows
        .paths
        .values()
        .filter(|path| path.role == StorePathRole::Shipped)
        .map(|path| path.derivation)
        .collect();
    let shipped_derivations: Vec<DerivationId> = shipped_derivations.into_iter().collect();
    rows.read_paths = load_package_read_paths(db, inputs.project, &shipped_derivations).await?;
    let libraries_named: BTreeSet<String> = rows
        .read_paths
        .values()
        .flatten()
        .filter(|named| {
            matches!(
                named.role,
                StorePathRole::LinkedLibrary | StorePathRole::StaticallyLinkedPackage
            )
        })
        .map(|named| named.hash.clone())
        .collect();
    let libraries_named: Vec<String> = libraries_named.into_iter().collect();
    rows.library_derivations =
        find_derivations_for_output_hashes(db, inputs.project, &libraries_named)
            .await?
            .into_iter()
            .map(|(hash, derivation)| (hash, derivation.derivation))
            .collect();

    let named: BTreeSet<DerivationId> = rows
        .library_derivations
        .values()
        .copied()
        .filter(|derivation| !rows.derivations.contains_key(derivation))
        .collect();
    let named: Vec<DerivationId> = named.into_iter().collect();
    rows.derivations
        .extend(load_derivations_with_outputs(db, &named).await?);
    let described: BTreeSet<DerivationId> = rows
        .derivations
        .keys()
        .chain(rows.build_graph.derivations.keys())
        .copied()
        .collect();
    let described: Vec<DerivationId> = described.into_iter().collect();
    rows.descriptions =
        load_package_descriptions_with_drv_read_flag(db, inputs.project, &described).await?;

    rows.copies = load_stored_path_copies(db, &all).await?;
    rows.files = load_project_files_with_checksum(db, &shipped, &settings.file_patterns).await?;
    rows.with_all_checksums = find_store_paths_with_all_sha512(db, &shipped).await?;
    rows.with_static_library = cached_paths_with_static_library(db, &libraries).await?;
    rows.sbom_files = list_sbom_files(db, &compared).await?;
    rows.pattern_reads = load_file_pattern_reads(db, &all).await?;
    rows.reader_patterns = load_lock_file_patterns(db, inputs.project).await?;
    rows.symlinks = load_symlink_store_paths(db, &compared).await?;
    fill_build_inputs(db, &mut rows).await?;
    let sources = rows.source_folder_copy_ids();
    rows.source_programs = load_binary_paths_in_sources(db, &sources).await?;
    let sources_and_shipped: Vec<CachedPathId> = [shipped, sources].concat();
    rows.windows_programs = load_windows_program_paths(db, &sources_and_shipped).await?;
    rows.read_results = load_store_path_read_results(db, &compared).await?;
    rows.short_file_hashes = load_source_file_hashes(db, &compared).await?;
    Ok(rows)
}
