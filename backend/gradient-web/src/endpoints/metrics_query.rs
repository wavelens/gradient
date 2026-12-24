/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::authorization::MaybeUser;
use crate::error::{WebError, WebResult};
use crate::extractors::Query;
use crate::helpers::ok_json;
use crate::metrics_scope::MetricsScope;
use crate::refusal::{Refusal, RefusalStatus};
use crate::resource::Resource;
use axum::extract::State;
use axum::{Extension, Json};
use chrono::NaiveDateTime;
use gradient_core::ServerState;
use gradient_entity::metric_rollup::RollupGranularity;
use gradient_types::*;
use gradient_util::telemetry::metric;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

#[derive(Serialize, utoipa::ToSchema)]
pub struct MetricMeta {
    pub key: &'static str,
    pub kind: &'static str,
    pub unit: &'static str,
    pub dimensions: &'static [&'static str],
}

const MAX_QUERY_BUCKETS: i32 = 2000;

#[derive(Debug, PartialEq, thiserror::Error)]
pub(crate) enum MetricsQueryRefusal {
    #[error("Invalid `{parameter}` time. Use RFC 3339, for example 2026-01-31T12:00:00Z.")]
    InvalidTime { parameter: &'static str },
    #[error(
        "The time range is too long. A single request can return at most {MAX_QUERY_BUCKETS} time buckets. Use a shorter range or a larger granularity."
    )]
    RangeTooLong,
}

impl Refusal for MetricsQueryRefusal {
    fn status(&self) -> RefusalStatus {
        RefusalStatus::BadRequest
    }
}

const CATALOG: &[MetricMeta] = &[
    MetricMeta {
        key: metric::BUILDS_CREATED,
        kind: "counter",
        unit: "builds",
        dimensions: &["project"],
    },
    MetricMeta {
        key: metric::BUILDS_DISPATCHED,
        kind: "counter",
        unit: "builds",
        dimensions: &["project"],
    },
    MetricMeta {
        key: metric::BUILDS_COMPLETED,
        kind: "counter",
        unit: "builds",
        dimensions: &["project"],
    },
    MetricMeta {
        key: metric::BUILDS_SUBSTITUTED,
        kind: "counter",
        unit: "builds",
        dimensions: &["project"],
    },
    MetricMeta {
        key: metric::BUILDS_FAILED,
        kind: "counter",
        unit: "builds",
        dimensions: &["project"],
    },
    MetricMeta {
        key: metric::EVALS_COMPLETED,
        kind: "counter",
        unit: "evals",
        dimensions: &["project"],
    },
    MetricMeta {
        key: metric::EVALS_FAILED,
        kind: "counter",
        unit: "evals",
        dimensions: &["project"],
    },
    MetricMeta {
        key: metric::BUILDS_DURATION_MS,
        kind: "histogram",
        unit: "ms",
        dimensions: &["project"],
    },
    MetricMeta {
        key: metric::DISPATCH_WAIT_MS,
        kind: "histogram",
        unit: "ms",
        dimensions: &["project"],
    },
    MetricMeta {
        key: metric::DEPS_WAIT_MS,
        kind: "histogram",
        unit: "ms",
        dimensions: &["project"],
    },
];

