/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::upstream::load_active_upstream_caches_by_cache_id;
use crate::lookup_batching::LookupBatcher;
use crate::store_path_content_variant_reader_choice::{
    CachedPathWithSignatures, get_content_variants_by_cache_and_store_path_hash,
};
use gradient_types::*;
use gradient_util::shutdown::Shutdown;
use sea_orm::{ConnectionTrait, DbErr};
use std::num::NonZeroU32;
use std::sync::Arc;
use tokio::sync::Semaphore;

#[derive(Debug)]
pub struct BinaryCacheLookup {
    cache_rows_by_name: LookupBatcher<String, MCache>,
    served_copy_signatures: LookupBatcher<(CacheId, String), CachedPathWithSignatures>,
    upstream_batchers: LookupBatcher<CacheId, Vec<MCacheUpstream>>,
}

impl BinaryCacheLookup {
    pub fn new(shutdown: &Shutdown, database_connections: NonZeroU32) -> Self {
        let max_joined_queries = (database_connections.get() as usize).div_ceil(2);
        let join_query_slots = Arc::new(Semaphore::new(max_joined_queries));
        Self {
            cache_rows_by_name: LookupBatcher::new(shutdown.clone(), Arc::clone(&join_query_slots)),
            served_copy_signatures: LookupBatcher::new(
                shutdown.clone(),
                Arc::clone(&join_query_slots),
            ),
            upstream_batchers: LookupBatcher::new(shutdown.clone(), join_query_slots),
        }
    }

    pub async fn cache_by_name<C>(&self, db: &C, name: String) -> Result<Option<MCache>, DbErr>
    where
        C: ConnectionTrait + Clone + Send + 'static,
    {
        if name.contains('\0') {
            return Ok(None);
        }

        self.cache_rows_by_name
            .lookup_key_batched(name, |names| {
                let db = db.clone();
                async move {
                    let caches = super::by_names(&db, names).await?;
                    Ok(caches
                        .into_iter()
                        .map(|cache| (cache.name.clone(), cache))
                        .collect())
                }
            })
            .await
    }

    pub async fn get_path_with_signatures<C>(
        &self,
        db: &C,
        cache: CacheId,
        hash: String,
    ) -> Result<Option<CachedPathWithSignatures>, DbErr>
    where
        C: ConnectionTrait + Clone + Send + 'static,
    {
        self.served_copy_signatures
            .lookup_key_batched((cache, hash), |wanted| {
                let db = db.clone();
                async move { get_content_variants_by_cache_and_store_path_hash(&db, wanted).await }
            })
            .await
    }

    pub async fn upstream_caches_for_passed_paths<C>(
        &self,
        db: &C,
        cache: &MCache,
    ) -> Result<Vec<MCacheUpstream>, DbErr>
    where
        C: ConnectionTrait + Clone + Send + 'static,
    {
        if !cache.pull_through {
            return Ok(Vec::new());
        }

        self.upstream_batchers
            .lookup_key_batched(cache.id, |caches| {
                let db = db.clone();
                async move { load_active_upstream_caches_by_cache_id(&db, caches).await }
            })
            .await
            .map(Option::unwrap_or_default)
    }
}
