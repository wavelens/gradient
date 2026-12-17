/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::abort::{abort_shared_builds, wanted_by_other_evaluations, wanting_evaluations};
use super::emit_transition_effects;
use crate::DbContext;
use gradient_entity::build::BuildStatus;
use gradient_types::*;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, DbErr, EntityTrait, QueryFilter};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BuildRefusal {
    #[error("The evaluation of this build has already finished")]
    EvaluationFinished,
    #[error("The build is {0:?}")]
    WrongStatus(BuildStatus),
    #[error("Another evaluation still needs this build")]
    NeededByOtherEvaluation,
    #[error("The worker has not confirmed the abort yet, try again shortly")]
    WorkerStillStopping,
    #[error("No failed dependency of this build is retryable")]
    NoFailedDependency,
    #[error("A dependent build that is already running or finished still needs this build")]
    DependentCannotFail,
}

fn dependent_exists_sql() -> String {
    format!(
        "SELECT EXISTS (SELECT 1 FROM \
         (SELECT e.derivation, e.dependency, true AS build_edge FROM derivation_dependency e \
          WHERE e.dependency = $1 \
          UNION ALL SELECT rr.derivation, $1::uuid, false FROM ({referencing}) rr) k \
         JOIN derivation_build pb ON pb.derivation = k.derivation \
         JOIN derivation pw ON pw.id = pb.derivation \
         WHERE pb.wanted AND {open} \
           AND ((k.build_edge AND ({builder}) AND {spreads}) \
                OR (NOT k.build_edge AND {spreads_via_reference} \
                    AND EXISTS (SELECT 1 FROM ({runtime_needed}) rt WHERE rt.dependency = k.dependency))) \
           AND NOT (pb.status IN ({cascade_target}) AND {not_in_flight})) AS found",
        open = crate::graph::predicates::open_predicate("pb"),
        builder = crate::graph::predicates::builds_once_wanted_predicate("pb", "pw"),
        spreads = crate::graph::predicates::failure_spreads_predicate("k"),
        spreads_via_reference =
            crate::graph::predicates::failure_spreads_via_reference_predicate("k"),
        referencing =
            crate::graph::store_path_references::select_referencing_derivations("$1::uuid"),
        runtime_needed =
            crate::graph::store_path_references::select_runtime_needed_derivations("k.derivation"),
        cascade_target = crate::sql::status::from(BuildStatus::CASCADE_DEPENDENCY_FAILED),
        not_in_flight = crate::scheduling::assignment_record::no_open_assignment_predicate(
            &crate::scheduling::assignment_record::build_job_key_sql("pb.id"),
        ),
    )
}

crate::sql_fn! {
    DEPENDENT_EXISTS = dependent_exists_sql,
        params = [DerivationId];
}

/// The need walk can leave an aborted build wanted along every edge where a failure spreads.
/// Only the dependency-failure cascade can end that want.
/// That cascade can't fail a dependent build that's already running or finished.
async fn has_surviving_dependent(
    ctx: &DbContext,
    shared_build: &MDerivationBuild,
) -> Result<bool, DbErr> {
    DEPENDENT_EXISTS
        .scalar(
            &ctx.worker_db,
            [shared_build.derivation.into_inner().into()],
            "found",
        )
        .await
}

pub async fn abort_evaluation_build(
    ctx: &DbContext,
    evaluation: &MEvaluation,
    shared_build: &MDerivationBuild,
) -> Result<Result<(), BuildRefusal>, DbErr> {
    let open = !evaluation.status.is_terminal();
    if let Err(refusal) = check(open, shared_build, &BuildStatus::ABORTABLE) {
        return Ok(Err(refusal));
    }

    if !wanted_by_other_evaluations(ctx, evaluation.id, &[shared_build.id])
        .await?
        .is_empty()
    {
        return Ok(Err(BuildRefusal::NeededByOtherEvaluation));
    }

    if has_surviving_dependent(ctx, shared_build).await? {
        return Ok(Err(BuildRefusal::DependentCannotFail));
    }

    abort_build_for(ctx, evaluation, &[evaluation.id], shared_build).await?;
    Ok(Ok(()))
}

