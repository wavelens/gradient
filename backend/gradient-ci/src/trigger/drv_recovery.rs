/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::TriggerError;
use super::flake_snapshot::copy_evaluation_input_overrides;
use super::new_evaluation::{copy_channel_pins, link_to_previous};
use crate::abort::{AbortKind, abort_evaluation_without_report};
use gradient_db::status::{
    EvaluationAbortReasonWithUserIdAndReplacementId, stamp_superseded_by_on_aborted_evaluations,
};
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus, RunOptions};
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::{ActiveModelTrait, ConnectionTrait, IntoActiveModel};

/// Only evaluation is emitting a `.drv`, and the daemon-free server cannot reproduce one.
/// Re-evaluating the same commit is re-materialising the `.drv` in the worker store for re-upload.
///
/// `EvaluationKind::DrvRecovery` is making the recovery one-shot. A `.drv` that a cold re-eval
/// cannot persist is no transient miss, and re-triggering would loop.
pub async fn trigger_drv_recovery<C: ConnectionTrait>(
    db: &C,
    task: &MTask,
    stuck: &MEvaluation,
) -> Result<MEvaluation, TriggerError> {
    // The single-active-per-branch unique index is rejecting a second active row. The stuck
    // evaluation must leave the active set before the insert.
    abort_evaluation_without_report(
        db,
        stuck.id,
        AbortKind::Soft,
        EvaluationAbortReasonWithUserIdAndReplacementId::superseded(None),
    )
    .await?;

    let now = gradient_types::now();
    let new_eval_id = EvaluationId::now_v7();
    let aevaluation = MEvaluation {
        id: new_eval_id,
        task: Some(task.id),
        repository: stuck.repository.clone(),
        commit: stuck.commit,
        base_repository: stuck.base_repository.clone(),
        base_commit_hash: stuck.base_commit_hash.clone(),
        wildcard: stuck.wildcard.clone(),
        branch: stuck.branch.clone(),
        concurrent: stuck.concurrent,
        status: EvaluationStatus::Queued,
        previous: Some(stuck.id),
        kind: EvaluationKind::DrvRecovery,
        created_at: now,
        updated_at: now,
        flake_source: stuck.flake_source.clone(),
        only_evaluate: stuck.only_evaluate,
        allows_project_credentials_and_privileged_actions: stuck
            .allows_project_credentials_and_privileged_actions,
        is_from_fork_pull_request: stuck.is_from_fork_pull_request,
        flake_generated: stuck.flake_generated,
        commit_was_branch_head: stuck.commit_was_branch_head,
        excluded_from_task_status: stuck.excluded_from_task_status,
        gitlab_pipeline_id: stuck.gitlab_pipeline_id,
        run_options: stuck.run_options.as_ref().map(RunOptions::unwatched_copy),
        ..Default::default()
    }
    .into_active_model();

    let new_eval = aevaluation.insert(db).await?;
    link_to_previous(db, &new_eval).await?;
    copy_channel_pins(db, stuck.id, new_eval_id).await?;
    stamp_superseded_by_on_aborted_evaluations(db, &[stuck.id], new_eval.id).await?;

    copy_evaluation_input_overrides(db, stuck.id, new_eval_id).await?;

    let mut atask: ATask = task.clone().into();
    atask.last_evaluation = Set(Some(new_eval_id));
    atask.update(db).await?;

    Ok(new_eval)
}
