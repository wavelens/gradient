/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use gradient_entity::ids::{ServerInstanceId, WorkerConnectionId};
use gradient_entity::server_instance::Entity as EServerInstance;
use gradient_entity::worker_connection::{
    Column as CWorkerConnection, ConnectionCloseReason, Entity as EWorkerConnection,
    Model as MWorkerConnection,
};
use sea_orm::sea_query::{Expr, Value};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, JsonValue,
    PaginatorTrait, QueryFilter, QuerySelect, TransactionTrait,
};

pub async fn replace_worker_connection<C>(
    db: &C,
    row: MWorkerConnection,
    jobs_held_until: NaiveDateTime,
) -> Result<WorkerConnectionId, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let txn = db.begin().await?;
    close_open_connections(
        &txn,
        CWorkerConnection::WorkerId.eq(row.worker_id.as_str()),
        ConnectionCloseReason::Moved,
        Expr::value(jobs_held_until),
    )
    .await?;
    let id = crate::rows::insert::<EWorkerConnection, _>(&txn, row)
        .await?
        .id;
    txn.commit().await?;

    Ok(id)
}

pub async fn close_connection_and_hold_jobs<C: ConnectionTrait>(
    db: &C,
    connection: WorkerConnectionId,
    jobs_held_until: NaiveDateTime,
    reason: ConnectionCloseReason,
) -> Result<bool, DbErr> {
    let closed = close_open_connections(
        db,
        CWorkerConnection::Id.eq(connection),
        reason,
        Expr::value(jobs_held_until),
    )
    .await?;

    Ok(closed == 1)
}

crate::sql! {
    EXTEND_JOBS_HELD_UNTIL = r#"
UPDATE worker_connection
SET jobs_held_until = GREATEST(jobs_held_until, $2::timestamp)
WHERE id = $1
"#,
        params = [NewUuid, Now],
        tier = Sweep;
}

pub async fn set_jobs_held_until<C: ConnectionTrait>(
    db: &C,
    connection: WorkerConnectionId,
    jobs_held_until: NaiveDateTime,
) -> Result<(), DbErr> {
    db.execute_raw(EXTEND_JOBS_HELD_UNTIL.bind([
        Value::Uuid(Some(connection.into_inner())),
        jobs_held_until.into(),
    ]))
    .await?;
    Ok(())
}

pub(crate) async fn close_open_connections<C: ConnectionTrait>(
    db: &C,
    scope: Expr,
    reason: ConnectionCloseReason,
    jobs_held_until: Expr,
) -> Result<u64, DbErr> {
    let res = EWorkerConnection::update_many()
        .col_expr(
            CWorkerConnection::DisconnectedAt,
            Expr::value(gradient_types::now()),
        )
        .col_expr(CWorkerConnection::Reason, Expr::value(reason))
        .col_expr(CWorkerConnection::JobsHeldUntil, jobs_held_until)
        .filter(scope)
        .filter(CWorkerConnection::DisconnectedAt.is_null())
        .exec(db)
        .await?;

    Ok(res.rows_affected)
}

pub async fn has_open_connection<C: ConnectionTrait>(
    db: &C,
    worker_id: &str,
) -> Result<bool, DbErr> {
    Ok(EWorkerConnection::find()
        .filter(CWorkerConnection::WorkerId.eq(worker_id))
        .filter(CWorkerConnection::DisconnectedAt.is_null())
        .count(db)
        .await?
        > 0)
}

pub(crate) fn newest_connection_subquery(worker: &str) -> String {
    format!(
        "(SELECT newest.proxy_worker_id, newest.display_name, newest.connected_at, newest.disconnected_at \
          FROM worker_connection newest WHERE newest.worker_id = {worker} \
          ORDER BY newest.connected_at DESC LIMIT 1)"
    )
}

pub(crate) async fn connected_worker_ids_for_proxies<C: ConnectionTrait>(
    db: &C,
    proxies: &[String],
) -> Result<Vec<String>, DbErr> {
    if proxies.is_empty() {
        return Ok(Vec::new());
    }
    EWorkerConnection::find()
        .select_only()
        .column(CWorkerConnection::WorkerId)
        .filter(CWorkerConnection::ProxyWorkerId.is_in(proxies))
        .filter(CWorkerConnection::DisconnectedAt.is_null())
        .into_tuple()
        .all(db)
        .await
}

pub async fn is_connection_closed<C: ConnectionTrait>(
    db: &C,
    connection: WorkerConnectionId,
) -> Result<bool, DbErr> {
    Ok(EWorkerConnection::find_by_id(connection)
        .filter(CWorkerConnection::DisconnectedAt.is_not_null())
        .count(db)
        .await?
        > 0)
}

pub async fn connected_server_host<C: ConnectionTrait>(
    db: &C,
    worker_id: &str,
    this_server: ServerInstanceId,
) -> Result<Option<String>, DbErr> {
    let Some(server_instance) = EWorkerConnection::find()
        .select_only()
        .column(CWorkerConnection::ServerInstance)
        .filter(CWorkerConnection::WorkerId.eq(worker_id))
        .filter(CWorkerConnection::DisconnectedAt.is_null())
        .filter(CWorkerConnection::ServerInstance.ne(this_server))
        .into_tuple::<ServerInstanceId>()
        .one(db)
        .await?
    else {
        return Ok(None);
    };
    Ok(EServerInstance::find_by_id(server_instance)
        .one(db)
        .await?
        .map(|server| server.host_name))
}

pub async fn write_live_state_to_worker_row<C: ConnectionTrait>(
    db: &C,
    worker_id: &str,
    server_instance: ServerInstanceId,
    live_state: JsonValue,
) -> Result<u64, DbErr> {
    Ok(EWorkerConnection::update_many()
        .col_expr(
            CWorkerConnection::LiveState,
            Expr::value(live_state.clone()),
        )
        .filter(CWorkerConnection::WorkerId.eq(worker_id))
        .filter(CWorkerConnection::ServerInstance.eq(server_instance))
        .filter(CWorkerConnection::DisconnectedAt.is_null())
        .filter(Expr::cust_with_values(
            r#""live_state" IS DISTINCT FROM CAST($1 AS jsonb)"#,
            [Value::from(live_state)],
        ))
        .exec(db)
        .await?
        .rows_affected)
}

pub async fn load_other_instance_connection_states<C: ConnectionTrait>(
    db: &C,
    server_instance: ServerInstanceId,
) -> Result<Vec<(ServerInstanceId, JsonValue)>, DbErr> {
    EWorkerConnection::find()
        .select_only()
        .column(CWorkerConnection::ServerInstance)
        .column(CWorkerConnection::LiveState)
        .filter(CWorkerConnection::DisconnectedAt.is_null())
        .filter(CWorkerConnection::ServerInstance.ne(server_instance))
        .filter(CWorkerConnection::LiveState.is_not_null())
        .into_tuple::<(ServerInstanceId, JsonValue)>()
        .all(db)
        .await
}
