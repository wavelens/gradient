/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::CachedPathId;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "nar_file_kind")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub cached_path: CachedPathId,
    #[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
    pub file_path: String,
    pub size: i64,
    pub executable: bool,
    pub archive: bool,
    pub structured: bool,
    pub static_library: bool,
    pub static_binary: bool,
    pub compiled_program: bool,
    pub windows_program: bool,
    pub python_packaged: bool,
    #[sea_orm(column_type = "Text", nullable)]
    pub compiler: Option<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub interpreter: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::cached_path::Entity",
        from = "Column::CachedPath",
        to = "super::cached_path::Column::Id"
    )]
    CachedPath,
}

impl ActiveModelBehavior for ActiveModel {}
