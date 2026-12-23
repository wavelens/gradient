/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::TriggerError;
use super::new_evaluation::{StartedBy, split_started_by};
use crate::apply::lock_task_row_for_trigger_apply;
use gradient_db::lookup::by_id;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_types::*;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel,
    QueryFilter, TransactionSession, TransactionTrait,
};

#[derive(Debug, PartialEq, Eq)]
pub enum InputUpdateOutcome {
    NotConfigured,
    AlreadyRunning,
    Started(Vec<EvaluationId>),
}

pub async fn maybe_trigger_input_update<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    task: &MTask,
    task_branch_key: &str,
    base_commit_hash: Vec<u8>,
    trigger: Option<TaskTriggerId>,
    started_by: Option<StartedBy>,
) -> Result<InputUpdateOutcome, TriggerError> {
    let Some(action) = ETaskAction::find()
        .filter(CTaskAction::Task.eq(task.id))
        .filter(CTaskAction::Active.eq(true))
        .filter(CTaskAction::ActionType.eq(ActionType::OpenPr))
        .one(db)
        .await?
    else {
        return Ok(InputUpdateOutcome::NotConfigured);
    };

    let Ok(ActionConfig::OpenPr { granularity, .. }) =
        serde_json::from_value::<ActionConfig>(action.config.clone())
    else {
        return Ok(InputUpdateOutcome::NotConfigured);
    };

    let overrides = ETaskFlakeInputOverride::find()
        .filter(CTaskFlakeInputOverride::Task.eq(task.id))
        .all(db)
        .await?;
    if overrides.iter().any(|o| o.url.is_some()) {
        return Ok(InputUpdateOutcome::NotConfigured);
    }

    let tracked: Vec<String> = overrides.into_iter().map(|o| o.input_name).collect();
    if tracked.is_empty() {
        return Ok(InputUpdateOutcome::NotConfigured);
    }

    if !can_start_flake_lock_update(db, task, task_branch_key, &base_commit_hash).await? {
        return Ok(InputUpdateOutcome::NotConfigured);
    }

    let transaction = db.begin().await?;
    let outcome = start_input_update(
        &transaction,
        task,
        &base_commit_hash,
        granularity,
        tracked,
        trigger,
        started_by,
    )
    .await?;
    transaction.commit().await?;
    Ok(outcome)
}

async fn start_input_update<C: ConnectionTrait>(
    db: &C,
    task: &MTask,
    base_commit_hash: &[u8],
    granularity: PrGranularity,
    tracked: Vec<String>,
    trigger: Option<TaskTriggerId>,
    started_by: Option<StartedBy>,
) -> Result<InputUpdateOutcome, TriggerError> {
    lock_task_row_for_trigger_apply(db, task.id).await?;

    let active_codes: Vec<i32> = EvaluationStatus::ACTIVE
        .iter()
        .copied()
        .map(i32::from)
        .collect();
    let already_running = EEvaluation::find()
        .filter(CEvaluation::Task.eq(task.id))
        .filter(CEvaluation::Kind.eq(EvaluationKind::InputUpdate))
        .filter(CEvaluation::Status.is_in(active_codes))
        .one(db)
        .await?;
    if already_running.is_some() {
        return Ok(InputUpdateOutcome::AlreadyRunning);
    }

    let base_commit: String = base_commit_hash
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    // Globs are expandable only worker-side against flake.lock. `PerInput` is collecting them into
    // one discovery eval with a per-input fan-out. `PerRun` is carrying them in the one eval.
    let (globs, literals): (Vec<String>, Vec<String>) = tracked
        .into_iter()
        .partition(|n| gradient_util::glob::is_pattern(n));

    let mut created = Vec::new();
    match granularity {
        PrGranularity::PerRun => {
            let mut all = literals;
            all.extend(globs);
            if !all.is_empty() {
                created.push(
                    create_input_update_eval(
                        db,
                        task,
                        base_commit,
                        all,
                        false,
                        trigger,
                        started_by,
                    )
                    .await?,
                );
            }
        }
        PrGranularity::PerInput => {
            for lit in literals {
                created.push(
                    create_input_update_eval(
                        db,
                        task,
                        base_commit.clone(),
                        vec![lit],
                        false,
                        trigger,
                        started_by,
                    )
                    .await?,
                );
            }
            if !globs.is_empty() {
                created.push(
                    create_input_update_eval(
                        db,
                        task,
                        base_commit,
                        globs,
                        true,
                        trigger,
                        started_by,
                    )
                    .await?,
                );
            }
        }
    }

    Ok(InputUpdateOutcome::Started(created))
}

