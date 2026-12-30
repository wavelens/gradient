/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

mod common_rules;
mod compiled_programs;
mod hostile_files;
mod javascript;
mod other_languages;
mod python;

use std::sync::Arc;

use gradient_sbom::{
    LockFilePackage, LockFileParser as _, LockFileReadResult, detect_lockfile_ecosystem,
    license_and_author_from_manifest, read_locked_input_sources,
};
use gradient_sbom_wasm::LimitedWasmLockParser;

macro_rules! fixture {
    ($path:literal) => {
        include_str!(concat!("../../fixtures/", $path))
    };
}
use fixture;

fn built_in_parser(file_name: &str) -> Option<Arc<LimitedWasmLockParser>> {
    detect_lockfile_ecosystem(file_name)?;
    Some(LimitedWasmLockParser::server_readers_wasm().unwrap())
}

fn read(file_name: &str, text: &str) -> LockFileReadResult {
    try_read(file_name, text).unwrap()
}

fn try_read(file_name: &str, text: &str) -> Result<LockFileReadResult, String> {
    let parser = built_in_parser(file_name).unwrap();
    let read = parser.parse(file_name, text.as_bytes());
    read.map_err(|error| error.to_string())
}

fn names_and_versions(read: &LockFileReadResult) -> Vec<String> {
    let mut names: Vec<String> = read
        .packages
        .iter()
        .map(|package| format!("{}@{}", package.name, package.version))
        .collect();
    names.sort();
    names
}

fn package<'r>(read: &'r LockFileReadResult, name_and_version: &str) -> &'r LockFilePackage {
    read.packages
        .iter()
        .find(|package| format!("{}@{}", package.name, package.version) == name_and_version)
        .unwrap_or_else(|| {
            panic!(
                "{name_and_version} is not in {:?}",
                names_and_versions(read)
            )
        })
}
