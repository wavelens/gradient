/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Each step can run inside the caller's transaction. Run all steps in one transaction, or run one step per transaction.
//! End a pass at the first failure.

use crate::DbContext;
use crate::status::{TransitionChange, emit_transition_effects};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::{CEvaluation, DerivationId, EEvaluation, EvaluationId, ExecJobId};
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter};
use tracing::debug;

#[derive(Debug, Clone, PartialEq)]
pub enum RepairScope {
    Eval(EvaluationId),
    Unstick(EvaluationId),
    Retry(EvaluationId),
    RestartRequested {
        evaluation: EvaluationId,
        requested: Vec<DerivationId>,
    },
    RepairAfterContinuation {
        evaluation: EvaluationId,
        exec_job: ExecJobId,
    },
}

impl RepairScope {
    pub fn evaluation(&self) -> EvaluationId {
        match self {
            RepairScope::Eval(id) | RepairScope::Unstick(id) | RepairScope::Retry(id) => *id,
            RepairScope::RestartRequested { evaluation, .. }
            | RepairScope::RepairAfterContinuation { evaluation, .. } => *evaluation,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct RepairReport {
    pub thawed: u64,
    pub cached_repaired: usize,
    pub adopted: usize,
    pub dependency_failed: Vec<TransitionChange>,
    pub promoted: Vec<TransitionChange>,
}

impl RepairReport {
    pub fn is_noop(&self) -> bool {
        self.thawed == 0
            && self.cached_repaired == 0
            && self.adopted == 0
            && self.dependency_failed.is_empty()
            && self.promoted.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RepairStep {
    RequeueFailedClosureBuilds,
    RepairEvalSharedBuilds,
    PropagateDependencyFailure,
    AdoptPendingClosureChunk {
        remaining: Option<Vec<DerivationId>>,
        evaluations: Vec<EvaluationId>,
    },
    PromoteStartableBuilds,
}

#[tracing::instrument(level = "debug", skip_all, fields(?scope))]
pub async fn repair_build_graph(
    ctx: &DbContext,
    scope: RepairScope,
) -> Result<RepairReport, DbErr> {
    let mut report = RepairReport::default();
    if let RepairScope::Retry(_) = scope {
        ctx.queue_request_signature_sweep_to_check_all_parent_builds();
    }

    let mut step = Some(RepairStep::RequeueFailedClosureBuilds);
    while let Some(current) = step {
        step = next_repair_step(ctx, &scope, current, &mut report).await?;
    }
    log_repair_progress(&scope, &report);
    Ok(report)
}

pub fn log_repair_progress(scope: &RepairScope, report: &RepairReport) {
    if !report.is_noop() {
        debug!(
            ?scope,
            thawed = report.thawed,
            cached_repaired = report.cached_repaired,
            adopted = report.adopted,
            dependency_failed = report.dependency_failed.len(),
            promoted = report.promoted.len(),
            "graph repair made progress"
        );
    }
}

async fn is_repair_eval_aborted<C: ConnectionTrait>(
    db: &C,
    scope: &RepairScope,
) -> Result<bool, DbErr> {
    let (RepairScope::Eval(evaluation)
    | RepairScope::RestartRequested { evaluation, .. }
    | RepairScope::RepairAfterContinuation { evaluation, .. }) = scope
    else {
        return Ok(false);
    };
    let aborted = EEvaluation::find_by_id(*evaluation)
        .filter(CEvaluation::Status.eq(EvaluationStatus::Aborted))
        .one(db)
        .await?;
    Ok(aborted.is_some())
}

pub async fn next_repair_step(
    ctx: &DbContext,
    scope: &RepairScope,
    step: RepairStep,
    report: &mut RepairReport,
) -> Result<Option<RepairStep>, DbErr> {
    let db = &ctx.worker_db;
    if is_repair_eval_aborted(db, scope).await? {
        return Ok(None);
    }

    let evaluation = scope.evaluation();
    match step {
        RepairStep::RequeueFailedClosureBuilds => {
            let thawed = crate::graph::promotion::requeue_failed_closure(
                db,
                scope,
                ctx.config.build.max_attempts.get(),
            )
            .await?;
            report.thawed = thawed.len() as u64;
            emit_transition_effects(ctx, &thawed).await?;
            let thawed: Vec<_> = thawed.iter().map(|c| c.derivation).collect();
            let settled = crate::graph::can_start::settle_created(db, &thawed).await?;
            emit_transition_effects(ctx, &settled).await?;
            Ok(Some(RepairStep::RepairEvalSharedBuilds))
        }
        RepairStep::RepairEvalSharedBuilds => {
            let cached =
                crate::graph::promotion::repair_cached_shared_builds_for_eval(db, evaluation)
                    .await?;
            report.cached_repaired = cached.len();
            emit_transition_effects(ctx, &cached).await?;
            let derivations: Vec<_> = cached.iter().map(|c| c.derivation).collect();
            let advanced = crate::graph::can_start::advance_fetchable(db, &derivations).await?;
            ctx.request_parent_build_checks_for_dependency_derivations_with_fetchable_outputs(
                advanced.marked,
                advanced.parents_still_blocked,
            );
            emit_transition_effects(ctx, &advanced.changes).await?;
            Ok(Some(RepairStep::PropagateDependencyFailure))
        }
        RepairStep::PropagateDependencyFailure => {
            report.dependency_failed =
                crate::graph::promotion::repair_dependency_failed(db, evaluation).await?;
            emit_transition_effects(ctx, &report.dependency_failed).await?;
            Ok(Some(RepairStep::AdoptPendingClosureChunk {
                remaining: None,
                evaluations: Vec::new(),
            }))
        }
        RepairStep::AdoptPendingClosureChunk {
            remaining,
            evaluations,
        } => {
            let (remaining, evaluations) = match remaining {
                Some(remaining) => (remaining, evaluations),
                None => {
                    let adopted =
                        crate::graph::reachability::adopt_pending_closure(db, evaluation).await?;
                    report.adopted = adopted.pairs.len();
                    (adopted.derivations(), adopted.evaluations())
                }
            };
            let (chunk, rest) = remaining.split_at(remaining.len().min(crate::IN_CHUNK_SIZE));
            if !chunk.is_empty() {
                let settled = crate::graph::can_start::update_and_settle_need(db, chunk).await?;
                emit_transition_effects(ctx, &settled.changes).await?;
            }
            if !rest.is_empty() {
                return Ok(Some(RepairStep::AdoptPendingClosureChunk {
                    remaining: Some(rest.to_vec()),
                    evaluations,
                }));
            }
            crate::task_board::dep_counts::bump_graph_version(db, &evaluations).await?;
            Ok(Some(RepairStep::PromoteStartableBuilds))
        }
        RepairStep::PromoteStartableBuilds => {
            report.promoted = crate::graph::can_start::promote_closure(db, evaluation).await?;
            emit_transition_effects(ctx, &report.promoted).await?;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::{mock_db, statements};

    #[tokio::test]
    async fn the_heal_adopts_the_closure_before_it_promotes_it() {
        use sea_orm::{MockExecResult, Value};
        use std::collections::BTreeMap;

        let eval = EvaluationId::now_v7();
        let d = gradient_types::DerivationId::now_v7();
        let empty = Vec::<BTreeMap<String, Value>>::new();
        let exec = |rows_affected| MockExecResult {
            last_insert_id: 0,
            rows_affected,
        };
        let db = mock_db()
            .append_exec_results([exec(0), exec(0)])
            .append_query_results(vec![empty.clone(); 4])
            .append_exec_results([exec(0)])
            .append_query_results(vec![empty.clone(); 3])
            .append_exec_results([exec(0)])
            .append_query_results([vec![BTreeMap::from([
                ("evaluation".to_owned(), Value::from(eval.into_inner())),
                ("derivation".to_owned(), Value::from(d.into_inner())),
            ])]])
            .append_exec_results([exec(0), exec(0)])
            .append_query_results([vec![BTreeMap::from([
                ("derivation".to_owned(), Value::from(d.into_inner())),
                ("root_build_is_open".to_owned(), Value::from(true)),
                ("has_open_dependency".to_owned(), Value::from(false)),
            ])]])
            .append_query_results([empty.clone(), empty.clone()])
            .append_exec_results([exec(1)])
            .append_exec_results([exec(0)])
            .append_query_results([empty])
            .into_connection();

        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        let report = repair_build_graph(&ctx, RepairScope::Eval(eval))
            .await
            .expect("a converging heal succeeds");
        drop(ctx);

        assert_eq!(report.adopted, 1);
        assert!(!report.is_noop(), "an adoption is progress");
        let log = statements(pool.into_transaction_log());
        let adopt = log
            .iter()
            .position(|s| s.contains("INSERT INTO build_job"))
            .expect("the heal adopts");
        let bump = log
            .iter()
            .position(|s| s.contains("graph_version = e.graph_version + 1"))
            .expect("the adoption bumps the graph version");
        let promote = log
            .iter()
            .position(|s| s.contains("SET status = 1"))
            .expect("the heal promotes the closure");
        assert!(
            log[adopt].contains("WHERE bj.evaluation = $1"),
            "scoped to the healed evaluation: {log:?}"
        );
        let need = log
            .iter()
            .position(|s| s.contains("ON d.derivation = r.derivation ORDER BY r.derivation"))
            .expect("the adoption updates what it named");
        assert!(
            adopt < need && need < bump && bump < promote,
            "adopt, update what a name gave a need to, bump, then promote: {log:?}"
        );
        assert!(
            log[..adopt].iter().any(|s| {
                s.contains("db.status IN (4, 5, 6, 9)") && !s.contains("requeue_skipped_rows")
            }),
            "a fresh intent's thaw runs before the adoption and blocks nothing: {log:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_heal_fails_the_repair_and_starts_nothing_after_it() {
        use sea_orm::{DbErr, MockExecResult, Value};
        use std::collections::BTreeMap;

        let db = mock_db()
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
            .append_query_errors([DbErr::Custom("deadlock detected".into())])
            .into_connection();

        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        let outcome = repair_build_graph(&ctx, RepairScope::Eval(EvaluationId::now_v7())).await;
        drop(ctx);

        assert!(outcome.is_err(), "{outcome:?}");
        let log = statements(pool.into_transaction_log());
        assert!(
            !log.iter().any(|s| s.contains("SET status = 1")),
            "no later heal ran: {log:?}"
        );
    }

    #[tokio::test]
    async fn an_unstick_keeps_a_reproducible_failure_out_of_its_thaw() {
        use sea_orm::{MockExecResult, Value};
        use std::collections::BTreeMap;

        let eval = EvaluationId::now_v7();
        let empty = Vec::<BTreeMap<String, Value>>::new();
        let exec = |rows_affected| MockExecResult {
            last_insert_id: 0,
            rows_affected,
        };
        let db = mock_db()
            .append_exec_results([exec(0), exec(0), exec(0), exec(0)])
            .append_query_results([
                empty.clone(),
                empty.clone(),
                empty.clone(),
                empty.clone(),
                empty.clone(),
            ])
            .append_exec_results([exec(0)])
            .append_query_results([empty])
            .into_connection();

        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        let report = repair_build_graph(&ctx, RepairScope::Unstick(eval))
            .await
            .expect("a converged graph heals nothing");
        drop(ctx);

        assert!(report.is_noop());
        let log = statements(pool.into_transaction_log());
        let thaw = log
            .iter()
            .find(|s| s.contains("db.status IN (4, 5, 6, 9)"))
            .expect("the unstick thaws");
        assert!(
            thaw.contains(
                "NOT EXISTS (SELECT 1 FROM requeue_skipped_rows x WHERE x.derivation = db.derivation)"
            ),
            "{thaw}"
        );
    }
}
