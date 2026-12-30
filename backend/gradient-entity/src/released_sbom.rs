/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
pub use gradient_api_types::ReleaseAttachmentStatus;
use sea_orm::DerivePartialModel;
use sea_orm::entity::prelude::*;

use crate::ids::{ApiId, ProductReleaseId, ReleasedSbomId, UserId};

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "released_sbom")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ReleasedSbomId,
    pub release: ProductReleaseId,
    pub document_version: i32,
    #[sea_orm(column_type = "VarBinary(StringLen::None)")]
    pub commit_hash: Vec<u8>,
    #[sea_orm(column_type = "Text", nullable)]
    pub build_git_tag_name: Option<String>,
    #[sea_orm(column_type = "VarBinary(StringLen::None)")]
    pub cyclonedx: Vec<u8>,
    #[sea_orm(column_type = "VarBinary(StringLen::None)")]
    pub spdx: Vec<u8>,
    #[sea_orm(column_type = "Text", nullable)]
    pub cyclonedx_signature: Option<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub spdx_signature: Option<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub public_key: Option<String>,
    pub complete: bool,
    #[sea_orm(column_type = "Text", nullable)]
    pub reason: Option<String>,
    pub open_questions: i32,
    pub unknown_dependency_package_count: i32,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub changes: Option<Json>,
    #[sea_orm(column_type = "Text", nullable)]
    pub previous_release_version: Option<String>,
    pub attachment_status: Option<ReleaseAttachmentStatus>,
    #[sea_orm(column_type = "Text", nullable)]
    pub attachment_message: Option<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub attachment_url: Option<String>,
    pub published_at: NaiveDateTime,
    pub published_by: Option<UserId>,
    pub published_by_api_key_id: Option<ApiId>,
    #[sea_orm(column_type = "Text")]
    pub server_version: String,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::product_release::Entity",
        from = "Column::Release",
        to = "super::product_release::Column::Id",
        on_delete = "Restrict"
    )]
    Release,
}

impl Related<super::product_release::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Release.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}

/// Read lists of published SBOMs with this type. The two documents of a row can be tens of megabytes
/// large even when compressed.
#[derive(Clone, Debug, PartialEq, DerivePartialModel)]
#[sea_orm(entity = "Entity")]
pub struct ReleasedSbomListRow {
    pub id: ReleasedSbomId,
    pub release: ProductReleaseId,
    pub document_version: i32,
    pub build_git_tag_name: Option<String>,
    pub cyclonedx_signature: Option<String>,
    pub spdx_signature: Option<String>,
    pub public_key: Option<String>,
    pub complete: bool,
    pub reason: Option<String>,
    pub open_questions: i32,
    pub unknown_dependency_package_count: i32,
    pub changes: Option<Json>,
    pub previous_release_version: Option<String>,
    pub attachment_status: Option<ReleaseAttachmentStatus>,
    pub attachment_message: Option<String>,
    pub attachment_url: Option<String>,
    pub published_at: NaiveDateTime,
    pub published_by: Option<UserId>,
    pub published_by_api_key_id: Option<ApiId>,
}
