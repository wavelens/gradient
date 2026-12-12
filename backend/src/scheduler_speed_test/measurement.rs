/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Context;
use gradient_util::telemetry::STATS;
use sea_orm::sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sea_orm::{DatabaseConnection, SqlxPostgresConnector};
use serde::Serialize;

use super::evaluation::TransactionCountingConnection;
use super::server::SpeedTestServer;
use super::workload::{
    ClosureSizeSummary, SyntheticGraph, compute_derivation_levels, summarize_input_closure_sizes,
};

// A backend can flush counts of pending transactions up to 10 seconds after the start of an idle period (PGSTAT_IDLE_INTERVAL).
const STATISTICS_FLUSH_WAIT: Duration = Duration::from_secs(11);
const TOP_STATEMENT_COUNT: usize = 10;
const SHOWN_QUERY_CHARACTERS: usize = 200;
const STEADY_RATE_LOWER_MARK: usize = 10;
const STEADY_RATE_UPPER_MARK: usize = 90;

gradient_db::sql! {
    TRANSACTION_COMMIT_COUNT = "SELECT xact_commit::bigint AS transactions \
        FROM pg_stat_database WHERE datname = $1",
        params = [Text("test")];
}

gradient_db::sql! {
    DATABASE_QUERY_STATS = "SELECT regexp_replace(s.query, '\\s+', ' ', 'g') AS query, \
        s.calls::bigint AS calls, s.total_exec_time::float8 AS total_ms \
        FROM pg_stat_statements s JOIN pg_database d ON d.oid = s.dbid \
        WHERE d.datname = $1",
        params = [Text("test")];
}

gradient_db::sql! {
    PG_STAT_STATEMENTS_INFO_DEALLOC_QUERY = "SELECT dealloc::bigint AS dealloc \
        FROM pg_stat_statements_info",
        params = [];
}

pub(crate) struct DatabaseCounters {
    pub transactions: i64,
    pub statements: i64,
}

#[derive(Default)]
pub(crate) struct StatementSnapshot {
    query_calls_and_total_ms: BTreeMap<String, (i64, f64)>,
    statement_entry_evictions: i64,
}

#[derive(Debug, Serialize, Default)]
pub(crate) struct StatementCallTime {
    pub query: String,
    pub calls: i64,
    pub total_ms: f64,
}

#[derive(Debug, Serialize, Default)]
pub(crate) struct StatementTopTenLists {
    pub by_total_time: Vec<StatementCallTime>,
    pub by_calls: Vec<StatementCallTime>,
}

#[derive(Serialize)]
pub(crate) struct PhaseOffsets {
    pub eval_reported: u128,
    pub first_assignment: u128,
    pub first_wide_assignment: u128,
    pub last_completion: u128,
    pub evaluation_finished: u128,
}

#[derive(Debug, Serialize)]
pub(crate) struct OptimalWallMillis {
    pub chain: u128,
    pub wide: u128,
}

#[derive(Serialize)]
pub(crate) struct GraphMeasurement {
    pub strict_chain_derivations: usize,
    pub wide_phase_derivation_count: usize,
    pub wide_dependency_levels: usize,
    pub closure_size_summary: ClosureSizeSummary,
}

#[derive(Serialize)]
pub(crate) struct RunCounts {
    pub transactions: i64,
    pub statements: i64,
    pub writer_messages: i64,
    pub writer_transactions: i64,
    pub frames_to_server: u64,
    pub frames_from_server: u64,
}

#[derive(Serialize)]
pub(crate) struct SpeedTestMeasurements {
    pub derivations: usize,
    pub builds: usize,
    pub workers: usize,
    pub slots_per_worker: u32,
    pub wall_ms: u128,
    pub simulated_build_duration_ms: u128,
    pub analyze_ms: u128,
    pub phases_ms: PhaseOffsets,
    pub optimal_wall_ms: OptimalWallMillis,
    pub graph_measurement: GraphMeasurement,
    pub steady_builds_per_second: f64,
    pub counts: RunCounts,
    pub top_statements: StatementTopTenLists,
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

pub(crate) async fn top_statements(
    server: &SpeedTestServer,
    since: &StatementSnapshot,
) -> anyhow::Result<StatementTopTenLists> {
    let now = read_statement_snapshot(server).await?;
    diff_top_statements(since, &now)
}

async fn read_counters_through(
    stats: &DatabaseConnection,
    database: &str,
    counting_connection: &TransactionCountingConnection,
) -> anyhow::Result<DatabaseCounters> {
    tokio::time::sleep(STATISTICS_FLUSH_WAIT).await;
    let transactions: i64 = TRANSACTION_COMMIT_COUNT
        .scalar(stats, [database.into()], "transactions")
        .await?;
    let statements: i64 = snapshot_through(stats, database)
        .await?
        .query_calls_and_total_ms
        .values()
        .map(|(calls, _)| calls)
        .sum();
    let harness_transaction_count = counting_connection.harness_transaction_count();
    Ok(DatabaseCounters {
        transactions: transactions - harness_transaction_count,
        statements: statements - harness_transaction_count,
    })
}

async fn snapshot_through(
    stats: &DatabaseConnection,
    database: &str,
) -> anyhow::Result<StatementSnapshot> {
    use sea_orm::ConnectionTrait;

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
        let entry = snapshot
            .query_calls_and_total_ms
            .entry(row.try_get("", "query")?)
            .or_insert((0, 0.0));
        entry.0 += row.try_get::<i64>("", "calls")?;
        entry.1 += row.try_get::<f64>("", "total_ms")?;
    }
    Ok(snapshot)
}

