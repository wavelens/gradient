/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::TriggerError;
use super::new_evaluation::link_to_previous;
use crate::abort::{AbortKind, abort_evaluation_without_report};
use gradient_db::evaluation_channel_pins::copy_channel_pins;
use gradient_db::evaluations::flake_input_overrides::copy_evaluation_input_overrides;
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
        status: EvaluationStatus::Queued,
        kind: EvaluationKind::DrvRecovery,
        cache_status: Default::default(),
        previous: Some(stuck.id),
        next: None,
        created_at: now,
        updated_at: now,
        waiting_reason: None,
        fetch_started_at: None,
        eval_flake_started_at: None,
        eval_drv_started_at: None,
        building_started_at: None,
        finished_at: None,
        graph_version: 0,
        run_options: stuck.run_options.as_ref().map(RunOptions::unwatched_copy),
        abort_reason: None,
        aborted_by: None,
        aborted_by_api_key_id: None,
        superseded_by: None,
        ..stuck.clone()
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
