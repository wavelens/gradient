/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[repr(i16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "server-only-sea-orm-and-trait-derives",
    derive(
        sea_orm::DeriveActiveEnum,
        sea_orm::EnumIter,
        num_enum::IntoPrimitive,
        num_enum::TryFromPrimitive
    )
)]
#[cfg_attr(
    feature = "server-only-sea-orm-and-trait-derives",
    sea_orm(rs_type = "i16", db_type = "SmallInteger")
)]
pub enum PackageField {
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 0)
    )]
    Name = 0,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 1)
    )]
    License = 1,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 2)
    )]
    DeclaredLicense = 2,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 3)
    )]
    Creator = 3,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 4)
    )]
    Version = 4,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 5)
    )]
    Purl = 5,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 6)
    )]
    Cpe = 6,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 7)
    )]
    SourceUrl = 7,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 8)
    )]
    Contents = 8,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 9)
    )]
    Included = 9,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 10)
    )]
    AddedPackages = 10,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct AnswerCounts {
    pub done: u32,
    pub total: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ReleaseSbomProgress {
    pub licenses: AnswerCounts,
    pub creators: AnswerCounts,
    pub contents: AnswerCounts,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct LicenseExpressionCount {
    pub expression: String,
    pub packages: u32,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct SuggestedAnswer {
    pub value: String,
    pub found_in: String,
    /// How sure the license detection is, from 0 to 1. Null for values that were not detected from a text.
    pub confidence: Option<f32>,
    /// This field is true for license text that isn't a valid SPDX expression. The server does not accept such text as an answer.
    pub invalid_spdx_expression: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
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
    /// Counts include all files. Each list can store at most 200 paths.
    RemainingSourceFolderFiles {
        lock_files: u32,
        programs: u32,
        lock_file_paths: Vec<String>,
        program_paths: Vec<String>,
    },
    StaticLibrariesLinked {
        libraries: Vec<String>,
        /// Names from `libraries` that the server could not read. Unknown whether they contain static libraries.
        unreadable_libraries: Vec<String>,
    },
    SourceUnavailable,
    ChecksumUnavailable,
    RequiredSoftwareNotDelivered,
    MissingVersion,
    CorrectedSourceDiffers,
    AddedPackagesNeedReview,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AnswerScope {
    AllProducts,
    ThisReleaseOnly,
    ThisReleaseAndLater {
        /// Next higher version that exists. The answer does not apply to that version. Null if the answer applies to all later releases.
        below_version: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct OpenQuestion {
    /// Id of the package in `packages`, or `product` for a question about the whole product.
    pub package: String,
    pub kind: OpenQuestionKind,
    pub field: PackageField,
    pub question: Option<String>,
    pub file: Option<String>,
    pub has_lock_file: bool,
    pub suggestions: Vec<SuggestedAnswer>,
    /// True if the `suggestions` values differ. Licenses use SPDX expressions for the comparison.
    pub suggestions_differ: bool,
    /// These packages also appear in the question. A single answer to `package` is enough to close the question for all of those packages.
    pub other_package_ids: Vec<String>,
    /// Other packages with the same license file and the same suggestion. Use the same answer for them too. Empty if the suggestions for `package` differ.
    pub same_license_file: Vec<String>,
    pub missing_dependency_names: Vec<String>,
    /// The releases that the answer to this question can apply to.
    pub release_scope: AnswerScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PackageRow {
    pub id: String,
    pub name: String,
    /// Null for a package without a version, even if the SBOM file shows the date of its first build instead.
    pub version: Option<String>,
    pub license: Option<String>,
    pub creator: Option<String>,
    pub depends_on: Vec<String>,
    pub question_count: u32,
    pub delivered: bool,
    /// Packages are outputs of the company's Nix configuration. Their values come from product and project settings.
    pub from_product_settings: bool,
    /// True if a license lookup can query the license database for this package.
    pub license_lookup_available: bool,
    /// Exported SBOM files mark the dependency list of this package as unknown. No open questions exist about this.
    pub dependencies_unknown: bool,
    /// No complete CPE and no Package URL of a package registry, a Linux distribution or GitHub. Vulnerability scanners can't match such a package.
    pub lacks_cpe_and_registry: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UnknownDependencyReason {
    /// The package is not part of the delivery, so Gradient does not look into it.
    NotDelivered,
    /// The caches don't have a store path that this package or its contents need, or the path belongs to no package.
    StorePathNotAssignedOrCached,
    /// A file with a list of packages doesn't include all their dependencies. For example `go.sum` or `vendor/modules.txt`.
    MissingDependencies {
        path: String,
    },
    UploadedSbom,
    TypedInForm,
    SourceWithoutDependencyInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ReleaseVersion {
    pub id: ProductReleaseId,
    /// Null for the next release.
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ReleaseSbomResponse {
    /// The evaluation that built the packages on this page. Send the value with every answer, upload and undo operation. Cleanup can delete the build and the value is null from then on.
    pub evaluation: Option<EvaluationId>,
    /// Changes when a value on the page changes. Send it with every answer, upload, undo and publish, so the server can tell whether something changed after you loaded the page. Null if the page has no packages. Publishing with a value from a page with `packages_being_read` or with entries in `unread_lock_files` gets `409`.
    pub change_key: Option<String>,
    pub state: ReleaseState,
    /// Whether a re-read of the packages for this release is in progress on the server. The previous result is on the page until completion of the re-read.
    pub packages_being_read: bool,
    /// The host of the license database, for users with the `editProducts` permission. Null for everyone else and if an administrator disabled lookups.
    pub license_lookup_host: Option<String>,
    pub product_license: Option<String>,
    pub totals: ReleaseSbomProgress,
    pub licenses: Vec<LicenseExpressionCount>,
    pub questions: Vec<OpenQuestion>,
    /// Ids of the packages that the release was created from.
    pub roots: Vec<String>,
    pub packages: Vec<PackageRow>,
    /// Paths of lock files that the server could not read yet. The server was busy or the release hit the limit for read time. Packages from these files are absent. Later requests make the server try them again. Files where the reader took too long do not appear in this list. A question at `questions` for that file can identify the reason.
    pub unread_lock_files: Vec<String>,
    /// The release where changes to the product license or the package list apply.
    pub release_scope: AnswerScope,
    /// Releases of the product in ascending order of their version, with the next release last. A page can use the order to name the releases that get an answer.
    pub releases_by_version: Vec<ReleaseVersion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ValueOrigin {
    Answer {
        /// Name of the user who saved the answer. Null after the deletion of the account and if the caller is not a member of the project.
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
    ProductSettings,
    FirstStoredDate,
    GradientKnowledge,
    TaskRepositoryCommit,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PackageValueWithSource {
    pub value: String,
    pub source: ValueOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct CreatorWithSource {
    pub name: Option<String>,
    pub email_or_url: String,
    pub source: ValueOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PackageFile {
    pub path: String,
    pub size: u64,
    pub executable: bool,
    pub archive: bool,
    pub sha512: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PackageLicenseFile {
    pub path: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct RegistryPage {
    pub registry: String,
    pub address: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct SbomPackageDetails {
    pub id: String,
    pub name: PackageValueWithSource,
    pub version: Option<PackageValueWithSource>,
    pub license: Option<PackageValueWithSource>,
    pub declared_license: Option<String>,
    pub creator: Option<CreatorWithSource>,
    pub purl: Option<String>,
    pub cpe: Option<String>,
    pub source_url: Option<String>,
    /// Page of the package on its public registry. Null unless the lock file proves that the package comes from there.
    pub registry_page: Option<RegistryPage>,
    pub store_paths: Vec<String>,
    /// The first 1000 files. `file_count` has the number of all files.
    pub files: Vec<PackageFile>,
    pub file_count: u32,
    /// Package IDs on the shortest path from a release package to this package, inclusive of both ends. Empty when no packages depend on this.
    pub path_from_product: Vec<String>,
    pub depends_on: Vec<String>,
    /// Why the dependencies of the package are unknown. Null unless `dependencies_unknown` is true for the package.
    pub unknown_dependency_reason: Option<UnknownDependencyReason>,
    pub delivered: bool,
    pub license_files: Vec<PackageLicenseFile>,
    /// The answers that currently apply to this package.
    pub answers: Vec<HistoryAnswer>,
    /// The release that a change to a package value can apply to.
    pub release_scope: AnswerScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AnswerRequest {
    /// Package id from the SBOM of the release, or `product` for an answer about the whole product.
    pub package: String,
    pub field: PackageField,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// A text for most fields. `null` as `version` for a package without a version. `false` as `included` for a package that is not part of the product. For `contents` one of `"no_other_packages"`, `"lists_no_packages"`, `"use_lock_file"`, `"unread_lines_are_no_packages"`, `{"package": name}`, `{"packages": [...]}` or `{"libraries": [...]}`. For `added_packages` a list of packages.
    pub value: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AnswersRequest {
    #[serde(deserialize_with = "Option::deserialize")]
    #[schema(required = true)]
    pub evaluation: Option<EvaluationId>,
    /// The `change_key` of the page or of the last reply. All packages appear in the reply if this value is missing or another user changed something after that.
    #[serde(default)]
    pub change_key: Option<String>,
    pub answers: Vec<AnswerRequest>,
    /// Releases of the same product that get the same answers. Only allowed for the product license, `included` and `added_packages`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_release_ids: Vec<ProductReleaseId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UndoAnswersRequest {
    #[serde(deserialize_with = "Option::deserialize")]
    #[schema(required = true)]
    pub evaluation: Option<EvaluationId>,
    /// The `change_key` of the page or of the last reply. All packages appear in the reply if this value is missing or another user changed something after that.
    #[serde(default)]
    pub change_key: Option<String>,
}

/// Only new and changed packages appear, unless `all_packages_returned` is true. All other fields contain values for the entire release.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ChangedSbomPage {
    #[serde(flatten)]
    pub page: ReleaseSbomResponse,
    /// `true` if all packages in the release appear in `packages`, not only the changed packages. Three cases set this flag. Another user changed something in the meantime. The request did not include `change_key`. The list of unread lock files changed. The client can then replace the entire package list. `removed_packages` is empty.
    pub all_packages_returned: bool,
    pub removed_packages: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct SaveAnswersResponse {
    pub answer_group_id: Uuid,
    pub sbom: ChangedSbomPage,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AnswerSummary {
    Text { text: String },
    NoVersion,
    NotPartOfProduct,
    NoOtherPackages,
    ListsNoPackages,
    UseLockFile,
    UnreadLinesAreNoPackages,
    Package { name: String },
    Packages { package_count: u32 },
    UploadedSbom { package_count: u32 },
    Libraries { names: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct HistoryAnswer {
    /// Package kind and name without a version, for example `cargo:ring`, or `product`.
    pub package: String,
    pub field: PackageField,
    pub question: Option<String>,
    pub value: AnswerSummary,
    pub reason: Option<String>,
    /// The question that this answer closed, with all its choices, so that a user can change the answer. Only set in `answers` of the package details and only for a question about the contents of the package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub displayed_question: Option<OpenQuestion>,
    /// The full content of the saved value, in the same format as `value` for a new answer (example: `{"libraries": ["zlib"]}`). Only set together with `displayed_question` and for the field `added_packages`. Uploaded SBOMs omit this field. The value can get very large.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_typed_value: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct AnswerGroup {
    pub answer_group_id: Uuid,
    /// Name of the user who saved the answers. Null after the deletion of the account and if the caller is not a member of the project.
    pub user: Option<String>,
    pub created_at: chrono::NaiveDateTime,
    /// Name of the user who undid the answers. Null after the deletion of the account and if the caller is not a member of the project. `undone_at` shows whether someone undid the answers.
    pub undone_by: Option<String>,
    pub undone_at: Option<chrono::NaiveDateTime>,
    pub release_scope: AnswerScope,
    /// Versions of the other releases that have the same answers. `release_scope` does not include them. Undo removes the answers from them too. Null stands for the next release.
    pub other_releases: Vec<Option<String>>,
    pub answers: Vec<HistoryAnswer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct SbomPreview {
    /// Null unless the contents of the file name the product.
    pub product_name: Option<String>,
    pub product_version: Option<String>,
    pub package_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LicenseLookupRequest {
    /// Package ids from the SBOM of the release.
    pub packages: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct LicenseLookupAnswer {
    pub package: String,
    pub license: Option<String>,
    /// Owner of the source repository, as `name <address>`.
    pub creator: Option<String>,
    /// Source repository that the creator comes from. Null without a creator.
    pub creator_repository: Option<String>,
    /// The license database gave no answer for this package, for example because of an outage. The caller can try again.
    pub retryable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ColumnDelimiter {
    Whitespace,
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LockColumnMeaning {
    Name,
    Version,
    NameAndVersion { separator: String },
    License,
    Creator,
    Source,
    Checksum,
    Ignore,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct TextLockReadSettings {
    pub separator: ColumnDelimiter,
    pub columns: Vec<LockColumnMeaning>,
    #[serde(default)]
    pub comment_prefixes: Vec<String>,
    #[serde(default)]
    pub dependency_line_prefix: Option<String>,
    #[serde(default)]
    pub ecosystem: Option<String>,
    #[serde(default)]
    pub without_versions: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LockFilePreviewRequest {
    pub package: String,
    /// The value of `file` in the open question of the package.
    pub file: String,
    /// The server can use settings inferred from the file text when no settings exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<TextLockReadSettings>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PreviewPackage {
    pub name: String,
    pub version: String,
    pub license: Option<String>,
    pub creator: Option<String>,
    pub dependencies: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct LockFilePreview {
    /// The first 50 lines of the file.
    pub lines: Vec<String>,
    /// The first 50 packages. `package_count` has the number of all packages in the file.
    pub packages: Vec<PreviewPackage>,
    pub package_count: u32,
    pub unread_lines: Vec<u32>,
    pub error: Option<String>,
    pub guess: TextLockReadSettings,
}
