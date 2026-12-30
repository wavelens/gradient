/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use gradient_pool::score::weights::{MAX_EXCLUDED_PEAK_RAM_MB, SMALL_TRANSFER_BYTES};
use gradient_pool::score::{BuildEstimate, WorkerStartSample};
use gradient_types::ids::TaskId;
use gradient_wire::types::{FlakeStep, JobPhase};
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult};
use tracing::error;

use crate::transfer_timing::{WorkerTransferTiming, load_worker_costs};

pub struct InstanceCounts {
    pub active_builds: u32,
    pub pending_builds: u32,
    pub total_workers: u32,
    pub idle_workers: u32,
    pub cpu_core_score_mean: Option<f64>,
    pub upload_concurrency: NonZeroUsize,
    pub max_concurrent_nar_downloads: NonZeroUsize,
}

/// A window with no data must stay distinguishable from a measured zero.
fn windowed(
    w5m: Option<f64>,
    w1h: Option<f64>,
    w24h: Option<f64>,
) -> gradient_pool::score::Windowed {
    gradient_pool::score::Windowed { w5m, w1h, w24h }
}

#[derive(Debug, Default, FromQueryResult)]
struct MetricRow {
    peak_ram_5m: Option<f64>,
    peak_ram_1h: Option<f64>,
    peak_ram_24h: Option<f64>,
    cpu_time_5m: Option<f64>,
    cpu_time_1h: Option<f64>,
    cpu_time_24h: Option<f64>,
    cpu_pct_5m: Option<f64>,
    cpu_pct_1h: Option<f64>,
    cpu_pct_24h: Option<f64>,
    disk_5m: Option<f64>,
    disk_1h: Option<f64>,
    disk_24h: Option<f64>,
    build_time_5m: Option<f64>,
    build_time_1h: Option<f64>,
    build_time_24h: Option<f64>,
    build_median_5m: Option<f64>,
    build_median_1h: Option<f64>,
    build_median_24h: Option<f64>,
    closure_5m: Option<f64>,
    closure_1h: Option<f64>,
    closure_24h: Option<f64>,
    oom_5m: Option<f64>,
    oom_1h: Option<f64>,
    oom_24h: Option<f64>,
    completed_5m: f64,
    completed_1h: f64,
    completed_24h: f64,
}

#[derive(Debug, Default, FromQueryResult)]
struct AssignmentWindowRow {
    wait_5m: Option<f64>,
    wait_1h: Option<f64>,
    wait_24h: Option<f64>,
    nar_5m: Option<f64>,
    nar_1h: Option<f64>,
    nar_24h: Option<f64>,
    miss_5m: Option<f64>,
    miss_1h: Option<f64>,
    miss_24h: Option<f64>,
    dep_5m: Option<f64>,
    dep_1h: Option<f64>,
    dep_24h: Option<f64>,
}

gradient_db::sql! {
    INSTANCE_METRIC_WINDOWS = r#"
        SELECT
          (AVG(peak_ram_mb)    FILTER (WHERE created_at >= $1 AND peak_ram_mb > $4))::float8 AS peak_ram_5m,
          (AVG(peak_ram_mb)    FILTER (WHERE created_at >= $2 AND peak_ram_mb > $4))::float8 AS peak_ram_1h,
          (AVG(peak_ram_mb)    FILTER (WHERE created_at >= $3 AND peak_ram_mb > $4))::float8 AS peak_ram_24h,
          (AVG(cpu_time_ms)    FILTER (WHERE created_at >= $1))::float8 AS cpu_time_5m,
          (AVG(cpu_time_ms)    FILTER (WHERE created_at >= $2))::float8 AS cpu_time_1h,
          (AVG(cpu_time_ms)    FILTER (WHERE created_at >= $3))::float8 AS cpu_time_24h,
          (AVG(avg_cpu_pct)    FILTER (WHERE created_at >= $1))::float8 AS cpu_pct_5m,
          (AVG(avg_cpu_pct)    FILTER (WHERE created_at >= $2))::float8 AS cpu_pct_1h,
          (AVG(avg_cpu_pct)    FILTER (WHERE created_at >= $3))::float8 AS cpu_pct_24h,
          (AVG(disk_read_bytes + disk_write_bytes) FILTER (WHERE created_at >= $1))::float8 AS disk_5m,
          (AVG(disk_read_bytes + disk_write_bytes) FILTER (WHERE created_at >= $2))::float8 AS disk_1h,
          (AVG(disk_read_bytes + disk_write_bytes) FILTER (WHERE created_at >= $3))::float8 AS disk_24h,
          (AVG(build_time_ms)  FILTER (WHERE created_at >= $1))::float8 AS build_time_5m,
          (AVG(build_time_ms)  FILTER (WHERE created_at >= $2))::float8 AS build_time_1h,
          (AVG(build_time_ms)  FILTER (WHERE created_at >= $3))::float8 AS build_time_24h,
          (percentile_cont(0.5) WITHIN GROUP (ORDER BY build_time_ms) FILTER (WHERE created_at >= $1))::float8 AS build_median_5m,
          (percentile_cont(0.5) WITHIN GROUP (ORDER BY build_time_ms) FILTER (WHERE created_at >= $2))::float8 AS build_median_1h,
          (percentile_cont(0.5) WITHIN GROUP (ORDER BY build_time_ms) FILTER (WHERE created_at >= $3))::float8 AS build_median_24h,
          (AVG(closure_size)   FILTER (WHERE created_at >= $1))::float8 AS closure_5m,
          (AVG(closure_size)   FILTER (WHERE created_at >= $2))::float8 AS closure_1h,
          (AVG(closure_size)   FILTER (WHERE created_at >= $3))::float8 AS closure_24h,
          (AVG(CASE WHEN oom_killed THEN 1.0 ELSE 0.0 END) FILTER (WHERE created_at >= $1))::float8 AS oom_5m,
          (AVG(CASE WHEN oom_killed THEN 1.0 ELSE 0.0 END) FILTER (WHERE created_at >= $2))::float8 AS oom_1h,
          (AVG(CASE WHEN oom_killed THEN 1.0 ELSE 0.0 END) FILTER (WHERE created_at >= $3))::float8 AS oom_24h,
          COALESCE(COUNT(*) FILTER (WHERE created_at >= $1), 0)::float8 AS completed_5m,
          COALESCE(COUNT(*) FILTER (WHERE created_at >= $2), 0)::float8 AS completed_1h,
          COALESCE(COUNT(*) FILTER (WHERE created_at >= $3), 0)::float8 AS completed_24h
        FROM derivation_metric
        WHERE created_at >= $3
    "#,
        params = [Now, Now, Now, Int(1)];
}

gradient_db::sql_fn! {
    /// The gate must plan against the same generated fragment the call site is executing.
    INSTANCE_DISPATCH_WINDOWS = assignment_windows_sql,
        params = [Now, Now, Now];
}

