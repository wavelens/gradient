/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The job key prefixes are living next to the SQL rebuilding them.
//! A drifting copy could silently open a dispatch gate.

use gradient_entity::build::BuildStatus;
use gradient_entity::dispatched_job::{
    Column as CDispatchedJob, DispatchedJobKind, DispatchedJobOutcome, Entity as EDispatchedJob,
    Model as MDispatchedJob,
};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::exec_job::ExecJobStatus;
use gradient_entity::exec_job_continuation::ContinuationStatus;
use gradient_entity::fleet_settings::{Column as CFleetSettings, Entity as EFleetSettings};
use gradient_entity::ids::{
    DerivationBuildId, DerivationId, DispatchedJobId, EvaluationId, ExecJobId, ProjectId,
    ServerInstanceId, WorkerConnectionId,
};
use gradient_entity::worker_connection::{
    Column as CWorkerConnection, ConnectionCloseReason, Entity as EWorkerConnection,
};
use gradient_types::{
    CDerivationBuild, CDerivationOutput, CEvaluation, CExecJob, CExecJobContinuation,
};
use gradient_wire::types::ResourceUsageSegment;
use sea_orm::sea_query::{
    Expr, InsertStatement, IntoCondition, LockType, OnConflict, Query, SelectStatement, Value,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait,
    ExprTrait, IntoActiveModel, Iterable, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};
use std::collections::{HashMap, HashSet};

pub const EVAL_KEY_PREFIX: &str = "eval:";
pub const BUILD_KEY_PREFIX: &str = "build:";
pub const EXEC_KEY_PREFIX: &str = "exec:";
pub const CONTINUE_KEY_PREFIX: &str = "continue:";
pub const SBOM_OUTPUTS_KEY_PREFIX: &str = "sbom-outputs:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SbomJobKeyParts {
    pub evaluation: EvaluationId,
    pub derivation: DerivationId,
    pub store_hash: String,
}

pub fn sbom_outputs_job_of_key(job_id: &str) -> Option<SbomJobKeyParts> {
    let mut parts = job_id.strip_prefix(SBOM_OUTPUTS_KEY_PREFIX)?.splitn(3, ':');
    Some(SbomJobKeyParts {
        evaluation: parts.next()?.parse().ok()?,
        derivation: parts.next()?.parse().ok()?,
        store_hash: parts.next()?.to_owned(),
    })
}

pub fn sbom_outputs_job_predicate_sql(job_id_expr: &str) -> String {
    format!("coalesce({job_id_expr}, '') LIKE '{SBOM_OUTPUTS_KEY_PREFIX}%'")
}

pub fn shared_build_of_key(job_id: &str) -> Option<DerivationBuildId> {
    job_id.strip_prefix(BUILD_KEY_PREFIX)?.parse().ok()
}

pub fn eval_of_key(job_id: &str) -> Option<EvaluationId> {
    job_id.strip_prefix(EVAL_KEY_PREFIX)?.parse().ok()
}

pub fn exec_job_of_key(job_id: &str) -> Option<ExecJobId> {
    job_id.strip_prefix(EXEC_KEY_PREFIX)?.parse().ok()
}

pub fn exec_job_of_continuation_key(job_id: &str) -> Option<ExecJobId> {
    job_id.strip_prefix(CONTINUE_KEY_PREFIX)?.parse().ok()
}

pub fn continuation_job_key_sql(id_expr: &str) -> String {
    format!("'{CONTINUE_KEY_PREFIX}' || {id_expr}::text")
}

pub fn exec_job_key_sql(id_expr: &str) -> String {
    format!("'{EXEC_KEY_PREFIX}' || {id_expr}::text")
}

pub fn eval_job_key_sql(id_expr: &str) -> String {
    format!("'{EVAL_KEY_PREFIX}' || {id_expr}::text")
}

pub fn build_job_key_sql(id_expr: &str) -> String {
    format!("'{BUILD_KEY_PREFIX}' || {id_expr}::text")
}

pub fn no_open_assignment_predicate(job_key_sql: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM dispatched_job dj WHERE dj.job_id = {job_key_sql} \
         AND dj.finished_at IS NULL)"
    )
}

pub fn open_dispatch_live_worker_predicate(evaluation_id_expr: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM dispatched_job WHERE dispatched_job.job_id = {key} \
         AND dispatched_job.finished_at IS NULL AND {live})",
        key = eval_job_key_sql(evaluation_id_expr),
        live = job_is_live_sql(),
    )
}

pub fn newest_dispatch_outcome_sql(
    evaluation_id_expr: &str,
    outcome: DispatchedJobOutcome,
) -> String {
    format!(
        "EXISTS (SELECT 1 FROM (SELECT latest.outcome FROM dispatched_job latest \
         WHERE latest.job_id = {key} ORDER BY latest.dispatched_at DESC LIMIT 1) last_dispatch \
         WHERE last_dispatch.outcome = {outcome})",
        key = eval_job_key_sql(evaluation_id_expr),
        outcome = i16::from(outcome),
    )
}

pub async fn evaluations_with_completed_job<C: ConnectionTrait>(
    db: &C,
    evaluations: &[EvaluationId],
) -> Result<HashSet<EvaluationId>, DbErr> {
    let ids = crate::fetch_in_chunks(evaluations, |chunk| async move {
        gradient_entity::evaluation::Entity::find()
            .select_only()
            .column(CEvaluation::Id)
            .filter(CEvaluation::Id.is_in(chunk))
            .filter(Expr::cust(newest_dispatch_outcome_sql(
                r#""evaluation"."id""#,
                DispatchedJobOutcome::Completed,
            )))
            .into_tuple::<EvaluationId>()
            .all(db)
            .await
    })
    .await?;

    Ok(ids.into_iter().collect())
}

pub fn job_is_live_sql() -> &'static str {
    "EXISTS (SELECT 1 FROM worker_connection wc \
     WHERE wc.id = \"dispatched_job\".\"worker_connection\" \
     AND (wc.disconnected_at IS NULL OR wc.jobs_held_until > (now() AT TIME ZONE 'UTC')))"
}

fn connection_is_open_sql() -> &'static str {
    "EXISTS (SELECT 1 FROM worker_connection wc \
     WHERE wc.id = \"dispatched_job\".\"worker_connection\" AND wc.disconnected_at IS NULL)"
}

fn worker_reconnected_sql() -> &'static str {
    "EXISTS (SELECT 1 FROM worker_connection sent \
     JOIN worker_connection other ON other.worker_id = sent.worker_id \
     AND other.disconnected_at IS NULL \
     AND other.server_instance IS DISTINCT FROM sent.server_instance \
     WHERE sent.id = \"dispatched_job\".\"worker_connection\")"
}

#[derive(Debug, Clone)]
pub enum ClaimGate {
    Build {
        shared_build: DerivationBuildId,
        output_names_to_substitute: Option<Vec<String>>,
    },
    Eval {
        evaluation: EvaluationId,
    },
    ClusterEval {
        evaluation: EvaluationId,
    },
    Continue {
        exec_job: ExecJobId,
    },
    Exec {
        exec_job: ExecJobId,
    },
    SbomOutputs {
        evaluation: EvaluationId,
    },
}

impl ClaimGate {
    fn holds(self, evaluation_of_row: EvaluationId) -> Expr {
        let subject = match self {
            ClaimGate::Build {
                shared_build,
                output_names_to_substitute,
            } => {
                let mut build = Query::select()
                    .expr(Expr::val(1))
                    .from(gradient_entity::derivation_build::Entity)
                    .and_where(CDerivationBuild::Id.eq(shared_build))
                    .and_where(CDerivationBuild::Status.eq(BuildStatus::Queued))
                    .and_where(
                        CDerivationBuild::CacheAvailable.eq(output_names_to_substitute.is_some()),
                    )
                    .and_where(Expr::exists(
                        Query::select()
                            .expr(Expr::val(1))
                            .from(gradient_entity::evaluation::Entity)
                            .and_where(CEvaluation::Id.eq(evaluation_of_row))
                            .to_owned(),
                    ))
                    .to_owned();
                if let Some(names) = output_names_to_substitute {
                    build.and_where(
                        Expr::exists(
                            select_needed_outputs_missing_from_substitute_job_output_names(names),
                        )
                        .not(),
                    );
                }
                build
            }
            ClaimGate::Eval { evaluation } => select_nonterminal_evaluation_by_id(evaluation)
                .and_where(CEvaluation::Status.eq(EvaluationStatus::Queued))
                .to_owned(),
            ClaimGate::ClusterEval { evaluation } => {
                select_nonterminal_evaluation_by_id(evaluation)
                    .and_where(CEvaluation::Status.ne(EvaluationStatus::Waiting))
                    .to_owned()
            }
            ClaimGate::Continue { exec_job } => {
                select_nonterminal_evaluation_by_id(evaluation_of_row)
                    .and_where(Expr::exists(
                        Query::select()
                            .expr(Expr::val(1))
                            .from(gradient_entity::exec_job_continuation::Entity)
                            .and_where(CExecJobContinuation::ExecJob.eq(exec_job))
                            .and_where(CExecJobContinuation::Status.eq(ContinuationStatus::Queued))
                            .to_owned(),
                    ))
                    .to_owned()
            }
            ClaimGate::SbomOutputs { evaluation } => {
                select_nonterminal_evaluation_by_id(evaluation)
            }
            ClaimGate::Exec { exec_job } => Query::select()
                .expr(Expr::val(1))
                .from(gradient_entity::exec_job::Entity)
                .and_where(CExecJob::Id.eq(exec_job))
                .and_where(CExecJob::Status.eq(ExecJobStatus::Queued))
                .to_owned(),
        };

        Expr::exists(subject)
    }
}