async fn can_start_flake_lock_update<C: ConnectionTrait>(
    db: &C,
    task: &MTask,
    task_branch_key: &str,
    head_commit_hash: &[u8],
) -> Result<bool, DbErr> {
    let newest =
        gradient_db::evaluations::branch::newest_on_branch(db, task.id, task_branch_key).await?;
    if newest.as_ref().is_some_and(|newest| newest.flake_generated) {
        return Ok(false);
    }
    if !by_id::<EProject, _>(db, task.project)
        .await?
        .is_some_and(|project| project.enable_nix_channels)
    {
        return Ok(true);
    }
    let Some(newest) = newest.filter(|newest| newest.flake_source.is_some()) else {
        return Ok(false);
    };
    Ok(by_id::<ECommit, _>(db, newest.commit)
        .await?
        .is_some_and(|commit| commit.hash == head_commit_hash))
}

/// The commit is blank because the PR commit does not exist until the branch is force-pushed.
pub async fn create_input_update_eval<C: ConnectionTrait>(
    db: &C,
    task: &MTask,
    base_commit: String,
    target: Vec<String>,
    discover_only: bool,
    trigger: Option<TaskTriggerId>,
    started_by: Option<StartedBy>,
) -> Result<EvaluationId, TriggerError> {
    let now = gradient_types::now();
    let (started_by, started_by_api_key_id) = split_started_by(started_by);
    let commit = MCommit {
        id: CommitId::now_v7(),
        ..Default::default()
    }
    .into_active_model()
    .insert(db)
    .await?;

    let evaluation = MEvaluation {
        id: EvaluationId::now_v7(),
        task: Some(task.id),
        repository: task.repository.clone(),
        commit: commit.id,
        wildcard: task.wildcard.clone(),
        status: EvaluationStatus::Queued,
        kind: EvaluationKind::InputUpdate,
        concurrent: true,
        branch: gradient_types::branch_key::NO_BRANCH.to_owned(),
        excluded_from_task_status: true,
        trigger,
        started_by,
        started_by_api_key_id,
        only_evaluate: task.only_evaluate,
        allows_project_credentials_and_privileged_actions: true,
        created_at: now,
        updated_at: now,
        ..Default::default()
    }
    .into_active_model()
    .insert(db)
    .await?;

    MEvaluationInputUpdate {
        id: EvaluationInputUpdateId::now_v7(),
        evaluation: evaluation.id,
        base_commit,
        generator: "flake_lock".to_owned(),
        target_inputs: serde_json::json!(target),
        candidate_lock: None,
        bumped_inputs: None,
        discover_only,
        created_at: now,
        updated_at: now,
    }
    .into_active_model()
    .insert(db)
    .await?;

    Ok(evaluation.id)
}

pub(super) async fn copy_settings_to_retry<C: ConnectionTrait>(
    db: &C,
    previous: EvaluationId,
    retry: EvaluationId,
) -> Result<(), DbErr> {
    let Some(settings) = EEvaluationInputUpdate::find()
        .filter(CEvaluationInputUpdate::Evaluation.eq(previous))
        .one(db)
        .await?
    else {
        return Ok(());
    };

    let now = gradient_types::now();
    MEvaluationInputUpdate {
        id: EvaluationInputUpdateId::now_v7(),
        evaluation: retry,
        candidate_lock: None,
        bumped_inputs: None,
        created_at: now,
        updated_at: now,
        ..settings
    }
    .into_active_model()
    .insert(db)
    .await?;
    Ok(())
}

pub async fn fan_out_expansion<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    task: &MTask,
    base_commit: String,
    matched: Vec<String>,
    trigger: Option<TaskTriggerId>,
    started_by: Option<StartedBy>,
) -> Result<Vec<EvaluationId>, TriggerError> {
    let transaction = db.begin().await?;
    lock_task_row_for_trigger_apply(&transaction, task.id).await?;
    let active_codes: Vec<i32> = EvaluationStatus::ACTIVE
        .iter()
        .copied()
        .map(i32::from)
        .collect();
    let active = EEvaluation::find()
        .filter(CEvaluation::Task.eq(task.id))
        .filter(CEvaluation::Kind.eq(EvaluationKind::InputUpdate))
        .filter(CEvaluation::Status.is_in(active_codes))
        .all(&transaction)
        .await?;
    let active_ids: Vec<EvaluationId> = active.iter().map(|e| e.id).collect();
    let active_targets: std::collections::BTreeSet<String> = EEvaluationInputUpdate::find()
        .filter(CEvaluationInputUpdate::Evaluation.is_in(active_ids))
        .all(&transaction)
        .await?
        .into_iter()
        .filter(|s| !s.discover_only)
        .filter_map(|s| s.target_inputs.as_array().cloned())
        .flatten()
        .filter_map(|v| v.as_str().map(String::from))
        .collect();

    let mut created = Vec::new();
    for input in matched {
        if active_targets.contains(&input) {
            continue;
        }
        created.push(
            create_input_update_eval(
                &transaction,
                task,
                base_commit.clone(),
                vec![input],
                false,
                trigger,
                started_by,
            )
            .await?,
        );
    }
    transaction.commit().await?;

    Ok(created)
}
