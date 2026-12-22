/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_api_types::HashAlgorithm;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::CachedPathId;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "nar_file_hash")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub cached_path: CachedPathId,
    #[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
    pub file_path: String,
    #[sea_orm(primary_key, auto_increment = false)]
    pub algorithm: HashAlgorithm,
    pub digest: String,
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
