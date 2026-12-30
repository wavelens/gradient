/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::evaluation_message::EvaluationFailure;
use super::logging::{PhaseSubjectKind, insert_evaluation_message, record_phase_event};
use crate::DbContext;
use crate::deliveries::release_sbom::enqueue_finish_release_sbom;
use crate::product_releases::publish_release_state_changed;
use crate::sql::StatusWrite;
use chrono::NaiveDateTime;
use gradient_entity::evaluation::{AbortReason, EvaluationKind, EvaluationStatus};
use gradient_entity::transition::Transition;
use gradient_types::events::EventBus;
use gradient_types::events::evaluation::{Phase, Reported};
use gradient_types::*;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, FromQueryResult,
    QueryFilter, TransactionTrait, UpdateMany,
};
use tracing::{debug, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvaluationAborter {
    User(UserId),
    ApiKey(ApiId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvaluationAbortReasonWithUserIdAndReplacementId {
    pub reason: AbortReason,
    pub aborted_by: Option<EvaluationAborter>,
    pub superseded_by: Option<EvaluationId>,
}

impl EvaluationAbortReasonWithUserIdAndReplacementId {
    pub fn by_user(aborted_by: Option<EvaluationAborter>) -> Self {
        Self {
            reason: AbortReason::User,
            aborted_by,
            superseded_by: None,
        }
    }

    pub fn superseded(superseded_by: Option<EvaluationId>) -> Self {
        Self {
            reason: AbortReason::Superseded,
            aborted_by: None,
            superseded_by,
        }
    }

    pub fn because(reason: AbortReason) -> Self {
        Self {
            reason,
            aborted_by: None,
            superseded_by: None,
        }
    }

    pub fn columns(self, update: UpdateMany<EEvaluation>) -> UpdateMany<EEvaluation> {
        let (user, api_key) = match self.aborted_by {
            Some(EvaluationAborter::User(user)) => (Some(user), None),
            Some(EvaluationAborter::ApiKey(key)) => (None, Some(key)),
            None => (None, None),
        };
        update
            .col_expr(CEvaluation::AbortReason, Expr::value(self.reason))
            .col_expr(CEvaluation::AbortedBy, Expr::value(user))
            .col_expr(CEvaluation::AbortedByApiKeyId, Expr::value(api_key))
            .col_expr(CEvaluation::SupersededBy, Expr::value(self.superseded_by))
            .col_expr(CEvaluation::AbortPending, Expr::value(true))
    }
}

pub async fn stamp_superseded_by_on_aborted_evaluations<C: ConnectionTrait>(
    db: &C,
    aborted: &[EvaluationId],
    newer: EvaluationId,
) -> Result<(), DbErr> {
    if aborted.is_empty() {
        return Ok(());
    }

    EEvaluation::update_many()
        .col_expr(CEvaluation::SupersededBy, Expr::value(newer))
        .filter(CEvaluation::Id.is_in(aborted.iter().copied()))
        .filter(CEvaluation::Status.eq(EvaluationStatus::Aborted))
        .filter(CEvaluation::AbortReason.eq(AbortReason::Superseded))
        .filter(CEvaluation::SupersededBy.is_null())
        .exec(db)
        .await?;
    Ok(())
}

fn running_evaluations_with_job_may_finish_sql() -> String {
    use gradient_entity::dispatched_job::DispatchedJobOutcome;

    use crate::scheduling::assignment_record::{
        newest_dispatch_outcome_sql, open_dispatch_live_worker_predicate,
    };

    let evaluation_id = r#""evaluation"."id""#;
    format!(
        "SELECT evaluation.*, ({open} OR (evaluation.status NOT IN ({not_started}) \
         AND {completed})) AS eval_job_can_finish FROM evaluation \
         WHERE evaluation.status IN ({running}) \
           AND NOT (evaluation.kind = {sbom} AND evaluation.status = {building}) \
         ORDER BY evaluation.id",
        sbom = i32::from(EvaluationKind::Sbom),
        building = crate::sql::status::eval(EvaluationStatus::Building),
        open = open_dispatch_live_worker_predicate(evaluation_id),
        completed = newest_dispatch_outcome_sql(evaluation_id, DispatchedJobOutcome::Completed),
        not_started =
            crate::sql::status::eval_in(&[EvaluationStatus::Queued, EvaluationStatus::Waiting]),
        running = crate::sql::status::eval_in(&[
            EvaluationStatus::Queued,
            EvaluationStatus::Fetching,
            EvaluationStatus::EvaluatingFlake,
            EvaluationStatus::EvaluatingDerivation,
            EvaluationStatus::Building,
            EvaluationStatus::Waiting,
        ]),
    )
}

crate::sql_fn! {
    RUNNING_EVALUATIONS_WITH_JOB_MAY_FINISH = running_evaluations_with_job_may_finish_sql,
        params = [],
        tier = Sweep;
}

pub async fn load_running_evaluations_with_job_can_finish<C: ConnectionTrait>(
    db: &C,
) -> Result<Vec<(MEvaluation, bool)>, DbErr> {
    db.query_all_raw(RUNNING_EVALUATIONS_WITH_JOB_MAY_FINISH.stmt())
        .await?
        .iter()
        .map(|row| {
            Ok((
                MEvaluation::from_query_result(row, "")?,
                row.try_get("", "eval_job_can_finish")?,
            ))
        })
        .collect()
}

pub async fn update_evaluation_status(
    ctx: &DbContext,
    evaluation: MEvaluation,
    status: EvaluationStatus,
) -> Result<MEvaluation, DbErr> {
    update_status_with(ctx, evaluation, status, |update| update).await
}

pub async fn set_evaluation_waiting_without_open_dispatch(
    ctx: &DbContext,
    evaluation: MEvaluation,
    waiting_reason: serde_json::Value,
) -> Result<MEvaluation, DbErr> {
    let no_open_dispatch = crate::scheduling::assignment_record::no_open_assignment_predicate(
        &crate::scheduling::assignment_record::eval_job_key_sql(r#""evaluation"."id""#),
    );
    update_status_with(ctx, evaluation, EvaluationStatus::Waiting, |update| {
        update
            .col_expr(CEvaluation::WaitingReason, Expr::value(waiting_reason))
            .filter(Expr::cust(no_open_dispatch))
    })
    .await
}

pub async fn mark_evaluation_aborted(
    ctx: &DbContext,
    evaluation: MEvaluation,
    abort: EvaluationAbortReasonWithUserIdAndReplacementId,
) -> Result<MEvaluation, DbErr> {
    update_status_with(ctx, evaluation, EvaluationStatus::Aborted, |update| {
        abort.columns(update)
    })
    .await
}

pub async fn abort_waiting_evaluation_if_unchanged(
    ctx: &DbContext,
    evaluation: MEvaluation,
    abort: EvaluationAbortReasonWithUserIdAndReplacementId,
) -> Result<Option<MEvaluation>, DbErr> {
    let waiting_reason = evaluation.waiting_reason.clone();
    Box::pin(update_evaluation_status_only_if_changed(
        ctx,
        &evaluation,
        EvaluationStatus::Aborted,
        None,
        |update| {
            abort
                .columns(update)
                .filter(CEvaluation::Status.eq(EvaluationStatus::Waiting))
                .filter(CEvaluation::WaitingReason.eq(waiting_reason))
        },
    ))
    .await
}

async fn update_status_with(
    ctx: &DbContext,
    evaluation: MEvaluation,
    status: EvaluationStatus,
    extra_columns: impl FnOnce(UpdateMany<EEvaluation>) -> UpdateMany<EEvaluation>,
) -> Result<MEvaluation, DbErr> {
    // All build transitions embed this future, so we box the future. The size of the unboxed future can overflow the stack in debug builds.
    match Box::pin(update_evaluation_status_only_if_changed(
        ctx,
        &evaluation,
        status,
        None,
        extra_columns,
    ))
    .await?
    {
        Some(updated) => Ok(updated),
        None => read_evaluation_row_or_return_given_evaluation(ctx, evaluation).await,
    }
}

async fn read_evaluation_row_or_return_given_evaluation(
    ctx: &DbContext,
    evaluation: MEvaluation,
) -> Result<MEvaluation, DbErr> {
    Ok(EEvaluation::find_by_id(evaluation.id)
        .one(&ctx.worker_db)
        .await?
        .unwrap_or(evaluation))
}

async fn update_evaluation_status_only_if_changed(
    ctx: &DbContext,
    evaluation: &MEvaluation,
    status: EvaluationStatus,
    failure: Option<&EvaluationFailure<'_>>,
    extra_columns: impl FnOnce(UpdateMany<EEvaluation>) -> UpdateMany<EEvaluation>,
) -> Result<Option<MEvaluation>, DbErr> {
    if evaluation.status != status && !status.sources().contains(&evaluation.status) {
        warn!(evaluation_id = %evaluation.id, from = ?evaluation.status, to = ?status, "Skipping invalid evaluation status transition");
        return Ok(None);
    }

    debug!(evaluation_id = %evaluation.id, status = ?status, "Updating evaluation status");

    let now = gradient_types::now();

    let mut update = EEvaluation::update_many()
        .col_expr(CEvaluation::Status, sea_orm::sea_query::Expr::value(status))
        .col_expr(CEvaluation::UpdatedAt, sea_orm::sea_query::Expr::value(now));

    if !matches!(status, EvaluationStatus::Waiting) {
        update = update.col_expr(
            CEvaluation::WaitingReason,
            sea_orm::sea_query::Expr::value(Option::<serde_json::Value>::None),
        );
    }

    let phase_col = match status {
        EvaluationStatus::Fetching => Some(CEvaluation::FetchStartedAt),
        EvaluationStatus::EvaluatingFlake => Some(CEvaluation::EvalFlakeStartedAt),
        EvaluationStatus::EvaluatingDerivation => Some(CEvaluation::EvalDrvStartedAt),
        EvaluationStatus::Building => Some(CEvaluation::BuildingStartedAt),
        EvaluationStatus::Completed | EvaluationStatus::Failed | EvaluationStatus::Aborted => {
            Some(CEvaluation::FinishedAt)
        }
        _ => None,
    };
    if let Some(col) = phase_col {
        update = update.col_expr(
            col,
            sea_orm::sea_query::Expr::case(
                CEvaluation::Status.eq(status),
                sea_orm::sea_query::Expr::col(col),
            )
            .finally(now)
            .into(),
        );
    }

    let update = extra_columns(update)
        .filter(CEvaluation::Id.eq(evaluation.id))
        .filter(CEvaluation::Status.is_in(sources_in_the_row(status)));
    let updated = if let Some(txn) = ctx.worker_db.as_transaction() {
        update_status_and_report_in_transaction(txn, update, evaluation, status, failure, now)
            .await?
    } else {
        let txn = ctx.worker_db.begin().await?;
        let updated =
            update_status_and_report_in_transaction(&txn, update, evaluation, status, failure, now)
                .await?;
        txn.commit().await?;
        updated
    };

    if let Some(updated) = &updated {
        if matches!(
            status,
            EvaluationStatus::Completed | EvaluationStatus::Failed
        ) {
            ctx.queue_request_signature_sweep_to_check_all_parent_builds();
        }
        publish_evaluation_status(&ctx.worker_db, &ctx.events, updated, status).await;
    }
    Ok(updated)
}

async fn update_status_and_report_in_transaction(
    txn: &DatabaseTransaction,
    update: UpdateMany<EEvaluation>,
    evaluation: &MEvaluation,
    status: EvaluationStatus,
    failure: Option<&EvaluationFailure<'_>>,
    now: NaiveDateTime,
) -> Result<Option<MEvaluation>, DbErr> {
    if update.exec(txn).await?.rows_affected == 0 {
        return Ok(None);
    }

    let updated = EEvaluation::find_by_id(evaluation.id)
        .one(txn)
        .await?
        .unwrap_or_else(|| MEvaluation {
            status,
            updated_at: now,
            ..evaluation.clone()
        });
    store_status_event(txn, &updated, status, now).await?;
    if let Some(failure) = failure {
        insert_evaluation_message(
            txn,
            evaluation.id,
            MessageLevel::Error,
            failure.to_string(),
            Some(failure.source().to_owned()),
        )
        .await?;
    }

    Ok(Some(updated))
}

pub fn evaluation_change(transition: Transition<EvaluationStatus>) -> UpdateMany<EEvaluation> {
    EEvaluation::update_many()
        .col_expr(
            CEvaluation::Status,
            sea_orm::sea_query::Expr::value(transition.to),
        )
        .filter(CEvaluation::Status.is_in(transition.from.iter().copied()))
}

pub async fn change_evaluation_status<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    transition: Transition<EvaluationStatus>,
    columns: impl FnOnce(UpdateMany<EEvaluation>) -> UpdateMany<EEvaluation>,
) -> Result<Option<MEvaluation>, DbErr> {
    let change = evaluation_change(transition).col_expr(
        CEvaluation::UpdatedAt,
        sea_orm::sea_query::Expr::value(gradient_types::now()),
    );
    let changed = columns(change)
        .filter(CEvaluation::Id.eq(evaluation))
        .exec_with_returning(db)
        .await?;
    Ok(changed.into_iter().next())
}

fn sources_in_the_row(status: EvaluationStatus) -> Vec<EvaluationStatus> {
    let refresh = (!status.is_terminal()).then_some(status);
    status.sources().iter().copied().chain(refresh).collect()
}

fn reopen_evaluation_for_exec_job_sql() -> String {
    let reopen = EvaluationStatus::REOPEN_FOR_EXEC_JOB;
    format!(
        "UPDATE evaluation e \
         SET status = {building}, finished_at = NULL, waiting_reason = NULL, \
             updated_at = (now() AT TIME ZONE 'UTC') \
         WHERE e.id = $1 AND e.status IN ({reopenable}) \
           AND NOT EXISTS (\
             SELECT 1 FROM evaluation o \
             WHERE o.task = e.task AND o.id <> e.id AND {not_sbom} \
               AND (o.created_at > e.created_at OR o.status NOT IN ({terminal})))",
        building = crate::sql::status::to(reopen),
        reopenable = crate::sql::status::from(reopen),
        not_sbom = crate::exclude_sbom_evaluations!("o"),
        terminal = crate::sql::status::eval_in(&EvaluationStatus::TERMINAL),
    )
}

crate::sql_fn! {
    REOPEN_EVALUATION_FOR_EXEC_JOB = reopen_evaluation_for_exec_job_sql,
        params = [EvaluationId],
        status_write = StatusWrite::evaluation(EvaluationStatus::REOPEN_FOR_EXEC_JOB);
}

pub async fn reopen_evaluation_for_exec_job(
    ctx: &DbContext,
    evaluation: &MEvaluation,
) -> Result<bool, DbErr> {
    let reopened = ctx
        .worker_db
        .execute_raw(REOPEN_EVALUATION_FOR_EXEC_JOB.bind([evaluation.id.into_inner().into()]))
        .await?;
    if reopened.rows_affected() == 0 {
        return Ok(false);
    }

    crate::evaluations::counters::recount_evaluations(&ctx.worker_db, &[evaluation.id]).await?;
    report_evaluation_status(
        &ctx.worker_db,
        &ctx.events,
        evaluation,
        EvaluationStatus::Building,
        gradient_types::now(),
    )
    .await?;
    Ok(true)
}

pub async fn report_evaluation_status<C: ConnectionTrait>(
    db: &C,
    bus: &EventBus,
    evaluation: &MEvaluation,
    status: EvaluationStatus,
    now: NaiveDateTime,
) -> Result<(), DbErr> {
    store_status_event(db, evaluation, status, now).await?;
    publish_evaluation_status(db, bus, evaluation, status).await;
    Ok(())
}

pub async fn publish_evaluation_status<C: ConnectionTrait>(
    db: &C,
    bus: &EventBus,
    evaluation: &MEvaluation,
    status: EvaluationStatus,
) {
    if let Some(event) = new_status_event(evaluation, status) {
        bus.publish(event);
        return;
    }
    if let Err(error) = publish_release_state_changed(db, bus, evaluation).await {
        warn!(%error, evaluation_id = %evaluation.id, "Failed to read the release of the SBOM evaluation. Open pages won't show the new status until a reload.");
    }
}

fn new_status_event(evaluation: &MEvaluation, status: EvaluationStatus) -> Option<Reported> {
    (evaluation.kind != EvaluationKind::Sbom).then(|| Reported {
        evaluation_id: evaluation.id,
        phase: Phase::from(status),
        status: i16::from(status),
        task: evaluation.task,
        ..Default::default()
    })
}

pub async fn store_status_event<C: ConnectionTrait>(
    db: &C,
    evaluation: &MEvaluation,
    status: EvaluationStatus,
    now: NaiveDateTime,
) -> Result<(), DbErr> {
    match new_status_event(evaluation, status) {
        Some(event) => crate::deliveries::events::record_pending(db, &[event.into()]).await?,
        None if status.is_terminal() => enqueue_finish_release_sbom(db, evaluation.id).await?,
        None => {}
    }
    record_phase_event(
        db,
        PhaseSubjectKind::Evaluation,
        evaluation.id.into_inner(),
        i16::from(status),
        None,
        now,
    )
    .await
}

pub async fn update_evaluation_status_with_error(
    ctx: &DbContext,
    evaluation: MEvaluation,
    status: EvaluationStatus,
    failure: &EvaluationFailure<'_>,
) -> Result<MEvaluation, DbErr> {
    if evaluation.status.is_terminal() {
        return Ok(evaluation);
    }

    let source = failure.source();
    debug!(evaluation_id = %evaluation.id, status = ?status, error = %failure, source, "Updating evaluation status with error");

    let Some(updated) = Box::pin(update_evaluation_status_only_if_changed(
        ctx,
        &evaluation,
        status,
        Some(failure),
        |update| update,
    ))
    .await?
    else {
        return read_evaluation_row_or_return_given_evaluation(ctx, evaluation).await;
    };

    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::shape::shape;

    #[tokio::test]
    async fn outdated_error_report_after_completion_keeps_completed_status_without_error_message() {
        let evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Completed)
            .into_database()
            .await;
        let outdated = MEvaluation {
            status: EvaluationStatus::Building,
            ..db.find::<EEvaluation>(evaluation)
                .await
                .expect("the evaluation exists")
        };
        let (ctx, _pool) = crate::test_ctx::ctx(db.connection()).await;

        let returned = update_evaluation_status_with_error(
            &ctx,
            outdated,
            EvaluationStatus::Failed,
            &EvaluationFailure::ReportedByWorker("late"),
        )
        .await
        .expect("the update runs");

        assert_eq!(returned.status, EvaluationStatus::Completed);
        assert!(db.error_messages(evaluation).await.is_empty());
        drop(ctx);
        db.finish().await;
    }

    #[tokio::test]
    async fn a_failed_message_insert_leaves_the_status_and_reports_nothing() {
        let evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Building)
            .into_database()
            .await;
        db.execute(
            "ALTER TABLE evaluation_message ADD CONSTRAINT no_message CHECK (false) NOT VALID",
        )
        .await;
        let current = db
            .find::<EEvaluation>(evaluation)
            .await
            .expect("the evaluation exists");
        let (ctx, _pool) = crate::test_ctx::ctx(db.connection()).await;
        let mut published = ctx.events.subscribe();

        update_evaluation_status_with_error(
            &ctx,
            current,
            EvaluationStatus::Failed,
            &EvaluationFailure::ReportedByWorker("no space left"),
        )
        .await
        .expect_err("the message insert fails");

        let stored = db
            .find::<EEvaluation>(evaluation)
            .await
            .expect("the evaluation exists");
        assert_eq!(stored.status, EvaluationStatus::Building);
        assert!(
            db.rows::<gradient_entity::pending_delivery::Entity>()
                .await
                .is_empty()
        );
        assert!(published.try_recv().is_err());
        drop(ctx);
        db.finish().await;
    }

    #[tokio::test]
    async fn waiting_is_set_only_without_an_open_eval_dispatch() {
        let (redispatched, orphaned) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let db = shape()
            .evaluation(redispatched)
            .evaluation_status(EvaluationStatus::Fetching)
            .eval_assignment()
            .evaluation(orphaned)
            .evaluation_status(EvaluationStatus::Fetching)
            .eval_assignment()
            .assignment_option(|a| {
                a.finished_at = Some(gradient_types::now());
                a.outcome = Some(gradient_entity::dispatched_job::DispatchedJobOutcome::Abandoned);
            })
            .into_database()
            .await;
        let (ctx, _pool) = crate::test_ctx::ctx(db.connection()).await;
        let reason = serde_json::json!({"kind": "eval_workers"});

        let mut statuses = Vec::new();
        for evaluation in [redispatched, orphaned] {
            let row = db
                .find::<EEvaluation>(evaluation)
                .await
                .expect("the evaluation exists");
            let returned = set_evaluation_waiting_without_open_dispatch(&ctx, row, reason.clone())
                .await
                .expect("the update runs");
            statuses.push((returned.status, returned.waiting_reason));
        }

        assert_eq!(
            statuses,
            vec![
                (EvaluationStatus::Fetching, None),
                (EvaluationStatus::Waiting, Some(reason)),
            ]
        );
        drop(ctx);
        db.finish().await;
    }

    #[tokio::test]
    async fn reporting_same_evaluation_status_keeps_building_started_at() {
        let evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Building)
            .into_database()
            .await;
        let started = chrono::DateTime::UNIX_EPOCH.naive_utc();
        db.execute(&format!(
            "UPDATE evaluation SET building_started_at = '{started}' WHERE id = '{evaluation}'"
        ))
        .await;
        let current = db
            .find::<EEvaluation>(evaluation)
            .await
            .expect("the evaluation exists");
        let (ctx, _pool) = crate::test_ctx::ctx(db.connection()).await;

        update_evaluation_status(&ctx, current, EvaluationStatus::Building)
            .await
            .expect("the update runs");

        let row = db
            .find::<EEvaluation>(evaluation)
            .await
            .expect("the evaluation exists");
        assert_eq!(row.building_started_at, Some(started));
        drop(ctx);
        db.finish().await;
    }
}
