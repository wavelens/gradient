/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::lookup::by_id;
use gradient_db::scheduling::assignment_record::{
    SbomJobKeyParts, abandon_open_except_taken_over, count_sbom_job_worker_assignments,
    eval_attempts, eval_of_key, exec_job_of_continuation_key, exec_job_of_key,
    sbom_outputs_job_of_key, select_jobs_ended_by_proxy_worker_removal, shared_build_of_key,
};
use gradient_db::status::{
    EvaluationFailure, set_evaluation_waiting_without_open_dispatch,
    update_evaluation_status_with_error,
};
use gradient_db::{DbContext, WorkerDb};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_graph::policy::MAX_JOB_ASSIGN_ATTEMPTS;
use gradient_graph::{ContinuationOutcome, Graph, OrphanCause, Transition};
use gradient_types::*;
use sea_orm::DbErr;
use tracing::{info, warn};

use crate::job_handlers::build_status::{fail_sbom_evaluation, sbom_outputs_job_attempts_used_up};
use crate::jobs::PendingJob;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrphanedEval {
    Requeue,
    Exhausted,
}

pub(crate) fn orphaned_eval_outcome(assignments: u64, budget: u64) -> OrphanedEval {
    if assignments >= budget {
        OrphanedEval::Exhausted
    } else {
        OrphanedEval::Requeue
    }
}

async fn eval_assign_count(db: &WorkerDb, evaluation_id: EvaluationId) -> u64 {
    eval_attempts(db, &crate::jobs::eval_job_key(evaluation_id, 0))
        .await
        .map(|attempts| attempts.all)
        .unwrap_or_else(|e| {
            warn!(%evaluation_id, error = %e, "eval dispatch count failed; treating as first attempt");
            0
        })
}

/// The state machine is letting evaluations reach `Queued` only via `Waiting`. Orphaned evaluations
/// park to `Waiting` and the repair pass right after is recovering them to `Queued`.
pub(crate) async fn close_dispatch_rows_and_requeue_jobs(
    db: &DbContext,
    graph: &Graph,
    dispatch_rows: &[DispatchedJobId],
    observed_peak_ram_mb: &std::collections::HashMap<String, u64>,
    cause: OrphanCause,
) {
    let keys = match abandon_open_except_taken_over(
        &db.worker_db,
        dispatch_rows,
        db.server_instance_id,
    )
    .await
    {
        Ok(keys) => keys,
        Err(e) => {
            warn!(error = %e, "Failed to close dispatch rows for orphaned jobs. Those jobs stay out of the queue until a recovery pass can close the rows.");
            return;
        }
    };
    if !keys.is_empty() {
        info!(
            rows = keys.len(),
            "closed dispatch telemetry for orphaned jobs"
        );
    }
    requeue_closed_keys(db, graph, &keys, observed_peak_ram_mb, cause).await;
}

pub(crate) async fn requeue_closed_keys(
    db: &DbContext,
    graph: &Graph,
    keys: &[String],
    observed_peak_ram_mb: &std::collections::HashMap<String, u64>,
    cause: OrphanCause,
) {
    if keys.is_empty() || cause != OrphanCause::WorkerLost {
        return requeue_keys_for_cause(db, graph, keys, observed_peak_ram_mb, cause).await;
    }

    let removed = select_jobs_ended_by_proxy_worker_removal(&db.worker_db, keys)
        .await
        .unwrap_or_else(|e| {
            warn!(error = %e, "Failed to look up which jobs ended because a proxy removed their worker. All of them count as jobs whose worker was lost.");
            Default::default()
        });
    let (removed, lost): (Vec<String>, Vec<String>) =
        keys.iter().cloned().partition(|key| removed.contains(key));
    for (keys, cause) in [
        (removed, OrphanCause::ProxyRemovedWorker),
        (lost, OrphanCause::WorkerLost),
    ] {
        requeue_keys_for_cause(db, graph, &keys, observed_peak_ram_mb, cause).await;
    }
}

