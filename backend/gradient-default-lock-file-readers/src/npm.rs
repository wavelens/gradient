/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use gradient_lockfile_reader::LockFileReadResult;
use gradient_lockfile_reader::address::source_address_with_commit;
use gradient_lockfile_reader::checksum::integrity_to_hex;
use gradient_lockfile_reader::package_list::{
    Dependency, LockFileEntry, PackageOrigin, build_package_list,
};
use gradient_lockfile_reader::package_manifest_fields::npm_license;
use gradient_lockfile_reader::text_document_fields::{
    is_true, lines_of_keys, parse_json, require_package_list, table_field, text_field,
    unsupported_version,
};

const MAX_FOLDER_DEPTH: usize = 64;
const PACKAGE_FOLDER: &str = "node_modules/";

pub(super) fn parse_package_lock(text: &str) -> Result<LockFileReadResult, String> {
    let lock = parse_json(text)?;
    let version = lock.get("lockfileVersion");
    if !matches!(version.and_then(Value::as_u64), Some(2 | 3)) {
        return Err(unsupported_version(version));
    }
    require_package_list(&lock, "packages", Value::is_object, &[])?;

    let mut entries = Vec::new();
    let mut folders_and_fields = Vec::new();
    let mut links = Vec::new();
    let mut unread_keys = Vec::new();
    let mut tree = NodeModulesTree::default();
    for (path, fields) in table_field(&lock, "packages") {
        if path.is_empty() {
            continue;
        }
        let name_in_path = path.rsplit_once(PACKAGE_FOLDER).map(|(_, name)| name);
        let name = text_field(fields, "name").or(name_in_path);
        let name = name.unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path));
        if name.is_empty() || path.split('/').count() > MAX_FOLDER_DEPTH {
            unread_keys.push(path);
            continue;
        }
        if is_true(fields, "link") {
            links.extend(text_field(fields, "resolved").map(|target| (path, target)));
            continue;
        }
        let version = text_field(fields, "version").unwrap_or_default();
        let mut entry = LockFileEntry::new("npm", name, version);
        if name_in_path.is_none() {
            entry.origin = PackageOrigin::OwnRepository;
        } else if is_true(fields, "dev") {
            entry.origin = PackageOrigin::DevelopmentOnly;
        }
        entry.package.license = npm_license(fields);
        entry.package.checksum = text_field(fields, "integrity").and_then(integrity_to_hex);
        entry.package.source = text_field(fields, "resolved").map(|address| {
            source_address_with_commit(address).unwrap_or_else(|| address.to_owned())
        });
        folders_and_fields.push((tree.insert(path, entries.len()), fields));
        entries.push(entry);
    }
    for (path, target) in links {
        tree.insert_link(path, target);
    }
    for (entry, (folder, fields)) in entries.iter_mut().zip(folders_and_fields) {
        add_dependencies(entry, fields, |name| {
            tree.find_dependency_entry(folder, name)
        });
    }
    build_package_list(entries, lines_of_keys(text, &unread_keys), true)
}

fn add_dependencies(
    entry: &mut LockFileEntry,
    fields: &Value,
    find: impl Fn(&str) -> Option<usize>,
) {
    let optional: HashSet<&str> = table_field(fields, "optionalDependencies")
        .map(|(name, _)| name)
        .collect();
    for (name, _) in table_field(fields, "dependencies") {
        if !optional.contains(name) {
            let found = find(name);
            entry
                .dependencies
                .push(found.map_or_else(|| Dependency::Name(name.to_owned()), Dependency::Entry));
        }
    }
    let peers = table_field(fields, "peerDependencies").map(|(name, _)| name);
    let found = peers.chain(optional.iter().copied()).filter_map(find);
    entry
        .optional_dependencies
        .extend(found.map(Dependency::Entry));
}

#[derive(Default)]
struct NodeModulesTree<'t> {
    folder_ids: HashMap<&'t str, usize>,
    parents: Vec<Option<usize>>,
    entries_by_folder: HashMap<(usize, &'t str), usize>,
    entries_by_path: HashMap<&'t str, usize>,
}

impl<'t> NodeModulesTree<'t> {
    fn insert(&mut self, path: &'t str, entry: usize) -> usize {
        self.entries_by_path.insert(path, entry);
        self.insert_name(path, entry);
        self.folder_id(path)
    }

    fn insert_link(&mut self, path: &'t str, target: &str) {
        if let Some(entry) = self.entries_by_path.get(target) {
            self.insert_name(path, *entry);
        }
    }

    fn insert_name(&mut self, path: &'t str, entry: usize) {
        if let Some((folder, name)) = path.rsplit_once(PACKAGE_FOLDER) {
            let folder = self.folder_id(folder.trim_end_matches('/'));
            self.entries_by_folder.insert((folder, name), entry);
        }
    }

    fn folder_id(&mut self, path: &'t str) -> usize {
        let mut child = None;
        let mut next = Some(path);
        let mut requested = None;
        while let Some(folder) = next {
            let known = self.folder_ids.get(folder).copied();
            let id = known.unwrap_or(self.parents.len());
            if known.is_none() {
                self.folder_ids.insert(folder, id);
                self.parents.push(None);
            }
            if let Some(child) = child {
                let child: usize = child;
                self.parents[child] = Some(id);
            }
            requested.get_or_insert(id);
            if known.is_some() {
                break;
            }
            child = Some(id);
            next = parent_folder(folder);
        }
        requested.unwrap_or_default()
    }

    fn find_dependency_entry(&self, folder: usize, name: &str) -> Option<usize> {
        let mut next = Some(folder);
        while let Some(folder) = next {
            if let Some(entry) = self.entries_by_folder.get(&(folder, name)) {
                return Some(*entry);
            }
            next = self.parents[folder];
        }
        None
    }
}

fn parent_folder(folder: &str) -> Option<&str> {
    if folder.is_empty() {
        return None;
    }
    let parent = match folder.rsplit_once(PACKAGE_FOLDER) {
        Some((parent, name)) if name.split('/').count() <= 2 => parent,
        _ => folder.rsplit_once('/').map_or("", |(parent, _)| parent),
    };
    Some(parent.trim_end_matches('/'))
}
