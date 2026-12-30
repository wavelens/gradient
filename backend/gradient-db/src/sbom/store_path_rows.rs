/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use chrono::{DateTime, Utc};
use gradient_sbom::{
    PackageFile, SourceEcosystemSets, is_archive_file, is_license_or_manifest, is_web_file,
    source_matches_repository,
};
use gradient_types::*;
use gradient_util::store_path::nix_store_path;
use gradient_wildcard::matches_pattern_with_only_star_wildcard;
use gradient_wire::constants::BUILT_IN_PATTERNS_MARKER;
use gradient_wire::types::StorePathReadResult;

use super::lockfile_and_vendor_texts::{FLAKE_LOCK, is_lockfile_or_package_list, last_path_part};
use super::stored_fact_queries::{
    DerivationInput, DerivationInputs, DerivationPackageDescriptionRow, DerivationRow,
    FullyReadFilePatternsAndSizeLimitReached, StorePathFile, StoredPathRow,
};
use crate::evaluations::package_read_paths::PackageReadPathRow;
use crate::evaluations::sbom_store_paths::{SbomStorePath, StorePathRole, strip_package_version};
use crate::graph::sbom::ReachableDerivationGraph;

const DEFAULT_OUTPUT: &str = "out";
const BUILD_ENVIRONMENT_PREFIX: &str = "stdenv";
pub(super) const SOURCE_REPOSITORY: &str = "repository";

#[derive(Default)]
pub(super) struct StorePathRows {
    pub(super) paths: BTreeMap<String, SbomStorePath>,
    pub(super) named_packages: BTreeMap<String, Vec<DerivationId>>,
    pub(super) derivations: HashMap<DerivationId, DerivationRow>,
    pub(super) library_derivations: HashMap<String, DerivationId>,
    pub(super) descriptions: HashMap<DerivationId, DerivationPackageDescriptionRow>,
    pub(super) read_paths: HashMap<DerivationId, Vec<PackageReadPathRow>>,
    pub(super) copies: HashMap<CachedPathId, StoredPathRow>,
    pub(super) files: HashMap<CachedPathId, Vec<PackageFile>>,
    pub(super) with_all_checksums: HashSet<CachedPathId>,
    pub(super) with_static_library: HashSet<CachedPathId>,
    pub(super) source_programs: HashMap<CachedPathId, Vec<String>>,
    pub(super) windows_programs: HashMap<CachedPathId, Vec<String>>,
    pub(super) sbom_files: HashMap<CachedPathId, Vec<StorePathFile>>,
    pub(super) pattern_reads: HashMap<CachedPathId, FullyReadFilePatternsAndSizeLimitReached>,
    pub(super) symlinks: HashMap<CachedPathId, Vec<String>>,
    pub(super) short_file_hashes: HashMap<CachedPathId, Vec<u8>>,
    pub(super) read_results: HashMap<CachedPathId, StorePathReadResult>,
    pub(super) not_shipped_first_stored_dates: HashMap<String, DateTime<Utc>>,
    pub(super) build_graph: ReachableDerivationGraph,
    pub(super) inputs_by_derivation: HashMap<DerivationId, DerivationInputs>,
    pub(super) reader_patterns: Vec<(String, Option<String>)>,
}

impl StorePathRows {
    pub(super) fn is_package_list(&self, path: &str, pnames: &[&str]) -> bool {
        let name = last_path_part(path).to_lowercase();
        is_lockfile_or_package_list(path)
            || !is_license_or_manifest(path)
                && self.reader_patterns.iter().any(|(pattern, pname)| {
                    pname.as_deref().is_none_or(|pname| pnames.contains(&pname))
                        && matches_pattern_with_only_star_wildcard(pattern, &name)
                })
    }

    pub(super) fn copy_id(&self, hash: &str) -> Option<CachedPathId> {
        self.paths.get(hash)?.cached_path
    }

