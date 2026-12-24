/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::authorization::MaybeUser;
use crate::endpoints::metrics::{
    HttpRouteStat, ProcessStat, collect, http_snapshot, process_snapshot,
};
use crate::error::{WebError, WebResult, require_superuser};
use crate::extractors::Query;
use crate::helpers::ok_json;
use crate::metrics_scope::MetricsScope;
use crate::permissions::Permission;
use axum::extract::State;
use axum::{Extension, Json};
use gradient_core::ServerState;
use gradient_db::metrics::worker_load::{self, LoadHours};
use gradient_db::metrics::worker_samples::{self, WorkerNet};
use gradient_db::metrics::{build_times, series};
use gradient_scheduler::Scheduler;
use gradient_types::*;
use gradient_util::telemetry::metric;
use sea_orm::ConnectionTrait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct WindowParams {
    pub window_hours: Option<i64>,
}

pub(crate) const MAX_BOARD_STATISTICS_LOOKBACK_DAYS: i64 = 90;

pub(crate) fn bounded_window_hours_from_requested(
    requested: Option<i64>,
    default_window_hours: i64,
) -> i64 {
    requested
        .unwrap_or(default_window_hours)
        .clamp(1, 24 * MAX_BOARD_STATISTICS_LOOKBACK_DAYS)
}

pub(crate) fn window_clause(p: &WindowParams) -> i64 {
    bounded_window_hours_from_requested(p.window_hours, 24)
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct SeriesPoint {
    pub bucket_start: String,
    pub count: i64,
    pub sum: f64,
}

impl From<series::BucketTotal> for SeriesPoint {
    fn from(total: series::BucketTotal) -> Self {
        Self {
            bucket_start: total.bucket_start.and_utc().to_rfc3339(),
            count: total.count,
            sum: total.sum,
        }
    }
}

pub(crate) async fn infra_series(
    db: &impl ConnectionTrait,
    metric: &str,
    window_hours: i64,
) -> WebResult<Vec<SeriesPoint>> {
    let rows = series::hourly_totals(db, metric, window_hours).await?;

    Ok(rows.into_iter().map(SeriesPoint::from).collect())
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct BoardNetworkStats {
    pub nar_egress: Vec<SeriesPoint>,
    pub workers: Vec<WorkerNet>,
    pub http: Vec<HttpRouteStat>,
}

#[utoipa::path(
    get,
    path = "/board/network",
    operation_id = "getBoardNetwork",
    tag = "board",
    summary = "Network & API statistics",
    description = "NAR egress series, per-worker latest upload, download and disk speeds with the worker's `worker_name` (project-scoped), and per-route HTTP latency/throughput (superuser-only).",
    params(WindowParams),
    responses((status = OK, description = "Network statistics", body = BoardNetworkStats), WebError)
)]
pub async fn get_board_network(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Query(params): Query<WindowParams>,
) -> WebResult<Json<BaseResponse<BoardNetworkStats>>> {
    let scope = MetricsScope::resolve_listed_projects(
        &state.web_db,
        &maybe_user,
        state.config.server.public_listing,
    )
    .await?;
    let window = window_clause(&params);
    let nar_egress = if scope.can_see_all_project_counts() {
        infra_series(&state.web_db, metric::CACHE_BYTES_SENT, window).await?
    } else {
        vec![]
    };

    let project_filter = scope.restrict_to_member_projects().project_in_list();
    let workers = match &project_filter {
        Some(list) if list.is_empty() => vec![],
        _ => worker_samples::latest_speeds(&state.web_db, project_filter.as_deref()).await?,
    };

    let http = if scope.is_all() {
        http_snapshot()
    } else {
        vec![]
    };
    Ok(ok_json(BoardNetworkStats {
        nar_egress,
        workers,
        http,
    }))
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct BoardFleetPoint {
    pub bucket_start: String,
    pub connected: i64,
    pub draining: i64,
    pub eval: i64,
    pub network: i64,
    pub build: i64,
}

impl From<worker_samples::FleetCount> for BoardFleetPoint {
    fn from(fleet: worker_samples::FleetCount) -> Self {
        Self {
            bucket_start: fleet.hour.and_utc().to_rfc3339(),
            connected: fleet.connected,
            draining: fleet.draining,
            eval: fleet.eval,
            network: fleet.network,
            build: fleet.build,
        }
    }
}

#[utoipa::path(
    get,
    path = "/board/fleet",
    operation_id = "getBoardFleet",
    tag = "board",
    summary = "Worker fleet time-series",
    description = "Hourly connected / draining / by-capability worker counts derived from worker samples, scoped to the caller's projects.",
    params(WindowParams),
    responses((status = OK, description = "Fleet time-series", body = Vec<BoardFleetPoint>), WebError)
)]
pub async fn get_board_fleet(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Query(params): Query<WindowParams>,
) -> WebResult<Json<BaseResponse<Vec<BoardFleetPoint>>>> {
    let scope = MetricsScope::resolve_listed_projects(
        &state.web_db,
        &maybe_user,
        state.config.server.public_listing,
    )
    .await?;
    let window = window_clause(&params);

    let project_filter = scope.project_in_list();
    if let Some(list) = &project_filter
        && list.is_empty()
    {
        return Ok(ok_json(vec![]));
    }

    let out = worker_samples::fleet_per_hour(&state.web_db, window, project_filter.as_deref())
        .await?
        .into_iter()
        .map(BoardFleetPoint::from)
        .collect();

    Ok(ok_json(out))
}

