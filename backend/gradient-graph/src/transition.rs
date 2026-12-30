/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_util::error_cause_chain_formatting::redact_and_truncate;
use std::collections::HashMap;

use anyhow::{Context, Result};
use gradient_db::attribute_build_learning::is_skippable_first_failure;
use gradient_db::evaluations::failed_attributes::failed_attributes;
use gradient_db::evaluations::sbom::finish_flake_evaluation;
use gradient_db::scheduling::assignment_record::{
    EVAL_KEY_PREFIX, eval_attempts, finish_dispatched_job,
};
use gradient_db::{
    DbContext,
    get_or_insert::{StoredRowWithInsertStatus, insert_row_or_return_stored_row_on_conflict},
    graph::{can_start::unpromote_ungated, repair::RepairScope},
    scheduling::build_attempt::{
        abort_running_attempts, finish_latest_attempt, worker_loss_streaks,
    },
    status::{
        EvaluationFailure, EvaluationWarning, emit_transition_effects,
        update_derivation_build_status, update_evaluation_status,
        update_evaluation_status_with_error,
    },
};
use gradient_entity::StorePathMapper;
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::{AttemptFailureReason, AttemptOutcome};
use gradient_entity::dispatched_job::DispatchedJobOutcome;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_entity::evaluation_message::MessageLevel;
use gradient_storage::eval_cache_segment::CheckedEvalCacheFingerprint;
use gradient_types::*;
use gradient_wire::types::{BuildFailureKind, BuildMetrics, BuildProduct};
use sea_orm::sea_query::{Expr, LockType};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel,
    QueryFilter, QuerySelect,
};
use tracing::{error, info, warn};

use crate::messages::{
    BuildStart, FailedBuildDispatchReport, OrphanCause, Transition, TransitionReport,
};
use crate::policy::{self, FailureOutcome, OrphanedBuild};
use crate::{continuation, exec};

const MAX_MISSING_PRODUCT_PATHS_PER_WARNING: usize = 5;

pub(crate) async fn apply(ctx: &DbContext, transition: Transition) -> Result<TransitionReport> {
    match transition {
        Transition::EvalStreamCompleted { evaluation } => {
            repair_and_settle_evaluation(ctx, RepairScope::Eval(evaluation)).await?;
            Ok(TransitionReport::default())
        }
        Transition::BuildRequestDerivationsSaved {
            evaluation,
            requested,
        } => {
            let scope = RepairScope::RestartRequested {
                evaluation,
                requested,
            };
            repair_and_settle_evaluation(ctx, scope).await?;
            Ok(TransitionReport::default())
        }
        Transition::EvalFailed {
            evaluation,
            error,
            kind,
            missing_paths,
        } => {
            eval_failed(ctx, evaluation, &error, kind, &missing_paths).await?;
            Ok(TransitionReport::default())
        }
        Transition::BuildFailed {
            shared_build,
            error,
            log_banner,
            kind,
            missing_paths,
            dispatch_that_reported_failure,
        } => {
            build_failed(
                ctx,
                shared_build,
                &error,
                &log_banner,
                kind,
                &missing_paths,
                dispatch_that_reported_failure,
            )
            .await?;
            Ok(TransitionReport::default())
        }
        Transition::ReapplyClosedDispatchReport {
            shared_build,
            closed_dispatch,
            outcome,
        } => reapply_closed_dispatch_report(ctx, shared_build, closed_dispatch, outcome).await,
        Transition::OrphanedBuilds {
            shared_builds,
            cause,
            observed_peak_ram_mb,
        } => {
            orphaned_builds(ctx, shared_builds, cause, &observed_peak_ram_mb).await?;
            Ok(TransitionReport::default())
        }
        Transition::Ready {
            shared_builds,
            closure_sizes,
        } => {
            ready(ctx, &shared_builds, &closure_sizes).await?;
            Ok(TransitionReport::default())
        }
        Transition::Repair { scope } => {
            gradient_db::graph::repair::repair_build_graph(ctx, scope).await?;
            Ok(TransitionReport::default())
        }
        Transition::RunConsistencyCheckStep { step, progress } => Ok(TransitionReport {
            consistency_check_progress: Some(
                gradient_db::graph::consistency::run_one_consistency_check_step(
                    ctx, step, progress,
                )
                .await?,
            ),
            ..Default::default()
        }),
        Transition::DemoteCompletedBuildsMissingNeededStoredOutputCopies => {
            gradient_db::caches::demotion::demote_completed_builds_missing_needed_stored_output_copies(
                ctx,
                gradient_db::caches::demotion::MAX_OUTPUT_STORE_PATH_HASHES_DEMOTED_PER_CONSISTENCY_PASS,
            )
            .await?;
            Ok(TransitionReport::default())
        }
        Transition::SignStoredInputsIntoReadWriteBinaryCache {
            signed_dependency_output_rows_to_insert,
        } => {
            crate::claims::insert_signed_dependency_output_rows_in_graph_writer_transaction_after_allowed_recheck(
                ctx,
                signed_dependency_output_rows_to_insert,
            )
            .await?;
            Ok(TransitionReport::default())
        }
        Transition::AbortEvaluationSharedBuilds { evaluation, hard } => {
            let Some(eval) = EEvaluation::find_by_id(evaluation)
                .one(&ctx.worker_db)
                .await?
            else {
                return Ok(TransitionReport::default());
            };

            abort_evaluation_shared_builds(ctx, &eval, hard).await
        }
        Transition::AbortEvaluationBuildJobs { evaluation } => {
            let Some(eval) = EEvaluation::find_by_id(evaluation)
                .one(&ctx.worker_db)
                .await?
                .filter(|eval| eval.status == EvaluationStatus::Failed)
            else {
                return Ok(TransitionReport::default());
            };

            gradient_db::status::abort_evaluation_build_jobs(ctx, eval.id).await?;
            abort_evaluation_shared_builds(ctx, &eval, true).await
        }
        Transition::PrioritizeEvaluation { evaluation } => Ok(TransitionReport {
            prioritized_shared_builds: gradient_db::scheduling::priority::prioritize_evaluation(
                ctx, evaluation,
            )
            .await?,
            ..Default::default()
        }),
        Transition::RequeueImports {
            evaluation,
            derivations,
            without_output_paths,
        } => {
            requeue_imports(ctx, evaluation, &derivations, &without_output_paths).await?;
            Ok(TransitionReport::default())
        }
        Transition::AbortBuild {
            evaluation,
            shared_build,
        } => {
            let Some((eval, row)) = load_evaluation_build(ctx, evaluation, shared_build).await?
            else {
                return Ok(TransitionReport::default());
            };

            Ok(
                match gradient_db::status::abort_evaluation_build(ctx, &eval, &row).await? {
                    Ok(()) => TransitionReport {
                        aborted_shared_builds: vec![row.id],
                        ..Default::default()
                    },
                    Err(refusal) => TransitionReport::from(refusal),
                },
            )
        }
        Transition::AbortBuildForAllEvaluations {
            evaluation,
            shared_build,
        } => {
            let Some((eval, row)) = load_evaluation_build(ctx, evaluation, shared_build).await?
            else {
                return Ok(TransitionReport::default());
            };

            Ok(
                match gradient_db::status::abort_build_for_all_evaluations(ctx, &eval, &row).await?
                {
                    Ok(()) => TransitionReport {
                        aborted_shared_builds: vec![row.id],
                        ..Default::default()
                    },
                    Err(refusal) => TransitionReport::from(refusal),
                },
            )
        }
        Transition::RetryBuild {
            evaluation,
            shared_build,
        } => {
            let Some((eval, row)) = load_evaluation_build(ctx, evaluation, shared_build).await?
            else {
                return Ok(TransitionReport::default());
            };

            Ok(
                match gradient_db::status::retry_evaluation_build(ctx, &eval, &row).await? {
                    Ok(()) => TransitionReport::default(),
                    Err(refusal) => TransitionReport::from(refusal),
                },
            )
        }
        Transition::SettleExecJobs => {
            exec::settle(ctx).await?;
            Ok(TransitionReport::default())
        }
        Transition::ExecJobAssigned {
            exec_job,
            attempt,
            number,
            assignment,
            worker,
            retries_cap,
            token_hash,
            token_expires_at,
            master_port,
        } => {
            let assignment = exec::Assignment {
                exec_job,
                attempt,
                number,
                assignment,
                worker,
                retries_cap,
                token_hash,
                token_expires_at,
                master_port,
            };
            Ok(TransitionReport {
                already_aborted: !exec::assigned(ctx, assignment).await?,
                ..Default::default()
            })
        }
        Transition::ExecClusterSettled { nodes, next } => {
            exec::cluster_settled(ctx, nodes, next).await?;
            Ok(TransitionReport::default())
        }
        Transition::ContinuationEnded { exec_job, outcome } => {
            continuation::continuation_ended(ctx, exec_job, outcome).await?;
            Ok(TransitionReport::default())
        }
        Transition::ExecProgramStarted { attempt } => {
            exec::program_started(ctx, attempt).await?;
            Ok(TransitionReport::default())
        }
        Transition::ExecProgramExited { attempt, code } => {
            exec::program_exited(ctx, attempt, code).await?;
            Ok(TransitionReport::default())
        }
        Transition::ExecPhase {
            attempt,
            name,
            payload,
            finish_on_abort,
        } => {
            exec::phase(ctx, attempt, name, payload, finish_on_abort).await?;
            Ok(TransitionReport::default())
        }
        Transition::ExecAttemptEnded {
            attempt,
            reason,
            message,
        } => {
            exec::attempt_ended(ctx, attempt, reason, message).await?;
            Ok(TransitionReport::default())
        }
        Transition::RunExecJob { exec_job } => Ok(TransitionReport {
            exec_run_refusal: exec::run_again(ctx, exec_job).await?,
            ..Default::default()
        }),
        Transition::AbortExecJob { exec_job, force } => {
            let aborts = exec::abort(ctx, exec_job, force).await?;
            Ok(TransitionReport {
                aborted_exec_jobs: aborts.aborted,
                deferred_abort_exec_jobs: aborts.deferred,
                ..Default::default()
            })
        }
        Transition::ForceAbortEvaluationExecJobs { evaluation } => Ok(TransitionReport {
            aborted_exec_jobs: exec::abort_evaluation(ctx, evaluation, true).await?.aborted,
            ..Default::default()
        }),
        Transition::FailExecJob { exec_job, message } => {
            exec::fail_before_start(ctx, exec_job, &message).await?;
            Ok(TransitionReport::default())
        }
        Transition::PrioritizeBuild { shared_build } => {
            let Some(row) = EDerivationBuild::find_by_id(shared_build)
                .one(&ctx.worker_db)
                .await?
            else {
                return Ok(TransitionReport::default());
            };

            Ok(TransitionReport {
                prioritized_shared_builds:
                    gradient_db::scheduling::priority::prioritize_build_closure(ctx, &row).await?,
                ..Default::default()
            })
        }
    }
}

