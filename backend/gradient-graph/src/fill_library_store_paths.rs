/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::TimeDelta;
use gradient_db::DbContext;
use gradient_db::evaluations::package_read_paths::{
    DerivationOutputs, PackageNameVersion, PackageReadPathRow, find_derivations_for_output_hashes,
    find_image_package_lists, find_unread_shipped_derivations, record_derivation_read_errors,
    write_derivation_read_rows, write_package_name_version,
};
use gradient_db::evaluations::sbom_store_paths::{
    StorePathRole, project_for_evaluation, sbom_store_paths,
};
use gradient_derivation::{Derivation, parse_drv};
use gradient_types::*;
use harmonia_utils_hash::Sha256;
use harmonia_utils_hash::fmt::HashFormat as _;

use crate::read_derivation_from_trusted_nar::{
    DerivationFileStorageReadError, TrustedDerivationFiles,
};

const SOURCE_ATTRIBUTE_NAMES: [&str; 13] = [
    "src",
    "srcs",
    "cargoDeps",
    "cargoVendorDir",
    "npmDeps",
    "pnpmDeps",
    "yarnOfflineCache",
    "offlineCache",
    "goModules",
    "composerVendor",
    "composerRepository",
    "nugetDeps",
    "mavenRepo",
];
const BUILD_FOLDER_ATTRIBUTE_NAMES: [&str; 7] = [
    "sourceRoot",
    "cargoRoot",
    "buildAndTestSubdir",
    "modRoot",
    "npmRoot",
    "pnpmRoot",
    "subPackages",
];
const SOURCE: &str = "src";
const C_SOURCE_FILE_ENDINGS: [&str; 2] = [".c", ".h"];
const STANDARD_BUILD_ENV_FILE_NAMES: [&str; 3] =
    ["cross-file.conf", "default-builder.sh", "source-stdenv.sh"];
const BUILD_COMMAND_ATTRIBUTE_NAMES: [&str; 6] = [
    "buildCommand",
    "unpackPhase",
    "patchPhase",
    "configurePhase",
    "buildPhase",
    "installPhase",
];
const HASH_EXCLUDED_ATTRIBUTE_NAMES: [&str; 8] = [
    "allowSubstitutes",
    "doCheck",
    "doInstallCheck",
    "enableParallelBuilding",
    "enableParallelChecking",
    "enableParallelInstalling",
    "preferLocalBuild",
    "requiredSystemFeatures",
];
const PACKAGE_NAME_ATTRIBUTE_NAMES: [&str; 2] = ["name", "pname"];
const PACKAGE_NAME_SHELL_VARIABLE_USES: [&str; 4] = ["$name", "${name", "$pname", "${pname"];
const CFLAGS_ATTRIBUTE: &str = "CFLAGS";
const SOURCE_PROGRAM_FLAG_PREFIX: &str = "-DSOURCE_PROG=";
const BUILD_INPUTS: &str = "buildInputs";
const PROPAGATED_BUILD_INPUTS: &str = "propagatedBuildInputs";
const STDENV: &str = "stdenv";
const DEFAULT_NATIVE_BUILD_INPUTS: &str = "defaultNativeBuildInputs";
const COMPILER: &str = "cc";
const C_LIBRARY: &str = "libc_lib";
const NON_CODE_OUTPUT_NAMES: [&str; 5] = ["doc", "man", "info", "devdoc", "debug"];
const DERIVATION_READ_TIME_LIMIT: Duration = Duration::from_secs(30);
const DERIVATION_READ_RETRY_TIME_LIMIT: TimeDelta = TimeDelta::minutes(10);
const STORAGE_ERROR_GAP_TIME_LIMIT: TimeDelta = TimeDelta::minutes(2);

struct AttributeStorePath {
    position: usize,
    path: StorePath,
}

type StorePathsByAttribute = HashMap<&'static str, Vec<AttributeStorePath>>;