/// Ends the want of every finished evaluation and neither the need recount nor the consistency
/// check thaws the build again.
pub async fn abort_build_for_all_evaluations(
    ctx: &DbContext,
    evaluation: &MEvaluation,
    shared_build: &MDerivationBuild,
) -> Result<Result<(), BuildRefusal>, DbErr> {
    if let Err(refusal) = check(true, shared_build, &BuildStatus::ABORTABLE) {
        return Ok(Err(refusal));
    }

    let wanting = wanting_evaluations(ctx, &[shared_build.id]).await?;
    if wanting.iter().any(|w| !w.status.is_terminal()) {
        return Ok(Err(BuildRefusal::NeededByOtherEvaluation));
    }

    if has_surviving_dependent(ctx, shared_build).await? {
        return Ok(Err(BuildRefusal::DependentCannotFail));
    }

    let evaluations: Vec<EvaluationId> = wanting
        .into_iter()
        .map(|w| EvaluationId::from(w.evaluation))
        .collect();
    abort_build_for(ctx, evaluation, &evaluations, shared_build).await?;
    Ok(Ok(()))
}

async fn abort_build_for(
    ctx: &DbContext,
    evaluation: &MEvaluation,
    evaluations: &[EvaluationId],
    shared_build: &MDerivationBuild,
) -> Result<(), DbErr> {
    for wanting in evaluations {
        mark_aborted(ctx, *wanting, &[shared_build.derivation], true).await?;
    }
    abort_shared_builds(ctx, evaluation, &[shared_build]).await?;
    for wanting in evaluations {
        let failed =
            crate::graph::promotion::repair_dependency_failed(&ctx.worker_db, *wanting).await?;
        emit_transition_effects(ctx, &failed).await?;
    }

    Ok(())
}

pub async fn retry_evaluation_build(
    ctx: &DbContext,
    evaluation: &MEvaluation,
    shared_build: &MDerivationBuild,
) -> Result<Result<(), BuildRefusal>, DbErr> {
    let open = !evaluation.status.is_terminal();
    if let Err(refusal) = check(open, shared_build, &BuildStatus::REQUEUEABLE) {
        return Ok(Err(refusal));
    }

    let db = &ctx.worker_db;
    let thawed =
        crate::graph::promotion::retry_build_closure(db, evaluation.id, shared_build.derivation)
            .await?;
    let retried: Vec<DerivationId> = thawed
        .iter()
        .filter(|change| BuildStatus::RETRYABLE.contains(&change.from))
        .map(|change| change.derivation)
        .collect();
    mark_aborted(ctx, evaluation.id, &retried, false).await?;
    emit_transition_effects(ctx, &thawed).await?;
    let need = crate::graph::can_start::update_and_settle_need(db, &retried).await?;
    emit_transition_effects(ctx, &need.changes).await?;

    let failed = crate::graph::promotion::repair_dependency_failed(db, evaluation.id).await?;
    emit_transition_effects(ctx, &failed).await?;

    let thawed: Vec<DerivationId> = thawed.iter().map(|change| change.derivation).collect();
    crate::build_jobs::clear_saved_build_statuses(db, evaluation.id, &thawed).await?;
    let settled = crate::graph::can_start::settle_created(db, &thawed).await?;
    emit_transition_effects(ctx, &settled).await?;

    if retried.is_empty() {
        return Ok(Err(BuildRefusal::NoFailedDependency));
    }

    Ok(Ok(()))
}

fn check(
    evaluation_open: bool,
    shared_build: &MDerivationBuild,
    allowed: &[BuildStatus],
) -> Result<(), BuildRefusal> {
    if !evaluation_open {
        return Err(BuildRefusal::EvaluationFinished);
    }

    if !allowed.contains(&shared_build.status) {
        return Err(BuildRefusal::WrongStatus(shared_build.status));
    }

    Ok(())
}

pub async fn wanted_again(
    ctx: &DbContext,
    evaluation: EvaluationId,
    derivations: &[DerivationId],
) -> Result<(), DbErr> {
    mark_aborted(ctx, evaluation, derivations, false).await
}

