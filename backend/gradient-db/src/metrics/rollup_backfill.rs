/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::Duration;

use chrono::{NaiveDateTime, TimeDelta};
use gradient_entity::metric_rollup;
use gradient_entity::metric_rollup::RollupGranularity;
use gradient_util::supervision::{Pass, PassError};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
};
use tracing::info;

use super::rollup::{
    ConflictRule, MINUTE_WINDOW, SourceRange, build_count_sql, build_counts,
    build_duration_attempt_sql, cache_storage_sql, cascade_sql, dependency_wait_sql,
    dispatch_wait_sql, eval_count_sql, eval_counts, first_bucket_with_all_sources,
    load_aggregated_before, phase_duration_sql, write_aggregated_before,
};
use crate::DbContext;

const RECALCULATION: &str = "past_count_recalculation";
const FINISHED_RECALCULATION: &str = "past_count_recalculation_finished";
const RECALCULATED_PER_STEP: TimeDelta = TimeDelta::weeks(1);

pub struct PastCountRecalculation {
    ctx: DbContext,
}

impl PastCountRecalculation {
    pub fn new(ctx: DbContext) -> Self {
        Self { ctx }
    }
}

impl Pass for PastCountRecalculation {
    const NAME: &'static str = "past_count_recalculation";
    const BUDGET: Duration = Duration::from_secs(3600);
    const RUN_AT_START: bool = true;

    fn period(&self) -> Duration {
        Duration::from_secs(600)
    }

    async fn run(&self) -> Result<(), PassError> {
        recalculate_past_rollups(&self.ctx, gradient_types::now()).await?;
        Ok(())
    }
}

pub(crate) async fn is_old_statistics_recalculated<C: ConnectionTrait>(
    db: &C,
) -> Result<bool, DbErr> {
    Ok(load_aggregated_before(db)
        .await?
        .contains_key(FINISHED_RECALCULATION))
}

fn project_deletion_cutoff_sql() -> &'static str {
    concat!(
        "SELECT t.project, max(CASE \
         WHEN t.keep_evaluations > 0 AND k.kept >= t.keep_evaluations \
         THEN date_trunc('minute', k.oldest) + interval '1 minute' \
         ELSE '-infinity'::timestamp END) AS cutoff \
     FROM task t \
     JOIN (SELECT task, count(*) AS kept, min(created_at) AS oldest \
           FROM evaluation e WHERE ",
        crate::exclude_sbom_evaluations!("e"),
        " GROUP BY task) k ON k.task = t.id \
     GROUP BY t.project"
    )
}

fn recalculation_statements(range: &SourceRange, dispatched_since: NaiveDateTime) -> Vec<String> {
    let keep = ConflictRule::KeepHigher;
    let cutoff = Some(project_deletion_cutoff_sql());
    let mut statements: Vec<_> = build_counts()
        .iter()
        .map(|m| build_count_sql(m, range, keep))
        .chain(eval_counts().iter().map(|m| eval_count_sql(m, range, keep)))
        .collect();
    statements.push(cache_storage_sql(range, keep));
    statements.push(build_duration_attempt_sql(range, cutoff));
    statements.push(dependency_wait_sql(range, cutoff));

    let dispatched = SourceRange {
        start: range.start.max(dispatched_since),
        end: range.end,
    };
    statements.push(dispatch_wait_sql(&dispatched));
    statements.push(phase_duration_sql(&dispatched));
    statements
}

