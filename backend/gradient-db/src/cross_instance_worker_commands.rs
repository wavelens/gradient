/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;

use chrono::NaiveDateTime;
use gradient_entity::dispatched_job::{
    Column as CDispatchedJob, DispatchedJobKind, Entity as EDispatchedJob,
};
use gradient_entity::drained_worker::{
    Column as CDrainedWorker, Entity as EDrainedWorker, Model as MDrainedWorker,
};
use gradient_entity::ids::{DispatchedJobId, EvaluationId, ServerInstanceId, WorkerConnectionId};
use gradient_entity::worker_connection::{
    Column as CWorkerConnection, Entity as EWorkerConnection,
};
use sea_orm::sea_query::{Condition, Expr, OnConflict, Value};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, ExprTrait,
    IntoActiveModel, QueryFilter, QuerySelect,
};

use crate::scheduling::assignment_record::{job_is_live_sql, lock_open_jobs_in_id_order};

fn on_open_connection_of(server_instance: ServerInstanceId) -> Expr {
    Expr::cust_with_values(
        r#"EXISTS (SELECT 1 FROM worker_connection wc WHERE wc.id = "dispatched_job"."worker_connection" AND wc.disconnected_at IS NULL AND wc.server_instance = $1)"#,
        [Value::from(server_instance.into_inner())],
    )
}

async fn request_abort<C: ConnectionTrait>(
    db: &C,
    scope: Condition,
    server_instance: ServerInstanceId,
) -> Result<u64, DbErr> {
    request_on_other_instances(db, CDispatchedJob::AbortRequestedAt, scope, server_instance).await
}

async fn request_on_other_instances<C: ConnectionTrait>(
    db: &C,
    request: CDispatchedJob,
    scope: Condition,
    server_instance: ServerInstanceId,
) -> Result<u64, DbErr> {
    Ok(EDispatchedJob::update_many()
        .col_expr(request, Expr::value(gradient_types::now()))
        .filter(
            CDispatchedJob::Id.in_subquery(lock_open_jobs_in_id_order(
                Condition::all()
                    .add(scope)
                    .add(Expr::cust(job_is_live_sql()))
                    .add(on_open_connection_of(server_instance).not()),
            )),
        )
        .filter(CDispatchedJob::FinishedAt.is_null())
        .exec(db)
        .await?
        .rows_affected)
}

pub async fn request_abort_on_other_instances<C: ConnectionTrait>(
    db: &C,
    job_keys: &[String],
    server_instance: ServerInstanceId,
) -> Result<u64, DbErr> {
    if job_keys.is_empty() {
        return Ok(0);
    }
    request_abort(
        db,
        Condition::all().add(CDispatchedJob::JobId.is_in(job_keys.iter().cloned())),
        server_instance,
    )
    .await
}

pub async fn request_abort_on_other_instance_dispatches<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    shared_build_keys: &[String],
    server_instance: ServerInstanceId,
) -> Result<u64, DbErr> {
    let own_jobs = Condition::all()
        .add(CDispatchedJob::Kind.eq(DispatchedJobKind::Eval))
        .add(CDispatchedJob::EvaluationId.eq(evaluation));
    let scope = Condition::any()
        .add(own_jobs)
        .add(CDispatchedJob::JobId.is_in(shared_build_keys.iter().cloned()));
    request_abort(db, scope, server_instance).await
}

async fn list_open_job_dispatches_with_pending_request<C: ConnectionTrait>(
    db: &C,
    request: CDispatchedJob,
    server_instance: ServerInstanceId,
) -> Result<Vec<(DispatchedJobId, Option<String>, NaiveDateTime)>, DbErr> {
    EDispatchedJob::find()
        .select_only()
        .columns([CDispatchedJob::Id, CDispatchedJob::JobId, request])
        .filter(request.is_not_null())
        .filter(CDispatchedJob::FinishedAt.is_null())
        .filter(on_open_connection_of(server_instance))
        .into_tuple()
        .all(db)
        .await
}

