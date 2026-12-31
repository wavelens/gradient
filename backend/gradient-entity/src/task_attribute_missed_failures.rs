/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::entity::prelude::*;

use crate::ids::{AttributeBuildLearningId, TaskId};

#[derive(Clone, Debug, Default, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "task_attribute_missed_failures")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub attribute_build_learning: AttributeBuildLearningId,
    #[sea_orm(primary_key, auto_increment = false)]
    pub task: TaskId,
    pub skipped_failed_builds: i32,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::attribute_build_learning::Entity",
        from = "Column::AttributeBuildLearning",
        to = "super::attribute_build_learning::Column::Id",
        on_delete = "Cascade"
    )]
    AttributeBuildLearning,
    #[sea_orm(
        belongs_to = "super::task::Entity",
        from = "Column::Task",
        to = "super::task::Column::Id",
        on_delete = "Cascade"
    )]
    Task,
}

impl Related<super::attribute_build_learning::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::AttributeBuildLearning.def()
    }
}

impl Related<super::task::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Task.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
