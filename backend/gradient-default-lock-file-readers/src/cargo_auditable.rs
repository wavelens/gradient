/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_lockfile_reader::LockFileReadResult;
use serde_json::Value;

use gradient_lockfile_reader::package_list::{
    Dependency, LockFileEntry, PackageOrigin, build_package_list,
};
use gradient_lockfile_reader::text_document_fields::{
    is_true, list_field, parse_json, require_package_list, text_field,
};

const CRATES_IO_INDEX: &str = "registry+https://github.com/rust-lang/crates.io-index";

pub(super) fn parse_auditable_list(text: &str) -> Result<LockFileReadResult, String> {
    let list = parse_json(text)?;
    require_package_list(&list, "packages", Value::is_array, &[])?;
    let packages = list_field(&list, "packages");
    let mut entries = Vec::with_capacity(packages.len());
    for package in packages {
        let name = text_field(package, "name")
            .ok_or("the list in the program has a package without a name")?;
        let version = text_field(package, "version").unwrap_or_default();
        let mut entry = LockFileEntry::new("cargo", name, version);
        let source = text_field(package, "source");
        if source == Some("local") || is_true(package, "root") {
            entry.origin = PackageOrigin::OwnRepository;
        } else if source == Some("crates.io") {
            entry.package.source = Some(CRATES_IO_INDEX.to_owned());
        }
        for index in list_field(package, "dependencies") {
            let position = index
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .filter(|index| *index < packages.len())
                .ok_or_else(|| {
                    let index: String = index.to_string().chars().take(20).collect();
                    format!("the list in the program has no package with number {index}")
                })?;
            entry.dependencies.push(Dependency::Entry(position));
        }
        entries.push(entry);
    }
    build_package_list(entries, Vec::new(), true)
}
