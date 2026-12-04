/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::Duration;

use crate::advisory_locks::LIVE_SERVER_LOCK_CLASS;
use crate::deliveries::pending::release_dead_instance_claims;
use crate::instance_event_batches::delete_event_batches_for_instance;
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
    Ok(Expr::value(gradient_types::now() + grace))
}

pub async fn end_dead_instances<C>(
    db: &C,
    reclaim_grace: Duration,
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
    for (id, lock_number) in candidates {
        if let Some(process) = end_dead_instance(db, id, lock_number, reclaim_grace).await? {
            ended.push(process);
        }
    }

    Ok(ended)
}

pub async fn end_dead_instance<C>(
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
    };
    Ok((ended != EndedServerProcess::default()).then_some(ended))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server_instance::{ServerInstanceRow, register_server_instance};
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
        use crate::deliveries::pending::{Outcome, PendingDeliveryKind, claim_due, enqueue, mark};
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
        let claimed = claim_due(&conn, 8, dead)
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
        claim_due(&conn, 8, other)
            .await
            .expect("the row is claimed");

        let ended = end_dead_instances(&conn, GRACE)
            .await
            .expect("the pass runs");
        let due_again = claim_due(&conn, 8, ServerInstanceId::now_v7())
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
            },
        )
        .await
        .expect("the dead instance is written")
        .id;
        let on_live = open_connection(&conn, "w1", Some(live.id())).await;
        let on_dead = open_connection(&conn, "w2", Some(dead)).await;
        let unowned = open_connection(&conn, "w3", None).await;

        let ended = end_dead_instances(&conn, GRACE)
            .await
            .expect("the pass runs");
        let again = end_dead_instances(&conn, GRACE)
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
        let released = live.release_lock_and_end_instance(&conn, GRACE).await;
        let live_ended = db
            .find::<EServerInstance>(live.id())
            .await
            .expect("the instance")
            .ended_at;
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
        assert!(released.expect("the release runs").is_some());
        assert!(live_ended.is_some());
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

        let ended = end_dead_instances(&conn, GRACE)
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
            evaluation_hold_exists, insert_evaluation_hold_ignore_existing,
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
            },
        )
        .await
        .expect("the dead instance is written")
        .id;
        let other = ServerInstanceId::now_v7();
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

        let ended = end_dead_instances(&conn, GRACE)
            .await
            .expect("the pass runs");
        let dead_hold_left = evaluation_hold_exists(&conn, held_by_dead)
            .await
            .expect("the holds are read");
        let shared_hold_left = evaluation_hold_exists(&conn, held_by_both)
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
}
