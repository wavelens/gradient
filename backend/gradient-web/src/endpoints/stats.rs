/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::api_spec::CachePath;
use crate::error::{WebError, WebResult};
use crate::extractors::Query;
use crate::helpers::ok_json;
use crate::scope::{CacheScope, Readable};
use axum::Json;
use axum::extract::State;
pub use gradient_api_types::{CacheMetricPoint, CacheStatsResponse, StorageMetricPoint};
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_db::metrics::cache_traffic;
use gradient_db::metrics::cache_traffic::CacheTraffic;
use gradient_db::metrics::series::{LatestCacheTrafficSeries, cached_traffic_series};
use gradient_entity::metric_rollup::RollupGranularity;
use gradient_types::*;
use gradient_util::telemetry::metric;
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize, Default, Clone, Copy, Debug, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TrafficKind {
    #[default]
    Total,
    External,
}

impl TrafficKind {
    pub fn metric(self) -> &'static str {
        match self {
            Self::Total => metric::CACHE_BYTES_SENT,
            Self::External => metric::CACHE_BYTES_SENT_EXTERNAL,
        }
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TrafficParams {
    /// `total` counts every NAR transfer of the cache. `external` counts only NARs sent over the HTTP binary cache and the `/proto` cache session.
    #[serde(default)]
    pub traffic: TrafficKind,
}

/// The request path must never touch the `cache_metric` row (#644).
/// `gradient_db::metrics::cache_traffic` is writing the accumulator.
pub fn record_nar_traffic(cache_traffic: &CacheTraffic, cache_id: CacheId, bytes: i64) {
    let bucket = cache_traffic::minute_bucket(gradient_types::now());
    cache_traffic.record(cache_id, bucket, bytes);
}

async fn aggregate_traffic(
    series_cache: &LatestCacheTrafficSeries,
    db: &WebDb,
    cache: CacheId,
    sent: &'static str,
    granularity: RollupGranularity,
) -> Result<Vec<CacheMetricPoint>, WebError> {
    let series = cached_traffic_series(series_cache, db, cache, sent, granularity).await?;
    Ok(series
        .into_iter()
        .map(|(time, requests, bytes)| CacheMetricPoint {
            time: time.to_string(),
            bytes,
            requests,
        })
        .collect())
}

async fn aggregate_storage(
    series_cache: &LatestCacheTrafficSeries,
    db: &WebDb,
    cache: CacheId,
    granularity: RollupGranularity,
) -> Result<Vec<StorageMetricPoint>, WebError> {
    let series = cached_traffic_series(
        series_cache,
        db,
        cache,
        metric::CACHE_BYTES_ADDED,
        granularity,
    )
    .await?;
    Ok(series
        .into_iter()
        .map(|(time, packages, bytes)| StorageMetricPoint {
            time: time.to_string(),
            packages,
            bytes,
        })
        .collect())
}

#[utoipa::path(
    get,
    path = "/caches/{cache}/stats",
    operation_id = "getCacheStats",
    tag = "caches",
    summary = "Get cache statistics",
    description = "Returns bandwidth and hit statistics for the cache. Totals of stored paths include unsigned paths only for callers with `writeStore`. Visible to anyone for public caches, and to cache members or members of any project subscribed to a private cache (matching `GET /caches/{cache}`); other callers receive `404`.",
    params(CachePath, TrafficParams),
    responses((status = OK, description = "Cache statistics", body = CacheStatsResponse), WebError)
)]
pub async fn get_cache_stats(
    CacheScope {
        cache,
        user,
        api_key,
        ..
    }: CacheScope<Readable>,
    state: State<Arc<ServerState>>,
    Query(TrafficParams { traffic }): Query<TrafficParams>,
) -> WebResult<Json<BaseResponse<CacheStatsResponse>>> {
    let sent = traffic.metric();
    let cache_mask = crate::access::caller_cache_mask(
        &state.web_db,
        crate::access::Caller::from_user_and_api_key(&user, api_key.as_ref()),
        cache.id,
        api_key.as_ref(),
    )
    .await?;
    let totals = gradient_db::cached_paths::totals_of_cache(
        &state.web_db,
        cache.id,
        crate::permissions::cache_mask_grants(
            cache_mask,
            crate::permissions::CachePermission::WriteStore,
        ),
    )
    .await
    .map_err(WebError::from)?;

    let (series, db) = (&state.memory.cache_traffic_series, &state.web_db);
    Ok(ok_json(CacheStatsResponse {
        total_bytes: totals.as_ref().and_then(|t| t.total_file_size).unwrap_or(0),
        total_nar_bytes: totals.as_ref().and_then(|t| t.total_nar_size).unwrap_or(0),
        total_packages: totals.as_ref().map_or(0, |t| t.total_nars),
        storage_minutes: aggregate_storage(series, db, cache.id, RollupGranularity::Minute).await?,
        storage_hours: aggregate_storage(series, db, cache.id, RollupGranularity::Hour).await?,
        storage_days: aggregate_storage(series, db, cache.id, RollupGranularity::Day).await?,
        storage_weeks: aggregate_storage(series, db, cache.id, RollupGranularity::Week).await?,
        minutes: aggregate_traffic(series, db, cache.id, sent, RollupGranularity::Minute).await?,
        hours: aggregate_traffic(series, db, cache.id, sent, RollupGranularity::Hour).await?,
        days: aggregate_traffic(series, db, cache.id, sent, RollupGranularity::Day).await?,
        weeks: aggregate_traffic(series, db, cache.id, sent, RollupGranularity::Week).await?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;
    use gradient_fixtures::mock::empty_db;

    #[tokio::test]
    async fn statistics_of_one_cache_are_read_once_within_ten_seconds() {
        let db = gradient_fixtures::mock::mock_db()
            .append_query_results([vec![std::collections::BTreeMap::from([
                ("period", sea_orm::Value::from(gradient_types::now())),
                ("cnt", 3i64.into()),
                ("total", 4096i64.into()),
            ])]])
            .into_connection();
        let state = gradient_test_support::state::TestState::new()
            .web_db(db)
            .build();

        for _ in 0..2 {
            let series = aggregate_traffic(
                &state.memory.cache_traffic_series,
                &state.web_db,
                CacheId::nil(),
                TrafficKind::Total.metric(),
                RollupGranularity::Hour,
            )
            .await
            .expect("the second request finds the series in memory");
            assert_eq!((series[0].requests, series[0].bytes), (3, 4096));
        }
    }

    #[tokio::test]
    async fn two_serves_accumulate_instead_of_writing() {
        let db = empty_db();
        let state = gradient_test_support::state::test_state(db);

        record_nar_traffic(&state.memory.cache_traffic, CacheId::nil(), 4096);
        record_nar_traffic(&state.memory.cache_traffic, CacheId::nil(), 1024);

        let taken = state.memory.cache_traffic.take();
        let bytes: i64 = taken.iter().map(|(_, _, t)| t.bytes).sum();
        let nars: i64 = taken.iter().map(|(_, _, t)| t.nars).sum();

        assert_eq!((bytes, nars), (5120, 2), "both serves counted: {taken:?}");
        assert!(
            taken.iter().all(|(_, bucket, _)| bucket.second() == 0),
            "a serve is bucketed by its minute: {taken:?}"
        );
        assert!(
            state.memory.cache_traffic.take().is_empty(),
            "a flush leaves nothing behind"
        );
    }
}
