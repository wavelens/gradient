/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use super::{LockFileParser, LockFileReadError};
use crate::input::LockFileReadResult;
use gradient_lockfile_reader::LockFileReadResult as ReadPackages;
use gradient_lockfile_reader::checksum::checksum_to_algorithm_hex;
use gradient_lockfile_reader::package_list::{
    Dependency, LockFileEntry, PackageEntryPositions, build_package_list,
};
use gradient_lockfile_reader::text_document_fields::numbered_lines;
use gradient_lockfile_reader::{LockFilePackage, parse_lock_file_bytes};

pub(super) const MAX_COLUMNS_AND_COMMENT_PREFIXES: usize = 100;
pub(super) const VERSION_RANGE_CHARS: &[char] =
    &['<', '>', '=', '~', '^', '!', '*', '(', ')', '[', ']'];
const TABLE_HEADER_SEPARATOR_CHARS: &[char] = &['-', '=', '+', ':', '|', ' ', '\t'];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnSeparator {
    Whitespace,
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockColumn {
    Name,
    Version,
    NameAndVersion { separator: String },
    License,
    Creator,
    Source,
    Checksum,
    Ignore,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextLockFile {
    pub separator: ColumnSeparator,
    pub columns: Vec<LockColumn>,
    #[serde(default)]
    pub comment_prefixes: Vec<String>,
    #[serde(default)]
    pub dependency_line_prefix: Option<String>,
    #[serde(default)]
    pub ecosystem: Option<String>,
    #[serde(default)]
    pub without_versions: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TextLockLine<'l> {
    Empty,
    Dependencies(&'l str),
    Package(Vec<Cow<'l, str>>),
}

impl LockFileParser for TextLockFile {
    fn parse(
        &self,
        _file_name: &str,
        bytes: &[u8],
    ) -> Result<LockFileReadResult, LockFileReadError> {
        self.validate_settings()?;
        let mut result = parse_lock_file_bytes(bytes, |text| self.parse_lines(text))?;
        result.has_no_versions = self.without_versions;
        Ok(result.into())
    }
}

impl TextLockFile {
    fn validate_settings(&self) -> Result<(), String> {
        let has = |wanted: LockColumn| {
            self.columns.iter().any(|column| {
                *column == wanted || matches!(column, LockColumn::NameAndVersion { .. })
            })
        };
        let error = if !has(LockColumn::Name) {
            "Choose which column is the name."
        } else if !has(LockColumn::Version) && !self.without_versions {
            "Choose which column is the version."
        } else if self.separator == ColumnSeparator::Text(String::new()) {
            "Enter the text to separate columns."
        } else if self.joined_separators().any(str::is_empty) {
            "Enter the text between the name and version."
        } else if self.columns.len() + self.comment_prefixes.len()
            > MAX_COLUMNS_AND_COMMENT_PREFIXES
        {
            "Use at most 100 columns and comment prefixes."
        } else {
            return Ok(());
        };
        Err(error.to_owned())
    }

    fn joined_separators(&self) -> impl Iterator<Item = &str> {
        self.columns.iter().filter_map(|column| match column {
            LockColumn::NameAndVersion { separator } => Some(separator.as_str()),
            _ => None,
        })
    }

    fn parse_lines(&self, text: &str) -> Result<ReadPackages, String> {
        let mut entries: Vec<LockFileEntry> = Vec::new();
        let mut unread_lines = Vec::new();
        let mut dependency_lines = Vec::new();
        let mut can_be_title = true;
        let mut package_above = None;
        for (number, line) in numbered_lines(text) {
            match self.parse_line(line) {
                TextLockLine::Empty => {
                    let comment = line.trim();
                    let prefix = longest_prefix(&self.comment_prefixes, comment);
                    can_be_title = can_be_title
                        && !self.is_header_row(
                            &self.separator.split_quoted_cells(&comment[prefix..]),
                            false,
                        );
                }
                TextLockLine::Dependencies(names) => match package_above {
                    Some(position) => dependency_lines.push((position, names)),
                    None => unread_lines.push(number),
                },
                TextLockLine::Package(cells) => {
                    package_above = None;
                    if self.is_header_row(&cells, can_be_title) {
                        can_be_title = false;
                        continue;
                    }
                    let entry = self.entry_from_cells(cells).filter(|entry| {
                        let version = &entry.package.version;
                        !can_be_title || version.is_empty() || has_ascii_digit(version)
                    });
                    match entry {
                        Some(entry) => {
                            can_be_title &= entry.package.version.is_empty();
                            package_above = Some(entries.len());
                            entries.push(entry);
                        }
                        None => unread_lines.push(number),
                    }
                }
            }
        }

        let mut positions = PackageEntryPositions::default();
        for (position, entry) in entries.iter().enumerate() {
            let package = &entry.package;
            positions.insert(package.name.clone(), &package.version, position);
        }
        let records_dependencies = !dependency_lines.is_empty() && unread_lines.is_empty();
        for (position, names) in dependency_lines {
            let found = self.dependencies_from_line(names, &positions);
            entries[position].dependencies.extend(found);
        }
        build_package_list(entries, unread_lines, records_dependencies)
    }

    pub(super) fn parse_line<'l>(&self, line: &'l str) -> TextLockLine<'l> {
        let trimmed = line.trim();
        let comment = longest_prefix(&self.comment_prefixes, trimmed);
        if let Some(prefix) = self.dependency_line_prefix.as_deref()
            && !prefix.is_empty()
            && prefix.len() >= comment
        {
            let names = match prefix.trim() {
                "" => line.strip_prefix(prefix),
                text => trimmed.strip_prefix(text),
            };
            if let Some(names) = names.filter(|names| !names.trim().is_empty()) {
                let names = strip_trailing_comment(names, &self.comment_prefixes);
                return TextLockLine::Dependencies(names.trim());
            }
        }
        let line = strip_trailing_comment(line, &self.comment_prefixes);
        if line.trim().is_empty() || is_table_header_separator(line) {
            return TextLockLine::Empty;
        }
        TextLockLine::Package(self.separator.split_quoted_cells(line))
    }

    fn is_header_row(&self, cells: &[Cow<'_, str>], can_be_title: bool) -> bool {
        let cell_of = |is_wanted: fn(&LockColumn) -> bool| {
            let position = self.columns.iter().position(is_wanted);
            position.and_then(|position| cells.get(position))
        };
        let name = cell_of(|column| {
            matches!(column, LockColumn::Name | LockColumn::NameAndVersion { .. })
        });
        let has_version_column = self.columns.contains(&LockColumn::Version);
        let version = cell_of(|column| *column == LockColumn::Version);
        let is_version_word =
            version.is_some_and(|cell| column_from_header(cell) == Some(LockColumn::Version));
        name.is_some_and(|cell| column_from_header(cell) == Some(LockColumn::Name))
            && (is_version_word
                || can_be_title
                    && version.map_or(!has_version_column, |cell| {
                        !cell.is_empty() && !has_ascii_digit(cell)
                    }))
    }

    pub(super) fn entry_from_cells(&self, mut cells: Vec<Cow<'_, str>>) -> Option<LockFileEntry> {
        let column_count = self.columns.len();
        while cells.len() > column_count && cells.last().is_some_and(|cell| cell.is_empty()) {
            cells.pop();
        }
        if cells.len() > column_count {
            let takes_remaining_cells = matches!(
                self.columns.last()?,
                LockColumn::License | LockColumn::Creator | LockColumn::Ignore
            );
            if !takes_remaining_cells {
                return None;
            }
            let separator = match &self.separator {
                ColumnSeparator::Whitespace => " ",
                ColumnSeparator::Text(separator) => separator,
            };
            let last = cells.split_off(column_count - 1).join(separator);
            cells.push(last.into());
        }

        let mut package = LockFilePackage {
            ecosystem: self.ecosystem.clone().filter(|name| !name.is_empty()),
            ..Default::default()
        };
        let mut has_version = self.without_versions;
        let mut version_needs_digit = false;
        for (column, cell) in self.columns.iter().zip(&cells) {
            let cell = if cell == "-" { "" } else { cell.as_ref() };
            let filled = || Some(cell.to_owned()).filter(|cell| !cell.is_empty());
            match column {
                LockColumn::Name => cell.clone_into(&mut package.name),
                LockColumn::Version => {
                    cell.clone_into(&mut package.version);
                    has_version = true;
                    version_needs_digit = self.separator == ColumnSeparator::Whitespace;
                }
                LockColumn::NameAndVersion { separator } => {
                    let parts = split_package_version(cell, separator);
                    let (name, version) = parts.unwrap_or((cell, ""));
                    name.trim().clone_into(&mut package.name);
                    version.trim().clone_into(&mut package.version);
                    has_version |= parts.is_some();
                }
                LockColumn::License => package.license = filled(),
                LockColumn::Creator => package.author = filled(),
                LockColumn::Source => package.source = filled(),
                LockColumn::Checksum => package.checksum = checksum_to_algorithm_hex(cell),
                LockColumn::Ignore => {}
            }
        }
        let is_version_missing_digit = version_needs_digit
            && !package.version.is_empty()
            && !has_ascii_digit(&package.version);
        let is_entry = has_version
            && !is_version_missing_digit
            && is_package_entry(&package.name, &package.version);
        is_entry.then(|| LockFileEntry {
            package,
            ..Default::default()
        })
    }

    fn dependencies_from_line(
        &self,
        line: &str,
        positions: &PackageEntryPositions,
    ) -> Vec<Dependency> {
        let is_known = |name: &str| positions.versions_with_positions(name).is_some();
        let known_name_and_version = |text: &str| {
            let at_separator = self
                .joined_separators()
                .chain(["@"])
                .filter_map(|separator| split_package_version(text, separator));
            let at_range = text
                .find(VERSION_RANGE_CHARS)
                .map(|start| text.split_at(start));
            at_separator
                .chain(at_range)
                .find(|(name, _)| is_known(name))
                .map(|(name, version)| (name.to_owned(), version_without_range(version)))
        };

        let mut dependencies = Vec::new();
        for part in line.split(',') {
            let mut found: Vec<(String, Option<String>)> = Vec::new();
            for cell in self.separator.split_quoted_cells(part) {
                if is_known(&cell) {
                    found.push((cell.into_owned(), None));
                    continue;
                }
                for word in cell.split_whitespace() {
                    if !word.contains(char::is_alphanumeric) && !is_version_or_range(word) {
                        continue;
                    }
                    match found.last_mut() {
                        Some((_, version)) if !is_known(word) && is_version_or_range(word) => {
                            *version = version.take().or_else(|| version_without_range(word));
                        }
                        _ if is_known(word) => found.push((word.to_owned(), None)),
                        _ => found.push(
                            known_name_and_version(word).unwrap_or_else(|| (word.to_owned(), None)),
                        ),
                    }
                }
            }
            dependencies.extend(found.into_iter().map(|(name, version)| {
                let versions = positions.versions_with_positions(&name);
                if versions.is_some_and(|versions| versions.len() > 1) {
                    positions.find(&name, version.as_deref())
                } else {
                    Dependency::Name(name)
                }
            }));
        }
        dependencies
    }
}

impl ColumnSeparator {
    pub(super) fn split_quoted_cells<'l>(&self, line: &'l str) -> Vec<Cow<'l, str>> {
        let mut cells = Vec::new();
        let mut rest = Some(line);
        while let Some(text) = rest {
            let text = self.trim(text);
            if text.is_empty() && *self == Self::Whitespace {
                break;
            }
            let (cell, after) = self.take_quoted_cell(text).unwrap_or_else(|| {
                let parts = match self {
                    Self::Whitespace => text.split_once(char::is_whitespace),
                    Self::Text(separator) => text.split_once(separator.as_str()),
                };
                let (cell, after) = parts.map_or((text, None), |(cell, rest)| (cell, Some(rest)));
                (self.trim(cell).into(), after)
            });
            cells.push(cell);
            rest = after;
        }
        cells
    }

    fn take_quoted_cell<'l>(&self, text: &'l str) -> Option<(Cow<'l, str>, Option<&'l str>)> {
        let quote = text.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let content = &text[1..];
        let mut end = 0;
        loop {
            end += content[end..].find(quote)?;
            if !content[end + 1..].starts_with(quote) {
                break;
            }
            end += 2;
        }
        let after = &content[end + 1..];
        let after = match self {
            _ if self.trim(after).is_empty() => None,
            Self::Whitespace => Some(after.strip_prefix(char::is_whitespace)?),
            Self::Text(separator) => Some(self.trim(after).strip_prefix(separator.as_str())?),
        };
        let mut cell = Cow::Borrowed(content[..end].trim());
        if cell.contains(quote) {
            cell = cell
                .replace(&format!("{quote}{quote}"), &quote.to_string())
                .into();
        }
        Some((cell, after))
    }

    fn trim<'l>(&self, text: &'l str) -> &'l str {
        match self {
            Self::Whitespace => text.trim(),
            Self::Text(separator) => {
                text.trim_matches(|c: char| c.is_whitespace() && !separator.contains(c))
            }
        }
    }
}

