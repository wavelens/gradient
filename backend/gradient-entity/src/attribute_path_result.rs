/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;

pub use gradient_api_types::PathChangeRule;

use crate::ids::AttributeBuildLearningId;

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "attribute_path_result")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub attribute_build_learning: AttributeBuildLearningId,
    #[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
    pub path: String,
    pub rule: PathChangeRule,
    pub count_children_separately: bool,
    pub successful_changes_since_failure: i32,
    pub path_build_break_count: i32,
    pub last_build_failure_time: Option<NaiveDateTime>,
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
}

impl Related<super::attribute_build_learning::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::AttributeBuildLearning.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
