/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
pub use gradient_api_types::ReleaseReadFailure;
use sea_orm::entity::prelude::*;

use crate::ids::{ApiId, EvaluationId, ProductId, ProductReleaseId, UserId};

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "product_release")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProductReleaseId,
    pub product: ProductId,
    #[sea_orm(column_type = "Text", nullable)]
    pub version: Option<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub git_tag_name: Option<String>,
    pub packages: Vec<String>,
    pub next_release_build: Option<EvaluationId>,
    pub evaluation: Option<EvaluationId>,
    pub sbom_evaluation: Option<EvaluationId>,
    pub serial: Uuid,
    #[sea_orm(column_type = "Text", nullable)]
    pub error: Option<String>,
    pub failure: Option<ReleaseReadFailure>,
    #[sea_orm(column_type = "Text", nullable)]
    pub exchange_reason: Option<String>,
    pub open_question_keys: Option<Vec<String>>,
    pub all_packages_known: Option<bool>,
    pub changed_since_published: Option<bool>,
    #[sea_orm(column_type = "Text", nullable)]
    pub numbers_key: Option<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub unlisted_reason: Option<String>,
    pub created_at: NaiveDateTime,
    pub created_by: Option<UserId>,
    pub created_by_api_key_id: Option<ApiId>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::product::Entity",
        from = "Column::Product",
        to = "super::product::Column::Id",
        on_delete = "Cascade"
    )]
    Product,
    #[sea_orm(
        belongs_to = "super::evaluation::Entity",
        from = "Column::NextReleaseBuild",
        to = "super::evaluation::Column::Id",
        on_delete = "SetNull"
    )]
    NextReleaseBuild,
    #[sea_orm(
        belongs_to = "super::evaluation::Entity",
        from = "Column::Evaluation",
        to = "super::evaluation::Column::Id",
        on_delete = "SetNull"
    )]
    Evaluation,
    #[sea_orm(
        belongs_to = "super::evaluation::Entity",
        from = "Column::SbomEvaluation",
        to = "super::evaluation::Column::Id",
        on_delete = "SetNull"
    )]
    SbomEvaluation,
    #[sea_orm(has_many = "super::released_sbom::Entity")]
    ReleasedSbom,
}

impl Related<super::product::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Product.def()
    }
}

impl Related<super::released_sbom::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::ReleasedSbom.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
