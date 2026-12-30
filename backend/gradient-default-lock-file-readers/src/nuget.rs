/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use serde_json::Value;

use gradient_lockfile_reader::LockFileReadResult;
use gradient_lockfile_reader::package_list::{
    Dependency, LockFileEntry, PackageOrigin, build_package_list,
};
use gradient_lockfile_reader::text_document_fields::{
    parse_json, require_package_list, table_field, text_field, unsupported_version,
};

pub(super) fn parse_packages_lock(text: &str) -> Result<LockFileReadResult, String> {
    let lock = parse_json(text)?;
    let version = lock.get("version");
    if !matches!(version.and_then(Value::as_u64), Some(1 | 2)) {
        return Err(unsupported_version(version));
    }
    require_package_list(&lock, "dependencies", Value::is_object, &[])?;
    let mut entries = Vec::new();
    let mut frameworks_and_tables = Vec::new();
    let mut positions: HashMap<(&str, String), usize> = HashMap::new();
    for (framework, packages) in table_field(&lock, "dependencies") {
        for (name, table) in packages.as_object().into_iter().flatten() {
            let version = text_field(table, "resolved").unwrap_or_default();
            let mut entry = LockFileEntry::new("nuget", name, version);
            if text_field(table, "type") == Some("Project") {
                entry.origin = PackageOrigin::OwnRepository;
            }
            positions.insert((framework, name.to_lowercase()), entries.len());
            entries.push(entry);
            frameworks_and_tables.push((framework, table));
        }
    }
    for (entry, (framework, table)) in entries.iter_mut().zip(frameworks_and_tables) {
        let without_platform = framework.split('/').next().unwrap_or(framework);
        for (name, _) in table_field(table, "dependencies") {
            let lowercase = name.to_lowercase();
            let position = positions
                .get(&(framework, lowercase.clone()))
                .or_else(|| positions.get(&(without_platform, lowercase)));
            entry.dependencies.push(position.map_or_else(
                || Dependency::Name(name.to_owned()),
                |position| Dependency::Entry(*position),
            ));
        }
    }
    build_package_list(entries, Vec::new(), true)
}
