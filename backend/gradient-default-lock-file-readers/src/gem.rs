/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use gradient_lockfile_reader::LockFileReadResult;
use gradient_lockfile_reader::address::source_address;
use gradient_lockfile_reader::checksum::format_checksum;
use gradient_lockfile_reader::package_list::{
    Dependency, LockFileEntry, PackageEntryPositions, PackageOrigin, build_package_list,
};
use gradient_lockfile_reader::text_document_fields::numbered_lines;

const PACKAGE_MANAGER: &str = "bundler";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Packages,
    OwnPackages,
    Checksums,
    Ignored,
}

pub(super) fn parse_gemfile_lock(text: &str) -> Result<LockFileReadResult, String> {
    let mut entries: Vec<LockFileEntry> = Vec::new();
    let mut required: Vec<(usize, &str)> = Vec::new();
    let mut checksums: HashMap<(&str, &str), Option<String>> = HashMap::new();
    let mut unread_lines = Vec::new();
    let mut by_name = PackageEntryPositions::default();
    let mut section = None;
    let mut address = None;
    let mut source = None;
    let mut has_package = false;
    for (number, line) in numbered_lines(text) {
        let content = line.trim_start();
        let depth = line.len() - content.len();
        if content.is_empty() {
            continue;
        }
        if depth == 0 {
            (address, source, has_package) = (None, None, false);
            section = Some(match content.trim_end() {
                "GEM" | "GIT" | "PLUGIN SOURCE" => Section::Packages,
                "PATH" => Section::OwnPackages,
                "CHECKSUMS" => Section::Checksums,
                "PLATFORMS" | "DEPENDENCIES" | "RUBY VERSION" | "RUBY ABIS" | "BUNDLED WITH"
                | "CONTENT ADDRESSES" | "OVERRIDES" => Section::Ignored,
                _ => {
                    unread_lines.push(number);
                    Section::Ignored
                }
            });
            continue;
        }
        match section {
            Some(Section::Ignored) => continue,
            None => {
                unread_lines.push(number);
                continue;
            }
            Some(Section::Checksums) => {
                let sha256 = read_name_and_version(content).map(|gem| {
                    (
                        gem,
                        content.rsplit_once("sha256=").map(|(_, digest)| digest),
                    )
                });
                match sha256 {
                    Some((gem, digest)) => {
                        let digest = digest.and_then(|digest| format_checksum("sha256", digest));
                        checksums.insert(gem, digest);
                    }
                    None => unread_lines.push(number),
                }
                continue;
            }
            Some(Section::Packages | Section::OwnPackages) => {}
        }
        match (depth, read_name_and_version(content)) {
            (2 | 3, _) => {
                if let Some(remote) = content.strip_prefix("remote: ") {
                    address = Some(remote.trim());
                    source = address.map(str::to_owned);
                } else if let Some(commit) = content.strip_prefix("revision: ") {
                    source = address.and_then(|address| source_address(address, commit.trim()));
                }
            }
            (4 | 5, Some((name, version))) => {
                let version = version.split('-').next().unwrap_or(version);
                let mut entry = LockFileEntry::new("gem", name, version);
                entry.package.source.clone_from(&source);
                if section == Some(Section::OwnPackages) {
                    entry.origin = PackageOrigin::OwnRepository;
                }
                by_name.insert(name.to_owned(), version, entries.len());
                entries.push(entry);
                has_package = true;
            }
            (6.., _) if has_package => {
                let name = content.split([' ', '!']).next().unwrap_or(content);
                required.push((entries.len() - 1, name));
            }
            _ => {
                unread_lines.push(number);
                has_package = false;
            }
        }
    }
    for entry in &mut entries {
        let key = (entry.package.name.as_str(), entry.package.version.as_str());
        entry.package.checksum = checksums.get(&key).cloned().flatten();
    }
    for (index, name) in required {
        let dependency = by_name.find(name, None);
        let is_missing_package_manager =
            name == PACKAGE_MANAGER && matches!(dependency, Dependency::Name(_));
        entries[index].add_dependency(dependency, is_missing_package_manager);
    }
    build_package_list(entries, unread_lines, true)
}

fn read_name_and_version(text: &str) -> Option<(&str, &str)> {
    let (name, rest) = text.split_once(" (")?;
    let (version, _) = rest.split_once(')')?;
    (!name.is_empty() && !version.is_empty()).then_some((name, version))
}
