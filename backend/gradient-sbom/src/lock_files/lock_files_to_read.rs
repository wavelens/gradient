/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;

const DOWNLOADED_PACKAGE_ATTRIBUTES: [(&str, &str); 11] = [
    ("cargoDeps", "cargo"),
    ("cargoVendorDir", "cargo"),
    ("npmDeps", "npm"),
    ("pnpmDeps", "npm"),
    ("yarnOfflineCache", "npm"),
    ("offlineCache", "npm"),
    ("goModules", "golang"),
    ("composerVendor", "composer"),
    ("composerRepository", "composer"),
    ("nugetDeps", "nuget"),
    ("mavenRepo", "maven"),
];
pub(super) const GO_MODULE_LIST: &str = "modules.txt";

pub fn lock_files_to_read<'p>(paths: &[&'p str]) -> Vec<&'p str> {
    let module_lists: HashSet<&str> = paths
        .iter()
        .copied()
        .filter(|path| is_go_vendor_modules_file(path))
        .collect();
    let is_replaced_go_sum = |path: &str| {
        path.strip_suffix("go.sum").is_some_and(|folder| {
            module_lists.contains(&*format!("goModules/{GO_MODULE_LIST}"))
                || module_lists.contains(&*format!("{folder}vendor/{GO_MODULE_LIST}"))
        })
    };
    paths
        .iter()
        .copied()
        .filter(|path| {
            if path.ends_with(&format!("/{GO_MODULE_LIST}")) {
                module_lists.contains(path)
            } else {
                !is_in_third_party_package(path) && !is_replaced_go_sum(path)
            }
        })
        .collect()
}

fn is_go_vendor_modules_file(path: &str) -> bool {
    let Some(folder) = path.strip_suffix(GO_MODULE_LIST) else {
        return false;
    };
    let folder = folder.trim_end_matches('/');
    let is_vendor_folder = folder.ends_with("/vendor") && !is_in_third_party_package(folder);
    is_vendor_folder || !folder.contains('/')
}

pub(crate) fn downloaded_package_ecosystem(attribute: &str) -> Option<&'static str> {
    let mut known = DOWNLOADED_PACKAGE_ATTRIBUTES.iter();
    let found = known.find(|(name, _)| *name == attribute);
    found.map(|(_, ecosystem)| *ecosystem)
}

pub fn is_in_third_party_package(path: &str) -> bool {
    let mut folders = path.split('/');
    let attribute = folders.next().unwrap_or_default();
    let is_in_attribute_root = folders.clone().count() == 1;
    let is_downloaded_folder = |folder: &str| {
        matches!(folder, "node_modules" | "_cacache" | "vendor")
            || folder.starts_with("source-registry-")
    };
    folders.next_back();
    (downloaded_package_ecosystem(attribute).is_some() && !is_in_attribute_root)
        || folders.any(is_downloaded_folder)
}
