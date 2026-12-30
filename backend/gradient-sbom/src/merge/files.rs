/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_wildcard::matches_pattern_with_only_star_wildcard;

use crate::input::{DerivationFacts, ProjectFilePattern};

use crate::model::PackageFile;

const ARCHIVE_ENDINGS: [&str; 15] = [
    "7z", "a", "apk", "cpio", "crate", "deb", "gem", "jar", "nupkg", "rar", "rpm", "tar", "tgz",
    "whl", "zip",
];
const COMPRESSED_ENDINGS: [&str; 5] = ["br", "bz2", "gz", "xz", "zst"];
const IMAGE_ENDINGS: [&str; 11] = [
    "erofs", "ext4", "img", "iso", "qcow2", "raw", "squashfs", "vdi", "vhd", "vhdx", "vmdk",
];
const VM_COMPILED_ENDINGS: [&str; 5] = ["beam", "class", "jar", "pyc", "wasm"];
const FLAKE_LOCK: &str = "flake.lock";
const INTERPRETED_ENDINGS: [&str; 24] = [
    "bat", "beam", "class", "cjs", "cmd", "jar", "js", "lua", "mjs", "php", "pl", "pm", "ps1",
    "psm1", "py", "pyc", "r", "rb", "sh", "tcl", "ts", "wasm", "bash", "zsh",
];
const LOCK_FILE_PATTERNS: [&str; 7] = [
    "*.lock",
    "*-lock.json",
    "*-lock.yaml",
    "*.lock.json",
    "go.sum",
    "modules.txt",
    "requirements*.txt",
];

pub(super) struct ExecutableArchivePatterns<'a>(Vec<(String, &'a ProjectFilePattern)>);

impl<'a> ExecutableArchivePatterns<'a> {
    pub(super) fn new(patterns: &'a [ProjectFilePattern]) -> Self {
        let mut patterns: Vec<_> = patterns
            .iter()
            .map(|pattern| (pattern.file_pattern.to_lowercase(), pattern))
            .collect();
        patterns.sort_by(|(a, left), (b, right)| {
            (b.len(), a, left.executable, left.archive).cmp(&(
                a.len(),
                b,
                right.executable,
                right.archive,
            ))
        });
        Self(patterns)
    }

    fn package_file_for_name(&self, file: &PackageFile, name: &str) -> PackageFile {
        let name = name.to_lowercase();
        let pattern = self
            .0
            .iter()
            .find(|(pattern, _)| matches_pattern_with_only_star_wildcard(pattern, &name));
        match pattern {
            Some((_, pattern)) => PackageFile {
                executable: pattern.executable,
                archive: pattern.archive,
                ..file.clone()
            },
            None => file.clone(),
        }
    }
}

pub(super) fn keep_executables_and_archives(
    output: &DerivationFacts,
    patterns: &ExecutableArchivePatterns<'_>,
) -> Vec<PackageFile> {
    let mut files: Vec<PackageFile> = output
        .files
        .iter()
        .map(|file| {
            let name = if file.path.is_empty() {
                split_store_path(&output.store_path).1
            } else {
                last_path_part(&file.path)
            };
            patterns.package_file_for_name(file, name)
        })
        .filter(|file| file.executable || file.archive)
        .collect();
    files.sort();
    files.dedup_by(|a, b| a.path == b.path);
    files
}

pub(crate) fn is_binary(file: &PackageFile) -> bool {
    file.executable
        && !file.interpreted
        && file.interpreter.is_none()
        && !has_interpreted_extension(&file.path)
}

pub(super) fn has_interpreted_extension(path: &str) -> bool {
    INTERPRETED_ENDINGS.contains(&lowercase_extension(path).as_str())
}

pub(super) fn has_vm_compiled_extension(path: &str) -> bool {
    VM_COMPILED_ENDINGS.contains(&lowercase_extension(path).as_str())
}

