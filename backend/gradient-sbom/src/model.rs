/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;
use std::{fmt, iter};

use serde::{Deserialize, Serialize};

use crate::answers::{
    AnswerField, EARLIER_ANSWER, LOCK_FILE_QUESTION_PREFIX, PRODUCT_LICENSE, PackageCurrentTexts,
};
use crate::matchable_package_identifiers::has_registry_distro_or_github_purl;
use crate::{LicenseExpression, LicenseFile};

#[derive(Debug, Clone, PartialEq, Default)]
pub struct BillOfMaterials {
    pub product: Option<CompanyProduct>,
    pub release: Option<ProductRelease>,
    pub manufacturer: Option<Manufacturer>,
    pub roots: Vec<String>,
    pub packages: Vec<PackageOrFile>,
    pub questions: Vec<OpenQuestion>,
    pub custom_licenses: Vec<CustomLicense>,
    pub closure_known: bool,
    pub closure_reasons: Vec<UnfixableGaps>,
    pub timed_out_lock_paths: Vec<String>,
    pub unread_lock_files_checksum: String,
}

/// Reasons for an incomplete package list that no answer can fix. In every other case a question is open.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnfixableGaps {
    NoRootPackage,
    RootPathWithoutFacts(String),
    UnneededPath(String),
    ProgramLockWithoutFacts(String),
    ReaderBusy(String),
}

