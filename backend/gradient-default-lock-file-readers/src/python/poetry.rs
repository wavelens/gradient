/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cmp::Ordering;
use std::collections::HashMap;

use serde_json::Value;

use super::{choose_source_archive_or_single_file, normalize_package_name};
use gradient_lockfile_reader::LockFileReadResult;
use gradient_lockfile_reader::address::source_address;
use gradient_lockfile_reader::checksum::parse_known_checksum;
use gradient_lockfile_reader::package_list::{
    Dependency, LockFileEntry, PackageEntryPositions, PackageOrigin, build_package_list,
};
use gradient_lockfile_reader::text_document_fields::{
    is_true, lines_of_tables, list_field, parse_toml, require_package_list, table_field,
    text_field, unsupported_version,
};

const MAX_VERSIONS_LISTED_IN_DEPENDENCY: usize = 16;
const MAX_VERSION_LENGTH_FOR_RANGE_CHECK: usize = 64;

pub fn parse_poetry_lock(text: &str) -> Result<LockFileReadResult, String> {
    let lock = parse_toml(text)?;
    let metadata = lock.get("metadata").unwrap_or(&Value::Null);
    let version = metadata.get("lock-version");
    let major = version
        .and_then(Value::as_str)
        .and_then(|version| version.split('.').next());
    if version.is_some() && !matches!(major, Some("1" | "2")) {
        return Err(unsupported_version(version));
    }
    require_package_list(&lock, "package", Value::is_array, &["metadata", "extras"])?;
    let files_of_version_1 = metadata.get("files").unwrap_or(&Value::Null);

    let mut entries = Vec::new();
    let mut tables = Vec::new();
    let mut without_name = Vec::new();
    let mut by_name = PackageEntryPositions::default();
    for (position, table) in list_field(&lock, "package").iter().enumerate() {
        let Some(name) = text_field(table, "name") else {
            without_name.push(position);
            continue;
        };
        let version = text_field(table, "version").unwrap_or_default();
        let mut entry = LockFileEntry::new("pypi", name, version);
        let groups = table.get("groups").and_then(Value::as_array);
        let is_main = groups.map_or_else(
            || text_field(table, "category").is_none_or(|category| category == "main"),
            |groups| groups.iter().any(|group| group == "main"),
        );
        if !is_main {
            entry.origin = PackageOrigin::DevelopmentOnly;
        }
        add_source(&mut entry, table.get("source").unwrap_or(&Value::Null));
        let files = match list_field(table, "files") {
            [] => list_field(files_of_version_1, name),
            files => files,
        };
        entry.package.checksum = choose_source_archive_or_single_file(files, "file")
            .and_then(|file| parse_known_checksum(text_field(file, "hash")?));
        by_name.insert(normalize_package_name(name), version, entries.len());
        entries.push(entry);
        tables.push(table);
    }
    for (entry, table) in entries.iter_mut().zip(tables) {
        for (name, requirement) in table_field(table, "dependencies") {
            let name = normalize_package_name(name);
            let versions = by_name.versions_with_positions(&name);
            add_dependencies_for_matching_versions(entry, &name, requirement, versions);
        }
    }
    let unread_lines = lines_of_tables(text, "[[package]]", &without_name);
    build_package_list(entries, unread_lines, true)
}

fn add_source(entry: &mut LockFileEntry, source: &Value) {
    let url = text_field(source, "url");
    match text_field(source, "type") {
        Some("directory") => entry.origin = PackageOrigin::OwnRepository,
        Some("file") => entry.package.source = url.map(|path| format!("file:{path}")),
        Some("git") => {
            let commit = text_field(source, "resolved_reference");
            entry.package.source = url
                .zip(commit)
                .and_then(|(url, commit)| source_address(url, commit));
        }
        _ => entry.package.source = url.map(str::to_owned),
    }
}

fn add_dependencies_for_matching_versions(
    entry: &mut LockFileEntry,
    name: &str,
    requirement: &Value,
    versions: Option<&HashMap<String, usize>>,
) {
    let ranges: Vec<&str> = match requirement {
        Value::Array(variants) => variants
            .iter()
            .filter_map(dependency_version_range)
            .collect(),
        requirement => dependency_version_range(requirement).into_iter().collect(),
    };
    let find_fitting_versions = |versions: &HashMap<String, usize>| {
        let mut fitting = Vec::new();
        for (version, position) in versions {
            for range in &ranges {
                if version_fits_python_range(version, range)? {
                    fitting.push(*position);
                }
            }
        }
        Some(fitting)
    };
    let positions = match versions {
        Some(versions) if versions.len() == 1 => versions.values().copied().collect(),
        Some(versions) if versions.len() <= MAX_VERSIONS_LISTED_IN_DEPENDENCY => {
            find_fitting_versions(versions).unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let is_optional = is_optional_requirement(requirement);
    if positions.is_empty() {
        entry.add_dependency(Dependency::Name(name.to_owned()), is_optional);
    }
    for position in positions {
        entry.add_dependency(Dependency::Entry(position), is_optional);
    }
}

fn dependency_version_range(requirement: &Value) -> Option<&str> {
    let range = requirement.as_str();
    range.or_else(|| text_field(requirement, "version"))
}

fn version_fits_python_range(version: &str, range: &str) -> Option<bool> {
    if version.len() > MAX_VERSION_LENGTH_FOR_RANGE_CHECK {
        return None;
    }
    for clause in range.split(',').map(str::trim) {
        if clause == "*" {
            continue;
        }
        let operator_length = clause.find(|c: char| !"<>=!~^".contains(c))?;
        let (operator, limit) = clause.split_at(operator_length);
        let limit = limit.trim();
        if let Some(prefix) = limit.strip_suffix(".*") {
            let has_prefix = version == prefix
                || version
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('.'));
            match operator {
                "" | "==" if has_prefix => continue,
                "" | "==" => return Some(false),
                _ => return None,
            }
        }
        let order = compare_numeric_version_parts(version, limit)?;
        let fits = match operator {
            "" | "==" => order == Ordering::Equal,
            "!=" => order != Ordering::Equal,
            ">=" => order != Ordering::Less,
            "<=" => order != Ordering::Greater,
            ">" => order == Ordering::Greater,
            "<" => order == Ordering::Less,
            _ => return None,
        };
        if !fits {
            return Some(false);
        }
    }
    Some(true)
}

fn compare_numeric_version_parts(version: &str, limit: &str) -> Option<Ordering> {
    let parse = |text: &str| -> Option<Vec<u64>> {
        text.split('.').map(|part| part.parse().ok()).collect()
    };
    let (mut version, mut limit) = (parse(version)?, parse(limit)?);
    let length = version.len().max(limit.len());
    version.resize(length, 0);
    limit.resize(length, 0);
    Some(version.cmp(&limit))
}

fn is_optional_requirement(requirement: &Value) -> bool {
    match requirement {
        Value::Array(variants) => variants.iter().all(is_optional_variant),
        requirement => is_optional_variant(requirement),
    }
}

fn is_optional_variant(requirement: &Value) -> bool {
    is_true(requirement, "optional") || requirement.get("markers").is_some()
}
