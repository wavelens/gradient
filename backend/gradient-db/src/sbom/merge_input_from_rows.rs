/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use gradient_entity::entry_point::Licenses;
use gradient_sbom::{
    CompanyProduct, CustomLicense, DerivationFacts, LicenseExpression, LicenseFile, ManifestFile,
    Manufacturer, MergeSbomInput, NixMetaLicense, PackageFieldOverride, ProductRelease,
    ProjectFilePattern, resolve_mirror_address,
};
use gradient_types::*;
use gradient_util::store_path::{nix_store_path, strip_store_prefix};

use super::lockfile_and_vendor_texts::{ReadLockFile, last_path_part};
use super::select_package_files::{PackageFiles, is_package_source_path};
use super::store_path_rows::{
    SOURCE_REPOSITORY, ShippedDerivationOutputs, StorePathRows, first_stored, references,
};
use super::stored_fact_queries::{DerivationInputs, StorePathFile};
use crate::evaluations::package_read_paths::derivation_file_path;
use crate::evaluations::sbom_store_paths::{StorePathRole, strip_package_version};
use crate::graph::sbom::{ClosureDerivation, ReachableDerivationGraph};

pub(super) struct SbomInputs {
    pub(super) evaluation: MEvaluation,
    pub(super) project: ProjectId,
    pub(super) start_derivations: Vec<DerivationId>,
    pub(super) licenses_by_derivation: HashMap<DerivationId, Licenses>,
    pub(super) packages_without_entry_point: Vec<String>,
    pub(super) product: Option<CompanyProduct>,
    pub(super) release: ProductRelease,
    pub(super) manufacturer: Option<Manufacturer>,
    pub(super) answers: Vec<PackageFieldOverride>,
    pub(super) include_build_dependencies: bool,
    pub(super) packages_evaluation_active: bool,
}

#[derive(Default)]
pub(super) struct ProjectSbomSettings {
    pub(super) file_patterns: Vec<ProjectFilePattern>,
    pub(super) custom_licenses: Vec<CustomLicense>,
}

pub(super) fn nix_license(
    rows: &StorePathRows,
    derivation: Option<DerivationId>,
    entry_point_licenses: &HashMap<DerivationId, Licenses>,
) -> NixMetaLicense {
    let Some(derivation) = derivation else {
        return NixMetaLicense::Missing;
    };
    let description = rows.descriptions.get(&derivation);
    let from_meta = description
        .and_then(|description| description.license.as_ref())
        .map_or(NixMetaLicense::Missing, LicenseExpression::from_nix_meta);
    let copied_from = description.and_then(|description| description.copied_from_pname.clone());
    let from_meta = match (from_meta, copied_from) {
        (
            NixMetaLicense::Expression(license) | NixMetaLicense::LicenseList(license),
            Some(pname),
        ) => NixMetaLicense::SuggestedFromPackage {
            license: license.to_string(),
            pname,
        },
        (NixMetaLicense::NameOnly(license), Some(pname)) => {
            NixMetaLicense::SuggestedFromPackage { license, pname }
        }
        (from_meta, _) => from_meta,
    };
    let is_own = matches!(
        from_meta,
        NixMetaLicense::Expression(_)
            | NixMetaLicense::LicenseList(_)
            | NixMetaLicense::NameOnly(_)
    );
    let of_entry_point = entry_point_licenses
        .get(&derivation)
        .filter(|_| !is_own)
        .map_or(NixMetaLicense::Missing, convert_entry_point_licenses);
    match of_entry_point {
        NixMetaLicense::Missing => from_meta,
        of_entry_point => of_entry_point,
    }
}

fn convert_entry_point_licenses(licenses: &Licenses) -> NixMetaLicense {
    use gradient_entity::entry_point::License;
    let licenses = licenses.0.iter().map(|license| match license {
        License::Spdx { id } => serde_json::json!({ "spdxId": id }),
        License::Name { name } => serde_json::json!({ "fullName": name }),
    });
    LicenseExpression::from_nix_meta(&licenses.collect())
}