fn select_nonterminal_evaluation_by_id(evaluation: EvaluationId) -> SelectStatement {
    Query::select()
        .expr(Expr::val(1))
        .from(gradient_entity::evaluation::Entity)
        .and_where(CEvaluation::Id.eq(evaluation))
        .and_where(CEvaluation::Status.is_not_in(EvaluationStatus::TERMINAL))
        .to_owned()
}

fn select_needed_outputs_missing_from_substitute_job_output_names(
    names: Vec<String>,
) -> SelectStatement {
    use gradient_entity::derivation_output::Entity as EDerivationOutput;

    Query::select()
        .expr(Expr::val(1))
        .from(EDerivationOutput)
        .and_where(
            Expr::col((EDerivationOutput, CDerivationOutput::Derivation)).equals((
                gradient_entity::derivation_build::Entity,
                CDerivationBuild::Derivation,
            )),
        )
        .and_where(Expr::cust(
            "\"derivation_output\".\"name\" <> ALL(\"derivation_build\".\"unneeded_outputs\")",
        ))
        .and_where(Expr::col((EDerivationOutput, CDerivationOutput::Name)).is_not_in(names))
        .to_owned()
}

pub async fn claim_assignment<C: ConnectionTrait>(
    db: &C,
    row: MDispatchedJob,
    gate: ClaimGate,
) -> Result<bool, DbErr> {
    let claimed = db.execute(&claim_statement(row, gate)?).await?;

    Ok(claimed.rows_affected() == 1)
}

pub(crate) fn claim_statement(
    row: MDispatchedJob,
    gate: ClaimGate,
) -> Result<InsertStatement, DbErr> {
    let connection = row.worker_connection;
    let evaluation = row.evaluation_id;
    let row = row.into_active_model();
    let (columns, values): (Vec<CDispatchedJob>, Vec<Expr>) = CDispatchedJob::iter()
        .filter_map(|c| row.get(c).into_value().map(|v| (c, Expr::val(v))))
        .unzip();

    let gated = Query::select()
        .exprs(values)
        .and_where(gate.holds(evaluation))
        .and_where(
            Expr::exists(
                Query::select()
                    .expr(Expr::val(1))
                    .from(EFleetSettings)
                    .and_where(Expr::col(CFleetSettings::Draining))
                    .to_owned(),
            )
            .not(),
        )
        .and_where(Expr::exists(
            Query::select()
                .expr(Expr::val(1))
                .from(EWorkerConnection)
                .and_where(CWorkerConnection::Id.eq(connection))
                .and_where(CWorkerConnection::DisconnectedAt.is_null())
                .to_owned(),
        ))
        .to_owned();
    let mut insert = Query::insert();
    insert
        .into_table(EDispatchedJob)
        .columns(columns)
        .select_from(gated)
        .map_err(|e| DbErr::Custom(e.to_string()))?
        .on_conflict(
            OnConflict::column(CDispatchedJob::JobId)
                .target_and_where(Expr::col(CDispatchedJob::FinishedAt).is_null())
                .do_nothing()
                .to_owned(),
        );

    Ok(insert)
}

pub async fn latest_eval_jobs<C: ConnectionTrait>(
    db: &C,
    evaluations: &[EvaluationId],
) -> Result<HashMap<EvaluationId, DispatchedJobId>, DbErr> {
    let rows = crate::fetch_in_chunks(evaluations, |chunk| async move {
        EDispatchedJob::find()
            .select_only()
            .column(CDispatchedJob::EvaluationId)
            .column(CDispatchedJob::Id)
            .filter(CDispatchedJob::Kind.eq(DispatchedJobKind::Eval))
            .filter(CDispatchedJob::JobId.starts_with(EVAL_KEY_PREFIX))
            .filter(CDispatchedJob::EvaluationId.is_in(chunk))
            .order_by_asc(CDispatchedJob::DispatchedAt)
            .into_tuple::<(EvaluationId, DispatchedJobId)>()
            .all(db)
            .await
    })
    .await?;

    Ok(rows.into_iter().collect())
}

pub async fn find_newest_dispatched_job_assignment_for_job_keys<C: ConnectionTrait>(
    db: &C,
    job_keys: Vec<String>,
) -> Result<Option<(DispatchedJobId, EvaluationId, ProjectId)>, DbErr> {
    EDispatchedJob::find()
        .select_only()
        .column(CDispatchedJob::Id)
        .column(CDispatchedJob::EvaluationId)
        .column(CDispatchedJob::Project)
        .filter(CDispatchedJob::JobId.is_in(job_keys))
        .order_by_desc(CDispatchedJob::DispatchedAt)
        .into_tuple()
        .one(db)
        .await
}

pub async fn find_next_dispatched_job_id_for_job_key_after<C: ConnectionTrait>(
    db: &C,
    job_key: &str,
    after: chrono::NaiveDateTime,
) -> Result<Option<DispatchedJobId>, DbErr> {
    EDispatchedJob::find()
        .select_only()
        .column(CDispatchedJob::Id)
        .filter(CDispatchedJob::JobId.eq(job_key))
        .filter(CDispatchedJob::DispatchedAt.gt(after))
        .order_by_asc(CDispatchedJob::DispatchedAt)
        .into_tuple::<DispatchedJobId>()
        .one(db)
        .await
}

/// `Completed` rows are not counted. The evaluation runs again after one only if the job just
/// fetched the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvaluationAttemptCounts {
    pub all: u64,
    pub without_lost_workers: u64,
}

pub async fn eval_attempts<C: ConnectionTrait>(
    db: &C,
    job_key: &str,
) -> Result<EvaluationAttemptCounts, DbErr> {
    let row = db
        .query_one_raw(COUNT_EVAL_ATTEMPTS.bind([job_key.into()]))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound(job_key.to_owned()))?;
    let count = |column| row.try_get::<i64>("", column).map(|count| count as u64);

    Ok(EvaluationAttemptCounts {
        all: count("all_attempts")?,
        without_lost_workers: count("without_lost_workers")?,
    })
}

pub(crate) fn abandoned_by_proxy_sql(dispatched_job: &str) -> String {
    format!(
        "({dispatched_job}.outcome IS NOT DISTINCT FROM {abandoned} \
          AND EXISTS (SELECT 1 FROM worker_connection wc \
            WHERE wc.id = {dispatched_job}.worker_connection AND wc.reason = {removed}))",
        abandoned = i16::from(DispatchedJobOutcome::Abandoned),
        removed = i16::from(ConnectionCloseReason::ProxyRemovedWorker),
    )
}

fn abandoned_by_lost_connection_sql(dispatched_job: &str) -> String {
    format!(
        "({dispatched_job}.outcome IS NOT DISTINCT FROM {abandoned} \
          AND EXISTS (SELECT 1 FROM worker_connection wc \
            WHERE wc.id = {dispatched_job}.worker_connection \
              AND wc.reason IN ({disconnected}, {moved}) \
              AND wc.disconnected_at <= {dispatched_job}.finished_at))",
        abandoned = i16::from(DispatchedJobOutcome::Abandoned),
        disconnected = i16::from(ConnectionCloseReason::Disconnected),
        moved = i16::from(ConnectionCloseReason::Moved),
    )
}

