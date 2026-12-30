/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "sbom_file_text")]
pub struct Model {
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "VarBinary(StringLen::None)"
    )]
    pub sha256: Vec<u8>,
    #[sea_orm(column_type = "VarBinary(StringLen::None)")]
    pub text: Vec<u8>,
    pub license_check_revision: Option<i32>,
    #[sea_orm(column_type = "Text", nullable)]
    pub spdx_license_expression: Option<String>,
    #[sea_orm(column_type = "Float", nullable)]
    pub license_confidence: Option<f32>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
