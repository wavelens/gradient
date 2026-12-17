/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context;
use gradient_db::planner_statistics::SELECT_STALE_STATISTICS_TABLES;
use gradient_types::ids::EvaluationId;
use gradient_util::telemetry::STATS;
use gradient_util::telemetry::metric::{
    ADMITTED_BUILDS, CACHE_QUERY_MS, DISPATCH_MS, GRAPH_TRANSACTION_MS, SCHEDULER_DISPATCH_PASS_MS,
    SCHEDULER_FILL_PART_MS, SCHEDULER_MESSAGE_MS,
};
use gradient_wire::types::DiscoveredDerivation;
use sea_orm::sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sea_orm::{ConnectionTrait, DatabaseConnection, SqlxPostgresConnector};
use serde::Serialize;
use tokio::sync::watch;

use super::evaluation::{
    EVALUATION_STATUS_SQL, PARENTS_BLOCKED_SQL, TransactionCountingConnection,
};
use super::server::SpeedTestServer;
use super::workers::{CacheQueryRecord, QueryPathSet, SimulatedBuildWorkers, WorkerTimings};
use super::workload::{
    ClosureSizeSummary, SyntheticGraph, compute_derivation_levels, summarize_input_closure_sizes,
};

// A backend can flush counts of pending transactions up to 10 seconds after the start of an idle period (PGSTAT_IDLE_INTERVAL).
const STATISTICS_FLUSH_WAIT: Duration = Duration::from_secs(11);
const RUN_WATCH_POLL_INTERVAL: Duration = Duration::from_millis(5);
const PARENTS_BLOCKED_POLL_INTERVAL: Duration = Duration::from_millis(20);
const TOP_STATEMENT_LIMIT: usize = 40;
const SHOWN_QUERY_CHARACTERS: usize = 200;
const STEADY_RATE_LOWER_MARK: usize = 10;
const STEADY_RATE_UPPER_MARK: usize = 90;
const REPORT_LANE_WAIT_MS: &str = "proto.report_lane_wait_ms";

gradient_db::sql! {
    TRANSACTION_COMMIT_COUNT = "SELECT xact_commit::bigint AS transactions \
        FROM pg_stat_database WHERE datname = $1",
        params = [Text("test")];
}

gradient_db::sql! {
    DATABASE_QUERY_STATS = "SELECT regexp_replace(s.query, '\\s+', ' ', 'g') AS query, \
        s.calls::bigint AS calls, s.total_exec_time::float8 AS total_ms, \
        s.rows::bigint AS row_count, s.shared_blks_hit::bigint AS shared_buffer_hits \
        FROM pg_stat_statements s JOIN pg_database d ON d.oid = s.dbid \
        WHERE d.datname = $1",
        params = [Text("test")];
}

gradient_db::sql! {
    pub(crate) PROBED_BUILDS_SQL = "SELECT count(*) AS n FROM derivation_build WHERE probed",
        params = [];
}

gradient_db::sql! {
    pub(crate) PARENT_STILL_BLOCKED_ROWS_SQL = "SELECT count(*) AS n FROM derivation_build \
        WHERE last_unblocked_parent_id IS NOT NULL",
        params = [];
}

gradient_db::sql! {
    PG_STAT_STATEMENTS_INFO_DEALLOC_QUERY = "SELECT dealloc::bigint AS dealloc \
        FROM pg_stat_statements_info",
        params = [];
}