async fn load_evaluation_build(
    ctx: &DbContext,
    evaluation: EvaluationId,
    shared_build: DerivationBuildId,
) -> Result<Option<(MEvaluation, MDerivationBuild)>> {
    let Some(eval) = EEvaluation::find_by_id(evaluation)
        .one(&ctx.worker_db)
        .await?
    else {
        return Ok(None);
    };

    Ok(EDerivationBuild::find_by_id(shared_build)
        .one(&ctx.worker_db)
        .await?
        .map(|row| (eval, row)))
}

#[tracing::instrument(level = "debug", skip_all, fields(eval_id = %scope.evaluation()))]
async fn repair_and_settle_evaluation(ctx: &DbContext, scope: RepairScope) -> Result<()> {
    let evaluation = scope.evaluation();
    gradient_db::graph::repair::repair_build_graph(ctx, scope).await?;
    settle_evaluation_after_repair(ctx, evaluation).await
}

pub(crate) async fn settle_evaluation_after_repair(
    ctx: &DbContext,
    evaluation_id: EvaluationId,
) -> Result<()> {
    let Some(eval) = EEvaluation::find_by_id(evaluation_id)
        .lock(LockType::NoKeyUpdate)
        .one(&ctx.worker_db)
        .await?
    else {
        return Ok(());
    };

    let evaluating = EvaluationStatus::EVALUATING.contains(&eval.status);
    if eval.kind == EvaluationKind::Sbom {
        if evaluating {
            finish_flake_evaluation(ctx, &eval).await?;
        }
        return Ok(());
    }

    if evaluating {
        if !has_matched_attribute(ctx, &eval).await? && eval.flake_generated {
            update_evaluation_status_with_error(
                ctx,
                eval,
                EvaluationStatus::Failed,
                &EvaluationFailure::WildcardMatchedNoAttribute,
            )
            .await?;
            return Ok(());
        }
        record_unmatched_targets(ctx, &eval).await?;
        if eval.only_evaluate {
            gradient_db::status::settle_without_builds(ctx, eval).await?;
            return Ok(());
        }
        info!(%evaluation_id, "eval job complete; promoting evaluation to Building");
        update_evaluation_status(ctx, eval, EvaluationStatus::Building).await?;
    }

    gradient_db::exec_jobs::create::for_evaluation(&ctx.worker_db, evaluation_id, &ctx.config.exec)
        .await?;
    recount_and_check_done(ctx, evaluation_id).await
}

/// The transaction for the build job and the transaction for the status change can interleave.
/// The graph writer can run the recount only after both transactions commit, so the counts are
/// exact.
pub(crate) async fn recount_and_check_done(
    ctx: &DbContext,
    evaluation: EvaluationId,
) -> Result<()> {
    gradient_db::evaluations::counters::recount_evaluations(&ctx.worker_db, &[evaluation]).await?;
    gradient_db::status::check_evaluation_done(ctx, evaluation).await?;
    Ok(())
}

async fn record_unmatched_targets(ctx: &DbContext, eval: &MEvaluation) -> Result<()> {
    let Ok(wildcard) = eval.wildcard.parse::<Wildcard>() else {
        return Ok(());
    };
    let db = &ctx.worker_db;
    let (mut found, mut failed) = (Vec::new(), Vec::new());
    if !wildcard.missing_targets(&found, &failed).is_empty() {
        found = EEntryPoint::find()
            .select_only()
            .column(CEntryPoint::Eval)
            .filter(CEntryPoint::Evaluation.eq(eval.id))
            .into_tuple::<String>()
            .all(db)
            .await?;
        found.extend_from_slice(&eval.skipped_attributes);
        let errors = failed_attributes(db, eval.id).await?;
        failed = errors.into_iter().map(|error| error.attr).collect();
    }
    let missing = wildcard.missing_targets(&found, &failed);
    let has_match = has_matched_attribute(ctx, eval).await?;
    let level = if has_match {
        MessageLevel::Warning
    } else {
        MessageLevel::Error
    };
    for attr in &missing {
        EvaluationWarning::ExactTargetNoDerivation { attr }
            .insert_with_level(db, eval.id, level.clone())
            .await?;
    }
    if !has_match && missing.is_empty() {
        EvaluationWarning::WildcardMatchedNoAttribute {
            wildcard: &eval.wildcard,
        }
        .insert(db, eval.id)
        .await?;
    }
    Ok(())
}

