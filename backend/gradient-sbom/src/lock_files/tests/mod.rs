/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod flake_inputs;
mod lock_files_to_read;
mod manifests;
mod text;
mod vendored_sources;

use super::*;
use crate::input::{LockFilePackage, LockFileReadResult};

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
