/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;

use crate::ids::CacheUpstreamId;

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "upstream_narinfo")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub upstream: CacheUpstreamId,
    #[sea_orm(primary_key, auto_increment = false)]
    pub store_hash: String,
    #[sea_orm(column_type = "Text", nullable)]
    pub narinfo: Option<String>,
    pub checked_at: NaiveDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter)]
pub enum Relation {
    Upstream,
}

impl RelationTrait for Relation {
    fn def(&self) -> RelationDef {
        match self {
            Self::Upstream => Entity::belongs_to(super::cache_upstream::Entity)
                .from(Column::Upstream)
                .to(super::cache_upstream::Column::Id)
                .into(),
        }
    }
}

impl ActiveModelBehavior for ActiveModel {}
