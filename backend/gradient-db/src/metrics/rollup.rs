/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::time::Duration;

use anyhow::bail;
use chrono::{NaiveDateTime, TimeDelta};
use gradient_entity::dispatched_job::DispatchedJobKind;
use gradient_entity::exec_job::ExecJobStatus;
use gradient_entity::metric_aggregation_end_time;
use gradient_entity::metric_rollup::RollupGranularity;
use gradient_types::MetricsArgs;
use gradient_util::supervision::{Pass, PassError};
use gradient_util::telemetry::metric;
use gradient_wire::types::JobPhase;
use sea_orm::sea_query::OnConflict;
use sea_orm::{ConnectionTrait, DbErr, EntityTrait, Iterable, Set};
use tracing::debug;

use crate::DbContext;
use crate::scheduling::assignment_record::sbom_outputs_job_predicate_sql;

pub(super) struct BuildCount {
    pub(super) name: &'static str,
    time_col: &'static str,
    filter: String,
}

pub(super) fn build_counts() -> Vec<BuildCount> {
    use gradient_entity::build::BuildStatus;
    vec![
        BuildCount {
            name: metric::BUILDS_CREATED,
            time_col: "created_at",
            filter: "TRUE".into(),
        },
        BuildCount {
            name: metric::BUILDS_DISPATCHED,
            time_col: "dispatched_at",
            filter: "TRUE".into(),
        },
        // `build.updated_at` is set on every status transition.
        // It is serving as the terminal timestamp, also for builds with no attempt row.
        BuildCount {
            name: metric::BUILDS_COMPLETED,
            time_col: "updated_at",
            filter: format!(
                "b.status = {}",
                crate::sql::status::build(BuildStatus::Completed)
            ),
        },
        BuildCount {
            name: metric::BUILDS_SUBSTITUTED,
            time_col: "updated_at",
            filter: format!(
                "b.status = {}",
                crate::sql::status::build(BuildStatus::Substituted)
            ),
        },
        BuildCount {
            name: metric::BUILDS_FAILED,
            time_col: "updated_at",
            filter: format!(
                "b.status IN ({})",
                crate::sql::status::build_in(&BuildStatus::FAILURE)
            ),
        },
    ]
}

pub(super) struct EvalCount {
    pub(super) name: &'static str,
    filter: String,
}

pub(super) fn eval_counts() -> Vec<EvalCount> {
    use gradient_entity::evaluation::EvaluationStatus;
    vec![
        EvalCount {
            name: metric::EVALS_COMPLETED,
            filter: format!(
                "e.status = {}",
                crate::sql::status::eval(EvaluationStatus::Completed)
            ),
        },
        EvalCount {
            name: metric::EVALS_FAILED,
            filter: format!(
                "e.status = {}",
                crate::sql::status::eval(EvaluationStatus::Failed)
            ),
        },
    ]
}

const CASCADES: [(RollupGranularity, RollupGranularity, TimeDelta); 3] = [
    (
        RollupGranularity::Hour,
        RollupGranularity::Minute,
        TimeDelta::hours(3),
    ),
    (
        RollupGranularity::Day,
        RollupGranularity::Hour,
        TimeDelta::days(2),
    ),
    (
        RollupGranularity::Week,
        RollupGranularity::Day,
        TimeDelta::weeks(2),
    ),
];

pub(super) const MINUTE_WINDOW: TimeDelta = TimeDelta::minutes(15);
const MAX_SOURCE_ROWS_PER_RUN: TimeDelta = TimeDelta::days(1);
const SHARED_BUILD_USE_WINDOW: &str = "interval '15 minutes'";

pub(super) const PHASE_DURATIONS: &str = "phase.*.ms";

const INSERT_ROLLUP_ROWS: &str = "INSERT INTO metric_rollup \
    (id, metric, granularity, bucket_start, scope, scope_hash, count, sum, min, max, sum_sq, histogram)";

const COUNT_COLUMNS: &[&str] = &["scope", "count"];

const COUNT_AND_SUM_COLUMNS: &[&str] = &["scope", "count", "sum"];

