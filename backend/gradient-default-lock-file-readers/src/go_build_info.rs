/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::go::{GoModuleEntry, is_local_path};
use gradient_lockfile_reader::LockFileReadResult;
use gradient_lockfile_reader::package_list::build_package_list;
use gradient_lockfile_reader::text_document_fields::numbered_lines;

const VERSION_OF_OWN_MODULE: &str = "(devel)";

pub(super) fn parse_build_info(text: &str) -> Result<LockFileReadResult, String> {
    let mut modules: Vec<GoModuleEntry<'_>> = Vec::new();
    let mut unread_lines = Vec::new();
    let mut is_after_module = false;
    for (number, line) in numbered_lines(text) {
        if line.trim().is_empty() {
            continue;
        }
        let line = line.strip_prefix('\t').unwrap_or(line);
        let fields: Vec<&str> = line.splitn(5, '\t').collect();
        let module = match fields[..] {
            [_, name, version] => Some((name, version, None)),
            [_, name, version, checksum] => Some((name, version, Some(checksum))),
            _ => None,
        };
        let module =
            module
                .filter(|(name, _, _)| !name.is_empty())
                .map(|(name, version, checksum)| GoModuleEntry {
                    name,
                    version,
                    checksum: checksum.filter(|checksum| checksum.starts_with("h1:")),
                    local_folder: None,
                });
        match (fields[0], module) {
            ("path" | "mod" | "build", _) => {}
            ("dep", Some(module)) => {
                modules.push(module);
                is_after_module = true;
            }
            ("=>", Some(replacement)) if is_after_module => {
                if let Some(replaced) = modules.last_mut() {
                    if is_local_path(replacement.name) {
                        replaced.checksum = None;
                        replaced.local_folder = Some(replacement.name);
                    } else {
                        *replaced = replacement;
                    }
                }
                is_after_module = false;
            }
            _ => {
                unread_lines.push(number);
                is_after_module = false;
            }
        }
    }
    let entries = modules
        .into_iter()
        .filter(|module| module.version != VERSION_OF_OWN_MODULE)
        .map(GoModuleEntry::into_entry)
        .collect();
    build_package_list(entries, unread_lines, false)
}
