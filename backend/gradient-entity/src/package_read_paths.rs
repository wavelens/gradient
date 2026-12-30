/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use num_enum::{IntoPrimitive, TryFromPrimitive};
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::{DerivationId, ProjectId};

/// The table never stores `Shipped` or `FlakeSource`. `sbom_store_paths` can compute both. Store
/// paths with multiple roles use the smallest value as priority.
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    EnumIter,
    DeriveActiveEnum,
    Deserialize,
    Serialize,
    TryFromPrimitive,
    IntoPrimitive,
)]
#[sea_orm(rs_type = "i16", db_type = "SmallInteger")]
#[repr(i16)]
pub enum StorePathRole {
    #[sea_orm(num_value = 0)]
    Shipped = 0,
    #[sea_orm(num_value = 1)]
    FlakeSource = 1,
    #[sea_orm(num_value = 2)]
    ImagePackageList = 2,
    #[sea_orm(num_value = 3)]
    Source = 3,
    #[sea_orm(num_value = 4)]
    LinkedLibrary = 4,
    #[sea_orm(num_value = 5)]
    StaticallyLinkedPackage = 5,
}

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "package_read_paths")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub project: ProjectId,
    #[sea_orm(primary_key, auto_increment = false)]
    pub derivation: DerivationId,
    #[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
    pub hash: String,
    #[sea_orm(column_type = "Text")]
    pub package: String,
    pub role: StorePathRole,
    #[sea_orm(column_type = "Text", nullable)]
    pub source_attribute: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::derivation_read_state::Entity",
        from = "(Column::Project, Column::Derivation)",
        to = "(super::derivation_read_state::Column::Project, super::derivation_read_state::Column::Derivation)"
    )]
    DerivationReadState,
}

impl ActiveModelBehavior for ActiveModel {}
