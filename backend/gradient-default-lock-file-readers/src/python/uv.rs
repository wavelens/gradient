/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use serde_json::Value;

use super::{choose_source_archive_or_single_file, normalize_package_name};
use gradient_lockfile_reader::LockFileReadResult;
use gradient_lockfile_reader::address::source_address_with_commit;
use gradient_lockfile_reader::checksum::parse_known_checksum;
use gradient_lockfile_reader::package_list::{
    LockFileEntry, PackageEntryPositions, PackageOrigin, build_package_list,
    mark_unreachable_as_dev,
};
use gradient_lockfile_reader::text_document_fields::{
    lines_of_tables, list_field, parse_toml, require_package_list, table_field, text_field,
    unsupported_version,
};

const FIELDS_ALLOWED_WITHOUT_PACKAGES: [&str; 9] = [
    "version",
    "revision",
    "requires-python",
    "resolution-markers",
    "supported-markers",
    "required-markers",
    "conflicts",
    "options",
    "manifest",
];

pub fn parse_uv_lock(text: &str) -> Result<LockFileReadResult, String> {
    let lock = parse_toml(text)?;
    let version = lock.get("version");
    if version.and_then(Value::as_u64) != Some(1) {
        return Err(unsupported_version(version));
    }
    require_package_list(
        &lock,
        "package",
        Value::is_array,
        &FIELDS_ALLOWED_WITHOUT_PACKAGES,
    )?;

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
        add_source(&mut entry, table);
        by_name.insert(normalize_package_name(name), version, entries.len());
        entries.push(entry);
        tables.push(table);
    }
    for (entry, table) in entries.iter_mut().zip(tables) {
        let needed = list_field(table, "dependencies").iter();
        let extras = table_field(table, "optional-dependencies")
            .filter_map(|(_, dependencies)| dependencies.as_array())
            .flatten();
        let dependencies = needed
            .map(|dependency| (dependency, dependency.get("marker").is_some()))
            .chain(extras.map(|dependency| (dependency, true)));
        for (dependency, is_optional) in dependencies {
            if let Some(name) = text_field(dependency, "name") {
                let version = text_field(dependency, "version");
                let found = by_name.find(&normalize_package_name(name), version);
                entry.add_dependency(found, is_optional);
            }
        }
    }
    mark_unreachable_as_dev(&mut entries);
    let unread_lines = lines_of_tables(text, "[[package]]", &without_name);
    build_package_list(entries, unread_lines, true)
}

fn add_source(entry: &mut LockFileEntry, table: &Value) {
    let source = table.get("source").unwrap_or(&Value::Null);
    if ["directory", "editable", "virtual"]
        .iter()
        .any(|kind| source.get(*kind).is_some())
    {
        entry.origin = PackageOrigin::OwnRepository;
        return;
    }
    let file = table
        .get("sdist")
        .or_else(|| choose_source_archive_or_single_file(list_field(table, "wheels"), "url"));
    let file = file.unwrap_or(&Value::Null);
    entry.package.checksum = text_field(file, "hash").and_then(parse_known_checksum);
    entry.package.source = match text_field(source, "git") {
        Some(address) => source_address_with_commit(address),
        None => text_field(file, "url")
            .or_else(|| text_field(source, "url"))
            .or_else(|| text_field(source, "registry"))
            .map(str::to_owned),
    };
}
