/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::{ApiId, CacheId, ProjectId, UserId};

#[derive(Clone, Default, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "api")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: ApiId,
    pub owned_by: Option<UserId>,
    pub owned_by_project: Option<ProjectId>,
    pub cache_id: Option<CacheId>,
    pub name: String,
    pub key: String,
    pub last_used_at: NaiveDateTime,
    pub created_at: NaiveDateTime,
    pub managed: bool,
    pub expires_at: Option<NaiveDateTime>,
    pub revoked_at: Option<NaiveDateTime>,
    pub permission: i64,
    pub cache_permission: i64,
    /// Source CIDRs allowed to present this key. `None` or an empty list is allowing any source.
    #[sea_orm(column_type = "Array(std::sync::Arc::new(ColumnType::Text))", nullable)]
    pub allowed_ips: Option<Vec<String>>,
    pub created_by: Option<UserId>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::user::Entity",
        from = "Column::OwnedBy",
        to = "super::user::Column::Id"
    )]
    OwnedBy,
    #[sea_orm(
        belongs_to = "super::project::Entity",
        from = "Column::OwnedByProject",
        to = "super::project::Column::Id"
    )]
    OwnedByProject,
    #[sea_orm(
        belongs_to = "super::cache::Entity",
        from = "Column::CacheId",
        to = "super::cache::Column::Id"
    )]
    Cache,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApiKeyOwner {
    User(UserId),
    Project(ProjectId),
    Cache(CacheId),
}

impl ApiKeyOwner {
    pub fn user(self) -> Option<UserId> {
        match self {
            ApiKeyOwner::User(user) => Some(user),
            ApiKeyOwner::Project(_) | ApiKeyOwner::Cache(_) => None,
        }
    }
}

impl Model {
    pub fn owner(&self) -> Option<ApiKeyOwner> {
        match (self.owned_by, self.owned_by_project, self.cache_id) {
            (Some(user), None, None) => Some(ApiKeyOwner::User(user)),
            (None, Some(project), None) => Some(ApiKeyOwner::Project(project)),
            (None, None, Some(cache)) => Some(ApiKeyOwner::Cache(cache)),
            _ => None,
        }
    }

    pub fn set_owner_columns(self, owner: ApiKeyOwner) -> Self {
        let (owned_by, owned_by_project, cache_id) = match owner {
            ApiKeyOwner::User(user) => (Some(user), None, None),
            ApiKeyOwner::Project(project) => (None, Some(project), None),
            ApiKeyOwner::Cache(cache) => (None, None, Some(cache)),
        };
        Self {
            owned_by,
            owned_by_project,
            cache_id,
            ..self
        }
    }

    pub fn is_usable_at(&self, now: NaiveDateTime) -> bool {
        self.revoked_at.is_none() && self.expires_at.is_none_or(|expires_at| expires_at >= now)
    }
}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiKey")
            .field("id", &self.id)
            .field("owned_by", &self.owned_by)
            .field("owned_by_project", &self.owned_by_project)
            .field("cache_id", &self.cache_id)
            .field("name", &self.name)
            .field("key", &"[redacted]")
            .field("last_used_at", &self.last_used_at)
            .field("created_at", &self.created_at)
            .field("managed", &self.managed)
            .field("expires_at", &self.expires_at)
            .field("revoked_at", &self.revoked_at)
            .field("permission", &self.permission)
            .field("cache_permission", &self.cache_permission)
            .field("allowed_ips", &self.allowed_ips)
            .finish()
    }
}

impl ActiveModelBehavior for ActiveModel {}
