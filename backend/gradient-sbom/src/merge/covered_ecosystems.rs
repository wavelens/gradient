/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashSet};
use std::mem;

use gradient_lockfile_reader::KNOWN_LOCK_FILES;
use gradient_wildcard::matches_pattern_with_only_star_wildcard;

use super::contents::ProgramLockFile;
use super::files::{
    archive_may_contain_programs, is_binary, is_man_or_info_page, is_package_lock_file,
    is_static_library, last_path_part, lowercase_extension, output_name, split_store_path,
    strip_compression_extension,
};
use super::packages::PackageDraft;
use crate::input::DerivationFacts;
use crate::is_license_or_manifest;
use crate::model::PackageFile;

const NON_PROGRAM_FOLDERS: [&str; 13] = [
    ".github",
    "benchmark",
    "benchmarks",
    "doc",
    "docs",
    "documentation",
    "example",
    "examples",
    "fixtures",
    "sphinx",
    "test",
    "testdata",
    "tests",
];

const STRICT_NON_PROGRAM_FOLDERS: [&str; 9] = [
    ".github",
    "benchmarks",
    "doc",
    "docs",
    "documentation",
    "examples",
    "test",
    "testdata",
    "tests",
];

pub const UNKNOWN_ECOSYSTEM: &str = "unknown";
pub const VENDORED_C_ECOSYSTEM: &str = "c";
pub const WEB_FILES_ECOSYSTEM: &str = "web-files";
pub const DELIVERED_DOC_TEST_WEB_FILES_ECOSYSTEM: &str = "web-files-of-docs-and-tests";
const WEB_FILE_ENDINGS: [&str; 7] = ["cjs", "htm", "html", "js", "mjs", "ts", "wasm"];

const ARCHIVE_ENDINGS: [&str; 26] = [
    ".7z",
    ".aar",
    ".apk",
    ".cpio",
    ".deb",
    ".ear",
    ".rar",
    ".rpm",
    ".tar",
    ".tar.br",
    ".tar.bz2",
    ".tar.gz",
    ".tar.lz",
    ".tar.lzma",
    ".tar.lzo",
    ".tar.xz",
    ".tar.z",
    ".tar.zst",
    ".tbz",
    ".tbz2",
    ".tgz",
    ".tlz",
    ".txz",
    ".tzst",
    ".war",
    ".zip",
];

type FileEndings = &'static [&'static str];
type InterpreterNames = &'static [&'static str];

const ECOSYSTEM_LANGUAGES: [(&str, FileEndings, InterpreterNames); 9] = [
    ("npm", &WEB_FILE_ENDINGS, &["bun", "deno", "nodejs"]),
    ("pypi", &["egg", "py", "pyc", "whl"], &["pypy", "python"]),
    ("gem", &["gem", "rb"], &["ruby"]),
    ("composer", &["phar", "php"], &["php"]),
    ("nuget", &["dll", "exe", "nupkg"], &[]),
    ("cargo", &["wasm"], &[]),
    ("golang", &["wasm"], &[]),
    ("cpan", &["pl", "pm"], &["perl"]),
    ("maven", &["class", "jar"], &[]),
];

#[derive(Debug, Default)]
pub struct CoveredEcosystems {
    has_read_list: bool,
    ecosystems: BTreeSet<String>,
}

impl CoveredEcosystems {
    pub fn add(&mut self, lock_file: &ProgramLockFile) {
        if lock_file.1.is_ok() {
            self.has_read_list = true;
            let ecosystems = lockfile_ecosystems(lock_file).into_iter();
            self.ecosystems.extend(ecosystems.map(str::to_owned));
        }
    }

    pub fn is_needed(&self, path: &str, reader_configured: bool) -> bool {
        if !self.has_read_list {
            return true;
        }
        let is_covered = detect_lockfile_ecosystem(path)
            .is_some_and(|ecosystem| self.ecosystems.contains(ecosystem));
        !is_non_product_folder(path) && (reader_configured || !is_covered)
    }
}

pub fn is_non_product_folder(path: &str) -> bool {
    first_listed_folder_skipping_archive_top(path, &NON_PROGRAM_FOLDERS).is_some()
}

pub fn is_web_file(path: &str) -> bool {
    let ending = lowercase_extension(strip_compression_extension(path));
    WEB_FILE_ENDINGS.contains(&ending.as_str())
}

