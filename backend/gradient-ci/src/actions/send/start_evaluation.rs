/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::ActionError;
use crate::actions::ExecutorOk;
use crate::context::CiContext;
use crate::{EvaluationCodeTrust, PullRequestContext, trigger_evaluation};
use anyhow::{Context, Result, anyhow, bail};
use gradient_db::deliveries::pending::mark_delivered;
use gradient_db::evaluations::automatic_evaluations::{
    MAX_CONSECUTIVE_AUTO_STARTS, consecutive_auto_start_count_for_next_evaluation,
    write_evaluation_start_fields,
};
use gradient_db::lookup::by_id;
use gradient_db::projects::can_start_project_work;
use gradient_entity::evaluation::WalkMode;
use gradient_sources::HeadCommit;
use gradient_types::branch_key::NO_BRANCH;
use gradient_types::ids::PendingDeliveryId;
use gradient_types::triggers::TriggerConfig;
use gradient_types::{ETask, EvaluationId, ExecJobId, MEvaluation, MTask, TaskId};
use sea_orm::{ConnectionTrait, TransactionTrait};
use serde_json::Value as JsonValue;

pub(crate) async fn execute_start_evaluation(
    ctx: &CiContext,
    payload: &JsonValue,
    action_task: TaskId,
    target: TaskId,
    requesting_queue_id: Option<PendingDeliveryId>,
) -> Result<ExecutorOk> {
    let task = task_to_start(ctx, action_task, target).await?;
    if !task.active {
        return Ok(conflict_result("the task to start is paused"));
    }
    let auto_start_count = match source_evaluation_id(payload) {
        Some(source) => consecutive_auto_start_count_for_next_evaluation(&ctx.db.worker_db, source)
            .await
            .context("load the evaluation of the event")?,
        None => Some(1),
    };
    let Some(auto_start_count) = auto_start_count else {
        return Ok(conflict_result(&format!(
            "Other evaluations started {MAX_CONSECUTIVE_AUTO_STARTS} evaluations in a row. Start the next evaluation manually."
        )));
    };
    let branch = default_trigger_branch(ctx, target).await?;
    let (_, head) = gradient_sources::head_commit(&ctx.db, &task, branch.as_deref())
        .await
        .context("resolve the head commit of the task to start")?;
    let parent = parent_job_of(payload);

    let txn = ctx
        .db
        .worker_db
        .begin()
        .await
        .context("begin the evaluation start")?;
    if let Some(delivery) = requesting_queue_id
        && mark_delivered(&txn, &[delivery])
            .await
            .context("mark the evaluation start as delivered")?
            .is_empty()
    {
        txn.rollback()
            .await
            .context("roll back the evaluation start")?;
        return Ok(ExecutorOk {
            status_code: Some(200),
            response_body: Some(serde_json::json!({ "already_started": true }).to_string()),
        });
    }
    let evaluation = queue_evaluation(&txn, &task, head, auto_start_count, parent).await?;
    txn.commit().await.context("commit the evaluation start")?;

    ctx.db.record_evaluation_created(&evaluation).await;
    Ok(ExecutorOk {
        status_code: Some(200),
        response_body: Some(serde_json::json!({ "evaluation": evaluation.id }).to_string()),
    })
}

fn conflict_result(reason: &str) -> ExecutorOk {
    ExecutorOk {
        status_code: Some(409),
        response_body: Some(serde_json::json!({ "error": reason }).to_string()),
    }
}

async fn default_trigger_branch(ctx: &CiContext, task: TaskId) -> Result<Option<String>> {
    let trigger = gradient_db::triggers::default_of_task(&ctx.db.worker_db, task)
        .await
        .context("load the default trigger of the task to start")?;
    Ok(trigger
        .and_then(|trigger| TriggerConfig::parse_row(trigger.trigger_type, &trigger.config).ok())
        .and_then(|config| config.trigger_branch().map(str::to_owned)))
}

async fn task_to_start(ctx: &CiContext, action_task: TaskId, target: TaskId) -> Result<MTask> {
    let load = |id: TaskId| async move {
        by_id::<ETask, _>(&ctx.db.worker_db, id)
            .await
            .context("load task")?
            .ok_or(anyhow::Error::from(ActionError::TaskNotFound { id }))
    };
    let owner = load(action_task).await?;
    let task = load(target).await?;
    if task.project != owner.project {
        bail!("the task to start belongs to another project");
    }
    if !can_start_project_work(&ctx.db.worker_db, &ctx.db.config.trust, task.project).await? {
        bail!("nobody with an active account can start evaluations in this project");
    }
    Ok(task)
}

fn source_evaluation_id(payload: &JsonValue) -> Option<EvaluationId> {
    payload
        .get("evaluation_id")
        .or_else(|| payload.get("evaluation"))
        .and_then(JsonValue::as_str)
        .and_then(|evaluation| evaluation.parse().ok())
}

fn parent_job_of(payload: &JsonValue) -> Option<ExecJobId> {
    payload
        .get("job")
        .and_then(JsonValue::as_str)
        .and_then(|job| job.parse().ok())
}

pub(crate) async fn queue_evaluation<C: ConnectionTrait>(
    db: &C,
    task: &MTask,
    head: HeadCommit,
    auto_start_count: i16,
    parent: Option<ExecJobId>,
) -> Result<MEvaluation> {
    let evaluation = trigger_evaluation(
        db,
        task,
        head.hash,
        Some(head.message),
        Some(head.author_name),
        None,
        true,
        NO_BRANCH.to_owned(),
        None,
        None,
        None,
        None,
        WalkMode::default(),
        true,
        &EvaluationCodeTrust::CodeWithProjectCredentials,
        PullRequestContext::default(),
    )
    .await
    .map_err(|e| anyhow!("queue the evaluation: {e}"))?;

    write_evaluation_start_fields(db, evaluation.id, auto_start_count, parent)
        .await
        .context("record what started the evaluation")?;
    Ok(evaluation)
}
