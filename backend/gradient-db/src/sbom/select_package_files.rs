/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use gradient_sbom::{
    UNREAD_LOCK_FILE_REASON, UnreadLockFileReason, is_in_third_party_package, is_license_file,
    is_non_product_folder, is_package_manifest, lock_files_to_read,
};
use gradient_types::CachedPathId;
use gradient_wire::constants::MAX_REPORTED_FILE_SIZE;

use super::lockfile_and_vendor_texts::{
    FLAKE_LOCK, LockFileToRead, VendoredSourceFile, is_embedded_package_list, is_source_root_file,
    is_vendored_package_file, last_path_part, retain_top_level_lockfiles,
};
use super::store_path_rows::{
    SOURCE_REPOSITORY, ShippedDerivationOutputs, StorePathRows, references,
};
use super::stored_fact_queries::StorePathFile;
use crate::evaluations::sbom_store_paths::StorePathRole;

const MAX_MANIFEST_SIZE: i64 = 1 << 20;
const SHIPPED_LICENSE_FOLDERS: [&str; 2] = ["share/licenses/", "share/doc/"];

#[derive(Default)]
pub(super) struct PackageFiles {
    pub(super) skipped: Vec<String>,
    pub(super) license_files: Vec<(String, StorePathFile)>,
    pub(super) source_tree_license_files: Option<Vec<(String, StorePathFile)>>,
    pub(super) source_root_manifests: Vec<(String, StorePathFile)>,
    pub(super) source_programs: BTreeSet<String>,
    pub(super) windows_programs: BTreeSet<String>,
    pub(super) package_list_references: BTreeSet<String>,
}

fn join_inner_path(prefix: &str, inner: &str) -> String {
    match inner {
        "" => prefix.to_owned(),
        archived if archived.starts_with('!') => format!("{prefix}{archived}"),
        inner => format!("{prefix}/{inner}"),
    }
}

pub(super) fn is_package_source_path(path: &str) -> bool {
    let attribute = path.split(['/', '!']).next().unwrap_or(path);
    attribute == "src" || attribute.starts_with("srcs.")
}

fn source_file_path(rows: &StorePathRows, attribute: &str, hash: &str, inner: &str) -> String {
    match inner {
        "" => format!("{attribute}/{}", rows.package(hash)),
        inner => join_inner_path(attribute, inner),
    }
}

fn remove_vendor_replaced_lock_files(retained: &mut BTreeMap<String, &StorePathFile>) {
    let in_download: BTreeMap<String, Option<Vec<u8>>> = retained
        .iter()
        .filter(|(path, _)| !is_package_source_path(path) && !path.contains('!'))
        .filter(|(path, _)| path.matches('/').count() == 1)
        .map(|(path, file)| (last_path_part(path).to_owned(), file.sha256.clone()))
        .collect();
    let own: BTreeMap<String, Option<Vec<u8>>> = retained
        .iter()
        .filter(|(path, _)| is_package_source_path(path))
        .map(|(path, file)| (last_path_part(path).to_owned(), file.sha256.clone()))
        .collect();
    retained.retain(|path, _| {
        let name = last_path_part(path);
        let (Some(downloaded), Some(own)) = (in_download.get(name), own.get(name)) else {
            return true;
        };
        is_package_source_path(path) == (downloaded == own)
    });
}

