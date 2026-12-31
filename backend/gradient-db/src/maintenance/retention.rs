/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Every delete is taking at most [`PRUNE_BATCH`] rows, repeating until a short batch.
//! A backlog is then never holding a long lock.

use std::time::Duration;

use chrono::NaiveDateTime;
use gradient_entity::cluster_job::ClusterJobStatus;
use gradient_entity::metric_rollup::RollupGranularity;
use gradient_util::supervision::{Pass, PassError};
use sea_orm::{ConnectionTrait, DbErr};
use tracing::{debug, warn};

use crate::DbContext;
use crate::caches::upstream_narinfo::NARINFO_CACHE_LIFETIME;
use crate::cli_device_authorizations::{
    CLEAR_EXPIRED_CLI_DEVICE_AUTHORIZATION_TOKENS, clear_expired_cli_device_authorization_tokens,
};
use crate::metrics::rollup_backfill::is_old_statistics_recalculated;
use crate::sql::Query;

const RETENTION_INTERVAL_SECS: u64 = 3600;
const PRUNE_BATCH: i64 = 5000;
const LEARNED_ROWS_MAX_AGE_DAYS: u32 = 90;

crate::sql! {
    PRUNE_PHASE_EVENT = "DELETE FROM phase_event WHERE id IN \
        (SELECT id FROM phase_event WHERE at < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_WORKER_SAMPLE = "DELETE FROM worker_sample WHERE id IN \
        (SELECT id FROM worker_sample WHERE at < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_CACHE_METRIC = "DELETE FROM cache_metric WHERE id IN \
        (SELECT id FROM cache_metric WHERE bucket_time < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_UPSTREAM_METRIC = "DELETE FROM upstream_metric WHERE id IN \
        (SELECT id FROM upstream_metric WHERE bucket_time < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_DISPATCHED_JOB = "DELETE FROM dispatched_job WHERE id IN \
        (SELECT id FROM dispatched_job WHERE created_at < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_PENDING_DELIVERY = "DELETE FROM pending_delivery WHERE id IN \
        (SELECT id FROM pending_delivery \
         WHERE (delivered_at IS NOT NULL OR failed_at IS NOT NULL) \
           AND COALESCE(delivered_at, failed_at) < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_WORKER_CONNECTION = "DELETE FROM worker_connection WHERE id IN \
        (SELECT id FROM worker_connection WHERE disconnected_at < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_SERVER_INSTANCE = "DELETE FROM server_instance WHERE id IN \
        (SELECT id FROM server_instance WHERE ended_at < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_WEBHOOK_DELIVERY = "DELETE FROM webhook_delivery WHERE id IN \
        (SELECT id FROM webhook_delivery WHERE delivered_at < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_TASK_ACTION_DELIVERY = "DELETE FROM task_action_delivery WHERE id IN \
        (SELECT id FROM task_action_delivery WHERE delivered_at < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_SESSION = "DELETE FROM session WHERE id IN \
        (SELECT id FROM session WHERE expires_at < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_CLI_DEVICE_AUTHORIZATION = "DELETE FROM cli_device_authorization WHERE id IN \
        (SELECT id FROM cli_device_authorization WHERE expires_at < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_ADMIN_TASK = "DELETE FROM admin_task WHERE id IN \
        (SELECT a.id FROM admin_task a \
         WHERE a.finished_at < $1 \
           AND EXISTS (SELECT 1 FROM admin_task n \
                       WHERE n.kind = a.kind AND n.finished_at > a.finished_at) \
         LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_AUDIT_LOG = "DELETE FROM audit_log WHERE id IN \
        (SELECT id FROM audit_log WHERE created_at < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_DERIVATION_METRIC = "DELETE FROM derivation_metric WHERE id IN \
        (SELECT id FROM derivation_metric WHERE created_at < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_ROLLUP_MISSING_REFERENCE = "DELETE FROM metric_rollup WHERE id IN \
        (SELECT r.id FROM metric_rollup r \
         WHERE r.granularity IN (2, 3) AND r.bucket_start < $1 AND ( \
           (r.scope->>'project' IS NOT NULL \
             AND NOT EXISTS (SELECT 1 FROM project p WHERE p.id::text = r.scope->>'project')) \
           OR (r.scope->>'task' IS NOT NULL \
             AND NOT EXISTS (SELECT 1 FROM task t WHERE t.id::text = r.scope->>'task')) \
           OR (r.scope->>'cache' IS NOT NULL \
             AND NOT EXISTS (SELECT 1 FROM cache c WHERE c.id::text = r.scope->>'cache')) \
           OR (r.scope->>'upstream_url' IS NOT NULL \
             AND NOT EXISTS (SELECT 1 FROM cache_upstream u WHERE u.url = r.scope->>'upstream_url')) \
           OR (r.scope->>'worker' IS NOT NULL \
             AND NOT EXISTS (SELECT 1 FROM worker_registration w WHERE w.worker_id = r.scope->>'worker') \
             AND NOT EXISTS (SELECT 1 FROM team_worker w WHERE w.worker_id = r.scope->>'worker') \
             AND NOT EXISTS (SELECT 1 FROM worker_connection w WHERE w.worker_id = r.scope->>'worker'))) \
         LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_ATTRIBUTE_BUILD_LEARNING = "DELETE FROM attribute_build_learning WHERE id IN \
        (SELECT l.id FROM attribute_build_learning l \
         WHERE COALESCE(l.gradient_last_counted_at, l.created_at) < $1 \
           AND NOT EXISTS (SELECT 1 FROM attribute_path_result p \
                           WHERE p.attribute_build_learning = l.id AND p.rule <> 0) \
         LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_STALE_UPSTREAM_NARINFO_ANSWERS_SQL = "DELETE FROM upstream_narinfo \
        WHERE (upstream, store_hash) IN \
        (SELECT upstream, store_hash FROM upstream_narinfo WHERE checked_at < $1 LIMIT $2)",
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;
}

fn prune_cluster_job_sql() -> String {
    format!(
        "DELETE FROM cluster_job WHERE id IN \
         (SELECT c.id FROM cluster_job c \
          WHERE c.status IN ({completed}, {failed}, {aborted}) AND (c.updated_at < $1 \
          OR NOT EXISTS (SELECT 1 FROM cluster_member m WHERE m.cluster_job = c.id)) \
          LIMIT $2)",
        completed = i16::from(ClusterJobStatus::Completed),
        failed = i16::from(ClusterJobStatus::Failed),
        aborted = i16::from(ClusterJobStatus::Aborted),
    )
}

fn prune_metric_rollup_sql(granularity: RollupGranularity) -> String {
    format!(
        "DELETE FROM metric_rollup WHERE id IN \
         (SELECT id FROM metric_rollup \
          WHERE granularity = {} AND bucket_start < $1 LIMIT $2)",
        i16::from(granularity),
    )
}

crate::sql_fn! {
    PRUNE_CLUSTER_JOB = prune_cluster_job_sql,
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_MINUTE_ROLLUP = || prune_metric_rollup_sql(RollupGranularity::Minute),
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;

    PRUNE_HOUR_ROLLUP = || prune_metric_rollup_sql(RollupGranularity::Hour),
        params = [Now, Int(PRUNE_BATCH)],
        tier = Sweep;
}

static RAW_METRICS: &[&Query] = &[
    &PRUNE_PHASE_EVENT,
    &PRUNE_WORKER_SAMPLE,
    &PRUNE_CACHE_METRIC,
    &PRUNE_UPSTREAM_METRIC,
];

static HISTORIES: &[&Query] = &[
    &PRUNE_DISPATCHED_JOB,
    &PRUNE_PENDING_DELIVERY,
    &PRUNE_WORKER_CONNECTION,
    &PRUNE_SERVER_INSTANCE,
    &PRUNE_WEBHOOK_DELIVERY,
    &PRUNE_TASK_ACTION_DELIVERY,
    &PRUNE_SESSION,
    &PRUNE_CLI_DEVICE_AUTHORIZATION,
    &PRUNE_ADMIN_TASK,
    &PRUNE_AUDIT_LOG,
    &PRUNE_DERIVATION_METRIC,
    &PRUNE_CLUSTER_JOB,
];

static MINUTE_ROLLUPS: &[&Query] = &[&PRUNE_MINUTE_ROLLUP];

static ROLLUPS: &[&Query] = &[&PRUNE_HOUR_ROLLUP, &PRUNE_ROLLUP_MISSING_REFERENCE];

pub struct Retention {
    ctx: DbContext,
}

impl Retention {
    pub fn new(ctx: DbContext) -> Self {
        Self { ctx }
    }
}

impl Pass for Retention {
    const NAME: &'static str = "retention";
    const BUDGET: Duration = Duration::from_secs(600);

    fn period(&self) -> Duration {
        Duration::from_secs(RETENTION_INTERVAL_SECS)
    }

    async fn run(&self) -> Result<(), PassError> {
        run_retention(&self.ctx, gradient_types::now()).await;
        Ok(())
    }
}

async fn run_retention(ctx: &DbContext, now: NaiveDateTime) {
    let metrics = &ctx.config.metrics_args;
    let recalculated = is_old_statistics_recalculated(&ctx.worker_db)
        .await
        .unwrap_or(false);
    let minute_days = if recalculated {
        metrics.retention_minute_days
    } else {
        metrics.retention_rollup_days
    };
    let groups = [
        (metrics.retention_raw_days, RAW_METRICS),
        (ctx.config.server.retention_days, HISTORIES),
        (minute_days, MINUTE_ROLLUPS),
        (metrics.retention_rollup_days, ROLLUPS),
        (
            LEARNED_ROWS_MAX_AGE_DAYS,
            &[&PRUNE_ATTRIBUTE_BUILD_LEARNING],
        ),
    ];

    if let Err(e) = clear_expired_cli_device_authorization_tokens(&ctx.worker_db, now).await {
        let query = CLEAR_EXPIRED_CLI_DEVICE_AUTHORIZATION_TOKENS.name;
        warn!(error = %e, query, "retention failed");
    }

    for (days, prunes) in groups {
        if days > 0 {
            prune_all(
                &ctx.worker_db,
                prunes,
                now - chrono::Duration::days(i64::from(days)),
            )
            .await;
        }
    }

    let answer_cutoff = now - chrono::Duration::seconds(NARINFO_CACHE_LIFETIME.as_secs() as i64);
    if let Err(e) = prune_stale_upstream_narinfo_answers(&ctx.worker_db, answer_cutoff).await {
        let query = PRUNE_STALE_UPSTREAM_NARINFO_ANSWERS_SQL.name;
        warn!(error = %e, query, "retention failed");
    }

    debug!("retention pass complete");
}

pub async fn prune_stale_upstream_narinfo_answers<C: ConnectionTrait>(
    db: &C,
    cutoff: NaiveDateTime,
) -> Result<u64, DbErr> {
    prune_in_batches(db, &PRUNE_STALE_UPSTREAM_NARINFO_ANSWERS_SQL, cutoff).await
}

async fn prune_all<C: ConnectionTrait>(db: &C, prunes: &[&Query], cutoff: NaiveDateTime) {
    for prune in prunes {
        match prune_in_batches(db, prune, cutoff).await {
            Ok(0) => {}
            Ok(rows) => debug!(query = prune.name, rows, "retention pruned"),
            Err(e) => warn!(error = %e, query = prune.name, "retention failed"),
        }
    }
}

async fn prune_in_batches<C: ConnectionTrait>(
    db: &C,
    prune: &Query,
    cutoff: NaiveDateTime,
) -> Result<u64, DbErr> {
    let mut pruned = 0;
    loop {
        let rows = db
            .execute_raw(prune.bind([cutoff.into(), PRUNE_BATCH.into()]))
            .await?
            .rows_affected();
        pruned += rows;
        if rows < PRUNE_BATCH as u64 {
            return Ok(pruned);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::{mock_db, raw_statements};
    use sea_orm::{MockExecResult, Statement, Value};

    fn affected(rows: &[u64]) -> Vec<MockExecResult> {
        rows.iter()
            .map(|&rows_affected| MockExecResult {
                last_insert_id: 0,
                rows_affected,
            })
            .collect()
    }

    fn deleting<'a>(log: &'a [Statement], table: &str) -> Option<&'a Statement> {
        let prefix = format!("DELETE FROM {table} ");
        log.iter().find(|s| s.sql.starts_with(&prefix))
    }

    fn cutoff(stmt: &Statement) -> Value {
        stmt.values.as_ref().expect("bound statement").0[0].clone()
    }

    #[tokio::test]
    async fn each_history_is_pruned_past_its_own_setting() {
        let db = mock_db()
            .append_query_results([
                Vec::<gradient_entity::metric_aggregation_end_time::Model>::new(),
            ])
            .append_exec_results(affected(&[0; 20]))
            .into_connection();
        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        let now = gradient_types::now();
        let days = |n| Value::from(now - chrono::Duration::days(n));
        let history = days(i64::from(ctx.config.server.retention_days));
        let raw = days(i64::from(ctx.config.metrics_args.retention_raw_days));

        run_retention(&ctx, now).await;

        drop(ctx);
        let log = raw_statements(pool.into_transaction_log());
        for table in [
            "dispatched_job",
            "pending_delivery",
            "worker_connection",
            "webhook_delivery",
            "task_action_delivery",
            "session",
            "cli_device_authorization",
            "admin_task",
            "audit_log",
            "derivation_metric",
            "cluster_job",
        ] {
            let stmt = deleting(&log, table).unwrap_or_else(|| panic!("{table}: {log:?}"));
            assert_eq!(cutoff(stmt), history, "{table}");
        }
        for table in [
            "phase_event",
            "worker_sample",
            "cache_metric",
            "upstream_metric",
        ] {
            let stmt = deleting(&log, table).unwrap_or_else(|| panic!("{table}: {log:?}"));
            assert_eq!(cutoff(stmt), raw, "{table}");
        }
        let answers = deleting(&log, "upstream_narinfo").unwrap_or_else(|| panic!("{log:?}"));
        assert_eq!(
            cutoff(answers),
            Value::from(now - chrono::Duration::seconds(NARINFO_CACHE_LIFETIME.as_secs() as i64))
        );
        let token_sweep = log
            .iter()
            .find(|s| {
                s.sql
                    .starts_with("UPDATE cli_device_authorization SET token = NULL")
            })
            .unwrap_or_else(|| panic!("token sweep: {log:?}"));
        assert_eq!(cutoff(token_sweep), Value::from(now));
    }
    #[tokio::test]
    async fn retention_prunes_old_build_history_rows_also_when_their_derivation_was_collected() {
        use gradient_entity::derivation_metric;
        use gradient_types::{DerivationId, DerivationMetricId};
        use sea_orm::EntityTrait;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        let now = gradient_types::now();
        let cutoff = now - chrono::Duration::days(90);
        let mut kept = Vec::new();
        for created_at in [cutoff - chrono::Duration::days(1), now] {
            let row = crate::rows::insert::<derivation_metric::Entity, _>(
                &conn,
                derivation_metric::Model {
                    id: DerivationMetricId::now_v7(),
                    derivation: DerivationId::now_v7(),
                    architecture: "x86_64-linux".into(),
                    worker_id: "worker".into(),
                    created_at,
                    ..Default::default()
                },
            )
            .await
            .expect("a metric row of a collected derivation is written");
            kept.push(row);
        }

        prune_all(&conn, HISTORIES, cutoff).await;

        let remaining = derivation_metric::Entity::find()
            .all(&conn)
            .await
            .expect("the metric rows are read");
        assert_eq!(remaining, kept.split_off(1));
        db.finish().await;
    }

    #[tokio::test]
    async fn retention_keeps_recent_learned_results_and_attributes_with_user_rules() {
        use crate::attribute_build_learning::{
            AttributeLearningChange, save_target_learning, set_path_rule,
        };
        use gradient_types::{
            AttributeBuildLearningId, EAttributeBuildLearning, EvaluationId,
            MAttributeBuildLearning, PathChangeRule,
        };

        let evaluation = EvaluationId::now_v7();
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation)
            .into_database()
            .await;
        let conn = db.connection();
        let project = db.project_of(evaluation).await;
        let now = gradient_types::now();
        let cutoff = now - chrono::Duration::days(90);
        let old = cutoff - chrono::Duration::days(1);
        for (attribute, counted_at) in [
            ("old", Some(old)),
            ("never-counted", None),
            ("old-with-rule", Some(old)),
            ("recent", Some(now)),
        ] {
            let learning = MAttributeBuildLearning {
                id: AttributeBuildLearningId::now_v7(),
                project,
                attribute: attribute.into(),
                created_at: old,
                gradient_last_counted_at: counted_at,
                ..Default::default()
            };
            let id = learning.id;
            save_target_learning(&conn, &learning, false, |_| {
                Some(AttributeLearningChange {
                    learning: learning.clone(),
                    ..Default::default()
                })
            })
            .await
            .unwrap();
            if attribute == "old-with-rule" {
                set_path_rule(&conn, id, "docs", PathChangeRule::IgnorePathChanges)
                    .await
                    .unwrap();
            }
        }

        prune_all(&conn, &[&PRUNE_ATTRIBUTE_BUILD_LEARNING], cutoff).await;

        let mut kept: Vec<String> = db
            .rows::<EAttributeBuildLearning>()
            .await
            .into_iter()
            .map(|learning| learning.attribute)
            .collect();
        kept.sort();
        assert_eq!(kept, ["old-with-rule", "recent"]);
        db.finish().await;
    }

    #[tokio::test]
    async fn retention_prunes_old_or_orphaned_finished_cluster_jobs_and_only_superseded_open_worker_connections()
     {
        use gradient_entity::cluster_job::Model as ClusterJob;
        use gradient_entity::cluster_member::Model as ClusterMember;
        use gradient_entity::worker_connection::Model as WorkerConnection;
        use gradient_types::{ClusterJobId, ClusterMemberId, WorkerConnectionId};

        let evaluations = [(); 3].map(|_| gradient_types::EvaluationId::now_v7());
        let db = evaluations
            .iter()
            .fold(gradient_fixtures::shape::shape(), |seed, e| {
                seed.evaluation(*e)
            })
            .into_database()
            .await;
        let mut members = evaluations.into_iter();
        let conn = db.connection();
        let now = gradient_types::now();
        let (old, fresh) = (now - chrono::Duration::days(2), now);
        let cutoff = now - chrono::Duration::days(1);

        let mut jobs = Vec::new();
        for (status, updated_at, has_member) in [
            (ClusterJobStatus::Completed, old, true),
            (ClusterJobStatus::Completed, fresh, true),
            (ClusterJobStatus::Completed, fresh, false),
            (ClusterJobStatus::Running, old, false),
            (ClusterJobStatus::Queued, old, true),
        ] {
            let id = ClusterJobId::now_v7();
            jobs.push(id);
            crate::rows::insert::<gradient_entity::cluster_job::Entity, _>(
                &conn,
                ClusterJob {
                    id,
                    status,
                    created_at: updated_at,
                    updated_at,
                    ..Default::default()
                },
            )
            .await
            .expect("the cluster job is written");
            if has_member {
                crate::rows::insert::<gradient_entity::cluster_member::Entity, _>(
                    &conn,
                    ClusterMember {
                        id: ClusterMemberId::now_v7(),
                        cluster_job: id,
                        role: "member".into(),
                        evaluation: members.next(),
                        ..Default::default()
                    },
                )
                .await
                .expect("the member is written");
            }
        }

        let mut connections = Vec::new();
        for (worker, connected_at, disconnected_at) in [
            ("w1", old, Some(old)),
            ("w2", old, Some(fresh)),
            ("w3", old, Some(old)),
            ("w3", fresh, None),
            ("w4", old, None),
        ] {
            let id = WorkerConnectionId::now_v7();
            connections.push(id);
            crate::rows::insert::<gradient_entity::worker_connection::Entity, _>(
                &conn,
                WorkerConnection {
                    id,
                    worker_id: worker.into(),
                    connected_at,
                    disconnected_at,
                    capabilities: serde_json::json!({}),
                    ..Default::default()
                },
            )
            .await
            .expect("the connection is written");
        }

        prune_all(
            &conn,
            &[&PRUNE_CLUSTER_JOB, &PRUNE_WORKER_CONNECTION],
            cutoff,
        )
        .await;

        let mut kept_jobs: Vec<_> = db
            .rows::<gradient_entity::cluster_job::Entity>()
            .await
            .into_iter()
            .map(|job| job.id)
            .collect();
        let mut kept_connections: Vec<_> = db
            .rows::<gradient_entity::worker_connection::Entity>()
            .await
            .into_iter()
            .map(|connection| connection.id)
            .collect();
        let mut expected_jobs = vec![jobs[1], jobs[3], jobs[4]];
        let mut expected_connections = vec![connections[1], connections[3], connections[4]];
        kept_jobs.sort();
        kept_connections.sort();
        expected_jobs.sort();
        expected_connections.sort();
        assert_eq!(kept_jobs, expected_jobs);
        assert_eq!(kept_connections, expected_connections);
        db.finish().await;
    }

    #[tokio::test]
    async fn minute_rows_expire_before_hour_rows_and_day_rows_only_without_their_project() {
        use gradient_entity::metric_rollup::Entity as MetricRollup;
        use gradient_types::EvaluationId;

        let evaluation = EvaluationId::now_v7();
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation)
            .into_database()
            .await;
        let existing = db.project_of(evaluation).await.to_string();
        let deleted = gradient_types::ProjectId::now_v7().to_string();
        for (granularity, days_ago, project) in [
            (0, 40, &existing),
            (0, 20, &existing),
            (1, 40, &existing),
            (1, 500, &existing),
            (2, 500, &existing),
            (2, 500, &deleted),
            (3, 500, &deleted),
            (2, 40, &deleted),
        ] {
            db.execute(&format!(
                "INSERT INTO metric_rollup (id, metric, granularity, bucket_start, scope, \
                 scope_hash, count, sum, min, max, sum_sq) VALUES (uuidv7(), 'builds.created', \
                 {granularity}, (now() AT TIME ZONE 'UTC') - interval '{days_ago} days', \
                 jsonb_build_object('project', '{project}'), {days_ago}, 1, 0, 0, 0, 0)"
            ))
            .await;
        }
        let (ctx, _) = crate::test_ctx::ctx(db.connection()).await;
        let now = gradient_types::now();
        let kept = || async {
            let mut kept: Vec<_> = db
                .rows::<MetricRollup>()
                .await
                .into_iter()
                .map(|row| (row.granularity as i16, row.scope_hash))
                .collect();
            kept.sort();
            kept
        };

        run_retention(&ctx, now).await;
        let before_recalculation = kept().await;
        crate::metrics::rollup_backfill::recalculate_past_rollups(&ctx, now)
            .await
            .expect("the recalculation runs");
        run_retention(&ctx, now).await;
        let after_recalculation: Vec<_> = kept().await;

        assert_eq!(
            before_recalculation,
            [(0, 20), (0, 40), (1, 40), (2, 40), (2, 500)]
        );
        assert!(
            !after_recalculation.contains(&(0, 40)),
            "{after_recalculation:?}"
        );
        assert!(
            after_recalculation.contains(&(0, 20)),
            "{after_recalculation:?}"
        );
        assert!(
            after_recalculation.contains(&(1, 40)),
            "{after_recalculation:?}"
        );
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }

    #[tokio::test]
    async fn a_full_batch_is_followed_by_another_until_one_comes_back_short() {
        let db = mock_db()
            .append_exec_results(affected(&[PRUNE_BATCH as u64, PRUNE_BATCH as u64, 7]))
            .into_connection();

        let pruned = prune_in_batches(&db, &PRUNE_SESSION, gradient_types::now())
            .await
            .expect("mocked deletes");

        assert_eq!(pruned, 2 * PRUNE_BATCH as u64 + 7);
        assert_eq!(db.into_transaction_log().len(), 3);
    }
}
