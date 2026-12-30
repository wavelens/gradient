/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::refusal::EvaluationRefusal;
use crate::access::{Caller, ProjectItemAccessRequirement};
use crate::authorization::{MaybeApiKey, MaybeUser};
use crate::error::{WebError, WebResult, require_superuser};
use crate::extractors::{JsonBody, Path};
use crate::helpers::ok_json;
use crate::lookup::require;
use crate::permissions::Permission;
use anyhow::Context;
use axum::extract::State;
use axum::{Extension, Json};
use gradient_core::ServerState;
use gradient_db::lookup::by_id;
use gradient_db::status::{EvaluationAborter, publish_evaluation_status};
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_types::*;
use std::sync::Arc;

use super::EvalAccessContext;
use super::types::{EvaluationAction, MakeEvaluationRequest};

#[utoipa::path(
    post,
    path = "/evals/{evaluation}",
    operation_id = "postEvaluation",
    tag = "evals",
    summary = "Evaluation action",
    description = "Run actions on an evaluation. `\"abort\"` can cancel all in-progress and queued builds and exec jobs. Exec jobs in a phase that starts with `gradient-phase --abort finish` continue to run until that phase ends. With `\"force_abort\"`, those jobs stop immediately as well. Callers need the `triggerEvaluation` permission on the project, or superuser access. The endpoint can return 409 if the evaluation already finished. Callers can still use `\"force_abort\"` after an abort, because exec jobs can continue running until the end of the current phase.",
    params(("evaluation" = EvaluationId, Path)),
    request_body = MakeEvaluationRequest,
    responses((status = OK, description = "Success", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_evaluation(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<gradient_scheduler::Scheduler>>,
    Path(evaluation_id): Path<EvaluationId>,
    JsonBody(body): JsonBody<MakeEvaluationRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let ctx = EvalAccessContext::load(
        &state.web_db,
        evaluation_id,
        Caller::from_user_and_api_key(&user, api_key.as_ref()),
        api_key.as_ref(),
        ProjectItemAccessRequirement::CanAbortRunningWork,
    )
    .await?;
    let status = ctx.evaluation.status;
    let may_have_running_exec_jobs =
        status == EvaluationStatus::Aborted && matches!(body.method, EvaluationAction::ForceAbort);
    if !status.is_active() && !may_have_running_exec_jobs {
        return Err(EvaluationRefusal::EvaluationAlreadyFinished.into());
    }
    let aborter = match (&user, api_key.as_ref()) {
        (Some(user), _) => Some(EvaluationAborter::User(user.id)),
        (None, Some(key)) => key.project_or_cache_key_id.map(EvaluationAborter::ApiKey),
        (None, None) => None,
    };

    match body.method {
        EvaluationAction::Abort => scheduler.abort_evaluation(ctx.evaluation, aborter).await,
        EvaluationAction::ForceAbort => {
            scheduler
                .force_abort_evaluation(ctx.evaluation, aborter)
                .await?
        }
    }

    Ok(ok_json("Success".to_string()))
}

#[utoipa::path(
    post,
    path = "/evals/{evaluation}/retry",
    operation_id = "retryEvaluation",
    tag = "evals",
    summary = "Retry evaluation",
    description = "Start a new evaluation for the same commit. The new evaluation can reuse the entry points from the completed evaluation without extra fetching or evaluation. Retries evaluate the flake again from the start if the previous evaluation stopped early or ended with error messages. Put the UUID in `message`. Completed evaluations stay immutable. Status, duration and logs stay unchanged. Set `retry_of` to the completed evaluation.\n\nThe new evaluation can requeue every build from the completed evaluation that failed, timed out, was canceled, or failed because of dependencies. Reproducible builder failures go back in the queue too, regardless of the `retry_failed_builds` value on the task. Reuse every build that already succeeded.\n\nTriggers don't run. Store the caller as `triggered_by`. The caller must have `triggerEvaluation` permission on the project. Return 409 during an active run of the evaluation or of another evaluation on its task.",
    params(("evaluation" = EvaluationId, Path)),
    responses((status = OK, description = "UUID of the new evaluation", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_evaluation_retry(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(evaluation_id): Path<EvaluationId>,
) -> WebResult<Json<BaseResponse<String>>> {
    let ctx = EvalAccessContext::load(
        &state.web_db,
        evaluation_id,
        Caller::User(&user),
        api_key.as_ref(),
        ProjectItemAccessRequirement::IncludesPermission(Permission::TriggerEvaluation),
    )
    .await?;

    if !EvaluationStatus::TERMINAL.contains(&ctx.evaluation.status) {
        return Err(EvaluationRefusal::StillRunning.into());
    }

    let task = match ctx.evaluation.task {
        Some(task) => by_id::<ETask, _>(&state.web_db, task).await?,
        None => None,
    }
    .ok_or(EvaluationRefusal::WithoutTask)?;

    let retry_evaluation_id = EvaluationId::now_v7();
    let _retry_evaluation_hold = state.db().hold_evaluation(retry_evaluation_id).await?;
    let retried = gradient_ci::trigger_evaluation_retry(
        &state.web_db,
        &task,
        &ctx.evaluation,
        user.id,
        retry_evaluation_id,
        &state.config.exec,
    )
    .await
    .map_err(|e| match e {
        gradient_ci::TriggerError::AlreadyInProgress => {
            WebError::from(EvaluationRefusal::TaskAlreadyEvaluating)
        }
        gradient_ci::TriggerError::BuildEvaluationMissing => {
            WebError::from(EvaluationRefusal::BuildEvaluationDeleted)
        }
        gradient_ci::TriggerError::Db(db_err) => WebError::from(db_err),
    })?;
    if retried.kind == EvaluationKind::Sbom {
        publish_evaluation_status(&state.web_db, &state.db().events, &retried, retried.status)
            .await;
    } else if retried.status == EvaluationStatus::Building {
        state
            .graph
            .transition(gradient_graph::Transition::Repair {
                scope: gradient_db::graph::repair::RepairScope::Retry(retried.id),
            })
            .await
            .context("the retry did not reach the graph")?;
    }

    Ok(ok_json(retried.id.to_string()))
}

#[utoipa::path(
    post,
    path = "/evals/{evaluation}/prioritize",
    operation_id = "prioritizeEvaluation",
    tag = "evals",
    summary = "Prioritize evaluation",
    description = "Hands out every build of an active evaluation, including builds it has not resolved yet, ahead of unprioritized work. Requires a superuser (`403` with `code: \"superuser_required\"` otherwise). A finished evaluation is left unchanged; a failed or aborted one loses its priority.",
    params(("evaluation" = EvaluationId, Path)),
    responses((status = OK, description = "Success", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_evaluation_prioritize(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(scheduler): Extension<Arc<gradient_scheduler::Scheduler>>,
    Path(evaluation_id): Path<EvaluationId>,
) -> WebResult<Json<BaseResponse<String>>> {
    require_superuser(&user, Permission::WriteSuperuser)?;
    let evaluation = require::<EEvaluation>(&state.web_db, evaluation_id).await?;

    scheduler
        .prioritize_evaluation(evaluation.id)
        .await
        .context("prioritize the evaluation")?;

    Ok(ok_json("Success".to_string()))
}
