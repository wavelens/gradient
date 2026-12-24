/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::upstream_source::{fetch_upstream_log, substitution_sources};
use gradient_db::WebDb;
use gradient_db::caches::upstream::pull_through_upstream_caches;
use gradient_db::status::log_tail::LogTail;
use gradient_storage::LogStorage;
use gradient_types::{
    BuildAttemptId, CacheId, MCache, OriginalStorePath, StorePath, StorePathMapper,
};
use gradient_util::http::HttpClientForUserSuppliedUrls;
use sea_orm::DbErr;

#[derive(Debug, PartialEq, Eq)]
pub enum BuildLog {
    Stored(BuildAttemptId),
    Upstream(String),
}

pub async fn find_build_log(
    db: &WebDb,
    http: &HttpClientForUserSuppliedUrls,
    crypt_file: &str,
    log_storage: &dyn LogStorage,
    caches: &[MCache],
    mapper: &StorePathMapper,
    drv: &OriginalStorePath,
) -> Result<Option<BuildLog>, DbErr> {
    let stored = mapper.inbound(drv);
    for cache in caches {
        if let Some(attempt) = stored_log(db, log_storage, cache.id, &stored).await? {
            return Ok(Some(BuildLog::Stored(attempt)));
        }
    }

    Ok(upstream_log(db, http, crypt_file, caches, drv)
        .await?
        .map(BuildLog::Upstream))
}

async fn stored_log(
    db: &WebDb,
    log_storage: &dyn LogStorage,
    cache: CacheId,
    drv: &StorePath,
) -> Result<Option<BuildAttemptId>, DbErr> {
    let Some(drv_name) = drv
        .name()
        .strip_suffix(".drv")
        .filter(|name| !name.is_empty())
    else {
        return Ok(None);
    };

    let Some(attempt) =
        gradient_db::cached_paths::build_attempt_that_produced_derivation_output_served_by_cache(
            db,
            cache,
            drv.hash(),
            drv_name,
        )
        .await?
    else {
        return Ok(None);
    };

    let first = LogTail::default().appended(db, log_storage, attempt).await;
    Ok(first
        .is_ok_and(|text| text.is_some_and(|text| !text.is_empty()))
        .then_some(attempt))
}

async fn upstream_log(
    db: &WebDb,
    http: &HttpClientForUserSuppliedUrls,
    crypt_file: &str,
    caches: &[MCache],
    drv: &OriginalStorePath,
) -> Result<Option<String>, DbErr> {
    for cache in caches {
        let upstream_caches = pull_through_upstream_caches(db, cache).await?;
        let sources = substitution_sources(&upstream_caches, crypt_file).await;
        if let Some(text) = fetch_upstream_log(http, &sources, &drv.base()).await {
            return Ok(Some(text));
        }
    }

    Ok(None)
}