    pub(super) fn by_copy<'r, T>(
        &self,
        rows: &'r HashMap<CachedPathId, T>,
        hash: &str,
    ) -> Option<&'r T> {
        rows.get(&self.copy_id(hash)?)
    }

    pub(super) fn sbom_files(&self, hash: &str) -> &[StorePathFile] {
        self.by_copy(&self.sbom_files, hash)
            .map_or(&[], Vec::as_slice)
    }

    pub(super) fn package(&self, hash: &str) -> &str {
        self.paths.get(hash).map_or("", |path| &path.package)
    }

    pub(super) fn store_path(&self, hash: &str) -> String {
        nix_store_path(&format!("{hash}-{}", self.package(hash)))
    }

    pub(super) fn is_shipped(&self, hash: &str) -> bool {
        self.paths
            .get(hash)
            .is_some_and(|path| path.role == StorePathRole::Shipped)
    }

    fn is_built_package(&self, hash: &str) -> bool {
        self.is_shipped(hash)
            && self
                .paths
                .get(hash)
                .and_then(|path| self.derivations.get(&path.derivation))
                .is_some_and(|producer| {
                    let mut outputs = producer.outputs.iter();
                    !producer.is_fixed_output && outputs.any(|(_, output)| output == hash)
                })
    }

    pub(super) fn is_nixpkgs_source_path(&self, store_path: &str) -> bool {
        let mut descriptions = self.descriptions.values();
        descriptions
            .any(|description| description.nixpkgs_source_store_path.as_deref() == Some(store_path))
    }

    pub(super) fn was_read(&self, hash: &str) -> bool {
        self.by_copy(&self.pattern_reads, hash)
            .is_some_and(|read| read.patterns.contains(BUILT_IN_PATTERNS_MARKER))
    }

    pub(super) fn stopped_at_size_limit(&self, hash: &str) -> bool {
        self.by_copy(&self.pattern_reads, hash)
            .is_some_and(|read| read.stopped_at_size_limit)
    }

    pub(super) fn is_readable(&self, derivation: DerivationId) -> bool {
        self.descriptions
            .get(&derivation)
            .is_some_and(|description| description.readable == Some(true))
    }

    pub(super) fn is_unreadable(&self, derivation: DerivationId) -> bool {
        self.descriptions
            .get(&derivation)
            .is_some_and(|description| description.readable == Some(false))
    }

    pub(super) fn flake_source(&self) -> Option<&SbomStorePath> {
        self.paths
            .values()
            .find(|path| path.role == StorePathRole::FlakeSource)
    }

    pub(super) fn flake_lock(&self) -> Option<&StorePathFile> {
        self.sbom_files(&self.flake_source()?.hash)
            .iter()
            .find(|file| file.file_path == FLAKE_LOCK)
    }

    pub(super) fn was_repository_read(&self) -> bool {
        self.flake_source().is_none_or(|source| {
            self.was_read(&source.hash) && !self.stopped_at_size_limit(&source.hash)
        }) && self.flake_lock().is_none_or(|lock| lock.sha256.is_some())
    }

    pub(super) fn named_by_role(
        &self,
        derivation: Option<DerivationId>,
        role: StorePathRole,
    ) -> impl Iterator<Item = &PackageReadPathRow> {
        derivation
            .and_then(|derivation| self.read_paths.get(&derivation))
            .into_iter()
            .flatten()
            .filter(move |named| named.role == role)
    }

    pub(super) fn source_folder_copy_ids(&self) -> Vec<CachedPathId> {
        let sources: BTreeSet<String> = self
            .read_paths
            .keys()
            .flat_map(|derivation| map_source_attributes_to_store_hashes(self, Some(*derivation)))
            .map(|(_, hash)| hash)
            .collect();
        let copies = sources.iter().filter_map(|hash| self.copy_id(hash));
        copies.collect()
    }

    pub(super) fn shipped_derivation_ids_with_dependency_lock_files(&self) -> Vec<DerivationId> {
        let has_lock_file = |derivation: &DerivationId| {
            let row = self.derivations.get(derivation);
            let pname = row.and_then(|row| row.pname.as_deref()).unwrap_or_default();
            let sources = map_source_attributes_to_store_hashes(self, Some(*derivation));
            let mut files = sources.values().flat_map(|hash| self.sbom_files(hash));
            files.any(|file| self.is_package_list(&file.file_path, &[pname]))
        };
        let shipped = self.read_paths.keys().copied();
        shipped.filter(has_lock_file).collect()
    }

    pub(super) fn unused_inputs_of_inputs(
        &self,
        derivation: DerivationId,
    ) -> Vec<&DerivationInput> {
        let Some(own) = self.inputs_by_derivation.get(&derivation) else {
            return Vec::new();
        };
        let sources = map_source_attributes_to_store_hashes(self, Some(derivation));
        let sources: BTreeSet<&str> = sources.values().map(String::as_str).collect();
        let used: HashSet<DerivationId> = own.derivations.iter().map(|input| input.id).collect();
        let direct = own.derivations.iter();
        direct
            .filter(|input| !input.is_fixed_output)
            .filter_map(|input| self.inputs_by_derivation.get(&input.id))
            .filter(|inputs| inputs.built_from_any_source(&sources))
            .flat_map(|inputs| &inputs.derivations)
            .filter(|input| {
                !used.contains(&input.id) && !input.name.starts_with(BUILD_ENVIRONMENT_PREFIX)
            })
            .collect()
    }

    pub(super) fn package_build_input_names(
        &self,
        derivation: DerivationId,
    ) -> Option<PackageBuildInputNames> {
        let own = self.inputs_by_derivation.get(&derivation)?;
        let sources = map_source_attributes_to_store_hashes(self, Some(derivation));
        let sources: BTreeSet<&str> = sources.values().map(String::as_str).collect();
        let used: HashSet<DerivationId> = own.derivations.iter().map(|input| input.id).collect();
        let other_files = |inputs: &DerivationInputs| {
            let mut files = inputs.local_files.clone();
            files.retain(|hash, _| {
                !sources.contains(hash.as_str()) && !own.local_files.contains_key(hash)
            });
            files.into_values()
        };
        let own_files = own.local_files.iter();
        let own_files = own_files.filter(|(hash, _)| !sources.contains(hash.as_str()));
        let mut names = PackageBuildInputNames {
            recipe_folder_entries: own_files.map(|(_, name)| name.clone()).collect(),
            downloads_and_results: BTreeSet::new(),
        };
        for input in &own.derivations {
            if input.is_fixed_output {
                let mut hashes = input.hashes.iter();
                if !hashes.any(|hash| sources.contains(hash.as_str())) {
                    names.downloads_and_results.insert(input.name.clone());
                }
                continue;
            }
            let inputs = self.inputs_by_derivation.get(&input.id)?;
            names.recipe_folder_entries.extend(other_files(inputs));
            let further = inputs.derivations.iter().chain([input]);
            let package_files = further.filter(|input| {
                is_web_file(&input.name)
                    || is_lockfile_or_package_list(&input.name)
                    || !input.is_fixed_output && is_archive_file(&input.name)
            });
            let package_files = package_files.map(|input| input.name.clone());
            names.downloads_and_results.extend(package_files);
        }
        for input in self.unused_inputs_of_inputs(derivation) {
            if !input.is_fixed_output {
                let inputs = self.inputs_by_derivation.get(&input.id)?;
                let mut further = inputs.derivations.iter();
                if further.all(|input| {
                    used.contains(&input.id) || input.name.starts_with(BUILD_ENVIRONMENT_PREFIX)
                }) && other_files(inputs).next().is_none()
                {
                    continue;
                }
            }
            names.downloads_and_results.insert(input.name.clone());
        }
        Some(names)
    }

    pub(super) fn build_ids_with_unloaded_inputs(
        &self,
        inputs: &[&DerivationInput],
    ) -> Vec<DerivationId> {
        let built = inputs.iter().filter(|input| !input.is_fixed_output);
        let ids: BTreeSet<DerivationId> = built.map(|input| input.id).collect();
        ids.into_iter()
            .filter(|id| !self.inputs_by_derivation.contains_key(id))
            .collect()
    }

    fn complete_source_store_path_hashes(
        &self,
        derivation: Option<DerivationId>,
    ) -> Option<BTreeMap<String, String>> {
        let attributes = map_source_attributes_to_store_hashes(self, derivation);
        let sources: BTreeSet<&str> = attributes.values().map(String::as_str).collect();
        let mut named = self.named_by_role(derivation, StorePathRole::Source);
        if sources.is_empty() || named.any(|named| !sources.contains(named.hash.as_str())) {
            return None;
        }
        let is_complete = |hash: &&str| {
            let mut links = self.by_copy(&self.symlinks, hash).into_iter().flatten();
            self.was_read(hash)
                && !self.stopped_at_size_limit(hash)
                && links.all(|target| sources.contains(target.as_str()))
        };
        sources.iter().all(is_complete).then_some(attributes)
    }

    pub(super) fn main_and_additional_ecosystems_by_source(
        &self,
        derivation: Option<DerivationId>,
    ) -> Option<BTreeMap<String, SourceEcosystemSets>> {
        let sources = self.complete_source_store_path_hashes(derivation)?;
        let ecosystems = sources.into_iter().map(|(attribute, hash)| {
            let read = self.by_copy(&self.read_results, &hash)?;
            let names = |names: &Option<Vec<String>>| names.clone().map(BTreeSet::from_iter);
            let sets = SourceEcosystemSets {
                main_source_ecosystems: names(&read.ecosystems)?,
                other_source_ecosystems: names(&read.extra_source_ecosystems)?,
            };
            Some((attribute, sets))
        });
        ecosystems.collect()
    }

    pub(super) fn source_store_paths_complete(&self, derivation: Option<DerivationId>) -> bool {
        let is_opened = |hash: &String| {
            self.by_copy(&self.read_results, hash).is_some_and(|read| {
                read.ecosystems.is_some()
                    && read.extra_source_ecosystems.is_some()
                    && !read.has_unopened_package_files
            })
        };
        self.complete_source_store_path_hashes(derivation)
            .is_some_and(|sources| sources.values().all(is_opened))
    }

    pub(super) fn linked_libraries(&self, derivation: Option<DerivationId>) -> BTreeSet<&str> {
        self.named_by_role(derivation, StorePathRole::LinkedLibrary)
            .map(|named| named.hash.as_str())
            .filter(|hash| self.paths.contains_key(*hash) && !self.is_shipped(hash))
            .filter(|hash| self.has_static_library(hash) || !self.was_read(hash))
            .collect()
    }

    pub(super) fn has_static_library(&self, hash: &str) -> bool {
        self.copy_id(hash)
            .is_some_and(|copy| self.with_static_library.contains(&copy))
    }
}