pub fn is_archive_file(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    ARCHIVE_ENDINGS.iter().any(|ending| path.ends_with(ending))
}

pub(super) fn is_dev_requirements_with_main(path: &str, paths: &HashSet<&str>) -> bool {
    const MAIN_FILE: &str = "requirements.txt";
    let name = last_path_part(path);
    let folder = path.strip_suffix(name).unwrap_or_default();
    name != MAIN_FILE
        && name.starts_with("requirements")
        && name.ends_with(".txt")
        && paths.contains(&*format!("{folder}{MAIN_FILE}"))
}

pub(super) fn first_auxiliary_folder_name(path: &str) -> Option<&str> {
    first_listed_folder_skipping_archive_top(path, &STRICT_NON_PROGRAM_FOLDERS)
}

fn first_listed_folder_skipping_archive_top<'p>(path: &'p str, listed: &[&str]) -> Option<&'p str> {
    let (folders, _) = path.rsplit_once('/')?;
    let mut is_top_of_archive = folders.starts_with('/');
    folders.trim_start_matches('/').split('/').find(|folder| {
        let mut names = listed.iter();
        !mem::replace(&mut is_top_of_archive, folder.ends_with('!'))
            && names.any(|name| folder.eq_ignore_ascii_case(name))
    })
}

pub fn detect_lockfile_ecosystem(path: &str) -> Option<&'static str> {
    let name = last_path_part(path);
    let mut known = KNOWN_LOCK_FILES.iter();
    known
        .find(|(pattern, _)| matches_pattern_with_only_star_wildcard(pattern, name))
        .map(|(_, ecosystem)| *ecosystem)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PackageLanguageUse {
    Used,
    Unused,
    Unknown,
}

pub(super) fn package_uses_ecosystem_language(
    package: &PackageDraft<'_>,
    ecosystem: &str,
) -> PackageLanguageUse {
    let outputs = package.derivation_outputs();
    let is_part_unread = outputs.iter().any(|output| {
        output.drv_path.is_none()
            || output.unreadable
            || output.read_stopped_at_size_limit
            || uses_dependency_attribute(output)
    });
    if is_part_unread || package.facts.is_built_from_task_source {
        return PackageLanguageUse::Used;
    }
    match ecosystem {
        "pypi" if uses_python_at_runtime(package) => PackageLanguageUse::Used,
        "cargo" | "golang" | "pypi" => package_language_use(package, ecosystem),
        _ => PackageLanguageUse::Used,
    }
}

pub(super) fn package_language_use(
    package: &PackageDraft<'_>,
    ecosystem: &str,
) -> PackageLanguageUse {
    let is_python = ecosystem == "pypi";
    let files = &package.facts.files;
    let mut programs = files.iter().filter(|file| is_binary(file)).peekable();
    let has_programs = programs.peek().is_some();
    let compilers: BTreeSet<_> = programs
        .map(|file| (file.compiler.is_some(), compiler_package_ecosystem(file)))
        .collect();
    let has_toolchain_input = package
        .derivation_outputs()
        .iter()
        .any(|output| has_toolchain_input(output, ecosystem));
    let mut contents = package.derivation_outputs().iter();
    let has_unread_contents = files.iter().any(|file| {
        archive_may_contain_programs(file) && !(is_python && is_static_library(&file.path))
    }) || contents.any(|output| {
        let mut paths = output.files.iter().map(|file| &file.path);
        output_has_unread_files(output, is_python) || paths.any(|path| path.ends_with(".wasm"))
    });
    let has_compiled_python = is_python && files.iter().any(is_compiled_python_file);
    if compilers.contains(&(true, Some(ecosystem)))
        || is_python && files.iter().any(|file| file.python_packaged)
        || !is_python && !has_programs && !has_unread_contents
    {
        PackageLanguageUse::Used
    } else if !has_programs
        || has_unread_contents
        || has_toolchain_input
        || has_compiled_python
        || compilers.contains(&(false, None))
    {
        PackageLanguageUse::Unknown
    } else {
        PackageLanguageUse::Unused
    }
}

