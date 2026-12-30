/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::*;
use serde::{Deserialize, Serialize};

#[repr(i16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize, utoipa::ToSchema)]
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
pub enum ReleaseAttachmentStatus {
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 0)
    )]
    Waiting = 0,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 1)
    )]
    NoRelease = 1,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 2)
    )]
    Attached = 2,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 3)
    )]
    Failed = 3,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PublishSbomRequest {
    /// Required while the SBOM is incomplete. Customers see the reason in the file and on the customer page. Ignored for a complete SBOM.
    #[serde(default)]
    pub reason: Option<String>,
    /// A full commit hash. The response is `409` if the release and the commit differ.
    #[serde(default)]
    pub commit: Option<String>,
    /// The `evaluation` of the release SBOM that the user saw. The response is `409` with the code `release_changed_meanwhile` if the release has another build now.
    #[serde(default)]
    pub evaluation: Option<EvaluationId>,
    /// The `change_key` of the release SBOM that the user saw. The response is `409` with the code `release_changed_meanwhile` if anything in the SBOM changed since.
    #[serde(default)]
    pub change_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SeenRelease {
    pub release: ProductReleaseId,
    #[serde(default)]
    pub evaluation: Option<EvaluationId>,
    #[serde(default)]
    pub change_key: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PublishSbomsRequest {
    pub releases: Vec<ProductReleaseId>,
    /// The build and the `change_key` of the releases as the user saw them. The server won't publish a release when one of these values differs now and its result has the code `release_changed_meanwhile`. Releases without an entry here publish without this check. A release can have only one entry.
    #[serde(default)]
    pub seen_releases: Vec<SeenRelease>,
    /// Required while the SBOM is incomplete. Customers see the reason in the file and on the customer page. Ignored for a complete SBOM.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct BeforeAfterValue {
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PackageVersion {
    pub name: String,
    pub version: Option<String>,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ChangedPackageField {
    Name,
    Version,
    License,
    /// The license that the package states itself. `License` is the license that applies.
    DeclaredLicense,
    Creator,
    Purl,
    Cpe,
    SourceUrl,
    /// The values are `delivered`, `not_delivered` for needed software that is not part of the product and `build_only` for software that only the build needs.
    Delivery,
    /// `Dependencies` and `Files` occur only in `packages_by_change`.
    Dependencies,
    Files,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ValueChange {
    Added,
    Removed,
    Changed,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PackagesWithChange {
    pub field: ChangedPackageField,
    pub change: ValueChange,
    pub count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ChangedPackageValue {
    pub field: ChangedPackageField,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ChangedFileCounts {
    pub added: u32,
    pub removed: u32,
    /// Files with the same name and another checksum.
    pub changed: u32,
}

/// Each list has the first five package names in alphabetical order. The counts cover all of them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ChangedDependencies {
    pub added: Vec<String>,
    pub added_count: u32,
    pub removed: Vec<String>,
    pub removed_count: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ChangedPackage {
    pub name: String,
    pub version: Option<String>,
    pub values: Vec<ChangedPackageValue>,
    /// Null if the files of the package are the same in both SBOMs.
    pub files: Option<ChangedFileCounts>,
    /// Null if both SBOMs have the same dependencies. Dependencies are compared by name, without their version.
    pub dependencies: Option<ChangedDependencies>,
}

/// Each list has at most 200 packages in alphabetical order. The counts cover all packages.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PublishedSbomChanges {
    pub added: Vec<PackageVersion>,
    pub added_count: u32,
    pub removed: Vec<PackageVersion>,
    pub removed_count: u32,
    /// For more than 200 changed packages the list has packages for every entry of `packages_by_change`.
    pub changed: Vec<ChangedPackage>,
    pub changed_count: u32,
    /// Number of packages for each kind of change, over all changed packages. A package with several changes counts for each of them.
    pub packages_by_change: Vec<PackagesWithChange>,
    pub manufacturer: Option<BeforeAfterValue>,
    pub security_contact: Option<BeforeAfterValue>,
    /// The reason a build got exchanged after the release went public.
    pub exchange_reason: Option<BeforeAfterValue>,
    pub license_texts_changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PublishedSbom {
    pub document_version: u32,
    pub published_at: chrono::NaiveDateTime,
    /// Name of the user who published it. Null after the deletion of the account and if the caller is not a member of the project.
    pub published_by: Option<String>,
    /// Name of the project's API key that published it. Null when a user published it, after deletion of the key, and if the caller is not a member of the project.
    pub published_by_key: Option<String>,
    pub complete: bool,
    pub open_questions: u32,
    /// Number of packages whose dependency list is unknown in the files of this SBOM.
    pub unknown_dependency_package_count: u32,
    pub reason: Option<String>,
    pub cyclonedx_signature: Option<String>,
    pub spdx_signature: Option<String>,
    /// The keys that verify both signatures, in the format of `name:base64`. Null for an unsigned SBOM.
    pub public_key: Option<String>,
    /// Git tag of the build at the time of publishing, or a tag pushed later for the same commit. The files go only to the release of this tag on the Git host. Null for a build without a tag.
    pub build_git_tag_name: Option<String>,
    /// State of the files on the release of the Git host. `NoRelease` means that the Git host has no release for the tag yet. Null when the build has no tag, the product does not attach files or a newer SBOM replaced this one before the upload.
    pub attachment_status: Option<ReleaseAttachmentStatus>,
    /// The reason that the last upload to the Git host failed. The server can retry automatically for status `Waiting`.
    pub attachment_message: Option<String>,
    pub attachment_url: Option<String>,
    /// Changes since the previous SBOM of the release. First SBOMs of releases compare against the last published SBOM of the previous release. Null when no lower versions of the product have a published SBOM.
    pub changes: Option<PublishedSbomChanges>,
    /// The version of the previous release that `changes` can compare against. Use Null for comparison against the previous SBOM of the same release.
    pub previous_release_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PublishedSbomVersion {
    pub id: ReleasedSbomId,
    /// Version of the release.
    pub version: String,
    pub document_version: u32,
    pub published_at: chrono::NaiveDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ComparedSbom {
    pub version: String,
    pub document_version: u32,
}

/// Both values are null if the product has no published SBOM to compare with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct SbomComparisonReply {
    pub compared_with: Option<ComparedSbom>,
    pub changes: Option<PublishedSbomChanges>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct SbomPublishFailure {
    /// Machine-readable cause such as `nothing_changed`, `publish_reason_required` or `publish_only_complete`.
    pub code: String,
    pub message: String,
}

/// Exactly one of `published` and `failure` has a value.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ReleaseSbomResult {
    pub release: ProductReleaseId,
    pub published: Option<PublishedSbom>,
    pub failure: Option<SbomPublishFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct PublishedSbomRelease {
    pub id: ProductReleaseId,
    pub version: String,
    pub document_version: u32,
    pub published_at: chrono::NaiveDateTime,
    pub complete: bool,
    /// Number of questions that were open when this SBOM was published.
    pub open_questions: u32,
    /// Number of packages whose dependency list is unknown in the files of this SBOM.
    pub unknown_dependency_package_count: u32,
    pub reason: Option<String>,
    pub cyclonedx_signature: Option<String>,
    pub spdx_signature: Option<String>,
    /// Different releases can have a different key, for example after a change of the signing cache.
    pub public_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct CustomerPage {
    pub product: String,
    pub company: Option<String>,
    /// The manufacturer's normal contact if no security contact exists.
    pub security_contact: Option<String>,
    /// PGP public key of the security contact as armored text for encrypted reports about vulnerabilities. This is not the key for the file signatures.
    pub report_encryption_key: Option<String>,
    pub releases: Vec<PublishedSbomRelease>,
    pub more_releases: bool,
}
