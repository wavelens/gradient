/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::entity::prelude::*;

use crate::ids::{ProductId, TaskId};

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "product")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProductId,
    pub task: TaskId,
    #[sea_orm(column_type = "Text")]
    pub name: String,
    pub packages: Vec<String>,
    pub tag_patterns: Vec<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub next_release_branch: Option<String>,
    pub publish_only_when_complete: bool,
    pub attach_to_git_host_release: bool,
    pub public_page: bool,
    pub managed: bool,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::task::Entity",
        from = "Column::Task",
        to = "super::task::Column::Id",
        on_delete = "Cascade"
    )]
    Task,
    #[sea_orm(has_many = "super::product_release::Entity")]
    ProductRelease,
}

impl Related<super::task::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Task.def()
    }
}

impl Related<super::product_release::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::ProductRelease.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