async fn has_matched_attribute(ctx: &DbContext, eval: &MEvaluation) -> Result<bool> {
    if !eval.skipped_attributes.is_empty() {
        return Ok(true);
    }
    let entry_point = EEntryPoint::find()
        .filter(CEntryPoint::Evaluation.eq(eval.id))
        .one(&ctx.worker_db)
        .await?;
    Ok(entry_point.is_some() || !failed_attributes(&ctx.worker_db, eval.id).await?.is_empty())
}

async fn eval_failed(
    ctx: &DbContext,
    evaluation_id: EvaluationId,
    error: &str,
    kind: BuildFailureKind,
    missing_paths: &[String],
) -> Result<()> {
    let failure_is_outdated = EEvaluation::find_by_id(evaluation_id)
        .one(&ctx.worker_db)
        .await?
        .is_some_and(|eval| eval.status == EvaluationStatus::Building);
    if failure_is_outdated {
        info!(%evaluation_id, %error, "The evaluation stays Building. The server ignored the failure of the outdated evaluation job.");
        return Ok(());
    }

    if kind == BuildFailureKind::CorruptEvalCache
        && let Some(fingerprint) = missing_paths.first()
        && heal_corrupt_eval_cache(ctx, evaluation_id, fingerprint).await?
    {
        return Ok(());
    }

    if kind == BuildFailureKind::Canceled {
        info!(%evaluation_id, "eval job stopped with its worker; re-queued");
        return requeue_evaluation(ctx, evaluation_id).await;
    }

    if requeue_retryable_eval(ctx, evaluation_id, kind, error).await? {
        return Ok(());
    }

    if let Some(eval) = EEvaluation::find_by_id(evaluation_id)
        .one(&ctx.worker_db)
        .await?
        && !eval.status.is_terminal()
    {
        if kind == BuildFailureKind::Aborted {
            update_evaluation_status(ctx, eval, EvaluationStatus::Aborted).await?;
            return Ok(());
        }

        update_evaluation_status_with_error(
            ctx,
            eval,
            EvaluationStatus::Failed,
            &EvaluationFailure::ReportedByWorker(error),
        )
        .await?;
    }

    Ok(())
}

async fn requeue_retryable_eval(
    ctx: &DbContext,
    evaluation_id: EvaluationId,
    kind: BuildFailureKind,
    error: &str,
) -> Result<bool> {
    let db = &ctx.worker_db;
    let attempts = eval_attempts(db, &format!("{EVAL_KEY_PREFIX}{evaluation_id}"))
        .await?
        .without_lost_workers;
    if !crate::policy::retry_failed_eval(kind, attempts, ctx.config.build.max_attempts.get()) {
        return Ok(false);
    }

    warn!(%evaluation_id, attempts, ?kind, %error, "eval job hit an outage; re-queued");
    requeue_evaluation(ctx, evaluation_id).await?;
    Ok(true)
}

async fn abort_evaluation_shared_builds(
    ctx: &DbContext,
    eval: &MEvaluation,
    hard: bool,
) -> Result<TransitionReport> {
    let aborted_shared_builds = if hard {
        gradient_db::status::abort_eval_shared_builds(ctx, eval).await?
    } else {
        Vec::new()
    };
    gradient_db::status::release_evaluation_need(ctx, eval.id).await?;
    let exec_aborts = exec::abort_evaluation(ctx, eval.id, false).await?;
    gradient_db::status::clear_abort_marker(ctx, eval.id).await?;
    Ok(TransitionReport {
        aborted_shared_builds,
        aborted_exec_jobs: exec_aborts.aborted,
        deferred_abort_exec_jobs: exec_aborts.deferred,
        aborted_continuations: gradient_db::exec_jobs::continuations::fail_open_of_evaluation(
            &ctx.worker_db,
            eval.id,
        )
        .await?,
        ..Default::default()
    })
}

const HEAL_WINDOW: chrono::Duration = chrono::Duration::hours(1);

/// A purge within the last `HEAL_WINDOW` is acting as the circuit breaker: workers push segments
/// during the requeued evaluation, so a recurring corruption fails instead of purging in a loop.
async fn heal_corrupt_eval_cache(
    ctx: &DbContext,
    evaluation_id: EvaluationId,
    fingerprint: &str,
) -> Result<bool> {
    let Some(project) = get_project_of_evaluation(ctx, evaluation_id).await? else {
        return Ok(false);
    };
    let rows = EEvalCacheStore::find()
        .filter(CEvalCacheStore::Project.eq(project))
        .filter(CEvalCacheStore::Fingerprint.eq(fingerprint))
        .all(&ctx.worker_db)
        .await?;
    let now = gradient_types::now();
    if rows.is_empty() {
        let error = "the eval-cache file on the worker was corrupt";
        return requeue_retryable_eval(ctx, evaluation_id, BuildFailureKind::Transient, error)
            .await;
    }
    if purged_recently(&rows, now) {
        warn!(%evaluation_id, %fingerprint, "corrupt eval-cache recurred after a recent purge; failing eval");
        return Ok(false);
    }

    EEvalCacheStore::update_many()
        .col_expr(CEvalCacheStore::PurgedAt, Expr::value(now))
        .col_expr(CEvalCacheStore::SizeBytes, Expr::value(0i64))
        .filter(CEvalCacheStore::Project.eq(project))
        .filter(CEvalCacheStore::Fingerprint.eq(fingerprint))
        .exec(&ctx.worker_db)
        .await?;
    let parsed = CheckedEvalCacheFingerprint::parse(fingerprint).ok();
    for row in rows {
        if let Some(fingerprint) = &parsed
            && let Err(e) = ctx
                .storage
                .nar_storage
                .delete_eval_cache_segments(row.cache, row.project, fingerprint)
                .await
        {
            warn!(key = %row.storage_path, error = %e, "failed to delete corrupt eval-cache segments");
        }
    }

    requeue_evaluation(ctx, evaluation_id).await?;
    info!(%evaluation_id, %fingerprint, "purged corrupt eval-cache segments; re-queued eval for fresh evaluation");
    Ok(true)
}

async fn get_project_of_evaluation(
    ctx: &DbContext,
    evaluation_id: EvaluationId,
) -> Result<Option<ProjectId>> {
    let Some(task) = EEvaluation::find_by_id(evaluation_id)
        .one(&ctx.worker_db)
        .await?
        .and_then(|evaluation| evaluation.task)
    else {
        return Ok(None);
    };
    Ok(ETask::find_by_id(task)
        .one(&ctx.worker_db)
        .await?
        .map(|task| task.project))
}

async fn project_path_mapper_for_evaluation(
    ctx: &DbContext,
    evaluation: EvaluationId,
) -> Result<Option<StorePathMapper>> {
    let Some(project) = get_project_of_evaluation(ctx, evaluation).await? else {
        return Ok(None);
    };
    Ok(Some(ctx.project_mapper(project).await?))
}

async fn load_store_path_mapper_for_evaluation(
    ctx: &DbContext,
    evaluation: EvaluationId,
) -> Option<StorePathMapper> {
    match project_path_mapper_for_evaluation(ctx, evaluation).await {
        Ok(mapper) => mapper,
        Err(e) => {
            warn!(%evaluation, error = %e, "skipped evaluation warning because mapping the store path to the original path failed.");
            None
        }
    }
}

fn map_stored_store_path_to_original_store_path(
    mapper: &StorePathMapper,
    evaluation: EvaluationId,
    stored_path: &str,
) -> Option<String> {
    match mapper.outbound_text(stored_path) {
        Ok(original) => Some(original),
        Err(e) => {
            warn!(%evaluation, stored_path, error = %e, "skipped evaluation warning because mapping the store path to the original path failed.");
            None
        }
    }
}