struct ParsedDrvFile {
    store_paths: StorePathsByAttribute,
    derivation_name_version: PackageNameVersion,
    download_urls: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DerivationReadProblem {
    Unreadable,
    StorageError,
}

#[derive(Default)]
struct PackageDerivationRead {
    rows: Vec<PackageReadPathRow>,
    names: BTreeMap<DerivationId, PackageNameVersion>,
    problem: Option<DerivationReadProblem>,
}

impl PackageDerivationRead {
    fn value_or_record_problem<T>(&mut self, read: Result<T, DerivationReadProblem>) -> Option<T> {
        read.map_err(|problem| self.problem = self.problem.max(Some(problem)))
            .ok()
    }
}

struct ParsedDrvFiles<'a> {
    ctx: &'a DbContext,
    project: ProjectId,
    mapper: StorePathMapper,
    files: HashMap<String, Result<Arc<ParsedDrvFile>, DerivationReadProblem>>,
    derivations: HashMap<String, Option<Arc<DerivationOutputs>>>,
    last_storage_error: Option<String>,
    parsed_derivation_count: usize,
    read_error_count: usize,
    started: Instant,
    time_limit: Duration,
}

pub async fn fill_library_store_paths(
    ctx: &DbContext,
    evaluation: EvaluationId,
) -> anyhow::Result<()> {
    fill_library_store_paths_with_time_limit(ctx, evaluation, DERIVATION_READ_TIME_LIMIT).await
}

async fn fill_library_store_paths_with_time_limit(
    ctx: &DbContext,
    evaluation: EvaluationId,
    time_limit: Duration,
) -> anyhow::Result<()> {
    let Some(project) = project_for_evaluation(&ctx.worker_db, evaluation).await? else {
        return Ok(());
    };
    let mut files = ParsedDrvFiles::new(ctx, project, time_limit).await?;
    let failed = files.read_unread_package_derivations(evaluation).await?;
    files.record_read_failures(evaluation, failed).await
}

