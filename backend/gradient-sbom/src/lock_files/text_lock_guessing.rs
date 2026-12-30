/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use super::text::{
    ColumnSeparator, LockColumn, MAX_COLUMNS_AND_COMMENT_PREFIXES, TextLockFile, TextLockLine,
    VERSION_RANGE_CHARS, column_from_header, is_table_header_separator, is_version_number,
    split_package_version,
};
use crate::address::is_email_address;
use crate::license::LicenseExpression;
use gradient_lockfile_reader::checksum::checksum_to_algorithm_hex;

const GUESS_BYTES: usize = 64 * 1024;
const GUESS_LINES: usize = 500;
const MAX_GUESSED_COLUMNS: usize = MAX_COLUMNS_AND_COMMENT_PREFIXES / 2;
const MAX_NAME_LENGTH: usize = 200;
const COMMENT_PREFIXES: [&str; 6] = ["#", "//", "--", ";", "%", "!"];
const DEPENDENCY_ARROWS: [&str; 2] = ["->", "=>"];
const LIST_MARKS: [&str; 4] = ["-", "*", "+", ">"];
const JOINED_SEPARATORS: [&str; 6] = ["==", "@", ":", "=", "/", "-"];
const PACKAGE_NAME_SEPARATORS: [&str; 2] = ["/", "-"];
const NON_PACKAGE_WORDS: [&str; 22] = [
    "all",
    "any",
    "commercial",
    "contrib",
    "core",
    "dev",
    "extra",
    "hi",
    "ii",
    "iu",
    "main",
    "multilib",
    "noarch",
    "optional",
    "peer",
    "prod",
    "proprietary",
    "rc",
    "test",
    "universe",
    "unknown",
    "unlicensed",
];
const ARCH_WORD_PREFIXES: [&str; 15] = [
    "aarch64", "amd64", "arm64", "armel", "armhf", "armv", "core2-", "cortexa", "i386", "i586",
    "i686", "ppc64", "riscv64", "s390x", "x86",
];
const PACKAGE_ARCHIVE_FILE_ENDINGS: [&str; 14] = [
    ".apk", ".bz2", ".crate", ".deb", ".gem", ".gz", ".jar", ".nupkg", ".rpm", ".tar", ".tgz",
    ".whl", ".xz", ".zip",
];
const LICENSE_OPERATORS: [&str; 3] = ["AND", "OR", "WITH"];
const LICENSE_ID_PREFIXES: [&str; 12] = [
    "0BSD", "AGPL-", "Apache-", "BSD-", "BSL-", "CC0-", "EPL-", "GPL-", "ISC", "LGPL-", "MIT",
    "MPL-",
];

type Cells<'l> = Vec<Cow<'l, str>>;

struct NameColumnGuess {
    position: usize,
    only_name_column: bool,
}

