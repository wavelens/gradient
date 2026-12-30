/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_lockfile_reader::LockFileReadResult;
use gradient_lockfile_reader::package_list::{LockFileEntry, build_package_list};
use gradient_lockfile_reader::text_document_fields::numbered_lines;

#[derive(Clone, Copy)]
pub(super) struct GoModuleEntry<'t> {
    pub name: &'t str,
    pub version: &'t str,
    pub checksum: Option<&'t str>,
    pub local_folder: Option<&'t str>,
}

impl GoModuleEntry<'_> {
    pub fn into_entry(self) -> LockFileEntry {
        let mut entry = LockFileEntry::new("golang", self.name, self.version);
        entry.package.checksum = self.checksum.map(str::to_owned);
        entry.package.source = self.local_folder.map(str::to_owned);
        entry
    }
}

pub(super) fn is_local_path(name: &str) -> bool {
    name.starts_with(['.', '/'])
}

pub(super) fn parse_modules_txt(text: &str) -> Result<LockFileReadResult, String> {
    let mut entries = Vec::new();
    let mut unread_lines = Vec::new();
    let mut module_without_packages = None;
    let mut is_inside_module = false;
    for (number, line) in numbered_lines(text) {
        if line.trim().is_empty() || line.starts_with("## ") {
            continue;
        }
        let Some(module) = line.strip_prefix("# ") else {
            if line.contains(char::is_whitespace) || !is_inside_module {
                unread_lines.push(number);
            } else {
                let module = module_without_packages.take();
                entries.extend(module.map(GoModuleEntry::into_entry));
            }
            continue;
        };
        let words: Vec<&str> = module.splitn(6, ' ').collect();
        let (name, version, local_folder) = match words[..] {
            [_, "=>", _] | [_, "=>", _, _] => {
                is_inside_module = false;
                continue;
            }
            [_, _, "=>", name, version] | [name, version] => (name, version, None),
            [name, version, "=>", folder] => (name, version, Some(folder)),
            _ => {
                is_inside_module = false;
                unread_lines.push(number);
                continue;
            }
        };
        is_inside_module = true;
        module_without_packages = Some(GoModuleEntry {
            name,
            version,
            checksum: None,
            local_folder,
        });
    }
    build_package_list(entries, unread_lines, false)
}

pub(super) fn parse_go_sum(text: &str) -> Result<LockFileReadResult, String> {
    let mut entries = Vec::new();
    let mut unread_lines = Vec::new();
    for (number, line) in numbered_lines(text) {
        let words: Vec<&str> = line.split_whitespace().take(4).collect();
        match words[..] {
            [] => {}
            [_, version, _] if version.ends_with("/go.mod") => {}
            [name, version, checksum] => {
                let checksum = Some(checksum).filter(|checksum| checksum.starts_with("h1:"));
                entries.push(
                    GoModuleEntry {
                        name,
                        version,
                        checksum,
                        local_folder: None,
                    }
                    .into_entry(),
                );
            }
            _ => unread_lines.push(number),
        }
    }
    build_package_list(entries, unread_lines, false)
}
