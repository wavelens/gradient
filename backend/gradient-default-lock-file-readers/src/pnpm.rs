/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::yarn::split_package_spec;
use gradient_lockfile_reader::LockFileReadResult;
use gradient_lockfile_reader::address::source_address;
use gradient_lockfile_reader::checksum::integrity_to_hex;
use gradient_lockfile_reader::package_list::{
    Dependency, LockFileEntry, PackageOrigin, build_package_list, mark_unreachable_as_dev,
};
use gradient_lockfile_reader::text_document_fields::{
    is_true, lines_of_keys, parse_yaml, require_package_list, table_field, text_field,
    unsupported_version,
};

const FIELDS_ALLOWED_WITHOUT_PACKAGES: [&str; 14] = [
    "lockfileVersion",
    "settings",
    "importers",
    "specifiers",
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "overrides",
    "patchedDependencies",
    "catalogs",
    "packageExtensionsChecksum",
    "pnpmfileChecksum",
    "ignoredOptionalDependencies",
    "time",
];

pub(super) fn parse_pnpm_lock(text: &str) -> Result<LockFileReadResult, String> {
    check_lock_version(text)?;
    let documents = parse_yaml(text)?;
    let mut entries = Vec::new();
    let mut unread_keys = Vec::new();
    for document in &documents {
        let version = document.get("lockfileVersion");
        let number = match version {
            Some(Value::String(version)) => version.clone(),
            Some(version) => version.to_string(),
            None => String::new(),
        };
        if !is_supported_version(&number) {
            return Err(unsupported_version(version));
        }
        require_package_list(
            document,
            "packages",
            Value::is_object,
            &FIELDS_ALLOWED_WITHOUT_PACKAGES,
        )?;
        let first = entries.len();
        let mut found = if number.starts_with('6') {
            read_version_6(document, &mut unread_keys)
        } else {
            read_version_9(document, &mut unread_keys)
        };
        for entry in &mut found {
            entry.shift_dependency_positions(first);
        }
        entries.extend(found);
    }
    build_package_list(entries, lines_of_keys(text, &unread_keys), true)
}

fn is_supported_version(version: &str) -> bool {
    matches!(version.split('.').next(), Some("6" | "9"))
}

fn check_lock_version(text: &str) -> Result<(), String> {
    let versions = text.lines().filter_map(|line| {
        let value = line
            .strip_prefix("lockfileVersion:")
            .or_else(|| line.trim_start().strip_prefix("\"lockfileVersion\":"))?;
        let version = value.split_whitespace().next()?;
        Some(version.trim_matches([',', '\'', '"']))
    });
    for version in versions {
        if !is_supported_version(version) {
            return Err(unsupported_version(Some(&version.into())));
        }
    }
    Ok(())
}

fn read_version_6<'d>(document: &'d Value, unread_keys: &mut Vec<&'d str>) -> Vec<LockFileEntry> {
    let mut entries = Vec::new();
    let mut keys_and_fields = Vec::new();
    for (key, fields) in table_field(document, "packages") {
        let Some(mut entry) = read_package(key, fields) else {
            unread_keys.push(key);
            continue;
        };
        if is_true(fields, "dev") {
            entry.origin = PackageOrigin::DevelopmentOnly;
        }
        entries.push(entry);
        keys_and_fields.push((key, fields));
    }
    add_dependencies(&mut entries, &keys_and_fields);
    entries
}

fn read_version_9<'d>(document: &'d Value, unread_keys: &mut Vec<&'d str>) -> Vec<LockFileEntry> {
    let packages: HashMap<&str, &Value> = table_field(document, "packages").collect();
    let mut without_snapshot: HashSet<&str> = packages.keys().copied().collect();
    let mut entries = Vec::new();
    let mut keys_and_fields = Vec::new();
    for (key, fields) in table_field(document, "snapshots") {
        let package = packages.get(without_peers(key)).copied();
        match read_package(key, package.unwrap_or(&Value::Null)) {
            Some(entry) => {
                entries.push(entry);
                keys_and_fields.push((key, fields));
            }
            None => unread_keys.push(key),
        }
        without_snapshot.remove(without_peers(key));
    }
    unread_keys.extend(without_snapshot);
    for (folder, fields) in table_field(document, "importers") {
        let mut entry = LockFileEntry::new("npm", folder, "");
        entry.origin = PackageOrigin::OwnRepository;
        entries.push(entry);
        keys_and_fields.push((folder, fields));
    }
    add_dependencies(&mut entries, &keys_and_fields);
    mark_unreachable_as_dev(&mut entries);
    entries
}

fn without_peers(key: &str) -> &str {
    key.split('(').next().unwrap_or(key)
}

fn read_package(key: &str, fields: &Value) -> Option<LockFileEntry> {
    let key = without_peers(key).trim_start_matches('/');
    let (name, reference) = split_package_spec(key).unwrap_or(("", key));
    let name = text_field(fields, "name").unwrap_or(name);
    if name.is_empty() {
        return None;
    }
    let is_address = reference.contains([':', '/']);
    let version = text_field(fields, "version")
        .or((!is_address).then_some(reference))
        .unwrap_or_default();
    let mut entry = LockFileEntry::new("npm", name, version);
    let resolution = fields.get("resolution").unwrap_or(&Value::Null);
    if text_field(resolution, "type") == Some("directory") {
        entry.origin = PackageOrigin::OwnRepository;
    }
    entry.package.checksum = text_field(resolution, "integrity").and_then(integrity_to_hex);
    entry.package.source = text_field(resolution, "repo")
        .zip(text_field(resolution, "commit"))
        .and_then(|(repository, commit)| source_address(repository, commit))
        .or_else(|| text_field(resolution, "tarball").map(str::to_owned));
    Some(entry)
}

fn add_dependencies(entries: &mut [LockFileEntry], keys_and_fields: &[(&str, &Value)]) {
    let by_key: HashMap<&str, usize> = keys_and_fields
        .iter()
        .enumerate()
        .map(|(index, (key, _))| (*key, index))
        .collect();
    for (entry, (_, fields)) in entries.iter_mut().zip(keys_and_fields) {
        for (field, is_optional) in [("dependencies", false), ("optionalDependencies", true)] {
            for (name, value) in table_field(fields, field) {
                let reference = value.as_str().or_else(|| text_field(value, "version"));
                let reference = reference.unwrap_or_default();
                if reference.starts_with("link:") {
                    continue;
                }
                let found = [
                    format!("{name}@{reference}"),
                    format!("/{name}@{reference}"),
                    reference.to_owned(),
                ]
                .iter()
                .find_map(|key| by_key.get(key.as_str()).copied());
                let dependency =
                    found.map_or_else(|| Dependency::Name(name.to_owned()), Dependency::Entry);
                entry.add_dependency(dependency, is_optional);
            }
        }
    }
}