const STATISTICS_COLUMNS: &[&str] = &["scope", "count", "sum", "min", "max", "sum_sq"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SourceRange {
    pub(super) start: NaiveDateTime,
    pub(super) end: Option<NaiveDateTime>,
}

impl SourceRange {
    pub(super) fn timestamp_range_condition(&self, column: &str) -> String {
        let end = self
            .end
            .map(|end| format!(" AND {column} < '{end}'::timestamp"))
            .unwrap_or_default();
        format!("{column} >= '{}'::timestamp{end}", self.start)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConflictRule {
    Overwrite,
    KeepHigher,
}

fn on_conflict_update_changed(columns: &[&str], rule: ConflictRule) -> String {
    let new_value = |column: &str| match rule {
        ConflictRule::KeepHigher if column != "scope" => {
            format!("GREATEST(metric_rollup.{column}, EXCLUDED.{column})")
        }
        _ => format!("EXCLUDED.{column}"),
    };
    let list = |value: &dyn Fn(&str) -> String| {
        columns
            .iter()
            .map(|column| value(column))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "ON CONFLICT (metric, granularity, bucket_start, scope_hash) DO UPDATE SET {set} \
         WHERE ({current}) IS DISTINCT FROM ({new})",
        set = list(&|column| format!("{column} = {}", new_value(column))),
        current = list(&|column| format!("metric_rollup.{column}")),
        new = list(&new_value),
    )
}

struct ExecJobStatusCountMetric {
    name: &'static str,
    status: ExecJobStatus,
}

const FINISHED_EXEC_JOB_ROLLUP_METRICS: &[ExecJobStatusCountMetric] = &[
    ExecJobStatusCountMetric {
        name: metric::EXEC_COMPLETED,
        status: ExecJobStatus::Completed,
    },
    ExecJobStatusCountMetric {
        name: metric::EXEC_FAILED,
        status: ExecJobStatus::Failed,
    },
];

struct WorkerTimeRollupMetric {
    name: &'static str,
    time_counts_toward_metric_condition: &'static str,
}

const WORKER_TIME_ROLLUP_METRICS: &[WorkerTimeRollupMetric] = &[
    WorkerTimeRollupMetric {
        name: metric::WORKER_ASSIGNED_JOB_TIME_MS,
        time_counts_toward_metric_condition: "s.assigned_jobs > 0",
    },
    WorkerTimeRollupMetric {
        name: metric::WORKER_FULL_LOAD_TIME_MS,
        time_counts_toward_metric_condition: "s.cpu_usage_pct > 90 \
            OR (s.max_concurrent_builds > 0 AND s.assigned_jobs >= s.max_concurrent_builds)",
    },
];

fn max_counted_worker_sample_gap_secs(sample_interval_secs: u64) -> u64 {
    sample_interval_secs.saturating_mul(3).max(120)
}

fn build_recent_exec_job_status_count_rollup_sql(
    m: &ExecJobStatusCountMetric,
    range: &SourceRange,
) -> String {
    format!(
        "{INSERT_ROLLUP_ROWS} \
         SELECT uuidv7(), '{name}', {minute}, date_trunc('minute', j.finished_at), \
                jsonb_build_object('project', t.project::text), \
                hashtextextended(t.project::text, 0), \
                count(*)::bigint, 0, 0, 0, 0, NULL \
         FROM exec_job j \
         JOIN evaluation e ON e.id = j.evaluation \
         JOIN task t ON t.id = e.task \
         WHERE {finished_in_range} \
           AND j.status = {status} \
         GROUP BY date_trunc('minute', j.finished_at), t.project \
         {upsert}",
        upsert = on_conflict_update_changed(COUNT_COLUMNS, ConflictRule::Overwrite),
        name = m.name,
        minute = i16::from(RollupGranularity::Minute),
        finished_in_range = range.timestamp_range_condition("j.finished_at"),
        status = crate::sql::status::exec(m.status),
    )
}

fn build_builds_created_per_task_rollup_sql(range: &SourceRange) -> String {
    format!(
        "{INSERT_ROLLUP_ROWS} \
         SELECT uuidv7(), '{name}', {minute}, date_trunc('minute', b.created_at), \
                jsonb_build_object('project', pr.project::text, 'task', pr.id::text), \
                hashtextextended(pr.id::text, 0), \
                count(DISTINCT b.id)::bigint, 0, 0, 0, 0, NULL \
         FROM build_job bj \
         JOIN derivation_build b ON b.id = bj.derivation_build \
         JOIN evaluation ev ON ev.id = bj.evaluation \
         JOIN task pr ON pr.id = ev.task \
         WHERE {created_in_range} \
           AND bj.created_at < b.created_at + {SHARED_BUILD_USE_WINDOW} \
         GROUP BY date_trunc('minute', b.created_at), pr.id \
         {upsert}",
        upsert = on_conflict_update_changed(COUNT_COLUMNS, ConflictRule::Overwrite),
        name = metric::BUILDS_CREATED_PER_TASK,
        minute = i16::from(RollupGranularity::Minute),
        created_in_range = range.timestamp_range_condition("b.created_at"),
    )
}

fn build_worker_time_metric_rollup_sql(
    m: &WorkerTimeRollupMetric,
    range: &SourceRange,
    max_gap_secs: u64,
) -> String {
    let max_gap = TimeDelta::seconds(i64::from(u32::try_from(max_gap_secs).unwrap_or(u32::MAX)));
    let with_previous_sample = SourceRange {
        start: range.start - max_gap,
        end: range.end,
    };
    format!(
        "{INSERT_ROLLUP_ROWS} \
         SELECT uuidv7(), '{name}', {minute}, date_trunc('minute', s.at), \
                jsonb_build_object('worker', s.worker_id), hashtextextended(s.worker_id, 0), \
                count(*)::bigint, sum(s.ms), 0, 0, 0, NULL \
         FROM ( \
           SELECT ws.worker_id, ws.at, ws.assigned_jobs, ws.cpu_usage_pct, ws.max_concurrent_builds, \
                  extract(epoch from (ws.at - lag(ws.at) OVER (PARTITION BY ws.worker_id ORDER BY ws.at))) * 1000 AS ms \
           FROM worker_sample ws \
           WHERE {read_samples} \
         ) s \
         WHERE {counted_samples} \
           AND s.ms IS NOT NULL AND s.ms <= {max_gap_ms} \
           AND ({condition}) \
         GROUP BY date_trunc('minute', s.at), s.worker_id \
         {upsert}",
        upsert = on_conflict_update_changed(COUNT_AND_SUM_COLUMNS, ConflictRule::Overwrite),
        name = m.name,
        minute = i16::from(RollupGranularity::Minute),
        read_samples = with_previous_sample.timestamp_range_condition("ws.at"),
        counted_samples = range.timestamp_range_condition("s.at"),
        max_gap_ms = max_gap.num_milliseconds(),
        condition = m.time_counts_toward_metric_condition,
    )
}

struct CacheTrafficMetric {
    name: &'static str,
    bytes: &'static str,
    nars: &'static str,
}

const CACHE_TRAFFIC: &[CacheTrafficMetric] = &[
    CacheTrafficMetric {
        name: metric::CACHE_BYTES_SENT,
        bytes: "bytes_sent",
        nars: "nar_count",
    },
    CacheTrafficMetric {
        name: metric::CACHE_BYTES_SENT_EXTERNAL,
        bytes: "external_bytes_sent",
        nars: "external_nar_count",
    },
];

fn cache_traffic_sql(m: &CacheTrafficMetric, range: &SourceRange) -> String {
    let CacheTrafficMetric { name, bytes, nars } = m;
    format!(
        "{INSERT_ROLLUP_ROWS} \
    SELECT uuidv7(), '{name}', {minute}, cm.bucket_time, \
           jsonb_build_object('cache', cm.cache::text), hashtextextended(cm.cache::text, 0), \
           sum(cm.{nars})::bigint, sum(cm.{bytes}), \
           min(cm.{bytes}), max(cm.{bytes}), sum(power(cm.{bytes}, 2)), NULL \
    FROM cache_metric cm \
    WHERE {in_range} \
      AND cm.{nars} > 0 \
    GROUP BY cm.bucket_time, cm.cache \
    {upsert}",
        upsert = on_conflict_update_changed(STATISTICS_COLUMNS, ConflictRule::Overwrite),
        in_range = range.timestamp_range_condition("cm.bucket_time"),
        minute = i16::from(RollupGranularity::Minute)
    )
}

pub(super) fn cache_storage_sql(range: &SourceRange, rule: ConflictRule) -> String {
    format!(
        "{INSERT_ROLLUP_ROWS} \
    SELECT uuidv7(), '{name}', {minute}, date_trunc('minute', cps.created_at), \
           jsonb_build_object('cache', cps.cache::text), hashtextextended(cps.cache::text, 0), \
           count(*)::bigint, sum(coalesce(cp.file_size, cp.nar_size)), 0, 0, 0, NULL \
    FROM cached_path_signature cps JOIN cached_path cp ON cp.id = cps.cached_path \
    WHERE {signed_in_range} \
    GROUP BY date_trunc('minute', cps.created_at), cps.cache \
    {upsert}",
        name = metric::CACHE_BYTES_ADDED,
        upsert = on_conflict_update_changed(COUNT_AND_SUM_COLUMNS, rule),
        signed_in_range = range.timestamp_range_condition("cps.created_at"),
        minute = i16::from(RollupGranularity::Minute)
    )
}

const UPSTREAM_METRICS: &[(&str, &str)] = &[
    (metric::UPSTREAM_LATENCY_MS, "latency_ms_sum"),
    (metric::UPSTREAM_NARINFO_HITS, "narinfo_hits"),
    (metric::UPSTREAM_NARINFO_MISSES, "narinfo_misses"),
];

fn upstream_metric_sql(name: &str, summed_column: &str, range: &SourceRange) -> String {
    format!(
        "{INSERT_ROLLUP_ROWS} \
    SELECT uuidv7(), '{name}', {minute}, um.bucket_time, \
           jsonb_build_object('upstream_url', um.upstream_url), hashtextextended(um.upstream_url, 0), \
           sum(um.request_count)::bigint, sum(um.{summed_column}), 0, 0, 0, NULL \
    FROM upstream_metric um \
    WHERE {in_range} \
    GROUP BY um.bucket_time, um.upstream_url \
    {upsert}",
        upsert = on_conflict_update_changed(COUNT_AND_SUM_COLUMNS, ConflictRule::Overwrite),
        in_range = range.timestamp_range_condition("um.bucket_time"),
        minute = i16::from(RollupGranularity::Minute)
    )
}

pub struct Rollup {
    ctx: DbContext,
    period: Duration,
}

impl Rollup {
    pub fn new(ctx: DbContext) -> Self {
        let period = Duration::from_secs(ctx.config.metrics_args.rollup_interval_secs.get());
        Self { ctx, period }
    }
}

impl Pass for Rollup {
    const NAME: &'static str = "rollup";
    const BUDGET: Duration = Duration::from_secs(300);

    fn period(&self) -> Duration {
        self.period
    }

    async fn run(&self) -> Result<(), PassError> {
        run_rollup(&self.ctx, gradient_types::now()).await?;
        Ok(())
    }
}

pub(super) struct MetricStatement {
    pub(super) metric: &'static str,
    pub(super) range: SourceRange,
    pub(super) sql: String,
}

fn build_minute_aggregate_statements(
    range_of: impl Fn(&'static str) -> SourceRange,
    max_gap_secs: u64,
) -> Vec<MetricStatement> {
    let statement = |metric: &'static str, sql: &dyn Fn(&SourceRange) -> String| {
        let range = range_of(metric);
        MetricStatement {
            metric,
            range,
            sql: sql(&range),
        }
    };
    let overwrite = ConflictRule::Overwrite;
    let mut statements = Vec::new();
    for m in build_counts() {
        statements.push(statement(m.name, &|range| {
            build_count_sql(&m, range, overwrite)
        }));
    }
    statements.push(statement(
        metric::BUILDS_CREATED_PER_TASK,
        &build_builds_created_per_task_rollup_sql,
    ));
    for m in FINISHED_EXEC_JOB_ROLLUP_METRICS {
        statements.push(statement(m.name, &|range| {
            build_recent_exec_job_status_count_rollup_sql(m, range)
        }));
    }
    for m in WORKER_TIME_ROLLUP_METRICS {
        statements.push(statement(m.name, &|range| {
            build_worker_time_metric_rollup_sql(m, range, max_gap_secs)
        }));
    }
    statements.push(statement(metric::DEPS_WAIT_MS, &|range| {
        dependency_wait_sql(range, None)
    }));
    statements.push(statement(metric::BUILDS_DURATION_MS, &|range| {
        build_duration_attempt_sql(range, None)
    }));
    statements.push(statement(metric::DISPATCH_WAIT_MS, &dispatch_wait_sql));
    statements.push(statement(PHASE_DURATIONS, &phase_duration_sql));
    for m in eval_counts() {
        statements.push(statement(m.name, &|range| {
            eval_count_sql(&m, range, overwrite)
        }));
    }
    for m in CACHE_TRAFFIC {
        statements.push(statement(m.name, &|range| cache_traffic_sql(m, range)));
    }
    statements.push(statement(metric::CACHE_BYTES_ADDED, &|range| {
        cache_storage_sql(range, overwrite)
    }));
    for (name, summed_column) in UPSTREAM_METRICS {
        statements.push(statement(name, &|range| {
            upstream_metric_sql(name, summed_column, range)
        }));
    }
    statements
}

fn first_minute_to_read(
    aggregated_before: Option<NaiveDateTime>,
    now: NaiveDateTime,
    metrics: &MetricsArgs,
) -> NaiveDateTime {
    let minute = RollupGranularity::Minute;
    let start = aggregated_before.map_or(now, |at| at.min(now)) - MINUTE_WINDOW;
    [metrics.retention_raw_days, metrics.retention_minute_days]
        .into_iter()
        .filter_map(|days| first_bucket_with_all_sources(minute, now, days))
        .fold(minute.bucket_start(start), NaiveDateTime::max)
}

pub(super) fn first_bucket_with_all_sources(
    target: RollupGranularity,
    now: NaiveDateTime,
    source_retention_days: u32,
) -> Option<NaiveDateTime> {
    (source_retention_days > 0).then(|| {
        let oldest_source = now - TimeDelta::days(i64::from(source_retention_days));
        target.bucket_start(oldest_source) + target.bucket_length()
    })
}

fn first_rebuild_bucket(
    target: RollupGranularity,
    window: TimeDelta,
    first_written_minute: NaiveDateTime,
    now: NaiveDateTime,
    source_retention_days: u32,
) -> NaiveDateTime {
    let start = target.bucket_start(first_written_minute.min(now - window));
    first_bucket_with_all_sources(target, now, source_retention_days)
        .map_or(start, |complete| start.max(complete))
}

pub(super) async fn load_aggregated_before<C: ConnectionTrait>(
    db: &C,
) -> Result<HashMap<String, NaiveDateTime>, DbErr> {
    Ok(metric_aggregation_end_time::Entity::find()
        .all(db)
        .await?
        .into_iter()
        .map(|row| (row.statement, row.aggregated_before))
        .collect())
}

pub(super) async fn write_aggregated_before<C: ConnectionTrait>(
    db: &C,
    finished: impl IntoIterator<Item = (&'static str, NaiveDateTime)>,
) -> Result<(), DbErr> {
    use metric_aggregation_end_time::{ActiveModel, Column, Entity};

    let rows: Vec<_> = finished
        .into_iter()
        .map(|(statement, aggregated_before)| ActiveModel {
            statement: Set(statement.to_owned()),
            aggregated_before: Set(aggregated_before),
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }
    Entity::insert_many(rows)
        .on_conflict(
            OnConflict::column(Column::Statement)
                .update_column(Column::AggregatedBefore)
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    Ok(())
}

pub(crate) async fn all_rollups_aggregated_through<C: ConnectionTrait>(
    db: &C,
    until: NaiveDateTime,
) -> Result<bool, DbErr> {
    let aggregated_before = load_aggregated_before(db).await?;
    let unused_range = SourceRange {
        start: until,
        end: None,
    };
    Ok(build_minute_aggregate_statements(|_| unused_range, 0)
        .iter()
        .all(|s| {
            aggregated_before
                .get(s.metric)
                .is_some_and(|at| *at >= until)
        }))
}

pub(crate) async fn run_rollup(ctx: &DbContext, now: NaiveDateTime) -> anyhow::Result<()> {
    let db = &ctx.worker_db;
    let metrics = &ctx.config.metrics_args;
    let now = RollupGranularity::Minute.bucket_start(now);
    let aggregated_before = load_aggregated_before(db).await?;
    let range_of = |name: &'static str| {
        let start = first_minute_to_read(aggregated_before.get(name).copied(), now, metrics);
        let end = start + MAX_SOURCE_ROWS_PER_RUN;
        SourceRange {
            start,
            end: (end < now).then_some(end),
        }
    };
    let max_gap_secs =
        max_counted_worker_sample_gap_secs(metrics.worker_sample_interval_secs.get());

    let mut finished = Vec::new();
    let mut failures = Vec::new();
    let mut first_written_minute = now;
    for statement in build_minute_aggregate_statements(range_of, max_gap_secs) {
        match db.execute_unprepared(&statement.sql).await {
            Ok(_) => {
                first_written_minute = first_written_minute.min(statement.range.start);
                finished.push((statement.metric, statement.range.end.unwrap_or(now)));
            }
            Err(e) => failures.push(format!("{}: {e}", statement.metric)),
        }
    }

    for (target, source, window) in CASCADES {
        let source_retention_days = match source {
            RollupGranularity::Minute => metrics.retention_minute_days,
            RollupGranularity::Hour => metrics.retention_rollup_days,
            RollupGranularity::Day | RollupGranularity::Week => 0,
        };
        let range = SourceRange {
            start: first_rebuild_bucket(
                target,
                window,
                first_written_minute,
                now,
                source_retention_days,
            ),
            end: None,
        };
        if let Err(e) = db
            .execute_unprepared(&cascade_sql(target, source, &range))
            .await
        {
            finished.clear();
            failures.push(format!("{}: {e}", target.trunc_unit()));
        }
    }
    write_aggregated_before(db, finished).await?;

    if !failures.is_empty() {
        bail!("Some rollup statements failed: {}", failures.join("; "));
    }
    debug!("rollup pass complete");
    Ok(())
}

pub(super) fn build_count_sql(m: &BuildCount, range: &SourceRange, rule: ConflictRule) -> String {
    format!(
        "{INSERT_ROLLUP_ROWS} \
         SELECT uuidv7(), '{name}', 0, date_trunc('minute', b.{col}), \
                jsonb_build_object('project', pr.project::text), \
                hashtextextended(pr.project::text, 0), \
                count(DISTINCT b.id)::bigint, 0, 0, 0, 0, NULL \
         FROM build_job bj \
         JOIN derivation_build b ON b.id = bj.derivation_build \
         JOIN evaluation ev ON ev.id = bj.evaluation \
         JOIN task pr ON pr.id = ev.task \
         WHERE {in_range} \
           AND bj.created_at < b.{col} + {SHARED_BUILD_USE_WINDOW} \
           AND ({filter}) \
         GROUP BY date_trunc('minute', b.{col}), pr.project \
         {upsert}",
        upsert = on_conflict_update_changed(COUNT_COLUMNS, rule),
        name = m.name,
        col = m.time_col,
        in_range = range.timestamp_range_condition(&format!("b.{}", m.time_col)),
        filter = m.filter,
    )
}

fn once_per_build_and_project_duration_sql(
    name: &str,
    source: &str,
    start: &str,
    end: &str,
    condition: &str,
    project_cutoff: Option<&str>,
) -> String {
    let cutoff = project_cutoff
        .map(|cutoffs| {
            format!("JOIN ({cutoffs}) c ON c.project = pr.project AND {end} >= c.cutoff")
        })
        .unwrap_or_default();
    format!(
        "{INSERT_ROLLUP_ROWS} \
         SELECT uuidv7(), '{name}', {minute}, d.bucket_start, \
                jsonb_build_object('project', d.project::text), \
                hashtextextended(d.project::text, 0), \
                count(*)::bigint, sum(d.ms), min(d.ms), max(d.ms), sum(power(d.ms, 2)), NULL \
         FROM ( \
           SELECT DISTINCT pr.project, b.id, date_trunc('minute', {end}) AS bucket_start, \
                  extract(epoch from ({end} - {start})) * 1000 AS ms \
           FROM {source} \
           JOIN build_job bj ON bj.derivation_build = b.id \
           JOIN evaluation ev ON ev.id = bj.evaluation \
           JOIN task pr ON pr.id = ev.task \
           {cutoff} \
           WHERE {start} IS NOT NULL \
             AND bj.created_at < {end} + {SHARED_BUILD_USE_WINDOW} \
             AND {condition} \
         ) d \
         GROUP BY d.bucket_start, d.project \
         {upsert}",
        upsert = on_conflict_update_changed(STATISTICS_COLUMNS, ConflictRule::Overwrite),
        minute = i16::from(RollupGranularity::Minute),
    )
}

pub(super) fn dependency_wait_sql(range: &SourceRange, project_cutoff: Option<&str>) -> String {
    once_per_build_and_project_duration_sql(
        metric::DEPS_WAIT_MS,
        "derivation_build b",
        "b.queued_at",
        "b.ready_at",
        &range.timestamp_range_condition("b.ready_at"),
        project_cutoff,
    )
}

pub(super) fn build_duration_attempt_sql(
    range: &SourceRange,
    project_cutoff: Option<&str>,
) -> String {
    let source = format!(
        "build_attempt ba \
         JOIN derivation_build b ON b.id = ba.derivation_build AND b.status = {completed}",
        completed = crate::sql::status::build(gradient_entity::build::BuildStatus::Completed),
    );
    let condition = format!(
        "{in_range} \
         AND NOT EXISTS ( \
           SELECT 1 FROM build_attempt later \
           WHERE later.derivation_build = ba.derivation_build \
             AND (later.created_at > ba.created_at \
                  OR (later.created_at = ba.created_at AND later.id > ba.id)))",
        in_range = range.timestamp_range_condition("ba.build_finished_at"),
    );
    once_per_build_and_project_duration_sql(
        metric::BUILDS_DURATION_MS,
        &source,
        "ba.build_started_at",
        "ba.build_finished_at",
        &condition,
        project_cutoff,
    )
}

pub(super) fn dispatch_wait_sql(range: &SourceRange) -> String {
    let ms = "extract(epoch from (dj.dispatched_at - dj.ready_at)) * 1000";
    format!(
        "{INSERT_ROLLUP_ROWS} \
         SELECT uuidv7(), '{name}', {minute}, date_trunc('minute', dj.dispatched_at), \
                jsonb_build_object('project', dj.project::text), \
                hashtextextended(dj.project::text, 0), \
                count(*)::bigint, sum({ms}), min({ms}), max({ms}), sum(power({ms}, 2)), NULL \
         FROM dispatched_job dj \
         WHERE dj.kind = {compute} \
           AND NOT {is_sbom_outputs_job} \
           AND dj.ready_at IS NOT NULL \
           AND {in_range} \
         GROUP BY date_trunc('minute', dj.dispatched_at), dj.project \
         {upsert}",
        name = metric::DISPATCH_WAIT_MS,
        upsert = on_conflict_update_changed(STATISTICS_COLUMNS, ConflictRule::Overwrite),
        minute = i16::from(RollupGranularity::Minute),
        compute = i16::from(DispatchedJobKind::Compute),
        is_sbom_outputs_job = sbom_outputs_job_predicate_sql("dj.job_id"),
        in_range = range.timestamp_range_condition("dj.dispatched_at"),
    )
}

fn dispatched_job_kind_series_segment(kind: DispatchedJobKind) -> &'static str {
    match kind {
        DispatchedJobKind::Eval => "eval",
        DispatchedJobKind::Compute => "compute",
        DispatchedJobKind::Exec => "exec",
    }
}

pub(super) fn phase_duration_sql(range: &SourceRange) -> String {
    let last = JobPhase::ALL.iter().map(|p| p.as_i16()).max().unwrap_or(0);
    let names = (0..=last)
        .map(|v| format!("'{}'", JobPhase::name_of(v)))
        .collect::<Vec<_>>()
        .join(",");
    let kinds = DispatchedJobKind::iter()
        .map(|k| {
            format!(
                "WHEN {} THEN '{}'",
                i16::from(k),
                dispatched_job_kind_series_segment(k)
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{INSERT_ROLLUP_ROWS} \
         SELECT uuidv7(), s.metric, {minute}, s.bucket_start, \
                jsonb_build_object('project', s.project::text), \
                hashtextextended(s.project::text, 0), \
                count(*)::bigint, sum(s.ms), min(s.ms), max(s.ms), sum(power(s.ms, 2)), NULL \
         FROM ( \
           SELECT 'phase.' || CASE dj.kind {kinds} ELSE 'unknown_' || dj.kind END || '.' || \
                    (ARRAY[{names}])[p.phase + 1] || '.ms' AS metric, \
                  date_trunc('minute', p.created_at) AS bucket_start, \
                  dj.project, \
                  (p.end_ms - p.start_ms)::double precision AS ms \
           FROM dispatched_job_phase p \
           JOIN dispatched_job dj ON dj.id = p.dispatched_job \
           WHERE {in_range} \
             AND p.phase BETWEEN 0 AND {last} \
         ) s \
         GROUP BY s.metric, s.bucket_start, s.project \
         {upsert}",
        upsert = on_conflict_update_changed(STATISTICS_COLUMNS, ConflictRule::Overwrite),
        minute = i16::from(RollupGranularity::Minute),
        in_range = range.timestamp_range_condition("p.created_at"),
        kinds = kinds,
        names = names,
        last = last,
    )
}

pub(super) fn eval_count_sql(m: &EvalCount, range: &SourceRange, rule: ConflictRule) -> String {
    format!(
        "{INSERT_ROLLUP_ROWS} \
         SELECT uuidv7(), '{name}', 0, date_trunc('minute', e.finished_at), \
                jsonb_build_object('project', p.project::text), \
                hashtextextended(p.project::text, 0), \
                count(*)::bigint, 0, 0, 0, 0, NULL \
         FROM evaluation e JOIN task p ON p.id = e.task \
         WHERE {finished_in_range} AND {not_sbom} \
           AND ({filter}) \
         GROUP BY date_trunc('minute', e.finished_at), p.project \
         {upsert}",
        upsert = on_conflict_update_changed(COUNT_COLUMNS, rule),
        name = m.name,
        finished_in_range = range.timestamp_range_condition("e.finished_at"),
        not_sbom = crate::exclude_sbom_evaluations!("e"),
        filter = m.filter,
    )
}

/// The grouping key must be exactly the unique index
/// `(metric, granularity, bucket_start, scope_hash)`.
/// Grouping by `scope` too would make Postgres reject the whole upsert (#571).
pub(super) fn cascade_sql(
    target: RollupGranularity,
    source: RollupGranularity,
    range: &SourceRange,
) -> String {
    let unit = target.trunc_unit();
    let target = i16::from(target);
    let source = i16::from(source);
    format!(
        "{INSERT_ROLLUP_ROWS} \
         SELECT uuidv7(), metric, {target}, date_trunc('{unit}', bucket_start), \
                (array_agg(scope ORDER BY bucket_start DESC))[1], scope_hash, \
                sum(count)::bigint, sum(sum), min(min), max(max), sum(sum_sq), NULL \
         FROM metric_rollup \
         WHERE granularity = {source} \
           AND {in_range} \
         GROUP BY metric, scope_hash, date_trunc('{unit}', bucket_start) \
         {upsert}",
        upsert = on_conflict_update_changed(STATISTICS_COLUMNS, ConflictRule::Overwrite),
        in_range = range.timestamp_range_condition("bucket_start"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduling::assignment_record::{BUILD_KEY_PREFIX, SBOM_OUTPUTS_KEY_PREFIX};
    use gradient_fixtures::database::TestDatabase;

    fn last_quarter_hour() -> SourceRange {
        SourceRange {
            start: RollupGranularity::Minute.bucket_start(gradient_types::now() - MINUTE_WINDOW),
            end: None,
        }
    }

    async fn minute_rows(db: &TestDatabase, metric: &str) -> Vec<(NaiveDateTime, i64, f64)> {
        let mut rows: Vec<_> = db
            .rows::<gradient_entity::metric_rollup::Entity>()
            .await
            .into_iter()
            .filter(|row| row.metric == metric && row.granularity == RollupGranularity::Minute)
            .map(|row| (row.bucket_start, row.count, row.sum))
            .collect();
        rows.sort_by_key(|row| row.0);
        rows
    }

    #[tokio::test]
    async fn every_run_counts_the_first_minute_of_its_window_from_its_first_second() {
        use gradient_types::EvaluationId;

        let now =
            RollupGranularity::Minute.bucket_start(gradient_types::now()) + TimeDelta::seconds(40);
        let first_minute = RollupGranularity::Minute.bucket_start(now - MINUTE_WINDOW);
        let mut seed = gradient_fixtures::shape::shape().evaluation(EvaluationId::now_v7());
        for seconds in [5, 50] {
            seed = seed.eval_assignment().assignment_option(move |a| {
                a.kind = DispatchedJobKind::Compute;
                a.job_id = Some(a.id.to_string());
                a.dispatched_at = first_minute + TimeDelta::seconds(seconds);
                a.ready_at = Some(first_minute);
            });
        }
        let db = seed.into_database().await;
        let (ctx, _) = crate::test_ctx::ctx(db.connection()).await;

        run_rollup(&ctx, now).await.expect("the rollup runs");

        assert_eq!(
            minute_rows(&db, metric::DISPATCH_WAIT_MS).await,
            [(first_minute, 2, 55_000.0)]
        );
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }

    #[tokio::test]
    async fn a_run_after_a_pause_fills_the_gap_day_by_day_up_to_the_coarser_rows() {
        use gradient_types::EvaluationId;

        let now = RollupGranularity::Minute.bucket_start(gradient_types::now());
        let missed = now - TimeDelta::hours(30);
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .eval_assignment()
            .assignment_option(move |a| {
                a.kind = DispatchedJobKind::Compute;
                a.job_id = Some(a.id.to_string());
                a.dispatched_at = missed;
                a.ready_at = Some(missed - TimeDelta::seconds(1));
            })
            .into_database()
            .await;
        let (ctx, _) = crate::test_ctx::ctx(db.connection()).await;
        let last_finished = now - TimeDelta::days(3);
        write_aggregated_before(&ctx.worker_db, [(metric::DISPATCH_WAIT_MS, last_finished)])
            .await
            .expect("the progress is written");

        let mut finished = Vec::new();
        for _ in 0..4 {
            run_rollup(&ctx, now).await.expect("the rollup runs");
            finished.push(
                load_aggregated_before(&ctx.worker_db)
                    .await
                    .expect("the progress is read")[metric::DISPATCH_WAIT_MS],
            );
        }

        let window = MINUTE_WINDOW;
        assert_eq!(
            finished,
            [
                last_finished + TimeDelta::days(1) - window,
                last_finished + TimeDelta::days(2) - window * 2,
                last_finished + TimeDelta::days(3) - window * 3,
                now,
            ]
        );
        let mut rows: Vec<_> = db
            .rows::<gradient_entity::metric_rollup::Entity>()
            .await
            .into_iter()
            .map(|row| (row.granularity as i16, row.bucket_start, row.count))
            .collect();
        rows.sort();
        let expected = [
            RollupGranularity::Minute,
            RollupGranularity::Hour,
            RollupGranularity::Day,
            RollupGranularity::Week,
        ]
        .map(|granularity| (granularity as i16, granularity.bucket_start(missed), 1));
        assert_eq!(rows, expected);
        assert!(
            all_rollups_aggregated_through(&ctx.worker_db, now)
                .await
                .expect("the progress is read")
        );
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }

    #[tokio::test]
    async fn a_failed_statement_fails_the_run_and_keeps_its_own_start() {
        let db = TestDatabase::create().await;
        let (ctx, _) = crate::test_ctx::ctx(db.connection()).await;
        db.execute("ALTER TABLE upstream_metric RENAME TO upstream_metric_moved")
            .await;

        let error = run_rollup(&ctx, gradient_types::now())
            .await
            .expect_err("three statements fail")
            .to_string();

        assert!(error.contains(metric::UPSTREAM_LATENCY_MS), "{error}");
        let finished = load_aggregated_before(&ctx.worker_db)
            .await
            .expect("the progress is read");
        assert!(!finished.contains_key(metric::UPSTREAM_LATENCY_MS));
        assert!(finished.contains_key(metric::BUILDS_CREATED));
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }

    #[test]
    fn a_rebuilt_bucket_never_starts_before_the_oldest_complete_source_rows() {
        let at = |text: &str| text.parse::<NaiveDateTime>().expect("a timestamp");
        let now = at("2026-12-24T12:30:00");
        let day = |written: &str, retention| {
            first_rebuild_bucket(
                RollupGranularity::Day,
                TimeDelta::days(2),
                at(written),
                now,
                retention,
            )
        };
        assert_eq!(day("2026-12-24T12:15:00", 400), at("2026-12-22T00:00:00"));
        assert_eq!(day("2026-12-10T12:15:00", 400), at("2026-12-10T00:00:00"));
        assert_eq!(day("2026-12-10T12:15:00", 7), at("2026-12-18T00:00:00"));
        assert_eq!(day("2026-12-10T12:15:00", 0), at("2026-12-10T00:00:00"));
    }

    #[tokio::test]
    async fn test_build_count_counts_each_shared_build_once_for_multiple_evaluations() {
        use gradient_entity::evaluation::EvaluationStatus;
        use gradient_types::EvaluationId;
        use sea_orm::ConnectionTrait;

        const A: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a.drv";
        let first = EvaluationId::now_v7();
        let db = gradient_fixtures::shape::shape()
            .evaluation(first)
            .evaluation_status(EvaluationStatus::Completed)
            .derivation(A)
            .job()
            .shared_build_option(|b| b.created_at = chrono::Utc::now().naive_utc())
            .evaluation(EvaluationId::now_v7())
            .same_task_as(first)
            .derivation(A)
            .job()
            .into_database()
            .await;
        let created = build_counts()
            .into_iter()
            .find(|m| m.name == metric::BUILDS_CREATED)
            .expect("builds created is counted");

        db.connection()
            .execute_unprepared(&build_count_sql(
                &created,
                &last_quarter_hour(),
                ConflictRule::Overwrite,
            ))
            .await
            .expect("the build count rollup runs");

        let counts: Vec<i64> = db
            .rows::<gradient_entity::metric_rollup::Entity>()
            .await
            .into_iter()
            .filter(|row| row.metric == metric::BUILDS_CREATED)
            .map(|row| row.count)
            .collect();
        assert_eq!(counts, [1]);
        db.finish().await;
    }

    #[tokio::test]
    async fn the_statistics_and_the_yearly_summary_do_not_count_sbom_evaluations() {
        use crate::yearly_instance_summary::compute_year_recap_statistics_from_metric_rollups_and_records;
        use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
        use gradient_types::EvaluationId;
        use sea_orm::ConnectionTrait;

        let june = |day: u32| {
            chrono::NaiveDate::from_ymd_opt(2026, 6, day)
                .and_then(|day| day.and_hms_opt(12, 0, 0))
                .expect("a day in june")
        };
        let source = EvaluationId::now_v7();
        let mut seed = gradient_fixtures::shape::shape()
            .evaluation(source)
            .evaluation_status(EvaluationStatus::Completed)
            .evaluation_option(|e| e.finished_at = Some(june(2)));
        for status in [EvaluationStatus::Completed, EvaluationStatus::Failed] {
            seed = seed
                .evaluation(EvaluationId::now_v7())
                .same_task_as(source)
                .evaluation_kind(EvaluationKind::Sbom)
                .evaluation_status(status)
                .evaluation_option(|e| e.finished_at = Some(june(2)));
        }
        let db = seed.into_database().await;
        let conn = db.connection();
        let range = SourceRange {
            start: june(1),
            end: Some(june(3)),
        };

        for m in eval_counts() {
            conn.execute_unprepared(&eval_count_sql(&m, &range, ConflictRule::Overwrite))
                .await
                .expect("the evaluation count rollup runs");
        }
        conn.execute_unprepared(&cascade_sql(
            RollupGranularity::Day,
            RollupGranularity::Minute,
            &range,
        ))
        .await
        .expect("the days are summed up");

        assert_eq!(
            minute_rows(&db, metric::EVALS_COMPLETED).await,
            [(june(2), 1, 0.0)]
        );
        assert_eq!(minute_rows(&db, metric::EVALS_FAILED).await, []);
        let (year, _) = compute_year_recap_statistics_from_metric_rollups_and_records(&conn, 2026)
            .await
            .expect("the yearly summary");
        assert_eq!(year.totals.evaluations, 1);
        db.finish().await;
    }

    #[tokio::test]
    async fn test_exec_count_rollup_counts_each_finished_exec_job_once_by_final_status() {
        use gradient_entity::exec_job;
        use gradient_entity::ids::ExecJobId;
        use gradient_types::EvaluationId;

        let evaluation = EvaluationId::now_v7();
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation)
            .derivation("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a.drv")
            .entry_point("pkg.a")
            .into_database()
            .await;
        let conn = db.connection();
        let point = db
            .entry_point(evaluation, "pkg.a")
            .await
            .expect("the entry point");
        let now = gradient_types::now();
        let statuses = [
            ExecJobStatus::Completed,
            ExecJobStatus::Completed,
            ExecJobStatus::Failed,
            ExecJobStatus::Aborted,
            ExecJobStatus::Queued,
        ];
        for (node_index, status) in (0_i16..).zip(statuses) {
            crate::rows::insert::<exec_job::Entity, _>(
                &conn,
                exec_job::Model {
                    id: ExecJobId::now_v7(),
                    evaluation,
                    entry_point: point.id,
                    program_derivation: point.derivation,
                    requirement: serde_json::json!({}),
                    spec: serde_json::json!({}),
                    status,
                    created_at: now,
                    finished_at: status.is_terminal().then_some(now),
                    node_index,
                    ..Default::default()
                },
            )
            .await
            .expect("the exec job is written");
        }

        for m in FINISHED_EXEC_JOB_ROLLUP_METRICS {
            conn.execute_unprepared(&build_recent_exec_job_status_count_rollup_sql(
                m,
                &last_quarter_hour(),
            ))
            .await
            .expect("the exec count rollup runs");
        }

        let mut counts: Vec<_> = db
            .rows::<gradient_entity::metric_rollup::Entity>()
            .await
            .into_iter()
            .map(|row| (row.metric, row.count))
            .collect();
        counts.sort();
        assert_eq!(
            counts,
            [
                (metric::EXEC_COMPLETED.to_owned(), 2),
                (metric::EXEC_FAILED.to_owned(), 1)
            ]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn test_worker_time_rollup_ignores_intervals_longer_than_allowed_sample_gap_and_starts_at_whole_minute()
     {
        use chrono::{Duration as ChronoDuration, DurationRound, Timelike};
        use gradient_entity::worker_sample;
        use gradient_types::WorkerSampleId;
        use sea_orm::{ActiveModelTrait, IntoActiveModel};

        if chrono::Utc::now().second() >= 50 {
            tokio::time::sleep(Duration::from_secs(11)).await;
        }
        let window_start = (gradient_types::now() - ChronoDuration::minutes(15))
            .duration_trunc(ChronoDuration::minutes(1))
            .expect("a minute truncates");
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        for offset_secs in [-60, 30, 630] {
            worker_sample::Model {
                id: WorkerSampleId::now_v7(),
                worker_id: "w1".into(),
                at: window_start + ChronoDuration::seconds(offset_secs),
                cpu_usage_pct: Some(10.0),
                assigned_jobs: 1,
                max_concurrent_builds: 4,
                capabilities: serde_json::json!({}),
                ..Default::default()
            }
            .into_active_model()
            .insert(&conn)
            .await
            .expect("the sample is written");
        }

        for m in WORKER_TIME_ROLLUP_METRICS {
            conn.execute_unprepared(&build_worker_time_metric_rollup_sql(
                m,
                &last_quarter_hour(),
                120,
            ))
            .await
            .expect("the worker time rollup runs");
        }

        let rows: Vec<_> = db
            .rows::<gradient_entity::metric_rollup::Entity>()
            .await
            .into_iter()
            .map(|row| (row.metric, row.bucket_start, row.count, row.sum))
            .collect();
        assert_eq!(
            rows,
            [(
                metric::WORKER_ASSIGNED_JOB_TIME_MS.to_owned(),
                window_start,
                1,
                90_000.0
            )]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn phase_durations_write_compute_and_exec_series() {
        use gradient_types::EvaluationId;

        let phase = JobPhase::ALL[0];
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .eval_assignment()
            .assignment_option(|a| {
                a.kind = DispatchedJobKind::Compute;
                a.job_id = Some(format!("{BUILD_KEY_PREFIX}{}", a.id));
            })
            .phase(phase.as_i16(), 0, 100)
            .eval_assignment()
            .assignment_option(|a| {
                a.kind = DispatchedJobKind::Compute;
                a.job_id = Some(format!("{SBOM_OUTPUTS_KEY_PREFIX}{}", a.id));
            })
            .phase(phase.as_i16(), 0, 200)
            .eval_assignment()
            .assignment_option(|a| {
                a.kind = DispatchedJobKind::Exec;
                a.job_id = Some(a.id.to_string());
            })
            .phase(phase.as_i16(), 0, 300)
            .eval_assignment()
            .assignment_option(|a| {
                a.kind = DispatchedJobKind::Exec;
                a.job_id = Some(a.id.to_string());
            })
            .phase(phase.as_i16(), 0, 500)
            .into_database()
            .await;
        let conn = db.connection();
        conn.execute_unprepared(
            "UPDATE dispatched_job_phase SET created_at = (now() AT TIME ZONE 'UTC')",
        )
        .await
        .expect("the phases move into the rollup window");

        conn.execute_unprepared(&phase_duration_sql(&last_quarter_hour()))
            .await
            .expect("the phase duration rollup runs");

        let mut rows: Vec<_> = db
            .rows::<gradient_entity::metric_rollup::Entity>()
            .await
            .into_iter()
            .map(|row| (row.metric, row.count, row.sum))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        let name = phase.as_str();
        assert_eq!(
            rows,
            [
                (format!("phase.compute.{name}.ms"), 2, 300.0),
                (format!("phase.exec.{name}.ms"), 2, 800.0),
            ]
        );
        db.finish().await;
    }
    #[tokio::test]
    async fn dispatch_wait_measures_each_dispatch_from_its_own_readiness() {
        use chrono::Duration as ChronoDuration;
        use gradient_types::EvaluationId;

        let at = gradient_types::now();
        let build = |wait: Option<i64>| {
            move |a: &mut gradient_entity::dispatched_job::Model| {
                a.kind = DispatchedJobKind::Compute;
                a.job_id = Some(format!("{BUILD_KEY_PREFIX}{}", a.id));
                a.dispatched_at = at;
                a.ready_at = wait.map(|ms| at - ChronoDuration::milliseconds(ms));
            }
        };
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .eval_assignment()
            .assignment_option(build(Some(1000)))
            .eval_assignment()
            .assignment_option(build(Some(3000)))
            .eval_assignment()
            .assignment_option(|a| {
                build(Some(9000))(a);
                a.job_id = Some(format!("{SBOM_OUTPUTS_KEY_PREFIX}{}", a.id));
            })
            .eval_assignment()
            .assignment_option(build(None))
            .into_database()
            .await;

        db.connection()
            .execute_unprepared(&dispatch_wait_sql(&last_quarter_hour()))
            .await
            .expect("the dispatch wait rollup runs");

        let rows: Vec<_> = db
            .rows::<gradient_entity::metric_rollup::Entity>()
            .await
            .into_iter()
            .map(|row| (row.metric, row.count, row.sum, row.min, row.max))
            .collect();
        db.finish().await;
        assert_eq!(
            rows,
            [("dispatch.wait_ms".to_owned(), 2, 4000.0, 1000.0, 3000.0)]
        );
    }

    #[tokio::test]
    async fn rollup_cascade_rebuilds_coarser_buckets_and_refreshes_newest_scope_on_rerun() {
        use gradient_entity::metric_rollup;

        let db = TestDatabase::create().await;
        let conn = db.connection();
        let hour_start = "date_trunc('hour', (now() AT TIME ZONE 'UTC') - interval '3 hours')";
        let minute_row = |offset: &str, scope: &str| {
            format!(
                "INSERT INTO metric_rollup (id, metric, granularity, bucket_start, scope, \
                 scope_hash, count, sum, min, max, sum_sq) \
                 VALUES (uuidv7(), 'test.metric', 0, {hour_start} + interval '{offset}', \
                 '{scope}'::jsonb, 1, 2, 10, 1, 4, 0)"
            )
        };
        for sql in [
            minute_row("0 minutes", r#"{"v":"old"}"#),
            minute_row("30 minutes", r#"{"v":"new"}"#),
            minute_row("-1 minutes", r#"{"v":"outside"}"#),
        ] {
            db.execute(&sql).await;
        }
        let cascade = cascade_sql(
            RollupGranularity::Hour,
            RollupGranularity::Minute,
            &SourceRange {
                start: RollupGranularity::Hour
                    .bucket_start(gradient_types::now() - TimeDelta::hours(3)),
                end: None,
            },
        );
        let hours = || async {
            db.rows::<metric_rollup::Entity>()
                .await
                .into_iter()
                .filter(|row| row.granularity == RollupGranularity::Hour)
                .map(|row| (row.count, row.sum, row.scope))
                .collect::<Vec<_>>()
        };

        conn.execute_unprepared(&cascade)
            .await
            .expect("the cascade runs");
        let first = hours().await;
        db.execute(&format!(
            "UPDATE metric_rollup SET scope = '{{\"v\":\"newer\"}}' \
             WHERE granularity = 0 AND bucket_start = {hour_start} + interval '30 minutes'"
        ))
        .await;
        conn.execute_unprepared(&cascade)
            .await
            .expect("the cascade reruns");
        let second = hours().await;

        db.finish().await;
        assert_eq!(first, [(4, 20.0, serde_json::json!({"v": "new"}))]);
        assert_eq!(second, [(4, 20.0, serde_json::json!({"v": "newer"}))]);
    }

    #[tokio::test]
    async fn build_rollups_uses_task_project_latest_finished_attempts_and_refreshes_stale_scope() {
        use gradient_entity::build::BuildStatus;
        use gradient_entity::build_attempt::AttemptOutcome;
        use gradient_entity::ids::BuildAttemptId;
        use gradient_types::EvaluationId;

        const DONE: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-done.drv";
        const UNSTARTED: &str = "/nix/store/0c7kxbq0fdq6pnxpzhg5yvbbrylx4v3f-unstarted.drv";
        const OLD: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-old.drv";
        let now = gradient_types::now();
        let (mine, other) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let completed = move |b: &mut gradient_entity::derivation_build::Model, created| {
            b.status = BuildStatus::Completed;
            b.created_at = created;
            b.updated_at = created;
        };
        let db = gradient_fixtures::shape::shape()
            .evaluation(mine)
            .derivation(DONE)
            .job()
            .shared_build_option(|b| completed(b, now))
            .attempt(AttemptOutcome::Built, None)
            .attempt(AttemptOutcome::Built, None)
            .derivation(UNSTARTED)
            .job()
            .shared_build_option(|b| completed(b, now))
            .attempt(AttemptOutcome::Built, None)
            .derivation(OLD)
            .job()
            .shared_build_option(|b| completed(b, now - chrono::Duration::minutes(30)))
            .attempt(AttemptOutcome::Built, None)
            .evaluation(other)
            .derivation(DONE)
            .job()
            .evaluation(EvaluationId::now_v7())
            .same_task_as(mine)
            .evaluation_status(gradient_entity::evaluation::EvaluationStatus::Completed)
            .derivation(DONE)
            .job()
            .into_database()
            .await;
        let place = |id: BuildAttemptId, minutes_ago: i64, seconds: Option<i64>| {
            let started = seconds
                .map(|s| {
                    format!("(now() AT TIME ZONE 'UTC') - interval '{minutes_ago} minutes' - interval '{s} seconds'")
                })
                .unwrap_or_else(|| "NULL".into());
            format!(
                "UPDATE build_attempt SET \
                 build_finished_at = (now() AT TIME ZONE 'UTC') - interval '{minutes_ago} minutes', \
                 build_started_at = {started} WHERE id = '{}'",
                id.into_inner()
            )
        };
        let retried = db.attempts(DONE).await;
        for (attempt, minutes_ago, seconds) in [
            (retried[0].id, 5, Some(10)),
            (retried[1].id, 2, Some(30)),
            (db.attempts(UNSTARTED).await[0].id, 1, None),
            (db.attempts(OLD).await[0].id, 20, Some(30)),
        ] {
            db.execute(&place(attempt, minutes_ago, seconds)).await;
        }
        let conn = db.connection();
        let run_all = || async {
            for m in build_counts() {
                conn.execute_unprepared(&build_count_sql(
                    &m,
                    &last_quarter_hour(),
                    ConflictRule::Overwrite,
                ))
                .await
                .expect("the build count runs");
            }
            conn.execute_unprepared(&dependency_wait_sql(&last_quarter_hour(), None))
                .await
                .expect("the dependency wait runs");
            conn.execute_unprepared(&build_duration_attempt_sql(&last_quarter_hour(), None))
                .await
                .expect("the attempt duration runs");
        };
        let rows = || async { db.rows::<gradient_entity::metric_rollup::Entity>().await };
        let (mine_project, other_project) = (
            db.project_of(mine).await.to_string(),
            db.project_of(other).await.to_string(),
        );

        run_all().await;
        let first = rows().await;
        db.execute("UPDATE metric_rollup SET scope = '{\"stale\":true}'")
            .await;
        run_all().await;
        let second = rows().await;

        db.finish().await;
        let summarize = |rows: &[gradient_entity::metric_rollup::Model], metric: &str| {
            let mut found: Vec<_> = rows
                .iter()
                .filter(|row| row.metric == metric)
                .map(|row| {
                    (
                        row.scope["project"].as_str().unwrap_or_default().to_owned(),
                        row.count,
                        row.sum,
                    )
                })
                .collect();
            found.sort_by(|a, b| a.partial_cmp(b).expect("ordered"));
            found
        };
        let mut durations = vec![
            (mine_project.clone(), 1, 30_000.0),
            (other_project.clone(), 1, 30_000.0),
        ];
        durations.sort_by(|a, b| a.partial_cmp(b).expect("ordered"));
        let mut created = vec![(mine_project, 2, 0.0), (other_project, 1, 0.0)];
        created.sort_by(|a, b| a.partial_cmp(b).expect("ordered"));
        assert_eq!(summarize(&first, metric::BUILDS_DURATION_MS), durations);
        assert_eq!(summarize(&first, metric::BUILDS_CREATED), created);
        assert!(
            second.iter().all(|row| row.scope.get("project").is_some()),
            "{second:?}"
        );
        assert_eq!(first.len(), second.len());
    }

    #[tokio::test]
    async fn every_job_phase_reported_by_workers_gets_own_rollup_series_row() {
        use gradient_types::EvaluationId;

        let mut seed = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .eval_assignment()
            .assignment_option(|a| {
                a.kind = DispatchedJobKind::Compute;
                a.job_id = Some(format!("{BUILD_KEY_PREFIX}{}", a.id));
            });
        for phase in JobPhase::ALL {
            seed = seed.phase(phase.as_i16(), 0, 100);
        }
        let db = seed.into_database().await;
        db.execute("UPDATE dispatched_job_phase SET created_at = (now() AT TIME ZONE 'UTC')")
            .await;

        db.connection()
            .execute_unprepared(&phase_duration_sql(&last_quarter_hour()))
            .await
            .expect("the phase duration rollup runs");

        let mut names: Vec<_> = db
            .rows::<gradient_entity::metric_rollup::Entity>()
            .await
            .into_iter()
            .map(|row| row.metric)
            .collect();
        names.sort();
        db.finish().await;
        let mut expected: Vec<_> = JobPhase::ALL
            .iter()
            .map(|p| format!("phase.compute.{}.ms", p.as_str()))
            .collect();
        expected.sort();
        assert_eq!(names, expected);
    }
}
