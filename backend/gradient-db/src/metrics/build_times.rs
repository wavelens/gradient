/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::project_visibility_condition;
use crate::worker_names::worker_name_sql;
use chrono::NaiveDateTime;
use sea_orm::{ConnectionTrait, DbErr, QueryResult};
use serde::Serialize;
use uuid::Uuid;

#[derive(Serialize, utoipa::ToSchema)]
pub struct ExpensiveBuild {
    pub build_id: Uuid,
    pub project: Uuid,
    pub project_slug: String,
    pub project_display_name: String,
    pub task_name: String,
    pub task_display_name: String,
    pub evaluation: Uuid,
    pub name: String,
    pub build_time_ms: i64,
    pub worker: Option<String>,
    pub worker_name: Option<String>,
}

impl From<QueryResult> for ExpensiveBuild {
    fn from(r: QueryResult) -> Self {
        Self {
            build_id: r.try_get("", "id").unwrap_or_default(),
            project: r.try_get("", "project").unwrap_or_default(),
            project_slug: r.try_get("", "project_slug").unwrap_or_default(),
            project_display_name: r.try_get("", "project_display_name").unwrap_or_default(),
            task_name: r.try_get("", "task_name").unwrap_or_default(),
            task_display_name: r.try_get("", "task_display_name").unwrap_or_default(),
            evaluation: r.try_get("", "evaluation").unwrap_or_default(),
            name: r.try_get("", "name").unwrap_or_default(),
            build_time_ms: r.try_get("", "build_time_ms").unwrap_or(0),
            worker: r.try_get("", "worker").ok(),
            worker_name: r.try_get("", "worker_name").ok(),
        }
    }
}

pub(super) fn window_sql(window_days: i64) -> String {
    format!("(now() AT TIME ZONE 'UTC') - interval '{window_days} days'")
}

fn latest_build_metric_cte(window_days: i64, project_filter: Option<&str>) -> String {
    format!(
        "metric AS ( \
           SELECT DISTINCT ON (dm.derivation) dm.derivation, dm.build_time_ms, dm.worker_id \
           FROM derivation_metric dm \
           WHERE dm.build_time_ms IS NOT NULL AND dm.created_at >= {window}{visible} \
           ORDER BY dm.derivation, dm.created_at DESC \
         )",
        window = window_sql(window_days),
        visible = project_visibility_condition("dm.project", project_filter),
    )
}

const BUILD_TIME_MS: &str = "coalesce(m.build_time_ms, \
     EXTRACT(EPOCH FROM (ba.build_finished_at - ba.build_started_at))::bigint * 1000)";

const BUILD_IS_TIMED: &str = "(m.derivation IS NOT NULL \
     OR (ba.build_started_at IS NOT NULL AND ba.build_finished_at IS NOT NULL))";

fn build_time_joins(shared_build: &str, project_filter: Option<&str>) -> String {
    format!(
        "LEFT JOIN metric m ON m.derivation = {shared_build}.derivation \
         LEFT JOIN LATERAL ( \
           SELECT ba2.build_started_at, ba2.build_finished_at, ba2.dispatched_job \
           FROM build_attempt ba2 \
           WHERE ba2.derivation_build = {shared_build}.derivation_build AND m.derivation IS NULL \
             {visible} \
           ORDER BY ba2.created_at DESC LIMIT 1 \
         ) ba ON true",
        visible = project_visibility_condition(
            "(SELECT dj2.project FROM dispatched_job dj2 WHERE dj2.id = ba2.dispatched_job)",
            project_filter,
        ),
    )
}

fn completed_build_clauses(window_days: i64) -> Vec<String> {
    vec![
        format!(
            "b.status = {}",
            crate::sql::status::build(gradient_entity::build::BuildStatus::Completed)
        ),
        format!("b.created_at >= {}", window_sql(window_days)),
    ]
}

