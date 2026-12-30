/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::borrow::Cow;
use std::collections::HashMap;

use serde_json::Value;

use gradient_lockfile_reader::LockFileReadResult;
use gradient_lockfile_reader::address::source_address_with_commit;
use gradient_lockfile_reader::checksum::{format_checksum, integrity_to_hex};
use gradient_lockfile_reader::package_list::{
    Dependency, LockFileEntry, PackageEntryPositions, PackageOrigin, build_package_list,
};
use gradient_lockfile_reader::text_document_fields::{
    is_true, lines_of_keys, numbered_lines, parse_yaml, table_field, text_field,
};

const BERRY_METADATA: &str = "__metadata";
const MAX_SHORT_YAML_KEY_LENGTH: usize = 1024;
const OWN_FOLDER_PREFIXES: [&str; 4] = ["workspace:", "portal:", "link:", "file:"];
const PACKAGE_ARCHIVE_SUFFIXES: [&str; 2] = [".tgz", ".tar.gz"];
const TWO_PART_GIT_HOSTS: [&str; 4] =
    ["github.com", "gitlab.com", "bitbucket.com", "bitbucket.org"];
const IGNORED_FIELDS: [&str; 6] = [
    "name",
    "permissions",
    "prebuiltVariants",
    "registry",
    "resolution",
    "uid",
];

pub(super) fn parse_yarn_lock(text: &str) -> Result<LockFileReadResult, String> {
    if text.lines().any(|line| line.starts_with(BERRY_METADATA)) {
        parse_berry_lock(text)
    } else {
        parse_classic_lock(text)
    }
}

pub(super) fn split_package_spec(text: &str) -> Option<(&str, &str)> {
    let name_start = usize::from(text.starts_with('@'));
    let at = text.get(name_start..)?.find('@')? + name_start;
    Some((&text[..at], &text[at + 1..])).filter(|(name, _)| name.len() > name_start)
}

fn is_repo_folder_address(address: &str) -> bool {
    let is_archive = address
        .split("::")
        .next()
        .and_then(|address| address.split('#').next())
        .is_some_and(|path| {
            PACKAGE_ARCHIVE_SUFFIXES
                .iter()
                .any(|suffix| path.ends_with(suffix))
        });
    !(is_archive && address.starts_with("file:"))
        && OWN_FOLDER_PREFIXES
            .iter()
            .any(|prefix| address.starts_with(prefix))
}

fn is_git_repository_address(address: &str) -> bool {
    if address.starts_with("git") || address.starts_with("ssh://") || address.ends_with(".git") {
        return true;
    }
    let parts: Vec<&str> = address.split('/').collect();
    match parts[..] {
        ["https:" | "http:", "", host, owner, repository] => {
            TWO_PART_GIT_HOSTS.contains(&host) && !owner.is_empty() && !repository.is_empty()
        }
        _ => false,
    }
}

#[derive(Default)]
struct YarnEntryIndex {
    entries: Vec<LockFileEntry>,
    ranges: Vec<Vec<String>>,
    requested: Vec<Vec<(String, String, bool)>>,
    by_range: HashMap<String, Option<usize>>,
    by_name: PackageEntryPositions,
}

impl YarnEntryIndex {
    fn add(&mut self, entry: LockFileEntry, ranges: Vec<String>) {
        self.entries.push(entry);
        self.ranges.push(ranges);
        self.requested.push(Vec::new());
    }

    fn request(&mut self, name: &str, range: &str, is_optional: bool) {
        if let Some(requested) = self.requested.last_mut() {
            requested.push((name.to_owned(), range.to_owned(), is_optional));
        }
    }

    fn find(&self, name: &str, range: &str) -> Dependency {
        [format!("{name}@{range}"), format!("{name}@npm:{range}")]
            .iter()
            .find_map(|key| self.by_range.get(key).copied().flatten())
            .map_or_else(|| self.by_name.find(name, None), Dependency::Entry)
    }