pub(super) fn collect_lock_files(
    rows: &StorePathRows,
    package: &ShippedDerivationOutputs,
    input_source_paths: &BTreeSet<String>,
    to_read: &mut Vec<LockFileToRead>,
) -> PackageFiles {
    let mut files = PackageFiles {
        package_list_references: package_list_store_paths(rows, package),
        ..Default::default()
    };
    let output_files: BTreeMap<String, &StorePathFile> = package
        .outputs
        .iter()
        .flat_map(|(output, hash)| {
            let stored = rows.sbom_files(hash).iter();
            stored.map(|file| (join_inner_path(output, &file.file_path), file))
        })
        .collect();
    let source_files: BTreeMap<String, &StorePathFile> = package
        .source_attributes
        .iter()
        .filter(|(attribute, _)| *attribute != SOURCE_REPOSITORY)
        .flat_map(|(attribute, hash)| {
            rows.sbom_files(hash).iter().map(move |file| {
                let path = source_file_path(rows, attribute, hash, &file.file_path);
                (path, file)
            })
        })
        .collect();

    let lock_paths = |files: &BTreeMap<String, &StorePathFile>| -> Vec<String> {
        let paths = files
            .keys()
            .filter(|path| rows.is_package_list(path, &[&package.pname]));
        paths.cloned().collect()
    };
    let (output_locks, source_locks) = (lock_paths(&output_files), lock_paths(&source_files));
    let retained_paths = retain_top_level_lockfiles(&output_locks, &source_locks);
    let mut retained: BTreeMap<String, &StorePathFile> = retained_paths
        .iter()
        .filter_map(|path| {
            let file = source_files.get(path).or_else(|| output_files.get(path))?;
            Some((path.clone(), *file))
        })
        .collect();
    remove_vendor_replaced_lock_files(&mut retained);

    let own_and_source_files = output_files.iter().chain(&source_files);
    let asked_in_summary = is_unvendored_flake_source(package, input_source_paths, &output_files);
    let in_subfolders = match asked_in_summary && rows.is_nixpkgs_source_path(&package.program_path)
    {
        true => Vec::new(),
        false => collect_unlisted_subfolder_lock_files(rows, &package.pname, own_and_source_files),
    };
    let lock_files: Vec<(&String, &StorePathFile, bool)> = retained
        .iter()
        .map(|(path, file)| (path, *file, false))
        .chain(
            in_subfolders
                .iter()
                .map(|(path, file)| (*path, *file, true)),
        )
        .collect();
    if !lock_files.is_empty() {
        let vendored = source_files
            .iter()
            .filter(|(path, _)| is_vendored_package_file(path))
            .filter_map(|(path, file)| source_file_from_row(path, file))
            .collect();
        let vendored = Arc::new(vendored);
        for (path, file, in_subfolder) in lock_files {
            let lock_file = LockFileToRead {
                program_drv_path: Some(package.program_path.clone()),
                pname: package.pname.clone(),
                vendored: Arc::clone(&vendored),
                in_subfolder,
                asked_in_summary: asked_in_summary && in_subfolder,
                ..stored_lock_file(path, file)
            };
            files.skipped.extend(add_lock_file(to_read, lock_file));
        }
    }

    let all_lists_known = !files.package_list_references.is_empty();
    for (path, file) in &output_files {
        let is_nested_lock = rows.is_package_list(path, &[&package.pname]);
        if file.sha256.is_none() && !is_nested_lock && !all_lists_known {
            files.skipped.push(path.clone());
        }
    }
    for (attribute, hash) in &package.source_attributes {
        let is_archive_unread = !attribute.contains('/')
            && rows
                .sbom_files(hash)
                .iter()
                .any(|file| file.file_path.is_empty() && file.sha256.is_none())
            && !rows.is_package_list(rows.package(hash), &[&package.pname]);
        if is_archive_unread || rows.stopped_at_size_limit(hash) {
            files.skipped.push(attribute.clone());
        }
    }

    let in_source_root = || {
        source_files.iter().filter(|(path, file)| {
            file.sha256.is_some() && is_package_source_path(path) && is_source_root_file(path)
        })
    };
    let manifests = in_source_root().filter(|(path, file)| {
        is_package_manifest(path) && file.size.is_some_and(|size| size <= MAX_MANIFEST_SIZE)
    });
    files.source_root_manifests = manifests
        .map(|(path, file)| (path.clone(), (*file).clone()))
        .collect();
    let own_licenses = in_source_root().filter(|(path, _)| is_license_file(path));
    let shipped_licenses = output_files.iter().filter(|(path, _)| {
        let inner = path.split_once('/').map_or("", |(_, inner)| inner);
        is_license_file(path)
            && SHIPPED_LICENSE_FOLDERS
                .iter()
                .any(|folder| inner.starts_with(folder))
    });
    files.license_files = own_licenses
        .chain(shipped_licenses)
        .filter(|(_, file)| file.sha256.is_some())
        .map(|(path, file)| (path.clone(), (*file).clone()))
        .collect();
    let is_source_complete = rows.source_store_paths_complete(package.derivation);
    files.source_tree_license_files = is_source_complete.then(|| {
        let in_source = source_files
            .iter()
            .filter(|(path, _)| is_package_source_path(path) && is_license_file(path));
        in_source
            .map(|(path, file)| (path.clone(), (*file).clone()))
            .collect()
    });
    files.source_programs = source_program_paths(rows, package, &rows.source_programs);
    files.windows_programs = source_program_paths(rows, package, &rows.windows_programs);
    let shipped_programs = package.outputs.iter().flat_map(|(output, hash)| {
        let programs = rows.by_copy(&rows.windows_programs, hash).into_iter();
        let programs = programs.flatten();
        programs.map(move |path| join_inner_path(output, path))
    });
    files.windows_programs.extend(shipped_programs);
    files
}