fn expensive_jobs_sql(window_days: i64, project_filter: Option<&str>) -> String {
    let mut clauses = completed_build_clauses(window_days);
    if let Some(list) = project_filter {
        clauses.push(format!("pr.project IN ({list})"));
    }

    format!(
        "WITH {metric}, shared_build AS ( \
           SELECT DISTINCT ON (b.id) bj.id, bj.evaluation, pr.project, pr.name AS task_name, \
           pr.display_name AS task_display_name, d.name, b.id AS derivation_build, b.derivation \
           FROM build_job bj \
           JOIN derivation_build b ON b.id = bj.derivation_build \
           JOIN derivation d ON d.id = b.derivation \
           JOIN evaluation ev ON ev.id = bj.evaluation \
           JOIN task pr ON pr.id = ev.task \
           WHERE {clauses} \
           ORDER BY b.id, bj.created_at ASC \
         ), ranked AS ( \
           SELECT a.id, a.evaluation, a.project, a.task_name, a.task_display_name, a.name, \
           {BUILD_TIME_MS} AS build_time_ms, \
           coalesce(m.worker_id, dj.worker_id) AS worker \
           FROM shared_build a {timing} \
           LEFT JOIN dispatched_job dj ON dj.id = ba.dispatched_job \
           WHERE {BUILD_IS_TIMED} \
           ORDER BY build_time_ms DESC LIMIT 20 \
         ) \
         SELECT r.id, r.evaluation, r.project, p.name AS project_slug, \
         p.display_name AS project_display_name, r.task_name, r.task_display_name, r.name, r.build_time_ms, \
         r.worker, wn.display_name AS worker_name \
         FROM ranked r \
         JOIN project p ON p.id = r.project {worker_name} \
         ORDER BY r.build_time_ms DESC",
        metric = latest_build_metric_cte(window_days, project_filter),
        clauses = clauses.join(" AND "),
        timing = build_time_joins("a", project_filter),
        worker_name = worker_name_sql("r.worker", project_filter),
    )
}

crate::sql_fn! {
    EXPENSIVE_JOBS = || expensive_jobs_sql(30, Some("'11111111-1111-1111-1111-111111111111'")),
        params = [],
        tier = Bulk;
}