pub fn guess_text_lock_file(bytes: &[u8]) -> TextLockFile {
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(GUESS_BYTES)]);
    let lines = decode_first_part_lines(&text, bytes.len() > GUESS_BYTES);
    let comment_prefixes = find_comment_prefixes(&lines);
    let (comments, content): (Vec<&str>, Vec<&str>) = lines
        .iter()
        .partition(|line| starts_with_any(line.trim(), &comment_prefixes));
    let mut guess = TextLockFile {
        separator: ColumnSeparator::Whitespace,
        columns: vec![LockColumn::Ignore],
        dependency_line_prefix: find_dependency_prefix(&content),
        comment_prefixes,
        ecosystem: None,
        without_versions: false,
    };

    if has_no_columns(&content) {
        return guess;
    }

    let text_separators = ["|", "\t", ";", ",", "==", "="];
    let separators = text_separators
        .map(|separator| ColumnSeparator::Text(separator.to_owned()))
        .into_iter()
        .chain([
            ColumnSeparator::Whitespace,
            ColumnSeparator::Text(":".to_owned()),
        ]);
    let mut most_lines = (0, 0);
    for separator in separators {
        let mut tried = TextLockFile {
            separator,
            ..guess.clone()
        };
        let rows: Vec<Cells> = content
            .iter()
            .filter_map(|line| match tried.parse_line(line) {
                TextLockLine::Package(cells) => Some(cells),
                _ => None,
            })
            .collect();
        let is_separator_used =
            tried.separator == ColumnSeparator::Whitespace || rows.iter().any(|row| row.len() > 1);
        let has_more_than_name_and_version =
            rows.iter().filter(|row| row.len() > 2).count() * 2 > rows.len();
        if !is_separator_used
            || tried.separator == ColumnSeparator::Text(":".to_owned())
                && has_more_than_name_and_version
        {
            continue;
        }
        let comment_rows = comments.iter().map(|line| {
            let prefixes = tried.comment_prefixes.iter();
            let text = prefixes
                .filter_map(|prefix| line.trim().strip_prefix(prefix.as_str()))
                .next();
            tried.separator.split_quoted_cells(text.unwrap_or(line))
        });
        let header = rows
            .iter()
            .filter(|row| !row.iter().any(|cell| is_version_number(cell)))
            .find_map(|row| columns_from_header_row(row))
            .or_else(|| {
                comment_rows
                    .into_iter()
                    .find_map(|row| columns_from_header_row(&row))
            });
        let has_header = header.is_some();
        let (columns, is_name_certain) = header.map_or_else(
            || columns_from_contents(&rows, &tried.separator),
            |columns| (columns, true),
        );
        tried.columns = guess_column_kinds(&rows, columns, has_header, &tried.separator);
        let lines = count_name_version_lines(&tried, &rows);
        if lines.0 > most_lines.0 || most_lines.0 == 0 && lines.1 > most_lines.1 {
            most_lines = lines;
            if !is_name_certain {
                for column in &mut tried.columns {
                    if matches!(column, LockColumn::Name | LockColumn::NameAndVersion { .. }) {
                        *column = LockColumn::Ignore;
                    }
                }
            }
            guess = tried;
        }
    }

    if most_lines == (0, 0) && is_list_of_names(&guess, &content) {
        guess.columns = vec![LockColumn::Name];
        guess.without_versions = true;
    }
    guess
}

fn decode_first_part_lines(text: &str, is_cut: bool) -> Vec<&str> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let whole_lines = match text.rfind('\n') {
        Some(end) if is_cut => &text[..end],
        _ => text,
    };
    whole_lines
        .lines()
        .filter(|line| !line.trim().is_empty() && !is_table_header_separator(line))
        .take(GUESS_LINES)
        .collect()
}

fn starts_with_any(line: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|prefix| line.starts_with(prefix))
}

fn find_comment_prefixes(lines: &[&str]) -> Vec<String> {
    let is_used = |prefix: &&str| lines.iter().any(|line| line.trim().starts_with(prefix));
    let mut found: Vec<String> = COMMENT_PREFIXES
        .into_iter()
        .filter(is_used)
        .map(str::to_owned)
        .collect();
    if found.is_empty() {
        found.push("#".to_owned());
    }
    found
}

fn has_no_columns(lines: &[&str]) -> bool {
    let field_of_line = |line: &&str| {
        let text = line.trim_start_matches(|c: char| !c.is_alphanumeric());
        if let Some((field, _)) = text.split_once([':', '=']) {
            return column_from_header(field.trim_end_matches(|c: char| !c.is_alphanumeric()));
        }
        let mut words = text.split_whitespace().map(column_from_header);
        let first = words.next()?;
        let is_header_row =
            words.any(|word| matches!(word, Some(LockColumn::Name | LockColumn::Version)));
        first.filter(|_| !is_header_row)
    };
    let fields: Vec<LockColumn> = lines.iter().filter_map(field_of_line).collect();
    let package_urls = lines.iter().filter(|line| line.trim().starts_with("pkg:"));
    package_urls.count() * 2 > lines.len()
        || fields.contains(&LockColumn::Name) && fields.contains(&LockColumn::Version)
}

