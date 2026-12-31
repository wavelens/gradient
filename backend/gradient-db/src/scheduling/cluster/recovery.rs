/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::membership::{abort_dead_queued_clusters, dead_member_of_cluster};
use crate::eval_costs::{load_eval_costs, record_last_five_times};
use crate::scheduling::assignment_record::abandon_open_returning_keys;
use crate::server_instance::find_other_running_servers;
use gradient_entity::cluster_attempt::{
    ClusterAttemptOutcome, Column as CClusterAttempt, Entity as EClusterAttempt,
};
use gradient_entity::cluster_job::{
    ClusterJobStatus, Column as CClusterJob, Entity as EClusterJob,
};
use gradient_entity::cluster_member::{Column as CClusterMember, Entity as EClusterMember};
use gradient_entity::dispatched_job::{Column as CDispatchedJob, Entity as EDispatchedJob};
use gradient_entity::eval_shard::EvalShardState;
use gradient_entity::eval_split::{Column as CEvalSplit, Entity as EEvalSplit};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::exec_job::{Column as CExecJob, Entity as EExecJob};
use gradient_entity::exec_job_attempt::{Column as CExecJobAttempt, Entity as EExecJobAttempt};
use gradient_entity::ids::{
    ClusterAttemptId, ClusterJobId, ClusterMemberId, DispatchedJobId, ExecJobId, ServerInstanceId,
    TaskId, WorkerConnectionId,
};
use gradient_entity::server_instance::{Column as CServerInstance, Entity as EServerInstance};
use gradient_entity::worker_connection::{
    Column as CWorkerConnection, Entity as EWorkerConnection,
};
use sea_orm::sea_query::{Expr, LockType, Query, SelectStatement};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, ExprTrait,
    FromQueryResult, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};
use std::collections::{HashMap, HashSet};

crate::sql_fn! {
    UNSUCCESSFUL_SPLIT_QUERY = || format!(
        "SELECT e.task, split.worker_count, \
             extract(epoch FROM $2::timestamp - c.created_at)::float8 * 1000 AS elapsed_ms \
         FROM cluster_job c JOIN eval_split split ON split.cluster_job = c.id \
             JOIN evaluation e ON e.id = split.evaluation \
         WHERE c.id = $1 AND split.worker_count IS NOT NULL AND e.task IS NOT NULL \
             AND e.status <> {aborted_evaluation} \
             AND (c.status IN ({queued}, {failed}) \
                 OR c.status = {completed} AND EXISTS (SELECT 1 FROM eval_shard s \
                     WHERE s.evaluation = e.id AND s.state = {failed_shard}))",
        aborted_evaluation = crate::sql::status::eval(EvaluationStatus::Aborted),
        queued = i16::from(ClusterJobStatus::Queued),
        failed = i16::from(ClusterJobStatus::Failed),
        completed = i16::from(ClusterJobStatus::Completed),
        failed_shard = i16::from(EvalShardState::Failed),
    ),
        params = [NewUuid, Now];
}

#[derive(Debug, FromQueryResult)]
struct IncompleteSplitRow {
    task: TaskId,
    worker_count: i16,
    elapsed_ms: f64,
}

const SPLIT_PLACE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requeue {
    No,
    WithinBudget,
    OutsideBudget,
}

fn retries_left() -> Expr {
    Expr::col(CClusterJob::Attempts)
        .sub(Expr::col(CClusterJob::AttemptsOutsideBudget))
        .lte(Expr::col(CClusterJob::RetryBudget))
}

fn counted_outside_budget() -> Expr {
    Expr::col(CClusterJob::AttemptsOutsideBudget).add(1)
}

fn split_planned_at() -> SelectStatement {
    Query::select()
        .expr(Expr::val(1))
        .from(EEvalSplit)
        .and_where(
            Expr::col((EEvalSplit, CEvalSplit::ClusterJob)).equals((EClusterJob, CClusterJob::Id)),
        )
        .and_where(Expr::col((EEvalSplit, CEvalSplit::PlannedAt)).is_not_null())
        .to_owned()
}

pub async fn requeue_cluster_job<C: ConnectionTrait>(
    db: &C,
    cluster: ClusterJobId,
    requeue: Requeue,
) -> Result<bool, DbErr> {
    let now = gradient_types::now();
    let place_deadline = chrono::TimeDelta::from_std(SPLIT_PLACE_TIMEOUT)
        .map_err(|e| DbErr::Custom(e.to_string()))?;
    let update = EClusterJob::update_many()
        .col_expr(
            CClusterJob::Status,
            Expr::value(i16::from(ClusterJobStatus::Queued)),
        )
        .col_expr(CClusterJob::UpdatedAt, Expr::value(now))
        .col_expr(
            CClusterJob::DissolveAfter,
            Expr::case(
                Expr::exists(split_planned_at()),
                Expr::value(now + place_deadline),
            )
            .finally(Expr::col(CClusterJob::DissolveAfter))
            .into(),
        )
        .filter(CClusterJob::Id.eq(cluster))
        .filter(CClusterJob::Status.eq(ClusterJobStatus::Running))
        .filter(Expr::exists(dead_member_of_cluster()).not());
    let update = match requeue {
        Requeue::No => return Ok(false),
        Requeue::WithinBudget => update.filter(retries_left()),
        Requeue::OutsideBudget => {
            update.col_expr(CClusterJob::AttemptsOutsideBudget, counted_outside_budget())
        }
    };

    Ok(update.exec(db).await?.rows_affected == 1)
}

pub async fn finish_cluster_job<C: ConnectionTrait>(
    db: &C,
    cluster: ClusterJobId,
    status: ClusterJobStatus,
) -> Result<bool, DbErr> {
    let res = EClusterJob::update_many()
        .col_expr(CClusterJob::Status, Expr::value(i16::from(status)))
        .col_expr(CClusterJob::UpdatedAt, Expr::value(gradient_types::now()))
        .filter(CClusterJob::Id.eq(cluster))
        .filter(CClusterJob::Status.is_in([ClusterJobStatus::Queued, ClusterJobStatus::Running]))
        .exec(db)
        .await?;

    Ok(res.rows_affected == 1)
}

