/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use gradient_entity::ids::CacheId;
use gradient_entity::metric_rollup::RollupGranularity;
use gradient_util::latest::Latest;
use gradient_util::telemetry::metric;
use sea_orm::{ConnectionTrait, DbErr, Value};
use std::time::Instant;

fn infra_series_sql(window_hours: i64) -> String {
    format!(
        "SELECT bucket_start, sum(count)::bigint AS c, sum(sum) AS s \
         FROM metric_rollup WHERE metric = $1 AND granularity = {gran} \
           AND bucket_start >= (now() AT TIME ZONE 'UTC') - interval '{window_hours} hours' \
         GROUP BY bucket_start ORDER BY bucket_start",
        gran = i16::from(RollupGranularity::Hour),
    )
}

crate::sql_fn! {
    INFRA_SERIES = || infra_series_sql(24),
        params = [Text(metric::CACHE_BYTES_SENT)];
}

pub struct BucketTotal {
    pub bucket_start: NaiveDateTime,
    pub count: i64,
    pub sum: f64,
}

pub async fn hourly_totals<C: ConnectionTrait>(
    db: &C,
    metric: &str,
    window_hours: i64,
) -> Result<Vec<BucketTotal>, DbErr> {
    let rows = db
        .query_all_raw(INFRA_SERIES.bind_built(infra_series_sql(window_hours), [metric.into()]))
        .await?;

    Ok(rows
        .iter()
        .map(|r| BucketTotal {
            bucket_start: r.try_get("", "bucket_start").unwrap_or_default(),
            count: r.try_get("", "c").unwrap_or(0),
            sum: r.try_get("", "s").unwrap_or(0.0),
        })
        .collect())
}

fn traffic_per_cache_sql(window_hours: i64) -> String {
    format!(
        "SELECT scope->>'cache' AS cache, sum(count)::bigint AS c, sum(sum) AS s \
         FROM metric_rollup WHERE metric = $1 AND granularity = {gran} \
           AND bucket_start >= (now() AT TIME ZONE 'UTC') - interval '{window_hours} hours' \
           AND scope->>'cache' IS NOT NULL \
         GROUP BY 1",
        gran = i16::from(RollupGranularity::Hour),
    )
}

crate::sql_fn! {
    TRAFFIC_PER_CACHE = || traffic_per_cache_sql(24),
        params = [Text(metric::CACHE_BYTES_SENT)];
}

pub struct CacheTrafficTotal {
    pub cache: CacheId,
    pub requests: i64,
    pub bytes: f64,
}

pub async fn traffic_per_cache<C: ConnectionTrait>(
    db: &C,
    metric: &str,
    window_hours: i64,
) -> Result<Vec<CacheTrafficTotal>, DbErr> {
    let rows = db
        .query_all_raw(
            TRAFFIC_PER_CACHE.bind_built(traffic_per_cache_sql(window_hours), [metric.into()]),
        )
        .await?;

    Ok(rows
        .iter()
        .filter_map(|r| {
            let cache: String = r.try_get("", "cache").ok()?;
            Some(CacheTrafficTotal {
                cache: CacheId::new(cache.parse().ok()?),
                requests: r.try_get("", "c").unwrap_or(0),
                bytes: r.try_get("", "s").unwrap_or(0.0),
            })
        })
        .collect())
}

fn board_upstream_caches_sql(window_hours: i64) -> String {
    format!(
        "SELECT mr.scope->>'upstream_url' AS upstream_url, mr.metric AS metric, \
                mr.bucket_start AS bucket_start, mr.count AS c, mr.sum AS s \
         FROM metric_rollup mr \
         WHERE mr.metric IN ('upstream.latency_ms','upstream.narinfo_hits','upstream.narinfo_misses') \
           AND mr.granularity = {gran} \
           AND mr.bucket_start >= (now() AT TIME ZONE 'UTC') - interval '{window_hours} hours' \
         ORDER BY mr.bucket_start",
        gran = i16::from(RollupGranularity::Hour),
    )
}