/// This function can return true for a distributed copy of a flake input with no vendored packages. Use one combined question for the lock files in its subfolders. Those lock files describe software outside the product in the nixpkgs source. Omit the question for those lock files.
fn is_unvendored_flake_source(
    package: &ShippedDerivationOutputs,
    input_source_paths: &BTreeSet<String>,
    output_files: &BTreeMap<String, &StorePathFile>,
) -> bool {
    package.derivation.is_none()
        && input_source_paths.contains(&package.program_path)
        && !output_files
            .keys()
            .any(|path| is_in_third_party_package(path))
}

fn source_program_paths(
    rows: &StorePathRows,
    package: &ShippedDerivationOutputs,
    programs: &HashMap<CachedPathId, Vec<String>>,
) -> BTreeSet<String> {
    package
        .source_attributes
        .iter()
        .filter(|(attribute, _)| *attribute != SOURCE_REPOSITORY)
        .flat_map(|(attribute, hash)| {
            let programs = rows.by_copy(programs, hash);
            let programs = programs.into_iter().flatten();
            programs.map(move |path| source_file_path(rows, attribute, hash, path))
        })
        .collect()
}

fn collect_unlisted_subfolder_lock_files<'f>(
    rows: &StorePathRows,
    pname: &str,
    files: impl Iterator<Item = (&'f String, &'f &'f StorePathFile)>,
) -> Vec<(&'f String, &'f StorePathFile)> {
    let candidates: BTreeMap<&str, (&String, &StorePathFile)> = files
        .filter(|(path, _)| rows.is_package_list(path, &[pname]))
        .map(|(path, file)| (path.as_str(), (path, *file)))
        .collect();
    let paths: Vec<&str> = candidates.keys().copied().collect();
    let mut in_subfolders: Vec<_> = lock_files_to_read(&paths)
        .into_iter()
        .filter(|path| {
            last_path_part(path) != FLAKE_LOCK
                && !is_source_root_file(path)
                && !is_embedded_package_list(path)
        })
        .map(|path| candidates[path])
        .collect();
    in_subfolders.sort_by_key(|(path, _)| {
        let depth = path.matches('/').count();
        (is_non_product_folder(path), depth, *path)
    });
    let mut checksums = BTreeSet::new();
    in_subfolders.retain(|(_, file)| {
        let checksum = file.sha256.as_ref();
        checksum.is_none_or(|checksum| checksums.insert(checksum))
    });
    in_subfolders
}

fn stored_lock_file(path: &str, file: &StorePathFile) -> LockFileToRead {
    LockFileToRead {
        path: path.to_owned(),
        sha256: file.sha256.clone().unwrap_or_default(),
        size: file.size,
        ..Default::default()
    }
}

fn source_file_from_row(path: &str, file: &StorePathFile) -> Option<VendoredSourceFile> {
    Some(VendoredSourceFile {
        path: path.to_owned(),
        sha256: file.sha256.clone()?,
        size: file.size,
    })
}