fn count_eval_attempts_sql() -> String {
    format!(
        "SELECT count(*) FILTER (WHERE NOT {removed}) AS all_attempts, \
           count(*) FILTER (WHERE outcome IS DISTINCT FROM {abandoned}) AS without_lost_workers \
         FROM dispatched_job WHERE job_id = $1 AND outcome IS DISTINCT FROM {completed}",
        removed = abandoned_by_proxy_sql("dispatched_job"),
        abandoned = i16::from(DispatchedJobOutcome::Abandoned),
        completed = i16::from(DispatchedJobOutcome::Completed),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobEndCounts {
    pub ended_by_worker: u64,
    pub lost_workers: u64,
}

pub async fn count_sbom_job_worker_assignments<C: ConnectionTrait>(
    db: &C,
    job_key: &str,
) -> Result<JobEndCounts, DbErr> {
    let row = db
        .query_one_raw(COUNT_SBOM_JOB_WORKER_ASSIGNMENTS.bind([job_key.into()]))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound(job_key.to_owned()))?;
    let count = |column| row.try_get::<i64>("", column).map(|count| count as u64);

    Ok(JobEndCounts {
        ended_by_worker: count("ended_by_worker")?,
        lost_workers: count("lost_workers")?,
    })
}

crate::sql_fn! {
    COUNT_EVAL_ATTEMPTS = count_eval_attempts_sql,
        params = [Text("eval:0")];

    COUNT_SBOM_JOB_WORKER_ASSIGNMENTS = || format!(
        "SELECT count(*) FILTER (WHERE outcome IS DISTINCT FROM {abandoned}) AS ended_by_worker, \
           count(*) FILTER (WHERE {lost_connection}) AS lost_workers \
         FROM dispatched_job WHERE job_id = $1",
        abandoned = i16::from(DispatchedJobOutcome::Abandoned),
        lost_connection = abandoned_by_lost_connection_sql("dispatched_job"),
    ),
        params = [Text("sbom-outputs:0")];

    SELECT_JOBS_REMOVED_BY_PROXY = || format!(
        "SELECT job_id FROM (SELECT DISTINCT ON (job_id) job_id, outcome, worker_connection \
           FROM dispatched_job WHERE job_id = ANY($1::text[]) \
           ORDER BY job_id, dispatched_at DESC) last_assignment \
         WHERE {}",
        abandoned_by_proxy_sql("last_assignment"),
    ),
        params = [Texts("build:0", 50)];
}

pub async fn select_jobs_ended_by_proxy_worker_removal<C: ConnectionTrait>(
    db: &C,
    job_keys: &[String],
) -> Result<HashSet<String>, DbErr> {
    db.query_all_raw(SELECT_JOBS_REMOVED_BY_PROXY.bind([job_keys.to_vec().into()]))
        .await?
        .into_iter()
        .map(|row| row.try_get("", "job_id"))
        .collect()
}

const LOST_DISPATCH_CLOSE_CHUNK: u64 = 1_000;

pub async fn abandon_open_assignment<C: ConnectionTrait>(
    db: &C,
    assignment_id: DispatchedJobId,
) -> Result<u64, DbErr> {
    abandon_open(db, CDispatchedJob::Id.eq(assignment_id)).await
}

pub async fn finish_dispatched_job<C: ConnectionTrait>(
    db: &C,
    dispatched_job: DispatchedJobId,
    received_at: chrono::NaiveDateTime,
    outcome: DispatchedJobOutcome,
) -> Result<u64, DbErr> {
    let finished = EDispatchedJob::update_many()
        .col_expr(CDispatchedJob::FinishedAt, Expr::value(received_at))
        .col_expr(CDispatchedJob::Outcome, Expr::value(i16::from(outcome)))
        .filter(CDispatchedJob::Id.eq(dispatched_job))
        .filter(CDispatchedJob::FinishedAt.is_null())
        .exec(db)
        .await?;

    Ok(finished.rows_affected)
}

fn id_is_any(ids: &[DispatchedJobId]) -> Expr {
    let ids: Vec<uuid::Uuid> = ids.iter().map(|d| d.into_inner()).collect();
    Expr::cust_with_values(r#""dispatched_job"."id" = ANY($1)"#, [Value::from(ids)])
}

pub async fn abandon_open_assignments<C: ConnectionTrait>(
    db: &C,
    assignments: &[DispatchedJobId],
) -> Result<Vec<String>, DbErr> {
    if assignments.is_empty() {
        return Ok(Vec::new());
    }

    abandon_open_returning_keys(db, id_is_any(assignments)).await
}

pub async fn close_worker_open_dispatches<C: ConnectionTrait>(
    db: &C,
    worker_id: &str,
    job_ids: &[String],
) -> Result<Vec<String>, DbErr> {
    if job_ids.is_empty() {
        return Ok(Vec::new());
    }

    abandon_open_returning_keys(
        db,
        CDispatchedJob::WorkerId
            .eq(worker_id)
            .and(CDispatchedJob::JobId.is_in(job_ids.iter().cloned())),
    )
    .await
}

pub async fn abandon_jobs_on_closed_connections<C>(
    db: &C,
    assignments: &[DispatchedJobId],
) -> Result<Vec<String>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    if assignments.is_empty() {
        return Ok(Vec::new());
    }

    abandon_open_locked(
        db,
        id_is_any(assignments)
            .and(Expr::cust(connection_is_open_sql()).not())
            .and(Expr::cust(worker_reconnected_sql()).not()),
        None,
    )
    .await
}

pub async fn abandon_open_except_taken_over<C>(
    db: &C,
    assignments: &[DispatchedJobId],
    own: ServerInstanceId,
) -> Result<Vec<String>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    if assignments.is_empty() {
        return Ok(Vec::new());
    }

    let on_open_connection_of_other_instance = Expr::cust_with_values(
        r#"EXISTS (SELECT 1 FROM worker_connection wc WHERE wc.id = "dispatched_job"."worker_connection" AND wc.disconnected_at IS NULL AND wc.server_instance IS DISTINCT FROM $1)"#,
        [Value::from(own.into_inner())],
    );
    let left_for_a_reclaim_elsewhere = CDispatchedJob::ClusterAttempt
        .is_null()
        .and(Expr::cust(connection_is_open_sql()).not())
        .and(Expr::cust(worker_reconnected_sql()));
    abandon_open_locked(
        db,
        id_is_any(assignments)
            .and(on_open_connection_of_other_instance.not())
            .and(left_for_a_reclaim_elsewhere.not()),
        None,
    )
    .await
}

pub async fn abandon_open_assignments_for_inactive_workers<C>(db: &C) -> Result<Vec<String>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    abandon_open_locked(
        db,
        CDispatchedJob::ClusterAttempt
            .is_null()
            .and(Expr::cust(job_is_live_sql()).not()),
        Some(LOST_DISPATCH_CLOSE_CHUNK),
    )
    .await
}

/// Lock the rows first, then close them in the second statement. A single UPDATE can wait for row
/// locks and recheck the rows themselves, but that UPDATE can read `worker_connection` from an old
/// snapshot. Then that UPDATE can close rows that a reclaim moved to the open connection in the
/// meantime. The second statement can read with a new snapshot and confirm the move.
async fn abandon_open_locked<C>(
    db: &C,
    scope: Expr,
    limit: Option<u64>,
) -> Result<Vec<String>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let txn = db.begin().await?;
    let closed = lock_and_abandon_open_dispatched_jobs(&txn, scope, limit).await?;
    txn.commit().await?;

    Ok(abandoned_job_ids(closed))
}

async fn lock_and_abandon_open_dispatched_jobs(
    txn: &DatabaseTransaction,
    scope: Expr,
    limit: Option<u64>,
) -> Result<Vec<MDispatchedJob>, DbErr> {
    let locked: Vec<DispatchedJobId> = EDispatchedJob::find()
        .select_only()
        .column(CDispatchedJob::Id)
        .filter(scope.clone())
        .filter(CDispatchedJob::FinishedAt.is_null())
        .order_by_asc(CDispatchedJob::Id)
        .limit(limit)
        .lock(LockType::NoKeyUpdate)
        .into_tuple()
        .all(txn)
        .await?;
    if locked.is_empty() {
        return Ok(Vec::new());
    }

    abandon_open_update(id_is_any(&locked).and(scope))
        .exec_with_returning(txn)
        .await
}

pub async fn abandon_unreported_jobs<C>(
    db: &C,
    worker_id: &str,
    listed: &[DispatchedJobId],
    connection: WorkerConnectionId,
) -> Result<Vec<String>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    abandon_open_locked(
        db,
        CDispatchedJob::WorkerId
            .eq(worker_id)
            .and(CDispatchedJob::ClusterAttempt.is_null())
            .and(id_is_any(listed).not())
            .and(Expr::cust_with_values(
                r#""dispatched_job"."worker_connection" IS DISTINCT FROM $1"#,
                [Value::from(connection.into_inner())],
            )),
        None,
    )
    .await
}

pub async fn abandon_worker_jobs_except_reported<C>(
    db: &C,
    worker_id: &str,
    own: ServerInstanceId,
    reported: &[DispatchedJobId],
) -> Result<Vec<String>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let on_another_running_instance = Expr::cust_with_values(
        r#"EXISTS (SELECT 1 FROM worker_connection wc WHERE wc.id = "dispatched_job"."worker_connection" AND wc.server_instance <> $1 AND wc.reason IS DISTINCT FROM $2)"#,
        [
            Value::from(own.into_inner()),
            Value::from(i16::from(ConnectionCloseReason::ServerEnded)),
        ],
    );
    abandon_open_locked(
        db,
        CDispatchedJob::WorkerId
            .eq(worker_id)
            .and(CDispatchedJob::ClusterAttempt.is_null())
            .and(id_is_any(reported).not())
            .and(on_another_running_instance.not()),
        None,
    )
    .await
}

pub async fn move_open_jobs_to_connection<C: ConnectionTrait>(
    db: &C,
    worker_id: &str,
    listed: &[DispatchedJobId],
    connection: WorkerConnectionId,
) -> Result<Vec<DispatchedJobId>, DbErr> {
    if listed.is_empty() {
        return Ok(Vec::new());
    }

    let not_cluster_or_same_instance = CDispatchedJob::ClusterAttempt.is_null().or(Expr::cust_with_values(
        r#"EXISTS (SELECT 1 FROM worker_connection sent JOIN worker_connection new ON new.server_instance = sent.server_instance WHERE sent.id = "dispatched_job"."worker_connection" AND new.id = $1)"#,
        [Value::from(connection.into_inner())],
    ));
    let moved = EDispatchedJob::update_many()
        .col_expr(CDispatchedJob::WorkerConnection, Expr::value(connection))
        .filter(
            CDispatchedJob::Id.in_subquery(lock_open_jobs_in_id_order(
                id_is_any(listed)
                    .and(CDispatchedJob::WorkerId.eq(worker_id))
                    .and(not_cluster_or_same_instance),
            )),
        )
        .filter(CDispatchedJob::FinishedAt.is_null())
        .exec_with_returning(db)
        .await?;

    Ok(moved.into_iter().map(|row| row.id).collect())
}