fn assignment_windows_sql() -> String {
    format!(
        r#"
        SELECT
          (AVG(EXTRACT(EPOCH FROM (dispatched_at - ready_at))) FILTER (WHERE dispatched_at >= $1))::float8 AS wait_5m,
          (AVG(EXTRACT(EPOCH FROM (dispatched_at - ready_at))) FILTER (WHERE dispatched_at >= $2))::float8 AS wait_1h,
          (AVG(EXTRACT(EPOCH FROM (dispatched_at - ready_at))) FILTER (WHERE dispatched_at >= $3))::float8 AS wait_24h,
          (AVG(missing_nar_size / 1048576.0) FILTER (WHERE dispatched_at >= $1))::float8 AS nar_5m,
          (AVG(missing_nar_size / 1048576.0) FILTER (WHERE dispatched_at >= $2))::float8 AS nar_1h,
          (AVG(missing_nar_size / 1048576.0) FILTER (WHERE dispatched_at >= $3))::float8 AS nar_24h,
          (AVG(missing_count) FILTER (WHERE dispatched_at >= $1))::float8 AS miss_5m,
          (AVG(missing_count) FILTER (WHERE dispatched_at >= $2))::float8 AS miss_1h,
          (AVG(missing_count) FILTER (WHERE dispatched_at >= $3))::float8 AS miss_24h,
          (AVG(dependency_count) FILTER (WHERE dispatched_at >= $1))::float8 AS dep_5m,
          (AVG(dependency_count) FILTER (WHERE dispatched_at >= $2))::float8 AS dep_1h,
          (AVG(dependency_count) FILTER (WHERE dispatched_at >= $3))::float8 AS dep_24h
        FROM dispatched_job
        WHERE kind = {kind} AND ready_at IS NOT NULL AND missing_count IS NOT NULL AND dispatched_at >= $3
    "#,
        kind = i16::from(gradient_entity::dispatched_job::DispatchedJobKind::Compute)
    )
}

#[derive(Clone, Copy, Debug, Default, FromQueryResult)]
struct LargeTransferTotals {
    large_transfers: i64,
    stored_bytes: Option<f64>,
    busy_secs: Option<f64>,
}

gradient_db::sql! {
    LARGE_TRANSFER_COUNT_BYTES_ACTIVE_SECONDS = r#"
        WITH span AS (
          SELECT p.bytes,
                 d.finished_at - make_interval(secs => (d.worker_elapsed_ms - p.start_ms) / 1000.0) AS started,
                 d.finished_at - make_interval(secs => (d.worker_elapsed_ms - p.end_ms) / 1000.0) AS ended
          FROM dispatched_job_phase p
          JOIN dispatched_job d ON d.id = p.dispatched_job
          WHERE p.phase = $2 AND p.created_at >= $1 AND p.bytes > $3 AND p.end_ms > p.start_ms
            AND d.finished_at IS NOT NULL AND d.worker_elapsed_ms IS NOT NULL
        ),
        change AS (
          SELECT bytes, started AS at, 1 AS delta FROM span
          UNION ALL
          SELECT 0, ended, -1 FROM span
        ),
        running AS (
          SELECT bytes, delta,
                 SUM(delta) OVER w AS running_transfers,
                 EXTRACT(EPOCH FROM LEAD(at) OVER w - at)::float8 AS secs
          FROM change
          WINDOW w AS (ORDER BY at, delta ROWS UNBOUNDED PRECEDING)
        )
        SELECT COUNT(*) FILTER (WHERE delta = 1)::bigint AS large_transfers,
               SUM(bytes)::float8 AS stored_bytes,
               SUM(secs) FILTER (WHERE running_transfers > 0)::float8 AS busy_secs
        FROM running
    "#,
        params = [Now, Int(12), Int(1048576)];
}

const MIN_LARGE_TRANSFERS_FOR_THROUGHPUT: i64 = 5;

fn positive(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite() && *v > 0.0)
}

#[derive(Debug, Default, FromQueryResult)]
struct CompressionRow {
    ratio: Option<f64>,
}

gradient_db::sql! {
    STORED_TO_NAR_RATIO = r#"
        SELECT (SUM(push.bytes)::float8 / NULLIF(SUM(c.bytes), 0))::float8 AS ratio
        FROM (
          SELECT dispatched_job, parent_seq, SUM(bytes) AS bytes
          FROM dispatched_job_phase
          WHERE phase = $2 AND created_at >= $1 AND parent_seq IS NOT NULL
          GROUP BY dispatched_job, parent_seq
        ) push
        JOIN dispatched_job_phase c
          ON c.dispatched_job = push.dispatched_job AND c.seq = push.parent_seq
        WHERE c.phase = $3 AND c.bytes > 0
    "#,
        params = [Now, Int(12), Int(11)];
}

const RECENT_TRANSFER_WINDOW_HOURS: i64 = 24;

pub(crate) const TRANSFER_COST_WINDOW_DAYS: i64 = 7;
#[derive(Debug, FromQueryResult)]
struct SlowdownPerBuildFitRow {
    worker_id: String,
    package_count: i64,
    fit_row_count: i64,
    build_count_range: f64,
    slope: f64,
}

gradient_db::sql! {
    CONCURRENT_BUILD_SLOWDOWN_FIT = r#"
        WITH build_medians_by_concurrency AS (
          SELECT worker_id, architecture, pname, concurrent_builds::float8 AS other_builds,
                 COUNT(*) AS row_count,
                 percentile_cont(0.5) WITHIN GROUP (ORDER BY build_time_ms)::float8 AS build_ms
          FROM derivation_metric
          WHERE created_at >= $1 AND pname IS NOT NULL AND NOT oom_killed
            AND build_time_ms > 0 AND concurrent_builds >= 0 AND cpu_time_ms IS NOT NULL
          GROUP BY worker_id, architecture, pname, concurrent_builds
        ),
        slow_build_packages AS (
          SELECT worker_id, architecture, pname
          FROM build_medians_by_concurrency
          GROUP BY worker_id, architecture, pname
          HAVING COUNT(*) > 1
             AND percentile_cont(0.5) WITHIN GROUP (ORDER BY build_ms) >= $2::float8
        ),
        fitted AS (
          SELECT medians.*
          FROM build_medians_by_concurrency medians
          JOIN slow_build_packages USING (worker_id, architecture, pname)
        ),
        worker_package_pair_slowdown AS (
          SELECT worker_id, architecture, pname,
                 CASE WHEN fewer.build_ms * more.other_builds > more.build_ms * fewer.other_builds
                      THEN (more.build_ms - fewer.build_ms)
                           / (fewer.build_ms * more.other_builds - more.build_ms * fewer.other_builds)
                      ELSE 'Infinity' END AS slowdown
          FROM fitted fewer
          JOIN fitted more USING (worker_id, architecture, pname)
          WHERE fewer.other_builds < more.other_builds
        ),
        worker_package_median_slowdown AS (
          SELECT worker_id, percentile_disc(0.5) WITHIN GROUP (ORDER BY slowdown) AS slowdown
          FROM worker_package_pair_slowdown
          GROUP BY worker_id, architecture, pname
        ),
        worker_fit_rows_and_parallel_range AS (
          SELECT worker_id, SUM(row_count)::bigint AS fit_row_count,
                 MAX(other_builds) - MIN(other_builds) AS build_count_range
          FROM fitted
          GROUP BY worker_id
        )
        SELECT worker_id, COUNT(*) AS package_count, fit_row_count, build_count_range,
               percentile_disc(0.5) WITHIN GROUP (ORDER BY slowdown)::float8 AS slope
        FROM worker_package_median_slowdown
        JOIN worker_fit_rows_and_parallel_range USING (worker_id)
        GROUP BY worker_id, fit_row_count, build_count_range
    "#,
        params = [Now, Int(1000)];
}

