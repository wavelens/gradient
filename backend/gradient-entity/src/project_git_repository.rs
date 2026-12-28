/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;

use crate::ids::{GitHostConnectionId, ProjectGitRepositoryId, ProjectId, UserId};

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "project_git_repository")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: ProjectGitRepositoryId,
    pub project: ProjectId,
    #[sea_orm(column_type = "Text")]
    pub repository: String,
    pub git_host_connection: Option<GitHostConnectionId>,
    pub github_app_has_no_access: bool,
    pub managed: bool,
    pub created_by: Option<UserId>,
    pub created_at: NaiveDateTime,
    pub latest_sync_id: Option<Uuid>,
    #[sea_orm(column_type = "Text", nullable)]
    pub last_applied_commit_hash: Option<String>,
    pub gradient_sync_finished_at: Option<NaiveDateTime>,
    #[sea_orm(column_type = "Text", nullable)]
    pub last_sync_error: Option<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub last_failed_commit_hash: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::project::Entity",
        from = "Column::Project",
        to = "super::project::Column::Id",
        on_delete = "Cascade"
    )]
    Project,
    #[sea_orm(
        belongs_to = "super::git_host_connection::Entity",
        from = "Column::GitHostConnection",
        to = "super::git_host_connection::Column::Id",
        on_delete = "SetNull"
    )]
    GitHostConnection,
    #[sea_orm(
        belongs_to = "super::user::Entity",
        from = "Column::CreatedBy",
        to = "super::user::Column::Id",
        on_delete = "SetNull"
    )]
    CreatedBy,
}

impl Related<super::project::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Project.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