pub(super) fn column_from_header(word: &str) -> Option<LockColumn> {
    let word = word.trim_end_matches(':').to_lowercase();
    Some(match word.replace([' ', '-', '_'], "").as_str() {
        "name" | "package" | "packagename" | "module" | "modulename" | "library"
        | "libraryname" | "component" | "componentname" | "dependency" | "crate" | "artifact"
        | "software" | "product" | "paket" | "bibliothek" | "komponente" => LockColumn::Name,
        "version" | "ver" | "release" | "revision" | "packageversion" | "installedversion"
        | "currentversion" | "resolvedversion" | "installed" | "current" | "resolved" => {
            LockColumn::Version
        }
        "license" | "licence" | "licenses" | "licences" | "spdx" | "lizenz" => LockColumn::License,
        "creator" | "author" | "authors" | "supplier" | "vendor" | "publisher" | "manufacturer"
        | "maintainer" | "hersteller" => LockColumn::Creator,
        "source" | "sourceurl" | "url" | "download" | "downloadurl" | "address" => {
            LockColumn::Source
        }
        "checksum" | "hash" | "digest" | "integrity" | "sha256" | "sha384" | "sha512" => {
            LockColumn::Checksum
        }
        _ => return None,
    })
}

pub(super) fn split_package_version<'c>(
    cell: &'c str,
    separator: &str,
) -> Option<(&'c str, &'c str)> {
    let parts = if separator == "-" {
        let after_dash = |(start, _): (usize, &str)| (&cell[..start], &cell[start + 1..]);
        let starts_with_number = |version: &str| {
            let digits = version.strip_prefix('v').unwrap_or(version);
            digits.starts_with(|c: char| c.is_ascii_digit())
        };
        let starts_with_two_numbers = |version: &str| {
            let digits = version.strip_prefix('v').unwrap_or(version);
            let after = digits.trim_start_matches(|c: char| c.is_ascii_digit());
            starts_with_number(version)
                && after
                    .strip_prefix('.')
                    .is_some_and(|after| after.starts_with(|c: char| c.is_ascii_digit()))
        };
        let mut from_start = cell.match_indices('-').map(after_dash);
        let from_end = cell.rmatch_indices('-').map(after_dash);
        from_start
            .clone()
            .find(|(_, version)| starts_with_two_numbers(version))
            .or_else(|| {
                from_end
                    .take_while(|(_, version)| starts_with_number(version))
                    .last()
            })
            .or_else(|| from_start.find(|(_, version)| starts_with_number(version)))
    } else {
        cell.rsplit_once(separator)
    };
    parts.filter(|(name, _)| !name.trim().is_empty())
}

