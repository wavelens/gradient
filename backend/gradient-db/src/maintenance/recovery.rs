/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::advisory_locks::LIVE_SERVER_LOCK_CLASS;
use crate::deliveries::pending::release_dead_instance_claims;
use crate::instance_event_batches::delete_event_batches_for_instance;
use crate::products::clear_dead_instance_references;
use crate::proxy_added_workers::DISCONNECTED_WORKER_TIMEOUT;
use crate::scheduling::cluster::{ClusterRecovery, close_ended_server_attempts};
use crate::server_instance::liveness_advisory_lock_is_held;
use crate::worker_connection::close_open_connections;
use gradient_entity::server_instance::{Column as CServerInstance, Entity as EServerInstance};
use gradient_entity::worker_connection::{Column as CWorkerConnection, ConnectionCloseReason};
use gradient_types::ServerInstanceId;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, QueryFilter,
    QuerySelect, TransactionTrait,
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct EndedServerProcess {
    pub server_instance: Option<ServerInstanceId>,
    pub connections_closed: u64,
    pub clusters: ClusterRecovery,
    pub pending_deliveries_made_due: u64,
    pub evaluation_holds_released: u64,
    pub deletes_ended: u64,
}

crate::sql_fn! {
    TRY_SERVER_PROCESS_LIVENESS_LOCK_SQL = || format!(
        "SELECT pg_try_advisory_xact_lock({LIVE_SERVER_LOCK_CLASS}, $1::int4) AS locked"
    ),
        params = [Int(1)],
        tier = Hot;
}

fn jobs_held_until(reclaim_grace: Duration) -> Result<Expr, DbErr> {
    let grace =
        chrono::TimeDelta::from_std(reclaim_grace).map_err(|e| DbErr::Custom(e.to_string()))?;
    let now = gradient_types::now();
    Ok(Expr::cust_with_values(
        r#"CASE WHEN "worker_connection"."proxy_worker_id" IS NULL THEN $1::timestamp ELSE $2::timestamp END"#,
        [now + grace, now + DISCONNECTED_WORKER_TIMEOUT],
    ))
}

#[derive(Debug)]
pub struct FreeLockSince {
    min_age: Duration,
    first_seen: Mutex<HashMap<ServerInstanceId, Instant>>,
}

impl FreeLockSince {
    pub fn new(min_age: Duration) -> Self {
        Self {
            min_age,
            first_seen: Mutex::new(HashMap::new()),
        }
    }

    fn take_instances_with_expired_free_locks(
        &self,
        free: &[(ServerInstanceId, i32)],
    ) -> Vec<(ServerInstanceId, i32)> {
        let now = Instant::now();
        let mut first_seen = self
            .first_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        first_seen.retain(|id, _| free.iter().any(|(free, _)| free == id));
        free.iter()
            .copied()
            .filter(|(id, _)| {
                now.duration_since(*first_seen.entry(*id).or_insert(now)) >= self.min_age
            })
            .collect()
    }
}

pub async fn end_dead_instances<C>(
    db: &C,
    reclaim_grace: Duration,
    lock_free: &FreeLockSince,
) -> Result<Vec<EndedServerProcess>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction> + ConnectionTrait,
{
    let mut ended: Vec<EndedServerProcess> =
        close_connections_without_server_instance(db, reclaim_grace)
            .await?
            .into_iter()
            .collect();
    let candidates: Vec<(ServerInstanceId, i32)> = EServerInstance::find()
        .select_only()
        .column(CServerInstance::Id)
        .column(CServerInstance::LockNumber)
        .filter(CServerInstance::EndedAt.is_null())
        .filter(Expr::cust(format!(
            "NOT {}",
            liveness_advisory_lock_is_held("\"server_instance\".\"lock_number\"")
        )))
        .into_tuple()
        .all(db)
        .await?;
    for (id, lock_number) in lock_free.take_instances_with_expired_free_locks(&candidates) {
        if let Some(process) = end_dead_instance(db, id, lock_number, reclaim_grace).await? {
            ended.push(process);
        }
    }

    Ok(ended)
}

