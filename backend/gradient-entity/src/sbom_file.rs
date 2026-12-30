/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::CachedPathId;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "sbom_file")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub cached_path: CachedPathId,
    #[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
    pub file_path: String,
    #[sea_orm(column_type = "VarBinary(StringLen::None)", nullable)]
    pub sha256: Option<Vec<u8>>,
    pub size: Option<i64>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::cached_path::Entity",
        from = "Column::CachedPath",
        to = "super::cached_path::Column::Id"
    )]
    CachedPath,
    #[sea_orm(
        belongs_to = "super::sbom_file_text::Entity",
        from = "Column::Sha256",
        to = "super::sbom_file_text::Column::Sha256"
    )]
    SbomFileText,
}

impl ActiveModelBehavior for ActiveModel {}