async fn requeue_keys_for_cause(
    db: &DbContext,
    graph: &Graph,
    keys: &[String],
    observed_peak_ram_mb: &std::collections::HashMap<String, u64>,
    cause: OrphanCause,
) {
    let shared_builds: Vec<DerivationBuildId> = keys
        .iter()
        .filter_map(|key| shared_build_of_key(key))
        .collect();
    let observed_peak_ram_mb = shared_builds
        .iter()
        .filter_map(|id| {
            let peak = observed_peak_ram_mb.get(&crate::jobs::build_job_key(*id))?;
            Some((*id, *peak))
        })
        .collect();
    if !shared_builds.is_empty()
        && let Err(e) = graph
            .transition(Transition::OrphanedBuilds {
                shared_builds,
                cause,
                observed_peak_ram_mb,
            })
            .await
    {
        warn!(error = %e, "requeue orphaned builds did not reach the graph writer");
    }

    for exec_job in keys.iter().filter_map(|key| exec_job_of_key(key)) {
        crate::job_handlers::lose_open_attempt(db, graph, exec_job, cause).await;
    }

    for exec_job in keys
        .iter()
        .filter_map(|key| exec_job_of_continuation_key(key))
    {
        if let Err(e) = graph
            .transition(Transition::ContinuationEnded {
                exec_job,
                outcome: ContinuationOutcome::WorkerLost,
            })
            .await
        {
            warn!(error = %e, %exec_job, "count of the lost continuation did not reach the graph writer");
        }
    }

    if cause == OrphanCause::WorkerLost {
        for key in keys {
            let Some(job) = sbom_outputs_job_of_key(key) else {
                continue;
            };
            if let Err(e) = record_lost_worker_and_fail_eval(db, key, &job).await {
                warn!(error = %e, evaluation_id = %job.evaluation, "Failed to set the SBOM evaluation to failed after too many lost workers.");
            }
        }
    }

    for evaluation_id in keys.iter().filter_map(|key| eval_of_key(key)) {
        match by_id::<EEvaluation, _>(&db.worker_db, evaluation_id).await {
            Ok(Some(eval))
                if matches!(
                    eval.status,
                    EvaluationStatus::Fetching
                        | EvaluationStatus::EvaluatingFlake
                        | EvaluationStatus::EvaluatingDerivation
                ) =>
            {
                let assignments = eval_assign_count(&db.worker_db, eval.id).await;
                match orphaned_eval_outcome(assignments, MAX_JOB_ASSIGN_ATTEMPTS) {
                    OrphanedEval::Requeue => park_orphaned_eval(db, eval).await,
                    OrphanedEval::Exhausted => {
                        warn!(
                            evaluation_id = %eval.id,
                            dispatches = assignments,
                            "evaluation orphaned on every dispatch; failing instead of re-queuing"
                        );
                        if let Err(e) = update_evaluation_status_with_error(
                            db,
                            eval,
                            EvaluationStatus::Failed,
                            &EvaluationFailure::OrphanedOnEveryDispatch { assignments },
                        )
                        .await
                        {
                            warn!(error = %e, %evaluation_id, "failed to fail the orphaned evaluation");
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(e) => warn!(error = %e, %evaluation_id, "requeue orphaned eval: load failed"),
        }
    }
}

async fn record_lost_worker_and_fail_eval(
    db: &DbContext,
    key: &str,
    job: &SbomJobKeyParts,
) -> anyhow::Result<()> {
    let lost_connections = count_sbom_job_worker_assignments(&db.worker_db, key)
        .await?
        .lost_workers;
    if !sbom_outputs_job_attempts_used_up(lost_connections) {
        return Ok(());
    }
    let derivation = by_id::<EDerivation, _>(&db.worker_db, job.derivation).await?;
    let package = derivation.map_or_else(|| job.store_hash.clone(), |derivation| derivation.name);
    fail_sbom_evaluation(
        db,
        job.evaluation,
        &EvaluationFailure::AllWorkersDisconnected {
            package: &package,
            lost_connections,
        },
    )
    .await
}

pub(crate) async fn park_orphaned_eval(db: &DbContext, eval: MEvaluation) {
    let evaluation_id = eval.id;
    if let Err(e) = set_waiting_for_eval_worker(db, eval).await {
        warn!(error = %e, %evaluation_id, "failed to park the orphaned evaluation");
    }
}

pub(crate) async fn set_active_evaluation_waiting(
    db: &DbContext,
    evaluation: EvaluationId,
) -> Result<(), DbErr> {
    match by_id::<EEvaluation, _>(&db.worker_db, evaluation).await? {
        Some(eval)
            if matches!(
                eval.status,
                EvaluationStatus::Fetching
                    | EvaluationStatus::EvaluatingFlake
                    | EvaluationStatus::EvaluatingDerivation
            ) =>
        {
            set_waiting_for_eval_worker(db, eval).await
        }
        _ => Ok(()),
    }
}

async fn set_waiting_for_eval_worker(db: &DbContext, eval: MEvaluation) -> Result<(), DbErr> {
    let waiting = WaitingReason::eval_workers(EvalCapability::Eval, 0).to_json();
    set_evaluation_waiting_without_open_dispatch(db, eval, waiting).await?;

    Ok(())
}

pub(crate) async fn requeue_cluster_members(db: &DbContext, graph: &Graph, jobs: &[PendingJob]) {
    let shared_builds: Vec<DerivationBuildId> = jobs
        .iter()
        .filter_map(PendingJob::derivation_build)
        .collect();
    if !shared_builds.is_empty()
        && let Err(e) = graph
            .transition(Transition::OrphanedBuilds {
                shared_builds,
                cause: OrphanCause::ClusterAttemptEnded,
                observed_peak_ram_mb: Default::default(),
            })
            .await
    {
        warn!(error = %e, "requeue of cluster member builds did not reach the graph writer");
    }

    for job in jobs.iter().filter(|j| j.derivation_build().is_none()) {
        if let Err(e) = set_active_evaluation_waiting(db, job.evaluation_id()).await {
            warn!(error = %e, evaluation_id = %job.evaluation_id(), "requeue of a cluster member evaluation failed")
        }
    }
}

#[cfg(test)]
mod orphaned_eval_tests {
    use super::{MAX_JOB_ASSIGN_ATTEMPTS, OrphanedEval, orphaned_eval_outcome};

    #[test]
    fn an_eval_under_budget_is_requeued() {
        for assignments in 1..MAX_JOB_ASSIGN_ATTEMPTS {
            assert_eq!(
                orphaned_eval_outcome(assignments, MAX_JOB_ASSIGN_ATTEMPTS),
                OrphanedEval::Requeue,
                "dispatch {assignments} of {MAX_JOB_ASSIGN_ATTEMPTS}"
            );
        }
    }

    #[test]
    fn an_eval_that_spends_its_budget_stops_being_requeued() {
        assert_eq!(
            orphaned_eval_outcome(MAX_JOB_ASSIGN_ATTEMPTS, MAX_JOB_ASSIGN_ATTEMPTS),
            OrphanedEval::Exhausted
        );
        assert_eq!(
            orphaned_eval_outcome(MAX_JOB_ASSIGN_ATTEMPTS + 20, MAX_JOB_ASSIGN_ATTEMPTS),
            OrphanedEval::Exhausted
        );
    }
}