fn is_package_entry(name: &str, version: &str) -> bool {
    name.contains(char::is_alphanumeric)
        && !name.ends_with(':')
        && !is_version_number(name)
        && !version.contains(['{', '[', '"'])
}

fn has_ascii_digit(text: &str) -> bool {
    text.contains(|c: char| c.is_ascii_digit())
}

fn longest_prefix(prefixes: &[String], line: &str) -> usize {
    let found = prefixes
        .iter()
        .filter(|prefix| line.starts_with(prefix.as_str()));
    found.map(String::len).max().unwrap_or(0)
}

fn strip_trailing_comment<'l>(line: &'l str, prefixes: &[String]) -> &'l str {
    let starts = prefixes.iter().filter_map(|prefix| {
        let mut found = line.match_indices(prefix.as_str());
        let is_comment_start = |start: usize| {
            let before = line[..start].chars().next_back();
            !prefix.is_empty() && before.is_none_or(char::is_whitespace)
        };
        found.find(|(start, _)| is_comment_start(*start))
    });
    let start = starts.map(|(start, _)| start).min();
    &line[..start.unwrap_or(line.len())]
}

pub(super) fn is_table_header_separator(line: &str) -> bool {
    line.matches(['-', '=']).count() >= 3
        && line.trim_matches(TABLE_HEADER_SEPARATOR_CHARS).is_empty()
}

