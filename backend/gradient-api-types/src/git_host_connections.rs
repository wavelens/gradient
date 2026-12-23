/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::*;

use serde::{Deserialize, Serialize};

#[repr(i16)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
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
#[serde(rename_all = "snake_case")]
pub enum DeliveryResult {
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 0)
    )]
    Queued = 0,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 1)
    )]
    Skipped = 1,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 2)
    )]
    NoMatchingTask = 2,
    #[default]
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 3)
    )]
    Ignored = 3,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 4)
    )]
    Refused = 4,
}

#[repr(i16)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Deserialize, Serialize, utoipa::ToSchema,
)]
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
#[serde(rename_all = "snake_case")]
pub enum RepositoryGrantSource {
    #[default]
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 0)
    )]
    Admin = 0,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 1)
    )]
    Upgrade = 1,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 2)
    )]
    StateFile = 2,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 3)
    )]
    WriteAccess = 3,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 4)
    )]
    AutoAddProject = 4,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GitHostConnectionOwner {
    Instance,
    Team { name: String },
    Project { name: String },
}

impl std::str::FromStr for GitHostConnectionOwner {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.split_once('/') {
            None if s == "instance" => Ok(Self::Instance),
            Some(("team", name)) if !name.is_empty() => Ok(Self::Team { name: name.into() }),
            Some(("project", name)) if !name.is_empty() => Ok(Self::Project { name: name.into() }),
            _ => Err(format!(
                "Set owner `{s}` to `instance`, `team/<name>`, or `project/<name>`."
            )),
        }
    }
}

impl std::fmt::Display for GitHostConnectionOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Instance => f.write_str("instance"),
            Self::Team { name } => write!(f, "team/{name}"),
            Self::Project { name } => write!(f, "project/{name}"),
        }
    }
}

#[derive(Deserialize, Serialize, Debug, utoipa::ToSchema)]
pub struct GitHostConnectionResponse {
    #[serde(flatten)]
    pub connection: GitHostConnectionSummary,
    pub has_secret: bool,
    pub has_access_token: bool,
    pub allowed_ips: Vec<String>,
    pub installation_id: Option<i64>,
    pub created_by: Option<UserId>,
    pub created_at: chrono::NaiveDateTime,
    pub generated_secret: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct GitHostConnectionSummary {
    pub id: GitHostConnectionId,
    pub owner: GitHostConnectionOwner,
    pub name: String,
    pub display_name: String,
    pub git_host_type: String,
    pub base_url: Option<String>,
    #[serde(default)]
    #[schema(required = false)]
    pub allowed_repository_hosts: Vec<String>,
    pub receives_events: bool,
    pub reports_status: bool,
    #[serde(default)]
    #[schema(required = false, default = false)]
    pub can_manage: bool,
    #[serde(default)]
    #[schema(required = false, default = false)]
    pub managed: bool,
    pub account_login: Option<String>,
    pub github_installation_id: Option<i64>,
    pub webhook_url: Option<String>,
    pub access_token_expires_at: Option<chrono::NaiveDateTime>,
    #[serde(default)]
    #[schema(required = false, default = false)]
    pub access_token_refreshes_automatically: bool,
    #[serde(default)]
    #[schema(required = false, default = false)]
    pub oauth2_sign_in: bool,
    pub last_delivery: Option<IncomingWebhookDeliveryResponse>,
    #[serde(default)]
    #[schema(required = false, default = 0)]
    pub refused_signature_count: i64,
    pub last_refused_signature_at: Option<chrono::NaiveDateTime>,
    pub last_status_post: Option<TaskCommitStatusPostAttempt>,
    #[serde(default)]
    #[schema(required = false, default = 0)]
    pub task_count: u64,
    pub repository_fit: Option<RepositoryFit>,
    pub auto_add_project: Option<String>,
    pub auto_add_task_defaults: Option<AutoAddedTaskDefaults>,
    #[serde(default)]
    #[schema(required = false, default = false)]
    pub pending_approval: bool,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct PendingInstallation {
    pub github_installation_id: i64,
    pub account_login: Option<String>,
    pub created_at: chrono::NaiveDateTime,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq, utoipa::ToSchema)]
#[cfg_attr(
    feature = "server-only-sea-orm-and-trait-derives",
    derive(sea_orm::FromJsonQueryResult)
)]
pub struct AutoAddedTaskDefaults {
    pub wildcard: Vec<String>,
    pub report_status: bool,
    pub triggers: Vec<crate::triggers::TriggerConfig>,
}

