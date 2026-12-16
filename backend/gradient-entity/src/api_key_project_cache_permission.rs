/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::{ApiId, ApiKeyProjectCachePermissionId, CacheId, ProjectId};

#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "api_key_project_cache_permission")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: ApiKeyProjectCachePermissionId,
    pub api: ApiId,
    pub project: Option<ProjectId>,
    pub cache: Option<CacheId>,
    pub permission: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::api::Entity",
        from = "Column::Api",
        to = "super::api::Column::Id",
        on_delete = "Cascade",
        on_update = "Cascade"
    )]
    Api,
    #[sea_orm(
        belongs_to = "super::project::Entity",
        from = "Column::Project",
        to = "super::project::Column::Id",
        on_delete = "Cascade",
        on_update = "Cascade"
    )]
    Project,
    #[sea_orm(
        belongs_to = "super::cache::Entity",
        from = "Column::Cache",
        to = "super::cache::Column::Id",
        on_delete = "Cascade",
        on_update = "Cascade"
    )]
    Cache,
}

impl ActiveModelBehavior for ActiveModel {}