fn purged_recently(rows: &[MEvalCacheStore], now: chrono::NaiveDateTime) -> bool {
    rows.iter()
        .filter_map(|row| row.purged_at)
        .any(|purged_at| purged_at > now - HEAL_WINDOW)
}

async fn requeue_evaluation(ctx: &DbContext, evaluation_id: EvaluationId) -> Result<()> {
    if let Some(eval) = EEvaluation::find_by_id(evaluation_id)
        .one(&ctx.worker_db)
        .await?
        && !eval.status.is_terminal()
    {
        update_evaluation_status(ctx, eval, EvaluationStatus::Queued).await?;
    }

    Ok(())
}

pub(crate) async fn report_missing_artefacts(
    ctx: &DbContext,
    derivation: DerivationId,
    missing: &[&BuildProduct],
) -> Result<()> {
    if missing.is_empty() {
        return Ok(());
    }

    let referencing = gradient_db::graph::reachability::evals_referencing_derivations(
        &ctx.worker_db,
        &[derivation],
    )
    .await?;
    let active = EEvaluation::find()
        .filter(CEvaluation::Id.is_in(referencing))
        .filter(CEvaluation::Status.is_in(EvaluationStatus::ACTIVE))
        .all(&ctx.worker_db)
        .await
        .context("fetch active evaluations for missing artefacts")?;

    for evaluation in &active {
        let Some(mapper) = load_store_path_mapper_for_evaluation(ctx, evaluation.id).await else {
            continue;
        };
        let paths: Vec<String> = missing
            .iter()
            .take(MAX_MISSING_PRODUCT_PATHS_PER_WARNING)
            .filter_map(|product| {
                map_stored_store_path_to_original_store_path(&mapper, evaluation.id, &product.path)
            })
            .collect();
        if paths.is_empty() {
            continue;
        }
        EvaluationWarning::ArtefactMissing {
            missing: missing.len(),
            paths: &paths,
        }
        .report(&ctx.worker_db, evaluation.id)
        .await;
    }
    Ok(())
}

pub(crate) async fn fail_builds_with_missing_outputs(
    ctx: &DbContext,
    missing: HashMap<DerivationBuildId, Vec<String>>,
) -> Result<()> {
    let mut missing: Vec<_> = missing.into_iter().collect();
    missing.sort_unstable_by_key(|(build, _)| *build);
    let builds: Vec<uuid::Uuid> = missing
        .iter()
        .map(|(build, _)| build.into_inner())
        .collect();
    let producers: Vec<DerivationId> = EDerivationBuild::find()
        .select_only()
        .column(CDerivationBuild::Derivation)
        .filter(CDerivationBuild::Id.is_in(builds))
        .into_tuple()
        .all(&ctx.worker_db)
        .await?;
    crate::build_output::recompute_runtime_closure_completeness(ctx, &producers, &[]).await?;
    for (derivation_build, paths) in missing {
        let error = redact_and_truncate(&format!(
            "The build reported completion. These required outputs have no stored copy: {}",
            paths.join(", ")
        ));
        build_failed(
            ctx,
            derivation_build,
            &error,
            &error,
            BuildFailureKind::Transient,
            &[],
            None,
        )
        .await?;
    }

    Ok(())
}

async fn requeue_imports(
    ctx: &DbContext,
    evaluation: EvaluationId,
    derivations: &[DerivationId],
    without_output_paths: &[DerivationId],
) -> Result<()> {
    let mut changes = gradient_db::graph::promotion::requeue_failed_import_closure(
        &ctx.worker_db,
        derivations,
        ctx.config.build.max_attempts.get(),
    )
    .await
    .context("requeue the failed closure of an import")?;
    changes.extend(
        gradient_db::graph::runtime_can_start::reset_builds_without_output_paths(
            &ctx.worker_db,
            without_output_paths,
        )
        .await
        .context("rebuild the imports without a recorded output path")?,
    );
    emit_transition_effects(ctx, &changes).await?;

    let thawed: Vec<DerivationId> = changes
        .iter()
        .filter(|change| change.to == BuildStatus::Created)
        .map(|change| change.derivation)
        .collect();
    gradient_db::status::wanted_again(ctx, evaluation, &thawed).await?;
    let need =
        gradient_db::graph::can_start::update_and_settle_need(&ctx.worker_db, &thawed).await?;
    emit_transition_effects(ctx, &need.changes).await?;
    let settled = gradient_db::graph::can_start::settle_created(&ctx.worker_db, &thawed).await?;
    emit_transition_effects(ctx, &settled).await?;

    Ok(())
}