const SLOWDOWN_HISTORY_WINDOW_HOURS: i64 = 24;
const MIN_MEDIAN_BUILD_TIME_FOR_SLOWDOWN: std::time::Duration = std::time::Duration::from_secs(1);
const MIN_PACKAGES_FOR_SLOWDOWN_SLOPE: i64 = 5;
const MIN_ROWS_FOR_SLOWDOWN_SLOPE: i64 = 20;
const MIN_CONCURRENT_BUILD_RANGE_FOR_SLOWDOWN_SLOPE: f64 = 4.0;
const MAX_BUILD_CONTENTION_PER_BUILD: f64 = 0.5;

fn trusted_slowdown_slope(row: &SlowdownPerBuildFitRow) -> Option<f64> {
    (row.package_count >= MIN_PACKAGES_FOR_SLOWDOWN_SLOPE
        && row.fit_row_count >= MIN_ROWS_FOR_SLOWDOWN_SLOPE
        && row.build_count_range >= MIN_CONCURRENT_BUILD_RANGE_FOR_SLOWDOWN_SLOPE)
        .then(|| row.slope.clamp(0.0, MAX_BUILD_CONTENTION_PER_BUILD))
}

fn trusted_slowdown_by_worker(rows: Vec<SlowdownPerBuildFitRow>) -> HashMap<String, f64> {
    rows.into_iter()
        .filter_map(|row| trusted_slowdown_slope(&row).map(|slope| (row.worker_id, slope)))
        .collect()
}

async fn concurrent_build_slowdown_fit(
    db: &impl ConnectionTrait,
    now: chrono::NaiveDateTime,
) -> Result<HashMap<String, f64>, DbErr> {
    let since = now - chrono::Duration::hours(SLOWDOWN_HISTORY_WINDOW_HOURS);
    let min_median_build_ms = MIN_MEDIAN_BUILD_TIME_FOR_SLOWDOWN.as_secs_f64() * 1000.0;
    let rows = SlowdownPerBuildFitRow::find_by_statement(
        CONCURRENT_BUILD_SLOWDOWN_FIT.bind([since.into(), min_median_build_ms.into()]),
    )
    .all(db)
    .await?;
    Ok(trusted_slowdown_by_worker(rows))
}

gradient_db::sql! {
    JOB_START_AFTER_IDLE_QUERY = r#"
        WITH job AS (
          SELECT d.worker_id, d.dispatched_at, d.finished_at, d.worker_elapsed_ms,
                 GREATEST(
                   MAX(COALESCE(d.finished_at, 'infinity')) OVER (
                     PARTITION BY d.worker_id ORDER BY d.dispatched_at, d.id
                     ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
                   ),
                   c.connected_at
                 ) AS idle_since
          FROM dispatched_job d
          LEFT JOIN worker_connection c ON c.id = d.worker_connection
          WHERE d.dispatched_at >= $1
        )
        SELECT worker_id,
               EXTRACT(EPOCH FROM dispatched_at - idle_since)::float8 AS idle_secs,
               GREATEST(
                 EXTRACT(EPOCH FROM finished_at - dispatched_at) - worker_elapsed_ms / 1000.0, 0
               )::float8 AS start_delay_secs
        FROM job
        WHERE idle_since < dispatched_at
          AND finished_at IS NOT NULL AND worker_elapsed_ms IS NOT NULL
        ORDER BY worker_id, idle_secs
    "#,
        params = [Now];
}

#[derive(Debug, FromQueryResult)]
struct WorkerIdleStartDelayRow {
    worker_id: String,
    idle_secs: f64,
    start_delay_secs: f64,
}

async fn query_worker_starts(
    db: &impl ConnectionTrait,
    now: chrono::NaiveDateTime,
) -> Result<HashMap<String, Vec<WorkerStartSample>>, DbErr> {
    let since = now - chrono::Duration::days(TRANSFER_COST_WINDOW_DAYS);
    let rows =
        WorkerIdleStartDelayRow::find_by_statement(JOB_START_AFTER_IDLE_QUERY.bind([since.into()]))
            .all(db)
            .await?;
    let mut starts: HashMap<String, Vec<WorkerStartSample>> = HashMap::new();
    for row in rows {
        starts
            .entry(row.worker_id)
            .or_default()
            .push(WorkerStartSample {
                idle_secs: row.idle_secs,
                start_delay_secs: row.start_delay_secs,
            });
    }
    Ok(starts)
}

async fn stored_to_nar_ratio(
    db: &impl ConnectionTrait,
    since: chrono::NaiveDateTime,
) -> Result<Option<f64>, DbErr> {
    Ok(CompressionRow::find_by_statement(STORED_TO_NAR_RATIO.bind([
        since.into(),
        JobPhase::NarPush.as_i16().into(),
        JobPhase::Compress.as_i16().into(),
    ]))
    .one(db)
    .await?
    .and_then(|row| positive(row.ratio)))
}

async fn learned_compression_ratio(
    db: &impl ConnectionTrait,
    now: chrono::NaiveDateTime,
) -> Result<Option<f64>, DbErr> {
    let day = now - chrono::Duration::hours(RECENT_TRANSFER_WINDOW_HOURS);
    match stored_to_nar_ratio(db, day).await? {
        Some(ratio) => Ok(Some(ratio)),
        None => {
            stored_to_nar_ratio(db, now - chrono::Duration::days(TRANSFER_COST_WINDOW_DAYS)).await
        }
    }
}

async fn recent_cache_throughput_while_transfers_ran(
    db: &impl ConnectionTrait,
    now: chrono::NaiveDateTime,
    phase: JobPhase,
) -> Result<Option<f64>, DbErr> {
    for window in [
        chrono::Duration::hours(RECENT_TRANSFER_WINDOW_HOURS),
        chrono::Duration::days(TRANSFER_COST_WINDOW_DAYS),
    ] {
        let totals = LargeTransferTotals::find_by_statement(
            LARGE_TRANSFER_COUNT_BYTES_ACTIVE_SECONDS.bind([
                (now - window).into(),
                phase.as_i16().into(),
                (SMALL_TRANSFER_BYTES as i64).into(),
            ]),
        )
        .one(db)
        .await?
        .unwrap_or_default();
        if totals.large_transfers >= MIN_LARGE_TRANSFERS_FOR_THROUGHPUT
            && let Some((bytes, secs)) =
                positive(totals.stored_bytes).zip(positive(totals.busy_secs))
        {
            return Ok(Some(bytes * 8.0 / 1_000_000.0 / secs));
        }
    }
    Ok(None)
}

#[derive(Debug, Default)]
pub struct CachedQuery<T> {
    pub value: T,
    fetched_at: Option<chrono::NaiveDateTime>,
}

impl<T> CachedQuery<T> {
    fn is_stale(&self, now: chrono::NaiveDateTime, reuse_period: std::time::Duration) -> bool {
        !self
            .fetched_at
            .is_some_and(|at| (now - at).to_std().is_ok_and(|age| age < reuse_period))
    }