pub async fn expensive_builds<C: ConnectionTrait>(
    db: &C,
    window_days: i64,
    project_filter: Option<&str>,
) -> Result<Vec<ExpensiveBuild>, DbErr> {
    let rows = db
        .query_all_raw(
            EXPENSIVE_JOBS.bind_built(expensive_jobs_sql(window_days, project_filter), []),
        )
        .await?;

    Ok(rows.into_iter().map(ExpensiveBuild::from).collect())
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct TopProjectBuildTime {
    pub project: Uuid,
    pub project_name: String,
    pub project_display_name: String,
    pub total_build_ms: i64,
    pub build_count: i64,
}

impl From<QueryResult> for TopProjectBuildTime {
    fn from(r: QueryResult) -> Self {
        Self {
            project: r.try_get("", "project").unwrap_or_default(),
            project_name: r.try_get("", "project_name").unwrap_or_default(),
            project_display_name: r.try_get("", "project_display_name").unwrap_or_default(),
            total_build_ms: r.try_get("", "total").unwrap_or(0),
            build_count: r.try_get("", "cnt").unwrap_or(0),
        }
    }
}

fn top_projects_by_buildtime_sql(window_days: i64) -> String {
    let project_filter = None;
    format!(
        "WITH {metric}, completed_build AS MATERIALIZED ( \
           SELECT b.id AS derivation_build, b.derivation FROM derivation_build b WHERE {clauses} \
         ), project_build AS ( \
           SELECT DISTINCT c.derivation_build, c.derivation, pr.project \
           FROM completed_build c \
           JOIN build_job bj ON bj.derivation_build = c.derivation_build \
           JOIN evaluation ev ON ev.id = bj.evaluation \
           JOIN task pr ON pr.id = ev.task \
         ), timed_build AS ( \
           SELECT a.derivation_build, {BUILD_TIME_MS} AS build_time_ms \
           FROM (SELECT DISTINCT derivation_build, derivation FROM project_build) a {timing} \
           WHERE {BUILD_IS_TIMED} \
         ) \
         SELECT pb.project, p.name AS project_name, p.display_name AS project_display_name, \
         sum(t.build_time_ms)::bigint AS total, count(*)::bigint AS cnt \
         FROM project_build pb \
         JOIN timed_build t ON t.derivation_build = pb.derivation_build \
         JOIN project p ON p.id = pb.project \
         GROUP BY pb.project, p.name, p.display_name ORDER BY total DESC LIMIT 15",
        metric = latest_build_metric_cte(window_days, project_filter),
        clauses = completed_build_clauses(window_days).join(" AND "),
        timing = build_time_joins("a", project_filter),
    )
}

crate::sql_fn! {
    TOP_PROJECTS_BY_BUILDTIME = || top_projects_by_buildtime_sql(30),
        params = [],
        tier = Bulk;
}

pub async fn top_projects<C: ConnectionTrait>(
    db: &C,
    window_days: i64,
) -> Result<Vec<TopProjectBuildTime>, DbErr> {
    let rows = db
        .query_all_raw(
            TOP_PROJECTS_BY_BUILDTIME.bind_built(top_projects_by_buildtime_sql(window_days), []),
        )
        .await?;

    Ok(rows.into_iter().map(TopProjectBuildTime::from).collect())
}

fn board_durations_heatmap_sql(window_hours: i64, project_filter: Option<&str>) -> String {
    let scope = project_filter
        .map(|list| format!(" AND pr.project IN ({list})"))
        .unwrap_or_default();

    format!(
        "SELECT date_trunc('hour', ba.build_finished_at) AS t, \
                width_bucket((extract(epoch from (ba.build_finished_at - ba.build_started_at)) * 1000)::bigint, \
                             ARRAY[10000,30000,60000,180000,600000,1800000]::bigint[]) AS band, \
                count(*)::bigint AS c \
         FROM build_attempt ba JOIN derivation_build b ON b.id = ba.derivation_build \
         WHERE ba.build_finished_at >= (now() AT TIME ZONE 'UTC') - interval '{window_hours} hours' \
           AND ba.build_started_at IS NOT NULL{visible} \
           AND b.status = {completed} \
           AND NOT EXISTS (SELECT 1 FROM build_attempt later \
                           WHERE later.derivation_build = ba.derivation_build \
                             AND (later.created_at, later.id) > (ba.created_at, ba.id)) \
           AND EXISTS (SELECT 1 FROM build_job bj \
                       JOIN evaluation ev ON ev.id = bj.evaluation \
                       JOIN task pr ON pr.id = ev.task \
                       WHERE bj.derivation_build = b.id{scope}) \
         GROUP BY t, band ORDER BY t",
        completed = crate::sql::status::build(gradient_entity::build::BuildStatus::Completed),
        visible = project_visibility_condition(
            "(SELECT dj.project FROM dispatched_job dj WHERE dj.id = ba.dispatched_job)",
            project_filter,
        ),
    )
}

crate::sql_fn! {
    BOARD_DURATIONS_HEATMAP = || board_durations_heatmap_sql(
        24,
        Some("'11111111-1111-1111-1111-111111111111'"),
    ),
        params = [],
        tier = Bulk,
        budget = crate::sql::Budget::bulk().buffers(120_000)
            .because("reads every build attempt finished in the last 24 hours and probes its \
                      later attempts and build jobs; in e2e the window holds the whole fixture, \
                      observed 59_860");
}

pub struct DurationCount {
    pub hour: NaiveDateTime,
    pub band: i32,
    pub count: i64,
}

pub async fn durations_per_hour<C: ConnectionTrait>(
    db: &C,
    window_hours: i64,
    project_filter: Option<&str>,
) -> Result<Vec<DurationCount>, DbErr> {
    let rows = db
        .query_all_raw(BOARD_DURATIONS_HEATMAP.bind_built(
            board_durations_heatmap_sql(window_hours, project_filter),
            [],
        ))
        .await?;

    Ok(rows
        .iter()
        .map(|r| DurationCount {
            hour: r.try_get("", "t").unwrap_or_default(),
            band: r.try_get("", "band").unwrap_or(0),
            count: r.try_get("", "c").unwrap_or(0),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn expensive_jobs_prefer_the_worker_measured_build_time() {
        use gradient_entity::build::BuildStatus;
        use gradient_entity::build_attempt::AttemptOutcome;
        use gradient_fixtures::shape::shape;
        use gradient_types::EvaluationId;

        let now = chrono::Utc::now().naive_utc();
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-measured.drv")
            .job()
            .shared_build_option(|b| {
                b.status = BuildStatus::Completed;
                b.created_at = now;
            })
            .attempt(AttemptOutcome::Built, None)
            .derivation_metric(|m| {
                m.build_time_ms = Some(90_000);
                m.created_at = now;
            })
            .derivation("/nix/store/0c7kxbq0fdq6pnxpzhg5yvbbrylx4v3f-unmeasured.drv")
            .job()
            .shared_build_option(|b| {
                b.status = BuildStatus::Completed;
                b.created_at = now;
            })
            .attempt(AttemptOutcome::Built, None)
            .into_database()
            .await;
        db.execute(
            "UPDATE build_attempt SET build_started_at = build_finished_at - interval '10 seconds'",
        )
        .await;

        let builds = expensive_builds(&db.connection(), 30, None)
            .await
            .expect("the expensive builds read");

        db.finish().await;
        let times: Vec<_> = builds
            .iter()
            .map(|b| (b.name.as_str(), b.build_time_ms))
            .collect();
        assert_eq!(times, [("measured", 90_000), ("unmeasured", 10_000)]);
    }

    #[tokio::test]
    async fn isolated_projects_ignore_other_project_measurement() {
        use crate::metrics::resource_usage::{ResourceMetric, expensive_derivations};
        use gradient_entity::build::BuildStatus;
        use gradient_fixtures::shape::shape;
        use gradient_types::EvaluationId;

        const SHARED: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-shared.drv";
        let now = chrono::Utc::now().naive_utc();
        let (mine, other) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let db = shape()
            .evaluation(mine)
            .derivation(SHARED)
            .job()
            .shared_build_option(|b| {
                b.status = BuildStatus::Completed;
                b.created_at = now;
            })
            .derivation_metric(|m| {
                m.build_time_ms = Some(60_000);
                m.peak_ram_mb = Some(100);
                m.cpu_time_ms = Some(1);
                m.created_at = now - chrono::Duration::hours(1);
                m.worker_id = "mine".into();
            })
            .derivation_metric(|m| {
                m.build_time_ms = Some(90_000);
                m.peak_ram_mb = Some(900);
                m.cpu_time_ms = Some(10);
                m.created_at = now;
                m.worker_id = "other".into();
            })
            .evaluation(other)
            .derivation(SHARED)
            .job()
            .into_database()
            .await;
        let mine_project = db.project_of(mine).await;
        for (project, worker) in [
            (mine_project, "mine"),
            (db.project_of(other).await, "other"),
        ] {
            db.execute(&format!(
                "UPDATE derivation_metric SET project = '{project}' WHERE worker_id = '{worker}'"
            ))
            .await;
        }
        let conn = db.connection();
        let filter = format!("'{mine_project}'");
        let ram = ResourceMetric::of_build("ram").expect("ram is a build metric");
        let mut read = Vec::new();
        for isolated in ["true", "false"] {
            let txn = sea_orm::TransactionTrait::begin(&conn)
                .await
                .expect("a transaction");
            txn.execute_unprepared(&format!(
                "SELECT set_config('{}', '{isolated}', true)",
                crate::store_path_content_variant_trust::ISOLATE_PROJECTS_SETTING_NAME
            ))
            .await
            .expect("the isolation setting");
            let builds = expensive_builds(&txn, 30, Some(&filter))
                .await
                .expect("the expensive builds read");
            let resources = expensive_derivations(&txn, ram, 30, Some(&filter))
                .await
                .expect("the expensive derivations read");
            let totals = crate::dashboard::scoped_totals(&txn, Some(&filter))
                .await
                .expect("the totals read");
            read.push((
                builds[0].build_time_ms,
                resources[0].worker.clone(),
                totals.cpu_time_ms,
            ));
        }

        db.finish().await;
        assert_eq!(
            read,
            [
                (60_000, "mine".into(), Some(1)),
                (90_000, "other".into(), Some(11))
            ]
        );
    }

    #[tokio::test]
    async fn expensive_build_list_only_shows_callers_project_builds_and_worker_names_from_visible_registrations()
     {
        use gradient_entity::build::BuildStatus;
        use gradient_fixtures::shape::shape;
        use gradient_types::EvaluationId;

        let now = chrono::Utc::now().naive_utc();
        let (mine, other) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let db = shape()
            .evaluation(mine)
            .worker_registration("w1")
            .derivation("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-mine.drv")
            .job()
            .shared_build_option(|b| {
                b.status = BuildStatus::Completed;
                b.created_at = now;
            })
            .derivation_metric(|m| {
                m.build_time_ms = Some(60_000);
                m.created_at = now;
                m.worker_id = "w1".into();
            })
            .evaluation(other)
            .worker_registration("w1")
            .derivation("/nix/store/0c7kxbq0fdq6pnxpzhg5yvbbrylx4v3f-other.drv")
            .job()
            .shared_build_option(|b| {
                b.status = BuildStatus::Completed;
                b.created_at = now;
            })
            .derivation_metric(|m| {
                m.build_time_ms = Some(90_000);
                m.created_at = now;
                m.worker_id = "w1".into();
            })
            .into_database()
            .await;
        let mine_project = db.project_of(mine).await.into_inner();
        let other_project = db.project_of(other).await.into_inner();
        for (project, name, created) in [
            (mine_project, "Mine", "2020-01-01"),
            (other_project, "Other", "2021-01-01"),
        ] {
            db.execute(&format!(
                "UPDATE worker_registration SET display_name = '{name}', created_at = '{created}' \
                 WHERE peer_id = '{project}'"
            ))
            .await;
        }
        db.execute("UPDATE derivation_metric m SET project = t.project FROM build_job j JOIN evaluation e ON e.id = j.evaluation JOIN task t ON t.id = e.task WHERE j.derivation = m.derivation").await;
        let conn = db.connection();
        let named = |builds: Vec<ExpensiveBuild>| -> Vec<(String, Option<String>)> {
            builds
                .into_iter()
                .map(|b| (b.name, b.worker_name))
                .collect()
        };

        let scoped = expensive_builds(&conn, 30, Some(&format!("'{mine_project}'")))
            .await
            .expect("the scoped read");
        let everyone = expensive_builds(&conn, 30, None)
            .await
            .expect("the unscoped read");

        db.finish().await;
        assert_eq!(named(scoped), [("mine".into(), Some("Mine".into()))]);
        assert_eq!(
            named(everyone),
            [
                ("other".into(), Some("Other".into())),
                ("mine".into(), Some("Other".into()))
            ]
        );
    }

    #[tokio::test]
    async fn expensive_jobs_credit_the_evaluation_that_dispatched_the_build() {
        use gradient_entity::build::BuildStatus;
        use gradient_fixtures::shape::shape;
        use gradient_types::EvaluationId;

        const HEAVY: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-heavy.drv";
        let now = chrono::Utc::now().naive_utc();
        let (first, reuser) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let db = shape()
            .evaluation(first)
            .derivation(HEAVY)
            .job()
            .job_option(|j| j.created_at = now - chrono::Duration::hours(2))
            .shared_build_option(|b| {
                b.status = BuildStatus::Completed;
                b.created_at = now;
            })
            .derivation_metric(|m| {
                m.build_time_ms = Some(90_000);
                m.created_at = now;
            })
            .evaluation(reuser)
            .derivation(HEAVY)
            .job()
            .job_option(|j| j.created_at = now - chrono::Duration::hours(1))
            .into_database()
            .await;

        let builds = expensive_builds(&db.connection(), 30, None)
            .await
            .expect("the expensive builds read");

        let first_task = db
            .rows::<gradient_entity::evaluation::Entity>()
            .await
            .into_iter()
            .find(|e| e.id == first)
            .and_then(|e| e.task)
            .expect("the first evaluation has a task");
        let task = db
            .rows::<gradient_entity::task::Entity>()
            .await
            .into_iter()
            .find(|t| t.id == first_task)
            .expect("the task is written");
        let project = db
            .rows::<gradient_entity::project::Entity>()
            .await
            .into_iter()
            .find(|p| p.id == task.project)
            .expect("the project is written");
        let credited: Vec<_> = builds
            .iter()
            .map(|b| {
                (
                    b.evaluation,
                    b.project_slug.as_str(),
                    b.project_display_name.as_str(),
                    b.task_name.as_str(),
                    b.task_display_name.as_str(),
                )
            })
            .collect();
        assert_eq!(
            credited,
            vec![(
                first.into_inner(),
                project.name.as_str(),
                project.display_name.as_str(),
                task.name.as_str(),
                task.display_name.as_str(),
            )]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn top_projects_by_build_time_counts_each_completed_build_once_using_worker_time_else_attempt_time()
     {
        use gradient_entity::build::BuildStatus;
        use gradient_entity::build_attempt::AttemptOutcome;
        use gradient_fixtures::shape::shape;
        use gradient_types::EvaluationId;

        const SHARED: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-shared.drv";
        let now = chrono::Utc::now().naive_utc();
        let (first, second, other) = (
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
        );
        let db = shape()
            .evaluation(first)
            .derivation(SHARED)
            .job()
            .shared_build_option(|b| {
                b.status = BuildStatus::Completed;
                b.created_at = now;
            })
            .derivation_metric(|m| {
                m.build_time_ms = Some(60_000);
                m.created_at = now;
            })
            .derivation("/nix/store/0c7kxbq0fdq6pnxpzhg5yvbbrylx4v3f-timed.drv")
            .job()
            .shared_build_option(|b| {
                b.status = BuildStatus::Completed;
                b.created_at = now;
            })
            .attempt(AttemptOutcome::Built, None)
            .derivation("/nix/store/0c0f6hb8s2q2wbdrhl5ch9fwr8v2rq7x-queued.drv")
            .job()
            .shared_build_option(|b| {
                b.status = BuildStatus::Queued;
                b.created_at = now;
            })
            .derivation_metric(|m| {
                m.build_time_ms = Some(500_000);
                m.created_at = now;
            })
            .derivation("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-old.drv")
            .job()
            .shared_build_option(|b| {
                b.status = BuildStatus::Completed;
                b.created_at = now - chrono::Duration::days(40);
            })
            .derivation_metric(|m| {
                m.build_time_ms = Some(500_000);
                m.created_at = now;
            })
            .evaluation(second)
            .same_task_as(first)
            .evaluation_status(gradient_entity::evaluation::EvaluationStatus::Completed)
            .derivation(SHARED)
            .job()
            .evaluation(other)
            .derivation(SHARED)
            .job()
            .into_database()
            .await;
        db.execute(
            "UPDATE build_attempt SET build_started_at = build_finished_at - interval '10 seconds'",
        )
        .await;
        let (first_project, other_project) = (
            db.project_of(first).await.into_inner(),
            db.project_of(other).await.into_inner(),
        );

        let totals: Vec<_> = top_projects(&db.connection(), 30)
            .await
            .expect("the top projects read")
            .into_iter()
            .map(|p| (p.project, p.total_build_ms, p.build_count))
            .collect();

        db.finish().await;
        assert_eq!(
            totals,
            [(first_project, 70_000, 2), (other_project, 60_000, 1)]
        );
    }

    #[tokio::test]
    async fn duration_heatmap_counts_only_latest_attempt_of_each_completed_build_once_within_project()
     {
        use gradient_entity::build::BuildStatus;
        use gradient_entity::build_attempt::AttemptOutcome;
        use gradient_fixtures::shape::shape;
        use gradient_types::EvaluationId;

        const LATEST: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-retried.drv";
        let (mine, shared_with_mine, other) = (
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
        );
        let completed = |s: gradient_fixtures::shape::Shape, path: &str| {
            s.derivation(path)
                .job()
                .build_status(BuildStatus::Completed)
                .attempt(AttemptOutcome::Built, None)
        };
        let seed = completed(shape().evaluation(mine), LATEST).attempt(AttemptOutcome::Built, None);
        let seed = completed(
            seed,
            "/nix/store/0c7kxbq0fdq6pnxpzhg5yvbbrylx4v3f-stale.drv",
        );
        let seed = seed
            .derivation("/nix/store/0c0f6hb8s2q2wbdrhl5ch9fwr8v2rq7x-unfinished.drv")
            .job()
            .build_status(BuildStatus::Queued)
            .attempt(AttemptOutcome::Built, None)
            .evaluation(shared_with_mine)
            .same_task_as(mine)
            .evaluation_status(gradient_entity::evaluation::EvaluationStatus::Completed)
            .derivation(LATEST)
            .job()
            .evaluation(other);
        let db = completed(
            seed,
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foreign.drv",
        )
        .into_database()
        .await;
        let place = |id: gradient_entity::ids::BuildAttemptId, hours_ago: i64, seconds: i64| {
            format!(
                "UPDATE build_attempt SET \
                 build_finished_at = (now() AT TIME ZONE 'UTC') - interval '{hours_ago} hours', \
                 build_started_at = (now() AT TIME ZONE 'UTC') - interval '{hours_ago} hours' \
                   - interval '{seconds} seconds' \
                 WHERE id = '{}'",
                id.into_inner()
            )
        };
        let retried = db.attempts(LATEST).await;
        let timings = [
            (retried[0].id, 2, 5),
            (retried[1].id, 1, 20),
            (
                db.attempts("/nix/store/0c7kxbq0fdq6pnxpzhg5yvbbrylx4v3f-stale.drv")
                    .await[0]
                    .id,
                30,
                20,
            ),
            (
                db.attempts("/nix/store/0c0f6hb8s2q2wbdrhl5ch9fwr8v2rq7x-unfinished.drv")
                    .await[0]
                    .id,
                1,
                20,
            ),
            (
                db.attempts("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foreign.drv")
                    .await[0]
                    .id,
                1,
                20,
            ),
        ];
        for (attempt, hours_ago, seconds) in timings {
            db.execute(&place(attempt, hours_ago, seconds)).await;
        }
        let conn = db.connection();
        let per_band = |hours: Vec<DurationCount>| {
            let mut bands = std::collections::BTreeMap::new();
            for h in hours {
                *bands.entry(h.band).or_insert(0) += h.count;
            }
            bands
        };
        let project = db.project_of(mine).await.into_inner();
        let sharing = sea_orm::TransactionTrait::begin(&conn)
            .await
            .expect("a transaction");
        sharing
            .execute_unprepared(&format!(
                "SELECT set_config('{}', 'false', true)",
                crate::store_path_content_variant_trust::ISOLATE_PROJECTS_SETTING_NAME
            ))
            .await
            .expect("the isolation setting");

        let scoped = durations_per_hour(&sharing, 24, Some(&format!("'{project}'")))
            .await
            .expect("the scoped heatmap");
        let everyone = durations_per_hour(&conn, 24, None)
            .await
            .expect("the unscoped heatmap");

        drop(sharing);
        db.finish().await;
        assert_eq!(per_band(scoped), [(1, 1)].into());
        assert_eq!(per_band(everyone), [(1, 2)].into());
    }
}
