/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::answers::PackageFieldOverride;
use crate::model::{CompanyProduct, CustomLicense, Manufacturer, PackageFile, ProductRelease};
use crate::{DetectedLicense, NixMetaLicense, PackageLicenseAuthorRepository};

#[derive(Debug, Clone, Default)]
pub struct MergeSbomInput {
    pub product: Option<CompanyProduct>,
    pub release: Option<ProductRelease>,
    pub manufacturer: Option<Manufacturer>,
    pub root_paths: Vec<String>,
    pub derivations: Vec<DerivationFacts>,
    pub lock_packages: Vec<(
        LockFileAndProgram,
        Result<LockFileReadResult, UnreadLockFileReason>,
    )>,
    pub overrides: Vec<PackageFieldOverride>,
    pub custom_licenses: Vec<CustomLicense>,
    pub unavailable_paths: BTreeSet<String>,
    pub file_patterns: Vec<ProjectFilePattern>,
    pub named_package_outputs: BTreeMap<String, Vec<String>>,
    pub include_build_dependencies: bool,
}

#[derive(Debug, Clone)]
pub struct DerivationFacts {
    pub drv_path: Option<String>,
    pub store_path: String,
    pub pname: String,
    pub has_own_pname: bool,
    pub version: Option<String>,
    pub shipped: bool,
    pub has_source: bool,
    pub source_in_repository: bool,
    pub has_links_to_other_packages: bool,
    pub only_linked_package: Option<String>,
    pub build_folders: Option<String>,
    pub build_command_hash: Option<String>,
    pub source_attributes: BTreeMap<String, String>,
    pub first_stored: DateTime<Utc>,
    pub linked_libraries: Vec<String>,
    pub unread_static_library_paths: Vec<String>,
    pub server_reads_static_libs: bool,
    pub nix_license: NixMetaLicense,
    pub homepage: Option<String>,
    pub copied_from_pname: Option<String>,
    pub source_urls: Vec<String>,
    pub derivation_source_urls: Vec<String>,
    pub cpe: Option<String>,
    pub purls: Vec<String>,
    pub files: Vec<PackageFile>,
    pub static_packages: Vec<String>,
    pub license_files: Vec<LicenseFile>,
    pub source_tree_license_files: Option<Vec<LicenseFile>>,
    pub source_root_manifests: Vec<ManifestFile>,
    pub skipped_files: Vec<String>,
    pub read_stopped_at_size_limit: bool,
    pub unreadable: bool,
    pub source_executables: BTreeSet<String>,
    pub windows_program_paths: BTreeSet<String>,
    pub main_and_additional_ecosystems_by_source: Option<BTreeMap<String, SourceEcosystemSets>>,
    pub output_ecosystems: Option<BTreeSet<String>>,
    pub may_contain_windows_program: bool,
    pub is_fixed_output: bool,
    pub build_input_names: Option<BTreeSet<String>>,
    pub second_level_build_input_names: BTreeSet<String>,
    pub recipe_folder_entry_names: Option<BTreeSet<String>>,
    pub download_and_result_names: Option<BTreeSet<String>>,
    pub references: Vec<String>,
    pub build_inputs: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceEcosystemSets {
    pub main_source_ecosystems: BTreeSet<String>,
    pub other_source_ecosystems: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectFilePattern {
    pub file_pattern: String,
    pub executable: bool,
    pub archive: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LicenseFile {
    pub path: String,
    pub sha256: String,
    pub detected: Option<DetectedLicense>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestFile {
    pub path: String,
    pub sha256: String,
    pub package: PackageLicenseAuthorRepository,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LockFileAndProgram {
    /// Paths start with an output name or a source attribute, such as `out/bin/gateway` or `src/custom.lock`.
    pub path: String,
    pub sha256: String,
    pub program_drv_path: Option<String>,
    pub unread_lines_text: String,
    pub in_subfolder: bool,
    pub reader_configured: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnreadLockFileReason {
    NoReader,
    TooLarge,
    TooManyFiles,
    TooManyPackages,
    ReaderBusy,
    ReleaseTimeUsedUp,
    ReaderTimedOut(String),
    Failed(String),
}

impl UnreadLockFileReason {
    pub fn is_not_read_yet(&self) -> bool {
        matches!(self, Self::ReaderBusy | Self::ReleaseTimeUsedUp)
    }

    pub(crate) fn name_without_error(&self) -> &'static str {
        match self {
            Self::NoReader => "no_reader",
            Self::TooLarge => "too_large",
            Self::TooManyFiles => "too_many_files",
            Self::TooManyPackages => "too_many_packages",
            Self::ReaderBusy | Self::ReleaseTimeUsedUp => "not_read_yet",
            Self::ReaderTimedOut(_) => "reader_timed_out",
            Self::Failed(_) => "failed",
        }
    }
}

pub const UNREAD_LOCK_FILE_REASON: &str = "The file remained unread.";
pub const MAX_FILES_ASKED_PER_PACKAGE: usize = 20;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct LockFileReadResult {
    pub packages: Vec<LockFilePackage>,
    #[serde(default)]
    pub unread_lines: Vec<u32>,
    #[serde(default)]
    pub has_no_versions: bool,
    #[serde(default)]
    pub records_dependencies: bool,
    #[serde(default)]
    pub main_dependencies_incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct LockFilePackage {
    pub ecosystem: Option<String>,
    pub name: String,
    #[serde(default)]
    pub version: String,
    pub license: Option<String>,
    pub author: Option<String>,
    pub repository: Option<String>,
    pub source: Option<String>,
    pub checksum: Option<String>,
    #[serde(skip)]
    pub license_files: Vec<LicenseFile>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub optional_dependencies: Vec<String>,
    #[serde(default)]
    pub dependencies_incomplete: bool,
    pub purl: Option<String>,
    pub cpe: Option<String>,
    pub declared_license: Option<String>,
    #[serde(default)]
    pub files: Vec<PackageFile>,
}

impl From<gradient_lockfile_reader::LockFileReadResult> for LockFileReadResult {
    fn from(read: gradient_lockfile_reader::LockFileReadResult) -> Self {
        Self {
            packages: read.packages.into_iter().map(Into::into).collect(),
            unread_lines: read.unread_lines,
            has_no_versions: read.has_no_versions,
            records_dependencies: read.records_dependencies,
            main_dependencies_incomplete: false,
        }
    }
}

impl From<gradient_lockfile_reader::LockFilePackage> for LockFilePackage {
    fn from(package: gradient_lockfile_reader::LockFilePackage) -> Self {
        Self {
            ecosystem: package.ecosystem,
            name: package.name,
            version: package.version,
            license: package.license,
            author: package.author,
            repository: package.repository,
            source: package.source,
            checksum: package.checksum,
            dependencies: package.dependencies,
            optional_dependencies: package.optional_dependencies,
            ..Default::default()
        }
    }
}