async fn build_failed(
    ctx: &DbContext,
    derivation_build: DerivationBuildId,
    error: &str,
    log_banner: &str,
    kind: BuildFailureKind,
    missing_paths: &[String],
    dispatch_that_reported_failure: Option<FailedBuildDispatchReport>,
) -> Result<()> {
    if let Some(report) = &dispatch_that_reported_failure {
        finish_dispatched_job(
            &ctx.worker_db,
            report.dispatched_job,
            report.received_at,
            report.outcome,
        )
        .await?;
    }
    let max_memory_mb = dispatch_that_reported_failure
        .as_ref()
        .and_then(|report| report.max_memory_mb);
    let (failed_dispatch_build_start, metrics) = dispatch_that_reported_failure
        .map(|report| {
            let failed_dispatch_build_start = BuildStart {
                dispatched_job: report.dispatched_job,
                substitute: report.substitute,
                build_context: report.build_context,
            };
            (failed_dispatch_build_start, report.metrics)
        })
        .unzip();
    let dispatched_job = failed_dispatch_build_start
        .as_ref()
        .map(|failed_dispatch_build_start| failed_dispatch_build_start.dispatched_job);
    let metrics = metrics.flatten();
    let Some(shared_build) = EDerivationBuild::find_by_id(derivation_build)
        .one(&ctx.worker_db)
        .await?
    else {
        warn!(%derivation_build, "shared build not found on job_failed");
        return Ok(());
    };

    let out_of_memory = policy::out_of_memory(kind, metrics.as_ref());
    let other_builds_on_worker = metrics
        .as_ref()
        .and_then(|m| m.concurrent_builds)
        .is_some_and(|count| count > 0);
    let build_report_sender_worker =
        find_worker_project_and_credentials_for_dispatched_job(ctx, dispatched_job).await?;
    let sender_project = build_report_sender_worker
        .as_ref()
        .map(|sender| sender.project);
    let kind = policy::retried_as(kind, out_of_memory);
    if let Some(metrics) = policy::history_sample(metrics, policy::BuildEnd::Failed) {
        write_derivation_metric_history_row_for_build_attempt(
            ctx,
            &shared_build,
            shared_build.derivation,
            &metrics,
            build_report_sender_worker,
        )
        .await;
    }
    let kills = match (sender_project, dispatched_job) {
        (Some(project), Some(dispatched_job)) if out_of_memory => {
            gradient_db::derivation_dependencies::out_of_memory_kills_with_current_dispatch_flag(
                &ctx.worker_db,
                shared_build.derivation,
                project,
                dispatched_job,
            )
            .await?
        }
        _ => Vec::new(),
    };

    let mut running_attempt = running_attempt_id(ctx, derivation_build).await;
    if running_attempt.is_none()
        && policy::attempt_outcome(kind) == AttemptOutcome::Failed
        && let Some(failed_dispatch_build_start) = failed_dispatch_build_start
        && newest_attempt_dispatched_job_id(ctx, derivation_build).await
            != Some(failed_dispatch_build_start.dispatched_job)
    {
        open_started_attempt(ctx, &shared_build, failed_dispatch_build_start).await;
        running_attempt = running_attempt_id(ctx, derivation_build).await;
    }
    let failure_report_is_for_closed_attempt = running_attempt.is_none()
        && dispatched_job.is_some()
        && newest_attempt_dispatched_job_id(ctx, derivation_build).await == dispatched_job;
    if failure_report_is_for_closed_attempt {
        info!(%derivation_build, "failure report for a dispatch with an already closed attempt. build status: no change");
        return settle_queued_builds(ctx, &[shared_build.derivation]).await;
    }
    let derivation_id = shared_build.derivation;
    let attempt = shared_build.attempt;
    let max_attempts = ctx.config.build.max_attempts.get();

    let prior_inputs_unavailable = if matches!(kind, BuildFailureKind::InputsUnavailable) {
        gradient_db::scheduling::build_attempt::inputs_unavailable_attempt_count(
            &ctx.worker_db,
            derivation_build,
        )
        .await
        .unwrap_or(0)
    } else {
        0
    };

    let max_loops = ctx.config.build.inputs_unavailable_max_loops.get();
    let inputs_circuit_open = matches!(kind, BuildFailureKind::InputsUnavailable)
        && policy::inputs_unavailable_circuit_open(prior_inputs_unavailable, max_loops);
    if matches!(kind, BuildFailureKind::InputsUnavailable) && !missing_paths.is_empty() {
        if inputs_circuit_open {
            warn!(
                %derivation_build,
                prior_failures = prior_inputs_unavailable,
                max_loops,
                "InputsUnavailable self-heal circuit open; failing without repair to break the hot loop"
            );
        } else if let Err(e) = crate::self_heal::repair_missing_inputs(
            ctx,
            derivation_id,
            sender_project,
            missing_paths,
        )
        .await
        {
            warn!(%derivation_build, error = %e, "failed to repair missing inputs");
        }
    }

    let substitution = policy::Substitution {
        cache_available: shared_build.cache_available,
        misses: substitute_misses(ctx, derivation_build, kind, shared_build.cache_available).await,
        threshold: i64::from(ctx.config.build.substitute_miss_escalation_threshold.get()),
    };
    let (current_kill, kills_before): (Vec<_>, Vec<_>) =
        kills.into_iter().partition(|(_, current)| *current);
    let kills_before: Vec<_> = kills_before.into_iter().map(|(kill, _)| kill).collect();
    let kill_outcome = current_kill.first().and_then(|&(kill, _)| {
        let outcome = policy::out_of_memory_outcome(
            kill,
            &kills_before,
            other_builds_on_worker,
            max_memory_mb,
        )?;
        let message = policy::out_of_memory_message(kill, &kills_before, max_memory_mb, outcome);
        Some((outcome, message))
    });
    let (kill_outcome, kill_message) = kill_outcome.unzip();
    let kill_message = kill_message.flatten();
    let is_first_skippable_failure = matches!(
        kind,
        BuildFailureKind::Permanent | BuildFailureKind::Timeout
    ) && is_skippable_first_failure(&ctx.worker_db, &shared_build)
        .await?;
    let outcome = match kill_outcome {
        Some(outcome) => outcome,
        None if is_first_skippable_failure => FailureOutcome::Retry,
        None => match policy::decide_failure_outcome(kind, attempt, max_attempts, substitution) {
            FailureOutcome::Retry if inputs_circuit_open => FailureOutcome::Permanent,
            other => other,
        },
    };
    let error = kill_message.as_deref().unwrap_or(error);
    if let Some(attempt_id) = running_attempt {
        let log_entry = match &kill_message {
            Some(message) => format!("{log_banner}\n{message}"),
            None => log_banner.to_owned(),
        };
        if let Err(e) = gradient_db::status::logging::append_to_log_chunks(
            ctx,
            attempt_id,
            &policy::failure_log_entry(&log_entry),
        )
        .await
        {
            warn!(%derivation_build, error = format!("{e:#}"), "failed to append worker error to build log");
        }
    }

    if running_attempt.is_some()
        && let Err(e) = finish_latest_attempt(
            &ctx.worker_db,
            derivation_build,
            policy::attempt_outcome(kind),
            policy::attempt_reason_for(kind, outcome, out_of_memory),
            Some(redact_and_truncate(error)),
        )
        .await
    {
        warn!(%derivation_build, error = %e, "failed to store the attempt failure reason");
    }

    match outcome {
        FailureOutcome::RetryWithFewerCores | FailureOutcome::RetryWithMoreMemory => {
            update_derivation_build_status(ctx, shared_build, BuildStatus::FailedTransient).await?;
            info!(%derivation_build, "{error}");
            return check_referencing_evals_done(ctx, derivation_id).await;
        }
        FailureOutcome::Retry => {
            let mut active: ADerivationBuild = shared_build.clone().into_active_model();
            active.attempt = Set(attempt + 1);
            if let Err(e) = active.update(&ctx.worker_db).await {
                error!(%derivation_build, error = %e, "failed to bump shared build attempt");
            }

            let reloaded = EDerivationBuild::find_by_id(derivation_build)
                .one(&ctx.worker_db)
                .await?
                .unwrap_or(shared_build);
            update_derivation_build_status(ctx, reloaded, BuildStatus::FailedTransient).await?;
            info!(%derivation_build, attempt = attempt + 1, "transient build failure; scheduled for retry");
            return check_referencing_evals_done(ctx, derivation_id).await;
        }
        FailureOutcome::Requeue | FailureOutcome::Canceled => {
            // `repair_missing_inputs` above is purging stale cached inputs in this same call.
            // A purged input is raising this shared build's `blocking_deps`.
            // The settle is what makes the `Queued` write legal.
            update_derivation_build_status(ctx, shared_build, BuildStatus::Queued).await?;
            info!(%derivation_build, ?outcome, "re-queued for re-dispatch");
            return settle_queued_builds(ctx, &[derivation_id]).await;
        }
        FailureOutcome::Exhausted => {
            let misses = substitution.misses + 1;
            exhaust_substitution(ctx, &shared_build, misses).await?;
            info!(%derivation_build, misses, "substitute misses exhausted; the shared build will be built");
            return check_referencing_evals_done(ctx, derivation_id).await;
        }
        FailureOutcome::Aborted => {
            update_derivation_build_status(ctx, shared_build, BuildStatus::Aborted).await?;
            info!(%derivation_build, "build aborted by server; shared build left requeueable");
            return check_referencing_evals_done(ctx, derivation_id).await;
        }
        FailureOutcome::Permanent => {
            update_derivation_build_status(ctx, shared_build, BuildStatus::FailedPermanent).await?;
        }
        FailureOutcome::Timeout => {
            update_derivation_build_status(ctx, shared_build, BuildStatus::FailedTimeout).await?;
        }
    }

    check_referencing_evals_done(ctx, derivation_id).await
}

