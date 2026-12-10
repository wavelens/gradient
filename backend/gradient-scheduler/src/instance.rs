/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use gradient_pool::score::{
    BuildEstimate, BuildTimeEffect, RelativeBuildTimeCurve, StorageTransferCost, SubstituteCost,
};
use gradient_types::ids::TaskId;
use gradient_wire::types::{FlakeStep, JobPhase};
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult};
use tracing::error;

pub struct InstanceCounts {
    pub active_builds: u32,
    pub pending_builds: u32,
    pub total_workers: u32,
    pub idle_workers: u32,
    pub cpu_core_score_mean: Option<f64>,
    pub upload_speed_mean_mbps: Option<f64>,
    pub download_speed_mean_mbps: Option<f64>,
    pub download_slots: u32,
    pub upload_slots: u32,
    pub storage_backlog_limit_secs: u64,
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
          (AVG(peak_ram_mb)    FILTER (WHERE created_at >= $1))::float8 AS peak_ram_5m,
          (AVG(peak_ram_mb)    FILTER (WHERE created_at >= $2))::float8 AS peak_ram_1h,
          (AVG(peak_ram_mb)    FILTER (WHERE created_at >= $3))::float8 AS peak_ram_24h,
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
        params = [Now, Now, Now];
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
        WHERE kind = {kind} AND ready_at IS NOT NULL AND dispatched_at >= $3
    "#,
        kind = i16::from(gradient_entity::dispatched_job::DispatchedJobKind::Build)
    )
}

#[derive(Clone, Copy, Debug, Default, FromQueryResult)]
struct StorageSharingRow {
    large_transfers: i64,
    stored_bytes: Option<f64>,
    busy_secs: Option<f64>,
    busy_periods: i64,
    transfer_secs: Option<f64>,
    alone_transfers: i64,
    alone_transfer_secs: Option<f64>,
    alone_stored_bytes: Option<f64>,
    most_transfers_at_once: Option<i64>,
}

gradient_db::sql! {
    STORAGE_SHARING = r#"
        WITH span AS (
          SELECT p.dispatched_job, p.seq, p.bytes,
                 d.finished_at - make_interval(secs => (d.worker_elapsed_ms - p.start_ms) / 1000.0) AS started,
                 d.finished_at - make_interval(secs => (d.worker_elapsed_ms - p.end_ms) / 1000.0) AS ended
          FROM dispatched_job_phase p
          JOIN dispatched_job d ON d.id = p.dispatched_job
          WHERE p.phase = $2 AND p.created_at >= $1 AND p.bytes > $3 AND p.end_ms > p.start_ms
            AND d.finished_at IS NOT NULL AND d.worker_elapsed_ms IS NOT NULL
        ),
        change AS (
          SELECT dispatched_job, seq, bytes, started AS at, 1 AS delta FROM span
          UNION ALL
          SELECT dispatched_job, seq, 0, ended, -1 FROM span
        ),
        running AS (
          SELECT bytes, delta,
                 SUM(delta) OVER w AS running_transfers,
                 EXTRACT(EPOCH FROM LEAD(at) OVER w - at)::float8 AS secs,
                 delta = 1 AND SUM(delta) OVER w = 1
                   AND LEAD(dispatched_job) OVER w = dispatched_job
                   AND LEAD(seq) OVER w = seq AS alone
          FROM change
          WINDOW w AS (ORDER BY at, delta, dispatched_job, seq ROWS UNBOUNDED PRECEDING)
        )
        SELECT COUNT(*) FILTER (WHERE delta = 1)::bigint AS large_transfers,
               SUM(bytes)::float8 AS stored_bytes,
               SUM(secs) FILTER (WHERE running_transfers > 0)::float8 AS busy_secs,
               COUNT(*) FILTER (WHERE delta = 1 AND running_transfers = 1)::bigint AS busy_periods,
               SUM(running_transfers * secs)::float8 AS transfer_secs,
               COUNT(*) FILTER (WHERE alone)::bigint AS alone_transfers,
               SUM(secs) FILTER (WHERE alone)::float8 AS alone_transfer_secs,
               SUM(bytes) FILTER (WHERE alone)::float8 AS alone_stored_bytes,
               MAX(running_transfers)::bigint AS most_transfers_at_once
        FROM running
    "#,
        params = [Now, Int(12), Int(1048576)];
}

const STORAGE_SHARING_MIN_TRANSFERS: i64 = 5;
const MIN_TRANSFER_SHARE_OF_TOTAL_SECS: f64 = 0.1;

fn positive(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite() && *v > 0.0)
}

fn positive_ratio(numerator: f64, denominator: f64) -> Option<f64> {
    if numerator > 0.0 && denominator > 0.0 {
        positive(Some(numerator / denominator))
    } else {
        None
    }
}

fn transfer_secs_after_fixed(total_secs: f64, transfers: i64, fixed_secs: f64) -> Option<f64> {
    positive(Some(total_secs - transfers as f64 * fixed_secs))
        .filter(|transfer| *transfer >= total_secs * MIN_TRANSFER_SHARE_OF_TOTAL_SECS)
}

impl StorageSharingRow {
    fn busy_transfer_secs(&self, fixed_secs: f64) -> Option<f64> {
        if self.large_transfers < STORAGE_SHARING_MIN_TRANSFERS {
            return None;
        }
        transfer_secs_after_fixed(self.busy_secs?, self.busy_periods, fixed_secs)
    }

    fn transfers_sharing_storage(&self, fixed_secs: f64) -> Option<f64> {
        let transfer_secs =
            transfer_secs_after_fixed(self.transfer_secs?, self.large_transfers, fixed_secs)?;
        positive_ratio(transfer_secs, self.busy_transfer_secs(fixed_secs)?)
    }

    fn shared_storage_mbps(&self, fixed_secs: f64) -> Option<f64> {
        let bytes_per_sec =
            positive_ratio(self.stored_bytes?, self.busy_transfer_secs(fixed_secs)?)?;
        Some(bytes_per_sec * 8.0 / 1_000_000.0)
    }

    fn alone_secs_per_mb(&self, fixed_secs: f64) -> Option<f64> {
        if self.alone_transfers < STORAGE_SHARING_MIN_TRANSFERS {
            return None;
        }
        let transfer_secs =
            transfer_secs_after_fixed(self.alone_transfer_secs?, self.alone_transfers, fixed_secs)?;
        positive_ratio(transfer_secs * 1_000_000.0, self.alone_stored_bytes?)
    }