async fn clear_request_time_if_applied<C: ConnectionTrait>(
    db: &C,
    request: CDispatchedJob,
    dispatch: DispatchedJobId,
    requested_at: NaiveDateTime,
) -> Result<(), DbErr> {
    EDispatchedJob::update_many()
        .col_expr(request, Expr::value(Option::<NaiveDateTime>::None))
        .filter(CDispatchedJob::Id.eq(dispatch))
        .filter(request.eq(requested_at))
        .exec(db)
        .await?;
    Ok(())
}

pub async fn list_open_abort_requests_for_local_dispatches<C: ConnectionTrait>(
    db: &C,
    server_instance: ServerInstanceId,
) -> Result<Vec<(DispatchedJobId, Option<String>, NaiveDateTime)>, DbErr> {
    list_open_job_dispatches_with_pending_request(
        db,
        CDispatchedJob::AbortRequestedAt,
        server_instance,
    )
    .await
}

pub async fn clear_abort_request_if_time_matches<C: ConnectionTrait>(
    db: &C,
    dispatch: DispatchedJobId,
    requested_at: NaiveDateTime,
) -> Result<(), DbErr> {
    clear_request_time_if_applied(db, CDispatchedJob::AbortRequestedAt, dispatch, requested_at)
        .await
}

pub async fn request_stop_after_phase_on_other_instances<C: ConnectionTrait>(
    db: &C,
    job_keys: &[String],
    server_instance: ServerInstanceId,
) -> Result<u64, DbErr> {
    if job_keys.is_empty() {
        return Ok(0);
    }
    request_on_other_instances(
        db,
        CDispatchedJob::StopAfterPhaseRequestedAt,
        Condition::all().add(CDispatchedJob::JobId.is_in(job_keys.iter().cloned())),
        server_instance,
    )
    .await
}

pub async fn list_local_dispatches_with_stop_after_phase_requested<C: ConnectionTrait>(
    db: &C,
    server_instance: ServerInstanceId,
) -> Result<Vec<(DispatchedJobId, Option<String>, NaiveDateTime)>, DbErr> {
    list_open_job_dispatches_with_pending_request(
        db,
        CDispatchedJob::StopAfterPhaseRequestedAt,
        server_instance,
    )
    .await
}

pub async fn clear_stop_after_phase_request_if_time_matches<C: ConnectionTrait>(
    db: &C,
    dispatch: DispatchedJobId,
    requested_at: NaiveDateTime,
) -> Result<(), DbErr> {
    clear_request_time_if_applied(
        db,
        CDispatchedJob::StopAfterPhaseRequestedAt,
        dispatch,
        requested_at,
    )
    .await
}

pub async fn broadcast_keep_vm_running_to_workers<C: ConnectionTrait>(
    db: &C,
    job_keys: &[String],
    server_instance: ServerInstanceId,
) -> Result<u64, DbErr> {
    if job_keys.is_empty() {
        return Ok(0);
    }
    request_on_other_instances(
        db,
        CDispatchedJob::KeepVmRunningSendRequestedAt,
        Condition::all().add(CDispatchedJob::JobId.is_in(job_keys.iter().cloned())),
        server_instance,
    )
    .await
}

pub async fn list_local_jobs_pending_keep_vm_running_change<C: ConnectionTrait>(
    db: &C,
    server_instance: ServerInstanceId,
) -> Result<Vec<(DispatchedJobId, Option<String>, NaiveDateTime)>, DbErr> {
    list_open_job_dispatches_with_pending_request(
        db,
        CDispatchedJob::KeepVmRunningSendRequestedAt,
        server_instance,
    )
    .await
}

