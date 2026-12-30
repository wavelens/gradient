/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::entity::prelude::*;

use crate::ids::{LockFileParserId, ProjectId};

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "lock_file_parser")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: LockFileParserId,
    pub project: ProjectId,
    #[sea_orm(column_type = "Text")]
    pub name: String,
    #[sea_orm(column_type = "Text")]
    pub file_pattern: String,
    #[sea_orm(column_type = "Text", nullable)]
    pub pname: Option<String>,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub text_settings: Option<Json>,
    #[sea_orm(column_type = "VarBinary(StringLen::None)", nullable)]
    pub wasm: Option<Vec<u8>>,
    pub revision: i32,
    pub managed: bool,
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

impl ActiveModelBehavior for ActiveModel {}