fn find_dependency_prefix(lines: &[&str]) -> Option<String> {
    let indentation = lines
        .iter()
        .map(|line| &line[..line.len() - line.trim_start().len()])
        .filter(|indentation| !indentation.is_empty())
        .min_by_key(|indentation| indentation.len());
    let text_after_prefix = |line: &'_ str, prefix: &str| -> Option<usize> {
        if prefix.trim().is_empty() {
            return line.starts_with(prefix).then_some(prefix.len());
        }
        let start = line.len() - line.trim_start().len() + prefix.len();
        let rest = line.trim_start().strip_prefix(prefix)?;
        (prefix.len() > 1 || rest.starts_with(char::is_whitespace)).then_some(start)
    };
    let names_listed_packages = |prefix: &&str| {
        let mut listed = HashSet::new();
        let mut dependencies = Vec::new();
        for line in lines {
            match text_after_prefix(line, prefix) {
                Some(start) => dependencies.extend(first_package_name(&line[start..])),
                None => listed.extend(
                    line.split([' ', '\t', ',', ';', '|', '='])
                        .filter_map(first_package_name),
                ),
            }
        }
        let known = dependencies.iter().filter(|name| listed.contains(*name));
        known.count() * 2 > dependencies.len()
    };
    DEPENDENCY_ARROWS
        .into_iter()
        .chain(LIST_MARKS)
        .chain(indentation)
        .find(names_listed_packages)
        .map(str::to_owned)
}

fn first_package_name(text: &str) -> Option<&str> {
    let start = text.find(|c: char| c.is_alphanumeric() || matches!(c, '@' | '_' | '.'))?;
    let name = &text[start..];
    let end = name
        .char_indices()
        .skip(1)
        .find(|(_, c)| !c.is_alphanumeric() && !matches!(c, '_' | '.' | '-' | '/'));
    Some(&name[..end.map_or(name.len(), |(end, _)| end)])
}