async fn orphaned_builds(
    ctx: &DbContext,
    shared_builds: Vec<DerivationBuildId>,
    cause: OrphanCause,
    observed_peak_ram_mb: &std::collections::HashMap<DerivationBuildId, u64>,
) -> Result<()> {
    let rows = EDerivationBuild::find()
        .filter(gradient_entity::derivation_build::Column::Id.is_in(shared_builds))
        .all(&ctx.worker_db)
        .await?;

    let mut requeued: Vec<DerivationId> = rows
        .iter()
        .filter(|r| r.status == BuildStatus::Queued)
        .map(|r| r.derivation)
        .collect();
    let building: Vec<_> = rows
        .into_iter()
        .filter(|r| r.status == BuildStatus::Building)
        .collect();
    let ids: Vec<DerivationBuildId> = building.iter().map(|r| r.id).collect();
    let losses = match cause {
        OrphanCause::WorkerLost => {
            abort_running_attempts(
                &ctx.worker_db,
                &ids,
                Some(AttemptFailureReason::WorkerLost),
                "the worker disconnected before the build finished",
            )
            .await?;
            for row in &building {
                if let Some(peak) = observed_peak_ram_mb.get(&row.id) {
                    let observed = BuildMetrics {
                        peak_ram_mb: Some(*peak),
                        ..Default::default()
                    };
                    write_derivation_metric_history_row_for_build_attempt(
                        ctx,
                        row,
                        row.derivation,
                        &observed,
                        None,
                    )
                    .await;
                }
            }
            worker_loss_streaks(&ctx.worker_db, &ids).await?
        }
        OrphanCause::ClusterAttemptEnded
        | OrphanCause::AccessRevoked
        | OrphanCause::AssignmentNotAccepted
        | OrphanCause::ProxyRemovedWorker => {
            let message = match cause {
                OrphanCause::AccessRevoked => "the project revoked the worker's access",
                OrphanCause::AssignmentNotAccepted => {
                    "the worker did not accept the job. The build went back to the queue"
                }
                OrphanCause::ProxyRemovedWorker => {
                    "the proxy removed the worker before the build finished"
                }
                _ => "the cluster attempt ended before the build finished",
            };
            abort_running_attempts(&ctx.worker_db, &ids, None, message).await?;
            Default::default()
        }
    };

    for row in building {
        let lost = losses.get(&row.id).copied().unwrap_or(0);
        match policy::orphaned_build_outcome(lost, policy::MAX_WORKER_LOSSES) {
            OrphanedBuild::Requeue => {
                let derivation = row.derivation;
                update_derivation_build_status(ctx, row, BuildStatus::Queued).await?;
                requeued.push(derivation);
            }
            OrphanedBuild::Exhausted => fail_build_lost_with_every_worker(ctx, row, lost).await?,
        }
    }

    settle_queued_builds(ctx, &requeued).await
}

async fn settle_queued_builds(ctx: &DbContext, derivations: &[DerivationId]) -> Result<()> {
    let mut settled = unpromote_ungated(&ctx.worker_db, derivations).await?;
    settled
        .extend(gradient_db::graph::can_start::settle_created(&ctx.worker_db, derivations).await?);
    ctx.memory.startable_set.enter(derivations.iter().copied());
    emit_transition_effects(ctx, &settled).await?;
    gradient_db::status::finalize_evals_for_derivations(ctx, derivations).await?;
    Ok(())
}

async fn fail_build_lost_with_every_worker(
    ctx: &DbContext,
    shared_build: MDerivationBuild,
    losses: i64,
) -> Result<()> {
    let derivation_build = shared_build.id;
    let derivation = shared_build.derivation;
    let error = format!(
        "the build was dispatched {losses} times in a row and each worker disconnected before \
         reporting a result; giving up"
    );
    warn!(%derivation_build, losses, "build lost with every worker; failing instead of re-queuing");

    if let Some(attempt_id) =
        gradient_db::scheduling::build_attempt::latest_attempt_id(&ctx.worker_db, derivation_build)
            .await
            .ok()
            .flatten()
        && let Err(e) = gradient_db::status::logging::append_to_log_chunks(
            ctx,
            attempt_id,
            &policy::failure_log_entry(&error),
        )
        .await
    {
        warn!(%derivation_build, error = format!("{e:#}"), "failed to append the worker loss to the build log");
    }

    if let Err(e) = finish_latest_attempt(
        &ctx.worker_db,
        derivation_build,
        AttemptOutcome::Failed,
        Some(AttemptFailureReason::WorkerLost),
        Some(error),
    )
    .await
    {
        warn!(%derivation_build, error = %e, "failed to close the last attempt of a lost build");
    }

    update_derivation_build_status(ctx, shared_build, BuildStatus::FailedPermanent).await?;
    check_referencing_evals_done(ctx, derivation).await
}

async fn substitute_misses(
    ctx: &DbContext,
    derivation_build: DerivationBuildId,
    kind: BuildFailureKind,
    cache_available: bool,
) -> i64 {
    if !cache_available || !policy::spends_substitute_budget(kind) {
        return 0;
    }

    let Ok(Some(evaluation)) = gradient_db::scheduling::build_attempt::latest_attempt_evaluation(
        &ctx.worker_db,
        derivation_build,
    )
    .await
    else {
        return 0;
    };

    gradient_db::scheduling::build_attempt::substitute_miss_counts(
        &ctx.worker_db,
        &[derivation_build],
    )
    .await
    .unwrap_or_default()
    .get(&(derivation_build, evaluation))
    .copied()
    .unwrap_or(0)
}

fn clear_shared_build_substitution_sql() -> String {
    format!(
        "UPDATE derivation_build SET cache_available = false, status = {created}, attempt = 0, \
         updated_at = (now() AT TIME ZONE 'UTC') WHERE id = $1 AND status IN ({unfinished})",
        created = gradient_db::sql::status::to(BuildStatus::BUILD_AFTER_SUBSTITUTE_MISSES),
        unfinished = gradient_db::sql::status::from(BuildStatus::BUILD_AFTER_SUBSTITUTE_MISSES),
    )
}

gradient_db::sql_fn! {
    CLEAR_SHARED_BUILD_SUBSTITUTION = clear_shared_build_substitution_sql,
        params = [SharedBuildId],
        status_write = gradient_db::sql::StatusWrite::build(BuildStatus::BUILD_AFTER_SUBSTITUTE_MISSES);
}

gradient_db::sql! {
    CLEAR_OUTPUTS_UPSTREAM_RECORD = "UPDATE derivation_output SET external_url = NULL, verified_by_upstream = NULL, nar_hash = NULL, file_hash = NULL, \
         file_size = NULL, nar_size = NULL, references_list = NULL, deriver = NULL \
         WHERE derivation = $1",
        params = [DerivationId];
}

async fn exhaust_substitution(
    ctx: &DbContext,
    shared_build: &MDerivationBuild,
    misses: i64,
) -> Result<()> {
    let db = &ctx.worker_db;
    let cleared = db
        .execute_raw(CLEAR_SHARED_BUILD_SUBSTITUTION.bind([shared_build.id.into_inner().into()]))
        .await
        .context("clear the shared build's substitution")?;
    if cleared.rows_affected() == 0 {
        info!(derivation_build = %shared_build.id, "the shared build finished before its substitute misses were exhausted");
        return Ok(());
    }
    db.execute_raw(
        CLEAR_OUTPUTS_UPSTREAM_RECORD.bind([shared_build.derivation.into_inner().into()]),
    )
    .await
    .context("clear the outputs' upstream record")?;
    ctx.memory
        .derivation_dependencies
        .clear_output_sizes(&[shared_build.derivation]);
    crate::build_output::recompute_runtime_closure_completeness(
        ctx,
        &[shared_build.derivation],
        &[],
    )
    .await?;

    let mut changes = vec![gradient_db::status::TransitionChange {
        derivation: shared_build.derivation,
        from: shared_build.status,
        to: BuildStatus::Created,
    }];
    changes.extend(
        gradient_db::graph::needed_outputs::forget_unneeded_outputs(db, &[shared_build.derivation])
            .await?,
    );
    changes.extend(
        gradient_db::graph::can_start::update_adopt_unchanged_and_settle_need(
            db,
            &[shared_build.derivation],
        )
        .await?
        .changes,
    );
    changes.extend(
        gradient_db::graph::can_start::settle_created(db, &[shared_build.derivation]).await?,
    );
    emit_transition_effects(ctx, &changes).await?;

    if let Ok(Some(drv)) = EDerivation::find_by_id(shared_build.derivation)
        .one(db)
        .await
    {
        let jobs = gradient_db::graph::reachability::build_jobs_for_derivations(
            db,
            &[shared_build.derivation],
        )
        .await?;
        let store_path = drv.store_path();
        for job in jobs.values().flatten() {
            let Some(mapper) = load_store_path_mapper_for_evaluation(ctx, job.evaluation).await
            else {
                continue;
            };
            let Some(store_path) =
                map_stored_store_path_to_original_store_path(&mapper, job.evaluation, &store_path)
            else {
                continue;
            };
            EvaluationWarning::SubstitutionExhausted {
                store_path: &store_path,
                misses,
            }
            .insert(db, job.evaluation)
            .await?;
        }
    }

    Ok(())
}

