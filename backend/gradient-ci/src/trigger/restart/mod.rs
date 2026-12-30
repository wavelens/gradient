/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod entry_points;

use super::TriggerError;
use super::input_update::copy_settings_to_retry;
use super::new_evaluation::{
    active_evaluation_conflict, ensure_no_active_evaluation, link_to_previous,
};
use gradient_db::evaluation_channel_pins::copy_channel_pins;
use gradient_db::evaluations::flake_input_overrides::copy_evaluation_input_overrides;
use gradient_db::evaluations::sbom::{
    read_evaluation_entry_point_ids, start_sbom_evaluation_for_user,
};
use gradient_db::status::count_evaluation_errors;
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus, RunOptions};
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait,
    IntoActiveModel, QueryFilter, TransactionTrait,
};

/// Retries don't rerun the walk for evaluations that finished the walk without error messages.
/// These retries copy entry points and inherit their names from the previous evaluation. Those
/// entry points serve as starting points for graph repair. Other retries start in Queued and
/// evaluate from scratch. Partial entry points remain in the previous evaluation.
/// Callers pick the ID of the new evaluation and hold that evaluation until graph repair for the
/// retry is complete. Without that hold, inherited builds still need a requeue. The scheduler can
/// then close the new evaluation as Failed.
pub async fn trigger_evaluation_retry<C>(
    db: &C,
    task: &MTask,
    prev_eval: &MEvaluation,
    started_by: UserId,
    new_eval_id: EvaluationId,
    exec: &ExecArgs,
) -> Result<MEvaluation, TriggerError>
where
    C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
{
    if prev_eval.kind == EvaluationKind::Sbom {
        return retry_sbom_evaluation(db, prev_eval, started_by).await;
    }

    let runs_beside_others = prev_eval.concurrent && prev_eval.kind != EvaluationKind::InputUpdate;
    if !runs_beside_others {
        ensure_no_active_evaluation(db, task.id, &prev_eval.branch).await?;
    }

    let retry_must_walk_again = !previous_evaluation_entry_points_are_complete(prev_eval)
        || count_evaluation_errors(db, prev_eval.id).await? > 0;
    let retry_walks_after_input_update =
        retry_must_walk_again && prev_eval.kind == EvaluationKind::InputUpdate;
    let entry_points_from_previous_evaluation = if retry_must_walk_again {
        Vec::new()
    } else {
        EEntryPoint::find()
            .filter(CEntryPoint::Evaluation.eq(prev_eval.id))
            .all(db)
            .await?
    };

    let now = gradient_types::now();
    let initial_status = if retry_must_walk_again {
        EvaluationStatus::Queued
    } else if prev_eval.only_evaluate {
        EvaluationStatus::Completed
    } else {
        restart_initial_status(db, &entry_points_from_previous_evaluation).await?
    };

    let aevaluation = MEvaluation {
        id: new_eval_id,
        task: Some(task.id),
        repository: prev_eval.repository.clone(),
        commit: prev_eval.commit,
        base_repository: prev_eval.base_repository.clone(),
        base_commit_hash: prev_eval.base_commit_hash.clone(),
        wildcard: prev_eval.wildcard.clone(),
        branch: prev_eval.branch.clone(),
        status: initial_status,
        kind: match retry_walks_after_input_update {
            true => EvaluationKind::InputUpdate,
            false => EvaluationKind::Retry,
        },
        concurrent: runs_beside_others || retry_walks_after_input_update,
        parent_exec_job: prev_eval.parent_exec_job,
        previous: Some(prev_eval.id),
        created_at: now,
        updated_at: now,
        flake_source: (!retry_must_walk_again)
            .then(|| prev_eval.flake_source.clone())
            .flatten(),
        only_evaluate: prev_eval.only_evaluate,
        allows_project_credentials_and_privileged_actions: prev_eval
            .allows_project_credentials_and_privileged_actions,
        is_from_fork_pull_request: prev_eval.is_from_fork_pull_request,
        pr_base_branch_name: prev_eval.pr_base_branch_name.clone(),
        skipped_attributes: prev_eval.skipped_attributes.clone(),
        original_created_at: prev_eval.original_created_at.or(Some(prev_eval.created_at)),
        started_by: Some(started_by),
        walk_mode: prev_eval.walk_mode,
        building_started_at: (!retry_must_walk_again).then_some(now),
        finished_at: (initial_status == EvaluationStatus::Completed).then_some(now),
        flake_generated: prev_eval.flake_generated,
        commit_was_branch_head: prev_eval.commit_was_branch_head,
        run_options: prev_eval
            .run_options
            .as_ref()
            .map(RunOptions::unwatched_copy),
        excluded_from_task_status: prev_eval.excluded_from_task_status,
        ..Default::default()
    }
    .into_active_model();

    let txn = db.begin().await?;
    let new_eval = aevaluation
        .insert(&txn)
        .await
        .map_err(active_evaluation_conflict)?;
    link_to_previous(&txn, &new_eval).await?;
    copy_channel_pins(&txn, prev_eval.id, new_eval_id).await?;
    if retry_walks_after_input_update {
        copy_settings_to_retry(&txn, prev_eval.id, new_eval_id).await?;
    }

    copy_evaluation_input_overrides(&txn, prev_eval.id, new_eval_id).await?;

    if !retry_must_walk_again {
        entry_points::copy_entry_points(
            &txn,
            &entry_points_from_previous_evaluation,
            new_eval_id,
            now,
        )
        .await?;
    }
    if has_exec_entry_points(&entry_points_from_previous_evaluation) {
        gradient_db::exec_jobs::create::for_evaluation(&txn, new_eval_id, exec).await?;
    }
    if initial_status == EvaluationStatus::Building {
        gradient_db::graph::reachability::inherit_names(&txn, prev_eval.id, new_eval_id).await?;
    }

    let mut atask: ATask = task.clone().into();
    atask.last_evaluation = Set(Some(new_eval_id));
    atask.update(&txn).await?;
    txn.commit().await?;

    Ok(new_eval)
}