/// Lock the row for the cluster job first. Any claims that are open at that moment become visible in
/// the next statement.
async fn lock_cluster_job_row(
    txn: &DatabaseTransaction,
    cluster: ClusterJobId,
) -> Result<bool, DbErr> {
    let queued_split = EClusterJob::find_by_id(cluster)
        .select_only()
        .column(CClusterJob::Id)
        .filter(CClusterJob::Status.eq(ClusterJobStatus::Queued))
        .filter(CClusterJob::DissolveAfter.is_not_null())
        .lock(LockType::Update)
        .into_tuple::<ClusterJobId>()
        .one(txn)
        .await?;
    if queued_split.is_none() {
        return Ok(false);
    }
    let open_attempts = EClusterAttempt::find()
        .filter(CClusterAttempt::ClusterJob.eq(cluster))
        .filter(CClusterAttempt::FinishedAt.is_null())
        .count(txn)
        .await?;

    Ok(open_attempts == 0)
}

pub async fn dissolve_unplaced_clusters<C>(
    db: &C,
    this_server: ServerInstanceId,
) -> Result<Vec<ClusterJobId>, DbErr>
where
    C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
{
    let due: Vec<ClusterJobId> = EClusterJob::find()
        .select_only()
        .column(CClusterJob::Id)
        .filter(CClusterJob::Status.eq(ClusterJobStatus::Queued))
        .filter(CClusterJob::DissolveAfter.lt(gradient_types::now()))
        .into_tuple()
        .all(db)
        .await?;
    let mut dissolved = Vec::new();
    for cluster in due {
        if !can_shrink_or_dissolve_split_cluster(db, cluster, this_server).await? {
            continue;
        }
        let txn = db.begin().await?;
        if lock_cluster_job_row(&txn, cluster).await? {
            record_unsuccessful_split_time(&txn, cluster).await?;
            EClusterJob::delete_by_id(cluster).exec(&txn).await?;
            dissolved.push(cluster);
        }
        txn.commit().await?;
    }

    Ok(dissolved)
}

pub(super) async fn is_split_planned(
    txn: &DatabaseTransaction,
    cluster: ClusterJobId,
) -> Result<bool, DbErr> {
    let planned = EClusterJob::find_by_id(cluster)
        .filter(Expr::exists(split_planned_at()))
        .one(txn)
        .await?;

    Ok(planned.is_some())
}

pub(super) async fn record_unsuccessful_split_time(
    txn: &DatabaseTransaction,
    cluster: ClusterJobId,
) -> Result<(), DbErr> {
    let query = UNSUCCESSFUL_SPLIT_QUERY.bind([cluster.into(), gradient_types::now().into()]);
    let Some(split) = IncompleteSplitRow::find_by_statement(query)
        .one(txn)
        .await?
    else {
        return Ok(());
    };
    let costs = load_eval_costs(txn, split.task).await?;
    let Some(single_worker_ms) = costs.single_worker_lower_median_ms() else {
        return Ok(());
    };
    let eval_ms = split.elapsed_ms + single_worker_ms;

    record_last_five_times(txn, split.task, split.worker_count, eval_ms).await
}

pub async fn can_shrink_or_dissolve_split_cluster<C: ConnectionTrait>(
    db: &C,
    cluster: ClusterJobId,
    this_server: ServerInstanceId,
) -> Result<bool, DbErr> {
    let creator = EClusterJob::find_by_id(cluster)
        .select_only()
        .column(CClusterJob::CreatorServerInstance)
        .into_tuple::<Option<ServerInstanceId>>()
        .one(db)
        .await?;
    match creator {
        None => Ok(false),
        Some(None) => Ok(true),
        Some(Some(creator)) => Ok(!find_other_running_servers(db, this_server)
            .await?
            .iter()
            .any(|server| server.id == creator)),
    }
}

pub async fn dissolve_split_cluster<C>(db: &C, cluster: ClusterJobId) -> Result<bool, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let txn = db.begin().await?;
    let mut deleted = 0;
    if lock_cluster_job_row(&txn, cluster).await? {
        deleted = EClusterJob::delete_many()
            .filter(CClusterJob::Id.eq(cluster))
            .filter(CClusterJob::Attempts.eq(0))
            .exec(&txn)
            .await?
            .rows_affected;
    }
    txn.commit().await?;

    Ok(deleted == 1)
}

pub async fn drop_split_companions<C>(
    db: &C,
    cluster: ClusterJobId,
    members: &[ClusterMemberId],
) -> Result<bool, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let txn = db.begin().await?;
    let changeable = lock_cluster_job_row(&txn, cluster).await?;
    if changeable {
        EClusterMember::delete_many()
            .filter(CClusterMember::ClusterJob.eq(cluster))
            .filter(CClusterMember::Id.is_in(members.iter().copied()))
            .filter(CClusterMember::Primary.eq(false))
            .filter(CClusterMember::EvalIndex.is_not_null())
            .exec(&txn)
            .await?;
    }
    txn.commit().await?;

    Ok(changeable)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ClusterRecovery {
    pub attempts_closed: u64,
    pub clusters_requeued: u64,
    pub clusters_aborted: u64,
    pub job_keys_to_requeue: Vec<String>,
}

fn attempt_owned_by(server_instance: Option<ServerInstanceId>) -> Expr {
    let rows = "SELECT 1 FROM dispatched_job dj \
         LEFT JOIN worker_connection wc ON wc.id = dj.worker_connection \
         WHERE dj.cluster_attempt = \"cluster_attempt\".\"id\"";
    match server_instance {
        Some(id) => Expr::cust_with_values(
            format!("EXISTS ({rows} AND wc.server_instance = $1)"),
            [sea_orm::Value::from(id.into_inner())],
        ),
        None => Expr::cust(format!("EXISTS ({rows} AND wc.server_instance IS NULL)")),
    }
}