pub(super) fn has_archive_or_disk_image_suffix(path: &str) -> bool {
    let ending = lowercase_extension(path);
    [&ARCHIVE_ENDINGS[..], &COMPRESSED_ENDINGS, &IMAGE_ENDINGS]
        .iter()
        .any(|endings| endings.contains(&ending.as_str()))
}

pub(super) fn has_image_extension(path: &str) -> bool {
    IMAGE_ENDINGS.contains(&lowercase_extension(strip_compression_extension(path)).as_str())
}

pub(super) fn is_compressed_single_file(path: &str) -> bool {
    let inner = strip_compression_extension(path);
    let ending = lowercase_extension(inner);
    inner.len() < path.len() && !ending.is_empty() && !has_archive_or_disk_image_suffix(inner)
}

pub(super) fn strip_compression_extension(path: &str) -> &str {
    match path.rsplit_once('.') {
        Some((inner, ending)) if COMPRESSED_ENDINGS.contains(&ending.to_lowercase().as_str()) => {
            inner
        }
        _ => path,
    }
}

pub(super) fn archive_may_contain_programs(file: &PackageFile) -> bool {
    file.archive && !is_man_or_info_page(&file.path) && !is_compressed_single_file(&file.path)
}

pub(super) fn is_program_or_archive(path: &str) -> bool {
    has_archive_or_disk_image_suffix(path)
        && !is_package_lock_file(path)
        && !is_man_or_info_page(path)
}

pub(super) fn is_man_or_info_page(path: &str) -> bool {
    path.contains("/share/man/") || path.contains("/share/info/")
}

pub(super) fn is_flake_lock_file(path: &str) -> bool {
    last_path_part(path) == FLAKE_LOCK
}

pub(super) fn is_static_library(path: &str) -> bool {
    lowercase_extension(path) == "a"
}

pub(super) fn is_package_lock_file(path: &str) -> bool {
    file_name_matches_any_pattern(&LOCK_FILE_PATTERNS, path)
}

fn file_name_matches_any_pattern(patterns: &[&str], path: &str) -> bool {
    let name = last_path_part(path).to_lowercase();
    patterns
        .iter()
        .any(|pattern| matches_pattern_with_only_star_wildcard(pattern, &name))
}

pub(crate) fn last_path_part(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}

pub(super) fn lowercase_extension(path: &str) -> String {
    last_path_part(path)
        .rsplit_once('.')
        .map(|(_, ending)| ending.to_lowercase())
        .unwrap_or_default()
}

pub(crate) fn split_store_path(store_path: &str) -> (&str, &str) {
    last_path_part(store_path)
        .split_once('-')
        .unwrap_or((last_path_part(store_path), last_path_part(store_path)))
}

pub(crate) fn linked_library_name(library: &str) -> &str {
    match library.starts_with("/nix/store/") {
        true => split_store_path(library).1,
        false => library,
    }
}

pub(crate) fn store_path_of_file(path: &str) -> &str {
    match path.match_indices('/').nth(3) {
        Some((end, _)) => &path[..end],
        None => path,
    }
}

pub(super) fn store_path_for_output_or_source_file<'a>(
    outputs: &[&'a DerivationFacts],
    path: &str,
) -> Option<&'a str> {
    let folder = path.split(['/', '!']).next()?;
    outputs
        .iter()
        .find(|output| output_name(output) == folder)
        .map(|output| &output.store_path)
        .or_else(|| {
            let mut outputs = outputs.iter();
            outputs.find_map(|output| output.source_attributes.get(folder))
        })
        .map(String::as_str)
}

pub(super) fn output_name(output: &DerivationFacts) -> &str {
    let name = split_store_path(&output.store_path).1;
    output
        .drv_path
        .as_deref()
        .and_then(|path| {
            let derivation = split_store_path(path).1.strip_suffix(".drv")?;
            name.strip_prefix(derivation)?.strip_prefix('-')
        })
        .filter(|output| !output.is_empty())
        .unwrap_or("out")
}
