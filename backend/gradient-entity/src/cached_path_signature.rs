/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ids::{CacheId, CachedPathId, CachedPathSignatureId, UserId};

/// `signature` is the raw 64-byte Ed25519 signature. The narinfo wire form `<key-name>:<base64>` is
/// rebuilt at read time from `cache.name` and the deployment's `serve_url`.
#[derive(Clone, Debug, Default, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "cached_path_signature")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: CachedPathSignatureId,
    pub cached_path: CachedPathId,
    pub cache: CacheId,
    pub signing_allowed_at: Option<NaiveDateTime>,
    pub signature: Option<Vec<u8>>,
    pub previous_signing_key_signature: Option<Vec<u8>>,
    pub last_fetched_at: Option<NaiveDateTime>,
    #[sea_orm(default_value = "0")]
    pub fetch_count: i64,
    pub created_at: NaiveDateTime,
    pub pinned_at: Option<NaiveDateTime>,
    pub pinned_by_user_id: Option<UserId>,
    pub reference_closure_established_at_cache_deletion_count: Option<i64>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::cached_path::Entity",
        from = "Column::CachedPath",
        to = "super::cached_path::Column::Id"
    )]
    CachedPath,
    #[sea_orm(
        belongs_to = "super::cache::Entity",
        from = "Column::Cache",
        to = "super::cache::Column::Id"
    )]
    Cache,
}

impl Model {
    pub fn present_signatures(&self) -> impl Iterator<Item = &[u8]> {
        [&self.signature, &self.previous_signing_key_signature]
            .into_iter()
            .flatten()
            .map(Vec::as_slice)
    }
}

impl ActiveModelBehavior for ActiveModel {}
