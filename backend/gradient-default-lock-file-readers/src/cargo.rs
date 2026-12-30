/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use serde_json::Value;

use gradient_lockfile_reader::LockFileReadResult;
use gradient_lockfile_reader::address::source_address_with_commit;
use gradient_lockfile_reader::checksum::format_checksum;
use gradient_lockfile_reader::package_list::{
    Dependency, LockFileEntry, PackageOrigin, build_package_list,
};
use gradient_lockfile_reader::text_document_fields::{
    lines_of_tables, list_field, parse_toml, require_package_list, table_field, text_field,
    unsupported_version,
};

const NEWEST_VERSION: u64 = 4;

pub(super) fn parse_cargo_lock(text: &str) -> Result<LockFileReadResult, String> {
    let lock = parse_toml(text)?;
    let version = lock.get("version");
    if version.is_some_and(|version| !matches!(version.as_u64(), Some(1..=NEWEST_VERSION))) {
        return Err(unsupported_version(version));
    }
    require_package_list(&lock, "package", Value::is_array, &["version"])?;
    let checksums_of_version_1: HashMap<&str, &str> = table_field(&lock, "metadata")
        .filter_map(|(key, checksum)| Some((key.strip_prefix("checksum ")?, checksum.as_str()?)))
        .collect();

    let mut entries = Vec::new();
    let mut tables = Vec::new();
    let mut without_name = Vec::new();
    let mut by_text = CargoTextEntryMap::default();
    for (position, table) in list_field(&lock, "package").iter().enumerate() {
        let Some(name) = text_field(table, "name") else {
            without_name.push(position);
            continue;
        };
        let version = text_field(table, "version").unwrap_or_default();
        let source = text_field(table, "source");
        let mut entry = LockFileEntry::new("cargo", name, version);
        let mut checksum = text_field(table, "checksum");
        if let Some(source) = source {
            let full_text = format!("{name} {version} ({source})");
            checksum = checksum.or_else(|| checksums_of_version_1.get(&*full_text).copied());
            entry.package.source = Some(
                source
                    .starts_with("git+")
                    .then(|| source_address_with_commit(source))
                    .flatten()
                    .unwrap_or_else(|| source.to_owned()),
            );
        } else {
            entry.origin = PackageOrigin::OwnRepository;
        }
        entry.package.checksum = checksum.and_then(|digest| format_checksum("sha256", digest));
        by_text.insert(name, version, source, entries.len());
        entries.push(entry);
        tables.push(table);
    }
    for (entry, table) in entries.iter_mut().zip(tables) {
        entry.dependencies = list_field(table, "dependencies")
            .iter()
            .chain(table.get("replace"))
            .filter_map(|text| Some(by_text.find(text.as_str()?)))
            .collect();
    }
    let unread_lines = lines_of_tables(text, "[[package]]", &without_name);
    build_package_list(entries, unread_lines, true)
}

#[derive(Default)]
struct CargoTextEntryMap {
    only_entry: HashMap<String, Option<usize>>,
}

impl CargoTextEntryMap {
    fn insert(&mut self, name: &str, version: &str, source: Option<&str>, index: usize) {
        let mut texts = vec![name.to_owned(), format!("{name} {version}")];
        if let Some(source) = source {
            texts.push(format!("{name} {version} ({source})"));
            if let Some((without_commit, _)) = source.split_once('#') {
                texts.push(format!("{name} {version} ({without_commit})"));
            }
        }
        for text in texts {
            self.only_entry
                .entry(text)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(index));
        }
    }

    fn find(&self, text: &str) -> Dependency {
        let name = text.split(' ').next().unwrap_or(text);
        let name_and_version = text.split(" (").next().unwrap_or(text);
        [text, name_and_version, name]
            .iter()
            .find_map(|text| self.only_entry.get(*text).copied().flatten())
            .map_or_else(|| Dependency::Name(name.to_owned()), Dependency::Entry)
    }
}
