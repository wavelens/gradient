/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use harmonia_utils_hash::{Algorithm, HashFormat as _};

use super::lock_files_to_read::GO_MODULE_LIST;
use super::package_manifest_fields::license_and_author_from_manifest;
use crate::input::{LicenseFile, LockFilePackage};

const MAX_PACKAGES_WITH_SAME_VERSION: usize = 8;
const MAX_PARENT_FOLDERS: usize = 32;
const LICENSE_FOLDER: &str = "LICENSES";
const PACKAGE_MANIFESTS: [&str; 4] = ["cargo.toml", "meta.json", "package.json", "pyproject.toml"];
const LICENSE_FILE_PREFIXES: [&str; 5] = ["license", "licence", "unlicense", "copying", "notice"];
const CODE_AND_DATA_EXTENSIONS: [&str; 35] = [
    "bat", "c", "cc", "cjs", "cpp", "cs", "css", "go", "h", "hpp", "java", "js", "json", "jsx",
    "kt", "lock", "lua", "mjs", "php", "pl", "ps1", "py", "rb", "rs", "scala", "sh", "svg",
    "swift", "toml", "ts", "tsx", "vue", "xml", "yaml", "yml",
];

pub fn join_vendored_sources_to_packages(
    packages: &mut [LockFilePackage],
    texts: &[(String, Vec<u8>)],
) {
    let by_identity = PackagePositionMaps::new(packages);
    let mut by_folder = LicenseFilePackageFinder {
        manifests: HashMap::new(),
        replaced_modules: HashMap::new(),
        by_identity: &by_identity,
    };
    let mut from_root: Vec<&(String, Vec<u8>)> = texts.iter().collect();
    from_root.sort_by_cached_key(|(path, _)| path.matches('/').count());
    for (path, bytes) in from_root {
        let (folder, file_name) = path.rsplit_once('/').unwrap_or(("", path));
        if file_name == GO_MODULE_LIST {
            by_folder.read_replaced_module_folders(folder, &String::from_utf8_lossy(bytes));
            continue;
        }
        let ecosystem = match file_name {
            "Cargo.toml" => "cargo",
            "package.json" => "npm",
            _ => continue,
        };
        let manifest = license_and_author_from_manifest(file_name, bytes);
        let Some(name) = manifest.name else { continue };
        let folder_name = folder.rsplit('/').next().unwrap_or(folder);
        let version = manifest.version.as_deref().or_else(|| {
            let version = folder_name.strip_prefix(name.as_str())?;
            version.strip_prefix('-')
        });
        let found = version.and_then(|version| by_identity.find(ecosystem, &name, version));
        let manifests = by_folder.manifests.entry(folder).or_default();
        manifests.push(FolderPackageManifest {
            ecosystem,
            name,
            packages: found,
        });
        for index in found.unwrap_or_default() {
            let package = &mut packages[*index];
            fill_missing(&mut package.license, manifest.license.as_ref());
            fill_missing(&mut package.author, manifest.author.as_ref());
            fill_missing(&mut package.repository, manifest.repository.as_ref());
        }
    }

    for (path, bytes) in texts {
        let Some((folder, _)) = path.rsplit_once('/') else {
            continue;
        };
        if !is_license_file(path) {
            continue;
        }
        if let Some(owner) = by_folder.find_packages_for_license_file(folder) {
            let file = LicenseFile {
                path: path.clone(),
                sha256: Algorithm::SHA256
                    .digest(bytes)
                    .as_base16()
                    .as_bare()
                    .to_string(),
                detected: None,
            };
            for index in owner {
                packages[*index].license_files.push(file.clone());
            }
        }
    }
}

fn fill_missing(value: &mut Option<String>, found: Option<&String>) {
    if value.is_none() {
        *value = found.cloned();
    }
}

pub fn is_license_or_manifest(path: &str) -> bool {
    is_package_manifest(path) || is_license_file(path)
}

pub fn is_package_manifest(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    PACKAGE_MANIFESTS.contains(&name.to_ascii_lowercase().as_str())
}

pub fn is_license_file(path: &str) -> bool {
    let mut from_end = path.rsplit('/');
    let name = from_end.next().unwrap_or(path).to_ascii_lowercase();
    let mut prefixes = LICENSE_FILE_PREFIXES.iter();
    (from_end.next() == Some(LICENSE_FOLDER) || prefixes.any(|prefix| name.starts_with(prefix)))
        && name
            .rsplit_once('.')
            .is_none_or(|(_, extension)| !CODE_AND_DATA_EXTENSIONS.contains(&extension))
}