fn is_version_or_range(word: &str) -> bool {
    let version = word.trim_matches(VERSION_RANGE_CHARS);
    let version = version.trim_end_matches('.');
    version.is_empty() || is_version_number(version)
}

fn version_without_range(version: &str) -> Option<String> {
    let version = version.trim_matches(VERSION_RANGE_CHARS);
    (!version.is_empty()).then(|| version.to_owned())
}

pub(super) fn is_version_number(text: &str) -> bool {
    const MAX_DIGITS_WITHOUT_DOT: usize = 20;
    let epoch_version_pair = text.split_once(':').filter(|(epoch, version)| {
        let is_number = epoch.bytes().all(|byte| byte.is_ascii_digit());
        !epoch.is_empty() && is_number && version.contains('.')
    });
    let version = epoch_version_pair.map_or(text, |(_, version)| version);
    let digits = version.strip_prefix(['v', 'V']).unwrap_or(version);
    let has_only_digits = digits.bytes().all(|byte| byte.is_ascii_digit());
    let has_version_chars = digits
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '+' | '-' | '_' | '~' | '!'));
    digits.starts_with(|c: char| c.is_ascii_digit())
        && !digits.ends_with('.')
        && has_version_chars
        && if has_only_digits {
            digits.len() <= MAX_DIGITS_WITHOUT_DOT
        } else {
            digits.contains('.')
        }
}