pub(super) struct PackageBuildInputNames {
    pub(super) recipe_folder_entries: BTreeSet<String>,
    pub(super) downloads_and_results: BTreeSet<String>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct ShippedDerivationOutputs {
    pub(super) derivation: Option<DerivationId>,
    pub(super) program_path: String,
    pub(super) pname: String,
    pub(super) outputs: Vec<(String, String)>,
    pub(super) source_attributes: BTreeMap<String, String>,
    pub(super) source_in_repository: bool,
    pub(super) has_source: bool,
}

pub(super) fn group_outputs_by_derivation(rows: &StorePathRows) -> Vec<ShippedDerivationOutputs> {
    let mut groups: BTreeMap<String, ShippedDerivationOutputs> = BTreeMap::new();
    let shipped = rows
        .paths
        .values()
        .filter(|path| path.role == StorePathRole::Shipped);
    for path in shipped {
        let producer = rows.derivations.get(&path.derivation).filter(|producer| {
            let mut outputs = producer.outputs.iter();
            outputs.any(|(_, hash)| *hash == path.hash)
        });
        let store_path = rows.store_path(&path.hash);
        let (program_path, output) = match producer {
            Some(producer) => (
                producer.drv_path.clone(),
                output_name(&producer.name, &path.package),
            ),
            None => (store_path, DEFAULT_OUTPUT),
        };
        groups
            .entry(program_path.clone())
            .or_insert_with(|| ShippedDerivationOutputs {
                derivation: producer.map(|_| path.derivation),
                program_path,
                pname: producer
                    .and_then(|producer| producer.pname.clone())
                    .unwrap_or_default(),
                ..Default::default()
            })
            .outputs
            .push((output.to_owned(), path.hash.clone()));
    }
    let repository = rows.flake_source().map(|source| source.hash.as_str());
    let unread_repository = repository.filter(|_| !rows.was_repository_read());
    let mut groups: Vec<_> = groups.into_values().collect();
    for group in &mut groups {
        group.outputs.sort();
        group.source_attributes = map_source_attributes_to_store_hashes(rows, group.derivation);
        group.has_source = derivation_has_source(rows, group.derivation);
        let hashes: Vec<&str> = match group.derivation {
            Some(_) => group
                .source_attributes
                .values()
                .map(String::as_str)
                .collect(),
            None => group
                .outputs
                .iter()
                .map(|(_, hash)| hash.as_str())
                .collect(),
        };
        let project_source_hashes = project_source_hashes(rows, &hashes, repository);
        group.source_in_repository =
            all_sources_in_repository(rows, &project_source_hashes, repository);
        if !project_source_hashes.is_empty()
            && let Some(repository) = unread_repository
        {
            group
                .source_attributes
                .insert(SOURCE_REPOSITORY.to_owned(), repository.to_owned());
        }
    }
    groups
}

fn project_source_hashes<'h>(
    rows: &StorePathRows,
    hashes: &[&'h str],
    repository: Option<&str>,
) -> BTreeSet<&'h str> {
    hashes
        .iter()
        .copied()
        .filter(|hash| {
            Some(*hash) == repository || rows.by_copy(&rows.short_file_hashes, hash).is_some()
        })
        .collect()
}