fn split_derivation_name(name: &str, pname: Option<&str>) -> Option<String> {
    let by_pname = pname.and_then(|pname| name.strip_prefix(pname)?.strip_prefix('-'));
    let version = by_pname.or_else(|| {
        let without_version = strip_package_version(name);
        name[without_version.len()..].strip_prefix('-')
    })?;
    (!version.is_empty()).then(|| version.to_owned())
}

fn build_derivation_facts(
    rows: &StorePathRows,
    inputs: &SbomInputs,
    derivation: Option<DerivationId>,
    store_path: String,
) -> DerivationFacts {
    let row = derivation.and_then(|derivation| rows.derivations.get(&derivation));
    let description = derivation.and_then(|derivation| rows.descriptions.get(&derivation));
    let (hash, _) = strip_store_prefix(&store_path)
        .split_once('-')
        .unwrap_or_default();
    let evaluated_urls = description
        .and_then(|description| description.source_urls.clone())
        .unwrap_or_default();
    let derivation_source_urls: Vec<String> = description
        .and_then(|description| description.derivation_source_urls.as_deref())
        .into_iter()
        .flat_map(str::lines)
        .map(str::to_owned)
        .collect();
    DerivationFacts {
        has_links_to_other_packages: false,
        only_linked_package: None,
        build_folders: description.and_then(|description| description.build_folders.clone()),
        build_command_hash: description
            .and_then(|description| description.build_command_hash.clone()),
        first_stored: first_stored(rows, hash).unwrap_or(inputs.evaluation.created_at.and_utc()),
        references: references(rows, hash),
        drv_path: row.map(|row| row.drv_path.clone()),
        store_path,
        pname: row.and_then(|row| row.pname.clone()).unwrap_or_default(),
        has_own_pname: description.is_some_and(|description| description.has_own_pname),
        version: description
            .and_then(|description| description.version.clone())
            .or_else(|| split_derivation_name(&row?.name, row?.pname.as_deref())),
        shipped: false,
        has_source: false,
        source_in_repository: false,
        source_attributes: BTreeMap::new(),
        linked_libraries: Vec::new(),
        unread_static_library_paths: Vec::new(),
        server_reads_static_libs: false,
        nix_license: nix_license(rows, derivation, &inputs.licenses_by_derivation),
        homepage: description.and_then(|description| description.homepage.clone()),
        copied_from_pname: description
            .and_then(|description| description.copied_from_pname.clone())
            .filter(|pname| Some(pname) != row.and_then(|row| row.pname.as_ref())),
        source_urls: match evaluated_urls.is_empty() {
            true => (derivation_source_urls.iter())
                .find_map(|address| resolve_mirror_address(address))
                .into_iter()
                .collect(),
            false => evaluated_urls,
        },
        derivation_source_urls,
        cpe: description.and_then(|description| description.cpe.clone()),
        purls: description
            .and_then(|description| description.purls.clone())
            .unwrap_or_default(),
        files: Vec::new(),
        static_packages: Vec::new(),
        license_files: Vec::new(),
        source_tree_license_files: None,
        source_root_manifests: Vec::new(),
        skipped_files: Vec::new(),
        read_stopped_at_size_limit: false,
        unreadable: derivation.is_none_or(|derivation| rows.is_unreadable(derivation)),
        source_executables: BTreeSet::new(),
        windows_program_paths: BTreeSet::new(),
        main_and_additional_ecosystems_by_source: None,
        output_ecosystems: None,
        may_contain_windows_program: true,
        is_fixed_output: row.is_some_and(|row| row.is_fixed_output),
        build_input_names: None,
        second_level_build_input_names: BTreeSet::new(),
        recipe_folder_entry_names: None,
        download_and_result_names: None,
        build_inputs: Vec::new(),
    }
}