fn parent_folders(folder: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(folder), |folder| {
        folder.rsplit_once('/').map(|(parent, _)| parent)
    })
    .take(MAX_PARENT_FOLDERS)
}

fn add_package(packages: &mut Vec<usize>, index: usize) {
    if packages.len() < MAX_PACKAGES_WITH_SAME_VERSION {
        packages.push(index);
    }
}

struct FolderPackageManifest<'t> {
    ecosystem: &'static str,
    name: String,
    packages: Option<&'t [usize]>,
}

struct LicenseFilePackageFinder<'t> {
    manifests: HashMap<&'t str, Vec<FolderPackageManifest<'t>>>,
    replaced_modules: HashMap<String, &'t [usize]>,
    by_identity: &'t PackagePositionMaps,
}

impl<'t> LicenseFilePackageFinder<'t> {
    fn read_replaced_module_folders(&mut self, folder: &str, module_list: &str) {
        for (old_name, name, version) in read_module_replacements(module_list) {
            if let Some(found) = self.by_identity.find("golang", name, version) {
                let module_folder = format!("{folder}/{old_name}");
                self.replaced_modules.insert(module_folder, found);
            }
        }
    }

    fn find_packages_for_license_file(&self, folder: &str) -> Option<&'t [usize]> {
        let mut nested: Vec<&FolderPackageManifest> = Vec::new();
        for folder in parent_folders(folder) {
            let manifests = self.manifests.get(folder).map_or(&[][..], Vec::as_slice);
            for manifest in manifests {
                if manifest.packages.is_some() {
                    let closest = nested
                        .iter()
                        .find(|nested| nested.ecosystem == manifest.ecosystem);
                    let is_same_package = closest.is_none_or(|nested| nested.name == manifest.name);
                    return manifest.packages.filter(|_| is_same_package);
                }
            }
            let replaced_module = self.replaced_modules.get(folder).copied();
            let owner =
                replaced_module.or_else(|| self.by_identity.find_packages_by_folder_suffix(folder));
            if owner.is_some() {
                return owner;
            }
            nested.extend(manifests);
        }
        None
    }
}

struct PackagePositionMaps {
    with_version: HashMap<(String, String, String), Vec<usize>>,
    by_folder_name: HashMap<String, Vec<usize>>,
}

impl PackagePositionMaps {
    fn new(packages: &[LockFilePackage]) -> Self {
        let mut with_version: HashMap<_, Vec<usize>> = HashMap::new();
        let mut by_folder_name: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, package) in packages.iter().enumerate() {
            let ecosystem = package.ecosystem.clone().unwrap_or_default();
            if let "golang" | "composer" = &*ecosystem {
                let versioned_name = format!("{}@{}", package.name, package.version);
                for folder_name in [package.name.clone(), versioned_name] {
                    add_package(by_folder_name.entry(folder_name).or_default(), index);
                }
            }
            let identity = (ecosystem, package.name.clone(), package.version.clone());
            add_package(with_version.entry(identity).or_default(), index);
        }
        Self {
            with_version,
            by_folder_name,
        }
    }

    fn find(&self, ecosystem: &str, name: &str, version: &str) -> Option<&[usize]> {
        let identity = (ecosystem.to_owned(), name.to_owned(), version.to_owned());
        self.with_version.get(&identity).map(Vec::as_slice)
    }

    fn find_packages_by_folder_suffix(&self, folder: &str) -> Option<&[usize]> {
        let after_attribute = folder.split_once('/').map(|(_, folder)| folder);
        let after_vendor = folder.rsplit_once("/vendor/").map(|(_, folder)| folder);
        let after_archive = folder.rsplit_once("!/").map(|(_, folder)| folder);
        [after_archive, after_vendor, after_attribute]
            .into_iter()
            .flatten()
            .find_map(|name| self.by_folder_name.get(name))
            .map(Vec::as_slice)
    }
}

fn read_module_replacements(text: &str) -> impl Iterator<Item = (&str, &str, &str)> {
    text.lines().filter_map(|line| {
        let words: Vec<&str> = line.strip_prefix("# ")?.splitn(6, ' ').collect();
        match words[..] {
            [old_name, _, "=>", name, version] => Some((old_name, name, version)),
            _ => None,
        }
    })
}
