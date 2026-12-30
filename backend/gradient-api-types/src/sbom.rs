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
pub enum ReleaseReadFailure {
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 0)
    )]
    NotBuilt = 0,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 1)
    )]
    FilesNotReadable = 1,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 2)
    )]
    ReadingError = 2,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReleaseState {
    NoFinishedBuild,
    BuildRemoved,
    Waiting {
        /// No connected worker can read the packages.
        no_worker: bool,
    },
    Reading {
        done: u64,
        total: u64,
    },
    Failed {
        message: String,
        failure: ReleaseReadFailure,
    },
    Ready {
        open_questions: u32,
        /// The number of open questions can still change. The server hasn't read every lock file yet, or the reader of a file took too long.
        open_questions_can_change: bool,
        /// The server hasn't read every lock file yet, so it refuses to publish the SBOM. A file whose reader took too long doesn't count.
        #[serde(default)]
        has_unread_lock_files: bool,
        /// False while an open question can still add packages, or if a store path of the release has no known package.
        all_packages_known: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct UnreadableBuild {
    pub commit: String,
    pub failure: ReleaseReadFailure,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct NewestPublishedDocument {
    pub document_version: u32,
    pub published_at: chrono::NaiveDateTime,
    /// Number of questions that were open when this SBOM was published.
    pub open_questions: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ReleaseSummary {
    pub id: ProductReleaseId,
    pub product: ProductId,
    pub version: Option<String>,
    pub evaluation: Option<EvaluationId>,
    pub packages: Vec<String>,
    pub reading_newer_build: bool,
    /// The latest build that failed to read. Other values still represent the old build.
    pub failed_newest_commit: Option<UnreadableBuild>,
    pub commit: Option<String>,
    pub git_ref: Option<String>,
    /// Git tag that the build of this release started from. Also set for a release that a person created by hand from a build of a tag. Null for a build from a branch, or if another release of the product already has the tag.
    pub git_tag_name: Option<String>,
    pub state: ReleaseState,
    pub published: Option<NewestPublishedDocument>,
    pub changed_since_published: bool,
    pub unlisted_reason: Option<String>,
    /// Null if the caller is not a member of the project, if an API key created the release, or after the deletion of the user.
    pub created_by: Option<String>,
    /// Name of the API key that created the release. Null if a user created it, after the deletion of the key and if the caller is not a member of the project.
    pub created_by_key: Option<String>,
    /// The tag for this release was built again from another commit.
    pub uses_older_tag_build: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ProductResponse {
    pub id: ProductId,
    pub name: String,
    pub customer_url: String,
    pub packages: Vec<String>,
    pub tag_patterns: Vec<String>,
    pub next_release_branch: Option<String>,
    pub publish_only_when_complete: bool,
    pub attach_to_git_host_release: bool,
    pub public_page: bool,
    pub managed: bool,
    /// Whether triggers for a task build tags that match `tag_patterns`.
    pub builds_tags: bool,
    /// Whether active triggers build `next_release_branch`. Triggers without a branch of their own build the default branch of the repository. This value is true until the first evaluation of such a trigger can show which branch is the default branch.
    pub builds_next_release_branch: bool,
    pub receives_git_host_events: bool,
    /// Latest 10 releases plus all older releases with no published SBOM and any of 5 problems: failure, deleted build, unresolved question, unknown package, unread lockfile.
    pub releases: Vec<ReleaseSummary>,
    pub more_releases: bool,
    /// Whether any release of the product has a published SBOM, including releases that are not in `releases`.
    pub has_published_sbom: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct TagEvaluation {
    pub tag: String,
    pub evaluation: EvaluationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct TaskProductsResponse {
    pub building_tags: Vec<TagEvaluation>,
    pub products: Vec<ProductResponse>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ProjectProduct {
    pub id: ProductId,
    pub name: String,
    pub task: String,
    pub task_display_name: String,
    pub next_release_branch: Option<String>,
    pub builds_next_release_branch: bool,
    pub newest_release: Option<ReleaseSummary>,
    pub next_release: Option<ReleaseSummary>,
    /// Number of releases with a version older than `newest_release` that need work. A release needs work if it has no published SBOM and has a failed read, a deleted build, an open question, or an unknown package.
    pub older_releases_to_fix: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ProductReleasesResponse {
    pub releases: Vec<ReleaseSummary>,
    pub more_releases: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct TagBuildsResponse {
    pub builds_tags: bool,
    pub receives_git_host_events: bool,
    pub initial_branch: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProductRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packages: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_patterns: Option<Vec<String>>,
    /// The branch for the latest build as the next release. Use `null` to turn this off and delete the next release.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub next_release_branch: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish_only_when_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attach_to_git_host_release: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_page: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseProduct {
    Existing(ProductId),
    New(ProductRequest),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ReleaseRequest {
    pub product: ReleaseProduct,
    pub version: String,
    pub evaluation: EvaluationId,
    pub packages: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleasePatchRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluation: Option<EvaluationId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packages: Option<Vec<String>>,
    /// Required for releases that contain a published SBOM. The next published SBOM records this reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct UnlistedReasonRequest {
    /// Reason why customers no longer see this release. `null` shows the release again.
    pub reason: Option<String>,
}