fn derivation_facts_for_output(
    rows: &StorePathRows,
    inputs: &SbomInputs,
    package: &ShippedDerivationOutputs,
    hash: &str,
) -> DerivationFacts {
    let copy = rows.by_copy(&rows.copies, hash);
    let mut facts = build_derivation_facts(rows, inputs, package.derivation, rows.store_path(hash));
    facts.shipped = true;
    facts.unreadable = package
        .derivation
        .is_none_or(|derivation| !rows.is_readable(derivation));
    facts.has_source = package.has_source;
    facts.source_in_repository = package.source_in_repository;
    facts.source_attributes = package
        .source_attributes
        .iter()
        .map(|(attribute, hash)| (attribute.clone(), rows.store_path(hash)))
        .collect();
    facts.main_and_additional_ecosystems_by_source =
        rows.main_and_additional_ecosystems_by_source(package.derivation);
    let direct = package.derivation;
    let direct = direct.and_then(|derivation| rows.inputs_by_derivation.get(&derivation));
    let names = |inputs: &DerivationInputs| -> BTreeSet<String> {
        let inputs = inputs.derivations.iter();
        inputs.map(|input| input.name.clone()).collect()
    };
    facts.build_input_names = direct.map(names);
    facts.second_level_build_input_names = direct
        .into_iter()
        .flat_map(|inputs| &inputs.derivations)
        .filter_map(|input| rows.inputs_by_derivation.get(&input.id))
        .flat_map(names)
        .collect();
    let input_names = package.derivation;
    let input_names = input_names.and_then(|derivation| rows.package_build_input_names(derivation));
    if let Some(names) = input_names {
        facts.recipe_folder_entry_names = Some(names.recipe_folder_entries);
        facts.download_and_result_names = Some(names.downloads_and_results);
    }
    let links = rows.by_copy(&rows.symlinks, hash);
    facts.has_links_to_other_packages = links.is_some_and(|links| !links.is_empty());
    let read = rows.by_copy(&rows.read_results, hash);
    facts.only_linked_package = match links.map(Vec::as_slice) {
        Some([target]) if read.is_some_and(|read| !read.has_regular_files) => {
            Some(rows.store_path(target))
        }
        _ => None,
    };
    facts.may_contain_windows_program = read.is_none_or(|read| read.may_contain_windows_program);
    facts.output_ecosystems = read
        .and_then(|read| read.ecosystems.clone())
        .map(BTreeSet::from_iter);
    facts.files = rows.by_copy(&rows.files, hash).cloned().unwrap_or_default();
    facts.read_stopped_at_size_limit = rows.stopped_at_size_limit(hash);
    if package.derivation.is_none() {
        let deriver = copy.and_then(|copy| copy.deriver.as_deref());
        facts.unreadable = deriver.is_some() || copy.is_none_or(|copy| copy.ca.is_none());
        facts.version = deriver.and_then(|deriver| {
            let (_, name) = last_path_part(deriver).split_once('-')?;
            split_derivation_name(name.strip_suffix(".drv").unwrap_or(name), None)
        });
    }
    facts
}

fn copy_files_to_facts(facts: &mut [DerivationFacts], files: PackageFiles) {
    for output in &mut *facts {
        let refers_to_others = output
            .references
            .iter()
            .any(|path| *path != output.store_path);
        let is_image = output.files.iter().any(|file| file.archive) && !refers_to_others;
        if is_image && !files.package_list_references.is_empty() {
            let references = files.package_list_references.iter().cloned();
            output.references.extend(references);
            output.read_stopped_at_size_limit = false;
        }
    }
    let Some(first) = facts.first_mut() else {
        return;
    };
    first.skipped_files = files.skipped;
    first.source_executables = files.source_programs;
    first.windows_program_paths = files.windows_programs;
    let license_file = |(path, file): (String, StorePathFile)| LicenseFile {
        path,
        detected: None,
        sha256: file.sha256.as_deref().map(hex_text).unwrap_or_default(),
    };
    first.license_files = files.license_files.into_iter().map(license_file).collect();
    first.source_tree_license_files = files
        .source_tree_license_files
        .filter(|_| first.nix_license == NixMetaLicense::Missing)
        .map(|files| files.into_iter().map(license_file).collect());
    first.source_root_manifests = files
        .source_root_manifests
        .into_iter()
        .filter_map(|(path, file)| {
            Some(ManifestFile {
                path,
                sha256: hex_text(&file.sha256?),
                package: Default::default(),
            })
        })
        .collect();
}