pub async fn assignment_rows<C: ConnectionTrait>(
    db: &C,
    ids: &[DispatchedJobId],
) -> Result<Vec<MDispatchedJob>, DbErr> {
    crate::fetch_in_chunks(ids, |chunk| async move {
        EDispatchedJob::find()
            .filter(CDispatchedJob::Id.is_in(chunk))
            .all(db)
            .await
    })
    .await
}

pub async fn find_open_dispatched_job<C: ConnectionTrait>(
    db: &C,
    job_id: &str,
) -> Result<Option<MDispatchedJob>, DbErr> {
    EDispatchedJob::find()
        .filter(CDispatchedJob::JobId.eq(job_id))
        .filter(CDispatchedJob::FinishedAt.is_null())
        .one(db)
        .await
}

pub async fn lock_assignment_if_open(
    txn: &DatabaseTransaction,
    assignment: DispatchedJobId,
) -> Result<bool, DbErr> {
    let open = EDispatchedJob::find_by_id(assignment)
        .select_only()
        .column(CDispatchedJob::Id)
        .filter(CDispatchedJob::FinishedAt.is_null())
        .lock(LockType::Share)
        .into_tuple::<DispatchedJobId>()
        .one(txn)
        .await?;

    Ok(open.is_some())
}

pub async fn find_open_dispatched_jobs<C: ConnectionTrait>(
    db: &C,
    job_ids: &[String],
) -> Result<Vec<(String, String)>, DbErr> {
    crate::fetch_in_chunks(job_ids, |chunk| async move {
        EDispatchedJob::find()
            .select_only()
            .column(CDispatchedJob::JobId)
            .column(CDispatchedJob::WorkerId)
            .filter(CDispatchedJob::JobId.is_in(chunk))
            .filter(CDispatchedJob::FinishedAt.is_null())
            .into_tuple()
            .all(db)
            .await
    })
    .await
}

pub async fn find_worker_id_and_project_by_dispatched_job_id<C: ConnectionTrait>(
    db: &C,
    dispatched_job: DispatchedJobId,
) -> Result<Option<(String, ProjectId)>, DbErr> {
    EDispatchedJob::find_by_id(dispatched_job)
        .select_only()
        .column(CDispatchedJob::WorkerId)
        .column(CDispatchedJob::Project)
        .into_tuple::<(String, ProjectId)>()
        .one(db)
        .await
}

#[macro_export]
macro_rules! lock_dispatched_job_in_id_order {
    () => {
        "dj.id IN (SELECT id FROM dispatched_job WHERE id = ANY($1::uuid[]) ORDER BY id FOR NO KEY UPDATE)"
    };
}

pub(crate) fn lock_open_jobs_in_id_order(scope: impl IntoCondition) -> SelectStatement {
    Query::select()
        .column(CDispatchedJob::Id)
        .from(EDispatchedJob)
        .cond_where(scope)
        .and_where(CDispatchedJob::FinishedAt.is_null())
        .order_by(CDispatchedJob::Id, sea_orm::Order::Asc)
        .lock(LockType::NoKeyUpdate)
        .to_owned()
}

fn abandon_open_update(scope: Expr) -> sea_orm::UpdateMany<EDispatchedJob> {
    EDispatchedJob::update_many()
        .col_expr(
            CDispatchedJob::FinishedAt,
            Expr::value(gradient_types::now()),
        )
        .col_expr(
            CDispatchedJob::Outcome,
            Expr::value(i16::from(DispatchedJobOutcome::Abandoned)),
        )
        .filter(CDispatchedJob::Id.in_subquery(lock_open_jobs_in_id_order(scope)))
        .filter(CDispatchedJob::FinishedAt.is_null())
}

pub(crate) async fn abandon_open<C: ConnectionTrait>(db: &C, scope: Expr) -> Result<u64, DbErr> {
    Ok(abandon_open_update(scope).exec(db).await?.rows_affected)
}

pub(crate) async fn abandon_open_returning_keys<C: ConnectionTrait>(
    db: &C,
    scope: Expr,
) -> Result<Vec<String>, DbErr> {
    let closed = abandon_open_update(scope).exec_with_returning(db).await?;

    Ok(abandoned_job_ids(closed))
}

fn abandoned_job_ids(rows: Vec<MDispatchedJob>) -> Vec<String> {
    rows.into_iter().filter_map(|row| row.job_id).collect()
}

pub async fn dispatched_job_metric_phases<C: ConnectionTrait>(
    db: &C,
    dispatched_job: DispatchedJobId,
) -> Result<Vec<ResourceUsageSegment>, DbErr> {
    use gradient_entity::derivation_metric::{
        Column as CDerivationMetric, Entity as EDerivationMetric,
    };

    let phases: Option<Option<serde_json::Value>> = EDerivationMetric::find()
        .select_only()
        .column(CDerivationMetric::CpuRamPhases)
        .filter(CDerivationMetric::DispatchedJob.eq(dispatched_job))
        .filter(CDerivationMetric::CpuRamPhases.is_not_null())
        .order_by_desc(CDerivationMetric::CreatedAt)
        .into_tuple()
        .one(db)
        .await?;

    Ok(phases
        .flatten()
        .and_then(|json| serde_json::from_value(json).ok())
        .unwrap_or_default())
}

