/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;

use crate::ids::{AttributeBuildLearningId, ProjectId};

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "attribute_build_learning")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: AttributeBuildLearningId,
    pub project: ProjectId,
    #[sea_orm(column_type = "Text")]
    pub repository: String,
    #[sea_orm(column_type = "Text")]
    pub branch: String,
    #[sea_orm(column_type = "Text")]
    pub attribute: String,
    pub created_at: NaiveDateTime,
    pub last_evaluation_created_at: Option<NaiveDateTime>,
    pub latest_is_failure: bool,
    pub latest_build_commit_hash: Option<Vec<u8>>,
    pub gradient_last_counted_at: Option<NaiveDateTime>,
    pub skippable_target_failures: i32,
    pub retry_passed_count: i32,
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
}

impl Related<super::project::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Project.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