impl<'a> ParsedDrvFiles<'a> {
    async fn new(
        ctx: &'a DbContext,
        project: ProjectId,
        time_limit: Duration,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            ctx,
            project,
            mapper: ctx.project_mapper(project).await?,
            files: HashMap::new(),
            derivations: HashMap::new(),
            last_storage_error: None,
            parsed_derivation_count: 0,
            read_error_count: 0,
            started: Instant::now(),
            time_limit,
        })
    }

    async fn read_unread_package_derivations(
        &mut self,
        evaluation: EvaluationId,
    ) -> anyhow::Result<HashMap<DerivationId, Vec<PackageReadPathRow>>> {
        let db = &self.ctx.worker_db;
        let mut failed = HashMap::new();
        loop {
            let paths = sbom_store_paths(db, evaluation).await?;
            let mut unread =
                find_unread_shipped_derivations(db, self.project, evaluation, &paths).await?;
            unread.retain(|(derivation, _)| !failed.contains_key(derivation));
            if unread.is_empty() {
                return Ok(failed);
            }
            let derivations: Vec<DerivationId> = unread.iter().map(|(id, _)| *id).collect();
            let mut image_lists = find_image_package_lists(db, &derivations).await?;
            let mut unread = unread.into_iter();
            while let Some((derivation, drv_path)) = unread.next() {
                let lists = image_lists.remove(&derivation).unwrap_or_default();
                let read = self.read_package(derivation, &drv_path, lists).await?;
                write_package_name_version(db, self.project, &read.names).await?;
                if read.problem == Some(DerivationReadProblem::StorageError) {
                    failed.insert(derivation, read.rows);
                } else {
                    let readable = read.problem.is_none();
                    write_derivation_read_rows(db, self.project, derivation, readable, &read.rows)
                        .await?;
                }
                if self.time_limit_elapsed() {
                    if self.storage_seems_down() {
                        failed.extend(unread.map(|(derivation, _)| {
                            let lists = image_lists.remove(&derivation).unwrap_or_default();
                            (derivation, lists)
                        }));
                    }
                    return Ok(failed);
                }
            }
        }
    }

    fn time_limit_elapsed(&self) -> bool {
        self.started.elapsed() > self.time_limit
    }

    fn storage_seems_down(&self) -> bool {
        self.read_error_count > 0 && self.read_error_count >= self.parsed_derivation_count
    }

    async fn record_read_failures(
        &self,
        evaluation: EvaluationId,
        failed: HashMap<DerivationId, Vec<PackageReadPathRow>>,
    ) -> anyhow::Result<()> {
        if failed.is_empty() {
            return Ok(());
        }
        let db = &self.ctx.worker_db;
        let derivations: Vec<DerivationId> = failed.keys().copied().collect();
        let retry_period_starts = record_derivation_read_errors(
            db,
            evaluation,
            &derivations,
            STORAGE_ERROR_GAP_TIME_LIMIT,
        )
        .await?;
        let now = gradient_types::now();
        let given_up: Vec<DerivationId> = retry_period_starts
            .into_iter()
            .filter(|(_, start)| now - *start >= DERIVATION_READ_RETRY_TIME_LIMIT)
            .map(|(derivation, _)| derivation)
            .collect();
        for derivation in &given_up {
            write_derivation_read_rows(db, self.project, *derivation, false, &failed[derivation])
                .await?;
        }
        let packages = failed.len();
        let error = self.last_storage_error.as_deref().unwrap_or_default();
        tracing::warn!(
            %evaluation,
            "A storage error prevented the server from reading the derivation files for {packages} packages. Another attempt in a few seconds. Last error: {error}"
        );
        if !given_up.is_empty() {
            let packages = given_up.len();
            let minutes = DERIVATION_READ_RETRY_TIME_LIMIT.num_minutes();
            tracing::warn!(
                %evaluation,
                "A storage error stopped the server from reading the derivation files of {packages} packages for {minutes} minutes. The software bill of materials is incomplete for these packages."
            );
        }
        Ok(())
    }

    async fn read_package(
        &mut self,
        derivation: DerivationId,
        drv_path: &str,
        image_lists: Vec<PackageReadPathRow>,
    ) -> anyhow::Result<PackageDerivationRead> {
        let mut read = PackageDerivationRead {
            rows: image_lists,
            ..Default::default()
        };
        let file = self.load_derivation_file(drv_path).await?;
        if let Some(file) = read.value_or_record_problem(file) {
            let attributes = &file.store_paths;
            let name_version = PackageNameVersion {
                derivation_source_urls: self
                    .load_source_download_urls(attributes, &mut read)
                    .await?,
                ..file.derivation_name_version.clone()
            };
            read.names.insert(derivation, name_version);
            read.rows.extend(source_and_vendored_rows(attributes));
            self.fill_linked_library_rows(drv_path, attributes, &mut read)
                .await?;
            self.fill_c_library_and_compiler_rows(drv_path, attributes, &mut read)
                .await?;
        }
        let mut by_hash: BTreeMap<String, PackageReadPathRow> = BTreeMap::new();
        for row in std::mem::take(&mut read.rows) {
            match by_hash.get(&row.hash) {
                Some(known) if known.role <= row.role => {}
                _ => {
                    by_hash.insert(row.hash.clone(), row);
                }
            }
        }
        read.rows = by_hash.into_values().collect();
        Ok(read)
    }

    async fn fill_linked_library_rows(
        &mut self,
        drv_path: &str,
        package: &StorePathsByAttribute,
        read: &mut PackageDerivationRead,
    ) -> anyhow::Result<()> {
        let mut followed: HashSet<DerivationId> = HashSet::new();
        let mut named = vec![(
            drv_path.to_owned(),
            [BUILD_INPUTS, PROPAGATED_BUILD_INPUTS]
                .into_iter()
                .flat_map(|attribute| hashes_of(package, attribute))
                .collect::<BTreeSet<String>>(),
        )];
        while let Some((naming_drv_path, hashes)) = named.pop() {
            for library in self.derivations_of(&naming_drv_path, &hashes, read).await? {
                if !followed.insert(library.derivation) {
                    continue;
                }
                read.rows.extend(
                    library
                        .outputs
                        .iter()
                        .filter(|(name, _)| !NON_CODE_OUTPUT_NAMES.contains(&name.as_str()))
                        .map(|(_, path)| row_of(path, StorePathRole::LinkedLibrary)),
                );
                let file = self.load_derivation_file(&library.drv_path).await?;
                if let Some(file) = read.value_or_record_problem(file) {
                    read.names
                        .insert(library.derivation, file.derivation_name_version.clone());
                    let propagated = hashes_of(&file.store_paths, PROPAGATED_BUILD_INPUTS);
                    if !propagated.is_empty() {
                        named.push((library.drv_path.clone(), propagated));
                    }
                }
            }
        }
        Ok(())
    }

    async fn fill_c_library_and_compiler_rows(
        &mut self,
        drv_path: &str,
        package: &StorePathsByAttribute,
        read: &mut PackageDerivationRead,
    ) -> anyhow::Result<()> {
        let stdenvs = hashes_of(package, STDENV);
        for stdenv in self.derivations_of(drv_path, &stdenvs, read).await? {
            let file = self.load_derivation_file(&stdenv.drv_path).await?;
            let Some(file) = read.value_or_record_problem(file) else {
                continue;
            };
            let tools = hashes_of(&file.store_paths, DEFAULT_NATIVE_BUILD_INPUTS);
            for tool in self.derivations_of(&stdenv.drv_path, &tools, read).await? {
                let file = self.load_derivation_file(&tool.drv_path).await?;
                let Some(file) = read.value_or_record_problem(file) else {
                    continue;
                };
                let paths = &file.store_paths;
                if let (Some(compiler), Some(c_library)) =
                    (paths.get(COMPILER), paths.get(C_LIBRARY))
                {
                    let linked = || compiler.iter().chain(c_library).map(|named| &named.path);
                    read.rows.extend(
                        linked().map(|path| row_of(path, StorePathRole::StaticallyLinkedPackage)),
                    );
                    let hashes = linked().map(|path| path.hash().to_owned()).collect();
                    self.lookup_derivation_names(&tool.drv_path, &hashes, read)
                        .await?;
                }
            }
        }
        Ok(())
    }

    async fn load_source_download_urls(
        &mut self,
        package: &StorePathsByAttribute,
        read: &mut PackageDerivationRead,
    ) -> anyhow::Result<Option<String>> {
        let hashes = Vec::from_iter(hashes_of(package, SOURCE));
        let [hash] = hashes.as_slice() else {
            return Ok(None);
        };
        let db = &self.ctx.worker_db;
        let mut found = find_derivations_for_output_hashes(db, self.project, &hashes).await?;
        let Some(source) = found.remove(hash) else {
            return Ok(None);
        };
        match self.load_derivation_file(&source.drv_path).await? {
            Ok(file) => Ok(Some(file.download_urls.join("\n"))),
            Err(DerivationReadProblem::Unreadable) => Ok(None),
            Err(storage_error) => {
                read.problem = Some(storage_error);
                Ok(None)
            }
        }
    }

    async fn lookup_derivation_names(
        &mut self,
        naming_drv_path: &str,
        hashes: &BTreeSet<String>,
        read: &mut PackageDerivationRead,
    ) -> anyhow::Result<()> {
        let mut names = PackageDerivationRead::default();
        for package in self
            .derivations_of(naming_drv_path, hashes, &mut names)
            .await?
        {
            let file = self.load_derivation_file(&package.drv_path).await?;
            if let Some(file) = names.value_or_record_problem(file) {
                read.names
                    .insert(package.derivation, file.derivation_name_version.clone());
            }
        }
        if names.problem == Some(DerivationReadProblem::StorageError) {
            read.problem = names.problem;
        }
        Ok(())
    }

    async fn derivations_of(
        &mut self,
        naming_drv_path: &str,
        hashes: &BTreeSet<String>,
        read: &mut PackageDerivationRead,
    ) -> anyhow::Result<Vec<Arc<DerivationOutputs>>> {
        let unknown: Vec<String> = hashes
            .iter()
            .filter(|hash| !self.derivations.contains_key(*hash))
            .cloned()
            .collect();
        let mut found =
            find_derivations_for_output_hashes(&self.ctx.worker_db, self.project, &unknown).await?;
        for hash in unknown {
            let derivation = found.remove(&hash).map(Arc::new);
            if derivation.is_none() {
                tracing::warn!(
                    "Derivation file {naming_drv_path} listed {hash}, but the server doesn't recognize a derivation with that output. The software bill of materials for this package is incomplete."
                );
            }
            self.derivations.insert(hash, derivation);
        }
        Ok(hashes
            .iter()
            .filter_map(|hash| {
                let derivation = self.derivations.get(hash).cloned().flatten();
                read.value_or_record_problem(derivation.ok_or(DerivationReadProblem::Unreadable))
            })
            .collect())
    }

    async fn load_derivation_file(
        &mut self,
        drv_path: &str,
    ) -> anyhow::Result<Result<Arc<ParsedDrvFile>, DerivationReadProblem>> {
        if let Some(known) = self.files.get(drv_path) {
            return Ok(known.clone());
        }
        if self.read_error_count > 0 && self.time_limit_elapsed() {
            return Ok(Err(DerivationReadProblem::StorageError));
        }
        let copies = TrustedDerivationFiles::lookup_trusted_copies(
            &self.ctx.worker_db,
            &self.ctx.storage.nar_storage,
            &self.mapper,
            self.project,
            &[drv_path.to_owned()],
        )
        .await?
        .read_once_with_short_timeout();
        let read = copies
            .read_verified_derivation(drv_path)
            .await
            .and_then(|record| {
                record
                    .map(|record| self.parse_drv_bytes(record.verified_derivation_file_bytes()))
                    .transpose()
            });
        let file = match read {
            Ok(Some(file)) => {
                self.parsed_derivation_count += 1;
                Ok(Arc::new(file))
            }
            Err(error) if error.is::<DerivationFileStorageReadError>() => {
                tracing::debug!("{error:#}");
                self.read_error_count += 1;
                self.last_storage_error = Some(format!("{error:#}"));
                Err(DerivationReadProblem::StorageError)
            }
            unreadable => {
                if let Err(error) = unreadable {
                    tracing::debug!("{error:#}");
                }
                tracing::warn!(
                    "The server has no readable copy of the derivation file {drv_path}. The software bill of materials is incomplete for each package that needs this file."
                );
                Err(DerivationReadProblem::Unreadable)
            }
        };
        self.files.insert(drv_path.to_owned(), file.clone());
        Ok(file)
    }

    fn parse_drv_bytes(&self, text: &[u8]) -> anyhow::Result<ParsedDrvFile> {
        let derivation = parse_drv(text)?;
        let attributes = derivation.parse_json_attributes();
        let plain_files: HashSet<&str> = derivation
            .input_sources
            .iter()
            .filter_map(|path| base_of(path))
            .collect();
        let sources = [SOURCE, "srcs"].map(|name| attributes.all_attribute_strings(name));
        let source_subfolders = sources.iter().flatten();
        let source_subfolders =
            source_subfolders.filter_map(|path| Some(store_path_subfolder(path)?.to_owned()));
        let derivation_name_version = PackageNameVersion {
            pname: attributes.attr_string("pname"),
            version: attributes.attr_string("version"),
            build_folders: Some(
                BUILD_FOLDER_ATTRIBUTE_NAMES
                    .into_iter()
                    .flat_map(|name| attributes.all_attribute_strings(name))
                    .chain(source_subfolders)
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            derivation_source_urls: None,
            build_command_hash: hash_build_commands_for_source_file(&derivation),
        };
        let download_urls = match attributes.build_meta().is_fixed_output {
            true => ["url", "urls"]
                .into_iter()
                .flat_map(|name| attributes.all_attribute_strings(name))
                .collect(),
            false => Vec::new(),
        };
        let store_paths = SOURCE_ATTRIBUTE_NAMES
            .into_iter()
            .chain([
                BUILD_INPUTS,
                PROPAGATED_BUILD_INPUTS,
                STDENV,
                DEFAULT_NATIVE_BUILD_INPUTS,
                COMPILER,
                C_LIBRARY,
            ])
            .filter_map(|name| {
                let paths: Vec<AttributeStorePath> = attributes
                    .all_attribute_strings(name)
                    .iter()
                    .enumerate()
                    .filter_map(|(position, text)| {
                        let base = base_of(text)?;
                        if plain_files.contains(base) && !SOURCE_ATTRIBUTE_NAMES.contains(&name) {
                            return None;
                        }
                        let stored = self.mapper.inbound_text_if_exact_store_path(base).ok()?;
                        let path = StorePath::parse_stored(&stored).ok()?;
                        Some(AttributeStorePath { position, path })
                    })
                    .collect();
                (!paths.is_empty()).then_some((name, paths))
            })
            .collect();
        Ok(ParsedDrvFile {
            store_paths,
            derivation_name_version,
            download_urls,
        })
    }
}