async fn check_referencing_evals_done(ctx: &DbContext, derivation: DerivationId) -> Result<()> {
    gradient_db::status::finalize_evals_for_derivations(ctx, &[derivation]).await?;
    Ok(())
}

pub(crate) struct BuildReportSenderWorker {
    pub(crate) dispatched_job: DispatchedJobId,
    pub(crate) worker_id: String,
    pub(crate) project: ProjectId,
    pub(crate) proven_worker_credential_ids:
        gradient_db::store_path_content_variant_trust::ProvenWorkerCredentialIds,
}

pub(crate) async fn find_worker_project_and_credentials_for_dispatched_job(
    ctx: &DbContext,
    dispatched_job: Option<DispatchedJobId>,
) -> Result<Option<BuildReportSenderWorker>> {
    let Some(dispatched_job) = dispatched_job else {
        return Ok(None);
    };
    let Some((worker_id, project)) =
        gradient_db::scheduling::assignment_record::find_worker_id_and_project_by_dispatched_job_id(
            &ctx.worker_db,
            dispatched_job,
        )
        .await?
    else {
        return Ok(None);
    };
    let proven_worker_credential_ids =
        gradient_db::store_path_content_variant_trust::find_worker_credentials_for_project_job(
            &ctx.worker_db,
            &worker_id,
            project,
        )
        .await?;
    Ok(Some(BuildReportSenderWorker {
        dispatched_job,
        worker_id,
        project,
        proven_worker_credential_ids,
    }))
}

pub(crate) async fn write_derivation_metric_history_row_for_build_attempt(
    ctx: &DbContext,
    shared_build: &MDerivationBuild,
    derivation_id: DerivationId,
    metrics: &BuildMetrics,
    build_report_sender_worker: Option<BuildReportSenderWorker>,
) {
    let derivation = match EDerivation::find_by_id(derivation_id)
        .one(&ctx.worker_db)
        .await
    {
        Ok(Some(d)) => d,
        Ok(None) => {
            warn!(%derivation_id, "derivation row missing; skipping metric history");
            return;
        }
        Err(e) => {
            warn!(%derivation_id, error = %e, "derivation lookup failed; skipping metric history");
            return;
        }
    };

    let copied = gradient_db::derivation_dependencies::build_metric_values_copied_from_derivation(
        &ctx.worker_db,
        derivation_id,
    )
    .await
    .unwrap_or_default();
    let metric = MDerivationMetric {
        id: DerivationMetricId::now_v7(),
        derivation: derivation_id,
        pname: Some(derivation.history_name().to_owned()),
        architecture: derivation.architecture,
        closure_size: derivation.closure_size,
        peak_ram_mb: metrics.peak_ram_mb.map(|v| v as i64),
        cpu_time_ms: metrics.cpu_time_ms.map(|v| v as i64),
        avg_cpu_pct: metrics.avg_cpu_pct.map(|v| v as f64),
        disk_read_bytes: metrics.disk_read_bytes.map(|v| v as i64),
        disk_write_bytes: metrics.disk_write_bytes.map(|v| v as i64),
        oom_killed: metrics.oom_killed,
        build_time_ms: metrics.build_time_ms.map(|v| v as i64),
        concurrent_builds: metrics.concurrent_builds.map(|v| v as i32),
        build_cores: metrics.build_cores.map(|v| v as i32),
        cpu_core_score: metrics.cpu_core_score.map(|v| v as i32),
        input_pnames: Some(copied.input_pnames),
        required_features: copied.required_features,
        prefer_local_build: derivation.prefer_local_build,
        output_count: copied.output_count,
        output_hashes: copied.output_hashes,
        output_nar_bytes: None,
        upload_ms: None,
        completed_at: None,
        cpu_ram_phases: (!metrics.usage_phases.is_empty())
            .then(|| serde_json::to_value(&metrics.usage_phases).ok())
            .flatten(),
        dispatched_job: build_report_sender_worker
            .as_ref()
            .map(|sender| sender.dispatched_job),
        worker_id: build_report_sender_worker
            .as_ref()
            .map(|sender| sender.worker_id.clone())
            .unwrap_or_default(),
        worker_registration: build_report_sender_worker.as_ref().and_then(|sender| {
            sender
                .proven_worker_credential_ids
                .worker_registrations
                .first()
                .copied()
        }),
        team_worker: build_report_sender_worker
            .as_ref()
            .and_then(|sender| sender.proven_worker_credential_ids.team_worker),
        project: build_report_sender_worker
            .as_ref()
            .map(|sender| sender.project),
        created_at: now(),
    };

    if let Err(e) = gradient_db::yearly_instance_summary::upsert_yearly_build_resource_record_if_build_beats_longest_time_or_peak_ram_or_cpu(
        &ctx.worker_db,
        &metric,
        shared_build.id,
    )
    .await
    {
        warn!(%derivation_id, error = %e, "failed to update the yearly build records");
    }

    if let Err(e) = metric.into_active_model().insert(&ctx.worker_db).await {
        warn!(%derivation_id, error = %e, "failed to record derivation_metric");
    }
}

async fn open_started_attempt(ctx: &DbContext, shared_build: &MDerivationBuild, start: BuildStart) {
    let Some(evaluation) = dispatch_evaluation(ctx, start.dispatched_job).await else {
        return;
    };
    let Some(build_job) = find_or_create_build_job(ctx, evaluation, shared_build).await else {
        return;
    };

    let superseded =
        gradient_db::scheduling::build_attempt::latest_attempt_id(&ctx.worker_db, shared_build.id)
            .await;
    match gradient_db::scheduling::build_attempt::open_attempt(
        &ctx.worker_db,
        build_job,
        shared_build.id,
        start.dispatched_job,
        start.substitute,
        start.build_context,
    )
    .await
    {
        Ok(_) => finalize_superseded_log(ctx, superseded).await,
        Err(e) => warn!(error = %e, "failed to open build_attempt"),
    }
}

async fn dispatch_evaluation(
    ctx: &DbContext,
    dispatched_job: DispatchedJobId,
) -> Option<EvaluationId> {
    match gradient_entity::dispatched_job::Entity::find_by_id(dispatched_job)
        .one(&ctx.worker_db)
        .await
    {
        Ok(Some(dispatch)) => Some(dispatch.evaluation_id),
        Ok(None) => {
            warn!(%dispatched_job, "dispatch row missing while opening build_attempt");
            None
        }
        Err(e) => {
            warn!(error = %e, %dispatched_job, "dispatch row lookup failed while opening build_attempt");
            None
        }
    }
}

async fn running_attempt_id(
    ctx: &DbContext,
    derivation_build: DerivationBuildId,
) -> Option<BuildAttemptId> {
    gradient_db::scheduling::build_attempt::running_attempt_id(&ctx.worker_db, derivation_build)
        .await
        .ok()
        .flatten()
}

