/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::{
    EvaluationId, GitHostConnectionId, ProjectGitRepositoryId, ProjectId, ServerInstanceId, TaskId,
    UserId,
};
pub use gradient_api_types::{ConcurrencyPolicy, ConfiguredPathRule, PathChangeRule, TaskKind};

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "task")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: TaskId,
    pub project: ProjectId,
    #[sea_orm(indexed)]
    pub name: String,
    pub active: bool,
    pub display_name: String,
    #[sea_orm(column_type = "Text")]
    pub description: String,
    pub repository: String,
    pub wildcard: String,
    pub last_evaluation: Option<EvaluationId>,
    pub last_check_at: NaiveDateTime,
    pub force_evaluation: bool,
    pub created_by: Option<UserId>,
    pub created_at: NaiveDateTime,
    pub managed: bool,
    pub keep_evaluations: i32,
    pub concurrency: ConcurrencyPolicy,
    pub wait_for_workers: bool,
    pub retry_failed_builds: bool,
    pub sign_outputs: bool,
    pub multi_node_evaluation: bool,
    pub exec_enabled: bool,
    pub only_evaluate: bool,
    pub restrict_evaluation_fetches: bool,
    pub extra_allowed_uri_prefixes: Vec<String>,
    pub auto_learn_wildcards: Vec<String>,
    pub enable_compile_cache: bool,
    #[sea_orm(column_type = "JsonBinary")]
    pub skip_path_rules: SkipPathRules,
    pub last_fetch_at: Option<NaiveDateTime>,
    pub last_fetch_ok_at: Option<NaiveDateTime>,
    #[sea_orm(column_type = "Text", nullable)]
    pub last_fetch_error: Option<String>,
    pub git_host_connection: Option<GitHostConnectionId>,
    pub report_status: bool,
    pub kind: TaskKind,
    pub channel_branch: Option<String>,
    pub deleting_server_instance: Option<ServerInstanceId>,
    pub deleting_run_id: Option<Uuid>,
    pub source_repository: Option<ProjectGitRepositoryId>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, FromJsonQueryResult)]
pub struct SkipPathRules(pub Vec<ConfiguredPathRule>);

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::project::Entity",
        from = "Column::Project",
        to = "super::project::Column::Id"
    )]
    Project,
    #[sea_orm(
        belongs_to = "super::user::Entity",
        from = "Column::CreatedBy",
        to = "super::user::Column::Id"
    )]
    CreatedBy,
    #[sea_orm(
        belongs_to = "super::evaluation::Entity",
        from = "Column::LastEvaluation",
        to = "super::evaluation::Column::Id"
    )]
    LastEvaluation,
    #[sea_orm(
        belongs_to = "super::project_git_repository::Entity",
        from = "Column::SourceRepository",
        to = "super::project_git_repository::Column::Id",
        on_delete = "SetNull"
    )]
    SourceRepository,
}

impl ActiveModelBehavior for ActiveModel {}

impl From<&Model> for gradient_api_types::TaskRepositoryFetchStatus {
    fn from(task: &Model) -> Self {
        match (task.last_fetch_at, &task.last_fetch_error) {
            (None, _) => Self::Unchecked,
            (Some(_), Some(_)) => Self::Failing,
            (Some(_), None) => Self::Verified,
        }
    }
}