gradient_db::sql! {
    BUILD_WAIT_TIMES = "WITH finished AS ( \
            SELECT b.derivation, max(a.build_finished_at) AS finished_at \
            FROM build_attempt a JOIN derivation_build b ON b.id = a.derivation_build \
            GROUP BY b.derivation) \
        SELECT (extract(epoch FROM b.ready_at - max(f.finished_at)) * 1000)::float8 \
                AS dependency_finished_to_ready_ms, \
            (extract(epoch FROM b.dispatched_at - b.ready_at) * 1000)::float8 \
                AS ready_to_dispatched_ms \
        FROM derivation_build b \
        JOIN derivation_dependency e ON e.derivation = b.derivation \
        JOIN finished f ON f.derivation = e.dependency \
        WHERE b.id IN (SELECT derivation_build FROM build_job WHERE evaluation = $1) \
            AND b.ready_at IS NOT NULL AND b.dispatched_at IS NOT NULL \
        GROUP BY b.id, b.ready_at, b.dispatched_at",
        params = [EvaluationId];
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct DatabaseCounters {
    pub transactions: i64,
    pub statements: i64,
    pub statement_execution_ms: f64,
}

#[derive(Debug, Default, Clone, Copy)]
struct StatementTotals {
    calls: i64,
    total_ms: f64,
    row_count: i64,
    shared_buffer_hits: i64,
}

#[derive(Default)]
pub(crate) struct StatementSnapshot {
    statement_totals_by_query: BTreeMap<String, StatementTotals>,
    statement_entry_evictions: i64,
}

#[derive(Debug, Serialize, Default, Clone)]
pub(crate) struct StatementCallTime {
    pub query: String,
    pub calls: i64,
    pub total_ms: f64,
    pub row_count: i64,
    pub shared_buffer_hits: i64,
}

#[derive(Debug, Serialize, Default)]
pub(crate) struct StatementTopTenLists {
    pub by_total_time: Vec<StatementCallTime>,
    pub by_calls: Vec<StatementCallTime>,
}

#[derive(Debug, Serialize, Default, Clone, Copy, PartialEq)]
pub(crate) struct SampleCountSumMax {
    pub sample_count: u64,
    pub sample_sum: f64,
    pub max_value: f64,
}

pub(crate) type MetricTotals = BTreeMap<(&'static str, String), SampleCountSumMax>;

pub(crate) struct PhaseBoundarySnapshot {
    pub happened_at: Instant,
    pub metric_totals: MetricTotals,
    pub database_counters: DatabaseCounters,
}

#[derive(Default)]
pub(crate) struct RunObservation {
    pub first_build_phase_boundary: Option<PhaseBoundarySnapshot>,
    pub first_wide_phase_boundary: Option<PhaseBoundarySnapshot>,
    pub last_derivation_record_transaction_finished_at: Option<Instant>,
}

#[derive(Serialize, Default, Debug, PartialEq)]
pub(crate) struct ReportKindQueueWait {
    pub queue_wait_ms: BTreeMap<String, SampleCountSumMax>,
}

#[derive(Serialize, Default)]
pub(crate) struct PhaseMeasurement {
    pub phase_wall_time_ms: u128,
    pub completed_builds: u64,
    pub builds_per_second: f64,
    pub writer_transaction_ms_by_message_kind: BTreeMap<String, SampleCountSumMax>,
    pub scheduler_message_ms: BTreeMap<String, SampleCountSumMax>,
    pub pass_ms_by_part: BTreeMap<String, SampleCountSumMax>,
    pub fill_ms_by_part: BTreeMap<String, SampleCountSumMax>,
    pub dispatch_milliseconds_by_step: BTreeMap<String, SampleCountSumMax>,
    pub cache_query_milliseconds_by_step: BTreeMap<String, SampleCountSumMax>,
    pub report_lane: ReportKindQueueWait,
    pub queued_builds: u64,
    pub statement_execution_ms: f64,
    pub sql_statement_count: i64,
    pub committed_transactions: i64,
}

#[derive(Serialize, Default)]
pub(crate) struct PhaseTimings {
    pub startup: PhaseMeasurement,
    pub chain: PhaseMeasurement,
    pub wide: PhaseMeasurement,
}

#[derive(Debug, Serialize, Default, PartialEq)]
pub(crate) struct LatencyPercentiles {
    pub median: f64,
    pub percentile_95: f64,
    pub max_value: f64,
}

#[derive(Serialize, Default)]
pub(crate) struct StageLatencyPercentiles {
    pub chain_build_interval_ms: LatencyPercentiles,
    pub chain_hop_percentiles_before_record_end: LatencyPercentiles,
    pub dependency_finish_to_ready_percentiles_ms: LatencyPercentiles,
    pub ready_to_dispatched_percentiles_ms: LatencyPercentiles,
}

#[derive(Serialize, Default, Debug, PartialEq)]
pub(crate) struct CacheQueryKindSummary {
    pub queries: usize,
    pub paths: usize,
    pub answered_paths: usize,
    pub found_paths: usize,
    pub failed_queries: usize,
    pub latency_ms: LatencyPercentiles,
}

pub(crate) fn summarize_cache_queries(
    records: &[CacheQueryRecord],
) -> BTreeMap<QueryPathSet, CacheQueryKindSummary> {
    let mut latencies: BTreeMap<QueryPathSet, Vec<f64>> = BTreeMap::new();
    let mut summaries: BTreeMap<QueryPathSet, CacheQueryKindSummary> = BTreeMap::new();
    for record in records {
        let summary = summaries.entry(record.kind).or_default();
        summary.queries += 1;
        summary.paths += record.paths;
        if !record.failed {
            summary.answered_paths += record.paths;
        }
        summary.found_paths += record.found;
        summary.failed_queries += usize::from(record.failed);
        latencies
            .entry(record.kind)
            .or_default()
            .push(record.latency_ms);
    }
    for (kind, summary) in &mut summaries {
        summary.latency_ms = p50_p95_max(&latencies[kind]);
    }
    summaries
}

#[derive(Serialize, Default, Debug, PartialEq, Eq)]
pub(crate) struct HeapMeasurement {
    pub heap_bytes_before_run: isize,
    pub peak_server_heap_bytes: isize,
    pub heap_bytes_per_derivation: isize,
}

impl HeapMeasurement {
    pub fn new(
        heap_bytes_before_run: isize,
        peak_server_heap_bytes: isize,
        derivations: usize,
    ) -> Self {
        let derivations = isize::try_from(derivations.max(1)).unwrap_or(isize::MAX);
        Self {
            heap_bytes_before_run,
            peak_server_heap_bytes,
            heap_bytes_per_derivation: (peak_server_heap_bytes - heap_bytes_before_run).max(0)
                / derivations,
        }
    }
}

#[derive(Serialize, Default)]
pub(crate) struct RecordTransactionMeasurements {
    pub writer_ms: f64,
    pub record_transaction_count: u64,
    pub max_transaction_ms: f64,
    pub last_record_finished_ms: u128,
}

#[derive(Serialize, Default)]
pub(crate) struct PhaseOffsets {
    pub eval_reported: u128,
    pub first_assignment: u128,
    pub first_wide_assignment: u128,
    pub last_completion: u128,
    pub evaluation_finished: u128,
}

#[derive(Debug, Serialize, Default)]
pub(crate) struct OptimalWallMillis {
    pub chain: u128,
    pub wide: u128,
}

#[derive(Serialize, Default)]
pub(crate) struct GraphMeasurement {
    pub strict_chain_derivations: usize,
    pub wide_phase_derivation_count: usize,
    pub wide_dependency_levels: usize,
    pub closure_size_summary: ClosureSizeSummary,
}

#[derive(Serialize, Default)]
pub(crate) struct RunCounts {
    pub transactions: i64,
    pub statements: i64,
    pub writer_messages: i64,
    pub writer_transactions: i64,
    pub retried_writer_transactions: i64,
    pub writer_savepoint_count: i64,
    pub frames_to_server: u64,
    pub frames_from_server: u64,
}

#[derive(Serialize, Default, Debug, PartialEq)]
pub(crate) struct MostParentsMeasurement {
    pub parent_count: usize,
    pub unblock_parents_transaction_count: u64,
    pub unblock_parents_total_ms: f64,
    pub widest_dependency_position_set_ms: u128,
    pub parent_still_blocked_rows: i64,
}

#[derive(Serialize, Default)]
pub(crate) struct SpeedTestMeasurements {
    pub derivations: usize,
    pub builds: usize,
    pub workers: usize,
    pub slots_per_worker: u32,
    pub cargo_profile: String,
    pub wall_ms: u128,
    pub simulated_build_duration_ms: u128,
    pub analyze_count: i64,
    pub phases_ms: PhaseOffsets,
    pub optimal_wall_ms: OptimalWallMillis,
    pub graph_measurement: GraphMeasurement,
    pub steady_builds_per_second: f64,
    pub counts: RunCounts,
    pub top_statements: StatementTopTenLists,
    pub all_statements: Vec<StatementCallTime>,
    pub phase_measurements: PhaseTimings,
    pub latency_percentiles: StageLatencyPercentiles,
    pub transaction_measurements: RecordTransactionMeasurements,
    pub max_builds_in_progress: u32,
    pub unblock_measurements: MostParentsMeasurement,
    pub cache_queries: BTreeMap<QueryPathSet, CacheQueryKindSummary>,
    pub max_cache_queries_in_flight: usize,
    pub heap_memory: HeapMeasurement,
    pub upstream_cache: FakeUpstreamCacheCounts,
}

#[derive(Serialize)]
pub(crate) struct BusyWorkersDispatchResult {
    pub derivations: usize,
    pub workers: usize,
    pub slots_per_worker: u32,
    pub cpu_percent_per_build: f32,
    pub cargo_profile: String,
    pub simulated_build_duration_ms: u128,
    pub excess_ready_builds: usize,
    pub slot_freed_to_assigned_ms: LatencyPercentiles,
    pub slot_freed_to_assigned_count: usize,
    pub ready_to_dispatched_percentiles_ms: LatencyPercentiles,
    pub wide_phase_wall_ms: u128,
    pub optimal_wide_phase_wall_ms: u128,
    pub steady_builds_per_second: f64,
    pub optimal_builds_per_second: f64,
    pub max_builds_in_progress: u32,
    pub dispatch_milliseconds_by_step: BTreeMap<String, SampleCountSumMax>,
    pub scheduler_message_ms: BTreeMap<String, SampleCountSumMax>,
    pub step_duration_percentiles: BTreeMap<&'static str, LatencyPercentiles>,
}

impl BusyWorkersDispatchResult {
    pub fn new(
        run: SpeedTestMeasurements,
        cpu_percent_per_build: f32,
        worker_timings: &WorkerTimings,
    ) -> Self {
        let dispatch_latencies_ms = &worker_timings.slot_freed_to_assigned_ms;
        let total_slots = run.workers * usize::try_from(run.slots_per_worker).unwrap_or(usize::MAX);
        let wide = run.phase_measurements.wide;
        Self {
            derivations: run.derivations,
            workers: run.workers,
            slots_per_worker: run.slots_per_worker,
            cpu_percent_per_build,
            cargo_profile: run.cargo_profile,
            simulated_build_duration_ms: run.simulated_build_duration_ms,
            excess_ready_builds: run
                .graph_measurement
                .wide_phase_derivation_count
                .saturating_sub(total_slots),
            slot_freed_to_assigned_ms: p50_p95_max(dispatch_latencies_ms),
            slot_freed_to_assigned_count: dispatch_latencies_ms.len(),
            ready_to_dispatched_percentiles_ms: run
                .latency_percentiles
                .ready_to_dispatched_percentiles_ms,
            wide_phase_wall_ms: wide.phase_wall_time_ms,
            optimal_wide_phase_wall_ms: run.optimal_wall_ms.wide,
            steady_builds_per_second: run.steady_builds_per_second,
            optimal_builds_per_second: total_slots as f64 * 1000.0
                / (run.simulated_build_duration_ms as f64).max(1.0),
            max_builds_in_progress: run.max_builds_in_progress,
            dispatch_milliseconds_by_step: wide.dispatch_milliseconds_by_step,
            scheduler_message_ms: wide.scheduler_message_ms,
            step_duration_percentiles: worker_timings
                .step_durations_ms
                .iter()
                .map(|(step, durations)| (*step, p50_p95_max(durations)))
                .collect(),
        }
    }
}

#[derive(Serialize, Default, Debug, PartialEq)]
pub(crate) struct FakeUpstreamCacheCounts {
    pub request_count: u64,
    pub two_second_delay_count: u64,
}

pub(crate) fn build_graph_measurement(
    graph: &SyntheticGraph,
    dependencies: &[Vec<usize>],
) -> GraphMeasurement {
    let chain = graph.chain_derivation_count;
    let wide_levels: HashSet<usize> = compute_derivation_levels(dependencies)[chain..]
        .iter()
        .copied()
        .collect();
    GraphMeasurement {
        strict_chain_derivations: chain,
        wide_phase_derivation_count: graph.derivations.len() - chain,
        wide_dependency_levels: wide_levels.len(),
        closure_size_summary: summarize_input_closure_sizes(dependencies, chain),
    }
}

pub(crate) async fn connect_to_stats_database() -> anyhow::Result<DatabaseConnection> {
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(PgConnectOptions::new())
        .await?;
    Ok(SqlxPostgresConnector::from_sqlx_postgres_pool(pool))
}

pub(crate) async fn read_database_counters(
    server: &SpeedTestServer,
) -> anyhow::Result<DatabaseCounters> {
    let stats = connect_to_stats_database().await?;
    read_counters_through(&stats, server.db.name(), &server.counting_connection).await
}

pub(crate) async fn read_statement_snapshot(
    server: &SpeedTestServer,
) -> anyhow::Result<StatementSnapshot> {
    let stats = connect_to_stats_database().await?;
    snapshot_through(&stats, server.db.name()).await
}

pub(crate) async fn measure_statement_diffs(
    server: &SpeedTestServer,
    since: &StatementSnapshot,
) -> anyhow::Result<Vec<StatementCallTime>> {
    let now = read_statement_snapshot(server).await?;
    diff_statement_snapshots(since, &now)
}

async fn read_counters_through(
    stats: &DatabaseConnection,
    database: &str,
    counting_connection: &TransactionCountingConnection,
) -> anyhow::Result<DatabaseCounters> {
    tokio::time::sleep(STATISTICS_FLUSH_WAIT).await;
    read_counters_now(stats, database, counting_connection).await
}

pub(crate) async fn read_counters_now(
    stats: &DatabaseConnection,
    database: &str,
    counting_connection: &TransactionCountingConnection,
) -> anyhow::Result<DatabaseCounters> {
    let transactions: i64 = TRANSACTION_COMMIT_COUNT
        .scalar(stats, [database.into()], "transactions")
        .await?;
    let snapshot = snapshot_through(stats, database).await?;
    let (refresh_statement_totals, measured_statement_totals): (Vec<_>, Vec<_>) = snapshot
        .statement_totals_by_query
        .iter()
        .partition(|(query, _)| is_planner_statistics_refresh_query(query));
    let status_poll_commits = counting_connection.harness_transaction_count();
    let refresh_transaction_totals: i64 = refresh_statement_totals
        .iter()
        .map(|(_, total)| total.calls)
        .sum();
    Ok(DatabaseCounters {
        transactions: transactions - status_poll_commits - refresh_transaction_totals,
        statements: measured_statement_totals
            .iter()
            .map(|(_, total)| total.calls)
            .sum::<i64>()
            - status_poll_commits,
        statement_execution_ms: measured_statement_totals
            .iter()
            .map(|(_, total)| total.total_ms)
            .sum(),
    })
}

async fn snapshot_through(
    stats: &DatabaseConnection,
    database: &str,
) -> anyhow::Result<StatementSnapshot> {
    let rows = stats
        .query_all_raw(DATABASE_QUERY_STATS.bind([database.into()]))
        .await
        .context(
            "Failed to read pg_stat_statements. Start Postgres with shared_preload_libraries=pg_stat_statements and run CREATE EXTENSION pg_stat_statements in the database that PGDATABASE names.",
        )?;
    let mut snapshot = StatementSnapshot {
        statement_entry_evictions: PG_STAT_STATEMENTS_INFO_DEALLOC_QUERY
            .scalar(stats, [], "dealloc")
            .await?,
        ..StatementSnapshot::default()
    };
    for row in rows {
        let total = snapshot
            .statement_totals_by_query
            .entry(row.try_get("", "query")?)
            .or_default();
        total.calls += row.try_get::<i64>("", "calls")?;
        total.total_ms += row.try_get::<f64>("", "total_ms")?;
        total.row_count += row.try_get::<i64>("", "row_count")?;
        total.shared_buffer_hits += row.try_get::<i64>("", "shared_buffer_hits")?;
    }
    Ok(snapshot)
}

fn diff_statement_snapshots(
    since: &StatementSnapshot,
    now: &StatementSnapshot,
) -> anyhow::Result<Vec<StatementCallTime>> {
    anyhow::ensure!(
        now.statement_entry_evictions == since.statement_entry_evictions,
        "pg_stat_statements evicted statement entries during the measurement, so the statement counts are too low. Raise pg_stat_statements.max."
    );
    let mut changed: Vec<StatementCallTime> = now
        .statement_totals_by_query
        .iter()
        .filter(|(query, _)| !is_harness_query(query))
        .filter_map(|(query, total)| {
            let before = since
                .statement_totals_by_query
                .get(query)
                .copied()
                .unwrap_or_default();
            (total.calls > before.calls).then(|| StatementCallTime {
                query: query.clone(),
                calls: total.calls - before.calls,
                total_ms: total.total_ms - before.total_ms,
                row_count: total.row_count - before.row_count,
                shared_buffer_hits: total.shared_buffer_hits - before.shared_buffer_hits,
            })
        })
        .collect();
    changed.sort_by(|a, b| b.total_ms.total_cmp(&a.total_ms));
    Ok(changed)
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_harness_query(query: &str) -> bool {
    [EVALUATION_STATUS_SQL.text(), PARENTS_BLOCKED_SQL.text()]
        .iter()
        .any(|harness| collapse_whitespace(harness) == collapse_whitespace(query))
}

fn is_planner_statistics_refresh_query(query: &str) -> bool {
    is_analyze_do_block(query)
        || collapse_whitespace(&SELECT_STALE_STATISTICS_TABLES.text()) == collapse_whitespace(query)
}

fn is_analyze_do_block(query: &str) -> bool {
    collapse_whitespace(query).starts_with("DO $$ BEGIN ANALYZE ")
}

pub(crate) fn sum_analyze_calls(statements: &[StatementCallTime]) -> i64 {
    statements
        .iter()
        .filter(|statement| is_analyze_do_block(&statement.query))
        .map(|statement| statement.calls)
        .sum()
}

pub(crate) fn top_statements_by_time_and_calls(
    diffs_by_total_time: &[StatementCallTime],
) -> StatementTopTenLists {
    let mut by_calls = diffs_by_total_time.to_vec();
    by_calls.sort_by_key(|statement| std::cmp::Reverse(statement.calls));
    StatementTopTenLists {
        by_total_time: take_top(diffs_by_total_time),
        by_calls: take_top(&by_calls),
    }
}

fn take_top(sorted: &[StatementCallTime]) -> Vec<StatementCallTime> {
    sorted
        .iter()
        .take(TOP_STATEMENT_LIMIT)
        .map(|statement| StatementCallTime {
            query: statement
                .query
                .chars()
                .take(SHOWN_QUERY_CHARACTERS)
                .collect(),
            ..*statement
        })
        .collect()
}

pub(crate) fn test_binary_profile(executable: &Path) -> String {
    let directory = executable
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match directory.as_str() {
        "debug" => "test".to_owned(),
        _ => directory,
    }
}

pub(crate) fn sum_metrics_by_label_per_minute() -> MetricTotals {
    let mut totals = MetricTotals::new();
    for (key, aggregate) in STATS.snapshot() {
        let total = totals.entry((key.metric, key.label)).or_default();
        total.sample_count += u64::try_from(aggregate.count).unwrap_or_default();
        total.sample_sum += aggregate.sum;
        total.max_value = total.max_value.max(aggregate.max);
    }
    totals
}

pub(crate) fn snapshot_deltas_by_label(
    before: &MetricTotals,
    after: &MetricTotals,
    metric: &'static str,
) -> BTreeMap<String, SampleCountSumMax> {
    after
        .iter()
        .filter(|((name, _), _)| *name == metric)
        .filter_map(|(key, total)| {
            let earlier = before.get(key).copied().unwrap_or_default();
            (total.sample_count > earlier.sample_count).then(|| {
                let delta = SampleCountSumMax {
                    sample_count: total.sample_count - earlier.sample_count,
                    sample_sum: total.sample_sum - earlier.sample_sum,
                    max_value: total.max_value,
                };
                (key.1.clone(), delta)
            })
        })
        .collect()
}

pub(crate) fn derivation_with_most_parents(dependencies: &[Vec<usize>]) -> (usize, usize) {
    let mut parent_counts = vec![0usize; dependencies.len()];
    for dependency in dependencies.iter().flatten() {
        parent_counts[*dependency] += 1;
    }
    parent_counts
        .into_iter()
        .enumerate()
        .max_by_key(|&(_, count)| count)
        .unwrap_or_default()
}

fn unblock_parents_totals() -> SampleCountSumMax {
    sum_metrics_by_label_per_minute()
        .get(&(GRAPH_TRANSACTION_MS, "unblock_parents".to_owned()))
        .copied()
        .unwrap_or_default()
}

pub(crate) async fn wait_for_all_builds_probed(
    server: &SpeedTestServer,
    derivation_count: usize,
    give_up_at: Instant,
    cache_check_done: &watch::Sender<bool>,
) -> anyhow::Result<()> {
    while Instant::now() < give_up_at {
        let probed: i64 = PROBED_BUILDS_SQL
            .scalar(&server.db.connection(), [], "n")
            .await?;
        if usize::try_from(probed)? >= derivation_count {
            break;
        }
        tokio::time::sleep(PARENTS_BLOCKED_POLL_INTERVAL).await;
    }
    cache_check_done.send_replace(true);
    Ok(())
}

pub(crate) async fn record_most_parents_unblock(
    connection: &TransactionCountingConnection,
    hash: &str,
    parent_count: usize,
    run_finished: &AtomicBool,
) -> anyhow::Result<MostParentsMeasurement> {
    let mut measurement = MostParentsMeasurement {
        parent_count,
        ..MostParentsMeasurement::default()
    };
    let mut position_set: Option<(Instant, SampleCountSumMax)> = None;
    while !run_finished.load(Ordering::Relaxed) {
        let blocked = connection.derivation_has_blocked_parents(hash).await?;
        match (blocked, position_set) {
            (true, None) => position_set = Some((Instant::now(), unblock_parents_totals())),
            (false, Some((set_at, before))) => {
                let after = unblock_parents_totals();
                measurement.unblock_parents_transaction_count =
                    after.sample_count - before.sample_count;
                measurement.unblock_parents_total_ms = after.sample_sum - before.sample_sum;
                measurement.widest_dependency_position_set_ms = set_at.elapsed().as_millis();
                return Ok(measurement);
            }
            _ => {}
        }
        tokio::time::sleep(PARENTS_BLOCKED_POLL_INTERVAL).await;
    }
    Ok(measurement)
}

pub(crate) async fn capture_phase_boundary(
    happened_at: Instant,
    read_counters: &impl AsyncFn() -> anyhow::Result<DatabaseCounters>,
) -> anyhow::Result<PhaseBoundarySnapshot> {
    let metric_totals = sum_metrics_by_label_per_minute();
    Ok(PhaseBoundarySnapshot {
        happened_at,
        metric_totals,
        database_counters: read_counters().await?,
    })
}

pub(crate) async fn run_future_watch_phases<T>(
    workers: &SimulatedBuildWorkers,
    chain_derivation_count: usize,
    read_counters: &impl AsyncFn() -> anyhow::Result<DatabaseCounters>,
    run: impl Future<Output = T>,
) -> anyhow::Result<(T, RunObservation)> {
    let run_future_finished = AtomicBool::new(false);
    let run = async {
        let output = run.await;
        run_future_finished.store(true, Ordering::Relaxed);
        output
    };
    let watch = async {
        let mut observation = RunObservation::default();
        let mut seen_transaction_count = 0;
        while !run_future_finished.load(Ordering::Relaxed) {
            let now = Instant::now();
            let record_transactions = sum_metrics_by_label_per_minute()
                .get(&(GRAPH_TRANSACTION_MS, "record".to_owned()))
                .map_or(0, |total| total.sample_count);
            if record_transactions > seen_transaction_count {
                seen_transaction_count = record_transactions;
                observation.last_derivation_record_transaction_finished_at = Some(now);
            }
            let assigned = workers.assigned_derivation_count();
            if observation.first_build_phase_boundary.is_none() && assigned > 0 {
                observation.first_build_phase_boundary =
                    Some(capture_phase_boundary(now, read_counters).await?);
            }
            if observation.first_wide_phase_boundary.is_none() && assigned > chain_derivation_count
            {
                observation.first_wide_phase_boundary =
                    Some(capture_phase_boundary(now, read_counters).await?);
            }
            tokio::time::sleep(RUN_WATCH_POLL_INTERVAL).await;
        }
        anyhow::Ok(observation)
    };
    let (output, observation) = tokio::join!(run, watch);
    Ok((output, observation?))
}

pub(crate) fn phase_timings_from_boundaries(
    started: &PhaseBoundarySnapshot,
    observation: &RunObservation,
    finished: &PhaseBoundarySnapshot,
    completions: &[Instant],
) -> anyhow::Result<PhaseTimings> {
    let first_build = observation
        .first_build_phase_boundary
        .as_ref()
        .context(
            "No build assignment occurred during the run. The startup phase and chain phase have no end.",
        )?;
    let first_wide = observation.first_wide_phase_boundary.as_ref().context(
        "No wide-phase build received an assignment during the run. The chain phase has no end.",
    )?;
    Ok(PhaseTimings {
        startup: phase_measurement_from_bounds(started, first_build, completions),
        chain: phase_measurement_from_bounds(first_build, first_wide, completions),
        wide: phase_measurement_from_bounds(first_wide, finished, completions),
    })
}

fn phase_measurement_from_bounds(
    start: &PhaseBoundarySnapshot,
    end: &PhaseBoundarySnapshot,
    completions: &[Instant],
) -> PhaseMeasurement {
    let wall = end.happened_at.saturating_duration_since(start.happened_at);
    let completed_builds = completions
        .iter()
        .filter(|at| **at > start.happened_at && **at <= end.happened_at)
        .count();
    let deltas =
        |metric| snapshot_deltas_by_label(&start.metric_totals, &end.metric_totals, metric);
    let (before, after) = (start.database_counters, end.database_counters);
    PhaseMeasurement {
        phase_wall_time_ms: wall.as_millis(),
        completed_builds: completed_builds as u64,
        builds_per_second: completed_builds as f64 / wall.as_secs_f64().max(f64::EPSILON),
        writer_transaction_ms_by_message_kind: deltas(GRAPH_TRANSACTION_MS),
        scheduler_message_ms: deltas(SCHEDULER_MESSAGE_MS),
        pass_ms_by_part: deltas(SCHEDULER_DISPATCH_PASS_MS),
        fill_ms_by_part: deltas(SCHEDULER_FILL_PART_MS),
        dispatch_milliseconds_by_step: deltas(DISPATCH_MS),
        cache_query_milliseconds_by_step: deltas(CACHE_QUERY_MS),
        report_lane: ReportKindQueueWait {
            queue_wait_ms: deltas(REPORT_LANE_WAIT_MS),
        },
        queued_builds: round_build_count_sum(
            deltas(ADMITTED_BUILDS)
                .values()
                .map(|total| total.sample_sum)
                .sum(),
        ),
        statement_execution_ms: after.statement_execution_ms - before.statement_execution_ms,
        sql_statement_count: after.statements - before.statements,
        committed_transactions: after.transactions - before.transactions,
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "Whole builds add up to the total. That total is an integer far below 2^53."
)]
fn round_build_count_sum(sum: f64) -> u64 {
    sum.round() as u64
}

pub(crate) fn p50_p95_max(values: &[f64]) -> LatencyPercentiles {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let at_percent = |percent: usize| {
        let rank = (sorted.len() * percent).div_ceil(100);
        sorted
            .get(rank.saturating_sub(1))
            .copied()
            .unwrap_or_default()
    };
    LatencyPercentiles {
        median: at_percent(50),
        percentile_95: at_percent(95),
        max_value: sorted.last().copied().unwrap_or_default(),
    }
}

pub(crate) async fn server_latency_percentiles(
    server: &SpeedTestServer,
    evaluation: EvaluationId,
) -> anyhow::Result<(LatencyPercentiles, LatencyPercentiles)> {
    let rows = server
        .db
        .connection()
        .query_all_raw(BUILD_WAIT_TIMES.bind([evaluation.into_inner().into()]))
        .await?;
    let mut finished_to_ready = Vec::with_capacity(rows.len());
    let mut ready_to_dispatched = Vec::with_capacity(rows.len());
    for row in rows {
        finished_to_ready.push(row.try_get::<f64>("", "dependency_finished_to_ready_ms")?);
        ready_to_dispatched.push(row.try_get::<f64>("", "ready_to_dispatched_ms")?);
    }
    Ok((
        p50_p95_max(&finished_to_ready),
        p50_p95_max(&ready_to_dispatched),
    ))
}

pub(crate) fn chain_completion_gaps(
    chain: &[DiscoveredDerivation],
    completed_at: &HashMap<String, Instant>,
) -> Vec<(Instant, f64)> {
    chain
        .windows(2)
        .filter_map(|pair| {
            let previous = completed_at.get(&pair[0].drv_path)?;
            let next = completed_at.get(&pair[1].drv_path)?;
            let gap_ms = next.saturating_duration_since(*previous).as_secs_f64() * 1000.0;
            Some((*next, gap_ms))
        })
        .collect()
}

pub(crate) fn max_concurrent_builds(
    assigned_at: &HashMap<String, Instant>,
    completed_at: &HashMap<String, Instant>,
) -> u32 {
    let mut changes: Vec<(Instant, i64)> = assigned_at
        .values()
        .map(|at| (*at, 1))
        .chain(completed_at.values().map(|at| (*at, -1)))
        .collect();
    changes.sort_unstable();
    let mut in_progress = 0;
    let mut most = 0;
    for (_, change) in changes {
        in_progress += change;
        most = most.max(in_progress);
    }
    u32::try_from(most).unwrap_or(u32::MAX)
}

pub(crate) fn sum_sample_count(metric: &str) -> i64 {
    STATS
        .snapshot()
        .into_iter()
        .filter(|(key, _)| key.metric == metric)
        .map(|(_, aggregate)| aggregate.count)
        .sum()
}

pub(crate) fn steady_build_rate(completions: &[Instant]) -> f64 {
    let mut sorted = completions.to_vec();
    sorted.sort_unstable();
    let lower = sorted.len() * STEADY_RATE_LOWER_MARK / 100;
    let upper = sorted.len() * STEADY_RATE_UPPER_MARK / 100;
    if upper <= lower {
        return 0.0;
    }
    let span = sorted[upper].saturating_duration_since(sorted[lower]);
    (upper - lower) as f64 / span.as_secs_f64().max(f64::EPSILON)
}

#[expect(
    clippy::disallowed_methods,
    reason = "Read the output directory for the JSON files from a variable of the test harness. Server options don't set that directory."
)]
pub(crate) fn write_json_to_env_dir(file_name: &str, value: &impl Serialize) -> anyhow::Result<()> {
    let directory = std::env::var("SPEED_TEST_JSON_DIR")
        .map(PathBuf::from)
        .with_context(|| {
            format!("SPEED_TEST_JSON_DIR has no value. The test has nowhere to write {file_name}.")
        })?;
    std::fs::create_dir_all(&directory)?;
    std::fs::write(directory.join(file_name), serde_json::to_vec_pretty(value)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::shape;

    use super::*;

    fn keys(value: &serde_json::Value) -> BTreeSet<&str> {
        value
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect()
    }

    #[tokio::test]
    async fn statement_counters_fail_with_a_named_error_without_pg_stat_statements() {
        let db = TestDatabase::create().await;
        let counting_connection = TransactionCountingConnection::connect(db.name())
            .await
            .unwrap();
        let error =
            match read_counters_through(&db.connection(), db.name(), &counting_connection).await {
                Ok(_) => panic!("the counters need pg_stat_statements"),
                Err(error) => error,
            };
        assert!(
            format!("{error:#}").contains("pg_stat_statements"),
            "{error:#}"
        );
        db.finish().await;
    }

    #[tokio::test]
    #[ignore = "scheduler speed check, run by the unittest derivation"]
    async fn evaluation_status_polls_add_nothing_to_the_counts() {
        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        let stats = connect_to_stats_database().await.unwrap();
        let counting_connection = TransactionCountingConnection::connect(db.name())
            .await
            .unwrap();
        let before = read_counters_through(&stats, db.name(), &counting_connection)
            .await
            .unwrap();
        for _ in 0..20 {
            counting_connection.read(evaluation).await.unwrap();
        }
        let after = read_counters_through(&stats, db.name(), &counting_connection)
            .await
            .unwrap();
        assert_eq!(
            (
                after.transactions - before.transactions,
                after.statements - before.statements
            ),
            (0, 0)
        );
        db.finish().await;
    }

    #[tokio::test]
    #[ignore = "scheduler speed check, run by the unittest derivation"]
    async fn planner_statistics_refreshes_add_nothing_to_the_counts() {
        use gradient_db::WorkerDb;
        use gradient_db::planner_statistics::{analyze_outdated_tables, tables_needing_analyze};

        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        db.execute(
            "INSERT INTO derivation (id, hash, name, architecture, inputs_recorded, created_at) \
             SELECT uuidv7(), lpad(g::text, 32, '0'), 'd', '', false, now() \
             FROM generate_series(1, 2000) g; \
             WITH first AS (SELECT id FROM derivation ORDER BY id LIMIT 1) \
             INSERT INTO derivation_dependency (derivation, dependency) \
             SELECT d.id, first.id FROM derivation d, first WHERE d.id <> first.id; \
             SELECT pg_stat_force_next_flush()",
        )
        .await;
        let stats = connect_to_stats_database().await.unwrap();
        let counting_connection = TransactionCountingConnection::connect(db.name())
            .await
            .unwrap();
        let refresh_connection = WorkerDb::new(db.connection())
            .new_with_separate_connection_pool_and_session_settings(1, &[]);
        tables_needing_analyze(&refresh_connection).await.unwrap();
        let before = read_counters_through(&stats, db.name(), &counting_connection)
            .await
            .unwrap();
        let analysed = analyze_outdated_tables(&refresh_connection).await.unwrap();
        let analysed_again = analyze_outdated_tables(&refresh_connection).await.unwrap();
        let after = read_counters_through(&stats, db.name(), &counting_connection)
            .await
            .unwrap();
        assert_eq!(analysed, ["derivation", "derivation_dependency"]);
        assert_eq!(analysed_again, Vec::<String>::new());
        assert_eq!(
            (
                after.transactions - before.transactions,
                after.statements - before.statements,
                after.statement_execution_ms - before.statement_execution_ms
            ),
            (0, 0, 0.0)
        );
        db.finish().await;
    }

    #[test]
    fn heap_growth_is_divided_per_derivation() {
        assert_eq!(
            HeapMeasurement::new(1000, 5000, 4).heap_bytes_per_derivation,
            1000
        );
        assert_eq!(
            HeapMeasurement::new(5000, 1000, 4).heap_bytes_per_derivation,
            0
        );
    }

    #[test]
    fn evicted_statement_entries_fail_the_measurement() {
        let since = StatementSnapshot::default();
        let now = StatementSnapshot {
            statement_entry_evictions: 1,
            ..StatementSnapshot::default()
        };
        let error = diff_statement_snapshots(&since, &now).unwrap_err();
        assert!(
            format!("{error:#}").contains("pg_stat_statements.max"),
            "{error:#}"
        );
    }

    #[test]
    fn statement_diffs_keep_every_server_statement_and_drop_the_harness() {
        let long_query = format!("SELECT {}", "x, ".repeat(100));
        let totals = |calls| StatementTotals {
            calls,
            total_ms: calls as f64,
            row_count: calls,
            shared_buffer_hits: 10 * calls,
        };
        let mut server_queries: Vec<String> = (0..50).map(|n| format!("SELECT {n}")).collect();
        server_queries.push(long_query.clone());
        server_queries.push(collapse_whitespace(
            &gradient_db::planner_statistics::ANALYZE_TABLES.text(),
        ));
        let harness_queries = [
            EVALUATION_STATUS_SQL.text().into_owned(),
            PARENTS_BLOCKED_SQL.text().into_owned(),
        ];
        let since = StatementSnapshot {
            statement_totals_by_query: BTreeMap::from([("SELECT 0".to_owned(), totals(1))]),
            ..StatementSnapshot::default()
        };
        let now = StatementSnapshot {
            statement_totals_by_query: server_queries
                .iter()
                .chain(&harness_queries)
                .map(|query| (query.clone(), totals(3)))
                .collect(),
            ..StatementSnapshot::default()
        };
        let diffs = diff_statement_snapshots(&since, &now).unwrap();
        let queries: BTreeSet<&str> = diffs.iter().map(|diff| diff.query.as_str()).collect();
        assert_eq!(
            queries,
            server_queries
                .iter()
                .map(String::as_str)
                .collect::<BTreeSet<_>>()
        );
        let first = diffs.iter().find(|diff| diff.query == "SELECT 0").unwrap();
        assert_eq!((first.calls, first.shared_buffer_hits), (2, 20));
        assert_eq!(sum_analyze_calls(&diffs), 3);
        let lists = top_statements_by_time_and_calls(&diffs);
        assert_eq!(lists.by_total_time.len(), 40);
        assert!(
            lists
                .by_total_time
                .iter()
                .all(|top| top.query.chars().count() <= 200)
        );
    }

    #[test]
    fn derivation_with_most_parents_returns_index_and_parent_count_of_most_depended_on_derivation()
    {
        let dependencies = vec![vec![], vec![0], vec![0, 1], vec![1], vec![1, 2]];
        assert_eq!(derivation_with_most_parents(&dependencies), (1, 3));
    }

    #[test]
    fn the_profile_is_the_target_directory_of_the_test_binary() {
        let profile = |path: &str| test_binary_profile(std::path::Path::new(path));
        assert_eq!(
            profile("/src/target/debug/deps/gradient_server-1f2e"),
            "test"
        );
        assert_eq!(
            profile("/src/target/speed-run-test/deps/gradient_server-1f2e"),
            "speed-run-test"
        );
    }

    #[test]
    fn the_measurements_serialize_to_the_report_contract() {
        let json = serde_json::to_value(SpeedTestMeasurements::default()).unwrap();
        assert_eq!(
            keys(&json),
            BTreeSet::from([
                "derivations",
                "builds",
                "workers",
                "slots_per_worker",
                "cargo_profile",
                "wall_ms",
                "simulated_build_duration_ms",
                "analyze_count",
                "phases_ms",
                "optimal_wall_ms",
                "graph_measurement",
                "steady_builds_per_second",
                "counts",
                "top_statements",
                "all_statements",
                "phase_measurements",
                "latency_percentiles",
                "transaction_measurements",
                "max_builds_in_progress",
                "unblock_measurements",
                "cache_queries",
                "max_cache_queries_in_flight",
                "heap_memory",
                "upstream_cache"
            ])
        );
        assert_eq!(
            keys(&json["upstream_cache"]),
            BTreeSet::from(["request_count", "two_second_delay_count"])
        );
        assert_eq!(
            keys(&json["heap_memory"]),
            BTreeSet::from([
                "heap_bytes_before_run",
                "peak_server_heap_bytes",
                "heap_bytes_per_derivation"
            ])
        );
        assert_eq!(
            keys(&json["unblock_measurements"]),
            BTreeSet::from([
                "parent_count",
                "unblock_parents_transaction_count",
                "unblock_parents_total_ms",
                "widest_dependency_position_set_ms",
                "parent_still_blocked_rows"
            ])
        );
        assert_eq!(
            keys(&json["phases_ms"]),
            BTreeSet::from([
                "eval_reported",
                "first_assignment",
                "first_wide_assignment",
                "last_completion",
                "evaluation_finished"
            ])
        );
        assert_eq!(
            keys(&json["optimal_wall_ms"]),
            BTreeSet::from(["chain", "wide"])
        );
        assert_eq!(
            keys(&json["graph_measurement"]),
            BTreeSet::from([
                "strict_chain_derivations",
                "wide_phase_derivation_count",
                "wide_dependency_levels",
                "closure_size_summary"
            ])
        );
        assert_eq!(
            keys(&json["graph_measurement"]["closure_size_summary"]),
            BTreeSet::from(["min", "median", "max"])
        );
        assert_eq!(
            keys(&json["counts"]),
            BTreeSet::from([
                "transactions",
                "statements",
                "writer_messages",
                "writer_transactions",
                "retried_writer_transactions",
                "writer_savepoint_count",
                "frames_to_server",
                "frames_from_server"
            ])
        );
        assert_eq!(
            keys(&json["top_statements"]),
            BTreeSet::from(["by_total_time", "by_calls"])
        );
    }

    #[test]
    fn measurements_json_names_every_scaling_field() {
        let measurements = SpeedTestMeasurements {
            top_statements: StatementTopTenLists {
                by_total_time: vec![StatementCallTime::default()],
                by_calls: Vec::new(),
            },
            ..SpeedTestMeasurements::default()
        };
        let json = serde_json::to_value(&measurements).unwrap();
        let phase_keys = BTreeSet::from([
            "phase_wall_time_ms",
            "completed_builds",
            "builds_per_second",
            "writer_transaction_ms_by_message_kind",
            "scheduler_message_ms",
            "pass_ms_by_part",
            "fill_ms_by_part",
            "dispatch_milliseconds_by_step",
            "cache_query_milliseconds_by_step",
            "report_lane",
            "queued_builds",
            "statement_execution_ms",
            "sql_statement_count",
            "committed_transactions",
        ]);
        for phase in ["startup", "chain", "wide"] {
            assert_eq!(keys(&json["phase_measurements"][phase]), phase_keys);
            assert_eq!(
                keys(&json["phase_measurements"][phase]["report_lane"]),
                BTreeSet::from(["queue_wait_ms"])
            );
        }
        assert_eq!(
            keys(&json["latency_percentiles"]),
            BTreeSet::from([
                "chain_build_interval_ms",
                "chain_hop_percentiles_before_record_end",
                "dependency_finish_to_ready_percentiles_ms",
                "ready_to_dispatched_percentiles_ms"
            ])
        );
        assert_eq!(
            keys(&json["latency_percentiles"]["chain_build_interval_ms"]),
            BTreeSet::from(["median", "percentile_95", "max_value"])
        );
        assert_eq!(
            keys(&json["transaction_measurements"]),
            BTreeSet::from([
                "writer_ms",
                "record_transaction_count",
                "max_transaction_ms",
                "last_record_finished_ms"
            ])
        );
        assert!(json["max_builds_in_progress"].is_u64());
        assert_eq!(
            keys(&json["top_statements"]["by_total_time"][0]),
            BTreeSet::from([
                "query",
                "calls",
                "total_ms",
                "row_count",
                "shared_buffer_hits"
            ])
        );
    }

    #[test]
    fn phase_totals_are_the_difference_of_two_metric_snapshots() {
        let total = |sample_count, sample_sum, max_value| SampleCountSumMax {
            sample_count,
            sample_sum,
            max_value,
        };
        let key = (GRAPH_TRANSACTION_MS, "commit_nar".to_owned());
        let before = MetricTotals::from([(key.clone(), total(2, 10.0, 6.0))]);
        let after = MetricTotals::from([(key, total(5, 40.0, 9.0))]);
        assert_eq!(
            snapshot_deltas_by_label(&before, &after, GRAPH_TRANSACTION_MS),
            BTreeMap::from([("commit_nar".to_owned(), total(3, 30.0, 9.0))])
        );
    }

    #[test]
    fn busy_workers_result_counts_builds_beyond_all_slots() {
        let mut run = SpeedTestMeasurements {
            workers: 64,
            slots_per_worker: 4,
            simulated_build_duration_ms: 100,
            ..SpeedTestMeasurements::default()
        };
        run.graph_measurement.wide_phase_derivation_count = 1256;
        run.phase_measurements.wide.phase_wall_time_ms = 900;
        let timings = WorkerTimings {
            slot_freed_to_assigned_ms: (1..=100).map(f64::from).collect(),
            step_durations_ms: BTreeMap::from([("upload", vec![4.0, 2.0])]),
        };
        let result = BusyWorkersDispatchResult::new(run, 100.0, &timings);
        assert_eq!(result.excess_ready_builds, 1000);
        assert_eq!(result.slot_freed_to_assigned_count, 100);
        assert_eq!(result.slot_freed_to_assigned_ms.percentile_95, 95.0);
        assert_eq!(result.wide_phase_wall_ms, 900);
        assert!((result.optimal_builds_per_second - 2560.0).abs() < f64::EPSILON);
        assert_eq!(result.step_duration_percentiles["upload"].max_value, 4.0);
    }

    #[test]
    fn percentiles_of_one_to_one_hundred() {
        let values: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(
            p50_p95_max(&values),
            LatencyPercentiles {
                median: 50.0,
                percentile_95: 95.0,
                max_value: 100.0
            }
        );
    }

    #[test]
    fn the_steady_rate_ignores_the_first_and_last_tenth_of_completions() {
        let start = Instant::now();
        let mut completions: Vec<Instant> = (0..100)
            .map(|index| start + Duration::from_millis(index))
            .collect();
        completions.push(start + Duration::from_secs(60));
        completions.insert(0, start);
        let rate = steady_build_rate(&completions);
        assert!((900.0..1100.0).contains(&rate), "{rate}");
    }

    #[test]
    fn phase_measurement_reads_report_lane_wait_by_kind() {
        let total = |sample_count, sample_sum, max_value| SampleCountSumMax {
            sample_count,
            sample_sum,
            max_value,
        };
        let stage_key = (REPORT_LANE_WAIT_MS, "stage".to_owned());
        let output_key = (REPORT_LANE_WAIT_MS, "build_output".to_owned());
        let started_at = Instant::now();
        let start = PhaseBoundarySnapshot {
            happened_at: started_at,
            metric_totals: MetricTotals::from([(stage_key.clone(), total(1, 2.0, 2.0))]),
            database_counters: DatabaseCounters::default(),
        };
        let end = PhaseBoundarySnapshot {
            happened_at: started_at + Duration::from_secs(1),
            metric_totals: MetricTotals::from([
                (stage_key, total(5, 14.0, 4.0)),
                (output_key, total(3, 30.0, 15.0)),
            ]),
            database_counters: DatabaseCounters::default(),
        };
        let measurement = phase_measurement_from_bounds(&start, &end, &[]);
        assert_eq!(
            measurement.report_lane,
            ReportKindQueueWait {
                queue_wait_ms: BTreeMap::from([
                    ("build_output".to_owned(), total(3, 30.0, 15.0)),
                    ("stage".to_owned(), total(4, 12.0, 4.0)),
                ]),
            }
        );
    }
}