pub async fn load_package_names<C: ConnectionTrait>(
    db: &C,
    dispatched_jobs: &[DispatchedJobId],
) -> Result<HashMap<DispatchedJobId, String>, DbErr> {
    if dispatched_jobs.is_empty() {
        return Ok(HashMap::new());
    }

    let rows: Vec<(DispatchedJobId, serde_json::Value)> = EDispatchedJob::find()
        .select_only()
        .column(CDispatchedJob::Id)
        .column(CDispatchedJob::JobContext)
        .filter(id_is_any(dispatched_jobs))
        .into_tuple()
        .all(db)
        .await?;

    Ok(rows
        .into_iter()
        .filter_map(|(id, context)| {
            let pname = context.get("pname")?.as_str()?.to_owned();
            Some((id, pname))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::build::BuildStatus;
    use gradient_entity::cluster_job::ClusterJobStatus;
    use gradient_entity::exec_job;
    use gradient_entity::ids::{ClusterAttemptId, ClusterJobId, ServerInstanceId};
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::{build_assignment, build_job_key, eval_assignment, shape};

    #[test]
    fn an_exec_key_names_its_job() {
        let id = gradient_entity::ids::ExecJobId::now_v7();
        assert_eq!(exec_job_of_key(&format!("{EXEC_KEY_PREFIX}{id}")), Some(id));
        assert_eq!(exec_job_of_key(&format!("{BUILD_KEY_PREFIX}{id}")), None);
    }

    #[test]
    fn a_continuation_key_names_its_job() {
        let job = ExecJobId::now_v7();
        assert_eq!(
            exec_job_of_continuation_key(&format!("{CONTINUE_KEY_PREFIX}{job}")),
            Some(job)
        );
        assert_eq!(
            exec_job_of_continuation_key(&format!("{EVAL_KEY_PREFIX}{}", EvaluationId::now_v7())),
            None
        );
    }

    #[test]
    fn only_a_build_key_names_a_shared_build() {
        let shared_build = DerivationBuildId::now_v7();
        assert_eq!(
            shared_build_of_key(&format!("{BUILD_KEY_PREFIX}{shared_build}")),
            Some(shared_build)
        );
        assert_eq!(
            shared_build_of_key(&format!("{EVAL_KEY_PREFIX}{}", EvaluationId::now_v7())),
            None
        );
        assert_eq!(shared_build_of_key("build:not-a-uuid"), None);
    }

    #[test]
    fn only_an_eval_key_names_an_evaluation() {
        let evaluation = EvaluationId::now_v7();
        assert_eq!(
            eval_of_key(&format!("{EVAL_KEY_PREFIX}{evaluation}")),
            Some(evaluation)
        );
        assert_eq!(
            eval_of_key(&format!(
                "{BUILD_KEY_PREFIX}{}",
                DerivationBuildId::now_v7()
            )),
            None
        );
    }

    async fn claimed(
        db: &TestDatabase,
        evaluation: EvaluationId,
        shared_build: DerivationBuildId,
        output_names_to_substitute: Option<Vec<&str>>,
    ) -> bool {
        let row = MDispatchedJob {
            worker_connection: Some(db.ensure_open_worker_connection_id("worker").await),
            ..build_assignment(
                evaluation,
                db.project_of(evaluation).await,
                db.task_of(evaluation).await,
                shared_build,
                gradient_types::now(),
            )
        };
        let gate = ClaimGate::Build {
            shared_build,
            output_names_to_substitute: output_names_to_substitute
                .map(|names| names.into_iter().map(str::to_owned).collect()),
        };

        claim_assignment(&db.connection(), row, gate)
            .await
            .expect("the claim runs")
    }

    #[tokio::test]
    async fn claim_build_assignment_succeeds_only_for_queued_shared_build_in_matching_mode_without_open_assignment_for_job()
     {
        const QUEUED: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-queued.drv";
        const DONE: &str = "/nix/store/0c7kxbq0fdq6pnxpzhg5yvbbrylx4v3f-done.drv";
        const AVAILABLE: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-available.drv";
        const FULL: &str = "/nix/store/0c0f6hb8s2q2wbdrhl5ch9fwr8v2rq7x-full.drv";
        let evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(evaluation)
            .derivation(QUEUED)
            .build_status(BuildStatus::Queued)
            .derivation(DONE)
            .build_status(BuildStatus::Completed)
            .derivation(AVAILABLE)
            .output("11111111111111111111111111111111")
            .named_output("22222222222222222222222222222222", "dev")
            .unneeded_output("33333333333333333333333333333333", "doc")
            .build_status(BuildStatus::Queued)
            .cache_available()
            .derivation(FULL)
            .build_status(BuildStatus::Queued)
            .into_database()
            .await;
        let (queued, done, available, full) = (
            db.shared_build(QUEUED).await.id,
            db.shared_build(DONE).await.id,
            db.shared_build(AVAILABLE).await.id,
            db.shared_build(FULL).await.id,
        );

        let first = claimed(&db, evaluation, queued, None).await;
        let while_open = claimed(&db, evaluation, queued, None).await;
        abandon_open(
            &db.connection(),
            CDispatchedJob::JobId.eq(build_job_key(queued)),
        )
        .await
        .expect("the assignment closes");
        let after_close = claimed(&db, evaluation, queued, None).await;
        let finished = claimed(&db, evaluation, done, None).await;
        let passthrough_of_available = claimed(&db, evaluation, available, None).await;
        let missing_needed_output = claimed(&db, evaluation, available, Some(vec!["out"])).await;
        let all_needed_outputs =
            claimed(&db, evaluation, available, Some(vec!["out", "dev"])).await;
        let substitute_of_unavailable = claimed(&db, evaluation, full, Some(vec!["out"])).await;

        let mut open: Vec<_> = db
            .rows::<EDispatchedJob>()
            .await
            .into_iter()
            .filter(|row| row.finished_at.is_none())
            .filter_map(|row| row.job_id)
            .collect();
        open.sort();
        db.finish().await;
        assert!(first && after_close && all_needed_outputs);
        assert!(
            !while_open
                && !finished
                && !passthrough_of_available
                && !missing_needed_output
                && !substitute_of_unavailable
        );
        let mut expected = vec![build_job_key(queued), build_job_key(available)];
        expected.sort();
        assert_eq!(open, expected);
    }

    #[tokio::test]
    async fn claim_build_assignment_fails_for_a_deleted_evaluation() {
        const QUEUED: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-queued.drv";
        let evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(evaluation)
            .derivation(QUEUED)
            .build_status(BuildStatus::Queued)
            .into_database()
            .await;
        let shared_build = db.shared_build(QUEUED).await.id;
        let row = MDispatchedJob {
            worker_connection: Some(db.ensure_open_worker_connection_id("worker").await),
            evaluation_id: EvaluationId::now_v7(),
            ..build_assignment(
                evaluation,
                db.project_of(evaluation).await,
                db.task_of(evaluation).await,
                shared_build,
                gradient_types::now(),
            )
        };
        let gate = ClaimGate::Build {
            shared_build,
            output_names_to_substitute: None,
        };

        let claimed = claim_assignment(&db.connection(), row, gate)
            .await
            .expect("the claim runs");
        let open = db.rows::<EDispatchedJob>().await.len();
        db.finish().await;
        assert!(!claimed);
        assert_eq!(open, 0);
    }

    async fn eval_row(db: &TestDatabase, evaluation: EvaluationId) -> MDispatchedJob {
        MDispatchedJob {
            worker_connection: Some(db.ensure_open_worker_connection_id("worker").await),
            ..eval_assignment(
                evaluation,
                db.project_of(evaluation).await,
                db.task_of(evaluation).await,
                gradient_types::now(),
            )
        }
    }

    async fn claim_eval(db: &TestDatabase, evaluation: EvaluationId) -> bool {
        claim_assignment(
            &db.connection(),
            eval_row(db, evaluation).await,
            ClaimGate::Eval { evaluation },
        )
        .await
        .expect("the claim runs")
    }

    async fn claim_exec(db: &TestDatabase, evaluation: EvaluationId, exec_job: ExecJobId) -> bool {
        let row = MDispatchedJob {
            kind: DispatchedJobKind::Exec,
            job_id: Some(format!("{EXEC_KEY_PREFIX}{exec_job}")),
            ..eval_row(db, evaluation).await
        };

        claim_assignment(&db.connection(), row, ClaimGate::Exec { exec_job })
            .await
            .expect("the claim runs")
    }

    #[tokio::test]
    async fn a_job_s_measured_phases_and_package_come_from_its_own_rows() {
        let (measured, unmeasured) = (DispatchedJobId::now_v7(), DispatchedJobId::now_v7());
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-hello.drv")
            .eval_assignment()
            .assignment_option(|a| {
                a.id = measured;
                a.job_context = serde_json::json!({ "pname": "hello" });
            })
            .eval_assignment()
            .assignment_option(|a| {
                a.id = unmeasured;
                a.job_id = None;
            })
            .derivation_metric(|m| {
                m.dispatched_job = Some(measured);
                m.cpu_ram_phases = Some(serde_json::json!([
                    { "duration_ms": 4000, "avg_millicores": 2500, "peak_ram_mb": 900 },
                    { "duration_ms": 1000, "avg_millicores": 1000, "peak_ram_mb": 300 },
                ]));
            })
            .into_database()
            .await;
        let conn = db.connection();

        let phases = dispatched_job_metric_phases(&conn, measured).await.unwrap();
        let none = dispatched_job_metric_phases(&conn, unmeasured)
            .await
            .unwrap();
        let names = load_package_names(&conn, &[measured, unmeasured])
            .await
            .unwrap();
        db.finish().await;

        assert_eq!(
            phases,
            [
                ResourceUsageSegment {
                    duration_ms: 4000,
                    avg_millicores: 2500,
                    peak_ram_mb: 900,
                },
                ResourceUsageSegment {
                    duration_ms: 1000,
                    avg_millicores: 1000,
                    peak_ram_mb: 300,
                },
            ]
        );
        assert!(none.is_empty());
        assert_eq!(names, HashMap::from([(measured, "hello".to_owned())]));
    }

    #[tokio::test]
    async fn claim_wins_only_for_queued_evaluation_or_queued_exec_job() {
        let running = EvaluationId::now_v7();
        let ended: Vec<_> = [
            EvaluationStatus::Completed,
            EvaluationStatus::Failed,
            EvaluationStatus::Aborted,
        ]
        .into_iter()
        .map(|status| (EvaluationId::now_v7(), status))
        .collect();
        let mut seed = shape()
            .evaluation(running)
            .evaluation_status(EvaluationStatus::Queued)
            .derivation("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-a.drv")
            .entry_point("pkg.a");
        for (evaluation, status) in &ended {
            seed = seed.evaluation(*evaluation).evaluation_status(*status);
        }
        let db = seed.into_database().await;
        let conn = db.connection();
        let point = db
            .entry_point(running, "pkg.a")
            .await
            .expect("the entry point");
        let (queued, finished) = (ExecJobId::now_v7(), ExecJobId::now_v7());
        for (id, status, node_index) in [
            (queued, ExecJobStatus::Queued, 0),
            (finished, ExecJobStatus::Completed, 1),
        ] {
            crate::rows::insert::<exec_job::Entity, _>(
                &conn,
                exec_job::Model {
                    id,
                    evaluation: running,
                    entry_point: point.id,
                    program_derivation: point.derivation,
                    requirement: serde_json::json!({}),
                    spec: serde_json::json!({}),
                    status,
                    created_at: gradient_types::now(),
                    node_index,
                    ..Default::default()
                },
            )
            .await
            .expect("the exec job is written");
        }
        let won_eval = claim_eval(&db, running).await;
        let mut lost_evals = Vec::new();
        for (evaluation, _) in &ended {
            lost_evals.push(claim_eval(&db, *evaluation).await);
        }
        let won_exec = claim_exec(&db, running, queued).await;
        let lost_exec = claim_exec(&db, running, finished).await;

        let stored = db.rows::<EDispatchedJob>().await.len();
        db.finish().await;
        assert!(won_eval && won_exec);
        assert_eq!(lost_evals, [false; 3]);
        assert!(!lost_exec);
        assert_eq!(stored, 2);
    }

    #[tokio::test]
    async fn claim_accepted_only_while_queued() {
        let mut claimed = Vec::new();
        for status in [
            EvaluationStatus::Queued,
            EvaluationStatus::Fetching,
            EvaluationStatus::EvaluatingFlake,
            EvaluationStatus::EvaluatingDerivation,
            EvaluationStatus::Building,
            EvaluationStatus::Waiting,
        ] {
            let evaluation = EvaluationId::now_v7();
            let db = shape()
                .evaluation(evaluation)
                .evaluation_status(status)
                .into_database()
                .await;
            if claim_eval(&db, evaluation).await {
                claimed.push(status);
            }
            db.finish().await;
        }

        assert_eq!(claimed, [EvaluationStatus::Queued]);
    }

    #[tokio::test]
    async fn claims_lose_while_the_fleet_drains() {
        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        let conn = db.connection();

        crate::evaluations::draining::set_draining(&conn, true, None)
            .await
            .expect("the drain is stored");
        let while_draining = claim_eval(&db, evaluation).await;
        crate::evaluations::draining::set_draining(&conn, false, None)
            .await
            .expect("the drain ends");
        let after_draining = claim_eval(&db, evaluation).await;
        db.finish().await;

        assert!(!while_draining);
        assert!(after_draining);
    }

    #[tokio::test]
    async fn latest_eval_job_per_evaluation_is_newest_eval_kind_assignment() {
        let (first, second, unrequested) = (
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
        );
        let ids: Vec<DispatchedJobId> = (0..6).map(|_| DispatchedJobId::now_v7()).collect();
        let [
            older,
            newer,
            newest_build,
            newest_continuation,
            only,
            elsewhere,
        ] = ids[..]
        else {
            unreachable!()
        };
        let at = gradient_types::now();
        let hours = |h: i64| at - chrono::Duration::hours(h);
        let db = shape()
            .evaluation(first)
            .eval_assignment()
            .assignment_option(|a| a.id = older)
            .dispatched_at(hours(3))
            .eval_assignment()
            .assignment_option(|a| {
                a.id = newer;
                a.job_id = Some(format!("{EVAL_KEY_PREFIX}second-attempt"));
            })
            .dispatched_at(hours(2))
            .eval_assignment()
            .assignment_option(|a| {
                a.id = newest_build;
                a.kind = DispatchedJobKind::Compute;
                a.job_id = Some(format!("{BUILD_KEY_PREFIX}x"));
            })
            .dispatched_at(hours(1))
            .eval_assignment()
            .assignment_option(|a| {
                a.id = newest_continuation;
                a.job_id = Some(format!("{CONTINUE_KEY_PREFIX}x"));
            })
            .dispatched_at(hours(1))
            .evaluation(second)
            .eval_assignment()
            .assignment_option(|a| a.id = only)
            .dispatched_at(hours(4))
            .evaluation(unrequested)
            .eval_assignment()
            .assignment_option(|a| a.id = elsewhere)
            .into_database()
            .await;

        let latest = latest_eval_jobs(&db.connection(), &[first, second])
            .await
            .expect("the latest jobs read");

        db.finish().await;
        assert_eq!(latest, HashMap::from([(first, newer), (second, only)]));
    }

    #[tokio::test]
    async fn abandon_open_assignments_by_single_id_and_id_list_closes_only_matching_open_rows_as_abandoned()
     {
        let now = gradient_types::now();
        let long_ago = now - chrono::Duration::hours(2);
        let ids: Vec<DispatchedJobId> = (0..6).map(|_| DispatchedJobId::now_v7()).collect();
        let [other_worker, finished, kept, single, listed_a, listed_b] = ids[..] else {
            unreachable!()
        };
        let specs = [
            (other_worker, "w2", "k3"),
            (finished, "w1", "k4"),
            (kept, "w3", "k7"),
            (single, "w3", "k8"),
            (listed_a, "w3", "k9"),
            (listed_b, "w3", "k10"),
        ];
        let mut seed = shape().evaluation(EvaluationId::now_v7());
        for (id, worker, key) in specs {
            seed = seed.eval_assignment().assignment_option(move |a| {
                a.id = id;
                a.worker_id = worker.into();
                a.job_id = Some(key.into());
            });
            if id == finished {
                seed = seed.closed(DispatchedJobOutcome::Failed, long_ago);
            }
        }
        let db = seed.into_database().await;
        let conn = db.connection();

        let by_id = abandon_open_assignment(&conn, single).await;
        let by_list = abandon_open_assignments(&conn, &[listed_a, listed_b, finished]).await;
        let by_empty_list = abandon_open_assignments(&conn, &[]).await;

        let rows: HashMap<_, _> = db
            .rows::<EDispatchedJob>()
            .await
            .into_iter()
            .map(|row| (row.id, (row.finished_at.is_some(), row.outcome)))
            .collect();
        db.finish().await;
        assert_eq!(by_id.expect("update"), 1);
        let mut by_list = by_list.expect("update");
        by_list.sort();
        assert_eq!(by_list, ["k10", "k9"]);
        assert!(by_empty_list.expect("no-op").is_empty());
        let abandoned = (true, Some(DispatchedJobOutcome::Abandoned));
        for id in [single, listed_a, listed_b] {
            assert_eq!(rows[&id], abandoned);
        }
        for id in [other_worker, kept] {
            assert_eq!(rows[&id], (false, None));
        }
        assert_eq!(rows[&finished], (true, Some(DispatchedJobOutcome::Failed)));
    }

    async fn connection(
        conn: &impl ConnectionTrait,
        worker: &str,
        disconnected_at: Option<chrono::NaiveDateTime>,
        jobs_held_until: Option<chrono::NaiveDateTime>,
    ) -> WorkerConnectionId {
        crate::rows::insert::<EWorkerConnection, _>(
            conn,
            gradient_entity::worker_connection::Model {
                id: WorkerConnectionId::now_v7(),
                worker_id: worker.into(),
                connected_at: gradient_types::now(),
                disconnected_at,
                capabilities: serde_json::json!({}),
                jobs_held_until,
                ..Default::default()
            },
        )
        .await
        .expect("the connection is written")
        .id
    }

    async fn stamp(db: &TestDatabase, row: DispatchedJobId, connection: WorkerConnectionId) {
        db.execute(&format!(
            "UPDATE dispatched_job SET worker_connection = '{}' WHERE id = '{}'",
            connection.into_inner(),
            row.into_inner()
        ))
        .await;
    }

    #[tokio::test]
    async fn lost_dispatch_sweep_closes_only_rows_whose_connection_is_closed_past_its_hold() {
        let now = gradient_types::now();
        let (cluster, attempt) = (ClusterJobId::now_v7(), ClusterAttemptId::now_v7());
        let ids: Vec<DispatchedJobId> = (0..6).map(|_| DispatchedJobId::now_v7()).collect();
        let [on_open, held, expired, unowned, cluster_row, finished] = ids[..] else {
            unreachable!()
        };
        let mut seed = shape()
            .evaluation(EvaluationId::now_v7())
            .cluster(cluster, true, 2, ClusterJobStatus::Running, 1, now)
            .evaluation_member_of(cluster, "server", true, None)
            .cluster_attempt(cluster, attempt, Some(now), None, None);
        for id in ids.iter().copied() {
            seed = seed
                .evaluation(EvaluationId::now_v7())
                .eval_assignment()
                .assignment_option(move |a| {
                    a.id = id;
                    a.job_id = Some(format!("k-{id}"));
                    a.cluster_attempt = (id == cluster_row).then_some(attempt);
                });
            if id == finished {
                seed = seed.closed(DispatchedJobOutcome::Completed, now);
            }
        }
        let db = seed.into_database().await;
        let conn = db.connection();
        let past = now - chrono::Duration::minutes(5);
        let open = connection(&conn, "w1", None, None).await;
        let holding = connection(
            &conn,
            "w2",
            Some(past),
            Some(now + chrono::Duration::hours(1)),
        )
        .await;
        let lapsed = connection(&conn, "w3", Some(past), Some(past)).await;
        for (row, connection) in [
            (on_open, open),
            (held, holding),
            (expired, lapsed),
            (cluster_row, lapsed),
            (finished, lapsed),
        ] {
            stamp(&db, row, connection).await;
        }

        let mut closed = abandon_open_assignments_for_inactive_workers(&conn)
            .await
            .expect("the sweep runs");
        let again = abandon_open_assignments_for_inactive_workers(&conn)
            .await
            .expect("the sweep runs");

        let open_rows: Vec<DispatchedJobId> = db
            .rows::<EDispatchedJob>()
            .await
            .into_iter()
            .filter(|r| r.finished_at.is_none() && ids.contains(&r.id))
            .map(|r| r.id)
            .collect();
        db.finish().await;
        closed.sort();
        let mut expected = vec![format!("k-{expired}"), format!("k-{unowned}")];
        expected.sort();
        assert_eq!(closed, expected);
        assert!(again.is_empty(), "a closed row is never requeued twice");
        let mut open_rows = open_rows;
        open_rows.sort();
        let mut still_open = vec![on_open, held, cluster_row];
        still_open.sort();
        assert_eq!(open_rows, still_open);
    }

    #[tokio::test]
    async fn reclaim_moves_listed_rows_and_closes_unreported_and_unreclaimed_rows_of_the_worker() {
        let now = gradient_types::now();
        let ids: Vec<DispatchedJobId> = (0..6).map(|_| DispatchedJobId::now_v7()).collect();
        let [listed, unlisted, on_new, other_worker, finished, held] = ids[..] else {
            unreachable!()
        };
        let mut seed = shape();
        for id in ids.iter().copied() {
            let worker = if id == other_worker { "w2" } else { "w1" };
            seed = seed
                .evaluation(EvaluationId::now_v7())
                .eval_assignment()
                .assignment_option(move |a| {
                    a.id = id;
                    a.worker_id = worker.into();
                    a.job_id = Some(format!("k-{id}"));
                });
            if id == finished {
                seed = seed.closed(DispatchedJobOutcome::Completed, now);
            }
        }
        let db = seed.into_database().await;
        let conn = db.connection();
        let hold = Some(now + chrono::Duration::hours(1));
        let old = connection(&conn, "w1", Some(now), hold).await;
        let new = connection(&conn, "w1", None, None).await;
        for row in [listed, unlisted, other_worker, finished, held] {
            stamp(&db, row, old).await;
        }
        stamp(&db, on_new, new).await;

        let moved =
            move_open_jobs_to_connection(&conn, "w1", &[listed, finished, other_worker], new)
                .await
                .expect("the move runs");
        let unreported = abandon_unreported_jobs(&conn, "w1", &[listed, held], new)
            .await
            .expect("the close runs");
        let unreclaimed = abandon_jobs_on_closed_connections(&conn, &[listed, held, on_new])
            .await
            .expect("the close runs");

        let rows: HashMap<_, _> = db
            .rows::<EDispatchedJob>()
            .await
            .into_iter()
            .map(|r| (r.id, (r.finished_at.is_none(), r.worker_connection)))
            .collect();
        db.finish().await;
        assert_eq!(moved, [listed]);
        assert_eq!(unreported, [format!("k-{unlisted}")]);
        assert_eq!(unreclaimed, [format!("k-{held}")]);
        assert_eq!(rows[&listed], (true, Some(new)));
        assert_eq!(rows[&on_new], (true, Some(new)));
        assert_eq!(rows[&other_worker], (true, Some(old)));
        assert!(!rows[&unlisted].0);
        assert!(!rows[&held].0);
    }

    async fn sessions_waiting_on_a_lock(db: &TestDatabase) -> usize {
        db.texts(
            "SELECT pid::text FROM pg_stat_activity \
             WHERE wait_event_type = 'Lock' AND datname = current_database()",
        )
        .await
        .len()
    }

    #[tokio::test]
    async fn a_close_waiting_on_a_reclaim_move_keeps_the_row_the_move_put_on_an_open_connection() {
        let now = gradient_types::now();
        let row = DispatchedJobId::now_v7();
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .eval_assignment()
            .assignment_option(move |a| {
                a.id = row;
                a.worker_id = "w1".into();
                a.job_id = Some(format!("k-{row}"));
            })
            .into_database()
            .await;
        let conn = db.connection();
        let past = now - chrono::Duration::minutes(5);
        let lapsed = connection(&conn, "w1", Some(past), Some(past)).await;
        let new = connection(&conn, "w1", None, None).await;
        stamp(&db, row, lapsed).await;

        let mover = conn.begin().await.expect("the move transaction opens");
        let moved = move_open_jobs_to_connection(&mover, "w1", &[row], new)
            .await
            .expect("the move runs");
        let mut closes = tokio::task::JoinSet::new();
        closes.spawn({
            let conn = conn.clone();
            async move { abandon_open_assignments_for_inactive_workers(&conn).await }
        });
        closes.spawn({
            let conn = conn.clone();
            async move { abandon_jobs_on_closed_connections(&conn, &[row]).await }
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while sessions_waiting_on_a_lock(&db).await < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "both closes wait on the row lock of the move"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        mover.commit().await.expect("the move commits");
        let closed: Vec<Vec<String>> = closes
            .join_all()
            .await
            .into_iter()
            .map(|close| close.expect("the close runs"))
            .collect();

        let after = db.find::<EDispatchedJob>(row).await.expect("the row");
        db.finish().await;
        assert_eq!(moved, [row]);
        assert_eq!(closed, [Vec::<String>::new(), Vec::new()]);
        assert_eq!(
            (after.finished_at, after.worker_connection),
            (None, Some(new))
        );
    }

    #[tokio::test]
    async fn abandon_jobs_on_closed_connections_closes_rows_reconnected_on_same_instance_and_keeps_rows_reconnected_on_other_instances()
     {
        let now = gradient_types::now();
        let (elsewhere, same) = (DispatchedJobId::now_v7(), DispatchedJobId::now_v7());
        let mut seed = shape();
        for (id, worker) in [(elsewhere, "w1"), (same, "w2")] {
            seed = seed
                .evaluation(EvaluationId::now_v7())
                .eval_assignment()
                .assignment_option(move |a| {
                    a.id = id;
                    a.worker_id = worker.into();
                    a.job_id = Some(format!("k-{id}"));
                });
        }
        let db = seed.into_database().await;
        let conn = db.connection();
        let (first, second) = (ServerInstanceId::now_v7(), ServerInstanceId::now_v7());
        for (worker, row, reconnected_on) in [("w1", elsewhere, second), ("w2", same, first)] {
            let sent = connection(&conn, worker, Some(now), None).await;
            let current = connection(&conn, worker, None, None).await;
            for (connection, instance) in [(sent, first), (current, reconnected_on)] {
                db.execute(&format!(
                    "UPDATE worker_connection SET server_instance = '{}' WHERE id = '{}'",
                    instance.into_inner(),
                    connection.into_inner()
                ))
                .await;
            }
            stamp(&db, row, sent).await;
        }

        let closed = abandon_jobs_on_closed_connections(&conn, &[elsewhere, same])
            .await
            .expect("the close runs");

        db.finish().await;
        assert_eq!(closed, [format!("k-{same}")]);
    }

    #[tokio::test]
    async fn jobs_of_a_removed_worker_close_except_reported_ones_and_those_of_a_running_instance() {
        let ids: Vec<DispatchedJobId> = (0..7).map(|_| DispatchedJobId::now_v7()).collect();
        let [
            removed,
            lost,
            moved,
            on_other,
            on_ended,
            reported,
            other_worker,
        ] = ids[..]
        else {
            unreachable!()
        };
        let mut seed = shape();
        for id in ids.iter().copied() {
            let worker = if id == other_worker { "w2" } else { "w1" };
            seed = seed
                .evaluation(EvaluationId::now_v7())
                .eval_assignment()
                .assignment_option(move |a| {
                    a.id = id;
                    a.worker_id = worker.into();
                    a.job_id = Some(format!("k-{id}"));
                });
        }
        let db = seed.into_database().await;
        let conn = db.connection();
        let (own, other) = (ServerInstanceId::now_v7(), ServerInstanceId::now_v7());
        for (row, instance, reason) in [
            (removed, own, ConnectionCloseReason::ProxyRemovedWorker),
            (lost, own, ConnectionCloseReason::Disconnected),
            (moved, own, ConnectionCloseReason::Moved),
            (on_other, other, ConnectionCloseReason::Disconnected),
            (on_ended, other, ConnectionCloseReason::ServerEnded),
            (reported, own, ConnectionCloseReason::ProxyRemovedWorker),
            (other_worker, own, ConnectionCloseReason::ProxyRemovedWorker),
        ] {
            let sent = connection(&conn, "w1", Some(gradient_types::now()), None).await;
            db.execute(&format!(
                "UPDATE worker_connection SET server_instance = '{}', reason = {} WHERE id = '{}'",
                instance.into_inner(),
                i16::from(reason),
                sent.into_inner()
            ))
            .await;
            stamp(&db, row, sent).await;
        }

        let mut closed = abandon_worker_jobs_except_reported(&conn, "w1", own, &[reported])
            .await
            .expect("the close runs");

        let ended_by_removal = select_jobs_ended_by_proxy_worker_removal(&conn, &closed)
            .await
            .expect("the lookup runs");
        db.finish().await;
        closed.sort();
        let mut expected = [removed, lost, moved, on_ended].map(|id| format!("k-{id}"));
        expected.sort();
        assert_eq!(closed, expected);
        assert_eq!(
            ended_by_removal,
            HashSet::from([format!("k-{removed}")]),
            "a connection that ended before the removal keeps its reason"
        );
    }

    #[tokio::test]
    async fn only_the_last_assignment_decides_whether_a_removal_ended_a_job() {
        let evaluation = EvaluationId::now_v7();
        let key = format!("{EVAL_KEY_PREFIX}{evaluation}");
        let now = gradient_types::now();
        let (first, last) = (DispatchedJobId::now_v7(), DispatchedJobId::now_v7());
        let mut seed = shape().evaluation(evaluation);
        for (id, minutes_ago) in [(first, 2), (last, 1)] {
            let job_id = key.clone();
            seed = seed
                .eval_assignment()
                .assignment_option(move |a| {
                    a.id = id;
                    a.job_id = Some(job_id);
                    a.dispatched_at = now - chrono::Duration::minutes(minutes_ago);
                })
                .closed(DispatchedJobOutcome::Abandoned, now);
        }
        let db = seed.into_database().await;
        let conn = db.connection();
        for (row, reason) in [
            (first, ConnectionCloseReason::ProxyRemovedWorker),
            (last, ConnectionCloseReason::Disconnected),
        ] {
            let sent = connection(&conn, "w1", Some(now), None).await;
            db.execute(&format!(
                "UPDATE worker_connection SET reason = {} WHERE id = '{}'",
                i16::from(reason),
                sent.into_inner()
            ))
            .await;
            stamp(&db, row, sent).await;
        }

        let ended_by_removal = select_jobs_ended_by_proxy_worker_removal(&conn, &[key]).await;

        db.finish().await;
        assert_eq!(ended_by_removal.expect("the lookup runs"), HashSet::new());
    }

    #[tokio::test]
    async fn claim_on_a_closed_connection_loses() {
        let now = gradient_types::now();
        let evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Queued)
            .into_database()
            .await;
        let conn = db.connection();
        let closed = connection(&conn, "w1", Some(now), None).await;
        let open = connection(&conn, "w2", None, None).await;
        let row = |worker: &str, connection| {
            let db = &db;
            let worker = worker.to_owned();
            async move {
                MDispatchedJob {
                    worker_id: worker,
                    worker_connection: Some(connection),
                    ..eval_row(db, evaluation).await
                }
            }
        };

        let on_closed = claim_assignment(
            &conn,
            row("w1", closed).await,
            ClaimGate::Eval { evaluation },
        )
        .await;
        let on_open =
            claim_assignment(&conn, row("w2", open).await, ClaimGate::Eval { evaluation }).await;

        db.finish().await;
        assert!(!on_closed.expect("the claim runs"));
        assert!(on_open.expect("the claim runs"));
    }

    #[tokio::test]
    async fn test_job_key_sql_fragments_parse_to_keys_and_no_open_assignment_filters_jobs_with_open_assignment()
     {
        const OPEN: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-open.drv";
        const CLOSED: &str = "/nix/store/0c7kxbq0fdq6pnxpzhg5yvbbrylx4v3f-closed.drv";
        const NONE: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-none.drv";
        let now = gradient_types::now();
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(OPEN)
            .build_status(BuildStatus::Queued)
            .open_assignment()
            .derivation(CLOSED)
            .build_status(BuildStatus::Queued)
            .open_assignment()
            .closed(DispatchedJobOutcome::Completed, now)
            .derivation(NONE)
            .build_status(BuildStatus::Queued)
            .into_database()
            .await;
        let (build, evaluation, exec) = (
            DerivationBuildId::now_v7(),
            EvaluationId::now_v7(),
            ExecJobId::now_v7(),
        );
        let key = |fragment: String| {
            let db = &db;
            async move {
                db.texts(&format!("SELECT {fragment}"))
                    .await
                    .pop()
                    .expect("a key")
            }
        };
        let uuid = |id: uuid::Uuid| format!("'{id}'::uuid");

        let build_key = key(build_job_key_sql(&uuid(build.into_inner()))).await;
        let eval_key = key(eval_job_key_sql(&uuid(evaluation.into_inner()))).await;
        let exec_key = key(exec_job_key_sql(&uuid(exec.into_inner()))).await;
        let continuation_key = key(continuation_job_key_sql(&uuid(exec.into_inner()))).await;
        let without_open = db
            .texts(&format!(
                "SELECT b.id::text FROM derivation_build b WHERE {} ORDER BY 1",
                no_open_assignment_predicate(&build_job_key_sql("b.id"))
            ))
            .await;
        let (open, closed, none) = (
            db.shared_build(OPEN).await.id,
            db.shared_build(CLOSED).await.id,
            db.shared_build(NONE).await.id,
        );

        db.finish().await;
        assert_eq!(shared_build_of_key(&build_key), Some(build));
        assert_eq!(eval_of_key(&eval_key), Some(evaluation));
        assert_eq!(exec_job_of_key(&exec_key), Some(exec));
        assert_eq!(exec_job_of_continuation_key(&continuation_key), Some(exec));
        let mut expected = vec![closed.to_string(), none.to_string()];
        expected.sort();
        assert_eq!(without_open, expected);
        assert!(!without_open.contains(&open.to_string()));
    }

    #[tokio::test]
    async fn attempts_count_neither_companions_nor_the_completed_fetch_before_an_evaluation() {
        let evaluation = EvaluationId::now_v7();
        let key = format!("{EVAL_KEY_PREFIX}{evaluation}");
        let long_ago = gradient_types::now() - chrono::Duration::hours(1);
        let mut seed = shape().evaluation(evaluation);
        for (job_id, outcome) in [
            (key.clone(), DispatchedJobOutcome::Completed),
            (key.clone(), DispatchedJobOutcome::Failed),
            (key.clone(), DispatchedJobOutcome::Abandoned),
            (format!("{key}:1"), DispatchedJobOutcome::Failed),
        ] {
            seed = seed
                .eval_assignment()
                .assignment_option(move |a| a.job_id = Some(job_id))
                .closed(outcome, long_ago);
        }
        let db = seed.into_database().await;

        let counts = eval_attempts(&db.connection(), &key).await;

        db.finish().await;
        assert_eq!(
            counts.expect("the count runs"),
            EvaluationAttemptCounts {
                all: 2,
                without_lost_workers: 1,
            }
        );
    }

    #[tokio::test]
    async fn attempts_ended_by_the_removal_of_the_worker_through_its_proxy_do_not_count() {
        let evaluation = EvaluationId::now_v7();
        let key = format!("{EVAL_KEY_PREFIX}{evaluation}");
        let now = gradient_types::now();
        let ids: Vec<DispatchedJobId> = (0..3).map(|_| DispatchedJobId::now_v7()).collect();
        let [removed, lost, failed] = ids[..] else {
            unreachable!()
        };
        let mut seed = shape().evaluation(evaluation);
        for (id, outcome) in [
            (removed, DispatchedJobOutcome::Abandoned),
            (lost, DispatchedJobOutcome::Abandoned),
            (failed, DispatchedJobOutcome::Failed),
        ] {
            let job_id = key.clone();
            seed = seed
                .eval_assignment()
                .assignment_option(move |a| {
                    a.id = id;
                    a.job_id = Some(job_id);
                })
                .closed(outcome, now);
        }
        let db = seed.into_database().await;
        let conn = db.connection();
        for (row, reason) in [
            (removed, ConnectionCloseReason::ProxyRemovedWorker),
            (lost, ConnectionCloseReason::Disconnected),
            (failed, ConnectionCloseReason::ProxyRemovedWorker),
        ] {
            let sent = connection(&conn, "w1", Some(now), None).await;
            db.execute(&format!(
                "UPDATE worker_connection SET reason = {} WHERE id = '{}'",
                i16::from(reason),
                sent.into_inner()
            ))
            .await;
            stamp(&db, row, sent).await;
        }

        let counts = eval_attempts(&conn, &key).await;

        db.finish().await;
        assert_eq!(
            counts.expect("the count runs"),
            EvaluationAttemptCounts {
                all: 2,
                without_lost_workers: 1,
            }
        );
    }

    #[tokio::test]
    async fn only_sbom_jobs_closed_after_a_disconnect_or_a_move_count_as_lost_workers() {
        let key = format!("{SBOM_OUTPUTS_KEY_PREFIX}count");
        let closed_at = gradient_types::now();
        let earlier = Some(closed_at - chrono::Duration::seconds(1));
        let later = Some(closed_at + chrono::Duration::seconds(1));
        let abandoned = DispatchedJobOutcome::Abandoned;
        let rows = [
            (
                abandoned,
                earlier,
                Some(ConnectionCloseReason::Disconnected),
            ),
            (abandoned, earlier, Some(ConnectionCloseReason::Moved)),
            (abandoned, earlier, Some(ConnectionCloseReason::ServerEnded)),
            (
                abandoned,
                earlier,
                Some(ConnectionCloseReason::ProxyRemovedWorker),
            ),
            (abandoned, later, Some(ConnectionCloseReason::Disconnected)),
            (abandoned, None, None),
            (
                DispatchedJobOutcome::Failed,
                earlier,
                Some(ConnectionCloseReason::Disconnected),
            ),
        ]
        .map(|row| (DispatchedJobId::now_v7(), row));
        let mut seed = shape();
        for (id, (outcome, ..)) in rows {
            let job_id = key.clone();
            seed = seed
                .evaluation(EvaluationId::now_v7())
                .eval_assignment()
                .assignment_option(move |a| {
                    a.id = id;
                    a.job_id = Some(job_id);
                })
                .closed(outcome, closed_at);
        }
        let db = seed.into_database().await;
        let conn = db.connection();
        for (id, (_, disconnected_at, reason)) in rows {
            let sent = connection(&conn, &id.to_string(), disconnected_at, None).await;
            if let Some(reason) = reason {
                db.execute(&format!(
                    "UPDATE worker_connection SET reason = {} WHERE id = '{}'",
                    i16::from(reason),
                    sent.into_inner()
                ))
                .await;
            }
            stamp(&db, id, sent).await;
        }

        let counts = count_sbom_job_worker_assignments(&conn, &key).await;

        db.finish().await;
        assert_eq!(
            counts.expect("the count runs"),
            JobEndCounts {
                ended_by_worker: 1,
                lost_workers: 2,
            }
        );
    }
}