const EVERY_MEMBER_RUNS_ITS_VM: &str = r#"NOT EXISTS (
SELECT 1 FROM cluster_member m
WHERE m.cluster_job = "cluster_attempt"."cluster_job"
  AND NOT EXISTS (
    SELECT 1 FROM dispatched_job d
    JOIN exec_job_attempt ea ON ea.assignment_id = d.id
    WHERE d.cluster_attempt = "cluster_attempt"."id" AND d.finished_at IS NULL
      AND ea.ended_at IS NULL AND ea.exec_job = m.exec_job))"#;

fn can_wait_for_workers() -> Expr {
    let running_without_dead_member = Query::select()
        .column(CClusterJob::Id)
        .from(EClusterJob)
        .and_where(
            Expr::col((EClusterJob, CClusterJob::Status)).eq(i16::from(ClusterJobStatus::Running)),
        )
        .and_where(Expr::exists(dead_member_of_cluster()).not())
        .to_owned();

    Expr::col((EClusterAttempt, CClusterAttempt::StartedAt))
        .is_not_null()
        .and(
            Expr::col((EClusterAttempt, CClusterAttempt::ClusterJob))
                .in_subquery(running_without_dead_member),
        )
        .and(Expr::cust(EVERY_MEMBER_RUNS_ITS_VM))
}

fn expired_hold_dispatch_on_stopped_instance() -> Expr {
    Expr::cust(
        "EXISTS (SELECT 1 FROM dispatched_job dj \
         JOIN worker_connection wc ON wc.id = dj.worker_connection \
         LEFT JOIN server_instance si ON si.id = wc.server_instance \
         WHERE dj.cluster_attempt = \"cluster_attempt\".\"id\" AND dj.finished_at IS NULL \
         AND wc.disconnected_at IS NOT NULL \
         AND (wc.jobs_held_until IS NULL OR wc.jobs_held_until <= (now() AT TIME ZONE 'UTC')) \
         AND (wc.server_instance IS NULL OR si.ended_at IS NOT NULL))",
    )
}

