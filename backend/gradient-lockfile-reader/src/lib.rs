/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod address;
mod bracket_nesting_check;
pub mod checksum;
pub mod host_memory;
pub mod package_list;
pub mod package_manifest_fields;
pub mod text_document_fields;

use serde::de::{Error as _, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use text_document_fields::line_at;

const MAX_LINES: usize = 500_000;
pub const MAX_PACKAGES_PER_FILE: usize = 250_000;
pub const TOO_MANY_PACKAGES: &str = "More than 250,000 packages are in this file. Split the file or \
     upload its SBOM.";

pub const KNOWN_LOCK_FILES: [(&str, &str); 15] = [
    ("Cargo.lock", "cargo"),
    (".dep-v0", "cargo"),
    (".go.buildinfo", "golang"),
    ("modules.txt", "golang"),
    ("go.sum", "golang"),
    ("package-lock.json", "npm"),
    ("npm-shrinkwrap.json", "npm"),
    ("yarn.lock", "npm"),
    ("pnpm-lock.yaml", "npm"),
    ("poetry.lock", "pypi"),
    ("uv.lock", "pypi"),
    ("requirements*.txt", "pypi"),
    ("composer.lock", "composer"),
    ("Gemfile.lock", "gem"),
    ("packages.lock.json", "nuget"),
];

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LockFileReadResult {
    #[serde(deserialize_with = "deserialize_packages_with_count_limit")]
    pub packages: Vec<LockFilePackage>,
    pub unread_lines: Vec<u32>,
    pub has_no_versions: bool,
    pub records_dependencies: bool,
    /// Programs set this instead of `packages` when they can't read the file. Pages show that text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct LockFilePackage {
    pub name: String,
    #[serde(
        default,
        deserialize_with = "read_null_as_empty_text",
        skip_serializing_if = "String::is_empty"
    )]
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ecosystem: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_dependencies: Vec<String>,
}

fn read_null_as_empty_text<'de, D: Deserializer<'de>>(value: D) -> Result<String, D::Error> {
    Option::<String>::deserialize(value).map(Option::unwrap_or_default)
}

fn deserialize_packages_with_count_limit<'de, D: Deserializer<'de>>(
    packages: D,
) -> Result<Vec<LockFilePackage>, D::Error> {
    struct PackagesVisitor;

    impl<'de> Visitor<'de> for PackagesVisitor {
        type Value = Vec<LockFilePackage>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a list of packages")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Self::Value, A::Error> {
            let mut packages = Vec::new();
            while let Some(package) = list.next_element()? {
                if packages.len() == MAX_PACKAGES_PER_FILE {
                    return Err(A::Error::custom(TOO_MANY_PACKAGES));
                }
                packages.push(package);
            }
            Ok(packages)
        }
    }

    packages.deserialize_seq(PackagesVisitor)
}

pub fn parse_lock_file_bytes(
    bytes: &[u8],
    parse_text: impl FnOnce(&str) -> Result<LockFileReadResult, String>,
) -> Result<LockFileReadResult, String> {
    let text = utf8_text(bytes)?;
    if text.trim().is_empty() {
        return Ok(LockFileReadResult::default());
    }
    if text.lines().count() > MAX_LINES {
        return Err("the file has too many lines".to_owned());
    }
    let mut result = parse_text(text)?;
    result.unread_lines.sort_unstable();
    result.unread_lines.dedup();
    Ok(result)
}

pub fn utf8_text(bytes: &[u8]) -> Result<&str, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| {
        let line = line_at(bytes, error.valid_up_to());
        format!("line {line}: the text is not valid UTF-8")
    })?;
    Ok(text.strip_prefix('\u{feff}').unwrap_or(text))
}

pub fn read_lockfile_json(
    file_name: &[u8],
    bytes: &[u8],
    parse: impl FnOnce(&str, &[u8]) -> Result<LockFileReadResult, String>,
) -> Vec<u8> {
    let read = utf8_text(file_name).and_then(|file_name| parse(file_name, bytes));
    let read = read.unwrap_or_else(|error| LockFileReadResult {
        error: Some(error),
        ..Default::default()
    });
    serde_json::to_vec(&read).unwrap_or_default()
}

pub fn file_names_to_json(file_names: &[&str]) -> Vec<u8> {
    serde_json::to_vec(file_names).unwrap_or_default()
}

/// This macro can export functions `alloc`, `parse`, `file_names` for the Gradient server to call.
/// The first argument is a list of patterns for file names that the program can read. The second
/// argument is a function for converting a file name and the bytes of a file into packages.
#[macro_export]
macro_rules! export_lock_file_reader {
    ($file_names:expr, $parse:expr) => {
        #[cfg(target_arch = "wasm32")]
        const _: () = {
            use $crate::host_memory::{address_and_length, allocate, take_input};

            #[unsafe(no_mangle)]
            extern "C" fn alloc(length: usize) -> *mut u8 {
                allocate(length)
            }

            #[unsafe(no_mangle)]
            unsafe extern "C" fn parse(
                name: *mut u8,
                name_length: usize,
                file: *mut u8,
                file_length: usize,
            ) -> u64 {
                let (name, file) =
                    unsafe { (take_input(name, name_length), take_input(file, file_length)) };
                address_and_length($crate::read_lockfile_json(&name, &file, $parse))
            }

            #[unsafe(no_mangle)]
            extern "C" fn file_names() -> u64 {
                address_and_length($crate::file_names_to_json(&$file_names))
            }
        };
    };
}