impl BillOfMaterials {
    pub fn unread_lock_paths(&self) -> impl Iterator<Item = &str> {
        self.closure_reasons.iter().filter_map(|gap| match gap {
            UnfixableGaps::ReaderBusy(path) => Some(path.as_str()),
            _ => None,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PackageOrFile {
    pub id: String,
    pub answer_key: String,
    pub name: ValueWithSource<String>,
    pub version: Option<ValueWithSource<String>>,
    pub creator: Option<ValueWithSource<CreatorContact>>,
    pub declared_license: Option<LicenseExpression>,
    pub license: Option<ValueWithSource<LicenseExpression>>,
    pub purl: Option<String>,
    pub cpe: Option<String>,
    pub source_url: Option<String>,
    pub store_paths: Vec<String>,
    pub files: Vec<PackageFile>,
    pub license_files: Vec<LicenseFile>,
    pub depends_on: Vec<String>,
    pub dependencies_known: bool,
    pub uploaded_dependencies_incomplete: bool,
    pub delivered: bool,
    pub build_only: bool,
    pub current_texts: PackageCurrentTexts,
}

impl PackageOrFile {
    pub fn has_cpe_or_registry_or_github_purl(&self) -> bool {
        let purl = self.purl.as_deref();
        self.cpe.is_some() || purl.is_some_and(has_registry_distro_or_github_purl)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PackageFile {
    pub path: String,
    pub size: u64,
    pub executable: bool,
    pub archive: bool,
    pub structured: bool,
    pub static_binary: bool,
    pub python_packaged: bool,
    pub interpreted: bool,
    pub compiler: Option<String>,
    pub interpreter: Option<String>,
    pub sha512: Option<String>,
    pub download_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanyProduct {
    pub name: String,
    pub license: Option<LicenseExpression>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductRelease {
    pub version: Option<String>,
    pub commit: Option<String>,
    pub repository: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manufacturer {
    pub name: String,
    pub contact: String,
    pub security_contact: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CustomLicense {
    pub license_ref: String,
    pub name: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueWithSource<T> {
    pub value: T,
    pub source: ValueSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueSource {
    Answer {
        user: Option<String>,
        reason: Option<String>,
    },
    Manifest {
        path: String,
    },
    LockFile {
        path: String,
    },
    Nixpkgs,
    Derivation,
    SourceUrl,
    UploadedSbom,
    CompanyConfigBuild,
    FirstStoredDate,
    GradientKnowledge,
    TaskRepositoryCommit,
}

impl ValueSource {
    pub(crate) fn source_label(&self) -> &str {
        match self {
            Self::Manifest { path } | Self::LockFile { path } => path,
            Self::Answer { .. } => "answer",
            Self::Nixpkgs => "nixpkgs",
            Self::Derivation => ".drv",
            Self::SourceUrl => "source address",
            Self::UploadedSbom => "uploaded SBOM",
            Self::CompanyConfigBuild => "product",
            Self::FirstStoredDate => "first stored",
            Self::GradientKnowledge => "Gradient",
            Self::TaskRepositoryCommit => "repository",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CreatorContact {
    pub name: Option<String>,
    pub email_or_url: String,
}

impl fmt::Display for CreatorContact {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let address = &self.email_or_url;
        match &self.name {
            Some(name) => write!(formatter, "{name} <{address}>"),
            None => formatter.write_str(address),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LicenseOrCreatorSuggestion {
    pub value: String,
    pub found_in: String,
    pub confidence: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SuggestionSource {
    EarlierAnswer,
    ProductLicense,
    PackageMetadata,
    LicenseText,
}

impl LicenseOrCreatorSuggestion {
    pub fn sort_key(&self) -> SuggestionSource {
        match self.found_in.as_str() {
            _ if self.confidence.is_some() => SuggestionSource::LicenseText,
            EARLIER_ANSWER => SuggestionSource::EarlierAnswer,
            PRODUCT_LICENSE => SuggestionSource::ProductLicense,
            _ => SuggestionSource::PackageMetadata,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OpenQuestionKind {
    Manufacturer,
    MissingLicense,
    MissingCreator,
    UnknownLockFile,
    FailedLockFile {
        error: String,
    },
    LockFileTooLarge,
    SubfolderLockFileListsProgram,
    ProgramWithoutPackageList,
    RemainingSourceFolderFiles {
        lock_files: usize,
        programs: usize,
        lock_file_paths: Vec<String>,
        program_paths: Vec<String>,
    },
    StaticLibrariesLinked {
        libraries: Vec<String>,
        unreadable_libraries: Vec<String>,
    },
    SourceUnavailable,
    ChecksumUnavailable,
    RequiredSoftwareNotDelivered,
    MissingVersion,
    CorrectedSourceDiffers,
    AddedPackagesNeedReview,
}

impl OpenQuestionKind {
    pub(crate) fn contents_file_path(&self, question: &str) -> Option<String> {
        let is_file = !matches!(
            self,
            Self::StaticLibrariesLinked { .. }
                | Self::SourceUnavailable
                | Self::ChecksumUnavailable
                | Self::AddedPackagesNeedReview
                | Self::RemainingSourceFolderFiles { .. }
        );
        let path = question.strip_prefix(LOCK_FILE_QUESTION_PREFIX);
        is_file.then(|| path.unwrap_or(question).to_owned())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpenQuestion {
    pub package: String,
    pub kind: OpenQuestionKind,
    pub field: AnswerField,
    pub question: Option<String>,
    pub file: Option<String>,
    pub suggestions: Vec<LicenseOrCreatorSuggestion>,
    pub same_license_file: Vec<String>,
    pub other_package_ids: Vec<String>,
    pub package_question_names: Vec<(String, String)>,
    pub missing_dependency_names: Vec<String>,
}

impl OpenQuestion {
    pub fn asked_package_ids(&self) -> impl Iterator<Item = &str> {
        iter::once(&self.package)
            .chain(&self.other_package_ids)
            .map(String::as_str)
    }

    pub fn suggestion_values(&self) -> BTreeSet<String> {
        let is_license = matches!(
            self.field,
            AnswerField::License | AnswerField::DeclaredLicense
        );
        let license_of = |suggestion: &LicenseOrCreatorSuggestion| {
            let license = is_license.then(|| suggestion.value.parse::<LicenseExpression>().ok());
            license.flatten()
        };
        let metadata_licenses: Vec<_> = self
            .suggestions
            .iter()
            .filter(|suggestion| suggestion.sort_key() == SuggestionSource::PackageMetadata)
            .filter_map(license_of)
            .collect();
        // The text of a GNU license is the same for "only" and "or later", so a text match can't contradict package metadata.
        let is_text_of_metadata_license =
            |suggestion: &LicenseOrCreatorSuggestion, license: &LicenseExpression| {
                suggestion.sort_key() == SuggestionSource::LicenseText
                    && (metadata_licenses.iter()).any(|stated| stated.same_gnu_license(license))
            };
        self.suggestions
            .iter()
            .filter_map(|suggestion| match license_of(suggestion) {
                Some(license) if is_text_of_metadata_license(suggestion, &license) => None,
                Some(license) => Some(license.to_string()),
                None => Some(suggestion.value.clone()),
            })
            .collect()
    }

    pub fn suggestions_differ(&self) -> bool {
        self.suggestion_values().len() > 1
    }
}