fn add_lock_file(
    to_read: &mut Vec<LockFileToRead>,
    mut lock_file: LockFileToRead,
) -> Option<String> {
    if lock_file.sha256.is_empty() {
        let is_too_large = lock_file
            .size
            .and_then(|size| u64::try_from(size).ok())
            .is_some_and(|size| size > MAX_REPORTED_FILE_SIZE);
        lock_file.unread_reason = Some(if is_too_large || lock_file.program_drv_path.is_none() {
            UnreadLockFileReason::TooLarge
        } else if lock_file.in_subfolder {
            UnreadLockFileReason::Failed(UNREAD_LOCK_FILE_REASON.to_owned())
        } else {
            return Some(lock_file.path);
        });
    }
    to_read.push(lock_file);
    None
}

pub(super) fn collect_source_root_lock_files(
    rows: &StorePathRows,
    packages: &[ShippedDerivationOutputs],
    to_read: &mut Vec<LockFileToRead>,
) {
    let Some(source) = rows.flake_source() else {
        return;
    };
    let own: Vec<&ShippedDerivationOutputs> = packages
        .iter()
        .filter(|package| package.source_in_repository)
        .collect();
    if own.is_empty() {
        return;
    }
    let prefix = format!("{SOURCE_REPOSITORY}/");
    let files: BTreeMap<String, &StorePathFile> = rows
        .sbom_files(&source.hash)
        .iter()
        .map(|file| (format!("{prefix}{}", file.file_path), file))
        .collect();
    let pnames: Vec<&str> = own.iter().map(|package| package.pname.as_str()).collect();
    let lock_paths: Vec<String> = files
        .keys()
        .filter(|path| rows.is_package_list(path, &pnames))
        .cloned()
        .collect();
    let has_own_file = |package: &ShippedDerivationOutputs, name: &str| {
        to_read.iter().any(|file| {
            !file.in_subfolder
                && file.program_drv_path.as_ref() == Some(&package.program_path)
                && last_path_part(&file.path) == name
        })
    };
    let needed: Vec<(String, Vec<(String, String)>)> = retain_top_level_lockfiles(&[], &lock_paths)
        .into_iter()
        .map(|path| {
            let name = last_path_part(&path);
            let without_own = own.iter().filter(|package| !has_own_file(package, name));
            let packages = without_own
                .map(|package| (package.pname.clone(), package.program_path.clone()))
                .collect();
            (path, packages)
        })
        .filter(|(_, packages): &(String, Vec<_>)| !packages.is_empty())
        .collect();
    let mut vendored: BTreeMap<String, VendoredSourceFile> = BTreeMap::new();
    let own_attributes = own.iter().flat_map(|package| &package.source_attributes);
    for (attribute, hash) in own_attributes {
        for file in rows.sbom_files(hash) {
            let path = source_file_path(rows, attribute, hash, &file.file_path);
            if is_vendored_package_file(&path) {
                let file = source_file_from_row(&format!("{hash}/{path}"), file);
                vendored.extend(file.map(|file| (file.path.clone(), file)));
            }
        }
    }
    for (path, file) in &files {
        if is_vendored_package_file(path) {
            let file = source_file_from_row(path, file);
            vendored.extend(file.map(|file| (file.path.clone(), file)));
        }
    }
    let vendored = Arc::new(vendored.into_values().collect());
    for (path, packages) in needed {
        let shown = path.strip_prefix(&prefix).unwrap_or(&path);
        let lock_file = LockFileToRead {
            task_repo_packages: Arc::new(packages),
            vendored: Arc::clone(&vendored),
            ..stored_lock_file(shown, files[&path])
        };
        add_lock_file(to_read, lock_file);
    }
}

fn package_list_store_paths(
    rows: &StorePathRows,
    package: &ShippedDerivationOutputs,
) -> BTreeSet<String> {
    let lists: Vec<&str> = rows
        .named_by_role(package.derivation, StorePathRole::ImagePackageList)
        .map(|named| named.hash.as_str())
        .collect();
    let all_known = lists.iter().all(|list| {
        rows.by_copy(&rows.copies, list)
            .is_some_and(|copy| copy.references.is_some())
    });
    if !all_known {
        return BTreeSet::new();
    }
    lists
        .into_iter()
        .flat_map(|list| {
            let own = rows.store_path(list);
            let references = references(rows, list).into_iter();
            references.filter(move |path| *path != own)
        })
        .collect()
}