#[derive(Serialize, Debug, PartialEq, utoipa::ToSchema)]
pub struct AverageLoadBucket {
    pub key: String,
    pub in_flight: f64,
    pub capacity: f64,
    pub workers: i64,
}

#[derive(Serialize, Debug, Default, PartialEq, utoipa::ToSchema)]
pub struct WorkerLoadAverage {
    pub by_capability: Vec<AverageLoadBucket>,
    pub by_architecture: Vec<AverageLoadBucket>,
}

fn average_load(
    busy: Vec<LoadHours>,
    capacity: Vec<LoadHours>,
    window_hours: i64,
) -> WorkerLoadAverage {
    let mut acc: std::collections::BTreeMap<(String, String), (f64, f64, i64)> = Default::default();
    for (row, is_busy) in busy
        .into_iter()
        .map(|r| (r, true))
        .chain(capacity.into_iter().map(|r| (r, false)))
    {
        let entry = acc.entry((row.dimension, row.key)).or_default();
        if is_busy {
            entry.0 += row.hours;
        } else {
            entry.1 += row.hours;
            entry.2 = row.workers;
        }
    }
    let hours = window_hours as f64;
    let bucket = |key: String, (busy, capacity, workers): (f64, f64, i64)| AverageLoadBucket {
        key,
        in_flight: busy / hours,
        capacity: capacity / hours,
        workers,
    };
    let by_capability = ["eval", "network", "build", "exec"]
        .into_iter()
        .map(|k| {
            let totals = acc
                .get(&("capability".into(), k.into()))
                .copied()
                .unwrap_or_default();
            bucket(k.into(), totals)
        })
        .collect();
    let by_architecture = acc
        .into_iter()
        .filter(|((dimension, _), _)| dimension == "architecture")
        .map(|((_, key), totals)| bucket(key, totals))
        .collect();
    WorkerLoadAverage {
        by_capability,
        by_architecture,
    }
}

#[utoipa::path(
    get,
    path = "/board/workers/load/average",
    operation_id = "getBoardWorkerLoadAverage",
    tag = "board",
    summary = "Average fleet load by capability and architecture",
    description = "Capabilities (eval/network/build/exec) and architectures each get an average load over the whole window. `in_flight` is the average number of in-flight jobs, based on the dispatch time of jobs. `capacity` is the average of total slots on the worker that processed the job. Worker samples give that total. Busy rate (%) = in_flight / capacity. Metrics cover the caller's project.",
    params(WindowParams),
    responses((status = OK, description = "Average fleet load", body = WorkerLoadAverage), WebError)
)]
pub async fn get_board_worker_load_average(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Query(params): Query<WindowParams>,
) -> WebResult<Json<BaseResponse<WorkerLoadAverage>>> {
    let scope = MetricsScope::resolve_listed_projects(
        &state.web_db,
        &maybe_user,
        state.config.server.public_listing,
    )
    .await?;
    let window = window_clause(&params);

    let project_filter = scope.project_in_list();
    if let Some(list) = &project_filter
        && list.is_empty()
    {
        return Ok(ok_json(WorkerLoadAverage::default()));
    }

    let filter = project_filter.as_deref();
    let busy = worker_load::busy_hours(&state.web_db, window, filter).await?;
    let capacity = worker_load::capacity_hours(&state.web_db, window, filter).await?;
    Ok(ok_json(average_load(busy, capacity, window)))
}

const DURATION_BANDS: &[&str] = &[
    "<10s", "10-30s", "30-60s", "1-3m", "3-10m", "10-30m", ">30m",
];