    fn into_result(mut self, unread_lines: Vec<u32>) -> Result<LockFileReadResult, String> {
        for (index, (entry, ranges)) in self.entries.iter().zip(&self.ranges).enumerate() {
            let (name, version) = (&entry.package.name, &entry.package.version);
            self.by_name.insert(name.clone(), version, index);
            for range in ranges {
                if let Some((alias, _)) = split_package_spec(range) {
                    self.by_name.insert(alias.to_owned(), version, index);
                }
                let range = range.split("::locator=").next().unwrap_or(range);
                self.by_range
                    .entry(range.to_owned())
                    .and_modify(|known| *known = known.filter(|known| *known == index))
                    .or_insert(Some(index));
            }
        }
        for (index, requested) in std::mem::take(&mut self.requested).into_iter().enumerate() {
            for (name, range, is_optional) in requested {
                let dependency = self.find(&name, &range);
                self.entries[index].add_dependency(dependency, is_optional);
            }
        }
        build_package_list(self.entries, unread_lines, true)
    }
}

#[derive(Clone, Copy)]
enum Section {
    Ignored,
    Dependencies { is_optional: bool },
}

fn parse_classic_lock(text: &str) -> Result<LockFileReadResult, String> {
    let mut found = YarnEntryIndex::default();
    let mut unread_lines = Vec::new();
    let mut is_inside_entry = false;
    let mut section = Section::Ignored;
    for (number, line) in numbered_lines(text) {
        let content = line.trim_start_matches(' ');
        if content.trim().is_empty() || content.starts_with('#') {
            continue;
        }
        let was_read = match line.len() - content.len() {
            0 => {
                let entry = read_classic_header(content);
                is_inside_entry = entry.is_some();
                section = Section::Ignored;
                if let Some((entry, ranges)) = entry {
                    found.add(entry, ranges);
                }
                is_inside_entry
            }
            2 if is_inside_entry => {
                section = Section::Ignored;
                if let Some(name) = content.trim_end().strip_suffix(':') {
                    if let "dependencies" | "optionalDependencies" = name {
                        section = Section::Dependencies {
                            is_optional: name == "optionalDependencies",
                        };
                    }
                    !matches!(section, Section::Ignored) || IGNORED_FIELDS.contains(&name)
                } else {
                    found
                        .entries
                        .last_mut()
                        .is_some_and(|entry| read_classic_field(entry, content))
                }
            }
            4.. if is_inside_entry => match (section, read_name_and_value(content)) {
                (Section::Ignored, _) => true,
                (Section::Dependencies { is_optional }, Some((name, range))) => {
                    found.request(name, range, is_optional);
                    true
                }
                _ => false,
            },
            _ => false,
        };
        if !was_read {
            unread_lines.push(number);
        }
    }
    found.into_result(unread_lines)
}

fn read_classic_header(line: &str) -> Option<(LockFileEntry, Vec<String>)> {
    let mut rest = line.trim_end().strip_suffix(':')?;
    let mut ranges = Vec::new();
    loop {
        let (range, after) = take_word(rest)?;
        ranges.push(range.to_owned());
        match after.trim_start().strip_prefix(',') {
            Some(after) => rest = after.trim_start(),
            None if after.trim().is_empty() => break,
            None => return None,
        }
    }
    let (alias, range) = split_package_spec(ranges.first()?)?;
    let real_name = range
        .strip_prefix("npm:")
        .and_then(split_package_spec)
        .map_or(alias, |(name, _)| name);
    let mut entry = LockFileEntry::new("npm", real_name, "");
    if is_repo_folder_address(range) {
        entry.origin = PackageOrigin::OwnRepository;
    }
    Some((entry, ranges))
}

fn read_classic_field(entry: &mut LockFileEntry, line: &str) -> bool {
    let Some((name, value)) = read_name_and_value(line) else {
        return false;
    };
    let package = &mut entry.package;
    match name {
        "version" => value.clone_into(&mut package.version),
        "resolved" => {
            let (address, fragment) = value.split_once('#').unwrap_or((value, ""));
            if is_git_repository_address(address) {
                package.source = source_address_with_commit(value);
            } else {
                package.source = Some(address.to_owned());
                package.checksum = package
                    .checksum
                    .take()
                    .or_else(|| format_checksum("sha1", fragment));
            }
        }
        "integrity" => {
            package.checksum = integrity_to_hex(value).or_else(|| package.checksum.take());
        }
        name => return IGNORED_FIELDS.contains(&name),
    }
    true
}

