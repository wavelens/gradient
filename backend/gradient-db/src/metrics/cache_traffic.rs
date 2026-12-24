/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Serves are accumulating in memory, and a flush is writing each bucket once (#644).
//! A per-serve upsert was serialising concurrent downloads of one cache on one row lock.
//! Failed flushes discard traffic numbers, because metrics must never delay downloads. Store path
//! reads stay in memory until a flush can save them, because garbage collection uses the time of the
//! last read.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::time::Duration;

use chrono::{NaiveDateTime, Timelike};
use gradient_entity::ids::{CacheId, CachedPathId, ProjectId};
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_util::supervision::{Pass, PassError};
use gradient_util::sync::Mutex;
use sea_orm::{ActiveEnum, ConnectionTrait, DbErr, Statement};
use tracing::warn;
use uuid::Uuid;

use crate::DbContext;
use crate::caches::upstream::{UpstreamAccum, upsert_upstream_metrics};
use crate::store_path_content_variant_trust::reading_subscription;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Traffic {
    pub bytes: i64,
    pub nars: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProjectPathTraffic {
    pub all: Traffic,
    pub users: Traffic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StorePathReader {
    Cache(CacheId),
    Project(ProjectId),
}

const MAX_READS_PER_UPDATE: usize = 2_000;

#[derive(Debug, Default)]
pub struct CacheTraffic {
    path_reads: Mutex<HashMap<(StorePathReader, String), i64>>,
    buckets: Mutex<HashMap<(CacheId, NaiveDateTime), Traffic>>,
    project_downloads: Mutex<HashMap<(NaiveDateTime, ProjectId, CachedPathId), ProjectPathTraffic>>,
    upstream_metrics: Mutex<HashMap<(NaiveDateTime, String), UpstreamAccum>>,
}

impl Traffic {
    fn add(&mut self, bytes: i64) {
        self.bytes = self.bytes.saturating_add(bytes);
        self.nars = self.nars.saturating_add(1);
    }
}

impl CacheTraffic {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }

    pub fn record(&self, cache: CacheId, bucket: NaiveDateTime, bytes: i64) {
        self.buckets
            .lock()
            .entry((cache, bucket))
            .or_default()
            .add(bytes);
    }

    pub fn record_worker_download(
        &self,
        project: ProjectId,
        content_variant: CachedPathId,
        bucket: NaiveDateTime,
        bytes: i64,
    ) {
        self.project_downloads
            .lock()
            .entry((bucket, project, content_variant))
            .or_default()
            .all
            .add(bytes);
    }

    pub fn record_user_download(
        &self,
        project: ProjectId,
        content_variant: CachedPathId,
        bucket: NaiveDateTime,
        bytes: i64,
    ) {
        let mut downloads = self.project_downloads.lock();
        let traffic = downloads
            .entry((bucket, project, content_variant))
            .or_default();
        traffic.all.add(bytes);
        traffic.users.add(bytes);
    }

    pub fn record_path_read(&self, reader: StorePathReader, hash: &str) {
        *self
            .path_reads
            .lock()
            .entry((reader, hash.to_owned()))
            .or_default() += 1;
    }

    pub fn pending_reads(&self) -> Vec<(StorePathReader, String, i64)> {
        self.path_reads
            .lock()
            .iter()
            .map(|((reader, hash), count)| (*reader, hash.clone(), *count))
            .collect()
    }

    pub fn subtract_written_reads(&self, written: &[(StorePathReader, String, i64)]) {
        let mut path_reads = self.path_reads.lock();
        for (reader, hash, count) in written {
            if let Entry::Occupied(mut pending) = path_reads.entry((*reader, hash.clone())) {
                *pending.get_mut() -= count;
                if *pending.get() <= 0 {
                    pending.remove();
                }
            }
        }
    }

    pub fn record_upstream_accum(
        &self,
        bucket: NaiveDateTime,
        by_url: HashMap<String, UpstreamAccum>,
    ) {
        let mut metrics = self.upstream_metrics.lock();
        for (url, accum) in by_url {
            if accum.request_count == 0 {
                continue;
            }
            metrics.entry((bucket, url)).or_default().merge(&accum);
        }
    }

    pub fn take(&self) -> Vec<(CacheId, NaiveDateTime, Traffic)> {
        let mut buckets = self.buckets.lock();
        buckets
            .drain()
            .map(|((cache, bucket), traffic)| (cache, bucket, traffic))
            .collect()
    }

    pub fn take_project_downloads(
        &self,
    ) -> HashMap<NaiveDateTime, Vec<(ProjectId, CachedPathId, ProjectPathTraffic)>> {
        let mut by_bucket: HashMap<NaiveDateTime, Vec<_>> = HashMap::new();
        for ((bucket, project, content_variant), traffic) in self.project_downloads.lock().drain() {
            by_bucket
                .entry(bucket)
                .or_default()
                .push((project, content_variant, traffic));
        }
        by_bucket
    }

    pub fn drain_minute_metrics(&self) -> HashMap<NaiveDateTime, HashMap<String, UpstreamAccum>> {
        let mut by_bucket: HashMap<NaiveDateTime, HashMap<String, UpstreamAccum>> = HashMap::new();
        for ((bucket, url), accum) in self.upstream_metrics.lock().drain() {
            by_bucket.entry(bucket).or_default().insert(url, accum);
        }
        by_bucket
    }
}

pub fn minute_bucket(at: NaiveDateTime) -> NaiveDateTime {
    at.with_second(0)
        .and_then(|t| t.with_nanosecond(0))
        .unwrap_or(at)
}

pub async fn flush(ctx: &DbContext, traffic: &CacheTraffic) {
    for (cache, bucket, sample) in traffic.take() {
        if let Err(e) = ctx
            .worker_db
            .execute_raw(add_traffic_stmt(cache, bucket, sample))
            .await
        {
            warn!(error = %e, %cache, "cache metric flush failed");
        }
    }
    for (bucket, downloads) in traffic.take_project_downloads() {
        if let Err(e) = ctx
            .worker_db
            .execute_raw(update_last_fetched_at_stmt(&downloads))
            .await
        {
            warn!(error = %e, "update of the last download time of cached paths failed");
        }
        if let Err(e) = ctx
            .worker_db
            .execute_raw(add_project_download_traffic_stmt(bucket, downloads))
            .await
        {
            warn!(error = %e, "cache metric flush of project downloads failed");
        }
    }
    for reads in traffic.pending_reads().chunks(MAX_READS_PER_UPDATE) {
        match update_signature_fetch_counts(ctx, reads).await {
            Ok(()) => traffic.subtract_written_reads(reads),
            Err(e) => {
                warn!(error = %e, "Failed to save the time of the last read of stored paths.")
            }
        }
    }
    for (bucket, by_url) in traffic.drain_minute_metrics() {
        if let Err(e) = upsert_upstream_metrics(&ctx.worker_db, bucket, &by_url).await {
            warn!(error = %e, "Failed to flush buffered upstream cache metrics to the database.");
        }
    }
}

pub struct CacheMetricFlush {
    ctx: DbContext,
    traffic: Arc<CacheTraffic>,
    period: Duration,
}

impl CacheMetricFlush {
    pub fn new(ctx: DbContext, traffic: Arc<CacheTraffic>) -> Self {
        let period = Duration::from_secs(ctx.config.metrics_args.cache_flush_interval_secs.get());
        Self {
            ctx,
            traffic,
            period,
        }
    }
}

impl Pass for CacheMetricFlush {
    const NAME: &'static str = "cache_metric_flush";
    const BUDGET: Duration = Duration::from_secs(60);

    fn period(&self) -> Duration {
        self.period
    }

    async fn run(&self) -> Result<(), PassError> {
        flush(&self.ctx, &self.traffic).await;
        Ok(())
    }
}

/// A supervised pass is cancelled by the shutdown token before it can run.
/// A tracked task is waking on that token to write the last interval before the drain.
pub fn flush_on_shutdown(ctx: DbContext, traffic: Arc<CacheTraffic>) {
    let shutdown = ctx.shutdown.clone();

    shutdown.spawn(async move {
        ctx.shutdown.cancelled().await;
        flush(&ctx, &traffic).await;
    });
}

crate::sql! {
    ADD_TRAFFIC = r#"INSERT INTO cache_metric (id, cache, bucket_time, bytes_sent, nar_count, external_bytes_sent, external_nar_count)
           VALUES ($1, $2, $3, $4, $5, $6, $7)
           ON CONFLICT (cache, bucket_time)
           DO UPDATE SET bytes_sent = cache_metric.bytes_sent + EXCLUDED.bytes_sent,
                         nar_count  = cache_metric.nar_count  + EXCLUDED.nar_count,
                         external_bytes_sent = cache_metric.external_bytes_sent + EXCLUDED.external_bytes_sent,
                         external_nar_count  = cache_metric.external_nar_count  + EXCLUDED.external_nar_count"#,
        params = [NewUuid, CacheId, Now, Int(4096), Int(1), Int(4096), Int(1)];
}

crate::sql_fn! {
    UPDATE_LAST_FETCHED_AT = || format!(
        r#"UPDATE cached_path_signature signature SET last_fetched_at = now() AT TIME ZONE 'utc'
           FROM (
               SELECT DISTINCT fetched.id
               FROM unnest($1::uuid[], $2::uuid[]) AS download(project, cached_path)
               JOIN cached_path_signature fetched ON fetched.cached_path = download.cached_path
               WHERE (fetched.last_fetched_at IS NULL
                      OR fetched.last_fetched_at < now() AT TIME ZONE 'utc' - interval '1 hour')
                 AND EXISTS ({reads} AND trust_read.cache = fetched.cache)
           ) stale
           WHERE signature.id = stale.id"#,
        reads = reading_subscription("download.project"),
    ),
        params = [RepeatedProjectIds(16), CachedPathIds(16)];

    ADD_PROJECT_DOWNLOAD_TRAFFIC = || format!(
        r#"INSERT INTO cache_metric (id, cache, bucket_time, bytes_sent, nar_count, external_bytes_sent, external_nar_count)
           SELECT uuidv7(), served_from.cache, $7, sum(download.bytes), sum(download.nars), sum(download.user_bytes), sum(download.user_nars)
           FROM unnest($1::uuid[], $2::uuid[], $3::int8[], $4::int8[], $5::int8[], $6::int8[])
                AS download(project, cached_path, bytes, nars, user_bytes, user_nars)
           CROSS JOIN LATERAL (
               SELECT signature.cache FROM cached_path_signature signature
               JOIN cache ON cache.id = signature.cache AND cache.active
               WHERE signature.cached_path = download.cached_path
               ORDER BY EXISTS ({reads} AND trust_read.cache = signature.cache) DESC, signature.cache
               LIMIT 1
           ) served_from
           GROUP BY served_from.cache
           ON CONFLICT (cache, bucket_time)
           DO UPDATE SET bytes_sent = cache_metric.bytes_sent + EXCLUDED.bytes_sent,
                         nar_count  = cache_metric.nar_count  + EXCLUDED.nar_count,
                         external_bytes_sent = cache_metric.external_bytes_sent + EXCLUDED.external_bytes_sent,
                         external_nar_count  = cache_metric.external_nar_count  + EXCLUDED.external_nar_count"#,
        reads = reading_subscription("download.project"),
    ),
        params = [RepeatedProjectIds(16), CachedPathIds(16), Ints(4096, 16), Ints(1, 16), Ints(4096, 16), Ints(1, 16), Now];
}

crate::sql_fn! {
    UPDATE_SIGNATURE_READS_SQL = || format!(
        r#"WITH read_by_cache(cache, hash, count) AS (
               SELECT * FROM unnest($1::uuid[], $2::text[], $3::int8[])
               UNION ALL
               SELECT subscription.cache, read.hash, read.count
               FROM unnest($4::uuid[], $5::text[], $6::int8[]) AS read(project, hash, count)
               JOIN project_cache subscription ON subscription.project = read.project AND subscription.mode <> {write_only}
           ),
           read_signature AS (
               SELECT signature.id, sum(read.count)::int8 AS count
               FROM read_by_cache read
               JOIN cached_path_signature signature ON signature.cache = read.cache AND signature.store_path_hash = read.hash
               GROUP BY signature.id
           ),
           locked_in_order AS (
               SELECT signature.id FROM cached_path_signature signature
               WHERE signature.id IN (SELECT id FROM read_signature)
               ORDER BY signature.id
               FOR NO KEY UPDATE
           )
           UPDATE cached_path_signature signature
           SET last_fetched_at = $7, fetch_count = signature.fetch_count + read_signature.count
           FROM locked_in_order JOIN read_signature ON read_signature.id = locked_in_order.id
           WHERE signature.id = locked_in_order.id"#,
        write_only = CacheSubscriptionMode::WriteOnly.to_value(),
    ),
        params = [
            RepeatedCacheIds(16), CachedPathHashes(16), Ints(1, 16),
            RepeatedProjectIds(16), CachedPathHashes(16), Ints(1, 16),
            Now
        ];
}

async fn update_signature_fetch_counts(
    ctx: &DbContext,
    reads: &[(StorePathReader, String, i64)],
) -> Result<(), DbErr> {
    let mut by_cache = (Vec::new(), Vec::new(), Vec::new());
    let mut by_project = (Vec::new(), Vec::new(), Vec::new());
    for (reader, hash, count) in reads {
        let (id, (ids, hashes, counts)) = match reader {
            StorePathReader::Cache(cache) => (cache.into_inner(), &mut by_cache),
            StorePathReader::Project(project) => (project.into_inner(), &mut by_project),
        };
        ids.push(id);
        hashes.push(hash.clone());
        counts.push(*count);
    }
    ctx.worker_db
        .execute_raw(UPDATE_SIGNATURE_READS_SQL.bind([
            by_cache.0.into(),
            by_cache.1.into(),
            by_cache.2.into(),
            by_project.0.into(),
            by_project.1.into(),
            by_project.2.into(),
            sea_orm::Value::ChronoDateTime(Some(gradient_types::now())),
        ]))
        .await?;
    Ok(())
}

fn add_traffic_stmt(cache: CacheId, bucket: NaiveDateTime, traffic: Traffic) -> Statement {
    ADD_TRAFFIC.bind([
        sea_orm::Value::Uuid(Some(Uuid::now_v7())),
        sea_orm::Value::Uuid(Some(cache.into_inner())),
        sea_orm::Value::ChronoDateTime(Some(bucket)),
        sea_orm::Value::BigInt(Some(traffic.bytes)),
        sea_orm::Value::BigInt(Some(traffic.nars)),
        sea_orm::Value::BigInt(Some(traffic.bytes)),
        sea_orm::Value::BigInt(Some(traffic.nars)),
    ])
}

fn update_last_fetched_at_stmt(
    downloads: &[(ProjectId, CachedPathId, ProjectPathTraffic)],
) -> Statement {
    let (projects, content_variants): (Vec<Uuid>, Vec<Uuid>) = downloads
        .iter()
        .map(|(project, content_variant, _)| (project.into_inner(), content_variant.into_inner()))
        .unzip();
    UPDATE_LAST_FETCHED_AT.bind([projects.into(), content_variants.into()])
}

fn add_project_download_traffic_stmt(
    bucket: NaiveDateTime,
    downloads: Vec<(ProjectId, CachedPathId, ProjectPathTraffic)>,
) -> Statement {
    let (mut projects, mut content_variants) = (Vec::new(), Vec::new());
    let (mut bytes, mut nars) = (Vec::new(), Vec::new());
    let (mut user_bytes, mut user_nars) = (Vec::new(), Vec::new());
    for (project, content_variant, traffic) in downloads {
        projects.push(project.into_inner());
        content_variants.push(content_variant.into_inner());
        bytes.push(traffic.all.bytes);
        nars.push(traffic.all.nars);
        user_bytes.push(traffic.users.bytes);
        user_nars.push(traffic.users.nars);
    }
    ADD_PROJECT_DOWNLOAD_TRAFFIC.bind([
        projects.into(),
        content_variants.into(),
        bytes.into(),
        nars.into(),
        user_bytes.into(),
        user_nars.into(),
        sea_orm::Value::ChronoDateTime(Some(bucket)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use gradient_fixtures::mock::{empty_db, mock_db, statements};
    use sea_orm::MockExecResult;

    fn bucket(minute: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 5, 2)
            .expect("date")
            .and_hms_opt(12, minute, 0)
            .expect("time")
    }

    fn cache(n: u128) -> CacheId {
        CacheId::new(Uuid::from_u128(n))
    }

    fn exec_results(n: usize) -> Vec<MockExecResult> {
        (0..n)
            .map(|_| MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            })
            .collect()
    }

    #[tokio::test]
    async fn two_serves_in_one_bucket_flush_as_one_upsert() {
        let db = mock_db()
            .append_exec_results(exec_results(1))
            .into_connection();
        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        let traffic = CacheTraffic::new();

        traffic.record(cache(1), bucket(34), 4096);
        traffic.record(cache(1), bucket(34), 1024);
        flush(&ctx, &traffic).await;

        drop(ctx);
        let log = statements(pool.into_transaction_log());
        assert_eq!(log.len(), 1, "one upsert for both serves: {log:?}");
        assert!(log[0].contains("INSERT INTO cache_metric"), "{log:?}");
        assert!(
            log[0].contains("ON CONFLICT (cache, bucket_time)"),
            "{log:?}"
        );
        assert!(
            log[0].contains("bytes_sent = cache_metric.bytes_sent + EXCLUDED.bytes_sent"),
            "the row must be added into, not overwritten: {log:?}"
        );
        assert!(
            log[0].contains("nar_count  = cache_metric.nar_count  + EXCLUDED.nar_count"),
            "{log:?}"
        );
        assert!(log[0].contains("5120"), "the bytes are summed: {log:?}");
        assert!(!log[0].to_uppercase().contains("SELECT"), "{log:?}");
    }

    #[tokio::test]
    async fn reads_of_a_failed_flush_are_written_by_the_next_flush() {
        let db = mock_db()
            .append_exec_errors([DbErr::Custom("connection reset".into())])
            .append_exec_results(exec_results(1))
            .into_connection();
        let (ctx, _pool) = crate::test_ctx::ctx(db).await;
        let traffic = CacheTraffic::new();
        traffic.record_path_read(StorePathReader::Cache(cache(1)), "path");

        flush(&ctx, &traffic).await;
        assert_eq!(traffic.pending_reads().len(), 1);
        flush(&ctx, &traffic).await;
        assert!(traffic.pending_reads().is_empty());
    }

    #[tokio::test]
    async fn an_idle_interval_writes_nothing() {
        let db = empty_db();
        let (ctx, pool) = crate::test_ctx::ctx(db).await;

        flush(&ctx, &CacheTraffic::new()).await;

        drop(ctx);
        let log = statements(pool.into_transaction_log());
        assert!(log.is_empty(), "no serves, no statement: {log:?}");
    }

    #[tokio::test]
    async fn each_cache_and_bucket_is_its_own_row() {
        let db = mock_db()
            .append_exec_results(exec_results(3))
            .into_connection();
        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        let traffic = CacheTraffic::new();

        traffic.record(cache(1), bucket(34), 1);
        traffic.record(cache(2), bucket(34), 1);
        traffic.record(cache(1), bucket(35), 1);
        flush(&ctx, &traffic).await;

        drop(ctx);
        let log = statements(pool.into_transaction_log());
        assert_eq!(log.len(), 3, "two caches over two buckets: {log:?}");
    }

    #[test]
    fn a_flush_clears_what_it_took() {
        let traffic = CacheTraffic::new();
        traffic.record(cache(1), bucket(34), 7);

        assert_eq!(
            traffic.take(),
            vec![(cache(1), bucket(34), Traffic { bytes: 7, nars: 1 })]
        );
        assert!(traffic.take().is_empty(), "a second flush has nothing left");
    }

    #[test]
    fn worker_downloads_stay_out_of_user_traffic() {
        let traffic = CacheTraffic::new();
        let (project, content_variant) = (ProjectId::now_v7(), CachedPathId::now_v7());
        traffic.record_worker_download(project, content_variant, bucket(34), 100);
        traffic.record_worker_download(project, content_variant, bucket(34), 50);

        traffic.record_user_download(project, content_variant, bucket(34), 7);

        assert!(traffic.take().is_empty(), "no HTTP download was recorded");
        assert_eq!(
            traffic.take_project_downloads(),
            HashMap::from([(
                bucket(34),
                vec![(
                    project,
                    content_variant,
                    ProjectPathTraffic {
                        all: Traffic {
                            bytes: 157,
                            nars: 3
                        },
                        users: Traffic { bytes: 7, nars: 1 },
                    }
                )]
            )])
        );
        assert!(traffic.take_project_downloads().is_empty());
    }

    #[tokio::test]
    async fn download_over_project_store_updates_last_fetched_at_only_in_caches_project_reads() {
        use gradient_fixtures::store_path_content_variants::{
            UNTRUSTED, two_variants_of_one_hash_and_one_untrusted_hash,
        };

        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        let db = &readers.db;
        db.execute(&format!(
            "INSERT INTO cached_path_signature (id, cached_path, cache, fetch_count, created_at) \
             SELECT uuidv7(), id, '{two}'::uuid, 0, now() FROM cached_path WHERE hash = '{UNTRUSTED}'; \
             DELETE FROM project_cache WHERE project = '{project}'; \
             INSERT INTO project_cache (id, project, cache, mode) \
             VALUES (uuidv7(), '{project}', '{one}', 0), (uuidv7(), '{project}', '{two}', 2)",
            one = readers.cache_one,
            two = readers.cache_two,
            project = readers.project_a,
        ))
        .await;
        let id = db
            .texts(&format!(
                "SELECT id::text FROM cached_path WHERE hash = '{UNTRUSTED}'"
            ))
            .await;
        let content_variant = CachedPathId::new(id[0].parse().expect("uuid"));
        let (ctx, _pool) = crate::test_ctx::ctx(db.connection()).await;
        let traffic = CacheTraffic::new();
        let fetched_caches = format!(
            "SELECT cache::text FROM cached_path_signature \
             WHERE last_fetched_at > now() - interval '1 minute' AND cached_path = '{content_variant}'"
        );

        traffic.record_user_download(readers.project_a, content_variant, bucket(34), 9);
        flush(&ctx, &traffic).await;
        assert_eq!(
            db.texts(&fetched_caches).await,
            vec![readers.cache_one.to_string()]
        );
        assert_eq!(
            db.texts("SELECT concat_ws(' ', bytes_sent, external_bytes_sent, external_nar_count) FROM cache_metric")
                .await,
            vec!["9 9 1".to_owned()]
        );

        let half_an_hour_ago = "SELECT count(*)::text FROM cached_path_signature \
             WHERE last_fetched_at < now() - interval '20 minutes'";
        db.execute("UPDATE cached_path_signature SET last_fetched_at = now() - interval '30 minutes' WHERE last_fetched_at IS NOT NULL")
            .await;
        traffic.record_worker_download(readers.project_a, content_variant, bucket(35), 9);
        flush(&ctx, &traffic).await;
        assert_eq!(db.texts(half_an_hour_ago).await, vec!["1".to_owned()]);
        crate::test_ctx::settle(ctx).await;
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn worker_downloads_count_into_total_of_the_cache_the_project_reads() {
        use gradient_fixtures::store_path_content_variants::{
            FIRST_KEY, SECOND_KEY, UNTRUSTED, two_variants_of_one_hash_and_one_untrusted_hash,
        };

        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        readers
            .db
            .execute(&format!(
                "INSERT INTO cached_path_signature (id, cached_path, cache, fetch_count, created_at) \
                 SELECT uuidv7(), id, '{}'::uuid, 0, now() FROM cached_path WHERE hash = '{UNTRUSTED}'",
                readers.cache_two
            ))
            .await;
        let variant = |condition: String| {
            let db = &readers.db;
            async move {
                let ids = db
                    .texts(&format!(
                        "SELECT id::text FROM cached_path WHERE {condition}"
                    ))
                    .await;
                CachedPathId::new(ids[0].parse().expect("uuid"))
            }
        };
        let in_both_caches = variant(format!("hash = '{UNTRUSTED}'")).await;
        let only_in_cache_one = variant(format!("nar_object_storage_key = '{FIRST_KEY}'")).await;
        let only_in_cache_two = variant(format!("nar_object_storage_key = '{SECOND_KEY}'")).await;
        let (ctx, _pool) = crate::test_ctx::ctx(readers.db.connection()).await;
        let traffic = CacheTraffic::new();

        traffic.record_worker_download(readers.project_a, in_both_caches, bucket(34), 100);
        traffic.record_worker_download(readers.project_b, in_both_caches, bucket(34), 10);
        traffic.record_worker_download(readers.project_b, only_in_cache_one, bucket(34), 1);
        traffic.record(readers.cache_one, bucket(34), 1000);
        flush(&ctx, &traffic).await;

        let (write_only, read_write, read_write_name) = if readers.cache_one < readers.cache_two {
            (readers.cache_one, readers.cache_two, "two")
        } else {
            (readers.cache_two, readers.cache_one, "one")
        };
        readers
            .db
            .execute(&format!(
                "INSERT INTO project_cache (id, project, cache, mode) \
                 VALUES (uuidv7(), '{project}', '{}', 0) ON CONFLICT DO NOTHING; \
                 UPDATE project_cache SET mode = 2 WHERE project = '{project}' AND cache = '{write_only}'; \
                 UPDATE project_cache SET mode = 0 WHERE project = '{project}' AND cache = '{read_write}'; \
                 DELETE FROM cached_path_signature WHERE cached_path = '{only_in_cache_two}'",
                readers.cache_one,
                project = readers.project_b,
            ))
            .await;
        traffic.record_worker_download(readers.project_b, in_both_caches, bucket(35), 5);
        traffic.record_worker_download(readers.project_b, only_in_cache_two, bucket(35), 7);
        flush(&ctx, &traffic).await;

        let rows = readers
            .db
            .texts(&format!(
                "SELECT concat_ws(' ', extract(minute FROM bucket_time), \
                 CASE cache WHEN '{}' THEN 'one' ELSE 'two' END, \
                 bytes_sent, nar_count, external_bytes_sent, external_nar_count) \
                 FROM cache_metric ORDER BY 1",
                readers.cache_one
            ))
            .await;
        assert_eq!(
            rows,
            vec![
                "34 one 1101 3 1000 1".to_owned(),
                "34 two 10 1 0 0".to_owned(),
                format!("35 {read_write_name} 5 1 0 0"),
            ]
        );
        crate::test_ctx::settle(ctx).await;
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn a_read_renews_every_claim_of_the_caches_the_reader_reads() {
        use gradient_fixtures::store_path_content_variants::{
            UNTRUSTED, two_variants_of_one_hash_and_one_untrusted_hash,
        };

        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        readers
            .db
            .execute(&format!(
                "DELETE FROM project_cache WHERE project IN ('{a}', '{b}'); \
                 INSERT INTO project_cache (id, project, cache, mode) VALUES \
                 (uuidv7(), '{a}', '{one}', 0), (uuidv7(), '{b}', '{one}', 0), (uuidv7(), '{b}', '{two}', 2); \
                 DELETE FROM cached_path_signature; \
                 INSERT INTO cached_path_signature (id, cached_path, cache, fetch_count, created_at) \
                 SELECT uuidv7(), cached_path.id, cache.id, 0, now() FROM cached_path, cache \
                 WHERE cached_path.hash = '{UNTRUSTED}' AND cache.id IN ('{one}', '{two}')",
                a = readers.project_a,
                b = readers.project_b,
                one = readers.cache_one,
                two = readers.cache_two,
            ))
            .await;
        let counts = || async {
            readers
                .db
                .texts(&format!(
                    "SELECT concat_ws(' ', CASE cache WHEN '{}' THEN 'one' ELSE 'two' END, \
                     fetch_count, last_fetched_at IS NOT NULL) FROM cached_path_signature ORDER BY 1",
                    readers.cache_one
                ))
                .await
        };
        let (ctx, _pool) = crate::test_ctx::ctx(readers.db.connection()).await;
        let traffic = CacheTraffic::new();

        traffic.record_path_read(StorePathReader::Project(readers.project_a), UNTRUSTED);
        traffic.record_path_read(StorePathReader::Project(readers.project_b), UNTRUSTED);
        traffic.record_path_read(StorePathReader::Cache(readers.cache_one), UNTRUSTED);
        traffic.record_path_read(StorePathReader::Cache(readers.cache_one), "unknown");
        flush(&ctx, &traffic).await;
        assert_eq!(counts().await, ["one 3 t", "two 0 f"]);

        traffic.record_path_read(StorePathReader::Cache(readers.cache_two), UNTRUSTED);
        flush(&ctx, &traffic).await;
        assert_eq!(counts().await, ["one 3 t", "two 1 t"]);

        crate::test_ctx::settle(ctx).await;
        readers.db.finish().await;
    }

    #[test]
    fn a_serve_is_bucketed_by_its_minute() {
        let at = NaiveDate::from_ymd_opt(2026, 5, 2)
            .expect("date")
            .and_hms_milli_opt(12, 34, 56, 789)
            .expect("time");

        assert_eq!(minute_bucket(at), bucket(34));
    }
}
