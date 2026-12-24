/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult, Iterable};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const OBSERVED_COUNTS_MAX_AGE: Duration = Duration::from_secs(30);

#[derive(Debug, FromQueryResult)]
pub struct ObservedCount {
    pub kind: String,
    pub status: Option<i32>,
    pub value: i64,
}

// Status sets and label names are coming from the enums. A new or renumbered variant can never
// silently vanish from a series.
fn observations_sql() -> String {
    let build_terminal: Vec<BuildStatus> = BuildStatus::iter()
        .filter(|s| {
            s.is_terminal_success() || s.is_terminal_failure() || *s == BuildStatus::Aborted
        })
        .collect();
    format!(
        r#"
        SELECT CASE WHEN status IN ({build_terminal}) THEN 'build_total'
                    ELSE 'build_in_state' END::text AS kind,
               status::int AS status,
               COUNT(*)::bigint AS value
        FROM derivation_build
        GROUP BY status

        UNION ALL

        SELECT CASE WHEN status IN ({eval_terminal}) THEN 'evaluation_total'
                    ELSE 'evaluation_in_state' END::text,
               status::int,
               COUNT(*)::bigint
        FROM evaluation
        GROUP BY status

        UNION ALL

        SELECT x.kind, NULL::int, x.value
        FROM (
            SELECT COALESCE(SUM(COALESCE(file_size, nar_size)), 0)::bigint AS bytes,
                   COALESCE(SUM(nar_size), 0)::bigint AS nar_bytes,
                   COUNT(*)::bigint AS packages
            FROM cached_path
        ) stored
        CROSS JOIN LATERAL (VALUES
            ('cache_bytes'::text, stored.bytes),
            ('cache_nar_bytes', stored.nar_bytes),
            ('cache_packages', stored.packages)
        ) x(kind, value)

        UNION ALL

        SELECT x.kind, NULL::int, x.value
        FROM (
            SELECT COALESCE(SUM(bytes_sent), 0)::bigint AS bytes_sent,
                   COALESCE(SUM(nar_count)::bigint, 0) AS requests
            FROM cache_metric
        ) served
        CROSS JOIN LATERAL (VALUES
            ('cache_nar_bytes_sent_total'::text, served.bytes_sent),
            ('cache_nar_requests_total', served.requests)
        ) x(kind, value)
    "#,
        build_terminal = crate::sql::status::build_in(&build_terminal),
        eval_terminal = crate::sql::status::eval_in(&EvaluationStatus::TERMINAL),
    )
}

crate::sql_fn! {
    OBSERVATIONS = observations_sql,
        params = [],
        tier = Bulk;
}

async fn observed_counts<C: ConnectionTrait>(db: &C) -> Result<Vec<ObservedCount>, DbErr> {
    ObservedCount::find_by_statement(OBSERVATIONS.stmt())
        .all(db)
        .await
}

#[derive(Debug, Default)]
pub struct ObservedCountsCache(Mutex<Option<(Instant, Arc<[ObservedCount]>)>>);

impl ObservedCountsCache {
    pub async fn get<C: ConnectionTrait>(&self, db: &C) -> Result<Arc<[ObservedCount]>, DbErr> {
        let mut last = self.0.lock().await;
        if let Some((counted_at, counts)) = last.as_ref()
            && counted_at.elapsed() < OBSERVED_COUNTS_MAX_AGE
        {
            return Ok(Arc::clone(counts));
        }
        let counts: Arc<[ObservedCount]> = observed_counts(db).await?.into();
        *last = Some((Instant::now(), Arc::clone(&counts)));
        Ok(counts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::shape::shape;
    use gradient_types::ids::{CacheId, EvaluationId};

    const LIB: &str = "b5c0yypb27mfgrhnbhwfq75n9mpmn5ir-lib.drv";
    const LIB_OUT: &str = "1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c";
    const APP: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-app.drv";
    const APP_OUT: &str = "3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e";

    fn value_of(rows: &[ObservedCount], kind: &str) -> Vec<i64> {
        rows.iter()
            .filter(|row| row.kind == kind)
            .inspect(|row| assert_eq!(row.status, None, "{kind}"))
            .map(|row| row.value)
            .collect()
    }

    #[tokio::test]
    async fn every_cache_observation_is_reported_once_with_its_sum_and_builds_and_evaluations_count_each_row()
     {
        let cache = CacheId::now_v7();
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(LIB)
            .output(LIB_OUT)
            .cached_output(LIB)
            .into_cache(cache)
            .job()
            .derivation(APP)
            .output(APP_OUT)
            .cached_output(APP)
            .job()
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE cached_path SET file_size = 100, nar_size = 300 WHERE hash = '{LIB_OUT}'; \
             UPDATE cached_path SET file_size = 5, nar_size = 7 WHERE hash = '{APP_OUT}'; \
             INSERT INTO cache_metric (id, cache, bucket_time, bytes_sent, nar_count) VALUES \
               (gen_random_uuid(), '{cache}', '2026-01-01 00:00', 4096, 3), \
               (gen_random_uuid(), '{cache}', '2026-01-01 00:05', 1024, 2);"
        ))
        .await;

        let rows = observed_counts(&db.connection())
            .await
            .expect("observations");

        assert_eq!(value_of(&rows, "cache_bytes"), [105]);
        assert_eq!(value_of(&rows, "cache_nar_bytes"), [307]);
        assert_eq!(value_of(&rows, "cache_packages"), [2]);
        assert_eq!(value_of(&rows, "cache_nar_bytes_sent_total"), [5120]);
        assert_eq!(value_of(&rows, "cache_nar_requests_total"), [5]);
        let total = |kinds: [&str; 2]| -> i64 {
            rows.iter()
                .filter(|row| kinds.contains(&row.kind.as_str()))
                .inspect(|row| assert!(row.status.is_some()))
                .map(|row| row.value)
                .sum()
        };
        assert_eq!(total(["build_total", "build_in_state"]), 2);
        assert_eq!(total(["evaluation_total", "evaluation_in_state"]), 1);
        assert_eq!(rows.len(), 5 + 2);
        db.finish().await;
    }

    #[tokio::test]
    async fn an_empty_database_still_reports_every_cache_observation_as_zero() {
        let db = shape().into_database().await;

        let rows = observed_counts(&db.connection())
            .await
            .expect("observations");

        for kind in [
            "cache_bytes",
            "cache_nar_bytes",
            "cache_packages",
            "cache_nar_bytes_sent_total",
            "cache_nar_requests_total",
        ] {
            assert_eq!(value_of(&rows, kind), [0], "{kind}");
        }
        assert_eq!(rows.len(), 5);
        db.finish().await;
    }

    #[tokio::test]
    async fn callers_within_the_maximum_age_share_one_result_instead_of_counting_again() {
        let db = shape().into_database().await;
        let cache = ObservedCountsCache::default();
        let first = cache.get(&db.connection()).await.expect("first count");
        let second = cache
            .get(&sea_orm::DatabaseConnection::default())
            .await
            .expect("no second query");
        assert!(Arc::ptr_eq(&first, &second));
        db.finish().await;
    }
}