fn diff_top_statements(
    since: &StatementSnapshot,
    now: &StatementSnapshot,
) -> anyhow::Result<StatementTopTenLists> {
    anyhow::ensure!(
        now.statement_entry_evictions == since.statement_entry_evictions,
        "pg_stat_statements evicted statement entries during the measurement, so the statement counts are too low. Raise pg_stat_statements.max."
    );
    let mut changed: Vec<StatementCallTime> = now
        .query_calls_and_total_ms
        .iter()
        .filter_map(|(query, (calls, total_ms))| {
            let (calls_before, total_ms_before) = since
                .query_calls_and_total_ms
                .get(query)
                .copied()
                .unwrap_or_default();
            (*calls > calls_before).then(|| StatementCallTime {
                query: query.chars().take(SHOWN_QUERY_CHARACTERS).collect(),
                calls: calls - calls_before,
                total_ms: total_ms - total_ms_before,
            })
        })
        .collect();
    changed.sort_by(|a, b| b.total_ms.total_cmp(&a.total_ms));
    let by_total_time = take_top(&changed);
    changed.sort_by_key(|statement| std::cmp::Reverse(statement.calls));
    Ok(StatementTopTenLists {
        by_total_time,
        by_calls: take_top(&changed),
    })
}

fn take_top(sorted: &[StatementCallTime]) -> Vec<StatementCallTime> {
    sorted
        .iter()
        .take(TOP_STATEMENT_COUNT)
        .map(|statement| StatementCallTime {
            query: statement.query.clone(),
            calls: statement.calls,
            total_ms: statement.total_ms,
        })
        .collect()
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
    reason = "Read the directory for measurements.json from a variable of the test harness. Server options don't set that directory."
)]
pub(crate) fn write_measurements_json(measurements: &SpeedTestMeasurements) -> anyhow::Result<()> {
    let directory = std::env::var("SPEED_TEST_JSON_DIR")
        .map(PathBuf::from)
        .context(
            "SPEED_TEST_JSON_DIR has no value. The test has nowhere to write measurements.json.",
        )?;
    std::fs::create_dir_all(&directory)?;
    std::fs::write(
        directory.join("measurements.json"),
        serde_json::to_vec_pretty(measurements)?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::shape;
    use gradient_types::ids::EvaluationId;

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
    async fn the_harness_analyze_adds_nothing_to_the_counts() {
        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        let stats = connect_to_stats_database().await.unwrap();
        let counting_connection = TransactionCountingConnection::connect(db.name())
            .await
            .unwrap();
        let before = read_counters_through(&stats, db.name(), &counting_connection)
            .await
            .unwrap();
        counting_connection.analyze_all_tables().await.unwrap();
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

    #[test]
    fn evicted_statement_entries_fail_the_measurement() {
        let since = StatementSnapshot::default();
        let now = StatementSnapshot {
            statement_entry_evictions: 1,
            ..StatementSnapshot::default()
        };
        let error = diff_top_statements(&since, &now).unwrap_err();
        assert!(
            format!("{error:#}").contains("pg_stat_statements.max"),
            "{error:#}"
        );
    }

    #[test]
    fn the_measurements_serialize_to_the_report_contract() {
        let measurements = SpeedTestMeasurements {
            derivations: 1,
            builds: 1,
            workers: 1,
            slots_per_worker: 1,
            wall_ms: 1,
            simulated_build_duration_ms: 1,
            analyze_ms: 1,
            phases_ms: PhaseOffsets {
                eval_reported: 1,
                first_assignment: 1,
                first_wide_assignment: 1,
                last_completion: 1,
                evaluation_finished: 1,
            },
            optimal_wall_ms: OptimalWallMillis { chain: 1, wide: 1 },
            graph_measurement: GraphMeasurement {
                strict_chain_derivations: 1,
                wide_phase_derivation_count: 1,
                wide_dependency_levels: 1,
                closure_size_summary: ClosureSizeSummary {
                    min: 1,
                    median: 1,
                    max: 1,
                },
            },
            steady_builds_per_second: 1.0,
            counts: RunCounts {
                transactions: 1,
                statements: 1,
                writer_messages: 1,
                writer_transactions: 1,
                frames_to_server: 1,
                frames_from_server: 1,
            },
            top_statements: StatementTopTenLists::default(),
        };
        let json = serde_json::to_value(&measurements).unwrap();
        assert_eq!(
            keys(&json),
            BTreeSet::from([
                "derivations",
                "builds",
                "workers",
                "slots_per_worker",
                "wall_ms",
                "simulated_build_duration_ms",
                "analyze_ms",
                "phases_ms",
                "optimal_wall_ms",
                "graph_measurement",
                "steady_builds_per_second",
                "counts",
                "top_statements"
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
}