fn columns_from_header_row(row: &[Cow<'_, str>]) -> Option<Vec<LockColumn>> {
    let columns: Vec<Option<LockColumn>> = row
        .iter()
        .take(MAX_GUESSED_COLUMNS)
        .map(|cell| column_from_header(cell))
        .collect();
    let has = |column: LockColumn| columns.contains(&Some(column));
    (has(LockColumn::Name) && has(LockColumn::Version)).then(|| {
        let kinds = columns.into_iter();
        kinds
            .map(|kind| kind.unwrap_or(LockColumn::Ignore))
            .collect()
    })
}

fn guess_column_kinds(
    rows: &[Cells<'_>],
    mut columns: Vec<LockColumn>,
    has_header: bool,
    separator: &ColumnSeparator,
) -> Vec<LockColumn> {
    for position in 1..columns.len() {
        if columns[..position].contains(&columns[position]) {
            columns[position] = LockColumn::Ignore;
        }
    }

    let holds_words =
        |column: &LockColumn| matches!(column, LockColumn::License | LockColumn::Creator);
    let last_words = columns.iter().position(holds_words);
    let last_name_or_version_column = columns
        .iter()
        .rposition(|column| matches!(column, LockColumn::Name | LockColumn::Version));
    if !has_header
        && *separator == ColumnSeparator::Whitespace
        && let Some(position) = last_words
    {
        let has_equal_lengths = rows.windows(2).all(|rows| rows[0].len() == rows[1].len());
        let is_operator = |row: &Cells| {
            row.get(position + 1)
                .is_some_and(|cell| LICENSE_OPERATORS.contains(&cell.as_ref()))
        };
        let is_after_version = last_name_or_version_column.is_none_or(|last| last < position);
        if !has_equal_lengths && is_after_version || rows.iter().any(is_operator) {
            columns.truncate(position + 1);
        }
    }

    let used = columns
        .iter()
        .rposition(|column| *column != LockColumn::Ignore)
        .map_or(0, |last| last + 1);
    let has_text_after = rows
        .iter()
        .any(|row| row.iter().skip(used).any(|cell| !cell.is_empty()));
    columns.truncate(used + usize::from(has_text_after));
    columns
}

fn columns_from_contents(
    rows: &[Cells<'_>],
    separator: &ColumnSeparator,
) -> (Vec<LockColumn>, bool) {
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    let width = width.min(MAX_GUESSED_COLUMNS);
    let cells_of = |position: usize| {
        rows.iter()
            .filter_map(move |row| row.get(position))
            .map(AsRef::as_ref)
            .filter(|cell: &&str| !cell.is_empty())
    };
    let best_position = |points_of_cell: &dyn Fn(&str) -> usize| {
        (0..width)
            .map(|position| {
                (
                    cells_of(position).map(points_of_cell).sum::<usize>(),
                    position,
                )
            })
            .filter(|(points, _)| *points > 0)
            .max_by_key(|(points, position)| (*points, Reverse(*position)))
    };
    let version = best_position(&|cell| {
        usize::from(is_version_number(cell)) * (1 + usize::from(cell.contains('.')))
    })
    .map(|(_, position)| position);
    let name = version.and_then(|version| find_package_name_column(rows, version));
    let lines_with_both = rows.iter().filter(|row| {
        let version = version.and_then(|position| row.get(position));
        version.is_some_and(|cell| is_version_number(cell))
            && row.iter().any(|cell| is_package_name(cell))
    });
    let joined = JOINED_SEPARATORS
        .into_iter()
        .filter_map(|separator| {
            let is_joined =
                |cell: &str| usize::from(package_name_from_version_cell(cell, separator).is_some());
            best_position(&is_joined).map(|found| (found, separator))
        })
        .filter(|((lines, _), separator)| {
            !PACKAGE_NAME_SEPARATORS.contains(separator) || *lines * 2 > rows.len()
        })
        .rev()
        .max_by_key(|((lines, _), _)| *lines)
        .filter(|((lines, _), _)| *lines > lines_with_both.count());

    let is_name_certain = match joined {
        Some(((_, position), joined_separator)) if *separator == ColumnSeparator::Whitespace => {
            let mut names = HashMap::new();
            let mut joined_rows = Vec::new();
            for row in rows {
                let cell = row.get(position).map_or("", AsRef::as_ref);
                if let Some(name) = package_name_from_version_cell(cell, joined_separator) {
                    *names.entry(name).or_default() += 1;
                    joined_rows.push(row);
                }
            }
            (0..position).all(|other| {
                let others = count_package_name_occurrences(&joined_rows, other);
                other_column_cannot_be_name(&names, &others)
            })
        }
        Some(_) => true,
        None => name.as_ref().is_some_and(|name| name.only_name_column),
    };
    let columns = (0..width).map(|position| match joined {
        Some(((_, joined_position), separator)) if joined_position == position => {
            LockColumn::NameAndVersion {
                separator: separator.to_owned(),
            }
        }
        None if name.as_ref().is_some_and(|name| name.position == position) => LockColumn::Name,
        None if version == Some(position) => LockColumn::Version,
        _ => column_kind_from_cells(&cells_of(position).collect::<Vec<_>>()),
    });
    (columns.collect(), is_name_certain)
}

fn find_package_name_column(rows: &[Cells<'_>], version: usize) -> Option<NameColumnGuess> {
    let rows: Vec<&Cells> = rows
        .iter()
        .filter(|row| row.get(version).is_some_and(|cell| is_version_number(cell)))
        .collect();
    let columns: Vec<(usize, HashMap<&str, usize>)> = (0..MAX_GUESSED_COLUMNS)
        .filter(|position| *position != version)
        .map(|position| (position, count_package_name_occurrences(&rows, position)))
        .filter(|(_, names)| !names.is_empty())
        .collect();
    let has_names_before_version = columns.iter().any(|(position, _)| *position < version);
    let is_on_name_side = |position: usize| position < version || !has_names_before_version;
    let (position, names) = columns
        .iter()
        .filter(|(position, _)| is_on_name_side(*position))
        .max_by_key(|(position, names)| (names.len(), Reverse(*position)))?;
    let mut other_columns = columns.iter().filter(|(other, _)| other != position);
    let only_name_column = other_columns.all(|(other, others)| {
        if is_on_name_side(*other) {
            other_column_cannot_be_name(names, others)
        } else {
            others.len() <= names.len()
        }
    });
    Some(NameColumnGuess {
        position: *position,
        only_name_column,
    })
}

fn count_package_name_occurrences<'r>(
    rows: &[&'r Cells<'_>],
    position: usize,
) -> HashMap<&'r str, usize> {
    let cells = || {
        rows.iter()
            .filter_map(|row| row.get(position))
            .map(AsRef::as_ref)
    };
    let is_license = |cell: &str| cell.parse::<LicenseExpression>().is_ok();
    let holds_licenses = cells().any(|cell: &str| {
        let id = cell.trim_start_matches('(');
        LICENSE_ID_PREFIXES
            .iter()
            .any(|start| id.starts_with(start))
            && is_license(cell)
    });
    let mut occurrences = HashMap::new();
    for cell in cells() {
        let word = cell.to_lowercase();
        let arch = word.strip_prefix("qemu").unwrap_or(&word);
        let is_group_word = NON_PACKAGE_WORDS.contains(&&*word)
            || ARCH_WORD_PREFIXES
                .iter()
                .any(|start| arch.starts_with(start))
            || holds_licenses && is_license(cell);
        if is_package_name(cell) && !is_group_word {
            *occurrences.entry(cell).or_default() += 1;
        }
    }
    occurrences
}

fn other_column_cannot_be_name(
    names: &HashMap<&str, usize>,
    others: &HashMap<&str, usize>,
) -> bool {
    others.len() < names.len() && others.values().all(|lines| *lines > 1)
}

fn package_name_from_version_cell<'c>(cell: &'c str, separator: &str) -> Option<&'c str> {
    let (name, version) = split_package_version(cell, separator)?;
    let is_archive = PACKAGE_ARCHIVE_FILE_ENDINGS
        .iter()
        .any(|ending| version.ends_with(ending));
    (is_package_name(name) && is_version_number(version) && !is_archive).then_some(name)
}