fn read_name_and_value(line: &str) -> Option<(&str, &str)> {
    let (name, rest) = take_word(line)?;
    let rest = rest.trim();
    let value = match take_word(rest) {
        Some((value, "")) => value,
        _ => rest,
    };
    (!name.is_empty() && !rest.is_empty()).then_some((name, value))
}

fn take_word(text: &str) -> Option<(&str, &str)> {
    if let Some(quoted) = text.strip_prefix('"') {
        return quoted.split_once('"');
    }
    let end = text.find([' ', ',']).unwrap_or(text.len());
    (end > 0).then(|| text.split_at(end))
}

/// YAML can reject keys >1,024 chars without `? ` and lose exact plain number
/// text like `2.0`. Line counts stay. Line numbers in errors stay correct.
fn quote_numbers_and_long_keys(text: &str) -> String {
    let mut rewritten = String::with_capacity(text.len() + text.len() / 8);
    let mut lines = text.lines().peekable();
    let mut is_after_long_key = false;
    while let Some(line) = lines.next() {
        let is_long_key = line.len() > MAX_SHORT_YAML_KEY_LENGTH
            && !line.starts_with([' ', '?'])
            && lines.peek().is_some_and(|next| next.starts_with("  "));
        let key = line.strip_suffix(':').filter(|_| is_long_key);
        if let Some(key) = key {
            rewritten.push_str("? ");
            rewritten.push_str(key);
        } else if is_after_long_key {
            rewritten.push(':');
            rewritten.push_str(&quote_numeric_value(&line[1..]));
        } else {
            rewritten.push_str(&quote_numeric_value(line));
        }
        rewritten.push('\n');
        is_after_long_key = key.is_some();
    }
    rewritten
}

fn quote_numeric_value(line: &str) -> Cow<'_, str> {
    let is_numeric = |value: &str| {
        value.starts_with(|first: char| first.is_ascii_digit() || "+-.".contains(first))
            && value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b':' | b'-')
            })
    };
    match line.rsplit_once(": ") {
        Some((key, value)) if is_numeric(value) => format!("{key}: \"{value}\"").into(),
        _ => line.into(),
    }
}

fn parse_berry_lock(text: &str) -> Result<LockFileReadResult, String> {
    let documents = parse_yaml(&quote_numbers_and_long_keys(text))?;
    if !documents.iter().all(Value::is_object) {
        return Err("the file has no table with packages".to_owned());
    }
    let mut found = YarnEntryIndex::default();
    let mut unread_keys = Vec::new();
    let tables = documents.iter().filter_map(Value::as_object).flatten();
    for (key, fields) in tables {
        if key == BERRY_METADATA {
            continue;
        }
        let resolution = text_field(fields, "resolution").and_then(split_package_spec);
        let Some((name, reference)) = resolution else {
            unread_keys.push(key.as_str());
            continue;
        };
        found.add(
            read_berry_entry(name, reference, fields),
            key.split(", ").map(str::to_owned).collect(),
        );
        let settings = fields.get("dependenciesMeta").unwrap_or(&Value::Null);
        for (field, is_optional_field) in [("dependencies", false), ("optionalDependencies", true)]
        {
            for (name, range) in table_field(fields, field) {
                let is_optional = is_optional_field
                    || settings
                        .get(name)
                        .is_some_and(|settings| is_true(settings, "optional"));
                found.request(name, range.as_str().unwrap_or_default(), is_optional);
            }
        }
    }
    found.into_result(lines_of_keys(text, &unread_keys))
}

fn read_berry_entry(name: &str, reference: &str, fields: &Value) -> LockFileEntry {
    let version = match fields.get("version") {
        Some(Value::String(version)) => version.clone(),
        Some(Value::Number(version)) => version.to_string(),
        _ => String::new(),
    };
    let mut entry = LockFileEntry::new("npm", name, &version);
    if text_field(fields, "linkType") == Some("soft") || is_repo_folder_address(reference) {
        entry.origin = PackageOrigin::OwnRepository;
    }
    entry.package.source = source_address_with_commit(reference).or_else(|| {
        let address = match reference.split_once('#') {
            Some((path, _)) if reference.starts_with("file:") => path,
            _ => reference.split("::").next().unwrap_or(reference),
        };
        let is_address = address.starts_with("http") || address.starts_with("file:");
        is_address.then(|| address.to_owned())
    });
    entry
}
