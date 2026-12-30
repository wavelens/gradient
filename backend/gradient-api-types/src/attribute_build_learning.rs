/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::ids::AttributeBuildLearningId;

use serde::{Deserialize, Serialize};

#[repr(i16)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[cfg_attr(
    feature = "server-only-sea-orm-and-trait-derives",
    derive(sea_orm::DeriveActiveEnum, sea_orm::EnumIter)
)]
#[cfg_attr(
    feature = "server-only-sea-orm-and-trait-derives",
    sea_orm(rs_type = "i16", db_type = "SmallInteger")
)]
#[serde(rename_all = "snake_case")]
pub enum PathChangeRule {
    #[default]
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 0)
    )]
    DecideFromLearnedResults = 0,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 1)
    )]
    AlwaysBuildAttributeOnPathChange = 1,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 2)
    )]
    IgnorePathChanges = 2,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfiguredPathRule {
    #[serde(default)]
    pub attributes: Vec<String>,
    pub path: String,
    pub rule: PathChangeRule,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, utoipa::ToSchema)]
pub struct AttributeRulesResponse {
    pub id: AttributeBuildLearningId,
    pub attribute: String,
    pub branch: String,
    pub latest_is_failure: bool,
    pub gradient_last_counted_at: Option<chrono::NaiveDateTime>,
    pub skippable_target_failures: i32,
    pub paths: Vec<PathRule>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, utoipa::ToSchema)]
pub struct PathRule {
    pub path: String,
    pub rule: PathChangeRule,
    /// Whether the rule is from `skip_path_rules` of the task. This endpoint can't change such rules.
    pub from_task: bool,
    pub count_children_separately: bool,
    pub successful_changes_since_failure: i32,
    /// Number of successful builds before changes under this path stop triggering a build. Null if changes always trigger a build, as with `flake.nix` or `flake.lock`.
    pub successful_builds_before_skip: Option<i32>,
    /// Whether a pull request that changes only this path can skip the build now.
    pub skip_build_now: bool,
    pub path_build_break_count: i32,
    pub last_build_failure_time: Option<chrono::NaiveDateTime>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, utoipa::ToSchema)]
pub struct SetAttributeRuleRequest {
    pub attribute_build_learning: AttributeBuildLearningId,
    pub path: String,
    pub rule: PathChangeRule,
}