fn column_kind_from_cells(cells: &[&str]) -> LockColumn {
    let holds_most_cells = |is_kind: fn(&str) -> bool| {
        cells.iter().filter(|cell| is_kind(cell)).count() * 2 > cells.len()
    };
    if holds_most_cells(|cell| cell.contains("://")) {
        LockColumn::Source
    } else if holds_most_cells(|cell| checksum_to_algorithm_hex(cell).is_some()) {
        LockColumn::Checksum
    } else if holds_most_cells(|cell| cell.parse::<LicenseExpression>().is_ok()) {
        LockColumn::License
    } else if holds_most_cells(|cell| cell.contains('<') || is_email_address(cell)) {
        LockColumn::Creator
    } else {
        LockColumn::Ignore
    }
}

fn is_package_name(text: &str) -> bool {
    text.len() <= MAX_NAME_LENGTH
        && text.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '@' | '_' | '.'))
        && text.contains(char::is_alphabetic)
        && !text.ends_with([':', ';', '=', '|', '<', '>', '~', '^', '!'])
        && !text.contains(',')
        && !text.contains("://")
        && !is_version_number(text)
        && checksum_to_algorithm_hex(text).is_none()
}

fn count_name_version_lines(settings: &TextLockFile, rows: &[Cells<'_>]) -> (usize, usize) {
    let versions: Vec<String> = rows
        .iter()
        .filter_map(|row| settings.entry_from_cells(row.clone()))
        .map(|entry| entry.package.version)
        .filter(|version| !version.is_empty())
        .collect();
    let numbers = versions.iter().filter(|version| is_version_number(version));
    (numbers.count(), versions.len())
}

fn is_list_of_names(settings: &TextLockFile, lines: &[&str]) -> bool {
    let mut names = 0;
    let mut names_with_version = 0;
    for line in lines {
        match settings.parse_line(line) {
            TextLockLine::Dependencies(_) => {}
            TextLockLine::Package(cells) if cells.len() == 1 && is_package_name(&cells[0]) => {
                names += 1;
                names_with_version += usize::from(cell_has_version(&cells[0]));
            }
            _ => return false,
        }
    }
    names > 0 && names_with_version * 2 <= names
}

fn cell_has_version(cell: &str) -> bool {
    let has_version_at_end = JOINED_SEPARATORS.iter().any(|separator| {
        split_package_version(cell, separator).is_some_and(|(_, version)| {
            is_version_number(version.trim_start_matches(VERSION_RANGE_CHARS))
        })
    });
    let mut parts = cell.split(['/', '@', ':', '=']).skip(1);
    has_version_at_end || parts.any(|part| part.contains('.') && is_version_number(part))
}
