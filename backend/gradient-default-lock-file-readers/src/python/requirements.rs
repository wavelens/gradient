/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::SOURCE_ARCHIVE_ENDINGS;
use gradient_lockfile_reader::LockFileReadResult;
use gradient_lockfile_reader::address::source_address;
use gradient_lockfile_reader::checksum::parse_known_checksum;
use gradient_lockfile_reader::package_list::{LockFileEntry, build_package_list};
use gradient_lockfile_reader::text_document_fields::numbered_lines;

const IGNORED_OPTIONS: [&str; 16] = [
    "-c",
    "--constraint",
    "-i",
    "--index-url",
    "--extra-index-url",
    "--no-index",
    "-f",
    "--find-links",
    "--no-binary",
    "--only-binary",
    "--prefer-binary",
    "--pre",
    "--require-hashes",
    "--trusted-host",
    "--use-feature",
    "--config-settings",
];

pub fn parse_requirements(text: &str) -> Result<LockFileReadResult, String> {
    let mut entries = Vec::new();
    let mut unread_lines = Vec::new();
    for (number, line) in join_lines_remove_comments(text) {
        match read_requirement(&line) {
            RequirementLine::Package(entry) => entries.push(*entry),
            RequirementLine::Ignored => {}
            RequirementLine::Unknown => unread_lines.push(number),
        }
    }
    build_package_list(entries, unread_lines, false)
}

enum RequirementLine {
    Package(Box<LockFileEntry>),
    Ignored,
    Unknown,
}

fn join_lines_remove_comments(text: &str) -> Vec<(u32, String)> {
    let mut joined: Vec<(u32, String)> = Vec::new();
    let mut is_continued = false;
    for (number, line) in numbered_lines(text) {
        let is_comment = line.trim_start().starts_with('#');
        let line = match line.find(" #") {
            _ if is_comment => "",
            Some(comment) => &line[..comment],
            None => line,
        };
        let continued = line.strip_suffix('\\');
        let content = continued.unwrap_or(line);
        match joined.last_mut() {
            Some((_, last)) if is_continued => last.push_str(content),
            _ => joined.push((number, content.to_owned())),
        }
        is_continued = continued.is_some();
    }
    joined
}

fn read_requirement(line: &str) -> RequirementLine {
    let mut words = line.split_whitespace();
    let Some(first) = words.next() else {
        return RequirementLine::Ignored;
    };
    let option = first.split('=').next().unwrap_or(first);
    if IGNORED_OPTIONS.contains(&option) {
        return RequirementLine::Ignored;
    }
    let entry = match option {
        "-e" | "--editable" => {
            let address = first.split_once('=').map(|(_, address)| address);
            let address = address.or_else(|| words.next()).unwrap_or_default();
            if address.starts_with('.') {
                return RequirementLine::Ignored;
            }
            read_editable_address(address)
        }
        option if option.starts_with('-') => None,
        _ => read_named_requirement(line),
    };
    entry.map_or(RequirementLine::Unknown, |entry| {
        RequirementLine::Package(Box::new(entry))
    })
}

fn read_editable_address(address: &str) -> Option<LockFileEntry> {
    let (address, fragment) = address.split_once('#')?;
    let name = fragment
        .split('&')
        .find_map(|field| field.strip_prefix("egg="))?;
    let (name, _) = split_python_name(name)?;
    let mut entry = LockFileEntry::new("pypi", name, "");
    entry.package.source = Some(set_fixed_commit(address));
    Some(entry)
}

fn set_fixed_commit(address: &str) -> String {
    address
        .rsplit_once('@')
        .filter(|(_, commit)| address.starts_with("git") && !commit.contains('/'))
        .and_then(|(repository, commit)| source_address(repository, commit))
        .unwrap_or_else(|| address.to_owned())
}

fn read_named_requirement(line: &str) -> Option<LockFileEntry> {
    let options_start = line.find(" --").unwrap_or(line.len());
    let (requirement, options) = line.split_at(options_start);
    let (name, rest) = split_python_name(requirement.trim())?;
    let rest = rest.trim_start();
    let rest = match rest.strip_prefix('[') {
        Some(extras) => extras.split_once(']')?.1.trim_start(),
        None => rest,
    };
    let mut entry = LockFileEntry::new("pypi", name, "");
    if let Some(address) = rest.strip_prefix('@') {
        let address = address.split_whitespace().next()?;
        let address = address.split('#').next().unwrap_or(address);
        entry.package.source = Some(set_fixed_commit(address));
    } else {
        let range = rest.split(';').next().unwrap_or(rest).trim();
        let range = range.trim_start_matches('(').trim_end_matches(')').trim();
        if !range.is_empty() && !range.starts_with(['=', '<', '>', '!', '~']) {
            return None;
        }
        if let Some(version) = range.strip_prefix("==") {
            let version = version.trim_start_matches('=').trim();
            if !version.contains([',', '*', ' ']) {
                version.clone_into(&mut entry.package.version);
            }
        }
    }
    let mut checksums = options
        .split_whitespace()
        .filter_map(|option| option.strip_prefix("--hash="));
    if let (Some(checksum), None) = (checksums.next(), checksums.next()) {
        entry.package.checksum = parse_known_checksum(checksum);
    }
    Some(entry)
}

fn split_python_name(text: &str) -> Option<(&str, &str)> {
    let is_name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    let (name, rest) = text.split_at(text.find(|c| !is_name(c)).unwrap_or(text.len()));
    let is_path_or_address = rest.starts_with(['/', ':'])
        || name.ends_with(".whl")
        || SOURCE_ARCHIVE_ENDINGS
            .iter()
            .any(|ending| name.ends_with(ending));
    (name.starts_with(|c: char| c.is_ascii_alphanumeric()) && !is_path_or_address)
        .then_some((name, rest))
}