crate::sql_fn! {
    BOARD_UPSTREAM_CACHES = || board_upstream_caches_sql(24),
        params = [];
}

pub struct UpstreamCacheBucket {
    pub upstream_url: Option<String>,
    pub metric: String,
    pub bucket_start: NaiveDateTime,
    pub count: i64,
    pub sum: f64,
}

pub async fn upstream_cache_buckets<C: ConnectionTrait>(
    db: &C,
    window_hours: i64,
) -> Result<Vec<UpstreamCacheBucket>, DbErr> {
    let rows = db
        .query_all_raw(
            BOARD_UPSTREAM_CACHES.bind_built(board_upstream_caches_sql(window_hours), []),
        )
        .await?;

    Ok(rows
        .iter()
        .map(|r| UpstreamCacheBucket {
            upstream_url: r.try_get("", "upstream_url").ok(),
            metric: r.try_get("", "metric").unwrap_or_default(),
            bucket_start: r.try_get("", "bucket_start").unwrap_or_default(),
            count: r.try_get("", "c").unwrap_or(0),
            sum: r.try_get("", "s").unwrap_or(0.0),
        })
        .collect())
}

fn latest_rollup_bucket_sql() -> String {
    format!(
        "SELECT max(bucket_start) AS m FROM metric_rollup WHERE granularity = {}",
        i16::from(RollupGranularity::Minute)
    )
}

crate::sql_fn! {
    LATEST_ROLLUP_BUCKET = latest_rollup_bucket_sql,
        params = [];
}

pub async fn latest_minute_bucket<C: ConnectionTrait>(
    db: &C,
) -> Result<Option<NaiveDateTime>, DbErr> {
    Ok(db
        .query_one_raw(LATEST_ROLLUP_BUCKET.stmt())
        .await?
        .and_then(|r| r.try_get::<Option<NaiveDateTime>>("", "m").ok().flatten()))
}

fn labelled_series_sql(granularity: RollupGranularity, window_hours: i64) -> String {
    format!(
        "SELECT bucket_start, COALESCE(scope->>'label', '') AS label, \
                sum(count)::bigint AS c, sum(sum) AS s, max(max) AS m \
         FROM metric_rollup WHERE metric = $1 AND granularity = {gran} \
           AND bucket_start >= (now() AT TIME ZONE 'UTC') - interval '{window_hours} hours' \
         GROUP BY 1, 2 ORDER BY 2, 1",
        gran = i16::from(granularity),
    )
}

crate::sql_fn! {
    LABELLED_SERIES = || labelled_series_sql(RollupGranularity::Minute, 6),
        params = [Text(metric::STORAGE_OP_MS)];
}

pub struct LabelledBucket {
    pub bucket_start: NaiveDateTime,
    pub label: String,
    pub count: i64,
    pub sum: f64,
    pub max: f64,
}

pub async fn labelled<C: ConnectionTrait>(
    db: &C,
    metric: &str,
    granularity: RollupGranularity,
    window_hours: i64,
) -> Result<Vec<LabelledBucket>, DbErr> {
    let sql = labelled_series_sql(granularity, window_hours);
    let rows = db
        .query_all_raw(LABELLED_SERIES.bind_built(sql, [metric.into()]))
        .await?;

    Ok(rows
        .iter()
        .map(|r| LabelledBucket {
            bucket_start: r.try_get("", "bucket_start").unwrap_or_default(),
            label: r.try_get("", "label").unwrap_or_default(),
            count: r.try_get("", "c").unwrap_or(0),
            sum: r.try_get("", "s").unwrap_or(0.0),
            max: r.try_get("", "m").unwrap_or(0.0),
        })
        .collect())
}