async fn end_dead_instance<C>(
    db: &C,
    server_instance: ServerInstanceId,
    lock_number: i32,
    reclaim_grace: Duration,
) -> Result<Option<EndedServerProcess>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let txn = db.begin().await?;
    let locked = txn
        .query_one_raw(TRY_SERVER_PROCESS_LIVENESS_LOCK_SQL.bind([lock_number.into()]))
        .await?
        .map(|r| r.try_get::<bool>("", "locked"))
        .transpose()?
        .unwrap_or(false);
    let ended = locked
        && EServerInstance::update_many()
            .col_expr(CServerInstance::EndedAt, Expr::value(gradient_types::now()))
            .filter(CServerInstance::Id.eq(server_instance))
            .filter(CServerInstance::EndedAt.is_null())
            .exec(&txn)
            .await?
            .rows_affected
            == 1;
    if !ended {
        txn.rollback().await?;
        return Ok(None);
    }

    let mut ended =
        close_instance_connections_and_attempts(&txn, server_instance, reclaim_grace).await?;
    ended.pending_deliveries_made_due = release_dead_instance_claims(&txn, server_instance).await?;
    delete_event_batches_for_instance(&txn, server_instance).await?;
    ended.evaluation_holds_released =
        crate::evaluation_hold_queries::delete_for_instance(&txn, server_instance).await?;
    ended.deletes_ended = clear_dead_instance_references(&txn, server_instance).await?;
    txn.commit().await?;

    Ok(Some(ended))
}

pub async fn close_instance_connections_and_attempts<C: ConnectionTrait>(
    db: &C,
    server_instance: ServerInstanceId,
    reclaim_grace: Duration,
) -> Result<EndedServerProcess, DbErr> {
    let connections_closed = close_open_connections(
        db,
        CWorkerConnection::ServerInstance.eq(server_instance),
        ConnectionCloseReason::ServerEnded,
        jobs_held_until(reclaim_grace)?,
    )
    .await?;
    let clusters = close_ended_server_attempts(db, Some(server_instance)).await?;

    Ok(EndedServerProcess {
        server_instance: Some(server_instance),
        connections_closed,
        clusters,
        pending_deliveries_made_due: 0,
        evaluation_holds_released: 0,
        deletes_ended: 0,
    })
}