#[utoipa::path(
    get,
    path = "/metrics/catalog",
    operation_id = "getMetricsCatalog",
    tag = "board",
    summary = "Metric catalog",
    description = "Lists the queryable metrics with their kind, unit, and dimensions.",
    responses((status = OK, description = "Catalog of available metrics", body = Vec<MetricMeta>), WebError)
)]
pub async fn get_metrics_catalog() -> WebResult<Json<BaseResponse<Vec<&'static MetricMeta>>>> {
    Ok(ok_json(CATALOG.iter().collect()))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct MetricQueryParams {
    pub metric: String,
    pub granularity: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub project: Option<Uuid>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct MetricPoint {
    pub bucket_start: String,
    pub count: i64,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
    pub avg: f64,
}

impl From<gradient_db::metrics::series::BucketStats> for MetricPoint {
    fn from(stats: gradient_db::metrics::series::BucketStats) -> Self {
        Self {
            bucket_start: stats.bucket_start.and_utc().to_rfc3339(),
            count: stats.count,
            sum: stats.sum,
            min: stats.min,
            max: stats.max,
            avg: if stats.count > 0 {
                stats.sum / stats.count as f64
            } else {
                0.0
            },
        }
    }
}

#[utoipa::path(
    get,
    path = "/metrics/query",
    operation_id = "getMetricsQuery",
    tag = "board",
    summary = "Query a metric time-series",
    description = "Returns time-bucketed points for a metric from `metric_rollup`, masked to\nthe caller's scope (superuser = all projects, member = own + public projects,\nanonymous = public projects). Unknown metrics or out-of-scope projects return 404.\n\n`from` and `to` are RFC 3339 timestamps. The default for `to` is the current time. The default for `from` is 2000 buckets before `to`. A longer range or an unreadable timestamp can return 400.",
    params(MetricQueryParams),
    responses((status = OK, description = "Time-series points", body = Vec<MetricPoint>), WebError)
)]
pub async fn get_metrics_query(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Query(params): Query<MetricQueryParams>,
) -> WebResult<Json<BaseResponse<Vec<MetricPoint>>>> {
    if !CATALOG.iter().any(|m| m.key == params.metric) {
        return Err(WebError::not_found(Resource::Metric));
    }

    let gran = RollupGranularity::from_query_param(params.granularity.as_deref());
    let (from, to) = resolve_time_range(params.from.as_deref(), params.to.as_deref(), gran, now())?;
    let scope = MetricsScope::resolve(&state.web_db, &maybe_user).await?;

    let project_filter: Option<Vec<String>> = match (&scope, params.project) {
        (MetricsScope::All, Some(o)) => Some(vec![o.to_string()]),
        (MetricsScope::All, None) => None,
        (MetricsScope::Projects(projects), Some(o)) => {
            let o = o.to_string();
            if !projects.contains(&o) {
                return Err(WebError::not_found(Resource::Metric));
            }
            Some(format!("'{project}'"))
        }
        None => MetricsScope::resolve_listed_projects(
            &state.web_db,
            &maybe_user,
            state.config.server.public_listing,
        )
        .await?
        .project_in_list(),
    };

    let project_list = project_filter.as_ref().map(|projects| {
        projects
            .iter()
            .map(|o| format!("'{o}'"))
            .collect::<Vec<_>>()
            .join(",")
    });

    let rows = gradient_db::metrics::series::of_projects(
        &state.web_db,
        &params.metric,
        gran,
        project_list.as_deref(),
        Some(from),
        Some(to),
    )
    .await?;

    let points = rows.into_iter().map(MetricPoint::from).collect();

    Ok(ok_json(points))
}

fn resolve_time_range(
    from: Option<&str>,
    to: Option<&str>,
    granularity: RollupGranularity,
    now: NaiveDateTime,
) -> Result<(NaiveDateTime, NaiveDateTime), MetricsQueryRefusal> {
    let to = to.map(|to| parse_ts("to", to)).transpose()?.unwrap_or(now);
    let earliest = to
        .checked_sub_signed(granularity.bucket_length() * MAX_QUERY_BUCKETS)
        .ok_or(MetricsQueryRefusal::InvalidTime { parameter: "to" })?;
    let from = from
        .map(|from| parse_ts("from", from))
        .transpose()?
        .unwrap_or(earliest);
    if from < earliest {
        return Err(MetricsQueryRefusal::RangeTooLong);
    }
    Ok((from, to))
}

fn parse_ts(parameter: &'static str, value: &str) -> Result<NaiveDateTime, MetricsQueryRefusal> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|at| at.naive_utc())
        .or_else(|_| NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S"))
        .map_err(|_| MetricsQueryRefusal::InvalidTime { parameter })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(value: &str) -> NaiveDateTime {
        parse_ts("to", value).expect("valid time")
    }

    #[test]
    fn missing_times_give_the_longest_allowed_range_until_now() {
        let now = at("2026-03-01T12:00:00Z");
        let (from, to) = resolve_time_range(None, None, RollupGranularity::Hour, now).unwrap();
        assert_eq!(to, now);
        assert_eq!(to - from, chrono::TimeDelta::hours(2000));
    }

    #[test]
    fn unreadable_times_and_too_long_ranges_are_refused() {
        let now = at("2026-03-01T12:00:00Z");
        let range = |from, to, granularity| resolve_time_range(from, to, granularity, now);
        for (from, to, parameter) in [
            (Some("yesterday"), None, "from"),
            (None, Some("1767225600"), "to"),
        ] {
            assert_eq!(
                range(from, to, RollupGranularity::Day),
                Err(MetricsQueryRefusal::InvalidTime { parameter })
            );
        }
        let start = Some("2026-01-01T00:00:00Z");
        assert_eq!(
            range(start, None, RollupGranularity::Minute),
            Err(MetricsQueryRefusal::RangeTooLong)
        );
        assert!(range(start, None, RollupGranularity::Hour).is_ok());
    }
}