    fn store_or_keep(&mut self, now: chrono::NaiveDateTime, result: Result<T, DbErr>, query: &str) {
        match result {
            Ok(value) => {
                self.value = value;
                self.fetched_at = Some(now);
            }
            Err(e) => {
                error!(error = %e, query, "instance metrics: query failed, keeping the previous result");
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct LongWindowFits {
    pub worker_transfer_timing: CachedQuery<WorkerTransferTiming>,
    pub storage_download_rate_mbps: CachedQuery<Option<f64>>,
    pub storage_upload_rate_mbps: CachedQuery<Option<f64>>,
    pub compression_ratio: CachedQuery<Option<f64>>,
    pub parallel_slowdown: CachedQuery<HashMap<String, f64>>,
    pub worker_start_samples: CachedQuery<Arc<HashMap<String, Vec<WorkerStartSample>>>>,
    eval_ram: CachedQuery<Vec<EvalHistoryRow>>,
    eval_durations: CachedQuery<Vec<EvalDurationRow>>,
}

impl LongWindowFits {
    #[cfg(test)]
    pub async fn refresh_stale(
        &mut self,
        db: &impl ConnectionTrait,
        now: chrono::NaiveDateTime,
        reuse_period: std::time::Duration,
    ) {
        self.refresh_stale_transfer_costs(db, now, reuse_period)
            .await;
        self.refresh_stale_parallel_slowdown(db, now, reuse_period)
            .await;
        self.refresh_stale_worker_start_samples(db, now, reuse_period)
            .await;
        self.refresh_stale_eval_history(db, now, reuse_period).await;
    }

    pub async fn refresh_stale_parallel_slowdown(
        &mut self,
        db: &impl ConnectionTrait,
        now: chrono::NaiveDateTime,
        reuse_period: std::time::Duration,
    ) {
        if self.parallel_slowdown.is_stale(now, reuse_period) {
            let fit = concurrent_build_slowdown_fit(db, now).await;
            self.parallel_slowdown
                .store_or_keep(now, fit, "parallel build slowdown fit");
        }
    }

    pub async fn refresh_stale_worker_start_samples(
        &mut self,
        db: &impl ConnectionTrait,
        now: chrono::NaiveDateTime,
        reuse_period: std::time::Duration,
    ) {
        if self.worker_start_samples.is_stale(now, reuse_period) {
            let starts = query_worker_starts(db, now).await.map(Arc::new);
            self.worker_start_samples
                .store_or_keep(now, starts, "worker starts after idle time");
        }
    }

    pub async fn refresh_stale_transfer_costs(
        &mut self,
        db: &impl ConnectionTrait,
        now: chrono::NaiveDateTime,
        reuse_period: std::time::Duration,
    ) {
        if self.worker_transfer_timing.is_stale(now, reuse_period) {
            let costs = load_worker_costs(db, now).await;
            self.worker_transfer_timing
                .store_or_keep(now, costs, "worker transfer costs");
        }
        for (rate, phase) in [
            (&mut self.storage_upload_rate_mbps, JobPhase::NarPush),
            (&mut self.storage_download_rate_mbps, JobPhase::NarFetch),
        ] {
            if rate.is_stale(now, reuse_period) {
                let measured = recent_cache_throughput_while_transfers_ran(db, now, phase).await;
                rate.store_or_keep(now, measured, "cache storage throughput");
            }
        }
        if self.compression_ratio.is_stale(now, reuse_period) {
            let ratio = learned_compression_ratio(db, now).await;
            self.compression_ratio
                .store_or_keep(now, ratio, "compression ratio");
        }
    }

    pub async fn refresh_stale_eval_history(
        &mut self,
        db: &impl ConnectionTrait,
        now: chrono::NaiveDateTime,
        reuse_period: std::time::Duration,
    ) {
        if self.eval_ram.is_stale(now, reuse_period) {
            let rows = eval_ram_rows(db, now).await;
            self.eval_ram
                .store_or_keep(now, rows, "eval history p95 RAM");
        }
        if self.eval_durations.is_stale(now, reuse_period) {
            let rows = eval_duration_rows(db, now).await;
            self.eval_durations
                .store_or_keep(now, rows, "eval history durations");
        }
    }

    pub fn eval_history(&self, fleet_core_score: Option<f64>) -> EvalHistory {
        EvalHistory {
            fleet_core_score,
            ..EvalHistory::from_rows(
                self.eval_ram.value.clone(),
                self.eval_durations.value.clone(),
            )
        }
    }
}

pub async fn compute_instance_context(
    db: &impl ConnectionTrait,
    counts: InstanceCounts,
    fits: &LongWindowFits,
    now: chrono::NaiveDateTime,
) -> gradient_pool::score::InstanceContext {
    let c5m = now - chrono::Duration::minutes(5);
    let c1h = now - chrono::Duration::hours(1);
    let c24h = now - chrono::Duration::hours(24);

    let metric = match MetricRow::find_by_statement(INSTANCE_METRIC_WINDOWS.bind([
        c5m.into(),
        c1h.into(),
        c24h.into(),
        MAX_EXCLUDED_PEAK_RAM_MB.into(),
    ]))
    .one(db)
    .await
    {
        Ok(row) => row.unwrap_or_default(),
        Err(e) => {
            error!(error = %e, "instance metrics: derivation_metric query failed");
            MetricRow::default()
        }
    };

    let assignment_id =
        match AssignmentWindowRow::find_by_statement(INSTANCE_DISPATCH_WINDOWS.bind([
            c5m.into(),
            c1h.into(),
            c24h.into(),
        ]))
        .one(db)
        .await
        {
            Ok(row) => row.unwrap_or_default(),
            Err(e) => {
                error!(error = %e, "instance metrics: dispatched_job query failed");
                AssignmentWindowRow::default()
            }
        };

    gradient_pool::score::InstanceContext {
        wait_secs: windowed(
            assignment_id.wait_5m,
            assignment_id.wait_1h,
            assignment_id.wait_24h,
        ),
        build_time_ms: windowed(
            metric.build_time_5m,
            metric.build_time_1h,
            metric.build_time_24h,
        ),
        build_time_median_ms: windowed(
            metric.build_median_5m,
            metric.build_median_1h,
            metric.build_median_24h,
        ),
        peak_ram_mb: windowed(metric.peak_ram_5m, metric.peak_ram_1h, metric.peak_ram_24h),
        cpu_time_ms: windowed(metric.cpu_time_5m, metric.cpu_time_1h, metric.cpu_time_24h),
        avg_cpu_pct: windowed(metric.cpu_pct_5m, metric.cpu_pct_1h, metric.cpu_pct_24h),
        disk_bytes: windowed(metric.disk_5m, metric.disk_1h, metric.disk_24h),
        oom_rate: windowed(metric.oom_5m, metric.oom_1h, metric.oom_24h),
        closure_size: windowed(metric.closure_5m, metric.closure_1h, metric.closure_24h),
        nar_size_mb: windowed(
            assignment_id.nar_5m,
            assignment_id.nar_1h,
            assignment_id.nar_24h,
        ),
        missing_paths: windowed(
            assignment_id.miss_5m,
            assignment_id.miss_1h,
            assignment_id.miss_24h,
        ),
        dependency_cnt: windowed(
            assignment_id.dep_5m,
            assignment_id.dep_1h,
            assignment_id.dep_24h,
        ),
        completed: windowed(
            Some(metric.completed_5m),
            Some(metric.completed_1h),
            Some(metric.completed_24h),
        ),
        active_builds: counts.active_builds,
        pending_builds: counts.pending_builds,
        total_workers: counts.total_workers,
        idle_workers: counts.idle_workers,
        cpu_core_score_mean: counts.cpu_core_score_mean,
        compression_ratio: fits.compression_ratio.value,
        storage_download_rate_mbps: fits.storage_download_rate_mbps.value,
        storage_upload_rate_mbps: fits.storage_upload_rate_mbps.value,
        input_download_costs_by_bytes: fits.worker_transfer_timing.value.download.clone(),
        output_upload_costs: fits.worker_transfer_timing.value.upload.clone(),
        substitute_transfer_costs_by_bytes: fits.worker_transfer_timing.value.substitute.clone(),
        upload_concurrency: Some(counts.upload_concurrency),
        max_concurrent_nar_downloads: Some(counts.max_concurrent_nar_downloads),
        contention_per_worker: fits.parallel_slowdown.value.clone(),
        starts_after_idle_by_worker: Arc::clone(&fits.worker_start_samples.value),
        ..Default::default()
    }
}

#[derive(Clone, Debug, Default, FromQueryResult)]
struct EvalHistoryRow {
    task: TaskId,
    p95_ram: f64,
    samples: i64,
}

gradient_db::sql! {
    EVAL_HISTORY_P95_RAM = concat!(r#"
        SELECT e.task AS task,
               COALESCE(percentile_cont(0.95) WITHIN GROUP (ORDER BY m.peak_rss_mb), 0)::float8 AS p95_ram,
               COUNT(*)::bigint AS samples
        FROM evaluation_metric m
        JOIN evaluation e ON e.id = m.evaluation
        WHERE m.created_at >= $1 AND e.task IS NOT NULL
          AND "#, gradient_db::exclude_sbom_evaluations!("e"), r#"
        GROUP BY e.task
    "#),
        params = [Now];
}

#[derive(Clone, Debug, Default, FromQueryResult)]
struct EvalDurationRow {
    task: TaskId,
    fetch_ms: Option<f64>,
    fetch_samples: i64,
    evaluate_ms: Option<f64>,
    evaluate_samples: i64,
}

gradient_db::sql! {
    EVAL_HISTORY_DURATION = concat!(r#"
        WITH job AS (
          SELECT d.task, d.worker_elapsed_ms AS elapsed,
                 SUM(p.end_ms - p.start_ms) FILTER (WHERE p.phase = $4 AND p.parent_seq IS NULL) AS fetch_ms,
                 BOOL_OR(p.phase IN ($5, $6)) AS evaluated
          FROM dispatched_job d
          JOIN dispatched_job_phase p
            ON p.dispatched_job = d.id AND p.phase IN ($4, $5, $6)
          JOIN evaluation e ON e.id = d.evaluation_id AND "#, gradient_db::exclude_sbom_evaluations!("e"), r#"
          WHERE d.kind = $2 AND d.outcome = $3 AND d.dispatched_at >= $1
            AND d.task IS NOT NULL AND d.worker_elapsed_ms IS NOT NULL
          GROUP BY d.id, d.task, d.worker_elapsed_ms
        )
        SELECT task,
               (percentile_cont(0.5) WITHIN GROUP (ORDER BY fetch_ms))::float8 AS fetch_ms,
               COUNT(fetch_ms)::bigint AS fetch_samples,
               (percentile_cont(0.5) WITHIN GROUP (ORDER BY elapsed - COALESCE(fetch_ms, 0))
                 FILTER (WHERE evaluated))::float8 AS evaluate_ms,
               (COUNT(*) FILTER (WHERE evaluated))::bigint AS evaluate_samples
        FROM job
        GROUP BY task
    "#),
        params = [Now, Int(0), Int(0), Int(0), Int(2), Int(3)];
}

const EVAL_DURATION_WINDOW_DAYS: i64 = 7;

#[derive(Debug, Default, Clone, Copy)]
struct EvalDurations {
    fetch_ms: Option<u64>,
    evaluate_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default)]
struct EvalRam {
    p95_mb: u64,
    samples: u32,
}

#[derive(Debug, Default)]
pub struct EvalHistory {
    tasks: HashMap<TaskId, EvalRam>,
    durations: HashMap<TaskId, EvalDurations>,
    fleet: EvalDurations,
    fleet_core_score: Option<f64>,
}

impl EvalHistory {
    pub fn for_job(&self, task: TaskId, steps: &[FlakeStep]) -> BuildEstimate {
        let ram = self.tasks.get(&task).copied();
        let own = self.durations.get(&task).copied().unwrap_or_default();
        let mut from_fleet_mean = false;
        let mut part = |runs: bool, own: Option<u64>, fleet: Option<u64>| {
            if !runs {
                return Some(0);
            }
            own.or_else(|| {
                from_fleet_mean = true;
                fleet
            })
        };
        let fetch_ms = part(
            steps.contains(&FlakeStep::FetchFlake),
            own.fetch_ms,
            self.fleet.fetch_ms,
        );
        let evaluate_ms = part(
            steps.iter().any(|s| *s != FlakeStep::FetchFlake),
            own.evaluate_ms,
            self.fleet.evaluate_ms,
        );

        let expected_ms = fetch_ms.zip(evaluate_ms).map(|(f, e)| f + e);
        let own_samples = if from_fleet_mean {
            0
        } else {
            ram.map_or(1, |r| r.samples.max(1))
        };
        BuildEstimate::fixed(
            ram.map(|r| r.p95_mb),
            expected_ms.map(|ms| self.at_reference_core_score(ms)),
            own_samples,
        )
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded and positive"
    )]
    fn at_reference_core_score(&self, ms: u64) -> u64 {
        let measured_on = self.fleet_core_score.filter(|s| *s > 0.0);
        measured_on.map_or(ms, |score| {
            (ms as f64 * score / gradient_pool::score::weights::REFERENCE_CORE_SCORE).round() as u64
        })
    }

    fn from_rows(ram: Vec<EvalHistoryRow>, rows: Vec<EvalDurationRow>) -> Self {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "whole number clamped at zero"
        )]
        let tasks = ram
            .into_iter()
            .map(|r| {
                (
                    r.task,
                    EvalRam {
                        p95_mb: r.p95_ram.max(0.0).trunc() as u64,
                        samples: u32::try_from(r.samples.max(0)).unwrap_or(u32::MAX),
                    },
                )
            })
            .collect();

        #[expect(
            clippy::cast_possible_truncation,
            reason = "whole number of milliseconds"
        )]
        let mean = |pick: fn(&EvalDurationRow) -> (Option<f64>, i64)| {
            let (sum, runs) = rows
                .iter()
                .map(pick)
                .fold((0.0, 0.0), |(sum, runs), (ms, n)| {
                    (sum + ms.unwrap_or(0.0).max(0.0) * n as f64, runs + n as f64)
                });
            (runs > 0.0).then(|| (sum / runs).trunc() as u64)
        };
        let fleet = EvalDurations {
            fetch_ms: mean(|r| (r.fetch_ms, r.fetch_samples)),
            evaluate_ms: mean(|r| (r.evaluate_ms, r.evaluate_samples)),
        };
        let durations = rows
            .iter()
            .map(|r| {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "whole number clamped at zero"
                )]
                let ms = |v: Option<f64>| v.map(|ms| ms.max(0.0).trunc() as u64);
                (
                    r.task,
                    EvalDurations {
                        fetch_ms: ms(r.fetch_ms),
                        evaluate_ms: ms(r.evaluate_ms),
                    },
                )
            })
            .collect();

        Self {
            tasks,
            durations,
            fleet,
            fleet_core_score: None,
        }
    }
}