pub async fn clear_keep_vm_running_request_after_send<C: ConnectionTrait>(
    db: &C,
    dispatch: DispatchedJobId,
    requested_at: NaiveDateTime,
) -> Result<(), DbErr> {
    clear_request_time_if_applied(
        db,
        CDispatchedJob::KeepVmRunningSendRequestedAt,
        dispatch,
        requested_at,
    )
    .await
}

pub async fn request_access_recheck<C: ConnectionTrait>(
    db: &C,
    worker_id: &str,
    server_instance: ServerInstanceId,
) -> Result<u64, DbErr> {
    Ok(EWorkerConnection::update_many()
        .col_expr(
            CWorkerConnection::RecheckAccessAt,
            Expr::value(gradient_types::now()),
        )
        .filter(
            Condition::any()
                .add(CWorkerConnection::WorkerId.eq(worker_id))
                .add(CWorkerConnection::ProxyWorkerId.eq(worker_id)),
        )
        .filter(CWorkerConnection::DisconnectedAt.is_null())
        .filter(CWorkerConnection::ServerInstance.ne(server_instance))
        .exec(db)
        .await?
        .rows_affected)
}

pub async fn list_open_access_recheck_requests<C: ConnectionTrait>(
    db: &C,
    server_instance: ServerInstanceId,
) -> Result<Vec<(WorkerConnectionId, String, NaiveDateTime)>, DbErr> {
    EWorkerConnection::find()
        .select_only()
        .columns([
            CWorkerConnection::Id,
            CWorkerConnection::WorkerId,
            CWorkerConnection::RecheckAccessAt,
        ])
        .filter(CWorkerConnection::RecheckAccessAt.is_not_null())
        .filter(CWorkerConnection::DisconnectedAt.is_null())
        .filter(CWorkerConnection::ServerInstance.eq(server_instance))
        .into_tuple()
        .all(db)
        .await
}

pub async fn clear_access_recheck_if_requested_time_matches<C: ConnectionTrait>(
    db: &C,
    connection: WorkerConnectionId,
    requested_at: NaiveDateTime,
) -> Result<(), DbErr> {
    EWorkerConnection::update_many()
        .col_expr(
            CWorkerConnection::RecheckAccessAt,
            Expr::value(Option::<NaiveDateTime>::None),
        )
        .filter(CWorkerConnection::Id.eq(connection))
        .filter(CWorkerConnection::RecheckAccessAt.eq(requested_at))
        .exec(db)
        .await?;
    Ok(())
}

pub async fn insert_drained_worker_if_absent<C: ConnectionTrait>(
    db: &C,
    worker_id: &str,
) -> Result<(), DbErr> {
    let row = MDrainedWorker {
        worker_id: worker_id.to_owned(),
        requested_at: gradient_types::now(),
    };
    EDrainedWorker::insert(row.into_active_model())
        .on_conflict(
            OnConflict::column(CDrainedWorker::WorkerId)
                .do_nothing()
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    Ok(())
}

pub async fn delete_drained_worker<C: ConnectionTrait>(
    db: &C,
    worker_id: &str,
) -> Result<bool, DbErr> {
    Ok(EDrainedWorker::delete_by_id(worker_id.to_owned())
        .exec(db)
        .await?
        .rows_affected
        > 0)
}

pub(crate) async fn delete_drained_workers(
    transaction: &DatabaseTransaction,
    worker_ids: &[String],
) -> Result<(), DbErr> {
    if worker_ids.is_empty() {
        return Ok(());
    }

    EDrainedWorker::delete_many()
        .filter(CDrainedWorker::WorkerId.is_in(worker_ids))
        .exec(transaction)
        .await?;
    Ok(())
}

pub async fn load_drained_worker_ids<C: ConnectionTrait>(db: &C) -> Result<HashSet<String>, DbErr> {
    Ok(EDrainedWorker::find()
        .select_only()
        .column(CDrainedWorker::WorkerId)
        .into_tuple::<String>()
        .all(db)
        .await?
        .into_iter()
        .collect())
}
