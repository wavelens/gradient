/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::evaluation_status::update_evaluation_status;
use crate::DbContext;
use crate::evaluations::EvaluationItemFailureAndAbortFlags;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_types::*;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect,
};
use tracing::info;

/// The counters are only answering "not yet".
/// A naming and a transition in flight together can miss each other.
/// The exact reads are confirming zero instead.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn check_evaluation_done(
    ctx: &DbContext,
    evaluation_id: EvaluationId,
) -> Result<(), DbErr> {
    if ctx.memory.held_evaluations.is_held_in_memory(evaluation_id) {
        return Ok(());
    }

    let db = &ctx.worker_db;
    let Some(counters) = crate::evaluations::counters::eval_counters(db, evaluation_id).await?
    else {
        return Ok(());
    };
    if counters.active > 0 {
        return Ok(());
    }

    if crate::graph::reachability::eval_blocked(db, evaluation_id).await? {
        crate::evaluations::counters::recount_evaluations(db, &[evaluation_id]).await?;
        return Ok(());
    }

    let Some(eval) = EEvaluation::find_by_id(evaluation_id).one(db).await? else {
        return Ok(());
    };

    if !in_build_phase(&eval) {
        return Ok(());
    }

    if eval.kind == EvaluationKind::Sbom
        && crate::evaluations::sbom::sbom_evaluation_has_missing_hashes(db, evaluation_id).await?
    {
        return Ok(());
    }

    if crate::exec_jobs::has_open_exec_jobs(db, evaluation_id).await?
        || crate::exec_jobs::continuations::has_open(db, evaluation_id).await?
    {
        return Ok(());
    }

    let shared_builds =
        crate::graph::reachability::read_shared_build_failure_and_abort_flags(db, evaluation_id)
            .await?;
    let exec_jobs = if shared_builds.failed {
        EvaluationItemFailureAndAbortFlags::default()
    } else {
        crate::exec_jobs::read_exec_jobs_failure_and_abort_flags(db, evaluation_id).await?
    };

    if crate::evaluation_hold_queries::other_instance_holds_evaluation(
        db,
        evaluation_id,
        ctx.server_instance_id,
    )
    .await?
    {
        return Ok(());
    }

    let eval_errors = count_evaluation_errors(&ctx.worker_db, evaluation_id).await?;
    let target = if shared_builds.failed || exec_jobs.failed || eval_errors > 0 {
        EvaluationStatus::Failed
    } else if shared_builds.aborted || exec_jobs.aborted {
        EvaluationStatus::Aborted
    } else {
        EvaluationStatus::Completed
    };
    info!(
        %evaluation_id,
        ?target,
        ?shared_builds,
        ?exec_jobs,
        eval_errors,
        "evaluation finished"
    );

    update_evaluation_status(ctx, eval, target).await?;
    Ok(())
}

pub async fn settle_without_builds(ctx: &DbContext, eval: MEvaluation) -> Result<(), DbErr> {
    let target = if count_evaluation_errors(&ctx.worker_db, eval.id).await? == 0 {
        EvaluationStatus::Completed
    } else {
        EvaluationStatus::Failed
    };

    update_evaluation_status(ctx, eval, target).await?;
    Ok(())
}

pub async fn count_evaluation_errors<C: ConnectionTrait>(
    db: &C,
    evaluation_id: EvaluationId,
) -> Result<u64, DbErr> {
    EEvaluationMessage::find()
        .filter(CEvaluationMessage::Evaluation.eq(evaluation_id))
        .filter(
            CEvaluationMessage::Level.eq(gradient_entity::evaluation_message::MessageLevel::Error),
        )
        .count(db)
        .await
}

fn in_build_phase(eval: &MEvaluation) -> bool {
    match eval.status {
        EvaluationStatus::Building => true,
        EvaluationStatus::Waiting => matches!(
            eval.waiting_reason
                .as_ref()
                .and_then(WaitingReason::from_json),
            Some(
                WaitingReason::Workers { .. }
                    | WaitingReason::GraphStuck { .. }
                    | WaitingReason::UpstreamCaches { .. }
            )
        ),
        _ => false,
    }
}