impl Default for AutoAddedTaskDefaults {
    fn default() -> Self {
        Self {
            wildcard: [
                "packages.*.*",
                "checks.*.*",
                "devShells.*.*",
                "nixosConfigurations.*.config.system.build.toplevel",
            ]
            .map(str::to_owned)
            .to_vec(),
            report_status: true,
            triggers: vec![
                crate::triggers::TriggerConfig::ReporterPush {
                    branches: Vec::new(),
                    tags: Vec::new(),
                    releases_only: false,
                    include_flake_inputs: false,
                    path_filter: Default::default(),
                },
                crate::triggers::TriggerConfig::ReporterPullRequest {
                    branches: Vec::new(),
                    actions: crate::triggers::default_pr_actions(),
                    require_approval: crate::triggers::default_require_approval(),
                    path_filter: Default::default(),
                },
            ],
        }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq, utoipa::ToSchema)]
pub struct RepositoryFit {
    pub fits: bool,
    pub can_be_selected: bool,
    pub reason: Option<String>,
    #[serde(default)]
    #[schema(required = false, default = false)]
    pub linked_account_can_grant: bool,
    /// An SSH repository host outside the allowed repository hosts of the connection. Add that host to the list and the repository can fit. Populate this field only for a caller who can change the connection, and only when the repository host and the connection host share a parent domain, such as ssh.example.com and git.example.com.
    #[serde(default)]
    #[schema(required = false)]
    pub missing_allowed_host: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, utoipa::ToSchema)]
pub struct GitHostConnectionTaskResponse {
    pub id: TaskId,
    pub project: String,
    pub name: String,
    pub display_name: String,
    pub repository: String,
    pub report_status: bool,
}

#[derive(Deserialize, Serialize, Debug, utoipa::ToSchema)]
pub struct GitHostConnectionTestResponse {
    pub success: bool,
    pub account: Option<String>,
    pub error: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct IncomingWebhookDeliveryResponse {
    pub id: IncomingWebhookDeliveryId,
    pub event: String,
    pub status_code: i16,
    pub result: DeliveryResult,
    pub detail: Option<String>,
    pub repository: Option<String>,
    pub tasks_scanned: i32,
    pub queued: i32,
    pub created_at: chrono::NaiveDateTime,
}

#[derive(Deserialize, Serialize, Debug, utoipa::ToSchema)]
pub struct CreateGitHostConnectionRequest {
    pub name: GitHostConnectionName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub git_host_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Additional hostnames that repository URLs of tasks can use on this connection, besides the host of the base URL. Set this field if the git service can serve repositories from a host other than the API host, for example SSH on ssh.example.com. GitHub connections accept ssh.github.com without this setting. Gradient ignores the port in repository URLs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_repository_hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    #[serde(default = "default_true")]
    pub receives_events: bool,
    #[serde(default)]
    pub reports_status: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_ips: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation_id: Option<i64>,
    /// Only connections to a GitHub App accept this field. API requests use the field to set the project where Gradient can add a task for each repository in an installation with a flake.nix file and no task yet. Callers need permission to create tasks in that project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_add_project: Option<String>,
    /// Only GitHub App connections accept this field. This field can configure tasks that Gradient can add later to new repositories. Omit this field to use server defaults. `post_request` triggers need a secret and fail validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_add_task_defaults: Option<AutoAddedTaskDefaults>,
}

#[derive(Deserialize, Serialize, Debug, Default, utoipa::ToSchema)]
pub struct PatchGitHostConnectionRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<GitHostConnectionName>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_host_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Omit this field to keep the current list. Pass a list to replace the whole list. Pass an empty list to remove all extra hosts. Connections for a GitHub App accept this field too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_repository_hosts: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_ips: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receives_events: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reports_status: Option<bool>,
    /// Omitted fields leave settings unchanged. Set a project name to have Gradient add a task in that project for each repository in an installation of the GitHub App. Repositories with a flake.nix file and no existing task receive a task. Set JSON null to turn this off. Callers require permission to create tasks in that project.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_add_project: Option<Option<String>>,
    /// Omit this field to keep the current defaults. Defaults in this field replace all three values of tasks that are later added by Gradient for new repositories. Existing tasks keep their values. `post_request` triggers need a secret, so they fail validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_add_task_defaults: Option<AutoAddedTaskDefaults>,
}

#[derive(Deserialize, Serialize, Debug, utoipa::ToSchema)]
pub struct CreateRepositoryGrantRequest {
    pub project: String,
    pub repository_owner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_name: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, utoipa::ToSchema)]
pub struct RepositoryGrantResponse {
    pub id: GitHostConnectionRepositoryGrantId,
    pub project: ProjectId,
    pub project_name: Option<String>,
    pub repository_owner: String,
    pub repository_name: Option<String>,
    pub source: RepositoryGrantSource,
    pub created_by: Option<UserId>,
    pub created_at: chrono::NaiveDateTime,
}