fn cache_series_sql(unit: &str, back: &str, gran: i16) -> String {
    format!(
        r#"SELECT gs.period,
                  COALESCE(SUM(mr.count), 0)::bigint AS cnt,
                  COALESCE(SUM(mr.sum), 0)::bigint    AS total
           FROM generate_series(
               date_trunc('{unit}', NOW() AT TIME ZONE 'UTC') - INTERVAL '{back}',
               date_trunc('{unit}', NOW() AT TIME ZONE 'UTC'),
               INTERVAL '1 {unit}'
           ) AS gs(period)
           LEFT JOIN metric_rollup mr
               ON mr.bucket_start = gs.period
              AND mr.metric = $1
              AND mr.granularity = {gran}
              AND (mr.scope->>'cache') = $2
           GROUP BY gs.period
           ORDER BY gs.period"#,
    )
}

crate::sql_fn! {
    CACHE_SERIES = || cache_series_sql("hour", "23 hours", 1),
        params = [Text(metric::CACHE_BYTES_SENT), Text("11111111-1111-1111-1111-111111111111")];
}

pub type LatestCacheTrafficSeries =
    Latest<(CacheId, &'static str, RollupGranularity), Vec<(NaiveDateTime, i64, i64)>>;

pub async fn cached_traffic_series<C: ConnectionTrait>(
    memory: &LatestCacheTrafficSeries,
    db: &C,
    cache: CacheId,
    metric: &'static str,
    granularity: RollupGranularity,
) -> Result<Vec<(NaiveDateTime, i64, i64)>, DbErr> {
    let key = (cache, metric, granularity);
    if let Some(series) = memory.get(&key, Instant::now()) {
        return Ok(series);
    }
    let series = of_cache(db, cache, metric, granularity).await?;
    memory.set(key, series.clone(), Instant::now());
    Ok(series)
}

async fn of_cache<C: ConnectionTrait>(
    db: &C,
    cache: CacheId,
    metric: &str,
    granularity: RollupGranularity,
) -> Result<Vec<(NaiveDateTime, i64, i64)>, DbErr> {
    let back_interval = match granularity {
        RollupGranularity::Minute => "59 minutes",
        RollupGranularity::Hour => "23 hours",
        RollupGranularity::Day => "29 days",
        RollupGranularity::Week => "11 weeks",
    };
    let sql = cache_series_sql(
        granularity.trunc_unit(),
        back_interval,
        i16::from(granularity),
    );

    let rows = db
        .query_all_raw(CACHE_SERIES.bind_built(
            sql,
            [
                Value::String(Some(metric.to_owned())),
                Value::String(Some(cache.to_string())),
            ],
        ))
        .await?;

    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let time: NaiveDateTime = row.try_get("", "period").ok()?;
            let cnt: i64 = row.try_get("", "cnt").unwrap_or(0);
            let total: i64 = row.try_get("", "total").unwrap_or(0);
            Some((time, cnt, total))
        })
        .collect())
}

fn metrics_query_sql(project_filter: Option<&str>, has_from: bool, has_to: bool) -> String {
    let mut sql = String::from(
        "SELECT bucket_start, sum(count)::bigint AS c, sum(sum) AS s, \
                min(min) AS mn, max(max) AS mx \
         FROM metric_rollup WHERE metric = $1 AND granularity = $2",
    );

    if let Some(list) = project_filter {
        // DB-sourced UUID strings are safe to inline as a quoted IN list.
        sql.push_str(&format!(" AND (scope->>'project') IN ({list})"));
    }

    let mut n = 2;
    if has_from {
        n += 1;
        sql.push_str(&format!(" AND bucket_start >= ${n}"));
    }

    if has_to {
        n += 1;
        sql.push_str(&format!(" AND bucket_start <= ${n}"));
    }

    sql.push_str(" GROUP BY bucket_start ORDER BY bucket_start");
    sql
}

crate::sql_fn! {
    METRICS_QUERY = || metrics_query_sql(
        Some("'11111111-1111-1111-1111-111111111111'"),
        true,
        true,
    ),
        params = [Text(metric::BUILDS_CREATED), Int(1), Now, Now];
}