pub async fn finalize_evals_for_derivations(
    ctx: &DbContext,
    derivations: &[DerivationId],
) -> Result<(), DbErr> {
    let evaluations =
        crate::graph::reachability::evals_referencing_derivations(&ctx.worker_db, derivations)
            .await?;
    for evaluation_id in unfinished_evaluations(&ctx.worker_db, &evaluations).await? {
        check_evaluation_done(ctx, evaluation_id).await?;
    }

    Ok(())
}

pub(super) async fn unfinished_evaluations<C: ConnectionTrait>(
    db: &C,
    evaluations: &[EvaluationId],
) -> Result<Vec<EvaluationId>, DbErr> {
    crate::fetch_in_chunks(evaluations, |chunk| async move {
        EEvaluation::find()
            .select_only()
            .column(CEvaluation::Id)
            .filter(CEvaluation::Id.is_in(chunk))
            .filter(
                CEvaluation::Status.is_in([EvaluationStatus::Building, EvaluationStatus::Waiting]),
            )
            .order_by_asc(CEvaluation::Id)
            .into_tuple()
            .all(db)
            .await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::{mock_db, statements};
    use sea_orm::{MockExecResult, Value};
    use std::collections::BTreeMap;

    fn counters(active: i64, failed: i64) -> Vec<BTreeMap<String, Value>> {
        vec![BTreeMap::from([
            ("named".to_owned(), Value::BigInt(Some(2))),
            ("active".to_owned(), Value::BigInt(Some(active))),
            ("failed".to_owned(), Value::BigInt(Some(failed))),
            ("queued".to_owned(), Value::BigInt(Some(0))),
            ("building".to_owned(), Value::BigInt(Some(0))),
        ])]
    }

    fn flag(column: &str, value: bool) -> Vec<BTreeMap<String, Value>> {
        vec![BTreeMap::from([(
            column.to_owned(),
            Value::Bool(Some(value)),
        )])]
    }

    fn mock_database_row_with_failed_and_aborted_bools(
        failed: bool,
        aborted: bool,
    ) -> Vec<BTreeMap<String, Value>> {
        vec![BTreeMap::from([
            ("failed".to_owned(), Value::Bool(Some(failed))),
            ("aborted".to_owned(), Value::Bool(Some(aborted))),
        ])]
    }

    async fn settled_status(
        shared_builds: Vec<BTreeMap<String, Value>>,
        exec_jobs: Vec<BTreeMap<String, Value>>,
    ) -> String {
        let eval = building();
        let db = mock_db()
            .append_query_results([counters(0, 0)])
            .append_query_results([flag("blocked", false)])
            .append_query_results([vec![eval.clone()]])
            .append_query_results([flag("open", false)])
            .append_query_results([flag("open", false)])
            .append_query_results([shared_builds])
            .append_query_results([exec_jobs])
            .append_query_results([Vec::<MEvaluationMessage>::new()])
            .append_query_results([Vec::<MEvaluationMessage>::new()])
            .append_exec_results(vec![exec(1); 3])
            .append_query_results([vec![eval.clone()]])
            .append_query_results([crate::test_ctx::inserted_phase_event()])
            .into_connection();

        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        check_evaluation_done(&ctx, eval.id).await.unwrap();
        crate::test_ctx::settle(ctx).await;

        let log = pool.into_transaction_log();
        let settled = log
            .iter()
            .flat_map(|t| t.statements())
            .find(|s| s.sql.starts_with(r#"UPDATE "evaluation""#))
            .expect("the evaluation settles");
        format!("{:?}", settled.values)
    }

    fn status_value(status: EvaluationStatus) -> String {
        format!("{:?}", Value::Int(Some(status as i32)))
    }

    #[tokio::test]
    async fn only_building_and_waiting_evaluations_are_unfinished() {
        let ids: [EvaluationId; 4] = std::array::from_fn(|_| EvaluationId::now_v7());
        let db = [
            (ids[0], EvaluationStatus::Building),
            (ids[1], EvaluationStatus::Completed),
            (ids[2], EvaluationStatus::Waiting),
            (ids[3], EvaluationStatus::EvaluatingFlake),
        ]
        .into_iter()
        .fold(
            gradient_fixtures::shape::shape(),
            |shape, (evaluation, status)| shape.evaluation(evaluation).evaluation_status(status),
        )
        .into_database()
        .await;

        let mut unfinished = unfinished_evaluations(&db.connection(), &ids)
            .await
            .expect("the query runs");
        unfinished.sort_unstable();

        db.finish().await;
        let mut expected = [ids[0], ids[2]];
        expected.sort_unstable();
        assert_eq!(unfinished, expected);
    }

    #[tokio::test]
    async fn an_aborted_exec_job_aborts_the_evaluation() {
        let values = settled_status(
            mock_database_row_with_failed_and_aborted_bools(false, false),
            mock_database_row_with_failed_and_aborted_bools(false, true),
        )
        .await;
        assert!(
            values.contains(&status_value(EvaluationStatus::Aborted)),
            "{values}"
        );
    }

    #[tokio::test]
    async fn an_aborted_shared_build_aborts_the_evaluation() {
        let values = settled_status(
            mock_database_row_with_failed_and_aborted_bools(false, true),
            mock_database_row_with_failed_and_aborted_bools(false, false),
        )
        .await;
        assert!(
            values.contains(&status_value(EvaluationStatus::Aborted)),
            "{values}"
        );
    }

    #[tokio::test]
    async fn a_failed_exec_job_outranks_an_aborted_one() {
        let values = settled_status(
            mock_database_row_with_failed_and_aborted_bools(false, false),
            mock_database_row_with_failed_and_aborted_bools(true, true),
        )
        .await;
        assert!(
            values.contains(&status_value(EvaluationStatus::Failed)),
            "{values}"
        );
    }

    fn exec(n: u64) -> MockExecResult {
        MockExecResult {
            last_insert_id: 0,
            rows_affected: n,
        }
    }

    fn building() -> MEvaluation {
        MEvaluation {
            id: EvaluationId::now_v7(),
            status: EvaluationStatus::Building,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn an_evaluation_nothing_blocks_settles() {
        let eval = building();
        let db = mock_db()
            .append_query_results([counters(0, 0)])
            .append_query_results([flag("blocked", false)])
            .append_query_results([vec![eval.clone()]])
            .append_query_results([flag("open", false)])
            .append_query_results([flag("open", false)])
            .append_query_results([mock_database_row_with_failed_and_aborted_bools(
                false, false,
            )])
            .append_query_results([mock_database_row_with_failed_and_aborted_bools(
                false, false,
            )])
            .append_query_results([Vec::<MEvaluationMessage>::new()])
            .append_query_results([Vec::<MEvaluationMessage>::new()])
            .append_exec_results(vec![
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                };
                3
            ])
            .append_query_results([vec![eval.clone()]])
            .append_query_results([crate::test_ctx::inserted_phase_event()])
            .into_connection();

        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        check_evaluation_done(&ctx, eval.id).await.unwrap();
        // The settle is still spawning work holding a context clone.
        // A plain drop would leave the pool handle shared and the log unreadable.
        crate::test_ctx::settle(ctx).await;

        let log = statements(pool.into_transaction_log());
        assert!(
            log.iter().any(|s| s.contains(r#"UPDATE \"evaluation\""#)),
            "the evaluation settles once nothing blocks it: {log:?}"
        );
    }

    #[tokio::test]
    async fn an_open_exec_job_keeps_the_evaluation_building() {
        let eval = building();
        let db = mock_db()
            .append_query_results([counters(0, 0)])
            .append_query_results([flag("blocked", false)])
            .append_query_results([vec![eval.clone()]])
            .append_query_results([flag("open", true)])
            .into_connection();

        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        check_evaluation_done(&ctx, eval.id).await.unwrap();
        drop(ctx);

        let log = statements(pool.into_transaction_log());
        assert!(
            !log.iter().any(|s| s.contains(r#"UPDATE \"evaluation\""#)),
            "an open exec job keeps the evaluation open: {log:?}"
        );
    }

    #[tokio::test]
    async fn an_open_continuation_keeps_the_evaluation_building() {
        let eval = building();
        let db = mock_db()
            .append_query_results([counters(0, 0)])
            .append_query_results([flag("blocked", false)])
            .append_query_results([vec![eval.clone()]])
            .append_query_results([flag("open", false)])
            .append_query_results([flag("open", true)])
            .into_connection();

        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        check_evaluation_done(&ctx, eval.id).await.unwrap();
        drop(ctx);

        let log = statements(pool.into_transaction_log());
        assert!(
            log.iter().any(|s| s.contains("FROM exec_job_continuation")),
            "the continuation is read: {log:?}"
        );
        assert!(
            !log.iter().any(|s| s.contains(r#"UPDATE \"evaluation\""#)),
            "a queued continuation keeps the evaluation open: {log:?}"
        );
    }

    #[tokio::test]
    async fn a_held_evaluation_stays_open() {
        let eval = building();
        let db = mock_db()
            .append_exec_results([exec(1), exec(1)])
            .into_connection();

        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        let hold = ctx.hold_evaluation(eval.id).await.unwrap();
        check_evaluation_done(&ctx, eval.id).await.unwrap();
        drop(hold);
        crate::test_ctx::settle(ctx).await;

        let log = statements(pool.into_transaction_log());
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(
            log[0].contains(r#"INSERT INTO \"evaluation_hold\""#),
            "{log:?}"
        );
        assert!(
            log[1].contains(r#"DELETE FROM \"evaluation_hold\""#),
            "{log:?}"
        );
    }

    #[tokio::test]
    async fn a_blocked_evaluation_costs_one_read() {
        let eval = building();
        let db = mock_db()
            .append_query_results([counters(1, 0)])
            .into_connection();

        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        check_evaluation_done(&ctx, eval.id).await.unwrap();
        drop(ctx);

        let log = statements(pool.into_transaction_log());
        assert_eq!(log.len(), 1, "one counters read and nothing else: {log:?}");
        assert!(log[0].contains("evaluation_shared_build_delta"), "{log:?}");
    }

    #[tokio::test]
    async fn a_failed_shared_build_fails_the_evaluation() {
        let eval = building();
        let db = mock_db()
            .append_query_results([counters(0, 0)])
            .append_query_results([flag("blocked", false)])
            .append_query_results([vec![eval.clone()]])
            .append_query_results([flag("open", false)])
            .append_query_results([flag("open", false)])
            .append_query_results([mock_database_row_with_failed_and_aborted_bools(true, false)])
            .append_query_results([Vec::<MEvaluationMessage>::new()])
            .append_query_results([Vec::<MEvaluationMessage>::new()])
            .append_exec_results(vec![
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                };
                3
            ])
            .append_query_results([vec![eval.clone()]])
            .append_query_results([crate::test_ctx::inserted_phase_event()])
            .into_connection();

        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        check_evaluation_done(&ctx, eval.id).await.unwrap();
        crate::test_ctx::settle(ctx).await;

        let failed = format!("{:?}", Value::Int(Some(EvaluationStatus::Failed as i32)));
        let log = pool.into_transaction_log();
        let settled = log
            .iter()
            .flat_map(|t| t.statements())
            .find(|s| s.sql.starts_with(r#"UPDATE "evaluation""#))
            .expect("the evaluation settles");
        assert!(
            format!("{:?}", settled.values).contains(&failed),
            "{settled:?}"
        );
    }

    #[tokio::test]
    async fn counters_the_exact_read_contradicts_are_recounted() {
        let eval = building();
        let db = mock_db()
            .append_query_results([counters(0, 0)])
            .append_query_results([flag("blocked", true)])
            .append_exec_results([exec(1)])
            .append_query_results([flag("drifted", true)])
            .into_connection();

        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        check_evaluation_done(&ctx, eval.id).await.unwrap();
        drop(ctx);

        let log = statements(pool.into_transaction_log());
        assert!(
            log[2].contains("pg_advisory_xact_lock")
                && log[3].contains("DELETE FROM evaluation_shared_build_delta"),
            "{log:?}"
        );
        assert!(
            !log.iter().any(|s| s.contains(r#"UPDATE \"evaluation\""#)),
            "a contradicted zero never settles: {log:?}"
        );
    }

    #[tokio::test]
    async fn a_deleted_evaluation_is_nothing_to_settle() {
        let eval = building();
        let db = mock_db()
            .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
            .into_connection();

        let (ctx, _pool) = crate::test_ctx::ctx(db).await;
        check_evaluation_done(&ctx, eval.id).await.unwrap();
    }
}