pub(super) fn hex_text(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn derivation_output_paths(
    row: &ClosureDerivation,
    is_wanted: impl Fn(&String) -> bool,
) -> Vec<String> {
    if row.outputs.is_empty() {
        return vec![derivation_file_path(&row.hash, &row.name)];
    }
    row.outputs
        .iter()
        .filter(|(name, _)| is_wanted(name))
        .map(|(_, output)| nix_store_path(&format!("{}-{}", output.hash, output.package)))
        .collect()
}

fn group_build_inputs_by_derivation(
    graph: &ReachableDerivationGraph,
) -> HashMap<String, BTreeSet<String>> {
    let mut inputs: HashMap<String, BTreeSet<String>> = HashMap::new();
    for edge in &graph.dependencies {
        let rows = graph
            .derivations
            .get(&edge.derivation)
            .zip(graph.derivations.get(&edge.dependency));
        let Some((derivation, dependency)) = rows else {
            continue;
        };
        let paths = derivation_output_paths(dependency, |name| {
            let wanted = edge.outputs.as_ref();
            wanted.is_none_or(|wanted| wanted.contains(name))
        });
        inputs
            .entry(derivation_file_path(&derivation.hash, &derivation.name))
            .or_default()
            .extend(paths);
    }
    inputs
}

fn derivation_facts_for_build_tools(
    rows: &StorePathRows,
    inputs: &SbomInputs,
    shipped: &HashSet<DerivationId>,
) -> Vec<DerivationFacts> {
    let tools = rows.build_graph.derivations.iter();
    tools
        .filter(|(derivation, _)| !shipped.contains(derivation))
        .flat_map(|(derivation, row)| {
            let paths = derivation_output_paths(row, |_| true).into_iter();
            paths.map(move |store_path| {
                let facts = build_derivation_facts(rows, inputs, Some(*derivation), store_path);
                DerivationFacts {
                    drv_path: Some(derivation_file_path(&row.hash, &row.name)),
                    pname: row.pname.clone().unwrap_or_default(),
                    version: facts
                        .version
                        .or_else(|| split_derivation_name(&row.name, row.pname.as_deref())),
                    ..facts
                }
            })
        })
        .collect()
}

pub(super) fn missing_or_unread_paths(
    rows: &StorePathRows,
    packages: &[ShippedDerivationOutputs],
    has_file_patterns: bool,
) -> BTreeSet<String> {
    let mut missing: BTreeSet<&str> = BTreeSet::new();
    let has_references = |hash: &str| {
        rows.by_copy(&rows.copies, hash)
            .is_some_and(|copy| copy.references.is_some())
    };
    for package in packages {
        let mut programs = package
            .outputs
            .iter()
            .filter_map(|(_, hash)| rows.by_copy(&rows.files, hash))
            .flatten();
        if programs.any(|file| file.static_binary) {
            let linked =
                rows.named_by_role(package.derivation, StorePathRole::StaticallyLinkedPackage);
            let linked = linked.map(|named| named.hash.as_str());
            missing.extend(linked.filter(|hash| !has_references(hash)));
        }
        for (_, hash) in &package.outputs {
            let has_checksums = !has_file_patterns
                || rows
                    .copy_id(hash)
                    .is_some_and(|copy| rows.with_all_checksums.contains(&copy));
            if !has_references(hash) || !has_checksums || !rows.was_read(hash) {
                missing.insert(hash);
            }
        }
        let sources = package
            .source_attributes
            .iter()
            .filter(|(attribute, _)| *attribute != SOURCE_REPOSITORY)
            .map(|(_, hash)| hash.as_str());
        let libraries = rows.linked_libraries(package.derivation).into_iter();
        missing.extend(sources.chain(libraries).filter(|hash| !rows.was_read(hash)));
        missing.extend(
            package
                .source_attributes
                .get(SOURCE_REPOSITORY)
                .map(String::as_str),
        );
    }
    let unrecorded = rows
        .build_graph
        .derivations
        .values()
        .filter(|derivation| !derivation.inputs_recorded)
        .map(|derivation| derivation_file_path(&derivation.hash, &derivation.name));
    missing
        .into_iter()
        .map(|hash| rows.store_path(hash))
        .chain(unrecorded)
        .collect()
}

fn shipped_output_paths(rows: &StorePathRows, derivation: DerivationId) -> Vec<String> {
    let row = rows.derivations.get(&derivation);
    row.into_iter()
        .flat_map(|row| &row.outputs)
        .filter(|(_, hash)| rows.is_shipped(hash))
        .map(|(_, hash)| rows.store_path(hash))
        .collect()
}

fn direct_package_paths(rows: &StorePathRows, inputs: &SbomInputs) -> Vec<String> {
    let mut roots = inputs.packages_without_entry_point.clone();
    for derivation in &inputs.start_derivations {
        let outputs = shipped_output_paths(rows, *derivation);
        match outputs.is_empty() {
            true => roots.extend(
                rows.derivations
                    .get(derivation)
                    .map(|row| row.drv_path.clone()),
            ),
            false => roots.extend(outputs),
        }
    }
    roots
}

pub(super) fn build_merge_sbom_input(
    inputs: SbomInputs,
    settings: ProjectSbomSettings,
    rows: &StorePathRows,
    packages: Vec<(ShippedDerivationOutputs, PackageFiles)>,
    lock_packages: Vec<ReadLockFile>,
) -> MergeSbomInput {
    let mut derivations: BTreeMap<String, DerivationFacts> = BTreeMap::new();
    let mut libraries: BTreeMap<String, Option<DerivationId>> = BTreeMap::new();
    let mut shipped = HashSet::new();
    let (packages, files): (Vec<_>, Vec<_>) = packages.into_iter().unzip();
    let unavailable_paths =
        missing_or_unread_paths(rows, &packages, !settings.file_patterns.is_empty());
    for (package, files) in packages.iter().zip(files) {
        shipped.extend(package.derivation);
        let mut facts: Vec<DerivationFacts> = package
            .outputs
            .iter()
            .map(|(_, hash)| derivation_facts_for_output(rows, &inputs, package, hash))
            .collect();
        let mut linked = rows.linked_libraries(package.derivation);
        let mut unread = linked.clone();
        unread.retain(|hash| !rows.has_static_library(hash));
        let server_reads_static_libs = inputs.packages_evaluation_active && !unread.is_empty();
        if server_reads_static_libs {
            linked.retain(|hash| !unread.contains(hash));
            unread.clear();
        }
        let static_packages =
            rows.named_by_role(package.derivation, StorePathRole::StaticallyLinkedPackage);
        let linked = linked.into_iter().map(|hash| (hash, rows.store_path(hash)));
        let static_packages = static_packages.map(|named| {
            let store_path = nix_store_path(&format!("{}-{}", named.hash, named.package));
            (named.hash.as_str(), store_path)
        });
        let mut add_libraries = |found: Vec<(&str, String)>| -> Vec<String> {
            let derivation = |hash: &str| rows.library_derivations.get(hash).copied();
            libraries.extend(
                found
                    .iter()
                    .map(|(hash, path)| (path.clone(), derivation(hash))),
            );
            found.into_iter().map(|(_, path)| path).collect()
        };
        let linked = add_libraries(linked.collect());
        let static_packages = add_libraries(static_packages.collect());
        if let Some(first) = facts.first_mut() {
            first.linked_libraries = linked;
            first.unread_static_library_paths = unread
                .into_iter()
                .map(|hash| rows.store_path(hash))
                .collect();
            first.server_reads_static_libs = server_reads_static_libs;
            first.static_packages = static_packages;
        }
        copy_files_to_facts(&mut facts, files);
        derivations.extend(
            facts
                .into_iter()
                .map(|facts| (facts.store_path.clone(), facts)),
        );
    }
    for (store_path, derivation) in libraries {
        derivations
            .entry(store_path.clone())
            .or_insert_with(|| build_derivation_facts(rows, &inputs, derivation, store_path));
    }
    for facts in derivation_facts_for_build_tools(rows, &inputs, &shipped) {
        derivations.entry(facts.store_path.clone()).or_insert(facts);
    }
    let build_inputs = group_build_inputs_by_derivation(&rows.build_graph);
    for facts in derivations.values_mut() {
        let inputs = facts.drv_path.as_ref();
        let inputs = inputs.and_then(|program| build_inputs.get(program));
        facts.build_inputs = inputs.into_iter().flatten().cloned().collect();
    }

    MergeSbomInput {
        root_paths: direct_package_paths(rows, &inputs),
        derivations: derivations.into_values().collect(),
        lock_packages,
        unavailable_paths,
        file_patterns: settings.file_patterns,
        custom_licenses: settings.custom_licenses,
        named_package_outputs: rows
            .named_packages
            .iter()
            .map(|(name, derivations)| {
                let paths = derivations.iter().flat_map(|derivation| {
                    let outputs = shipped_output_paths(rows, *derivation);
                    match outputs.is_empty() {
                        true => vec![name.clone()],
                        false => outputs,
                    }
                });
                (name.clone(), paths.collect())
            })
            .collect(),
        product: inputs.product,
        release: Some(inputs.release),
        manufacturer: inputs.manufacturer,
        overrides: inputs.answers,
        include_build_dependencies: inputs.include_build_dependencies,
    }
}

pub(super) fn map_store_paths_to_user_hashes(input: &mut MergeSbomInput, mapper: &StorePathMapper) {
    if mapper.preserves_hashes() {
        return;
    }
    let replace = |path: &mut String| *path = mapper.outbound_if_store_path(path);
    let replace_all = |paths: &mut Vec<String>| paths.iter_mut().for_each(replace);
    replace_all(&mut input.root_paths);
    input
        .named_package_outputs
        .values_mut()
        .for_each(replace_all);
    input.unavailable_paths = std::mem::take(&mut input.unavailable_paths)
        .into_iter()
        .map(|path| mapper.outbound_if_store_path(&path))
        .collect();
    for (file, _) in &mut input.lock_packages {
        file.program_drv_path.iter_mut().for_each(replace);
    }
    for facts in &mut input.derivations {
        replace(&mut facts.store_path);
        facts.drv_path.iter_mut().for_each(replace);
        facts.source_attributes.values_mut().for_each(replace);
        facts.only_linked_package.iter_mut().for_each(replace);
        replace_all(&mut facts.linked_libraries);
        replace_all(&mut facts.unread_static_library_paths);
        replace_all(&mut facts.static_packages);
        replace_all(&mut facts.references);
        replace_all(&mut facts.build_inputs);
        for file in &mut facts.files {
            for text in [&mut file.interpreter, &mut file.compiler]
                .into_iter()
                .flatten()
            {
                *text = mapper.rewrite_stored_store_paths_in_text_to_outbound(text);
            }
        }
    }
}

pub(super) fn add_flake_input_download_urls(
    input: &mut MergeSbomInput,
    addresses: &BTreeMap<String, String>,
) {
    for facts in &mut input.derivations {
        let sources = facts
            .source_attributes
            .iter()
            .filter(|(attribute, _)| is_package_source_path(attribute) && !attribute.contains('/'))
            .map(|(_, path)| path);
        let found: Vec<String> = sources
            .chain([&facts.store_path])
            .filter_map(|path| addresses.get(path).cloned())
            .collect();
        facts.source_urls.extend(found);
    }
}