async fn retry_sbom_evaluation<C>(
    db: &C,
    prev_eval: &MEvaluation,
    started_by: UserId,
) -> Result<MEvaluation, TriggerError>
where
    C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
{
    let source = prev_eval
        .previous
        .ok_or(TriggerError::BuildEvaluationMissing)?;
    let entry_points: Vec<EntryPointId> = read_evaluation_entry_point_ids(db, prev_eval.id)
        .await?
        .into_iter()
        .collect();
    let started_by = Some(UserOrApiKey::User(started_by));
    let retry = start_sbom_evaluation_for_user(db, source, &entry_points, started_by).await?;

    Ok(EEvaluation::find_by_id(retry)
        .one(db)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound(format!("evaluation {retry}")))?)
}

/// A missing shared build is pending because the new evaluation must build it.
async fn restart_initial_status<C: ConnectionTrait>(
    db: &C,
    prev_entry_points: &[MEntryPoint],
) -> Result<EvaluationStatus, TriggerError> {
    if has_exec_entry_points(prev_entry_points) {
        return Ok(EvaluationStatus::Building);
    }

    let derivation_ids: Vec<DerivationId> = prev_entry_points
        .iter()
        .map(|ep| ep.derivation)
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    if derivation_ids.is_empty() {
        return Ok(EvaluationStatus::Completed);
    }

    let shared_builds = EDerivationBuild::find()
        .filter(CDerivationBuild::Derivation.is_in(derivation_ids.clone()))
        .all(db)
        .await?;

    let all_cached = shared_builds.len() == derivation_ids.len()
        && shared_builds
            .iter()
            .all(|a| matches!(a.status, BuildStatus::Completed | BuildStatus::Substituted));

    Ok(if all_cached {
        EvaluationStatus::Completed
    } else {
        EvaluationStatus::Building
    })
}

fn has_exec_entry_points(entry_points: &[MEntryPoint]) -> bool {
    entry_points.iter().any(|ep| ep.exec.is_some())
}

fn previous_evaluation_entry_points_are_complete(prev_eval: &MEvaluation) -> bool {
    prev_eval.walk_finished()
        || (prev_eval.only_evaluate && prev_eval.status == EvaluationStatus::Completed)
}
