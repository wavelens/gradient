/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_db::DbContext;
use gradient_db::cache_paths::insert_removed_path;
use gradient_db::caches::demotion::{
    DemoteWhen, StoreContentToRetire, demote_cached_output,
    find_cached_path_for_store_hash_with_cache_signature, object_exists_in_storage_or_error,
};
use gradient_db::derivation_texts::{RemovedCacheRow, remove_cache_read_access};
use gradient_types::events::cache;
use gradient_types::*;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
use tracing::warn;

use crate::messages::{DemoteReport, Demotion};

#[derive(Default)]
pub(crate) struct DemotionReportAndNarObjectKeysToDelete {
    report: DemoteReport,
    nar_object_keys_to_delete: Vec<String>,
}

pub(crate) async fn check_nar_object_exists_in_object_storage(
    ctx: &DbContext,
    demotion: &Demotion,
) -> bool {
    match demotion {
        Demotion::MissingNarOfContentVariant { content_variant } => {
            match ECachedPath::find_by_id(*content_variant)
                .one(&ctx.worker_db)
                .await
            {
                Ok(Some(cached_path)) => object_exists_in_storage_or_error(ctx, &cached_path).await,
                Ok(None) | Err(_) => true,
            }
        }
        Demotion::CacheClaim { cache, hash } => {
            match find_cached_path_for_store_hash_with_cache_signature(&ctx.worker_db, *cache, hash)
                .await
            {
                Ok(Some(cached_path)) => object_exists_in_storage_or_error(ctx, &cached_path).await,
                Ok(None) => false,
                Err(_) => true,
            }
        }
    }
}

pub(crate) async fn apply(
    ctx: &DbContext,
    demotion: Demotion,
    object_present: bool,
) -> Result<DemotionReportAndNarObjectKeysToDelete> {
    match demotion {
        Demotion::MissingNarOfContentVariant { content_variant } => {
            let producers = demote_cached_output(
                ctx,
                &StoreContentToRetire::OnlyTheseCachedPathIds(vec![content_variant]),
                DemoteWhen::ObjectMissing,
                object_present,
            )
            .await?
            .producers;
            warn!(%content_variant, producers = producers.len(), "self-heal: NAR of content variant missing from storage; content variant retired");
            Ok(DemotionReportAndNarObjectKeysToDelete {
                report: DemoteReport {
                    producers,
                    ..Default::default()
                },
                nar_object_keys_to_delete: Vec::new(),
            })
        }
        Demotion::CacheClaim { cache, hash } => cache_claim(ctx, cache, hash, object_present).await,
    }
}

pub(crate) async fn delete_nar_object_from_object_storage_after_demotion_commit(
    ctx: &DbContext,
    demoted: DemotionReportAndNarObjectKeysToDelete,
) -> DemoteReport {
    crate::nar::delete_unreferenced_objects(ctx, demoted.nar_object_keys_to_delete).await;
    demoted.report
}

async fn cache_claim(
    ctx: &DbContext,
    cache: CacheId,
    hash: String,
    object_present: bool,
) -> Result<DemotionReportAndNarObjectKeysToDelete> {
    let db = &ctx.worker_db;
    let text = remove_cache_read_access(db, cache, &hash).await?;
    let cached_path =
        find_cached_path_for_store_hash_with_cache_signature(db, cache, &hash).await?;
    let Some(store_path) = cached_path
        .as_ref()
        .map(MCachedPath::store_path)
        .or_else(|| text.as_ref().map(RemovedCacheRow::store_path))
    else {
        return Ok(DemotionReportAndNarObjectKeysToDelete::default());
    };
    insert_removed_path(db, cache, &hash).await?;

    let mut others_remain = text.is_some_and(|text| text.others_remain);
    let mut nar_object_keys_to_delete = Vec::new();
    if let Some(cached_path) = &cached_path {
        ECachedPathSignature::delete_many()
            .filter(CCachedPathSignature::CachedPath.eq(cached_path.id))
            .filter(CCachedPathSignature::Cache.eq(cache))
            .exec(db)
            .await?;
        others_remain |= ECachedPathSignature::find()
            .filter(CCachedPathSignature::CachedPath.eq(cached_path.id))
            .count(db)
            .await?
            > 0;
        if !others_remain {
            nar_object_keys_to_delete = demote_cached_output(
                ctx,
                &StoreContentToRetire::OnlyTheseCachedPathIds(vec![cached_path.id]),
                DemoteWhen::Always,
                object_present,
            )
            .await?
            .unreferenced_cached_path_object_storage_keys;
        }
    }

    ctx.events.publish(cache::Changed {});

    Ok(DemotionReportAndNarObjectKeysToDelete {
        report: DemoteReport {
            store_path: Some(store_path),
            cached_path,
            others_remain,
            ..Default::default()
        },
        nar_object_keys_to_delete,
    })
}