    fn learned(&self, fixed_secs: Option<f64>) -> LearnedTransfers {
        let fixed = fixed_secs.unwrap_or(0.0);
        let shared_storage_mbps = self.shared_storage_mbps(fixed);
        LearnedTransfers {
            cost: StorageTransferCost {
                fixed_secs,
                alone_secs_per_mb: self.alone_secs_per_mb(fixed),
                shared_storage_mbps,
                most_transfers_at_once: shared_storage_mbps
                    .and(self.most_transfers_at_once)
                    .filter(|most| *most > 0)
                    .map(|most| most as f64),
            },
            transfers_sharing_storage: self.transfers_sharing_storage(fixed),
        }
    }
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

#[derive(Debug, Default, FromQueryResult)]
struct PathFitRow {
    n: f64,
    sb: Option<f64>,
    sp: Option<f64>,
    sy: Option<f64>,
    sbb: Option<f64>,
    spp: Option<f64>,
    sbp: Option<f64>,
    sby: Option<f64>,
    spy: Option<f64>,
}

gradient_db::sql! {
    PREFETCH_TIME_FIT = r#"
        SELECT COUNT(*)::float8 AS n,
               SUM(b)::float8 AS sb, SUM(p)::float8 AS sp, SUM(y)::float8 AS sy,
               SUM(b * b)::float8 AS sbb, SUM(p * p)::float8 AS spp, SUM(b * p)::float8 AS sbp,
               SUM(b * y)::float8 AS sby, SUM(p * y)::float8 AS spy
        FROM (
          SELECT (end_ms - start_ms)::float8 / 1000.0 AS y, bytes::float8 / 1000000.0 AS b,
                 paths::float8 AS p
          FROM dispatched_job_phase
          WHERE phase = $2 AND created_at >= $1
        ) span
    "#,
        params = [Now, Int(8)];
}

const PER_PATH_WINDOW_HOURS: i64 = 24;
const PER_PATH_MIN_SPANS: f64 = 100.0;

#[derive(Debug, Default, FromQueryResult)]
struct SubstituteCostFitRow {
    small_spans: i64,
    large_spans: i64,
    fixed_secs: Option<f64>,
    secs_per_mb: Option<f64>,
}

gradient_db::sql! {
    SUBSTITUTE_COST_FIT = r#"
        WITH span AS (
          SELECT (end_ms - start_ms)::float8 / 1000.0 AS secs,
                 bytes,
                 bytes::float8 / 1000000.0 AS mb,
                 greatest(paths, 1)::float8 AS paths
          FROM dispatched_job_phase
          WHERE phase = $2 AND created_at >= $1 AND parent_seq IS NULL AND end_ms > start_ms
        ),
        fixed AS (
          SELECT COUNT(*) AS spans,
                 percentile_cont(0.5) WITHIN GROUP (ORDER BY secs / paths) AS secs
          FROM span WHERE bytes < $3
        )
        SELECT fixed.spans::bigint AS small_spans,
               fixed.secs::float8 AS fixed_secs,
               large.spans::bigint AS large_spans,
               large.secs_per_mb::float8 AS secs_per_mb
        FROM fixed
        CROSS JOIN LATERAL (
          SELECT COUNT(*) AS spans,
                 percentile_cont(0.5) WITHIN GROUP (
                   ORDER BY (span.secs - fixed.secs * span.paths) / span.mb
                 ) AS secs_per_mb
          FROM span WHERE span.bytes >= $4
        ) large
    "#,
        params = [Now, Int(14), Int(1_000_000), Int(10_000_000)];
}

#[derive(Debug, Default, FromQueryResult)]
struct SmallTransferRow {
    small_spans: i64,
    fixed_secs: Option<f64>,
}

gradient_db::sql! {
    SMALL_TRANSFER_MEDIAN_SECS = r#"
        SELECT COUNT(*)::bigint AS small_spans,
               (percentile_cont(0.5) WITHIN GROUP (ORDER BY end_ms - start_ms) / 1000.0)::float8
                 AS fixed_secs
        FROM dispatched_job_phase
        WHERE phase = $2 AND created_at >= $1 AND end_ms > start_ms AND bytes < $3
    "#,
        params = [Now, Int(12), Int(1_000_000)];
}

const TRANSFER_COST_WINDOW_DAYS: i64 = 7;
const TRANSFER_COST_MIN_SPANS: i64 = 20;
const FIXED_COST_MAX_BYTES: i64 = 1_000_000;
const SUBSTITUTE_SLOPE_MIN_BYTES: i64 = 10_000_000;

fn fixed_transfer_secs(small_spans: i64, fixed_secs: Option<f64>) -> Option<f64> {
    if small_spans < TRANSFER_COST_MIN_SPANS {
        return None;
    }
    Some(fixed_secs.filter(|s| s.is_finite())?.max(0.0))
}

fn learned_substitute_cost(row: &SubstituteCostFitRow) -> Option<SubstituteCost> {
    if row.large_spans < TRANSFER_COST_MIN_SPANS {
        return None;
    }
    Some(SubstituteCost {
        per_path_secs: fixed_transfer_secs(row.small_spans, row.fixed_secs)?,
        secs_per_mb: positive(row.secs_per_mb)?,
    })
}

async fn substitute_cost_fit(
    db: &impl ConnectionTrait,
    now: chrono::NaiveDateTime,
) -> Result<SubstituteCostFitRow, DbErr> {
    let since = now - chrono::Duration::days(TRANSFER_COST_WINDOW_DAYS);
    Ok(
        SubstituteCostFitRow::find_by_statement(SUBSTITUTE_COST_FIT.bind([
            since.into(),
            JobPhase::SubstituteFetch.as_i16().into(),
            FIXED_COST_MAX_BYTES.into(),
            SUBSTITUTE_SLOPE_MIN_BYTES.into(),
        ]))
        .one(db)
        .await?
        .unwrap_or_default(),
    )
}

async fn fixed_secs_per_transfer(
    db: &impl ConnectionTrait,
    now: chrono::NaiveDateTime,
    phase: JobPhase,
) -> Result<Option<f64>, DbErr> {
    let since = now - chrono::Duration::days(TRANSFER_COST_WINDOW_DAYS);
    let row = SmallTransferRow::find_by_statement(SMALL_TRANSFER_MEDIAN_SECS.bind([
        since.into(),
        phase.as_i16().into(),
        FIXED_COST_MAX_BYTES.into(),
    ]))
    .one(db)
    .await?
    .unwrap_or_default();
    Ok(fixed_transfer_secs(row.small_spans, row.fixed_secs))
}

#[derive(Debug, FromQueryResult)]
struct SlowdownPerBuildFitRow {
    worker_id: Option<String>,
    fit_row_count: i64,
    build_count_range: Option<f64>,
    intercept: Option<f64>,
    slope: Option<f64>,
}

gradient_db::sql! {
    CONCURRENT_BUILD_SLOWDOWN_FIT = r#"
        WITH measured AS (
          SELECT worker_id, architecture, pname, concurrent_builds,
                 build_time_ms::float8
                   * CASE WHEN cpu_core_score > 0 THEN cpu_core_score::float8 ELSE $2::float8 END
                   AS build_ms,
                 MIN(concurrent_builds) OVER same_pname AS lowest_concurrency,
                 MAX(concurrent_builds) OVER same_pname AS highest_concurrency
          FROM derivation_metric
          WHERE created_at >= $1 AND pname IS NOT NULL AND NOT oom_killed
            AND build_time_ms > 0 AND concurrent_builds >= 0 AND cpu_time_ms IS NOT NULL
          WINDOW same_pname AS (PARTITION BY architecture, pname)
        ),
        relative AS (
          SELECT worker_id, concurrent_builds::float8 AS concurrency,
                 build_ms / AVG(build_ms) FILTER (WHERE concurrent_builds = lowest_concurrency)
                   OVER (PARTITION BY architecture, pname) AS relative_build_time
          FROM measured
          WHERE lowest_concurrency < highest_concurrency
        )
        SELECT worker_id,
               COUNT(*)::bigint AS fit_row_count,
               (MAX(concurrency) - MIN(concurrency))::float8 AS build_count_range,
               regr_intercept(relative_build_time, concurrency)::float8 AS intercept,
               (regr_slope(relative_build_time, concurrency)
                 / NULLIF(regr_intercept(relative_build_time, concurrency), 0))::float8 AS slope
        FROM relative
        GROUP BY GROUPING SETS ((worker_id), ())
    "#,
        params = [Now, Int(4000)];
}

const SLOWDOWN_HISTORY_WINDOW_HOURS: i64 = 24;
const MIN_ROWS_FOR_SLOWDOWN_SLOPE: i64 = 20;
const MIN_CONCURRENT_BUILD_RANGE_FOR_SLOWDOWN_SLOPE: f64 = 4.0;
const MAX_BUILD_CONTENTION_PER_BUILD: f64 = 0.5;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LearnedBuildSlopes {
    pub contention_per_worker: HashMap<String, f64>,
    pub fallback_slowdown_per_extra_build: Option<f64>,
    pub measured_relative_build_time_per_worker: HashMap<String, RelativeBuildTimeCurve>,
    pub fallback_measured_relative_build_time: Option<RelativeBuildTimeCurve>,
}

fn trusted_slowdown_slope(row: &SlowdownPerBuildFitRow) -> Option<f64> {
    if row.fit_row_count < MIN_ROWS_FOR_SLOWDOWN_SLOPE
        || row
            .build_count_range
            .is_none_or(|range| range < MIN_CONCURRENT_BUILD_RANGE_FOR_SLOWDOWN_SLOPE)
        || row.intercept.is_none_or(|intercept| intercept <= 0.0)
    {
        return None;
    }
    let slope = row.slope.filter(|s| s.is_finite())?;
    Some(slope.clamp(0.0, MAX_BUILD_CONTENTION_PER_BUILD))
}

fn learned_build_slopes(rows: Vec<SlowdownPerBuildFitRow>) -> LearnedBuildSlopes {
    let mut learned = LearnedBuildSlopes::default();
    for row in rows {
        let Some(slope) = trusted_slowdown_slope(&row) else {
            continue;
        };
        match row.worker_id {
            Some(worker_id) => {
                learned.contention_per_worker.insert(worker_id, slope);
            }
            None => learned.fallback_slowdown_per_extra_build = Some(slope),
        }
    }
    learned
}

#[derive(Debug, FromQueryResult)]
struct BuildTimeByRunningBuildsRow {
    worker_id: Option<String>,
    architecture: String,
    pname: String,
    concurrent_builds: i32,
    row_count: i64,
    mean_log_build_ms: f64,
}

impl BuildTimeByRunningBuildsRow {
    fn package(&self) -> (&str, &str) {
        (&self.architecture, &self.pname)
    }