fn base_of(path: &str) -> Option<&str> {
    path.strip_prefix(STORE_DIR)?
        .strip_prefix('/')?
        .split('/')
        .next()
}

fn store_path_subfolder(path: &str) -> Option<&str> {
    let (_, folder) = path
        .strip_prefix(STORE_DIR)?
        .strip_prefix('/')?
        .split_once('/')?;
    Some(folder)
}

fn build_commands_only_name_c_files(derivation: &Derivation) -> bool {
    derivation.input_sources.iter().all(|file| {
        let name = file.split_once('-').map_or("", |(_, name)| name);
        let mut endings = C_SOURCE_FILE_ENDINGS.iter();
        STANDARD_BUILD_ENV_FILE_NAMES.contains(&name) || endings.any(|end| name.ends_with(end))
    })
}

fn hash_build_commands_for_source_file(derivation: &Derivation) -> Option<String> {
    let attributes = derivation.parse_json_attributes();
    let mut texts = attributes.all_attributes();
    let commands = BUILD_COMMAND_ATTRIBUTE_NAMES.map(|name| texts.get(name));
    let mut plain_files = derivation.input_sources.iter();
    plain_files.find(|file| {
        let mut commands = commands.iter().flatten();
        commands.any(|command| command.contains(file.as_str()))
    })?;
    let has_name_in_commands = (texts.values()).any(|text| {
        PACKAGE_NAME_SHELL_VARIABLE_USES
            .iter()
            .any(|name| text.contains(name))
    });
    if !has_name_in_commands && build_commands_only_name_c_files(derivation) {
        texts.retain(|name, _| !PACKAGE_NAME_ATTRIBUTE_NAMES.contains(name));
    }
    texts.retain(|name, _| !HASH_EXCLUDED_ATTRIBUTE_NAMES.contains(name));
    if let Some(flags) = texts.get_mut(CFLAGS_ATTRIBUTE) {
        let mut parts = attributes.all_attribute_strings(CFLAGS_ATTRIBUTE);
        parts.retain(|flag| !flag.starts_with(SOURCE_PROGRAM_FLAG_PREFIX));
        *flags = parts.join(" ");
    }
    let mut lines = vec![derivation.system.clone(), derivation.builder.clone()];
    lines.extend(derivation.args.iter().cloned());
    lines.extend(derivation.input_sources.iter().cloned());
    lines.extend(texts.iter().map(|(name, text)| format!("{name}={text}")));
    let mut hashed = lines.join("\0");
    for output in derivation
        .outputs
        .iter()
        .filter(|output| !output.path.is_empty())
    {
        hashed = hashed.replace(&output.path, &output.name);
    }
    Some(Sha256::digest(hashed).as_base16().as_bare().to_string())
}

fn hashes_of(attributes: &StorePathsByAttribute, name: &str) -> BTreeSet<String> {
    attributes
        .get(name)
        .into_iter()
        .flatten()
        .map(|named| named.path.hash().to_owned())
        .collect()
}

fn row_of(path: &StorePath, role: StorePathRole) -> PackageReadPathRow {
    PackageReadPathRow {
        hash: path.hash().to_owned(),
        package: path.name().to_owned(),
        role,
        source_attribute: None,
    }
}

fn source_and_vendored_rows(attributes: &StorePathsByAttribute) -> Vec<PackageReadPathRow> {
    SOURCE_ATTRIBUTE_NAMES
        .into_iter()
        .filter_map(|name| attributes.get_key_value(name))
        .flat_map(|(name, paths)| {
            let indexed = *name == "srcs" || paths.len() > 1;
            paths.iter().map(move |named| PackageReadPathRow {
                source_attribute: Some(if indexed {
                    format!("{name}.{}", named.position)
                } else {
                    (*name).to_owned()
                }),
                ..row_of(&named.path, StorePathRole::Source)
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
