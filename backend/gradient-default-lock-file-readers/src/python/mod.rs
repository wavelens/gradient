/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub(super) mod poetry;
pub(super) mod requirements;
pub(super) mod uv;

use serde_json::Value;

use gradient_lockfile_reader::text_document_fields::text_field;

const SOURCE_ARCHIVE_ENDINGS: [&str; 5] = [".tar.gz", ".zip", ".tar.bz2", ".tar.xz", ".tgz"];

fn normalize_package_name(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    for part in name.split(['-', '_', '.']).filter(|part| !part.is_empty()) {
        if !normalized.is_empty() {
            normalized.push('-');
        }
        normalized.push_str(&part.to_ascii_lowercase());
    }
    normalized
}

fn choose_source_archive_or_single_file<'v>(
    files: &'v [Value],
    name_field: &str,
) -> Option<&'v Value> {
    let is_source_archive = |file: &&Value| {
        text_field(file, name_field).is_some_and(|name| {
            SOURCE_ARCHIVE_ENDINGS
                .iter()
                .any(|ending| name.ends_with(ending))
        })
    };
    match files {
        [file] => Some(file),
        files => files.iter().find(is_source_archive),
    }
}