pub(crate) async fn recalculate_past_rollups(
    ctx: &DbContext,
    now: NaiveDateTime,
) -> Result<(), DbErr> {
    let db = &ctx.worker_db;
    let day = RollupGranularity::Day;
    let progress = load_aggregated_before(db).await?;
    if progress.contains_key(FINISHED_RECALCULATION) {
        return Ok(());
    }

    let now = RollupGranularity::Minute.bucket_start(now);
    let end = now - MINUTE_WINDOW;
    let oldest_minute = metric_rollup::Entity::find()
        .select_only()
        .column(metric_rollup::Column::BucketStart)
        .filter(metric_rollup::Column::Granularity.eq(RollupGranularity::Minute))
        .order_by_asc(metric_rollup::Column::BucketStart)
        .into_tuple::<NaiveDateTime>()
        .one(db)
        .await?;

    if let Some(oldest_minute) = oldest_minute {
        let first_whole_day =
            first_bucket_with_all_sources(day, now, ctx.config.metrics_args.retention_rollup_days)
                .into_iter()
                .fold(
                    day.bucket_start(oldest_minute) + day.bucket_length(),
                    NaiveDateTime::max,
                );
        let dispatched_since =
            first_bucket_with_all_sources(day, now, ctx.config.server.retention_days)
                .map_or(first_whole_day, |kept| kept + day.bucket_length());
        let mut start = progress
            .get(RECALCULATION)
            .map_or(first_whole_day, |done| first_whole_day.max(*done));

        while start < end {
            let step_end = end.min(start + RECALCULATED_PER_STEP);
            let range = SourceRange {
                start,
                end: Some(step_end),
            };
            for sql in recalculation_statements(&range, dispatched_since) {
                db.execute_unprepared(&sql).await?;
            }
            let whole_days = SourceRange {
                start: day.bucket_start(start),
                end: Some(
                    day.bucket_start(step_end - TimeDelta::microseconds(1)) + day.bucket_length(),
                ),
            };
            for (target, source) in [
                (RollupGranularity::Hour, RollupGranularity::Minute),
                (day, RollupGranularity::Hour),
            ] {
                db.execute_unprepared(&cascade_sql(target, source, &whole_days))
                    .await?;
            }
            write_aggregated_before(db, [(RECALCULATION, step_end)]).await?;
            start = step_end;
        }

        let week = RollupGranularity::Week;
        let weeks = SourceRange {
            start: week.bucket_start(first_whole_day),
            end: None,
        };
        db.execute_unprepared(&cascade_sql(week, day, &weeks))
            .await?;
    }

    write_aggregated_before(db, [(FINISHED_RECALCULATION, now)]).await?;
    info!("Recalculated the stored statistics of the past.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::build::BuildStatus;
    use gradient_entity::build_attempt::AttemptOutcome;
    use gradient_fixtures::shape::shape;
    use gradient_types::EvaluationId;
    use gradient_util::telemetry::metric;

    fn insert_minute_row(metric: &str, project: &str, at: NaiveDateTime, count: i64) -> String {
        format!(
            "INSERT INTO metric_rollup (id, metric, granularity, bucket_start, scope, scope_hash, \
             count, sum, min, max, sum_sq) VALUES (uuidv7(), '{metric}', 0, '{at}', \
             jsonb_build_object('project', '{project}'), hashtextextended('{project}', 0), \
             {count}, 0, 0, 0, 0)"
        )
    }

    #[tokio::test]
    async fn recalculation_restores_cut_counts_keeps_higher_ones_and_reaches_hours_days_and_weeks()
    {
        const DRV: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a.drv";
        let now = gradient_types::now();
        let today = RollupGranularity::Day.bucket_start(now);
        let built = today - TimeDelta::days(20) + TimeDelta::hours(5);
        let first = EvaluationId::now_v7();
        let second = EvaluationId::now_v7();
        let db = shape()
            .evaluation(first)
            .derivation(DRV)
            .job()
            .shared_build_option(|b| {
                b.status = BuildStatus::Completed;
                b.created_at = built;
                b.updated_at = built;
            })
            .attempt(AttemptOutcome::Built, None)
            .evaluation(second)
            .same_task_as(first)
            .evaluation_status(gradient_entity::evaluation::EvaluationStatus::Completed)
            .derivation(DRV)
            .job()
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE build_job SET created_at = '{built}'; \
             UPDATE build_attempt SET build_started_at = '{built}'::timestamp - interval '10 seconds', \
                 build_finished_at = '{built}'"
        ))
        .await;
        let project = db.project_of(first).await.to_string();
        let deleted_builds = built + TimeDelta::minutes(5);
        for sql in [
            insert_minute_row("other", &project, today - TimeDelta::days(30), 1),
            insert_minute_row(metric::BUILDS_CREATED, &project, built, 0),
            insert_minute_row(metric::BUILDS_CREATED, &project, deleted_builds, 7),
            insert_minute_row(metric::BUILDS_DURATION_MS, &project, built, 2),
        ] {
            db.execute(&sql).await;
        }
        let (ctx, _) = crate::test_ctx::ctx(db.connection()).await;

        assert!(
            !is_old_statistics_recalculated(&ctx.worker_db)
                .await
                .expect("read")
        );
        recalculate_past_rollups(&ctx, now)
            .await
            .expect("the recalculation runs");

        assert!(
            is_old_statistics_recalculated(&ctx.worker_db)
                .await
                .expect("read")
        );
        let rows = db.rows::<metric_rollup::Entity>().await;
        let counts = |metric: &str| {
            let mut found: Vec<_> = rows
                .iter()
                .filter(|row| row.metric == metric)
                .map(|row| (row.granularity as i16, row.bucket_start, row.count))
                .collect();
            found.sort();
            found
        };
        let bucket = |granularity: RollupGranularity| granularity.bucket_start(built);
        assert_eq!(
            counts(metric::BUILDS_CREATED),
            [
                (0, bucket(RollupGranularity::Minute), 1),
                (0, deleted_builds, 7),
                (1, bucket(RollupGranularity::Hour), 8),
                (2, bucket(RollupGranularity::Day), 8),
                (3, bucket(RollupGranularity::Week), 8),
            ]
        );
        assert_eq!(
            counts(metric::BUILDS_DURATION_MS),
            [
                (0, bucket(RollupGranularity::Minute), 1),
                (1, bucket(RollupGranularity::Hour), 1),
                (2, bucket(RollupGranularity::Day), 1),
                (3, bucket(RollupGranularity::Week), 1),
            ]
        );
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }

    async fn recalculated_duration_count(keep_evaluations: i32, has_sbom: bool) -> Vec<i64> {
        const DRV: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a.drv";
        let now = gradient_types::now();
        let built = RollupGranularity::Day.bucket_start(now) - TimeDelta::days(3);
        let evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(evaluation)
            .derivation(DRV)
            .job()
            .shared_build_option(|b| {
                b.status = BuildStatus::Completed;
                b.created_at = built;
                b.updated_at = built;
            })
            .attempt(AttemptOutcome::Built, None)
            .into_database()
            .await;
        if has_sbom {
            crate::evaluations::sbom::start_sbom_evaluation(&db.connection(), evaluation, &[])
                .await
                .expect("the sbom evaluation starts");
        }
        db.execute(&format!(
            "UPDATE build_job SET created_at = '{built}'; \
             UPDATE task SET keep_evaluations = {keep_evaluations}; \
             UPDATE evaluation SET created_at = '{built}'::timestamp + interval '1 day'; \
             UPDATE build_attempt SET build_started_at = '{built}'::timestamp - interval '10 seconds', \
                 build_finished_at = '{built}'"
        ))
        .await;
        let project = db.project_of(evaluation).await.to_string();
        for sql in [
            insert_minute_row("other", &project, built - TimeDelta::days(5), 1),
            insert_minute_row(metric::BUILDS_DURATION_MS, &project, built, 9),
        ] {
            db.execute(&sql).await;
        }
        let (ctx, _) = crate::test_ctx::ctx(db.connection()).await;

        recalculate_past_rollups(&ctx, now)
            .await
            .expect("the recalculation runs");

        let counts = db
            .rows::<metric_rollup::Entity>()
            .await
            .into_iter()
            .filter(|row| row.metric == metric::BUILDS_DURATION_MS && row.bucket_start == built)
            .filter(|row| row.granularity == RollupGranularity::Minute)
            .map(|row| row.count)
            .collect();
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
        counts
    }

    #[tokio::test]
    async fn durations_older_than_the_oldest_kept_evaluation_of_a_full_task_stay() {
        assert_eq!(recalculated_duration_count(1, false).await, [9]);
    }

    #[tokio::test]
    async fn an_sbom_evaluation_does_not_make_a_task_full() {
        assert_eq!(recalculated_duration_count(2, true).await, [1]);
    }
}
