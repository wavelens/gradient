/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;

pub use gradient_api_types::PackageField;

use crate::ids::{PackageFieldOverrideId, ProductReleaseId, ProjectId, UserId};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "package_field_override")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: PackageFieldOverrideId,
    pub project: ProjectId,
    pub release: Option<ProductReleaseId>,
    #[sea_orm(column_type = "Text")]
    pub answer_key: String,
    pub field: PackageField,
    #[sea_orm(column_type = "Text", nullable)]
    pub question: Option<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub expected_text: Option<String>,
    #[sea_orm(column_type = "JsonBinary")]
    pub other_package_questions: Json,
    #[sea_orm(column_type = "JsonBinary")]
    pub value: Json,
    #[sea_orm(column_type = "Text", nullable)]
    pub reason: Option<String>,
    pub answer_group_id: Uuid,
    pub replaced_by: Option<PackageFieldOverrideId>,
    pub created_at: NaiveDateTime,
    pub created_by: Option<UserId>,
    pub undone_at: Option<NaiveDateTime>,
    pub undone_by: Option<UserId>,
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
    #[sea_orm(
        belongs_to = "super::product_release::Entity",
        from = "Column::Release",
        to = "super::product_release::Column::Id",
        on_delete = "Cascade"
    )]
    Release,
    #[sea_orm(
        belongs_to = "Entity",
        from = "Column::ReplacedBy",
        to = "Column::Id",
        on_delete = "SetNull"
    )]
    ReplacedBy,
}

impl ActiveModelBehavior for ActiveModel {}