async fn close_connections_without_server_instance<C>(
    db: &C,
    reclaim_grace: Duration,
) -> Result<Option<EndedServerProcess>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let txn = db.begin().await?;
    let connections_closed = close_open_connections(
        &txn,
        CWorkerConnection::ServerInstance.is_null(),
        ConnectionCloseReason::ServerEnded,
        jobs_held_until(reclaim_grace)?,
    )
    .await?;
    let clusters = close_ended_server_attempts(&txn, None).await?;
    txn.commit().await?;

    let ended = EndedServerProcess {
        server_instance: None,
        connections_closed,
        clusters,
        pending_deliveries_made_due: 0,
        evaluation_holds_released: 0,
        deletes_ended: 0,
    };
    Ok((ended != EndedServerProcess::default()).then_some(ended))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server_instance::{
        ServerInstanceRow, SharedServerSettings, register_server_instance,
    };
    use gradient_entity::ids::WorkerConnectionId;
    use gradient_entity::server_instance::Model as MServerInstance;
    use gradient_entity::worker_connection::{
        Entity as EWorkerConnection, Model as MWorkerConnection,
    };
    use gradient_fixtures::shape::shape;
    use gradient_util::shutdown::Shutdown;

    const GRACE: Duration = Duration::from_secs(600);

    fn identity(storage: &str) -> ServerInstanceRow {
        ServerInstanceRow {
            host_name: "host".into(),
            version: "test".into(),
            storage_identity: storage.into(),
            secrets_fingerprint: "fingerprint".into(),
            state_file_hash: None,
            shared_database_settings: SharedServerSettings::default(),
        }
    }

    async fn open_connection(
        conn: &impl ConnectionTrait,
        worker: &str,
        server_instance: Option<ServerInstanceId>,
    ) -> WorkerConnectionId {
        crate::rows::insert::<EWorkerConnection, _>(
            conn,
            MWorkerConnection {
                id: WorkerConnectionId::now_v7(),
                worker_id: worker.into(),
                connected_at: gradient_types::now(),
                capabilities: serde_json::json!({}),
                server_instance,
                ..Default::default()
            },
        )
        .await
        .expect("the connection is written")
        .id
    }

    #[tokio::test]
    async fn an_ended_instance_releases_its_claimed_outbox_rows_at_once() {
        use crate::deliveries::pending::{
            DeliveryLocation, Outcome, PendingDeliveryKind, claim_due, enqueue, mark,
        };
        use gradient_entity::pending_delivery::Entity as EPendingDelivery;

        let db = shape().into_database().await;
        let conn = db.connection();
        let dead = crate::rows::insert::<EServerInstance, _>(
            &conn,
            MServerInstance {
                id: ServerInstanceId::now_v7(),
                lock_number: 1_000_001,
                started_at: gradient_types::now(),
                ended_at: None,
                host_name: "host".into(),
                version: "test".into(),
                storage_identity: "local:dead".into(),
                secrets_fingerprint: "fingerprint".into(),
                state_file_hash: None,
                shared_database_settings: None,
            },
        )
        .await
        .expect("the dead instance is written")
        .id;
        let other = ServerInstanceId::now_v7();
        for key in ["delivered", "leased"] {
            enqueue(
                &conn,
                PendingDeliveryKind::Event,
                key.into(),
                serde_json::json!({}),
            )
            .await
            .expect("the row is written");
        }
        let claimed = claim_due(&conn, DeliveryLocation::Internal, 8, dead)
            .await
            .expect("the rows are claimed");
        let delivered = claimed
            .iter()
            .find(|row| row.key == "delivered")
            .expect("the delivered row")
            .clone();
        mark(&conn, &[(delivered, Outcome::Delivered)])
            .await
            .expect("the outcome is written");
        enqueue(
            &conn,
            PendingDeliveryKind::Event,
            "other".into(),
            serde_json::json!({}),
        )
        .await
        .expect("the row is written");
        claim_due(&conn, DeliveryLocation::Internal, 8, other)
            .await
            .expect("the row is claimed");

        let ended = end_dead_instances(&conn, GRACE, &FreeLockSince::new(Duration::ZERO))
            .await
            .expect("the pass runs");
        let due_again = claim_due(
            &conn,
            DeliveryLocation::Internal,
            8,
            ServerInstanceId::now_v7(),
        )
        .await
        .expect("the claim runs");
        let rows = db.rows::<EPendingDelivery>().await;
        db.finish().await;

        assert_eq!(
            ended
                .iter()
                .map(|e| (e.server_instance, e.pending_deliveries_made_due))
                .collect::<Vec<_>>(),
            [(Some(dead), 1)]
        );
        assert_eq!(
            due_again
                .iter()
                .map(|row| row.key.as_str())
                .collect::<Vec<_>>(),
            ["leased"]
        );
        let claimed_by = |key: &str| {
            rows.iter()
                .find(|row| row.key == key)
                .expect("the row")
                .claimed_by
        };
        assert_eq!(claimed_by("delivered"), None);
        assert_eq!(claimed_by("other"), Some(other));
    }

    #[tokio::test]
    async fn only_an_instance_whose_lock_is_free_ends_with_its_own_connections() {
        let db = shape().into_database().await;
        let conn = db.connection();
        let shutdown = Shutdown::new();
        let live = register_server_instance(&conn, identity("s3:bucket"), &shutdown)
            .await
            .expect("the instance registers");
        let refused = register_server_instance(&conn, identity("local:other"), &shutdown).await;
        let dead = crate::rows::insert::<EServerInstance, _>(
            &conn,
            MServerInstance {
                id: ServerInstanceId::now_v7(),
                lock_number: 1_000_000,
                started_at: gradient_types::now(),
                ended_at: None,
                host_name: "host".into(),
                version: "test".into(),
                storage_identity: "local:other".into(),
                secrets_fingerprint: "fingerprint".into(),
                state_file_hash: None,
                shared_database_settings: None,
            },
        )
        .await
        .expect("the dead instance is written")
        .id;
        let on_live = open_connection(&conn, "w1", Some(live.id())).await;
        let on_dead = open_connection(&conn, "w2", Some(dead)).await;
        let unowned = open_connection(&conn, "w3", None).await;

        let ended = end_dead_instances(&conn, GRACE, &FreeLockSince::new(Duration::ZERO))
            .await
            .expect("the pass runs");
        let again = end_dead_instances(&conn, GRACE, &FreeLockSince::new(Duration::ZERO))
            .await
            .expect("the pass runs");
        let rows = |id| {
            let db = &db;
            async move {
                db.find::<EWorkerConnection>(id)
                    .await
                    .expect("the connection")
            }
        };
        let (live_row, dead_row, unowned_row) = (
            rows(on_live).await,
            rows(on_dead).await,
            rows(unowned).await,
        );
        let instances = db.rows::<EServerInstance>().await;
        live.release_lock_and_close_connection()
            .await
            .expect("the lock is released");
        let after_release = end_dead_instances(&conn, GRACE, &FreeLockSince::new(Duration::ZERO))
            .await
            .expect("the pass runs");
        let live_row_after_release = rows(on_live).await;
        shutdown.cancel();
        db.finish().await;

        assert!(refused.is_err(), "a different storage refuses to start");
        assert_eq!(
            ended
                .iter()
                .map(|e| (e.server_instance, e.connections_closed))
                .collect::<Vec<_>>(),
            [(None, 1), (Some(dead), 1)]
        );
        assert!(again.is_empty());
        assert!(live_row.disconnected_at.is_none());
        for row in [&dead_row, &unowned_row] {
            assert!(row.disconnected_at.is_some());
            assert_eq!(row.reason, Some(ConnectionCloseReason::ServerEnded));
            assert!(row.jobs_held_until > row.disconnected_at);
        }
        let ended_ids: Vec<_> = instances
            .iter()
            .filter(|i| i.ended_at.is_some())
            .map(|i| i.id)
            .collect();
        assert_eq!(ended_ids, [dead]);
        assert_eq!(
            after_release
                .iter()
                .map(|e| (e.server_instance, e.connections_closed))
                .collect::<Vec<_>>(),
            [(Some(live.id()), 1)]
        );
        assert_eq!(
            live_row_after_release.reason,
            Some(ConnectionCloseReason::ServerEnded)
        );
        assert!(live_row_after_release.jobs_held_until > live_row_after_release.disconnected_at);
    }

    #[tokio::test]
    async fn jobs_of_added_workers_are_held_two_minutes_after_the_end_of_their_instance() {
        let db = shape().into_database().await;
        let conn = db.connection();
        let own = open_connection(&conn, "w1", None).await;
        let added = open_connection(&conn, "w2", None).await;
        db.execute(&format!(
            "UPDATE worker_connection SET proxy_worker_id = 'proxy' WHERE id = '{}'",
            added.into_inner()
        ))
        .await;

        end_dead_instances(
            &conn,
            Duration::from_secs(600),
            &FreeLockSince::new(Duration::ZERO),
        )
        .await
        .expect("the pass runs");

        let mut held_seconds = Vec::new();
        for id in [own, added] {
            let row = db
                .find::<EWorkerConnection>(id)
                .await
                .expect("the connection");
            let hold = row.jobs_held_until.expect("a hold")
                - row.disconnected_at.expect("the connection is closed");
            held_seconds.push((hold.as_seconds_f64() / 10.0).round() * 10.0);
        }
        db.finish().await;
        assert_eq!(held_seconds, [600.0, 120.0]);
    }

    #[test]
    fn an_instance_counts_as_dead_only_after_its_lock_stayed_free_for_the_minimum_age() {
        let (a, b) = (ServerInstanceId::now_v7(), ServerInstanceId::now_v7());
        let min_age = Duration::from_millis(50);
        let free_since = FreeLockSince::new(min_age);

        let first = free_since.take_instances_with_expired_free_locks(&[(a, 1), (b, 2)]);
        std::thread::sleep(min_age);
        let after_min_age_without_b = free_since.take_instances_with_expired_free_locks(&[(a, 1)]);
        let b_seen_again = free_since.take_instances_with_expired_free_locks(&[(a, 1), (b, 2)]);

        assert!(first.is_empty());
        assert_eq!(after_min_age_without_b, [(a, 1)]);
        assert_eq!(b_seen_again, [(a, 1)]);
    }

    #[tokio::test]
    async fn an_ended_instance_loses_its_event_batches_and_other_instances_keep_theirs() {
        use crate::instance_event_batches::tests::{
            insert_empty_event_batch, read_distinct_instance_ids,
        };

        let db = shape().into_database().await;
        let conn = db.connection();
        let dead = crate::rows::insert::<EServerInstance, _>(
            &conn,
            MServerInstance {
                id: ServerInstanceId::now_v7(),
                lock_number: 1_000_002,
                started_at: gradient_types::now(),
                ended_at: None,
                host_name: "host".into(),
                version: "test".into(),
                storage_identity: "local:dead".into(),
                secrets_fingerprint: "fingerprint".into(),
                state_file_hash: None,
                shared_database_settings: None,
            },
        )
        .await
        .expect("the dead instance is written")
        .id;
        let other = ServerInstanceId::now_v7();
        for number in 1..=2 {
            insert_empty_event_batch(&conn, dead, number).await;
        }
        insert_empty_event_batch(&conn, other, 1).await;

        let ended = end_dead_instances(&conn, GRACE, &FreeLockSince::new(Duration::ZERO))
            .await
            .expect("the pass runs");
        let remaining = read_distinct_instance_ids(&conn).await;
        db.finish().await;

        assert_eq!(
            ended.iter().map(|e| e.server_instance).collect::<Vec<_>>(),
            [Some(dead)]
        );
        assert_eq!(remaining, [other]);
    }

    #[tokio::test]
    async fn an_ended_instance_releases_its_evaluation_holds_and_other_holds_stay() {
        use crate::evaluation_hold_queries::{
            insert_evaluation_hold_ignore_existing, other_instance_holds_evaluation,
        };
        use gradient_types::EvaluationId;

        let db = shape().into_database().await;
        let conn = db.connection();
        let dead = crate::rows::insert::<EServerInstance, _>(
            &conn,
            MServerInstance {
                id: ServerInstanceId::now_v7(),
                lock_number: 1_000_003,
                started_at: gradient_types::now(),
                ended_at: None,
                host_name: "host".into(),
                version: "test".into(),
                storage_identity: "local:dead".into(),
                secrets_fingerprint: "fingerprint".into(),
                state_file_hash: None,
                shared_database_settings: None,
            },
        )
        .await
        .expect("the dead instance is written")
        .id;
        let (other, reader) = (ServerInstanceId::now_v7(), ServerInstanceId::now_v7());
        let (held_by_dead, held_by_both) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        for (evaluation, instance) in [
            (held_by_dead, dead),
            (held_by_both, dead),
            (held_by_both, other),
        ] {
            insert_evaluation_hold_ignore_existing(&conn, evaluation, instance)
                .await
                .expect("the hold is written");
        }

        let ended = end_dead_instances(&conn, GRACE, &FreeLockSince::new(Duration::ZERO))
            .await
            .expect("the pass runs");
        let dead_hold_left = other_instance_holds_evaluation(&conn, held_by_dead, reader)
            .await
            .expect("the holds are read");
        let shared_hold_left = other_instance_holds_evaluation(&conn, held_by_both, reader)
            .await
            .expect("the holds are read");
        db.finish().await;

        assert_eq!(
            ended
                .iter()
                .map(|e| (e.server_instance, e.evaluation_holds_released))
                .collect::<Vec<_>>(),
            [(Some(dead), 2)]
        );
        assert!(!dead_hold_left);
        assert!(shared_hold_left, "the hold of the live instance stays");
    }

    #[tokio::test]
    async fn an_ended_instance_no_longer_blocks_a_task_and_project_it_was_deleting() {
        use gradient_types::{EProject, ETask, EvaluationId};

        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .evaluation(EvaluationId::now_v7())
            .into_database()
            .await;
        let conn = db.connection();
        let dead = crate::rows::insert::<EServerInstance, _>(
            &conn,
            MServerInstance {
                id: ServerInstanceId::now_v7(),
                lock_number: 1_000_004,
                started_at: gradient_types::now(),
                ended_at: None,
                host_name: "host".into(),
                version: "test".into(),
                storage_identity: "local:dead".into(),
                secrets_fingerprint: "fingerprint".into(),
                state_file_hash: None,
                shared_database_settings: None,
            },
        )
        .await
        .expect("the dead instance is written")
        .id;
        let other = ServerInstanceId::now_v7();
        let tasks = db.rows::<ETask>().await;
        for (task, server) in [(&tasks[0], dead), (&tasks[1], other)] {
            for (table, id) in [
                ("task", task.id.to_string()),
                ("project", task.project.to_string()),
            ] {
                db.execute(&format!(
                    "UPDATE {table} SET deleting_server_instance = '{server}', deleting_run_id = '{server}' WHERE id = '{id}'"
                ))
                .await;
            }
        }

        let ended = end_dead_instances(&conn, GRACE, &FreeLockSince::new(Duration::ZERO))
            .await
            .expect("the pass runs");
        let task_marks = db.rows::<ETask>().await;
        let project_marks = db.rows::<EProject>().await;
        db.finish().await;

        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].deletes_ended, 2);
        let left = task_marks
            .iter()
            .map(|task| (task.deleting_server_instance, task.deleting_run_id))
            .chain(
                project_marks
                    .iter()
                    .map(|project| (project.deleting_server_instance, project.deleting_run_id)),
            )
            .filter(|mark| *mark != (None, None));
        let other = (Some(other), Some(other.into_inner()));
        assert_eq!(left.collect::<Vec<_>>(), [other, other]);
    }
}