async fn eval_ram_rows(
    db: &impl ConnectionTrait,
    now: chrono::NaiveDateTime,
) -> Result<Vec<EvalHistoryRow>, DbErr> {
    let since = now - chrono::Duration::hours(24);
    EvalHistoryRow::find_by_statement(EVAL_HISTORY_P95_RAM.bind([since.into()]))
        .all(db)
        .await
}

async fn eval_duration_rows(
    db: &impl ConnectionTrait,
    now: chrono::NaiveDateTime,
) -> Result<Vec<EvalDurationRow>, DbErr> {
    use gradient_entity::dispatched_job::{DispatchedJobKind, DispatchedJobOutcome};

    EvalDurationRow::find_by_statement(EVAL_HISTORY_DURATION.bind([
        (now - chrono::Duration::days(EVAL_DURATION_WINDOW_DAYS)).into(),
        i16::from(DispatchedJobKind::Eval).into(),
        i16::from(DispatchedJobOutcome::Completed).into(),
        JobPhase::Fetch.as_i16().into(),
        JobPhase::EvalFlake.as_i16().into(),
        JobPhase::EvalDerivations.as_i16().into(),
    ]))
    .all(db)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    const FETCH: &[FlakeStep] = &[FlakeStep::FetchFlake];
    const EVALUATE: &[FlakeStep] = &[FlakeStep::EvaluateFlake, FlakeStep::EvaluateDerivations];
    const BOTH: &[FlakeStep] = &[
        FlakeStep::FetchFlake,
        FlakeStep::EvaluateFlake,
        FlakeStep::EvaluateDerivations,
    ];

    #[tokio::test]
    async fn reading_package_descriptions_does_not_count_as_an_evaluation_of_the_flake() {
        use gradient_entity::dispatched_job::DispatchedJobOutcome;
        use gradient_entity::evaluation::EvaluationKind;
        use gradient_entity::evaluation_metric;
        use gradient_types::EvaluationId;

        let now = gradient_types::now();
        let (build, sbom) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let evaluate = JobPhase::EvalFlake.as_i16();
        let db = gradient_fixtures::shape::shape()
            .evaluation(build)
            .eval_assignment()
            .dispatched_at(now)
            .closed(DispatchedJobOutcome::Completed, now)
            .worker_elapsed_ms(60_000)
            .phase(evaluate, 0, 60_000)
            .evaluation(sbom)
            .same_task_as(build)
            .evaluation_kind(EvaluationKind::Sbom)
            .evaluation_option(|e| e.concurrent = true)
            .eval_assignment()
            .dispatched_at(now)
            .closed(DispatchedJobOutcome::Completed, now)
            .worker_elapsed_ms(2_000)
            .phase(evaluate, 0, 2_000)
            .into_database()
            .await;

        for (evaluation, peak_rss_mb) in [(build, 4_000), (sbom, 100)] {
            gradient_db::rows::insert::<evaluation_metric::Entity, _>(
                &db.connection(),
                evaluation_metric::Model {
                    id: gradient_types::ids::EvaluationMetricId::now_v7(),
                    evaluation,
                    peak_rss_mb,
                    created_at: now,
                    ..Default::default()
                },
            )
            .await
            .expect("the metric");
        }

        let rows = eval_duration_rows(&db.connection(), now)
            .await
            .expect("the durations");
        let ram = eval_ram_rows(&db.connection(), now)
            .await
            .expect("the memory use");
        db.finish().await;

        let measured: Vec<_> = rows
            .iter()
            .map(|row| (row.evaluate_ms, row.evaluate_samples))
            .collect();
        assert_eq!(measured, [(Some(60_000.0), 1)]);
        let ram: Vec<_> = ram.iter().map(|row| (row.p95_ram, row.samples)).collect();
        assert_eq!(ram, [(4_000.0, 1)]);
    }

    fn durations(task: TaskId, fetch_ms: Option<f64>, evaluate_ms: Option<f64>) -> EvalDurationRow {
        EvalDurationRow {
            task,
            fetch_ms,
            fetch_samples: i64::from(fetch_ms.is_some()) * 2,
            evaluate_ms,
            evaluate_samples: i64::from(evaluate_ms.is_some()) * 2,
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded and positive"
    )]
    fn expected_ms(history: &EvalHistory, task: TaskId, steps: &[FlakeStep]) -> Option<u64> {
        history
            .for_job(task, steps)
            .build_ms(gradient_pool::score::weights::REFERENCE_CORES)
            .map(|ms| ms.round() as u64)
    }

    fn from_fleet_mean(history: &EvalHistory, task: TaskId, steps: &[FlakeStep]) -> bool {
        history.for_job(task, steps).own_samples == 0
    }

    #[test]
    fn a_job_is_estimated_by_the_fetch_and_evaluation_it_runs() {
        let task = TaskId::now_v7();
        let history = EvalHistory::from_rows(
            Vec::new(),
            vec![durations(task, Some(20_000.0), Some(300_000.0))],
        );

        assert_eq!(expected_ms(&history, task, FETCH), Some(20_000));
        assert_eq!(expected_ms(&history, task, EVALUATE), Some(300_000));
        assert_eq!(expected_ms(&history, task, BOTH), Some(320_000));
        assert!(!from_fleet_mean(&history, task, BOTH));
    }

    #[test]
    fn a_task_without_runs_of_a_step_takes_the_mean_of_every_task() {
        let (seen, fetched_only, unseen) = (TaskId::now_v7(), TaskId::now_v7(), TaskId::now_v7());
        let history = EvalHistory::from_rows(
            Vec::new(),
            vec![
                durations(seen, Some(10_000.0), Some(100_000.0)),
                durations(TaskId::now_v7(), Some(30_000.0), Some(300_000.0)),
                durations(fetched_only, Some(40_000.0), None),
            ],
        );

        assert_eq!(expected_ms(&history, unseen, FETCH), Some(26_666));
        assert_eq!(expected_ms(&history, unseen, EVALUATE), Some(200_000));
        assert_eq!(expected_ms(&history, fetched_only, BOTH), Some(240_000));
        assert!(from_fleet_mean(&history, fetched_only, BOTH));
        assert!(!from_fleet_mean(&history, fetched_only, FETCH));
    }

    #[test]
    fn a_step_nobody_measured_leaves_the_job_unestimated() {
        let task = TaskId::now_v7();
        let history =
            EvalHistory::from_rows(Vec::new(), vec![durations(task, Some(5_000.0), None)]);

        assert_eq!(expected_ms(&history, task, BOTH), None);
        assert_eq!(expected_ms(&history, task, FETCH), Some(5_000));
    }

    #[test]
    fn an_evaluation_measured_on_the_fleet_is_moved_to_the_reference_core_score() {
        let task = TaskId::now_v7();
        let history = EvalHistory {
            fleet_core_score: Some(2_000.0),
            ..EvalHistory::from_rows(Vec::new(), vec![durations(task, Some(20_000.0), None)])
        };

        assert_eq!(expected_ms(&history, task, FETCH), Some(10_000));
    }

    async fn insert_build_metrics(
        conn: &impl ConnectionTrait,
        builds: impl IntoIterator<Item = (&'static str, i32, i64)>,
    ) {
        insert_worker_build_metrics(conn, "w1", None, builds).await;
    }

    async fn insert_worker_build_metrics(
        conn: &impl ConnectionTrait,
        worker_id: &str,
        cpu_core_score: Option<i32>,
        builds: impl IntoIterator<Item = (&'static str, i32, i64)>,
    ) {
        use gradient_entity::derivation_metric;
        use gradient_entity::ids::DerivationMetricId;
        use gradient_types::ids::DerivationId;

        for (pname, concurrent_builds, build_time_ms) in builds {
            let row = derivation_metric::Model {
                id: DerivationMetricId::now_v7(),
                derivation: DerivationId::now_v7(),
                architecture: "x86_64-linux".into(),
                pname: Some(pname.into()),
                worker_id: worker_id.into(),
                cpu_core_score,
                build_time_ms: Some(build_time_ms),
                cpu_time_ms: Some(build_time_ms),
                concurrent_builds: Some(concurrent_builds),
                output_count: 1,
                created_at: gradient_types::now() - chrono::Duration::minutes(10),
                ..Default::default()
            };
            gradient_db::rows::insert::<derivation_metric::Entity, _>(conn, row)
                .await
                .expect("the metric row is written");
        }
    }

    const PACKAGE_ALONE_BUILD_MS: [(&str, i64); 5] = [
        ("hello", 10_000),
        ("curl", 60_000),
        ("openssl", 300_000),
        ("bash", 30_000),
        ("zlib", 5_000),
    ];

    fn runs_of(
        pname: &'static str,
        concurrent_builds: i32,
        build_time_ms: i64,
    ) -> [(&'static str, i32, i64); 4] {
        [(pname, concurrent_builds, build_time_ms); 4]
    }

    async fn insert_finished_job(
        db: &gradient_fixtures::database::TestDatabase,
        start: chrono::NaiveDateTime,
        [assigned_secs, end_secs, elapsed_secs]: [i64; 3],
    ) {
        use gradient_entity::dispatched_job;

        let connection = db.ensure_open_worker_connection_id("w1").await;
        let row = dispatched_job::Model {
            id: gradient_types::ids::DispatchedJobId::now_v7(),
            worker_id: "w1".into(),
            worker_connection: Some(connection),
            dispatched_at: start + chrono::Duration::seconds(assigned_secs),
            finished_at: Some(start + chrono::Duration::seconds(end_secs)),
            worker_elapsed_ms: Some(elapsed_secs * 1000),
            ..Default::default()
        };
        gradient_db::rows::insert::<dispatched_job::Entity, _>(&db.connection(), row)
            .await
            .expect("the job is written");
    }

    #[tokio::test]
    async fn worker_starts_hold_the_first_job_after_each_idle_time() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let start = gradient_types::now() - chrono::Duration::hours(1);
        insert_finished_job(&db, start, [-900, -890, 10]).await;
        db.execute(
            "UPDATE worker_connection SET connected_at = connected_at - interval '65 minutes'",
        )
        .await;
        for times in [
            [0, 100, 49],
            [1, 60, 8],
            [90, 110, 20],
            [130, 140, 10],
            [140, 150, 9],
        ] {
            insert_finished_job(&db, start, times).await;
        }

        let starts = query_worker_starts(&db.connection(), gradient_types::now())
            .await
            .expect("the query runs");

        let rounded: Vec<_> = starts["w1"]
            .iter()
            .map(|start| [start.idle_secs, start.start_delay_secs].map(f64::round))
            .collect();
        assert_eq!(rounded, [[20.0, 0.0], [300.0, 51.0]]);
        db.finish().await;
    }

    #[tokio::test]
    async fn concurrent_build_slowdown_fit_learns_eight_percent_per_build() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (pname, alone_ms) in PACKAGE_ALONE_BUILD_MS {
            insert_build_metrics(&conn, runs_of(pname, 0, alone_ms)).await;
            insert_build_metrics(&conn, runs_of(pname, 10, alone_ms * 18 / 10)).await;
        }

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        let worker = learned["w1"];
        assert!((0.075..=0.085).contains(&worker), "worker slope {worker}");
        db.finish().await;
    }

    #[tokio::test]
    async fn fast_builds_same_package_outliers_learn_no_slowdown() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for others in [0, 2, 5, 9, 14] {
            insert_build_metrics(&conn, runs_of("unit-file", others, 300)).await;
            for (pname, alone_ms) in PACKAGE_ALONE_BUILD_MS {
                insert_build_metrics(&conn, runs_of(pname, others, alone_ms)).await;
            }
        }
        insert_build_metrics(&conn, [("unit-file", 14, 3_000)]).await;
        for (pname, alone_ms) in PACKAGE_ALONE_BUILD_MS {
            let outliers = [9, 14].map(|others| (pname, others, alone_ms * 10));
            insert_build_metrics(&conn, outliers).await;
        }

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        let slope = learned["w1"];
        assert!(slope < 0.01, "worker slope {slope}");
        db.finish().await;
    }

    #[tokio::test]
    async fn one_package_builds_learn_no_slowdown() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        insert_build_metrics(&conn, [("wrapper", 0, 10_000); 10]).await;
        insert_build_metrics(&conn, [("wrapper", 5, 100_000); 10]).await;

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        assert!(learned.is_empty(), "{learned:?}");
        db.finish().await;
    }

    #[tokio::test]
    async fn learned_slowdown_needs_five_packages() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (worker_id, packages) in [
            ("w1", &PACKAGE_ALONE_BUILD_MS[..4]),
            ("w2", &PACKAGE_ALONE_BUILD_MS),
        ] {
            for &(pname, alone_ms) in packages {
                let runs = [
                    runs_of(pname, 0, alone_ms),
                    runs_of(pname, 10, alone_ms * 18 / 10),
                ];
                insert_worker_build_metrics(&conn, worker_id, None, runs.concat()).await;
            }
        }

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        assert!(!learned.contains_key("w1"), "{learned:?}");
        assert!((0.075..=0.085).contains(&learned["w2"]), "{learned:?}");
        db.finish().await;
    }

    #[tokio::test]
    async fn learned_slowdown_ignores_outlier_package() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for others in 0..10 {
            let slowed_ms = 10_000 + 4_000 * i64::from(others);
            insert_build_metrics(&conn, runs_of("wrapper", others, slowed_ms)).await;
        }
        for (pname, alone_ms) in PACKAGE_ALONE_BUILD_MS {
            insert_build_metrics(&conn, runs_of(pname, 0, alone_ms)).await;
            insert_build_metrics(&conn, runs_of(pname, 10, alone_ms)).await;
        }

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        let slope = learned["w1"];
        assert!(slope < 0.01, "worker slope {slope}");
        db.finish().await;
    }

    #[tokio::test]
    async fn infinite_slowdown_caps_at_half() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (pname, alone_ms) in PACKAGE_ALONE_BUILD_MS {
            insert_build_metrics(&conn, runs_of(pname, 2, alone_ms)).await;
            insert_build_metrics(&conn, runs_of(pname, 8, alone_ms * 9 / 2)).await;
        }

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        assert_eq!(learned.get("w1"), Some(&0.5));
        db.finish().await;
    }

    #[tokio::test]
    async fn slow_long_builds_learned_despite_short_builds() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for others in [0, 2, 5, 9, 14] {
            for pname in ["unit-file", "wrapper", "man-page", "symlinks"] {
                insert_build_metrics(&conn, runs_of(pname, others, 300)).await;
            }
            for (pname, alone_ms) in PACKAGE_ALONE_BUILD_MS {
                let slowed_ms = alone_ms * (100 + 8 * i64::from(others)) / 100;
                insert_build_metrics(&conn, runs_of(pname, others, slowed_ms)).await;
            }
        }

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        let slope = learned["w1"];
        assert!((0.075..=0.085).contains(&slope), "worker slope {slope}");
        db.finish().await;
    }

    #[tokio::test]
    async fn concurrent_build_slowdown_fit_learns_the_same_slowdown_on_a_worker_twice_as_slow() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (worker_id, speed_factor) in [("w1", 1), ("w2", 2)] {
            for (pname, alone_ms) in PACKAGE_ALONE_BUILD_MS {
                let alone_ms = alone_ms * speed_factor;
                let runs = [
                    runs_of(pname, 0, alone_ms),
                    runs_of(pname, 10, alone_ms * 18 / 10),
                ];
                insert_worker_build_metrics(&conn, worker_id, None, runs.concat()).await;
            }
        }

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        for worker_id in ["w1", "w2"] {
            let slope = learned[worker_id];
            assert!(
                (0.075..=0.085).contains(&slope),
                "{worker_id} slope {slope}"
            );
        }
        db.finish().await;
    }

    #[tokio::test]
    async fn build_time_on_one_worker_does_not_change_other_slowdown() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (pname, alone_ms) in PACKAGE_ALONE_BUILD_MS {
            for others in [0, 10] {
                let slowed_ms = alone_ms * (100 + 8 * i64::from(others)) / 100;
                insert_build_metrics(&conn, runs_of(pname, others, slowed_ms)).await;
                let steady = runs_of(pname, others, alone_ms * 3);
                insert_worker_build_metrics(&conn, "w2", None, steady).await;
            }
        }

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        assert!((0.075..=0.085).contains(&learned["w1"]), "{learned:?}");
        assert!(learned["w2"].abs() < 1e-9, "{learned:?}");
        db.finish().await;
    }

    #[test]
    fn slowdown_needs_twenty_builds_and_half_limit() {
        let fit = |fit_row_count, slope| {
            trusted_slowdown_slope(&SlowdownPerBuildFitRow {
                worker_id: "w1".into(),
                package_count: 5,
                fit_row_count,
                build_count_range: 10.0,
                slope,
            })
        };

        assert_eq!(fit(19, 0.08), None);
        assert_eq!(fit(20, 0.08), Some(0.08));
        assert_eq!(fit(20, 0.9), Some(0.5));
        assert_eq!(fit(20, -0.1), Some(0.0));
        assert_eq!(fit(20, f64::INFINITY), Some(0.5));
    }

    #[test]
    fn trusted_slowdown_needs_four_build_width() {
        let fit = |build_count_range| {
            trusted_slowdown_slope(&SlowdownPerBuildFitRow {
                worker_id: "w1".into(),
                package_count: 5,
                fit_row_count: 20,
                build_count_range,
                slope: 0.08,
            })
        };

        assert_eq!(fit(3.0), None);
        assert_eq!(fit(4.0), Some(0.08));
    }

    #[tokio::test]
    async fn only_wide_parallel_build_range_gets_slowdown() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (pname, alone_ms) in PACKAGE_ALONE_BUILD_MS {
            insert_build_metrics(&conn, runs_of(pname, 0, alone_ms)).await;
            insert_build_metrics(&conn, runs_of(pname, 10, alone_ms * 18 / 10)).await;
            let close = [
                runs_of(pname, 10, alone_ms * 18 / 10),
                runs_of(pname, 12, alone_ms * 2),
            ];
            insert_worker_build_metrics(&conn, "w2", None, close.concat()).await;
        }

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        assert!(learned.contains_key("w1"));
        assert!(!learned.contains_key("w2"));
        db.finish().await;
    }

    #[tokio::test]
    async fn concurrent_build_slowdown_fit_needs_two_concurrency_levels() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (pname, ms) in PACKAGE_ALONE_BUILD_MS {
            insert_build_metrics(&conn, runs_of(pname, 5, ms)).await;
            insert_build_metrics(&conn, runs_of(pname, 5, ms * 2)).await;
        }

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        assert!(learned.is_empty());
        db.finish().await;
    }

    #[tokio::test]
    async fn concurrent_build_slowdown_fit_ignores_builds_without_cpu_metrics() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (pname, alone_ms) in PACKAGE_ALONE_BUILD_MS {
            insert_build_metrics(&conn, runs_of(pname, 0, alone_ms)).await;
            insert_build_metrics(&conn, runs_of(pname, 10, alone_ms * 18 / 10)).await;
        }
        conn.execute_unprepared("UPDATE derivation_metric SET cpu_time_ms = NULL")
            .await
            .expect("the cpu metrics are cleared");

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        assert!(learned.is_empty());
        db.finish().await;
    }

    const REUSE: std::time::Duration = std::time::Duration::from_secs(300);

    #[test]
    fn a_cached_query_keeps_its_value_on_an_error_and_is_retried_on_the_next_pass() {
        let start = gradient_types::now();
        let at = |secs| start + chrono::Duration::seconds(secs);
        let mut cached = CachedQuery::<Option<f64>>::default();
        let stale_before_first_fetch = cached.is_stale(start, REUSE);

        cached.store_or_keep(start, Ok(Some(0.5)), "upload cost fit");
        let staleness_around_reuse_period = (
            cached.is_stale(at(299), REUSE),
            cached.is_stale(at(300), REUSE),
        );
        cached.store_or_keep(
            at(300),
            Err(DbErr::Custom("connection reset".into())),
            "upload cost fit",
        );
        let after_error = (cached.value, cached.is_stale(at(330), REUSE));
        cached.store_or_keep(at(330), Ok(Some(0.7)), "upload cost fit");
        let after_retry = (cached.value, cached.is_stale(at(629), REUSE));

        assert!(stale_before_first_fetch);
        assert_eq!(staleness_around_reuse_period, (false, true));
        assert_eq!(after_error, (Some(0.5), true));
        assert_eq!(after_retry, (Some(0.7), false));
    }

    #[test]
    fn the_cached_eval_history_takes_the_fleet_core_score_of_each_pass() {
        let task = TaskId::now_v7();
        let mut fits = LongWindowFits::default();
        fits.eval_durations.store_or_keep(
            gradient_types::now(),
            Ok(vec![durations(task, Some(20_000.0), None)]),
            "eval history durations",
        );

        assert_eq!(
            expected_ms(&fits.eval_history(None), task, FETCH),
            Some(20_000)
        );
        assert_eq!(
            expected_ms(&fits.eval_history(Some(2_000.0)), task, FETCH),
            Some(10_000)
        );
    }
}