pub struct BucketStats {
    pub bucket_start: NaiveDateTime,
    pub count: i64,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
}

pub async fn of_projects<C: ConnectionTrait>(
    db: &C,
    metric: &str,
    granularity: RollupGranularity,
    project_filter: Option<&str>,
    from: Option<NaiveDateTime>,
    to: Option<NaiveDateTime>,
) -> Result<Vec<BucketStats>, DbErr> {
    let mut values: Vec<Value> = vec![
        Value::from(metric.to_owned()),
        Value::from(i16::from(granularity)),
    ];
    if let Some(from) = from {
        values.push(Value::from(from));
    }

    if let Some(to) = to {
        values.push(Value::from(to));
    }

    let rows = db
        .query_all_raw(METRICS_QUERY.bind_built(
            metrics_query_sql(project_filter, from.is_some(), to.is_some()),
            values,
        ))
        .await?;

    Ok(rows
        .iter()
        .map(|r| BucketStats {
            bucket_start: r.try_get("", "bucket_start").unwrap_or_default(),
            count: r.try_get("", "c").unwrap_or(0),
            sum: r.try_get("", "s").unwrap_or(0.0),
            min: r.try_get("", "mn").unwrap_or(0.0),
            max: r.try_get("", "mx").unwrap_or(0.0),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sums_rollup_rows_per_label_and_bucket_for_requested_metric_and_granularity_within_window()
     {
        use gradient_fixtures::database::TestDatabase;

        let db = TestDatabase::create().await;
        let rollup = |metric: &str,
                      granularity: i16,
                      minutes_ago: i32,
                      scope: &str,
                      hash: i32,
                      count: i32,
                      sum: i32,
                      max: i32| {
            format!(
                "INSERT INTO metric_rollup (id, metric, granularity, bucket_start, scope, scope_hash, \
                 count, sum, min, max, sum_sq) \
                 VALUES (uuidv7(), '{metric}', {granularity}, \
                 date_trunc('minute', (now() AT TIME ZONE 'UTC') - interval '{minutes_ago} minutes'), \
                 '{scope}'::jsonb, {hash}, {count}, {sum}, 0, {max}, 0)"
            )
        };
        let metric = metric::STORAGE_OP_MS;
        for sql in [
            rollup(metric, 0, 10, r#"{"label":"read"}"#, 1, 2, 20, 15),
            rollup(
                metric,
                0,
                10,
                r#"{"label":"read","node":"x"}"#,
                7,
                3,
                30,
                40,
            ),
            rollup(metric, 0, 10, r#"{"label":"write"}"#, 2, 1, 5, 5),
            rollup(metric, 0, 10, r#"{}"#, 3, 1, 9, 9),
            rollup(metric, 0, 5, r#"{"label":"read"}"#, 1, 1, 7, 7),
            rollup(metric, 1, 10, r#"{"label":"hour"}"#, 4, 1, 1, 1),
            rollup(metric, 0, 600, r#"{"label":"old"}"#, 5, 1, 1, 1),
            rollup(
                metric::CACHE_BYTES_SENT,
                0,
                10,
                r#"{"label":"other"}"#,
                6,
                1,
                1,
                1,
            ),
        ] {
            db.execute(&sql).await;
        }

        let buckets = labelled(&db.connection(), metric, RollupGranularity::Minute, 6)
            .await
            .expect("the labelled series read");

        db.finish().await;
        let summary: Vec<_> = buckets
            .iter()
            .map(|b| (b.label.as_str(), b.count, b.sum, b.max))
            .collect();
        assert_eq!(
            summary,
            [
                ("", 1, 9.0, 9.0),
                ("read", 5, 50.0, 40.0),
                ("read", 1, 7.0, 7.0),
                ("write", 1, 5.0, 5.0),
            ]
        );
        assert!(buckets[1].bucket_start < buckets[2].bucket_start);
    }
}