const LOST_FAILURE_REPORT: &str = "The worker reported this build as failed, but the server never recorded the failure. The watchdog for lost build reports recorded the failure later.";

async fn reapply_closed_dispatch_report(
    ctx: &DbContext,
    shared_build: DerivationBuildId,
    closed_dispatch: DispatchedJobId,
    outcome: DispatchedJobOutcome,
) -> Result<TransitionReport> {
    if !gradient_db::scheduling::build_watchdog::build_completion_is_lost(
        &ctx.worker_db,
        shared_build,
        closed_dispatch,
    )
    .await?
    {
        info!(%shared_build, %closed_dispatch, "build no longer waits on the closed dispatch - skip repair");
        return Ok(TransitionReport::default());
    }
    match outcome {
        DispatchedJobOutcome::Completed => Ok(TransitionReport {
            substitute_log: crate::writer::complete_or_fail_shared_builds(ctx, &[shared_build])
                .await?
                .pop(),
            ..Default::default()
        }),
        DispatchedJobOutcome::Failed => {
            build_failed(
                ctx,
                shared_build,
                LOST_FAILURE_REPORT,
                LOST_FAILURE_REPORT,
                BuildFailureKind::Transient,
                &[],
                None,
            )
            .await?;
            Ok(TransitionReport::default())
        }
        DispatchedJobOutcome::Abandoned => Ok(TransitionReport::default()),
    }
}

async fn newest_attempt_dispatched_job_id(
    ctx: &DbContext,
    derivation_build: DerivationBuildId,
) -> Option<DispatchedJobId> {
    gradient_db::scheduling::build_attempt::latest_attempt(&ctx.worker_db, derivation_build)
        .await
        .ok()
        .flatten()
        .and_then(|attempt| attempt.dispatched_job)
}

async fn finalize_superseded_log(
    ctx: &DbContext,
    superseded: Result<Option<BuildAttemptId>, sea_orm::DbErr>,
) {
    let result = match superseded {
        Ok(attempt) => gradient_db::status::enqueue_log_finalize(&ctx.worker_db, attempt).await,
        Err(e) => Err(e),
    };
    if let Err(e) = result {
        warn!(error = %e, "failed to finalize the superseded attempt's log");
    }
}

async fn find_or_create_build_job(
    ctx: &DbContext,
    evaluation: EvaluationId,
    shared_build: &MDerivationBuild,
) -> Option<BuildJobId> {
    let row = MBuildJob {
        id: BuildJobId::now_v7(),
        evaluation,
        derivation: shared_build.derivation,
        derivation_build: shared_build.id,
        created_at: now(),
        ..Default::default()
    }
    .into_active_model();
    match insert_row_or_return_stored_row_on_conflict(
        &ctx.worker_db,
        row,
        [CBuildJob::Evaluation, CBuildJob::Derivation],
    )
    .await
    {
        Ok(StoredRowWithInsertStatus {
            stored_row,
            was_inserted,
        }) => {
            if was_inserted {
                ctx.request_signature_sweep_to_check_parent_build_derivations([
                    shared_build.derivation
                ]);
            }
            Some(stored_row.id)
        }
        Err(e) => {
            warn!(error = %e, "build_job upsert failed");
            None
        }
    }
}

gradient_db::sql! {
    SET_CLOSURE_SIZES = "UPDATE derivation SET closure_size = v.size \
             FROM (SELECT unnest($1::uuid[]) AS id, unnest($2::bigint[]) AS size) v \
             WHERE derivation.id = v.id",
        params = [DerivationIds(64), Ints(1200, 64)];
}

pub(crate) async fn ready(
    ctx: &DbContext,
    shared_builds: &[DerivationBuildId],
    closure_sizes: &[(DerivationId, i64)],
) -> Result<()> {
    let db = &ctx.worker_db;
    gradient_db::for_each_chunk(shared_builds, |chunk| async move {
        EDerivationBuild::update_many()
            .col_expr(CDerivationBuild::ReadyAt, Expr::value(now()))
            .filter(CDerivationBuild::Id.is_in(chunk))
            .filter(CDerivationBuild::ReadyAt.is_null())
            .exec(db)
            .await
    })
    .await?;

    gradient_db::for_each_chunk(closure_sizes, |chunk| async move {
        let (ids, sizes): (Vec<uuid::Uuid>, Vec<i64>) = chunk
            .iter()
            .map(|(derivation, size)| (uuid::Uuid::from(*derivation), *size))
            .unzip();

        db.execute_raw(SET_CLOSURE_SIZES.bind([ids.into(), sizes.into()]))
            .await
    })
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{ctx_with_crypt_file, secret_file};
    use gradient_fixtures::shape::shape;
    use gradient_storage::eval_cache_segment::eval_cache_segment_key;

    const FINGERPRINT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[tokio::test]
    async fn healing_a_corrupt_segment_leaves_the_row_and_segment_of_another_project_with_the_same_fingerprint()
     {
        let (cache, healed, other) = (
            CacheId::now_v7(),
            EvaluationId::now_v7(),
            EvaluationId::now_v7(),
        );
        let db = shape()
            .evaluation(healed)
            .into_cache(cache)
            .eval_cache(FINGERPRINT)
            .evaluation(other)
            .into_cache(cache)
            .eval_cache(FINGERPRINT)
            .into_database()
            .await;
        let (_secret, crypt_file) = secret_file();
        let ctx = ctx_with_crypt_file(db.connection(), &crypt_file).await;
        let healed_project = get_project_of_evaluation(&ctx, healed)
            .await
            .unwrap()
            .unwrap();
        let other_project = get_project_of_evaluation(&ctx, other)
            .await
            .unwrap()
            .unwrap();
        let fingerprint = CheckedEvalCacheFingerprint::parse(FINGERPRINT).unwrap();
        let nar_storage = &ctx.storage.nar_storage;
        let mut segments = Vec::new();
        for project in [healed_project, other_project] {
            let key = eval_cache_segment_key(cache, project, &fingerprint, uuid::Uuid::now_v7());
            nar_storage.put_eval_cache(&key, vec![0; 4]).await.unwrap();
            segments.push(key);
        }

        assert!(
            heal_corrupt_eval_cache(&ctx, healed, FINGERPRINT)
                .await
                .unwrap()
        );

        let row_of = |project: ProjectId| {
            let db = db.connection();
            async move {
                EEvalCacheStore::find()
                    .filter(CEvalCacheStore::Project.eq(project))
                    .one(&db)
                    .await
                    .unwrap()
                    .expect("the row stays")
            }
        };
        assert!(row_of(healed_project).await.purged_at.is_some());
        assert_eq!(
            nar_storage.get_eval_cache(&segments[0]).await.unwrap(),
            None
        );
        let untouched = row_of(other_project).await;
        assert_eq!((untouched.purged_at, untouched.size_bytes), (None, 1));
        assert!(
            nar_storage
                .get_eval_cache(&segments[1])
                .await
                .unwrap()
                .is_some()
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn a_corrupt_cache_that_was_never_shared_requeues_the_evaluation() {
        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        let (_secret, crypt_file) = secret_file();
        let ctx = ctx_with_crypt_file(db.connection(), &crypt_file).await;

        assert!(
            heal_corrupt_eval_cache(&ctx, evaluation, FINGERPRINT)
                .await
                .unwrap()
        );
        db.finish().await;
    }

    #[test]
    fn every_status_write_declares_its_transition() {
        let violations = gradient_db::sql::status_write::violations();
        assert!(violations.is_empty(), "{}", violations.join("\n"));
    }
}
