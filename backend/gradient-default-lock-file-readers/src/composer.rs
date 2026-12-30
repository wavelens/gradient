/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use serde_json::Value;

use gradient_lockfile_reader::LockFileReadResult;
use gradient_lockfile_reader::address::source_address;
use gradient_lockfile_reader::checksum::format_checksum;
use gradient_lockfile_reader::package_list::{
    Dependency, LockFileEntry, PackageEntryPositions, build_package_list,
};
use gradient_lockfile_reader::package_manifest_fields::{format_author, join_licenses_with_or};
use gradient_lockfile_reader::text_document_fields::{
    list_field, parse_json, require_package_list, table_field, text_field,
};

pub(super) fn parse_composer_lock(text: &str) -> Result<LockFileReadResult, String> {
    let lock = parse_json(text)?;
    require_package_list(&lock, "packages", Value::is_array, &[])?;
    let mut entries = Vec::new();
    let mut tables = Vec::new();
    let mut unread_lines = Vec::new();
    let mut by_name = PackageEntryPositions::default();
    let mut providers: HashMap<String, usize> = HashMap::new();
    for table in list_field(&lock, "packages") {
        let Some(name) = text_field(table, "name") else {
            unread_lines.push(1);
            continue;
        };
        let index = entries.len();
        let entry = read_package(name, table);
        by_name.insert(name.to_lowercase(), &entry.package.version, index);
        for field in ["provide", "replace"] {
            for (provided, _) in table_field(table, field) {
                providers.entry(provided.to_lowercase()).or_insert(index);
            }
        }
        entries.push(entry);
        tables.push(table);
    }
    for (entry, table) in entries.iter_mut().zip(tables) {
        for (name, _) in table_field(table, "require") {
            if !name.contains('/') {
                continue;
            }
            let name = name.to_lowercase();
            match (by_name.find(&name, None), providers.get(&name)) {
                (Dependency::Name(_), Some(provider)) => {
                    entry.add_dependency(Dependency::Entry(*provider), false);
                }
                (found @ Dependency::Entry(_), _) => entry.add_dependency(found, false),
                (found @ Dependency::Name(_), None) => entry.add_dependency(found, true),
            }
        }
    }
    build_package_list(entries, unread_lines, true)
}

fn read_package(name: &str, table: &Value) -> LockFileEntry {
    let version = text_field(table, "version").unwrap_or_default();
    let mut entry = LockFileEntry::new("composer", name, version);
    let source = table.get("source").unwrap_or(&Value::Null);
    let archive = table.get("dist").unwrap_or(&Value::Null);
    let repository = text_field(source, "url");
    let authors: Vec<String> = list_field(table, "authors")
        .iter()
        .filter_map(|author| format_author(author, "homepage"))
        .collect();
    let package = &mut entry.package;
    package.license = table.get("license").and_then(join_licenses_with_or);
    package.author = (!authors.is_empty()).then(|| authors.join(", "));
    package.repository = repository.map(str::to_owned);
    package.source = repository
        .zip(text_field(source, "reference"))
        .and_then(|(repository, commit)| source_address(repository, commit))
        .or_else(|| text_field(archive, "url").map(str::to_owned));
    package.checksum =
        text_field(archive, "shasum").and_then(|digest| format_checksum("sha1", digest));
    entry
}