fn all_sources_in_repository(
    rows: &StorePathRows,
    project_source_hashes: &BTreeSet<&str>,
    repository: Option<&str>,
) -> bool {
    let repository_hashes =
        repository.and_then(|repository| rows.by_copy(&rows.short_file_hashes, repository));
    !project_source_hashes.is_empty()
        && project_source_hashes.iter().all(|hash| {
            Some(*hash) == repository
                || rows
                    .by_copy(&rows.short_file_hashes, hash)
                    .zip(repository_hashes)
                    .is_some_and(|(source, repository)| {
                        source_matches_repository(source, repository)
                    })
        })
}

pub(super) fn output_name<'p>(derivation_name: &str, package: &'p str) -> &'p str {
    package
        .strip_prefix(derivation_name)
        .and_then(|rest| rest.strip_prefix('-'))
        .filter(|output| !output.is_empty())
        .unwrap_or(DEFAULT_OUTPUT)
}

fn derivation_has_source(rows: &StorePathRows, derivation: Option<DerivationId>) -> bool {
    let row = derivation.and_then(|derivation| rows.derivations.get(&derivation));
    let mut sources = rows.named_by_role(derivation, StorePathRole::Source);
    row.is_some_and(|row| row.is_fixed_output) || sources.next().is_some()
}