    fn concurrent_build_count(&self) -> u32 {
        u32::try_from(self.concurrent_builds).unwrap_or_default()
    }
}

gradient_db::sql! {
    CONCURRENT_BUILD_MEAN_LOG_TIME = r#"
        WITH measured AS (
          SELECT worker_id, architecture, pname, concurrent_builds,
                 build_time_ms::float8
                   * CASE WHEN cpu_core_score > 0 THEN cpu_core_score::float8 ELSE $2::float8 END
                   AS build_ms
          FROM derivation_metric
          WHERE created_at >= $1 AND pname IS NOT NULL AND NOT oom_killed
            AND build_time_ms > 0 AND concurrent_builds >= 0 AND cpu_time_ms IS NOT NULL
        )
        SELECT worker_id, architecture, pname, concurrent_builds,
               COUNT(*)::bigint AS row_count,
               AVG(LN(build_ms))::float8 AS mean_log_build_ms
        FROM measured
        GROUP BY GROUPING SETS ((worker_id, architecture, pname, concurrent_builds),
                                (architecture, pname, concurrent_builds))
    "#,
        params = [Now, Int(4000)];
}

const MIN_ROWS_PER_PARALLEL_BUILD_COUNT: i64 = 10;
fn fit_build_time_by_running_builds(
    cells: &[BuildTimeByRunningBuildsRow],
) -> BTreeMap<u32, BuildTimeEffect> {
    let cells = keep_lowest_count_component(drop_sparse_cells(cells));
    estimate_count_effects(&cells)
}

fn drop_sparse_cells(cells: &[BuildTimeByRunningBuildsRow]) -> Vec<&BuildTimeByRunningBuildsRow> {
    let mut remaining_cells: Vec<&BuildTimeByRunningBuildsRow> = cells.iter().collect();
    loop {
        let before = remaining_cells.len();
        let mut distinct_parallel_counts_by_package: HashMap<(&str, &str), usize> = HashMap::new();
        for &cell in &remaining_cells {
            *distinct_parallel_counts_by_package
                .entry(cell.package())
                .or_default() += 1;
        }
        remaining_cells.retain(|c| distinct_parallel_counts_by_package[&c.package()] >= 2);

        let mut rows_by_other_build_count: HashMap<u32, i64> = HashMap::new();
        for &cell in &remaining_cells {
            *rows_by_other_build_count
                .entry(cell.concurrent_build_count())
                .or_default() += cell.row_count;
        }
        remaining_cells.retain(|c| {
            rows_by_other_build_count[&c.concurrent_build_count()]
                >= MIN_ROWS_PER_PARALLEL_BUILD_COUNT
        });

        if remaining_cells.len() == before {
            return remaining_cells;
        }
    }
}

fn keep_lowest_count_component(
    cells: Vec<&BuildTimeByRunningBuildsRow>,
) -> Vec<&BuildTimeByRunningBuildsRow> {
    let Some(lowest) = cells.iter().map(|c| c.concurrent_build_count()).min() else {
        return cells;
    };
    let mut reached_build_counts = HashSet::from([lowest]);
    let mut reached_packages = HashSet::new();
    loop {
        let before = reached_build_counts.len() + reached_packages.len();
        for &cell in &cells {
            let count = cell.concurrent_build_count();
            if reached_build_counts.contains(&count) || reached_packages.contains(&cell.package()) {
                reached_build_counts.insert(count);
                reached_packages.insert(cell.package());
            }
        }
        if reached_build_counts.len() + reached_packages.len() == before {
            break;
        }
    }
    cells
        .into_iter()
        .filter(|c| reached_build_counts.contains(&c.concurrent_build_count()))
        .collect()
}

fn estimate_count_effects(
    cells: &[&BuildTimeByRunningBuildsRow],
) -> BTreeMap<u32, BuildTimeEffect> {
    let counts: BTreeSet<u32> = cells.iter().map(|c| c.concurrent_build_count()).collect();
    let counts: Vec<u32> = counts.into_iter().collect();
    let Some((&lowest, unknown_other_counts)) = counts.split_first() else {
        return BTreeMap::new();
    };
    let other_build_count_to_index: HashMap<u32, usize> = unknown_other_counts
        .iter()
        .enumerate()
        .map(|(index, &count)| (count, index))
        .collect();
    let mut cells_by_package: HashMap<(&str, &str), Vec<&BuildTimeByRunningBuildsRow>> =
        HashMap::new();
    for &cell in cells {
        cells_by_package
            .entry(cell.package())
            .or_default()
            .push(cell);
    }

    let unknowns = unknown_other_counts.len();
    let mut weighted_count_laplacian = vec![vec![0.0; unknowns]; unknowns];
    let mut right_hand_side = vec![0.0; unknowns];
    for package_cells in cells_by_package.values() {
        let package_row_count: f64 = package_cells.iter().map(|c| c.row_count as f64).sum();
        let weighted_mean_log_build_time = package_cells
            .iter()
            .map(|c| c.row_count as f64 * c.mean_log_build_ms)
            .sum::<f64>()
            / package_row_count;
        for &cell in package_cells {
            let Some(&row) = other_build_count_to_index.get(&cell.concurrent_build_count()) else {
                continue;
            };
            let weight = cell.row_count as f64;
            right_hand_side[row] +=
                weight * (cell.mean_log_build_ms - weighted_mean_log_build_time);
            weighted_count_laplacian[row][row] += weight;
            for &other in package_cells {
                if let Some(&column) =
                    other_build_count_to_index.get(&other.concurrent_build_count())
                {
                    weighted_count_laplacian[row][column] -=
                        weight * other.row_count as f64 / package_row_count;
                }
            }
        }
    }

    let Some(effects) = solve_linear_system(weighted_count_laplacian, right_hand_side) else {
        return BTreeMap::new();
    };
    let mut rows_by_count: HashMap<u32, u64> = HashMap::new();
    for cell in cells {
        *rows_by_count
            .entry(cell.concurrent_build_count())
            .or_default() += u64::try_from(cell.row_count).unwrap_or_default();
    }
    std::iter::once((lowest, 0.0))
        .chain(unknown_other_counts.iter().copied().zip(effects))
        .map(|(count, parallel_count_log_effect)| {
            let effect = BuildTimeEffect {
                parallel_count_log_effect,
                metric_row_count: rows_by_count[&count],
            };
            (count, effect)
        })
        .collect()
}

fn solve_linear_system(mut matrix: Vec<Vec<f64>>, mut rhs: Vec<f64>) -> Option<Vec<f64>> {
    let size = rhs.len();
    for column in 0..size {
        let largest_abs_row_index = (column..size)
            .max_by(|&a, &b| matrix[a][column].abs().total_cmp(&matrix[b][column].abs()))?;
        if matrix[largest_abs_row_index][column].abs() < 1e-12 {
            return None;
        }
        matrix.swap(column, largest_abs_row_index);
        rhs.swap(column, largest_abs_row_index);
        let pivot_row = matrix[column].clone();
        for row in column + 1..size {
            let factor = matrix[row][column] / pivot_row[column];
            for (target, source) in matrix[row][column..].iter_mut().zip(&pivot_row[column..]) {
                *target -= factor * source;
            }
            rhs[row] -= factor * rhs[column];
        }
    }
    let mut solution = vec![0.0; size];
    for row in (0..size).rev() {
        let known: f64 = (row + 1..size).map(|k| matrix[row][k] * solution[k]).sum();
        solution[row] = (rhs[row] - known) / matrix[row][row];
    }
    Some(solution)
}

fn build_relative_build_time_curves(
    mut learned: LearnedBuildSlopes,
    rows: Vec<BuildTimeByRunningBuildsRow>,
) -> LearnedBuildSlopes {
    let mut rows_by_worker: HashMap<Option<String>, Vec<BuildTimeByRunningBuildsRow>> =
        HashMap::new();
    for row in rows {
        rows_by_worker
            .entry(row.worker_id.clone())
            .or_default()
            .push(row);
    }
    let fleet_parallel_slowdown = learned.fallback_slowdown_per_extra_build;
    let fleet_curve = rows_by_worker.remove(&None).and_then(|cells| {
        RelativeBuildTimeCurve::new(
            &fit_build_time_by_running_builds(&cells),
            fleet_parallel_slowdown.unwrap_or(0.0),
            None,
        )
    });
    for (worker_id, cells) in rows_by_worker {
        let Some(worker_id) = worker_id else {
            continue;
        };
        let slope = learned
            .contention_per_worker
            .get(&worker_id)
            .copied()
            .or(fleet_parallel_slowdown)
            .unwrap_or(0.0);
        if let Some(curve) = RelativeBuildTimeCurve::new(
            &fit_build_time_by_running_builds(&cells),
            slope,
            fleet_curve.as_ref(),
        ) {
            learned
                .measured_relative_build_time_per_worker
                .insert(worker_id, curve);
        }
    }
    learned.fallback_measured_relative_build_time = fleet_curve;
    learned
}

async fn concurrent_build_slowdown_fit(
    db: &impl ConnectionTrait,
    now: chrono::NaiveDateTime,
) -> Result<LearnedBuildSlopes, DbErr> {
    let since = now - chrono::Duration::hours(SLOWDOWN_HISTORY_WINDOW_HOURS);
    let reference_core_score = gradient_pool::score::weights::REFERENCE_CORE_SCORE;
    let rows = SlowdownPerBuildFitRow::find_by_statement(
        CONCURRENT_BUILD_SLOWDOWN_FIT.bind([since.into(), reference_core_score.into()]),
    )
    .all(db)
    .await?;
    let cells = BuildTimeByRunningBuildsRow::find_by_statement(
        CONCURRENT_BUILD_MEAN_LOG_TIME.bind([since.into(), reference_core_score.into()]),
    )
    .all(db)
    .await?;
    Ok(build_relative_build_time_curves(
        learned_build_slopes(rows),
        cells,
    ))
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LearnedTransfers {
    pub cost: StorageTransferCost,
    pub transfers_sharing_storage: Option<f64>,
}

async fn storage_sharing(
    db: &impl ConnectionTrait,
    since: chrono::NaiveDateTime,
    phase: JobPhase,
) -> Result<StorageSharingRow, DbErr> {
    Ok(StorageSharingRow::find_by_statement(STORAGE_SHARING.bind([
        since.into(),
        phase.as_i16().into(),
        (gradient_pool::score::weights::SMALL_TRANSFER_BYTES as i64).into(),
    ]))
    .one(db)
    .await?
    .unwrap_or_default())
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

async fn learned_transfers(
    db: &impl ConnectionTrait,
    now: chrono::NaiveDateTime,
    phase: JobPhase,
) -> Result<LearnedTransfers, DbErr> {
    let day = now - chrono::Duration::hours(RECENT_TRANSFER_WINDOW_HOURS);
    let week = now - chrono::Duration::days(TRANSFER_COST_WINDOW_DAYS);
    let fixed_secs = fixed_secs_per_transfer(db, now, phase).await?;
    let recent = storage_sharing(db, day, phase).await?.learned(fixed_secs);
    if recent.learned_storage_values() == 3 {
        return Ok(recent);
    }
    let week = storage_sharing(db, week, phase).await?.learned(fixed_secs);
    Ok(recent_unless_week_learns_more(recent, week))
}

impl LearnedTransfers {
    fn learned_storage_values(&self) -> usize {
        [
            self.cost.alone_secs_per_mb,
            self.cost.shared_storage_mbps,
            self.transfers_sharing_storage,
        ]
        .iter()
        .filter(|value| value.is_some())
        .count()
    }
}

fn recent_unless_week_learns_more(
    recent: LearnedTransfers,
    week: LearnedTransfers,
) -> LearnedTransfers {
    if week.learned_storage_values() > recent.learned_storage_values() {
        week
    } else {
        recent
    }
}

fn det3(m: [[f64; 3]; 3]) -> f64 {
    m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
}

fn per_path_secs(row: &PathFitRow) -> Option<f64> {
    if row.n < PER_PATH_MIN_SPANS {
        return None;
    }

    let normal = [
        [row.n, row.sb?, row.sp?],
        [row.sb?, row.sbb?, row.sbp?],
        [row.sp?, row.sbp?, row.spp?],
    ];
    let det = det3(normal);
    if det.abs() < f64::EPSILON {
        return None;
    }

    let mut paths_column = normal;
    for (row_index, value) in [row.sy?, row.sby?, row.spy?].into_iter().enumerate() {
        paths_column[row_index][2] = value;
    }

    Some(det3(paths_column) / det).filter(|secs| secs.is_finite() && *secs > 0.0)
}

async fn learned_per_path_secs(
    db: &impl ConnectionTrait,
    now: chrono::NaiveDateTime,
) -> Result<Option<f64>, DbErr> {
    let since = now - chrono::Duration::hours(PER_PATH_WINDOW_HOURS);
    let row = PathFitRow::find_by_statement(
        PREFETCH_TIME_FIT.bind([since.into(), JobPhase::Prefetch.as_i16().into()]),
    )
    .one(db)
    .await?;

    Ok(row.as_ref().and_then(per_path_secs))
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
    pub per_path_secs: CachedQuery<Option<f64>>,
    pub substitute_cost: CachedQuery<Option<gradient_pool::score::SubstituteCost>>,
    pub uploads: CachedQuery<LearnedTransfers>,
    pub downloads: CachedQuery<LearnedTransfers>,
    pub compression_ratio: CachedQuery<Option<f64>>,
    pub parallel_slowdown: CachedQuery<LearnedBuildSlopes>,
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

    pub async fn refresh_stale_transfer_costs(
        &mut self,
        db: &impl ConnectionTrait,
        now: chrono::NaiveDateTime,
        reuse_period: std::time::Duration,
    ) {
        if self.substitute_cost.is_stale(now, reuse_period) {
            let fit = substitute_cost_fit(db, now)
                .await
                .map(|row| learned_substitute_cost(&row));
            self.substitute_cost
                .store_or_keep(now, fit, "substitute cost fit");
        }
        if self.uploads.is_stale(now, reuse_period) {
            let learned = learned_transfers(db, now, JobPhase::NarPush).await;
            self.uploads.store_or_keep(now, learned, "upload history");
        }
        if self.downloads.is_stale(now, reuse_period) {
            let learned = learned_transfers(db, now, JobPhase::NarFetch).await;
            self.downloads
                .store_or_keep(now, learned, "download history");
        }
        if self.compression_ratio.is_stale(now, reuse_period) {
            let ratio = learned_compression_ratio(db, now).await;
            self.compression_ratio
                .store_or_keep(now, ratio, "compression ratio");
        }
        if self.per_path_secs.is_stale(now, reuse_period) {
            let fit = learned_per_path_secs(db, now).await;
            self.per_path_secs.store_or_keep(now, fit, "per-path fit");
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
        upload_speed_mean_mbps: counts.upload_speed_mean_mbps,
        download_speed_mean_mbps: counts.download_speed_mean_mbps,
        uploads_sharing_storage: fits.uploads.value.transfers_sharing_storage,
        compression_ratio: fits.compression_ratio.value,
        per_path_secs: fits.per_path_secs.value,
        substitute_cost: fits.substitute_cost.value,
        upload_cost: fits.uploads.value.cost,
        download_cost: fits.downloads.value.cost,
        download_slots: counts.download_slots,
        upload_slots: counts.upload_slots,
        storage_backlog_limit_secs: counts.storage_backlog_limit_secs,
        contention_per_worker: fits.parallel_slowdown.value.contention_per_worker.clone(),
        fallback_slowdown_per_extra_build: fits
            .parallel_slowdown
            .value
            .fallback_slowdown_per_extra_build,
        measured_relative_build_time_per_worker: fits
            .parallel_slowdown
            .value
            .measured_relative_build_time_per_worker
            .clone(),
        fallback_measured_relative_build_time: fits
            .parallel_slowdown
            .value
            .fallback_measured_relative_build_time
            .clone(),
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
    EVAL_HISTORY_P95_RAM = r#"
        SELECT e.task AS task,
               COALESCE(percentile_cont(0.95) WITHIN GROUP (ORDER BY m.peak_rss_mb), 0)::float8 AS p95_ram,
               COUNT(*)::bigint AS samples
        FROM evaluation_metric m
        JOIN evaluation e ON e.id = m.evaluation
        WHERE m.created_at >= $1 AND e.task IS NOT NULL
        GROUP BY e.task
    "#,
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
    EVAL_HISTORY_DURATION = r#"
        WITH job AS (
          SELECT d.task, d.worker_elapsed_ms AS elapsed,
                 SUM(p.end_ms - p.start_ms) FILTER (WHERE p.phase = $4 AND p.parent_seq IS NULL) AS fetch_ms,
                 BOOL_OR(p.phase IN ($5, $6)) AS evaluated
          FROM dispatched_job d
          JOIN dispatched_job_phase p
            ON p.dispatched_job = d.id AND p.phase IN ($4, $5, $6)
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
    "#,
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

    #[test]
    fn the_path_coefficient_is_the_time_beyond_the_bytes() {
        let spans: Vec<(f64, f64)> = (0..200)
            .map(|i| (f64::from(i % 7) * 30.0, f64::from(i % 11)))
            .collect();
        let mut row = PathFitRow {
            n: spans.len() as f64,
            ..Default::default()
        };
        let add = |sum: &mut Option<f64>, value: f64| *sum = Some(sum.unwrap_or(0.0) + value);
        for (b, p) in spans {
            let y = 2.0 + 0.04 * b + 0.25 * p;
            add(&mut row.sb, b);
            add(&mut row.sp, p);
            add(&mut row.sy, y);
            add(&mut row.sbb, b * b);
            add(&mut row.spp, p * p);
            add(&mut row.sbp, b * p);
            add(&mut row.sby, b * y);
            add(&mut row.spy, p * y);
        }

        assert!((per_path_secs(&row).unwrap() - 0.25).abs() < 1e-9);
        assert_eq!(
            per_path_secs(&PathFitRow { n: 10.0, ..row }),
            None,
            "too few spans"
        );
    }

    #[test]
    fn a_substitute_cost_needs_enough_small_and_large_spans_and_a_rising_slope() {
        let row = SubstituteCostFitRow {
            small_spans: 50,
            large_spans: 50,
            fixed_secs: Some(0.18),
            secs_per_mb: Some(0.01),
        };

        assert_eq!(
            learned_substitute_cost(&row),
            Some(SubstituteCost {
                per_path_secs: 0.18,
                secs_per_mb: 0.01
            })
        );
        assert_eq!(
            learned_substitute_cost(&SubstituteCostFitRow {
                fixed_secs: Some(-1.0),
                ..row
            }),
            Some(SubstituteCost {
                per_path_secs: 0.0,
                secs_per_mb: 0.01
            }),
            "a negative fixed part is clamped"
        );
        for broken in [
            SubstituteCostFitRow {
                small_spans: 5,
                ..row
            },
            SubstituteCostFitRow {
                large_spans: 5,
                ..row
            },
            SubstituteCostFitRow {
                secs_per_mb: Some(-0.01),
                ..row
            },
            SubstituteCostFitRow {
                secs_per_mb: None,
                ..row
            },
        ] {
            assert_eq!(learned_substitute_cost(&broken), None, "{broken:?}");
        }
    }

    #[test]
    fn transfer_sums_invert_fixed_plus_size_times_sharing_over_shared_rate() {
        let hundred_alone_and_nine_together = StorageSharingRow {
            large_transfers: 109,
            stored_bytes: Some(200e6),
            busy_secs: Some(100.0 * 7.0 + 106.0),
            busy_periods: 101,
            transfer_secs: Some(100.0 * 7.0 + 9.0 * 106.0),
            alone_transfers: 100,
            alone_transfer_secs: Some(100.0 * 7.0),
            alone_stored_bytes: Some(100e6),
            most_transfers_at_once: Some(9),
        };
        let fixed_secs = 6.0;

        let mixed = &hundred_alone_and_nine_together;
        assert_eq!(
            mixed.learned(Some(fixed_secs)).cost.most_transfers_at_once,
            Some(9.0)
        );
        assert_eq!(mixed.shared_storage_mbps(fixed_secs), Some(8.0));
        assert_eq!(mixed.transfers_sharing_storage(fixed_secs), Some(5.0));
        assert_eq!(mixed.alone_secs_per_mb(fixed_secs), Some(1.0));
        for gated in [
            StorageSharingRow {
                large_transfers: 4,
                ..*mixed
            },
            StorageSharingRow {
                busy_secs: Some(0.0),
                ..*mixed
            },
            StorageSharingRow::default(),
        ] {
            assert_eq!(gated.shared_storage_mbps(0.0), None, "{gated:?}");
            assert_eq!(gated.transfers_sharing_storage(0.0), None, "{gated:?}");
            assert_eq!(
                gated.learned(Some(0.0)).cost.most_transfers_at_once,
                None,
                "{gated:?}"
            );
        }
        let few_alone = StorageSharingRow {
            alone_transfers: 4,
            ..*mixed
        };
        assert_eq!(few_alone.alone_secs_per_mb(0.0), None);

        let quick_alone_transfers = StorageSharingRow {
            large_transfers: 100,
            stored_bytes: Some(110e6),
            busy_secs: Some(42.0),
            busy_periods: 100,
            transfer_secs: Some(42.0),
            alone_transfers: 100,
            alone_transfer_secs: Some(42.0),
            alone_stored_bytes: Some(110e6),
            most_transfers_at_once: Some(1),
        };
        assert!(quick_alone_transfers.shared_storage_mbps(0.0).is_some());
        for fixed_secs in [0.40, 0.418, 0.42, 1.0] {
            let row = &quick_alone_transfers;
            assert_eq!(row.shared_storage_mbps(fixed_secs), None, "{fixed_secs}");
            assert_eq!(
                row.transfers_sharing_storage(fixed_secs),
                None,
                "{fixed_secs}"
            );
            assert_eq!(row.alone_secs_per_mb(fixed_secs), None, "{fixed_secs}");
        }
    }

    #[test]
    fn the_week_replaces_the_day_only_when_it_learns_more_storage_values() {
        let learned = |row: StorageSharingRow| row.learned(Some(0.4));
        let five_pairs_at_eight_mb_per_sec = StorageSharingRow {
            large_transfers: 10,
            stored_bytes: Some(1e9),
            busy_secs: Some(127.0),
            busy_periods: 5,
            transfer_secs: Some(254.0),
            ..StorageSharingRow::default()
        };
        let plus_ten_thousand_quick_alone_transfers = StorageSharingRow {
            large_transfers: 10_010,
            stored_bytes: Some(1e9 + 1.1e10),
            busy_secs: Some(127.0 + 4_200.0),
            busy_periods: 10_005,
            transfer_secs: Some(254.0 + 4_200.0),
            alone_transfers: 10_000,
            alone_transfer_secs: Some(4_200.0),
            alone_stored_bytes: Some(1.1e10),
            most_transfers_at_once: Some(2),
        };
        let day = learned(five_pairs_at_eight_mb_per_sec);
        let week = learned(plus_ten_thousand_quick_alone_transfers);
        assert_eq!(
            (day.learned_storage_values(), week.learned_storage_values()),
            (2, 0)
        );

        let chosen = recent_unless_week_learns_more(day, week);

        assert_eq!(chosen.cost.shared_storage_mbps, Some(64.0));
        assert_eq!(chosen.transfers_sharing_storage, Some(2.0));
        assert_eq!(
            recent_unless_week_learns_more(week, day)
                .cost
                .shared_storage_mbps,
            Some(64.0)
        );
        assert_eq!(
            recent_unless_week_learns_more(day, day).learned_storage_values(),
            2
        );
    }

    const FETCH: &[FlakeStep] = &[FlakeStep::FetchFlake];
    const EVALUATE: &[FlakeStep] = &[FlakeStep::EvaluateFlake, FlakeStep::EvaluateDerivations];
    const BOTH: &[FlakeStep] = &[
        FlakeStep::FetchFlake,
        FlakeStep::EvaluateFlake,
        FlakeStep::EvaluateDerivations,
    ];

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

    fn runs_of(
        pname: &'static str,
        concurrent_builds: i32,
        build_time_ms: i64,
    ) -> [(&'static str, i32, i64); 4] {
        [(pname, concurrent_builds, build_time_ms); 4]
    }

    #[tokio::test]
    async fn concurrent_build_slowdown_fit_learns_eight_percent_per_build() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (pname, alone_ms) in [("hello", 10_000), ("curl", 60_000), ("openssl", 300_000)] {
            insert_build_metrics(&conn, runs_of(pname, 0, alone_ms)).await;
            insert_build_metrics(&conn, runs_of(pname, 10, alone_ms * 18 / 10)).await;
        }

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        let fleet = learned
            .fallback_slowdown_per_extra_build
            .expect("a fleet slope");
        assert!((0.075..=0.085).contains(&fleet), "fleet slope {fleet}");
        let worker = learned.contention_per_worker["w1"];
        assert!((0.075..=0.085).contains(&worker), "worker slope {worker}");
        db.finish().await;
    }

    #[tokio::test]
    async fn concurrent_build_slowdown_fit_learns_the_same_slowdown_on_a_worker_twice_as_slow() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (worker_id, speed_factor) in [("w1", 1), ("w2", 2)] {
            for (pname, alone_ms) in [("hello", 10_000), ("curl", 60_000), ("openssl", 300_000)] {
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

        let fleet = learned
            .fallback_slowdown_per_extra_build
            .expect("a fleet slope");
        assert!((0.075..=0.085).contains(&fleet), "fleet slope {fleet}");
        for worker_id in ["w1", "w2"] {
            let slope = learned.contention_per_worker[worker_id];
            assert!(
                (0.075..=0.085).contains(&slope),
                "{worker_id} slope {slope}"
            );
        }
        db.finish().await;
    }

    #[tokio::test]
    async fn concurrent_build_slowdown_fit_moves_build_times_to_the_reference_core_score() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (pname, alone_ms) in [("hello", 10_000), ("curl", 60_000), ("openssl", 300_000)] {
            insert_worker_build_metrics(&conn, "fast", Some(4_000), runs_of(pname, 0, alone_ms))
                .await;
            let slow_beside_ten = alone_ms * 2 * 18 / 10;
            insert_worker_build_metrics(
                &conn,
                "slow",
                Some(2_000),
                runs_of(pname, 10, slow_beside_ten),
            )
            .await;
        }

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        let fleet = learned
            .fallback_slowdown_per_extra_build
            .expect("a fleet slope");
        assert!((0.075..=0.085).contains(&fleet), "fleet slope {fleet}");
        db.finish().await;
    }

    #[test]
    fn a_trusted_slowdown_slope_needs_twenty_rows_and_stays_between_zero_and_a_half() {
        let fit = |fit_row_count, slope| {
            trusted_slowdown_slope(&SlowdownPerBuildFitRow {
                worker_id: None,
                fit_row_count,
                build_count_range: Some(10.0),
                intercept: Some(1.0),
                slope: Some(slope),
            })
        };

        assert_eq!(fit(19, 0.08), None);
        assert_eq!(fit(20, 0.08), Some(0.08));
        assert_eq!(fit(20, 0.9), Some(0.5));
        assert_eq!(fit(20, -0.1), Some(0.0));
        assert_eq!(fit(20, f64::NAN), None);
    }

    #[test]
    fn a_trusted_slowdown_slope_needs_a_concurrency_range_of_four_and_a_positive_intercept() {
        let fit = |build_count_range, intercept| {
            trusted_slowdown_slope(&SlowdownPerBuildFitRow {
                worker_id: Some("w1".into()),
                fit_row_count: 20,
                build_count_range: Some(build_count_range),
                intercept: Some(intercept),
                slope: Some(0.08),
            })
        };

        assert_eq!(fit(3.0, 1.0), None);
        assert_eq!(fit(4.0, 1.0), Some(0.08));
        assert_eq!(fit(4.0, 0.0), None);
        assert_eq!(fit(4.0, -0.2), None);
    }

    #[tokio::test]
    async fn concurrent_build_slowdown_fit_leaves_a_worker_with_close_concurrencies_to_the_fleet() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (pname, alone_ms) in [("hello", 10_000), ("curl", 60_000), ("openssl", 300_000)] {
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

        assert!(learned.fallback_slowdown_per_extra_build.is_some());
        assert!(learned.contention_per_worker.contains_key("w1"));
        assert!(!learned.contention_per_worker.contains_key("w2"));
        db.finish().await;
    }

    #[tokio::test]
    async fn concurrent_build_slowdown_fit_needs_two_concurrency_levels() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (pname, ms) in [("hello", 10_000), ("curl", 60_000), ("openssl", 300_000)] {
            insert_build_metrics(&conn, runs_of(pname, 5, ms)).await;
            insert_build_metrics(&conn, runs_of(pname, 5, ms * 2)).await;
        }

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        assert_eq!(learned.fallback_slowdown_per_extra_build, None);
        assert!(learned.contention_per_worker.is_empty());
        db.finish().await;
    }

    #[tokio::test]
    async fn concurrent_build_slowdown_fit_ignores_builds_without_cpu_metrics() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for (pname, alone_ms) in [("hello", 10_000), ("curl", 60_000), ("openssl", 300_000)] {
            insert_build_metrics(&conn, runs_of(pname, 0, alone_ms)).await;
            insert_build_metrics(&conn, runs_of(pname, 10, alone_ms * 18 / 10)).await;
        }
        conn.execute_unprepared("UPDATE derivation_metric SET cpu_time_ms = NULL")
            .await
            .expect("the cpu metrics are cleared");

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit query runs");

        assert_eq!(learned.fallback_slowdown_per_extra_build, None);
        assert!(learned.contention_per_worker.is_empty());
        db.finish().await;
    }

    fn cell(pname: &str, count: i32, rows: i64, build_ms: f64) -> BuildTimeByRunningBuildsRow {
        BuildTimeByRunningBuildsRow {
            worker_id: None,
            architecture: "x86_64-linux".into(),
            pname: pname.into(),
            concurrent_builds: count,
            row_count: rows,
            mean_log_build_ms: build_ms.ln(),
        }
    }

    #[test]
    fn the_fit_removes_package_size_without_anchoring_each_package() {
        let effects = fit_build_time_by_running_builds(&[
            cell("hello", 0, 10, 10_000.0),
            cell("hello", 4, 10, 14_000.0),
            cell("openssl", 4, 10, 420_000.0),
            cell("openssl", 8, 10, 540_000.0),
        ]);

        let relative = |count| {
            (effects[&count].parallel_count_log_effect - effects[&0].parallel_count_log_effect)
                .exp()
        };
        assert!((relative(4) - 1.4).abs() < 1e-3, "r(4) = {}", relative(4));
        assert!((relative(8) - 1.8).abs() < 1e-3, "r(8) = {}", relative(8));
    }

    #[test]
    fn a_count_with_fewer_than_ten_rows_is_not_measured() {
        let effects = fit_build_time_by_running_builds(&[
            cell("hello", 0, 10, 10_000.0),
            cell("hello", 4, 9, 14_000.0),
            cell("curl", 0, 10, 60_000.0),
            cell("curl", 2, 10, 69_600.0),
        ]);

        assert!(effects.contains_key(&0));
        assert!(!effects.contains_key(&4));
    }

    fn slowed(alone_ms: f64, others: u32) -> f64 {
        alone_ms * (1.0 + 0.08 * f64::from(others))
    }

    fn slowed_cell(
        pname: &str,
        others: u32,
        rows: i64,
        alone_ms: f64,
    ) -> BuildTimeByRunningBuildsRow {
        cell(pname, others as i32, rows, slowed(alone_ms, others))
    }

    fn relative(effects: &BTreeMap<u32, BuildTimeEffect>, count: u32, base: u32) -> f64 {
        (effects[&count].parallel_count_log_effect - effects[&base].parallel_count_log_effect).exp()
    }

    #[test]
    fn the_fit_is_exact_along_a_chain_of_twelve_counts() {
        let names: Vec<String> = (0..11).map(|p| format!("package-{p}")).collect();
        let cells: Vec<_> = (0..11_u32)
            .flat_map(|p| {
                let alone_ms = 1_000.0 * f64::from(p + 1);
                let name = names[p as usize].as_str();
                [
                    slowed_cell(name, p, 10, alone_ms),
                    slowed_cell(name, p + 1, 10, alone_ms),
                ]
            })
            .collect();

        let effects = fit_build_time_by_running_builds(&cells);

        for others in 0..=11 {
            let expected = 1.0 + 0.08 * f64::from(others);
            let actual = relative(&effects, others, 0);
            assert!((actual - expected).abs() < 1e-6, "r({others}) = {actual}");
        }
    }

    #[test]
    fn the_fit_leaves_out_a_count_holding_only_one_off_packages() {
        let effects = fit_build_time_by_running_builds(&[
            slowed_cell("zlib", 0, 20, 5_000.0),
            slowed_cell("bash", 0, 20, 8_000.0),
            slowed_cell("hello", 2, 10, 10_000.0),
            slowed_cell("hello", 4, 10, 10_000.0),
            slowed_cell("curl", 4, 10, 60_000.0),
            slowed_cell("curl", 6, 10, 60_000.0),
        ]);

        assert!(!effects.contains_key(&0));
        for others in [4, 6] {
            let expected = slowed(1.0, others) / slowed(1.0, 2);
            let actual = relative(&effects, others, 2);
            assert!(
                (actual - expected).abs() < 1e-9,
                "r({others}) / r(2) = {actual}"
            );
        }
    }

    #[test]
    fn the_fit_keeps_only_the_counts_connected_to_the_lowest() {
        let effects = fit_build_time_by_running_builds(&[
            slowed_cell("hello", 0, 10, 10_000.0),
            slowed_cell("hello", 2, 10, 10_000.0),
            slowed_cell("curl", 6, 10, 60_000.0),
            slowed_cell("curl", 8, 10, 60_000.0),
        ]);

        assert_eq!(effects.keys().copied().collect::<Vec<_>>(), [0, 2]);
    }

    #[test]
    fn the_fit_does_not_count_rows_of_a_package_seen_at_one_count() {
        let effects = fit_build_time_by_running_builds(&[
            slowed_cell("hello", 0, 10, 10_000.0),
            slowed_cell("hello", 4, 9, 10_000.0),
            slowed_cell("zlib", 4, 5, 5_000.0),
            slowed_cell("curl", 0, 10, 60_000.0),
            slowed_cell("curl", 2, 10, 60_000.0),
        ]);

        assert!(!effects.contains_key(&4));
    }

    async fn insert_build_time_metric_rows(conn: &impl ConnectionTrait) {
        for (pname, alone_ms) in [("hello", 10_000), ("curl", 60_000)] {
            for others in [0, 2, 4, 6] {
                let build_ms = alone_ms * (100 + 8 * i64::from(others)) / 100;
                insert_build_metrics(conn, [(pname, others, build_ms); 10]).await;
            }
        }
    }

    #[tokio::test]
    async fn measured_relative_build_time_follows_the_parallel_slowdown() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        insert_build_time_metric_rows(&conn).await;

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit queries run");

        let worker = &learned.measured_relative_build_time_per_worker["w1"];
        let fleet = learned
            .fallback_measured_relative_build_time
            .expect("a fleet curve");
        for others in [0, 2, 4, 6] {
            let expected = 1.0 + 0.08 * f64::from(others);
            for curve in [worker, &fleet] {
                let actual = curve.relative_build_time(others);
                assert!((actual - expected).abs() < 0.02, "r({others}) = {actual}");
            }
        }
        db.finish().await;
    }

    #[tokio::test]
    async fn measured_relative_build_time_ignores_builds_without_cpu_metrics() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        insert_build_time_metric_rows(&conn).await;
        conn.execute_unprepared("UPDATE derivation_metric SET cpu_time_ms = NULL")
            .await
            .expect("the cpu metrics are cleared");

        let learned = concurrent_build_slowdown_fit(&conn, gradient_types::now())
            .await
            .expect("the fit queries run");

        assert!(learned.measured_relative_build_time_per_worker.is_empty());
        assert_eq!(learned.fallback_measured_relative_build_time, None);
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
