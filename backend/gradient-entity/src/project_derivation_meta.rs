/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::{DerivationId, ProjectId};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "project_derivation_meta")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub project: ProjectId,
    #[sea_orm(primary_key, auto_increment = false)]
    pub derivation: DerivationId,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub license: Option<Json>,
    #[sea_orm(column_type = "Text", nullable)]
    pub homepage: Option<String>,
    pub source_urls: Vec<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub cpe: Option<String>,
    pub purls: Vec<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub copied_from_pname: Option<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub nixpkgs_source_store_path: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::project::Entity",
        from = "Column::Project",
        to = "super::project::Column::Id"
    )]
    Project,
    #[sea_orm(
        belongs_to = "super::derivation::Entity",
        from = "Column::Derivation",
        to = "super::derivation::Column::Id"
    )]
    Derivation,
}

impl ActiveModelBehavior for ActiveModel {}