pub async fn close_ended_server_attempts<C: ConnectionTrait>(
    conn: &C,
    server_instance: Option<ServerInstanceId>,
) -> Result<ClusterRecovery, DbErr> {
    let attempts: Vec<(ClusterAttemptId, ClusterJobId)> = EClusterAttempt::find()
        .select_only()
        .column(CClusterAttempt::Id)
        .column(CClusterAttempt::ClusterJob)
        .filter(CClusterAttempt::FinishedAt.is_null())
        .filter(attempt_owned_by(server_instance))
        .filter(can_wait_for_workers().not())
        .into_tuple()
        .all(conn)
        .await?;

    close_attempts_for_requeue(conn, attempts).await
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldAttemptNode {
    pub assignment_id: DispatchedJobId,
    pub job_id: String,
    pub worker_id: String,
    pub cluster_job: ClusterJobId,
    pub role: String,
    pub primary: bool,
    pub node_index: i16,
    pub guest_address: Option<String>,
}

enum MultiNodeAttemptStatus {
    Closed,
    OwnedByLiveInstance,
    Held {
        cluster: ClusterJobId,
        nodes: Vec<HeldAttemptNode>,
        hold_expired: bool,
        can_wait: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconnectedNode<T> {
    pub connection: WorkerConnectionId,
    pub loaded_job: Option<T>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TakeOverOutcome<T> {
    Moved(Vec<(HeldAttemptNode, T)>),
    Waiting,
    Closed(ClusterRecovery),
    AlreadyClosed,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CloseDispatchRowsOutcome {
    Closed(ClusterRecovery),
    AlreadyClosed,
    OwnedByLiveInstance,
}

async fn lock_open_dispatches(
    txn: &DatabaseTransaction,
    attempt: ClusterAttemptId,
) -> Result<(), DbErr> {
    EDispatchedJob::find()
        .select_only()
        .column(CDispatchedJob::Id)
        .filter(CDispatchedJob::ClusterAttempt.eq(attempt))
        .filter(CDispatchedJob::FinishedAt.is_null())
        .order_by_asc(CDispatchedJob::Id)
        .lock(LockType::NoKeyUpdate)
        .into_tuple::<DispatchedJobId>()
        .all(txn)
        .await?;
    Ok(())
}

async fn read_attempt_status<C: ConnectionTrait>(
    conn: &C,
    attempt: ClusterAttemptId,
) -> Result<MultiNodeAttemptStatus, DbErr> {
    let Some(open) = EClusterAttempt::find_by_id(attempt)
        .filter(CClusterAttempt::FinishedAt.is_null())
        .one(conn)
        .await?
    else {
        return Ok(MultiNodeAttemptStatus::Closed);
    };
    let rows = EDispatchedJob::find()
        .filter(CDispatchedJob::ClusterAttempt.eq(attempt))
        .filter(CDispatchedJob::FinishedAt.is_null())
        .all(conn)
        .await?;
    if rows.is_empty() {
        return Ok(MultiNodeAttemptStatus::Closed);
    }
    let connections: HashMap<WorkerConnectionId, _> = EWorkerConnection::find()
        .filter(CWorkerConnection::Id.is_in(rows.iter().filter_map(|r| r.worker_connection)))
        .all(conn)
        .await?
        .into_iter()
        .map(|c| (c.id, c))
        .collect();
    let stopped: HashSet<ServerInstanceId> = EServerInstance::find()
        .select_only()
        .column(CServerInstance::Id)
        .filter(CServerInstance::Id.is_in(connections.values().filter_map(|c| c.server_instance)))
        .filter(CServerInstance::EndedAt.is_not_null())
        .into_tuple()
        .all(conn)
        .await?
        .into_iter()
        .collect();
    let now = gradient_types::now();
    let mut hold_expired = false;
    for row in &rows {
        let Some(connection) = row.worker_connection.and_then(|id| connections.get(&id)) else {
            hold_expired = true;
            continue;
        };
        let on_live_instance = connection
            .server_instance
            .is_some_and(|id| !stopped.contains(&id));
        if connection.disconnected_at.is_none() || on_live_instance {
            return Ok(MultiNodeAttemptStatus::OwnedByLiveInstance);
        }
        hold_expired |= connection.jobs_held_until.is_none_or(|until| until <= now);
    }

    let can_wait = EClusterAttempt::find_by_id(attempt)
        .filter(can_wait_for_workers())
        .count(conn)
        .await?
        > 0;
    let row_ids: Vec<DispatchedJobId> = rows.iter().map(|r| r.id).collect();
    let vms: HashMap<DispatchedJobId, _> = EExecJobAttempt::find()
        .filter(CExecJobAttempt::AssignmentId.is_in(row_ids))
        .filter(CExecJobAttempt::EndedAt.is_null())
        .all(conn)
        .await?
        .into_iter()
        .map(|vm| (vm.assignment_id, vm))
        .collect();
    let node_indexes: HashMap<ExecJobId, i16> = EExecJob::find()
        .select_only()
        .column(CExecJob::Id)
        .column(CExecJob::NodeIndex)
        .filter(CExecJob::Id.is_in(vms.values().map(|vm| vm.exec_job)))
        .into_tuple()
        .all(conn)
        .await?
        .into_iter()
        .collect();
    let members: HashMap<ExecJobId, (String, bool)> = EClusterMember::find()
        .filter(CClusterMember::ClusterJob.eq(open.cluster_job))
        .all(conn)
        .await?
        .into_iter()
        .filter_map(|m| Some((m.exec_job?, (m.role, m.primary))))
        .collect();
    let nodes = rows
        .into_iter()
        .filter_map(|row| {
            let vm = vms.get(&row.id)?;
            let (role, primary) = members.get(&vm.exec_job)?;
            Some(HeldAttemptNode {
                assignment_id: row.id,
                job_id: row.job_id?,
                worker_id: row.worker_id,
                cluster_job: open.cluster_job,
                role: role.clone(),
                primary: *primary,
                node_index: *node_indexes.get(&vm.exec_job)?,
                guest_address: vm.guest_address.clone(),
            })
        })
        .collect();

    Ok(MultiNodeAttemptStatus::Held {
        cluster: open.cluster_job,
        nodes,
        hold_expired,
        can_wait,
    })
}

async fn any_worker_on_other_instance<C: ConnectionTrait>(
    conn: &C,
    workers: &[String],
    own: ServerInstanceId,
) -> Result<bool, DbErr> {
    if workers.is_empty() {
        return Ok(false);
    }

    let elsewhere = EWorkerConnection::find()
        .filter(CWorkerConnection::WorkerId.is_in(workers.iter().cloned()))
        .filter(CWorkerConnection::DisconnectedAt.is_null())
        .filter(
            CWorkerConnection::ServerInstance
                .ne(own)
                .or(CWorkerConnection::ServerInstance.is_null()),
        )
        .count(conn)
        .await?;
    Ok(elsewhere > 0)
}

pub async fn reassign_held_dispatches<C, T>(
    db: &C,
    attempt: ClusterAttemptId,
    own: ServerInstanceId,
    mut reported: HashMap<DispatchedJobId, ReconnectedNode<T>>,
) -> Result<TakeOverOutcome<T>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let txn = db.begin().await?;
    lock_open_dispatches(&txn, attempt).await?;
    let (cluster, nodes, hold_expired, can_wait) = match read_attempt_status(&txn, attempt).await? {
        MultiNodeAttemptStatus::Closed => {
            txn.rollback().await?;
            return Ok(TakeOverOutcome::AlreadyClosed);
        }
        MultiNodeAttemptStatus::OwnedByLiveInstance => {
            txn.rollback().await?;
            return Ok(TakeOverOutcome::Waiting);
        }
        MultiNodeAttemptStatus::Held {
            cluster,
            nodes,
            hold_expired,
            can_wait,
        } => (cluster, nodes, hold_expired, can_wait),
    };
    let unreported: Vec<String> = nodes
        .iter()
        .filter(|node| !reported.contains_key(&node.assignment_id))
        .map(|node| node.worker_id.clone())
        .collect();
    if hold_expired || !can_wait || any_worker_on_other_instance(&txn, &unreported, own).await? {
        let recovery = close_attempts_for_requeue(&txn, vec![(attempt, cluster)]).await?;
        txn.commit().await?;
        return Ok(TakeOverOutcome::Closed(recovery));
    }
    let targets: HashMap<WorkerConnectionId, String> = EWorkerConnection::find()
        .select_only()
        .column(CWorkerConnection::Id)
        .column(CWorkerConnection::WorkerId)
        .filter(CWorkerConnection::Id.is_in(reported.values().map(|node| node.connection)))
        .filter(CWorkerConnection::DisconnectedAt.is_null())
        .filter(CWorkerConnection::ServerInstance.eq(own))
        .into_tuple()
        .all(&txn)
        .await?
        .into_iter()
        .collect();
    let every_node_reported_on_open_connection = unreported.is_empty()
        && nodes.iter().all(|node| {
            reported
                .get(&node.assignment_id)
                .and_then(|reconnected| targets.get(&reconnected.connection))
                == Some(&node.worker_id)
        });
    if !every_node_reported_on_open_connection {
        txn.rollback().await?;
        return Ok(TakeOverOutcome::Waiting);
    }
    let loaded: Option<Vec<(HeldAttemptNode, WorkerConnectionId, T)>> = nodes
        .into_iter()
        .map(|node| {
            let reconnected = reported.remove(&node.assignment_id)?;
            Some((node, reconnected.connection, reconnected.loaded_job?))
        })
        .collect();
    let Some(loaded) = loaded else {
        let recovery = close_attempts_for_requeue(&txn, vec![(attempt, cluster)]).await?;
        txn.commit().await?;
        return Ok(TakeOverOutcome::Closed(recovery));
    };
    let mut moved = Vec::with_capacity(loaded.len());
    for (node, connection, job) in loaded {
        EDispatchedJob::update_many()
            .col_expr(CDispatchedJob::WorkerConnection, Expr::value(connection))
            .filter(CDispatchedJob::Id.eq(node.assignment_id))
            .exec(&txn)
            .await?;
        moved.push((node, job));
    }
    txn.commit().await?;

    Ok(TakeOverOutcome::Moved(moved))
}

pub async fn close_held_dispatches_for_reconnecting_workers<C>(
    db: &C,
    attempt: ClusterAttemptId,
) -> Result<CloseDispatchRowsOutcome, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let txn = db.begin().await?;
    lock_open_dispatches(&txn, attempt).await?;
    let cluster = match read_attempt_status(&txn, attempt).await? {
        MultiNodeAttemptStatus::Held { cluster, .. } => cluster,
        MultiNodeAttemptStatus::Closed => {
            txn.rollback().await?;
            return Ok(CloseDispatchRowsOutcome::AlreadyClosed);
        }
        MultiNodeAttemptStatus::OwnedByLiveInstance => {
            txn.rollback().await?;
            return Ok(CloseDispatchRowsOutcome::OwnedByLiveInstance);
        }
    };
    let recovery = close_attempts_for_requeue(&txn, vec![(attempt, cluster)]).await?;
    txn.commit().await?;
    Ok(CloseDispatchRowsOutcome::Closed(recovery))
}

pub async fn close_expired_attempts_and_requeue_cluster<C>(db: &C) -> Result<ClusterRecovery, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction> + ConnectionTrait,
{
    let candidates: Vec<ClusterAttemptId> = EClusterAttempt::find()
        .select_only()
        .column(CClusterAttempt::Id)
        .filter(CClusterAttempt::FinishedAt.is_null())
        .filter(expired_hold_dispatch_on_stopped_instance())
        .into_tuple()
        .all(db)
        .await?;
    let mut closed = ClusterRecovery::default();
    for attempt in candidates {
        let txn = db.begin().await?;
        lock_open_dispatches(&txn, attempt).await?;
        let recovery = match read_attempt_status(&txn, attempt).await? {
            MultiNodeAttemptStatus::Held {
                cluster,
                hold_expired: true,
                ..
            } => close_attempts_for_requeue(&txn, vec![(attempt, cluster)]).await?,
            _ => ClusterRecovery::default(),
        };
        txn.commit().await?;
        closed.attempts_closed += recovery.attempts_closed;
        closed.clusters_requeued += recovery.clusters_requeued;
        closed.clusters_aborted += recovery.clusters_aborted;
        closed
            .job_keys_to_requeue
            .extend(recovery.job_keys_to_requeue);
    }

    Ok(closed)
}

async fn close_attempts_for_requeue<C: ConnectionTrait>(
    conn: &C,
    attempts: Vec<(ClusterAttemptId, ClusterJobId)>,
) -> Result<ClusterRecovery, DbErr> {
    if attempts.is_empty() {
        return Ok(ClusterRecovery::default());
    }
    let (attempts, clusters): (Vec<ClusterAttemptId>, Vec<ClusterJobId>) =
        attempts.into_iter().unzip();

    let job_keys_to_requeue = abandon_open_returning_keys(
        conn,
        CDispatchedJob::ClusterAttempt.is_in(attempts.iter().copied()),
    )
    .await?;
    let unstarted =
        close_open_attempts(conn, &attempts, true, ClusterAttemptOutcome::PrepareFailed).await?;
    let started =
        close_open_attempts(conn, &attempts, false, ClusterAttemptOutcome::Aborted).await?;
    let aborted = EClusterJob::update_many()
        .col_expr(
            CClusterJob::Status,
            Expr::value(i16::from(ClusterJobStatus::Aborted)),
        )
        .col_expr(CClusterJob::UpdatedAt, Expr::value(gradient_types::now()))
        .filter(CClusterJob::Id.is_in(clusters.iter().copied()))
        .filter(CClusterJob::Status.eq(ClusterJobStatus::Running))
        .filter(Expr::exists(dead_member_of_cluster()))
        .exec(conn)
        .await?
        .rows_affected;
    let requeued = EClusterJob::update_many()
        .col_expr(
            CClusterJob::Status,
            Expr::value(i16::from(ClusterJobStatus::Queued)),
        )
        .col_expr(CClusterJob::AttemptsOutsideBudget, counted_outside_budget())
        .col_expr(CClusterJob::UpdatedAt, Expr::value(gradient_types::now()))
        .filter(CClusterJob::Id.is_in(clusters.iter().copied()))
        .filter(CClusterJob::Status.eq(ClusterJobStatus::Running))
        .filter(
            CClusterJob::Id.not_in_subquery(
                Query::select()
                    .column(CClusterAttempt::ClusterJob)
                    .from(EClusterAttempt)
                    .and_where(Expr::col(CClusterAttempt::FinishedAt).is_null())
                    .to_owned(),
            ),
        )
        .exec(conn)
        .await?
        .rows_affected;
    let dead_queued = abort_dead_queued_clusters(conn).await?.len() as u64;

    Ok(ClusterRecovery {
        attempts_closed: unstarted + started,
        clusters_requeued: requeued,
        clusters_aborted: aborted + dead_queued,
        job_keys_to_requeue,
    })
}

async fn close_open_attempts<C: ConnectionTrait>(
    conn: &C,
    attempts: &[ClusterAttemptId],
    unstarted: bool,
    outcome: ClusterAttemptOutcome,
) -> Result<u64, DbErr> {
    let started = if unstarted {
        CClusterAttempt::StartedAt.is_null()
    } else {
        CClusterAttempt::StartedAt.is_not_null()
    };
    let res = EClusterAttempt::update_many()
        .col_expr(
            CClusterAttempt::FinishedAt,
            Expr::value(gradient_types::now()),
        )
        .col_expr(CClusterAttempt::Outcome, Expr::value(i16::from(outcome)))
        .filter(CClusterAttempt::Id.is_in(attempts.iter().copied()))
        .filter(CClusterAttempt::FinishedAt.is_null())
        .filter(started)
        .exec(conn)
        .await?;

    Ok(res.rows_affected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::ids::ClusterAttemptId;
    use gradient_fixtures::shape::shape;
    use gradient_types::EvaluationId;
    use sea_orm::IntoActiveModel;

    #[tokio::test]
    async fn a_split_claimed_during_the_delete_stays() {
        let cluster = ClusterJobId::now_v7();
        let now = gradient_types::now();
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .cluster(cluster, false, 2, ClusterJobStatus::Queued, 0, now)
            .cluster_option(cluster, |c| c.dissolve_after = Some(now))
            .into_database()
            .await;
        let conn = db.connection();
        let claim = conn.begin().await.expect("begin");
        gradient_entity::cluster_attempt::Entity::insert(
            gradient_entity::cluster_attempt::Model {
                id: ClusterAttemptId::now_v7(),
                cluster_job: cluster,
                created_at: now,
                ..Default::default()
            }
            .into_active_model(),
        )
        .exec_without_returning(&claim)
        .await
        .expect("the claim opens an attempt");

        let (dissolved, committed) = tokio::join!(dissolve_split_cluster(&conn, cluster), async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            claim.commit().await
        });

        committed.expect("commit");
        let left = db.rows::<EClusterJob>().await.len();
        let dropped = drop_split_companions(&conn, cluster, &[]).await;
        db.finish().await;
        assert!(!dissolved.expect("dissolve"));
        assert!(!dropped.expect("drop"));
        assert_eq!(left, 1);
    }

    #[tokio::test]
    async fn finish_moves_only_live_clusters_and_dissolve_removes_only_queued_unplaced_clusters_past_deadline_without_open_attempt()
     {
        let now = gradient_types::now();
        let (past, future) = (
            now - chrono::Duration::hours(1),
            now + chrono::Duration::hours(1),
        );
        let ids: Vec<ClusterJobId> = (0..7).map(|_| ClusterJobId::now_v7()).collect();
        let [running, done, due, not_due, plain, placed, running_due] = ids[..] else {
            unreachable!()
        };
        let mut seed = shape().evaluation(EvaluationId::now_v7());
        for (cluster, status, dissolve_after) in [
            (running, ClusterJobStatus::Running, None),
            (done, ClusterJobStatus::Completed, None),
            (due, ClusterJobStatus::Queued, Some(past)),
            (not_due, ClusterJobStatus::Queued, Some(future)),
            (plain, ClusterJobStatus::Queued, None),
            (placed, ClusterJobStatus::Queued, Some(past)),
            (running_due, ClusterJobStatus::Running, Some(past)),
        ] {
            seed = seed
                .cluster(cluster, false, 2, status, 0, now)
                .cluster_option(cluster, |c| c.dissolve_after = dissolve_after);
        }
        let db = seed
            .cluster_attempt(placed, ClusterAttemptId::now_v7(), None, None, None)
            .into_database()
            .await;
        let conn = db.connection();

        let finished_live = finish_cluster_job(&conn, running, ClusterJobStatus::Failed).await;
        let finished_done = finish_cluster_job(&conn, done, ClusterJobStatus::Failed).await;
        let dissolved = dissolve_unplaced_clusters(&conn, ServerInstanceId::now_v7()).await;
        let split_not_due = dissolve_split_cluster(&conn, not_due).await;
        let split_plain = dissolve_split_cluster(&conn, plain).await;
        let split_placed = dissolve_split_cluster(&conn, placed).await;
        let split_running = dissolve_split_cluster(&conn, running_due).await;

        let mut left: Vec<_> = db
            .rows::<EClusterJob>()
            .await
            .into_iter()
            .map(|c| (c.id, c.status))
            .collect();
        left.sort_by_key(|(id, _)| *id);
        db.finish().await;
        assert!(finished_live.expect("finish"));
        assert!(!finished_done.expect("finish"));
        assert_eq!(dissolved.expect("dissolve"), [due]);
        assert!(split_not_due.expect("dissolve"));
        assert!(!split_plain.expect("dissolve"));
        assert!(!split_placed.expect("dissolve"));
        assert!(!split_running.expect("dissolve"));
        let mut expected = vec![
            (running, ClusterJobStatus::Failed),
            (done, ClusterJobStatus::Completed),
            (plain, ClusterJobStatus::Queued),
            (placed, ClusterJobStatus::Queued),
            (running_due, ClusterJobStatus::Running),
        ];
        expected.sort_by_key(|(id, _)| *id);
        assert_eq!(left, expected);
    }

    #[tokio::test]
    async fn an_ended_server_closes_only_its_own_attempts_requeues_running_and_aborts_dead_member()
    {
        use gradient_entity::evaluation::EvaluationStatus;
        use gradient_entity::ids::{ServerInstanceId, WorkerConnectionId};

        let now = gradient_types::now();
        let (alive, dead_running, dead_queued, idle, other) = (
            ClusterJobId::now_v7(),
            ClusterJobId::now_v7(),
            ClusterJobId::now_v7(),
            ClusterJobId::now_v7(),
            ClusterJobId::now_v7(),
        );
        let (started, unstarted, finished, elsewhere) = (
            ClusterAttemptId::now_v7(),
            ClusterAttemptId::now_v7(),
            ClusterAttemptId::now_v7(),
            ClusterAttemptId::now_v7(),
        );
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .cluster(alive, true, 3, ClusterJobStatus::Running, 1, now)
            .evaluation_member_of(alive, "server", true, None)
            .cluster_attempt(alive, started, Some(now), None, None)
            .evaluation(EvaluationId::now_v7())
            .evaluation_status(EvaluationStatus::Completed)
            .cluster(dead_running, true, 3, ClusterJobStatus::Running, 1, now)
            .evaluation_member_of(dead_running, "server", true, None)
            .cluster_attempt(dead_running, unstarted, None, None, None)
            .evaluation(EvaluationId::now_v7())
            .evaluation_status(EvaluationStatus::Completed)
            .cluster(dead_queued, true, 3, ClusterJobStatus::Queued, 0, now)
            .evaluation_member_of(dead_queued, "server", true, None)
            .evaluation(EvaluationId::now_v7())
            .cluster(idle, true, 3, ClusterJobStatus::Queued, 1, now)
            .evaluation_member_of(idle, "server", true, None)
            .cluster_attempt(
                idle,
                finished,
                Some(now),
                Some(now),
                Some(ClusterAttemptOutcome::Failed),
            )
            .evaluation(EvaluationId::now_v7())
            .cluster(other, true, 3, ClusterJobStatus::Running, 1, now)
            .evaluation_member_of(other, "server", true, None)
            .cluster_attempt(other, elsewhere, Some(now), None, None)
            .into_database()
            .await;
        let (ended, live) = (ServerInstanceId::now_v7(), ServerInstanceId::now_v7());
        for (instance, attempts) in [(ended, vec![started, unstarted]), (live, vec![elsewhere])] {
            let connection = WorkerConnectionId::now_v7();
            crate::rows::insert::<gradient_entity::worker_connection::Entity, _>(
                &db.connection(),
                gradient_entity::worker_connection::Model {
                    id: connection,
                    worker_id: format!("w-{instance}"),
                    connected_at: now,
                    capabilities: serde_json::json!({}),
                    server_instance: Some(instance),
                    ..Default::default()
                },
            )
            .await
            .expect("the connection is written");
            for attempt in attempts {
                db.execute(&format!(
                    "UPDATE dispatched_job SET worker_connection = '{connection}' \
                     WHERE cluster_attempt = '{attempt}'"
                ))
                .await;
            }
        }

        let mut expected_keys: Vec<String> = db
            .rows::<gradient_entity::dispatched_job::Entity>()
            .await
            .into_iter()
            .filter(|r| matches!(r.cluster_attempt, Some(a) if a == started || a == unstarted))
            .filter_map(|r| r.job_id)
            .collect();
        expected_keys.sort();
        let recovered = close_ended_server_attempts(&db.connection(), Some(ended))
            .await
            .expect("recover");

        let status = |cluster| {
            let db = &db;
            async move {
                let row = db.find::<EClusterJob>(cluster).await.expect("the cluster");
                (row.status, row.attempts_outside_budget)
            }
        };
        let outcomes: std::collections::HashMap<_, _> = db
            .rows::<EClusterAttempt>()
            .await
            .into_iter()
            .map(|a| (a.id, a.outcome))
            .collect();
        let statuses = [
            status(alive).await,
            status(dead_running).await,
            status(dead_queued).await,
            status(idle).await,
            status(other).await,
        ];
        db.finish().await;
        let mut keys = recovered.job_keys_to_requeue.clone();
        keys.sort();
        assert_eq!(expected_keys.len(), 2);
        assert_eq!(keys, expected_keys);
        assert_eq!(
            (
                recovered.attempts_closed,
                recovered.clusters_requeued,
                recovered.clusters_aborted
            ),
            (2, 1, 2)
        );
        assert_eq!(
            statuses,
            [
                (ClusterJobStatus::Queued, 1),
                (ClusterJobStatus::Aborted, 0),
                (ClusterJobStatus::Aborted, 0),
                (ClusterJobStatus::Queued, 0),
                (ClusterJobStatus::Running, 0),
            ]
        );
        assert_eq!(outcomes[&started], Some(ClusterAttemptOutcome::Aborted));
        assert_eq!(
            outcomes[&unstarted],
            Some(ClusterAttemptOutcome::PrepareFailed)
        );
        assert_eq!(outcomes[&finished], Some(ClusterAttemptOutcome::Failed));
        assert_eq!(outcomes[&elsewhere], None);
    }

    #[tokio::test]
    async fn a_restart_outside_the_budget_requeues_and_counts_itself() {
        let (cluster, evaluation) = (ClusterJobId::now_v7(), EvaluationId::now_v7());
        let db = shape()
            .evaluation(evaluation)
            .cluster(
                cluster,
                true,
                3,
                ClusterJobStatus::Running,
                4,
                gradient_types::now(),
            )
            .evaluation_member_of(cluster, "server", true, None)
            .into_database()
            .await;
        let conn = db.connection();
        let row = || async { db.find::<EClusterJob>(cluster).await.expect("the cluster") };

        let spent = requeue_cluster_job(&conn, cluster, Requeue::WithinBudget).await;
        assert!(
            !spent.expect("requeue"),
            "four attempts spend a budget of 3"
        );
        let restarted = requeue_cluster_job(&conn, cluster, Requeue::OutsideBudget).await;
        assert!(restarted.expect("requeue"));
        let requeued = row().await;
        assert_eq!(
            (requeued.status, requeued.attempts_outside_budget),
            (ClusterJobStatus::Queued, 1)
        );

        db.execute("UPDATE cluster_job SET status = 1").await;
        let within = requeue_cluster_job(&conn, cluster, Requeue::WithinBudget).await;
        assert!(
            within.expect("requeue"),
            "one of four attempts is outside it"
        );
        let skipped = requeue_cluster_job(&conn, cluster, Requeue::No).await;
        assert!(!skipped.expect("requeue"));
        assert_eq!(row().await.attempts_outside_budget, 1);
        db.finish().await;
    }

    #[tokio::test]
    async fn only_a_requeued_split_with_planned_shards_gets_a_fresh_place_deadline() {
        let (split, plain, evaluation) = (
            ClusterJobId::now_v7(),
            ClusterJobId::now_v7(),
            EvaluationId::now_v7(),
        );
        let long_ago = gradient_types::now() - chrono::Duration::minutes(10);
        let db = shape()
            .evaluation(evaluation)
            .cluster(split, false, 2, ClusterJobStatus::Running, 1, long_ago)
            .cluster_option(split, |cluster| {
                cluster.dissolve_after = Some(long_ago + chrono::Duration::seconds(30));
            })
            .split_member_of(split, "primary", 0)
            .eval_split_of(split)
            .evaluation(EvaluationId::now_v7())
            .cluster(plain, false, 2, ClusterJobStatus::Running, 1, long_ago)
            .evaluation_member_of(plain, "server", true, None)
            .into_database()
            .await;
        let conn = db.connection();
        let deadline = async || {
            db.find::<EClusterJob>(split)
                .await
                .and_then(|row| row.dissolve_after)
                .expect("the split keeps a deadline")
        };

        let requeued = requeue_cluster_job(&conn, split, Requeue::WithinBudget).await;
        assert!(requeued.expect("requeue"));
        assert!(deadline().await < gradient_types::now());

        db.execute("UPDATE cluster_job SET status = 1").await;
        db.execute("UPDATE eval_split SET planned_at = now()").await;
        for cluster in [split, plain] {
            let requeued = requeue_cluster_job(&conn, cluster, Requeue::WithinBudget).await;
            assert!(requeued.expect("requeue"));
        }

        assert_eq!(
            dissolve_unplaced_clusters(&conn, ServerInstanceId::now_v7())
                .await
                .expect("dissolve"),
            []
        );
        assert!(deadline().await > gradient_types::now());
        let plain_row = db.find::<EClusterJob>(plain).await.expect("the cluster");
        assert_eq!(plain_row.dissolve_after, None);
        db.finish().await;
    }

    #[tokio::test]
    async fn an_expired_hold_on_an_ended_server_closes_the_attempt_and_requeues_outside_budget() {
        use gradient_entity::dispatched_job::{DispatchedJobOutcome, Entity as EDispatched};
        use gradient_entity::ids::{ServerInstanceId, WorkerConnectionId};

        let now = gradient_types::now();
        let (expired, held) = (ClusterJobId::now_v7(), ClusterJobId::now_v7());
        let (expired_attempt, held_attempt) =
            (ClusterAttemptId::now_v7(), ClusterAttemptId::now_v7());
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .cluster(expired, true, 3, ClusterJobStatus::Running, 1, now)
            .evaluation_member_of(expired, "server", true, None)
            .cluster_attempt(expired, expired_attempt, Some(now), None, None)
            .evaluation(EvaluationId::now_v7())
            .cluster(held, true, 3, ClusterJobStatus::Running, 1, now)
            .evaluation_member_of(held, "server", true, None)
            .cluster_attempt(held, held_attempt, Some(now), None, None)
            .into_database()
            .await;
        let ended = ServerInstanceId::now_v7();
        crate::rows::insert::<gradient_entity::server_instance::Entity, _>(
            &db.connection(),
            gradient_entity::server_instance::Model {
                id: ended,
                started_at: now - chrono::Duration::hours(2),
                ended_at: Some(now - chrono::Duration::hours(1)),
                ..Default::default()
            },
        )
        .await
        .expect("the server instance is written");
        for (attempt, held_until) in [
            (expired_attempt, now - chrono::Duration::minutes(1)),
            (held_attempt, now + chrono::Duration::hours(1)),
        ] {
            let connection = WorkerConnectionId::now_v7();
            crate::rows::insert::<gradient_entity::worker_connection::Entity, _>(
                &db.connection(),
                gradient_entity::worker_connection::Model {
                    id: connection,
                    worker_id: format!("w-{attempt}"),
                    connected_at: now - chrono::Duration::hours(2),
                    disconnected_at: Some(now - chrono::Duration::hours(1)),
                    jobs_held_until: Some(held_until),
                    capabilities: serde_json::json!({}),
                    server_instance: Some(ended),
                    ..Default::default()
                },
            )
            .await
            .expect("the connection is written");
            db.execute(&format!(
                "UPDATE dispatched_job SET worker_connection = '{connection}' \
                 WHERE cluster_attempt = '{attempt}'"
            ))
            .await;
        }
        let rows_of = |attempt| {
            let db = &db;
            async move {
                db.rows::<EDispatched>()
                    .await
                    .into_iter()
                    .filter(|r| r.cluster_attempt == Some(attempt))
                    .collect::<Vec<_>>()
            }
        };
        let expected_keys: Vec<String> = rows_of(expired_attempt)
            .await
            .into_iter()
            .filter_map(|r| r.job_id)
            .collect();

        let recovered = close_expired_attempts_and_requeue_cluster(&db.connection())
            .await
            .expect("recover");

        let (expired_rows, held_rows) =
            (rows_of(expired_attempt).await, rows_of(held_attempt).await);
        let attempts: std::collections::HashMap<_, _> = db
            .rows::<EClusterAttempt>()
            .await
            .into_iter()
            .map(|a| (a.id, (a.finished_at.is_some(), a.outcome)))
            .collect();
        let expired_row = db.find::<EClusterJob>(expired).await.expect("the cluster");
        let held_row = db.find::<EClusterJob>(held).await.expect("the cluster");
        db.finish().await;
        assert!(!expected_keys.is_empty());
        assert_eq!(recovered.job_keys_to_requeue, expected_keys);
        assert_eq!(
            (
                recovered.attempts_closed,
                recovered.clusters_requeued,
                recovered.clusters_aborted
            ),
            (1, 1, 0)
        );
        assert!(
            expired_rows
                .iter()
                .all(|r| r.finished_at.is_some()
                    && r.outcome == Some(DispatchedJobOutcome::Abandoned)),
            "{expired_rows:?}"
        );
        assert_eq!(
            attempts[&expired_attempt],
            (true, Some(ClusterAttemptOutcome::Aborted))
        );
        assert_eq!(
            (expired_row.status, expired_row.attempts_outside_budget),
            (ClusterJobStatus::Queued, 1)
        );
        assert!(
            held_rows.iter().all(|r| r.finished_at.is_none()),
            "{held_rows:?}"
        );
        assert_eq!(attempts[&held_attempt], (false, None));
        assert_eq!(
            (held_row.status, held_row.attempts_outside_budget),
            (ClusterJobStatus::Running, 0)
        );
    }
}