fn map_source_attributes_to_store_hashes(
    rows: &StorePathRows,
    derivation: Option<DerivationId>,
) -> BTreeMap<String, String> {
    let mut attributes: BTreeMap<String, String> = rows
        .named_by_role(derivation, StorePathRole::Source)
        .filter(|named| rows.paths.contains_key(&named.hash) && !rows.is_built_package(&named.hash))
        .filter_map(|named| Some((named.source_attribute.clone()?, named.hash.clone())))
        .collect();
    let mut known: HashSet<String> = attributes.values().cloned().collect();
    let mut folders: VecDeque<(String, String)> = attributes
        .iter()
        .map(|(attribute, hash)| (attribute.clone(), hash.clone()))
        .collect();
    while let Some((attribute, folder)) = folders.pop_front() {
        for target in rows.by_copy(&rows.symlinks, &folder).into_iter().flatten() {
            if !rows.paths.contains_key(target) || !known.insert(target.clone()) {
                continue;
            }
            let package = rows.package(target);
            let mut name = format!("{attribute}/{}", strip_package_version(package));
            if attributes.contains_key(&name) {
                name = format!("{attribute}/{package}");
            }
            attributes.insert(name.clone(), target.clone());
            folders.push_back((name, target.clone()));
        }
    }
    attributes
}

pub(super) fn first_stored(rows: &StorePathRows, hash: &str) -> Option<DateTime<Utc>> {
    let copy = rows.by_copy(&rows.copies, hash);
    copy.map(|copy| copy.created_at.and_utc())
        .or_else(|| rows.not_shipped_first_stored_dates.get(hash).copied())
}

pub(super) fn references(rows: &StorePathRows, hash: &str) -> Vec<String> {
    let copy = rows.by_copy(&rows.copies, hash);
    copy.and_then(|copy| copy.references.as_deref())
        .unwrap_or_default()
        .split_whitespace()
        .map(nix_store_path)
        .collect()
}