#[derive(Serialize, utoipa::ToSchema)]
pub struct HeatmapBand {
    pub band: &'static str,
    pub counts: Vec<i64>,
}

#[derive(Serialize, Default, utoipa::ToSchema)]
pub struct DurationsHeatmap {
    pub times: Vec<String>,
    pub bands: Vec<HeatmapBand>,
}

#[utoipa::path(
    get,
    path = "/board/durations/heatmap",
    operation_id = "getBoardDurationsHeatmap",
    tag = "board",
    summary = "Build-duration heatmap",
    description = "2D build-duration distribution (duration band × hour) computed on demand from builds, scoped to the caller's projects.",
    params(WindowParams),
    responses((status = OK, description = "Duration heatmap", body = DurationsHeatmap), WebError)
)]
pub async fn get_board_durations_heatmap(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Query(params): Query<WindowParams>,
) -> WebResult<Json<BaseResponse<DurationsHeatmap>>> {
    let scope = MetricsScope::resolve_listed_projects(
        &state.web_db,
        &maybe_user,
        state.config.server.public_listing,
    )
    .await?;
    let window = window_clause(&params);

    let project_filter = scope.project_in_list();
    if let Some(list) = &project_filter
        && list.is_empty()
    {
        return Ok(ok_json(DurationsHeatmap::default()));
    }

    let rows =
        build_times::durations_per_hour(&state.web_db, window, project_filter.as_deref()).await?;

    let mut times: Vec<chrono::NaiveDateTime> = Vec::new();
    let mut cells: Vec<(chrono::NaiveDateTime, usize, i64)> = Vec::new();
    for r in &rows {
        let t = r.hour;
        let band = (r.band as usize).min(DURATION_BANDS.len() - 1);
        let c = r.count;
        if !times.contains(&t) {
            times.push(t);
        }

        cells.push((t, band, c));
    }

    let bands = DURATION_BANDS
        .iter()
        .enumerate()
        .map(|(bi, label)| {
            let counts = times
                .iter()
                .map(|t| {
                    cells
                        .iter()
                        .find(|(ct, cb, _)| ct == t && *cb == bi)
                        .map(|(_, _, c)| *c)
                        .unwrap_or(0)
                })
                .collect();

            HeatmapBand {
                band: label,
                counts,
            }
        })
        .collect();

    Ok(ok_json(DurationsHeatmap {
        times: times
            .into_iter()
            .map(|t| t.and_utc().to_rfc3339())
            .collect(),
        bands,
    }))
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct SupervisedLoop {
    pub name: String,
    pub restarts: u32,
    pub pass_errors: u64,
    pub pass_timeouts: u64,
    pub last_ok_seconds_ago: Option<f64>,
    pub last_error: Option<String>,
}

fn loops_view(
    rows: Vec<(&'static str, gradient_util::supervision::LoopHealth)>,
    now: std::time::Instant,
) -> Vec<SupervisedLoop> {
    rows.into_iter()
        .map(|(name, h)| SupervisedLoop {
            name: name.to_string(),
            restarts: h.restarts,
            pass_errors: h.pass_errors,
            pass_timeouts: h.pass_timeouts,
            last_ok_seconds_ago: h.last_ok_at.map(|t| now.duration_since(t).as_secs_f64()),
            last_error: h.last_error,
        })
        .collect()
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct BoardHealth {
    pub version: String,
    pub uptime_seconds: f64,
    pub workers_connected: i64,
    pub jobs_pending: i64,
    pub jobs_active: i64,
    pub cache_bytes: i64,
    pub cache_packages: i64,
    pub process: ProcessStat,
    pub http: Vec<HttpRouteStat>,
    pub rollup_lag_seconds: Option<f64>,
    pub latest_rollup_bucket: Option<String>,
    pub draining: bool,
    pub supervised: Vec<SupervisedLoop>,
    pub proto_sessions: usize,
    /// A rising `failed_deliveries` points at a Git host or mail host that is down, not at a
    /// backlog. Those rows stay dead letters until an operator acts.
    pub pending_deliveries: i64,
    pub failed_deliveries: i64,
    pub hot_nar_cache: HotNarCacheHealth,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct HotNarCacheHealth {
    pub entries: u64,
    pub bytes: u64,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

impl From<gradient_storage::HotNarStats> for HotNarCacheHealth {
    fn from(s: gradient_storage::HotNarStats) -> Self {
        Self {
            entries: s.entries,
            bytes: s.bytes,
            hits: s.hits,
            misses: s.misses,
            evictions: s.evictions,
        }
    }
}

#[utoipa::path(
    get,
    path = "/board/health",
    operation_id = "getBoardHealth",
    tag = "board",
    summary = "System health (superuser)",
    description = "Process/runtime snapshot, pipeline rollup lag, HTTP route stats, and the instance `draining` flag. Superuser only.",
    responses((status = OK, description = "System health", body = BoardHealth), WebError)
)]
pub async fn get_board_health(
    State(state): State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Extension(limiter): Extension<Arc<gradient_wire::ProtoLimiter>>,
) -> WebResult<Json<BaseResponse<BoardHealth>>> {
    require_superuser(&user, Permission::ReadSuperuser)?;
    let obs = collect(
        &state.web_db,
        &state.memory.observed_counts,
        state.started_at,
        &state.memory.upload_admission,
        &scheduler,
    )
    .await?;

    let latest = series::latest_minute_bucket(&state.web_db).await?;

    let rollup_lag_seconds = latest.map(|t| (now() - t).num_milliseconds() as f64 / 1000.0);
    let (pending_deliveries, failed_deliveries) =
        gradient_db::deliveries::pending::pending_counts(&state.web_db).await?;

    Ok(ok_json(BoardHealth {
        version: obs.version,
        uptime_seconds: obs.uptime_seconds,
        workers_connected: obs.workers_connected,
        jobs_pending: obs.jobs_pending,
        jobs_active: obs.jobs_active,
        cache_bytes: obs.cache_bytes,
        cache_packages: obs.cache_packages,
        process: process_snapshot(),
        http: http_snapshot(),
        rollup_lag_seconds,
        latest_rollup_bucket: latest.map(|t| t.and_utc().to_rfc3339()),
        draining: scheduler.draining.is_draining().await,
        supervised: loops_view(scheduler.loop_health(), std::time::Instant::now()),
        proto_sessions: limiter.in_use(),
        pending_deliveries,
        failed_deliveries,
        hot_nar_cache: state.nar_storage.hot().stats().into(),
    }))
}

#[cfg(test)]
mod tests {
    #[test]
    fn loops_view_reports_age_of_last_ok_pass() {
        use gradient_util::supervision::LoopHealth;
        let now = std::time::Instant::now();
        let rows = vec![(
            "build-dispatch",
            LoopHealth {
                restarts: 1,
                pass_errors: 2,
                pass_timeouts: 0,
                last_ok_at: Some(now - std::time::Duration::from_secs(5)),
                last_error: Some("boom".into()),
            },
        )];
        let view = super::loops_view(rows, now);
        assert_eq!(view.len(), 1);
        assert_eq!(view[0].name, "build-dispatch");
        assert_eq!(view[0].restarts, 1);
        assert_eq!(view[0].last_ok_seconds_ago, Some(5.0));
        assert_eq!(view[0].last_error.as_deref(), Some("boom"));
    }

    #[test]
    fn average_load_divides_job_and_slot_hours_by_the_window() {
        use gradient_db::metrics::worker_load::LoadHours;
        let row = |dimension: &str, key: &str, hours: f64, workers: i64| LoadHours {
            dimension: dimension.into(),
            key: key.into(),
            hours,
            workers,
        };
        let busy = vec![
            row("capability", "build", 12.0, 2),
            row("architecture", "aarch64-linux", 6.0, 1),
        ];
        let capacity = vec![
            row("capability", "build", 48.0, 2),
            row("capability", "eval", 24.0, 1),
            row("architecture", "aarch64-linux", 24.0, 1),
            row("architecture", "x86_64-linux", 24.0, 1),
        ];
        let load = super::average_load(busy, capacity, 24);

        let keys: Vec<_> = load.by_capability.iter().map(|b| b.key.as_str()).collect();
        assert_eq!(keys, ["eval", "network", "build", "exec"]);
        let build = &load.by_capability[2];
        assert_eq!(
            (build.in_flight, build.capacity, build.workers),
            (0.5, 2.0, 2)
        );
        let network = &load.by_capability[1];
        assert_eq!((network.in_flight, network.capacity), (0.0, 0.0));

        let arch: Vec<_> = load
            .by_architecture
            .iter()
            .map(|b| (b.key.as_str(), b.in_flight, b.capacity))
            .collect();
        assert_eq!(
            arch,
            [("aarch64-linux", 0.25, 1.0), ("x86_64-linux", 0.0, 1.0)]
        );
    }
}