async fn mark_aborted(
    ctx: &DbContext,
    evaluation: EvaluationId,
    derivations: &[DerivationId],
    aborted: bool,
) -> Result<(), DbErr> {
    if derivations.is_empty() {
        return Ok(());
    }

    EBuildJob::update_many()
        .col_expr(CBuildJob::Aborted, Expr::value(aborted))
        .filter(CBuildJob::Evaluation.eq(evaluation))
        .filter(CBuildJob::Derivation.is_in(derivations.iter().copied()))
        .exec(&ctx.worker_db)
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_ctx::ctx;
    use gradient_entity::evaluation::EvaluationStatus;
    use gradient_fixtures::mock::{mock_db, statements};

    fn evaluation(status: EvaluationStatus) -> MEvaluation {
        MEvaluation {
            id: EvaluationId::now_v7(),
            status,
            ..Default::default()
        }
    }

    fn shared_build(status: BuildStatus) -> MDerivationBuild {
        MDerivationBuild {
            id: DerivationBuildId::now_v7(),
            derivation: DerivationId::now_v7(),
            status,
            ..Default::default()
        }
    }

    #[test]
    fn a_closed_evaluation_refuses_before_the_build_status_counts() {
        assert_eq!(
            check(
                false,
                &shared_build(BuildStatus::Completed),
                &BuildStatus::REQUEUEABLE
            ),
            Err(BuildRefusal::EvaluationFinished)
        );
        assert_eq!(
            check(
                true,
                &shared_build(BuildStatus::Completed),
                &BuildStatus::REQUEUEABLE
            ),
            Err(BuildRefusal::WrongStatus(BuildStatus::Completed))
        );
    }

    #[tokio::test]
    async fn a_build_retry_leaves_a_finished_evaluation_untouched() {
        for status in [EvaluationStatus::Failed, EvaluationStatus::Aborted] {
            let finished = MEvaluation {
                building_started_at: Some(gradient_types::now()),
                finished_at: Some(gradient_types::now()),
                ..evaluation(status)
            };
            let build = shared_build(BuildStatus::FailedPermanent);
            let (ctx, pool) = ctx(mock_db().into_connection()).await;

            let outcome = retry_evaluation_build(&ctx, &finished, &build)
                .await
                .expect("the check runs");
            drop(ctx);

            assert_eq!(outcome, Err(BuildRefusal::EvaluationFinished));
            let log = statements(pool.into_transaction_log());
            assert!(log.is_empty(), "nothing is written: {log:?}");
        }
    }

    #[tokio::test]
    async fn a_build_retried_in_a_reopened_evaluation_drops_its_saved_status() {
        use crate::status::evaluation_change;
        use gradient_fixtures::shape::shape;

        let failed = format!("/nix/store/{}-retried.drv", "1".repeat(32));
        let reopened = EvaluationId::now_v7();
        let db = shape()
            .evaluation(reopened)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(&failed)
            .build_status(BuildStatus::FailedPermanent)
            .job()
            .into_database()
            .await;
        let conn = db.connection();
        for transition in [
            EvaluationStatus::Failed.report(),
            EvaluationStatus::REOPEN_FOR_EXEC_JOB,
        ] {
            evaluation_change(transition)
                .filter(CEvaluation::Id.eq(reopened))
                .exec(&conn)
                .await
                .expect("the evaluation changes status");
        }
        let evaluation = EEvaluation::find_by_id(reopened)
            .one(&conn)
            .await
            .unwrap()
            .expect("the evaluation exists");
        let build = EDerivationBuild::find().one(&conn).await.unwrap().unwrap();
        let (ctx, _pool) = ctx(conn.clone()).await;

        let outcome = retry_evaluation_build(&ctx, &evaluation, &build)
            .await
            .expect("the retry runs");
        let job = EBuildJob::find().one(&conn).await.unwrap().unwrap();
        drop(ctx);
        db.finish().await;

        assert_eq!(outcome, Ok(()));
        assert_eq!(job.status_at_evaluation_end, None);
    }

    #[tokio::test]
    async fn an_abort_leaves_a_build_a_failed_evaluation_still_wants() {
        let aborting = evaluation(EvaluationStatus::Building);
        let other = evaluation(EvaluationStatus::Failed);
        let build = shared_build(BuildStatus::Building);
        let db = mock_db()
            .append_query_results([[super::super::abort::wanting_row(&other, build.id)]])
            .into_connection();
        let (ctx, pool) = ctx(db).await;

        let outcome = abort_evaluation_build(&ctx, &aborting, &build)
            .await
            .expect("the check runs");
        drop(ctx);

        assert_eq!(outcome, Err(BuildRefusal::NeededByOtherEvaluation));
        let log = statements(pool.into_transaction_log());
        assert!(
            !log.iter().any(|s| s.starts_with("UPDATE")),
            "nothing is written: {log:?}"
        );
    }
}