fn has_toolchain_input(output: &DerivationFacts, ecosystem: &str) -> bool {
    let is_toolchain = |name: &String| match ecosystem {
        "cargo" => name.starts_with("cargo") || name.starts_with("rust"),
        "golang" => {
            let version = name.strip_prefix("go-");
            version.is_some_and(|version| version.starts_with(|first: char| first.is_ascii_digit()))
        }
        "pypi" => name.starts_with("python") || name.starts_with("pypy"),
        _ => false,
    };
    let inputs = output.build_input_names.as_ref();
    inputs.is_none_or(|inputs| inputs.iter().any(is_toolchain))
}

fn output_has_unread_files(output: &DerivationFacts, ignore_static_libraries: bool) -> bool {
    let name = output_name(output);
    output.skipped_files.iter().any(|path| {
        let in_output = path.strip_prefix(name);
        in_output.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            && !is_package_lock_file(path)
            && !is_man_or_info_page(path)
            && !is_license_or_manifest(path)
            && !(ignore_static_libraries && is_static_library(path))
    })
}

pub(super) fn package_has_file_for_ecosystem(
    package: &PackageDraft<'_>,
    ecosystem: Option<&str>,
) -> bool {
    let is_listed = |name: &str| {
        let mut languages = ECOSYSTEM_LANGUAGES.iter();
        languages.any(|(listed, ..)| *listed == name)
    };
    let ecosystem = ecosystem.filter(|name| is_listed(name));
    let is_meant = |name: &str| ecosystem.is_none_or(|ecosystem| ecosystem == name);
    let mut outputs = package.derivation_outputs().iter();
    if is_meant("pypi") && uses_python_at_runtime(package)
        || outputs.any(|output| output_has_unread_files(output, true))
    {
        return true;
    }
    package.facts.files.iter().any(|file| {
        let ending = lowercase_extension(&file.path);
        let interpreter = file
            .interpreter
            .as_deref()
            .map(|path| split_store_path(path).1);
        let compiler = compiler_package_ecosystem(file);
        let mut languages = ECOSYSTEM_LANGUAGES.iter();
        archive_may_contain_programs(file) && !is_static_library(&file.path)
            || is_meant("pypi") && is_compiled_python_file(file)
            || file.interpreted && file.interpreter.is_none()
            || languages.any(|(name, endings, interpreters)| {
                let mut interpreters = interpreters.iter();
                is_meant(name)
                    && (endings.contains(&ending.as_str())
                        || compiler == Some(name)
                        || interpreter.is_some_and(|interpreter| {
                            interpreters.any(|name| interpreter.starts_with(name))
                        }))
            })
    })
}

pub(super) fn uses_dependency_attribute(output: &DerivationFacts) -> bool {
    let mut attributes = output.source_attributes.keys();
    attributes.any(|attribute| {
        let name = attribute.split('/').next().unwrap_or(attribute);
        name != "src" && !name.starts_with("srcs.")
    })
}

fn is_python_store_path(store_path: &str) -> bool {
    let (_, name) = split_store_path(store_path);
    name.starts_with("python") || name.starts_with("pypy")
}

fn is_python_script(file: &PackageFile) -> bool {
    file.path.ends_with(".py") || file.interpreted && file.interpreter.is_none()
}

fn is_compiled_python_file(file: &PackageFile) -> bool {
    let name = last_path_part(&file.path);
    let is_extension_module = name.ends_with(".so")
        && [".cpython-", ".abi3.", ".pypy"]
            .iter()
            .any(|mark| name.contains(mark));
    file.python_packaged
        || name.ends_with(".pyc")
        || is_extension_module
        || file.path.contains("/site-packages/")
}

fn uses_python_at_runtime(package: &PackageDraft<'_>) -> bool {
    let mut outputs = package.derivation_outputs().iter();
    outputs.any(|output| {
        let mut references = output.references.iter();
        references.any(|path| is_python_store_path(path))
    }) || package.facts.files.iter().any(is_python_script)
}

pub(super) fn compiler_package_ecosystem(file: &PackageFile) -> Option<&'static str> {
    match file.compiler.as_deref()?.split(' ').next()? {
        "rustc" => Some("cargo"),
        "go" => Some("golang"),
        _ => None,
    }
}

pub(super) fn lockfile_ecosystems((file, read): &ProgramLockFile) -> BTreeSet<&str> {
    if let Some(ecosystem) = detect_lockfile_ecosystem(&file.path) {
        return [ecosystem].into();
    }
    let packages = read.iter().flat_map(|read| &read.packages);
    packages
        .filter_map(|package| package.ecosystem.as_deref())
        .collect()
}
