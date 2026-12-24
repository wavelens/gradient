/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::refusal::TaskRefusal;
use super::triggers::{FireOutcome, FireRequest, apply_now, load_branch_head};
use super::{
    BuildStatusCounts, EntryPointSummary, EvaluationSummary, EvaluationTriggerSummary,
    FailedAttributeSummary, PaginatedEntryPoints, QueueSummary, TaskDetailsResponse,
};
use crate::access::{
    Caller, ProjectItemAccessRequirement, ProjectItemLocation, caller_project_mask,
    can_access_project_resource,
};
use crate::api_spec::{Binary, TaskPath};
use crate::audit::Audit;
use crate::authorization::{MaybeApiKey, MaybeUser, Principal};
use crate::endpoints::build_requests::dispatch::parent_job;
use crate::endpoints::evals::types::{
    load_aborted_by_names, load_started_by_keys,
    new_evaluation_abort_replacement_retry_phase_starts_and_expected_duration,
};
use crate::endpoints::evals::{live_progress, live_progress_status};
use crate::endpoints::tasks::build_task_details_response_from_task_row_queue_summary_last_evaluations_triggers_and_caller_permission_mask;
use crate::endpoints::{archive_headers, build_product_headers, reader_to_stream_body};
use crate::error::{WebError, WebResult};
use crate::extractors::{Path, Query};
use crate::helpers::{CreatedEntityResponse, OptionExt, ok_json};
use crate::lookup::require;
use crate::refusal::SharedRefusal;
use crate::resource::Resource;
use crate::scope::{Readable, Requires, RequiresOrApiKey, TaskScope, UserOrApiKey, can};
use crate::store_paths::original_text;
use anyhow::Context;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::CONTENT_LENGTH;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use gradient_ci::StartedBy;
use gradient_core::{InstanceMemory, ServerState};
use gradient_db::evaluations::TaskEvaluationFilter;
use gradient_db::evaluations::automatic_evaluations::{
    MAX_CONSECUTIVE_AUTO_STARTS, consecutive_auto_start_count_for_next_evaluation,
    write_evaluation_start_fields,
};
use gradient_db::evaluations::requested_commit_evaluations::{
    MAX_ACTIVE_COMMIT_RUNS_PER_TASK, count_unfinished_requested_commit_evaluations,
    find_unfinished_evaluation_for_same_wildcard_walk_mode,
};
use gradient_db::lookup::{by_id, by_ids, get_any_task_by_name};
use gradient_db::task_board::dep_counts::FailedDependency;
use gradient_db::{DbContext, WebDb};
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::{EvaluationStatus, WalkMode};
use gradient_entity::evaluation_message::MessageLevel;
use gradient_scheduler::Scheduler;
use gradient_sources::get_commit_info;
use gradient_storage::NarStore;
use gradient_storage::nar_extract::{ContentReader, ExtractError, read_path_as_stream};
use gradient_types::branch_key;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::input::{hex_to_vec, vec_to_hex};
use gradient_types::*;
use sea_orm::{ConnectionTrait, Iterable, TransactionTrait};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

#[derive(Deserialize, Default, utoipa::ToSchema)]
pub struct EvaluateRequest {
    pub commit: Option<String>,
    pub attr: Option<String>,
    pub walk: Option<WalkMode>,
}

pub(super) async fn evaluations_to_summaries(
    web_db: &WebDb,
    memory: &InstanceMemory,
    evaluations: Vec<MEvaluation>,
) -> Result<Vec<EvaluationSummary>, WebError> {
    if evaluations.is_empty() {
        return Ok(Vec::new());
    }

    let db = web_db;
    let eval_ids: Vec<EvaluationId> = evaluations.iter().map(|e| e.id).collect();

    let trigger_ids: Vec<TaskTriggerId> = evaluations.iter().filter_map(|e| e.trigger).collect();
    let triggers: HashMap<TaskTriggerId, TriggerType> = by_ids::<ETaskTrigger, _>(db, &trigger_ids)
        .await?
        .into_iter()
        .map(|(id, t)| (id, t.trigger_type))
        .collect();

    let commit_ids: Vec<CommitId> = evaluations.iter().map(|e| e.commit).collect();
    let commits: HashMap<CommitId, MCommit> = by_ids::<ECommit, _>(db, &commit_ids).await?;

    let user_ids: Vec<UserId> = evaluations.iter().filter_map(|e| e.started_by).collect();
    let user_names: HashMap<UserId, String> = by_ids::<EUser, _>(db, &user_ids)
        .await?
        .into_iter()
        .map(|(id, u)| (id, u.name))
        .collect();
    let mut started_by_keys = load_started_by_keys(db, &evaluations).await?;
    let mut aborted_by_names = load_aborted_by_names(db, &evaluations).await?;

    let status_counts = gradient_db::task_board::cached_build_status_counts(
        db,
        &memory.build_status_counts,
        &evaluations
            .iter()
            .map(|evaluation| (evaluation.id, evaluation.graph_version))
            .collect::<Vec<_>>(),
    )
    .await?;
    let message_counts = gradient_db::task_board::evaluation_message_counts(db, &eval_ids).await?;
    let eval_jobs =
        gradient_db::scheduling::assignment_record::latest_eval_jobs(db, &eval_ids).await?;
    let eval_job_ids: Vec<DispatchedJobId> = eval_jobs.values().copied().collect();
    let clusters =
        gradient_db::scheduling::cluster::clusters_of_assignments(db, &eval_job_ids).await?;
    let with_qos = gradient_db::scheduling::priority::evaluations_with_qos(db, &eval_ids).await?;
    let expected_thunks = match evaluations
        .iter()
        .find(|e| live_progress_status(e.status))
        .and_then(|e| e.task)
    {
        Some(task) => gradient_db::evaluations::expected_thunks::expected_thunks(db, task).await?,
        None => None,
    };

    let mut expected_durations: HashMap<(TaskId, String), Option<u64>> = HashMap::new();
    for evaluation in evaluations.iter().filter(|e| e.status.is_active()) {
        let Some(task) = evaluation.task else {
            continue;
        };
        let key = (task, evaluation.branch.clone());
        if expected_durations.contains_key(&key) {
            continue;
        }
        let median = gradient_db::evaluations::expected_duration::get_median_duration_ms_of_last_ten_completed_evaluations_for_task_on_branch_excluding_retries(
            db,
            task,
            &evaluation.branch,
        )
        .await?;
        expected_durations.insert(key, median);
    }

    let mut out = Vec::with_capacity(evaluations.len());
    for evaluation in evaluations {
        let commit = commits.get(&evaluation.commit);
        let commit_hash = commit.map(|c| vec_to_hex(&c.hash)).unwrap_or_default();
        let commit_message = commit.and_then(|c| first_line_truncated(&c.message, 100));

        let mut builds = BuildStatusCounts::default();
        if let Some(per_status) = status_counts.get(&evaluation.id) {
            for (status, n) in per_status {
                builds.add(*status, *n);
            }
        }

        let msgs = message_counts.get(&evaluation.id);
        let errors = msgs
            .and_then(|m| m.get(&MessageLevel::Error))
            .copied()
            .unwrap_or(0);
        let warnings = msgs
            .and_then(|m| m.get(&MessageLevel::Warning))
            .copied()
            .unwrap_or(0);

        let trigger = evaluation.trigger.and_then(|tid| {
            triggers
                .get(&tid)
                .map(|&tt| EvaluationTriggerSummary::new(tid, tt))
        });
        let triggered_by = evaluation
            .started_by
            .and_then(|uid| user_names.get(&uid).cloned());

        let pr_number = evaluation
            .source_comment
            .as_ref()
            .and_then(|v| v.get("pr_number"))
            .or_else(|| {
                evaluation
                    .waiting_reason
                    .as_ref()
                    .and_then(|v| v.get("pr_number"))
            })
            .and_then(|n| n.as_u64());

        let history = new_evaluation_abort_replacement_retry_phase_starts_and_expected_duration(
            &evaluation,
            aborted_by_names.remove(&evaluation.id),
            evaluation.task.and_then(|task| {
                expected_durations
                    .get(&(task, evaluation.branch.clone()))
                    .copied()
                    .flatten()
            }),
        );

        out.push(EvaluationSummary {
            id: evaluation.id,
            commit: commit_hash,
            commit_message,
            status: evaluation.status,
            wildcard: evaluation.wildcard.clone(),
            trigger,
            triggered_by,
            started_by_key: started_by_keys.remove(&evaluation.id),
            pr_number,
            total_builds: builds.total(),
            builds,
            errors,
            warnings,
            dispatched_job: eval_jobs.get(&evaluation.id).copied(),
            cluster_job: eval_jobs
                .get(&evaluation.id)
                .and_then(|job| clusters.get(job))
                .copied(),
            prioritized: with_qos.contains(&evaluation.id),
            only_evaluate: evaluation.only_evaluate,
            created_at: evaluation.created_at,
            started_at: evaluation.started_at(),
            finished_at: evaluation.finished_at,
            updated_at: evaluation.updated_at,
            progress: live_progress(
                &memory.eval_progress,
                evaluation.id,
                evaluation.status,
                Instant::now(),
            ),
            expected_thunks: expected_thunks.filter(|_| live_progress_status(evaluation.status)),
            waiting_reason: WaitingReason::from_status_and_json_if_waiting(
                evaluation.status,
                evaluation.waiting_reason.as_ref(),
            ),
            history,
        });
    }
    Ok(out)
}

fn first_line_truncated(s: &str, max: usize) -> Option<String> {
    let line = s.lines().find(|l| !l.trim().is_empty())?.trim();
    Some(line.chars().take(max).collect())
}

#[utoipa::path(
    post,
    path = "/tasks/{project}/{task}/evaluate",
    operation_id = "triggerEvaluation",
    tag = "tasks",
    summary = "Trigger evaluation",
    description = "Start an evaluation on the branch for the default trigger of the task. The fields in the response give the evaluation UUID in `message.id`, the task as `project/task` in `message.name`, and the evaluation page in `message.url`. The caller can track the run through `GET /evals/{id}` or the `GET /evals/{id}/live` stream. This run counts as manual. It does not record the default trigger and does not change the `last_fired_at` of that trigger. Outcomes for running evaluations follow the concurrency policy of the task.\nA `commit` instead evaluates that commit alongside the task's own runs.\n`POST /evals/{evaluation}/retry` re-runs the failed builds of a finished\nevaluation.\n\nEvaluations that a job token starts count as automatic starts. Automatic starts can run up to 10 times in a row. Requests for a commit return an incomplete evaluation with the same commit, wildcard and walk mode when any incomplete evaluations match. Tasks can have up to 50 incomplete evaluations of requested commits.\n\nThe endpoint can return `400` with `code: \"repository_unreachable\"` if it cannot fetch the repository. The causes can be DNS failure, authentication failure, an unreachable host or an invalid URL. The message can give a fixed hint. The server logs record the underlying git error.",
    params(TaskPath),
    request_body = Option<EvaluateRequest>,
    responses((status = OK, description = "Evaluation started", body = CreatedEntityResponse), WebError)
)]
pub async fn post_task_evaluate(
    TaskScope {
        project,
        task,
        user,
        db,
        ..
    }: TaskScope<RequiresOrApiKey<can::TriggerEvaluation>>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    principal: Option<Extension<Principal>>,
    body: Option<Json<Option<EvaluateRequest>>>,
) -> WebResult<Json<BaseResponse<CreatedEntityResponse>>> {
    let body = body.and_then(|Json(b)| b).unwrap_or_default();
    let attr = parse_evaluate_attr(body.attr.as_deref())?;
    let walk_mode = body.walk.unwrap_or_default();
    let started_by = match user {
        UserOrApiKey::User(user) => StartedBy::User(user.id),
        UserOrApiKey::ApiKey(key) => StartedBy::ApiKey(key),
    };

    let auto_start_count = match parent_job(principal) {
        Some(job) => next_auto_start_count(&db.web_db, job).await?,
        None => 0,
    };
    let frontend_url = db.config.server.frontend_url.clone();
    let task_name = task.name.clone();
    let evaluation = db
        .shutdown
        .clone()
        .spawn(async move {
            match body.commit.as_deref() {
                Some(commit) => {
                    evaluate_commit(
                        &db,
                        &task,
                        started_by,
                        commit,
                        attr,
                        walk_mode,
                        auto_start_count,
                    )
                    .await
                }
                None => {
                    let request = FireRequest {
                        started_by: Some(started_by),
                        walk_mode,
                        wildcard_override: attr,
                        counts_as_trigger_run: false,
                    };
                    evaluate_default_trigger(&db, &scheduler, &task, request, auto_start_count)
                        .await
                }
            }
        })
        .await
        .context("start the evaluation")??;

    Ok(ok_json(build_created_evaluation_response(
        &frontend_url,
        &project.name,
        &task_name,
        evaluation,
    )))
}

fn build_created_evaluation_response(
    frontend_url: &str,
    project: &str,
    task: &str,
    evaluation: EvaluationId,
) -> CreatedEntityResponse {
    CreatedEntityResponse::new(
        evaluation,
        format!("{project}/{task}"),
        frontend_page_urls::evaluation(frontend_url, project, evaluation),
    )
}

fn parse_evaluate_attr(attr: Option<&str>) -> WebResult<Option<String>> {
    attr.map(|a| {
        a.parse::<Wildcard>().map(|w| w.to_string()).map_err(|e| {
            TaskRefusal::InvalidAttr {
                reason: e.to_string(),
            }
            .into()
        })
    })
    .transpose()
}

async fn next_auto_start_count(db: &WebDb, job: ExecJobId) -> WebResult<i16> {
    let Some(job) = by_id::<EExecJob, _>(db, job).await? else {
        return Ok(1);
    };
    consecutive_auto_start_count_for_next_evaluation(db, job.evaluation)
        .await?
        .ok_or_else(|| {
            TaskRefusal::TooManyEvaluationsInRow {
                maximum: MAX_CONSECUTIVE_AUTO_STARTS,
            }
            .into()
        })
}

async fn evaluate_default_trigger(
    db: &DbContext,
    scheduler: &Scheduler,
    task: &MTask,
    request: FireRequest,
    auto_start_count: i16,
) -> WebResult<EvaluationId> {
    let trigger = gradient_db::triggers::default_of_task(&db.web_db, task.id)
        .await?
        .context("the task has no default trigger")?;

    let (branch, head) = load_branch_head(db, task, &trigger).await?;
    if request.wildcard_override.is_none()
        && let Err(error) = gradient_ci::trigger::maybe_trigger_input_update(
            &db.web_db,
            task,
            &branch,
            head.hash.clone(),
            None,
            request.started_by,
        )
        .await
    {
        tracing::warn!(%error, task_id = %task.id, "manual input_update trigger failed");
    }

    match apply_now(db, scheduler, task, &trigger, (branch, head), request).await? {
        FireOutcome::Created { evaluation_id } => {
            if auto_start_count > 0 {
                write_evaluation_start_fields(&db.web_db, evaluation_id, auto_start_count, None)
                    .await?;
            }
            Ok(evaluation_id)
        }
        _ => Err(TaskRefusal::EvaluationInProgress.into()),
    }
}

async fn refuse_at_unfinished_evaluation_limit<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> WebResult<()> {
    if count_unfinished_requested_commit_evaluations(db, task).await?
        >= MAX_ACTIVE_COMMIT_RUNS_PER_TASK
    {
        return Err(TaskRefusal::TooManyUnfinishedEvaluations {
            maximum: MAX_ACTIVE_COMMIT_RUNS_PER_TASK,
        }
        .into());
    }
    Ok(())
}

// A pinned run is an out-of-band request, typically from a deployment tool. Marking it
// concurrent is keeping it from queueing behind or aborting the task's own CI run.
async fn evaluate_commit(
    db: &DbContext,
    task: &MTask,
    started_by: StartedBy,
    commit: &str,
    attr: Option<String>,
    walk_mode: WalkMode,
    auto_start_count: i16,
) -> WebResult<EvaluationId> {
    let commit_hash = hex_to_vec(commit)
        .ok()
        .filter(|h| h.len() == COMMIT_HASH_BYTES)
        .ok_or(TaskRefusal::InvalidCommitHash)?;

    let (message, author_name) = match gradient_db::commits::read_stored_commit(
        &db.web_db,
        task.project,
        &commit_hash,
    )
    .await?
    {
        Some(stored) => (stored.message, stored.author_name),
        None => {
            refuse_at_unfinished_evaluation_limit(&db.web_db, task.id).await?;
            let fetched = get_commit_info(db, task, &commit_hash).await.map_err(|e| {
                tracing::warn!(task_id = %task.id, error = %e, "rejecting evaluation because fetching the requested commit failed");
                TaskRefusal::CommitLookupFailed
            })?;
            (fetched.message, fetched.author_name)
        }
    };

    let transaction = db.web_db.begin().await?;
    let task = gradient_ci::lock_task_row_for_trigger_apply(&transaction, task.id)
        .await?
        .or_not_found(Resource::Task)?;
    let unfinished = find_unfinished_evaluation_for_same_wildcard_walk_mode(
        &transaction,
        task.id,
        &commit_hash,
        attr.as_deref().unwrap_or(&task.wildcard),
        walk_mode,
    )
    .await?;
    if let Some(unfinished) = unfinished {
        return Ok(unfinished.id);
    }
    refuse_at_unfinished_evaluation_limit(&transaction, task.id).await?;

    let eval = gradient_ci::trigger_evaluation(
        &transaction,
        &task,
        commit_hash,
        Some(message),
        Some(author_name),
        None,
        true,
        branch_key::NO_BRANCH.to_owned(),
        None,
        attr,
        None,
        Some(started_by),
        walk_mode,
        false,
        &gradient_ci::EvaluationCodeTrust::CodeWithProjectCredentials,
        false,
    )
    .await
    .map_err(|e| match e {
        gradient_ci::TriggerError::AlreadyInProgress => {
            WebError::from(TaskRefusal::EvaluationInProgress)
        }
        gradient_ci::TriggerError::Db(db_err) => WebError::from(db_err),
    })?;
    if auto_start_count > 0 {
        write_evaluation_start_fields(&transaction, eval.id, auto_start_count, None).await?;
    }
    transaction.commit().await?;

    db.record_evaluation_created(&eval).await;

    Ok(eval.id)
}

#[utoipa::path(
    get,
    path = "/tasks/{project}/{task}/evaluations",
    operation_id = "getTaskEvaluations",
    tag = "tasks",
    summary = "List and search evaluations",
    description = "Returns the `keep_evaluations` most recent evaluations for the task,\nnewest first. The `commit`, `status` and `attr` filters combine (AND) to\nanswer \"has this attribute at this commit been evaluated, and is it still\nrunning?\" without walking the whole history.\n\n`attr` matches an evaluation's **wildcard**, not its entry points. The\nwildcard is set when the evaluation row is created, so the filter answers\nwhile the evaluation is still `Queued` or `EvaluatingFlake`; entry points\ndo not exist until derivations have resolved. The flip side is that a\nmatch means the attribute was *in scope*, not that it exists in the flake\nor that it built - read `/tasks/{project}/{task}/entry-points` for that.\n\n`evaluation_ids` is a comma-separated list of evaluation UUIDs. The endpoint can restrict the response to those evaluations and exclude IDs of other tasks and invalid IDs.",
    params(TaskPath, EvaluationsQuery),
    responses((status = OK, description = "List of evaluation summaries", body = Vec<EvaluationSummary>), WebError)
)]
pub async fn get_task_evaluations(
    TaskScope { task, .. }: TaskScope<Readable>,
    state: State<Arc<ServerState>>,
    Query(params): Query<EvaluationsQuery>,
) -> WebResult<Json<BaseResponse<Vec<EvaluationSummary>>>> {
    let limit = params
        .limit
        .unwrap_or(task.keep_evaluations as u64)
        .min(TASK_EVALUATION_LIST_MAX_LIMIT);
    let attr = params.attr.as_deref().map(parse_attr_filter).transpose()?;

    let mut filter = TaskEvaluationFilter::default();

    if let Some(before) = params.before {
        let cursor = gradient_db::evaluations::by_id_in_task(&state.web_db, task.id, before)
            .await?
            .or_not_found(Resource::Evaluation)?;
        filter.older_than = Some(cursor);
    }

    if let Some(commit) = params.commit.as_deref() {
        let hash = hex_to_vec(commit)
            .ok()
            .filter(|h| h.len() == COMMIT_HASH_BYTES)
            .ok_or(TaskRefusal::InvalidCommitHash)?;

        let commit_ids: Vec<CommitId> = gradient_db::commits::with_hash(&state.web_db, hash)
            .await?
            .into_iter()
            .map(|c| c.id)
            .collect();

        if commit_ids.is_empty() {
            return Ok(ok_json(vec![]));
        }

        filter.commits = Some(commit_ids);
    }

    if let Some(status) = params.status.as_deref() {
        filter.statuses = Some(parse_status_filter(status)?);
    }

    if let Some(ids) = params.evaluation_ids.as_deref() {
        filter.evaluation_ids = Some(
            ids.split(',')
                .filter_map(|id| id.trim().parse().ok())
                .collect(),
        );
    }

    let evaluations = match attr {
        Some(attr) => {
            gradient_db::evaluations::page_of_task(&state.web_db, task.id, filter, ATTR_SCAN_LIMIT)
                .await?
                .into_iter()
                .filter(|e| {
                    e.wildcard
                        .parse::<Wildcard>()
                        .is_ok_and(|w| w.matches(attr))
                })
                .take(usize::try_from(limit).unwrap_or(usize::MAX))
                .collect()
        }
        None => {
            gradient_db::evaluations::page_of_task(&state.web_db, task.id, filter, limit).await?
        }
    };

    let summaries = evaluations_to_summaries(&state.0.web_db, &state.0.memory, evaluations).await?;

    Ok(ok_json(summaries))
}

#[utoipa::path(
    get,
    path = "/tasks/{project}/{task}/details",
    operation_id = "getTaskDetails",
    tag = "tasks",
    summary = "Get task details",
    description = "Returns aggregated task data including the latest evaluation, recent evaluation history, and current entry points.",
    params(TaskPath),
    responses((status = OK, description = "Task details", body = TaskDetailsResponse), WebError)
)]
pub async fn get_task_details(
    TaskScope {
        project,
        task,
        user: maybe_user,
        api_key,
        ..
    }: TaskScope<Readable>,
    state: State<Arc<ServerState>>,
) -> WebResult<Json<BaseResponse<TaskDetailsResponse>>> {
    let evaluations = gradient_db::evaluations::latest_of_task(&state.web_db, task.id, 10).await?;

    let evaluation_summaries =
        evaluations_to_summaries(&state.0.web_db, &state.0.memory, evaluations).await?;

    let (building, queued) =
        gradient_db::task_board::task_queue_summary(&state.web_db, task.id).await?;

    let permissions = caller_project_mask(
        &state.web_db,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        project.id,
        api_key.as_ref(),
    )
    .await?;

    let triggers = gradient_db::triggers::of_task(&state.web_db, task.id).await?;

    let task_details = build_task_details_response_from_task_row_queue_summary_last_evaluations_triggers_and_caller_permission_mask(
        task,
        QueueSummary { building, queued },
        evaluation_summaries,
        &triggers,
        permissions,
    );

    let res = BaseResponse {
        error: false,
        message: task_details,
    };

    Ok(Json(res))
}

#[derive(Deserialize, Debug, Default, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct EvaluationsQuery {
    pub limit: Option<u64>,
    pub before: Option<EvaluationId>,
    pub commit: Option<String>,
    pub status: Option<String>,
    pub attr: Option<String>,
    pub evaluation_ids: Option<String>,
}

#[derive(Deserialize, Debug, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DeleteEvaluationsBeforeQuery {
    pub before: chrono::DateTime<chrono::Utc>,
}

#[utoipa::path(
    delete,
    path = "/tasks/{project}/{task}/evaluations",
    operation_id = "deleteTaskEvaluations",
    tag = "tasks",
    summary = "Delete old evaluations",
    description = "Delete completed evaluations of a task created before `before`, together with their builds and the cached outputs that only those evaluations referenced. Running evaluations and the latest completed evaluation stay. The response body is the number of deleted evaluations. Callers need permission to edit the task.",
    params(TaskPath, DeleteEvaluationsBeforeQuery),
    responses((status = OK, description = "Number of deleted evaluations", body = u64, content_type = "application/json"), WebError)
)]
pub async fn delete_finished_evaluations_before_date(
    TaskScope {
        project, task, db, ..
    }: TaskScope<Requires<can::EditTask>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
    Query(query): Query<DeleteEvaluationsBeforeQuery>,
) -> WebResult<Json<BaseResponse<u64>>> {
    let before = query.before.naive_utc();
    let ids = gradient_db::maintenance::gc::finished_evaluations_of_task_created_before(
        &db.web_db, task.id, before,
    )
    .await?
    .into_iter()
    .map(|evaluation| evaluation.id)
    .collect();
    let graph = Arc::clone(&state.graph);
    let owner = EventOwner::task(project.id, task.id);
    // Runs in its own task, so a client disconnect can't stop the deletion between parts and skip the audit entry.
    let deletion = state.shutdown.spawn(async move {
        let (report, failure) = match graph
            .gc(gradient_graph::GcRequest::Evaluations { ids })
            .await
        {
            Ok(report) => (report, None),
            Err(failure) => (failure.committed_report, Some(failure.error)),
        };
        let deleted = report.deleted_evaluations.len() as u64;
        audit
            .write(
                Action::TaskEvaluationDeleteBeforeDate,
                owner,
                serde_json::json!({ "before": before, "deleted": deleted }),
            )
            .await;
        failure.map_or(Ok(deleted), Err)
    });
    let deleted = deletion.await.map_err(anyhow::Error::from)??;
    Ok(ok_json(deleted))
}

pub(super) const COMMIT_HASH_BYTES: usize = 20;

const ATTR_SCAN_LIMIT: u64 = 1000;

const TASK_EVALUATION_LIST_MAX_LIMIT: u64 = 1000;

fn parse_attr_filter(attr: &str) -> WebResult<&str> {
    let unquoted_has = |c: char| attr.split('"').step_by(2).any(|part| part.contains(c));

    if attr.is_empty() || attr.contains(',') || unquoted_has('*') || unquoted_has('#') {
        return Err(TaskRefusal::AttrNotConcrete.into());
    }

    Ok(attr)
}

fn parse_status_filter(raw: &str) -> WebResult<Vec<EvaluationStatus>> {
    match raw {
        "active" => Ok(EvaluationStatus::ACTIVE.to_vec()),
        "terminal" => Ok(EvaluationStatus::TERMINAL.to_vec()),
        name => EvaluationStatus::iter()
            .find(|s| format!("{s:?}").eq_ignore_ascii_case(name))
            .map(|s| vec![s])
            .ok_or_else(|| {
                WebError::from(TaskRefusal::UnknownEvaluationStatus {
                    name: name.to_string(),
                })
            }),
    }
}

/// Every entry point on a page is seeding one dependency-closure walk. A page of 100 over a
/// 74-entry-point NixOS flake measured 93 s a call and 80% of the database's time.
const ENTRY_POINTS_PAGE: u64 = 25;
const ENTRY_POINTS_PAGE_MAX: u64 = 500;

#[derive(Deserialize, Debug, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct EntryPointsQuery {
    pub evaluation_id: Option<EvaluationId>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    pub search: Option<String>,
}

fn page_bounds(limit: Option<u64>, offset: Option<u64>) -> (u64, u64) {
    let limit = match limit {
        Some(0) | None => ENTRY_POINTS_PAGE,
        Some(n) => n.min(ENTRY_POINTS_PAGE_MAX),
    };

    (limit, offset.unwrap_or(0))
}

#[utoipa::path(
    get,
    path = "/tasks/{project}/{task}/entry-points",
    operation_id = "listTaskEntryPoints",
    tag = "tasks",
    summary = "List entry points",
    description = "By default, the root build (entry point) from the current evaluation of the task is the result. Runs on pull requests, pinned commits, runs of only some attributes and input updates don't count as current. To read a specific evaluation, pass `evaluation_id`.",
    params(TaskPath, EntryPointsQuery),
    responses((status = OK, description = "Entry points", body = PaginatedEntryPoints), WebError)
)]
pub async fn get_task_entry_points(
    TaskScope { task, db, .. }: TaskScope<Readable>,
    Query(params): Query<EntryPointsQuery>,
) -> WebResult<Json<BaseResponse<PaginatedEntryPoints>>> {
    let shown = match params.evaluation_id {
        Some(id) => Some(id),
        None => gradient_db::evaluations::latest_evaluation_status_of_tasks(&db.web_db, &[task.id])
            .await?
            .remove(&task.id)
            .map(|latest| latest.id),
    };
    let eval_id = match shown {
        Some(id) => id,
        None => return Ok(ok_json(PaginatedEntryPoints::default())),
    };

    let evaluation = require::<EEvaluation>(&db.web_db, eval_id).await?;

    if evaluation.task != Some(task.id) {
        return Err(WebError::not_found(Resource::Evaluation));
    }

    let failed_attributes: Vec<FailedAttributeSummary> =
        gradient_db::evaluations::failed_attributes::failed_attributes(&db.web_db, eval_id)
            .await?
            .into_iter()
            .map(FailedAttributeSummary::from)
            .collect();
    let (limit, offset) = page_bounds(params.limit, params.offset);
    let search = params.search.as_deref();
    let total = gradient_db::entry_points::count_built(&db.web_db, eval_id, search).await?;
    let entry_points =
        gradient_db::entry_points::built_page(&db.web_db, eval_id, search, offset, limit).await?;

    let entry_points = if entry_points.is_empty() {
        Vec::new()
    } else {
        EntryPointRelatedData::load(&db.web_db, &evaluation, &entry_points)
            .await?
            .build_summaries(&db.project_mapper(task.project).await?, &entry_points)
    };

    Ok(ok_json(PaginatedEntryPoints {
        entry_points,
        total,
        failed_attributes,
    }))
}

struct EntryPointRelatedData {
    shared_builds: HashMap<DerivationId, MDerivationBuild>,
    statuses: HashMap<DerivationId, BuildStatus>,
    with_qos: HashSet<DerivationBuildId>,
    build_jobs: HashMap<DerivationId, BuildJobId>,
    derivations: HashMap<DerivationId, MDerivation>,
    has_products: HashMap<DerivationId, bool>,
    outputs: HashMap<DerivationId, BTreeMap<String, String>>,
    attempts: HashMap<DerivationId, MBuildAttempt>,
    deps: HashMap<EntryPointId, BuildStatusCounts>,
    deps_total: HashMap<EntryPointId, i64>,
    failed_dependencies: HashMap<DerivationId, FailedDependency>,
}

fn output_paths_by_derivation(
    rows: &[MDerivationOutput],
) -> HashMap<DerivationId, BTreeMap<String, String>> {
    let mut out: HashMap<DerivationId, BTreeMap<String, String>> = HashMap::new();

    for row in rows {
        let Some(path) = row.store_path() else {
            continue;
        };
        out.entry(row.derivation)
            .or_default()
            .insert(row.name.clone(), path.full());
    }

    out
}

impl EntryPointRelatedData {
    async fn load(
        web_db: &WebDb,
        evaluation: &MEvaluation,
        entry_points: &[MEntryPoint],
    ) -> WebResult<Self> {
        let db = web_db;
        let eval_id = evaluation.id;
        let drv_ids: Vec<DerivationId> = entry_points.iter().map(|ep| ep.derivation).collect();

        let derivations = gradient_db::graph::reachability::derivations_by_id(db, &drv_ids).await?;
        let shared_builds =
            gradient_db::graph::reachability::shared_builds_by_derivation(db, &drv_ids).await?;

        let jobs: HashMap<DerivationId, MBuildJob> =
            gradient_db::build_jobs::of_derivations_in_evaluation(db, eval_id, &drv_ids)
                .await?
                .into_iter()
                .map(|j| (j.derivation, j))
                .collect();
        let statuses: HashMap<DerivationId, BuildStatus> = shared_builds
            .iter()
            .map(|(drv, build)| {
                let status = match jobs.get(drv) {
                    Some(job) => gradient_db::build_jobs::build_status(job, build),
                    None => build.status.for_api(),
                };
                (*drv, status)
            })
            .collect();
        let blocked: Vec<DerivationId> = statuses
            .iter()
            .filter(|(_, status)| **status == BuildStatus::DependencyFailed)
            .map(|(drv, _)| *drv)
            .collect();
        let failed_dependencies =
            gradient_db::task_board::dep_counts::find_failed_dependency(db, eval_id, &blocked)
                .await?;
        let failed_dependency_drv_ids: Vec<DerivationId> = failed_dependencies
            .values()
            .map(|dep| dep.derivation)
            .collect();
        let build_jobs: HashMap<DerivationId, BuildJobId> = jobs
            .values()
            .map(|j| (j.derivation, j.id))
            .chain(
                gradient_db::build_jobs::of_derivations_in_evaluation(
                    db,
                    eval_id,
                    &failed_dependency_drv_ids,
                )
                .await?
                .into_iter()
                .map(|j| (j.derivation, j.id)),
            )
            .collect();

        let completed_drv_ids: HashSet<DerivationId> = statuses
            .iter()
            .filter(|(_, status)| status.is_terminal_success())
            .map(|(drv, _)| *drv)
            .collect();

        let output_rows = gradient_db::derivation_outputs::of_derivations(db, &drv_ids).await?;

        let outputs = output_paths_by_derivation(&output_rows);

        let has_products: HashMap<DerivationId, bool> = {
            let built: Vec<&MDerivationOutput> = output_rows
                .iter()
                .filter(|o| completed_drv_ids.contains(&o.derivation))
                .collect();
            let output_ids: Vec<DerivationOutputId> = built.iter().map(|o| o.id).collect();
            let mut m: HashMap<DerivationId, bool> = HashMap::new();
            if !output_ids.is_empty() {
                let products = gradient_db::build_products::of_outputs(db, &output_ids).await?;
                for bp in products {
                    if let Some(output) = built.iter().find(|o| o.id == bp.derivation_output) {
                        m.insert(output.derivation, true);
                    }
                }
            }
            m
        };

        let shared_build_ids: Vec<DerivationBuildId> =
            shared_builds.values().map(|a| a.id).collect();
        let with_qos =
            gradient_db::scheduling::priority::shared_builds_with_qos(db, &shared_build_ids)
                .await?;

        let attempts: HashMap<DerivationId, MBuildAttempt> = {
            let mut by_shared_build =
                gradient_db::scheduling::build_attempt::latest_attempts(db, &shared_build_ids)
                    .await?;
            shared_builds
                .iter()
                .filter(|(drv, build)| {
                    jobs.get(drv)
                        .and_then(|job| job.status_at_evaluation_end)
                        .is_none_or(|saved| saved == build.status)
                })
                .filter_map(|(drv, build)| {
                    by_shared_build
                        .remove(&build.id)
                        .map(|attempt| (*drv, attempt))
                })
                .collect()
        };

        let raw = gradient_db::task_board::dep_counts::cached_entry_point_dep_counts(
            db,
            evaluation,
            entry_points,
        )
        .await?;
        let mut deps = HashMap::new();
        let mut deps_total = HashMap::new();
        for (ep, per_status) in raw {
            let mut counts = BuildStatusCounts::default();
            let mut total = 0;
            for (status, n) in per_status {
                counts.add(status, n);
                total += n;
            }

            deps.insert(ep, counts);
            deps_total.insert(ep, total);
        }

        Ok(Self {
            shared_builds,
            statuses,
            with_qos,
            build_jobs,
            derivations,
            has_products,
            outputs,
            attempts,
            deps,
            deps_total,
            failed_dependencies,
        })
    }

    fn build_summaries(
        &self,
        mapper: &StorePathMapper,
        entry_points: &[MEntryPoint],
    ) -> Vec<EntryPointSummary> {
        let mut summaries = Vec::new();
        for ep in entry_points {
            let Some(&build_id) = self.build_jobs.get(&ep.derivation) else {
                continue;
            };
            let Some(drv) = self.derivations.get(&ep.derivation) else {
                continue;
            };
            let build_status = self
                .statuses
                .get(&ep.derivation)
                .copied()
                .unwrap_or(BuildStatus::Queued)
                .for_api();
            let attempt = self.attempts.get(&ep.derivation);
            let failed_dependency = self.failed_dependencies.get(&ep.derivation);
            summaries.push(EntryPointSummary {
                id: ep.id,
                build_id,
                derivation_path: original_text(mapper, drv.drv_path()),
                eval: ep.eval.clone(),
                build_status,
                has_artefacts: *self.has_products.get(&ep.derivation).unwrap_or(&false),
                outputs: self
                    .outputs
                    .get(&ep.derivation)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(name, path)| (name, original_text(mapper, path)))
                    .collect(),
                architecture: drv.architecture.clone(),
                build_time_ms: attempt.and_then(|a| a.duration_ms()),
                build_started_at: attempt.and_then(|a| a.build_started_at),
                deps: self.deps.get(&ep.id).copied().unwrap_or_default(),
                deps_total: self.deps_total.get(&ep.id).copied().unwrap_or(0),
                failed_dependency_name: failed_dependency.map(|dep| dep.name.clone()),
                failed_dependency_build_job_id: failed_dependency
                    .and_then(|dep| self.build_jobs.get(&dep.derivation).copied()),
                prioritized: self
                    .shared_builds
                    .get(&ep.derivation)
                    .is_some_and(|a| self.with_qos.contains(&a.id)),
                ifd: drv.ifd,
                created_at: ep.created_at,
            });
        }
        summaries
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct EntryPointDownloadQuery {
    pub eval: String,
    pub filename: String,
}

async fn serve_hydra_artifact(
    web_db: &WebDb,
    nar_storage: &NarStore,
    project: ProjectId,
    build_outputs: Vec<MDerivationOutput>,
    filename: &str,
) -> WebResult<Option<Response>> {
    let output_ids: Vec<DerivationOutputId> = build_outputs.iter().map(|o| o.id).collect();
    if output_ids.is_empty() {
        return Ok(None);
    }

    let rows = match gradient_db::build_products::of_outputs(web_db, &output_ids).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "failed to query build_product rows for artifact serve");
            return Ok(None);
        }
    };
    let output_hashes: Vec<String> = build_outputs
        .iter()
        .filter_map(|o| o.hash.clone())
        .collect();
    let highest_ranked_trusted_content_variant_by_store_path_hash =
        gradient_db::store_path_content_variant_reader_choice::highest_ranked_trusted_content_variant_by_store_path_hash_for_project(
            web_db,
            project,
            &output_hashes,
        )
        .await?;

    for product in rows {
        let product_name = &product.name;
        let path_basename = std::path::Path::new(&product.path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if product_name != filename && path_basename != filename {
            continue;
        }

        let output = build_outputs
            .iter()
            .find(|o| o.id == product.derivation_output);
        let Some(output_path) = output.and_then(MDerivationOutput::store_path) else {
            tracing::warn!(%filename, "build_product references an unknown or unrealised output");
            continue;
        };
        let Some(variant) =
            highest_ranked_trusted_content_variant_by_store_path_hash.get(output_path.hash())
        else {
            continue;
        };
        let output_root = output_path.full();

        let prefix = format!("{}/", output_root);
        let rel = product
            .path
            .strip_prefix(&prefix)
            .map(str::to_owned)
            .unwrap_or_else(|| product.path.trim_start_matches('/').to_owned());

        let reader = match nar_storage
            .open_uncompressed(&variant.nar_object_storage_key)
            .await
        {
            Ok(Some(s)) => s,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(output_path = %output_root, error = %e, "Failed to fetch NAR from nar_storage");
                continue;
            }
        };

        match read_path_as_stream(reader, &rel).await {
            Ok(ContentReader::File { reader, size, .. }) => {
                return Ok(Some(
                    (
                        StatusCode::OK,
                        build_product_headers(filename, &product.subtype),
                        [(CONTENT_LENGTH, size)],
                        reader_to_stream_body(reader),
                    )
                        .into_response(),
                ));
            }
            Ok(ContentReader::Directory { tar_zst }) => {
                let archive_name = format!("{}.tar.zst", filename);
                return Ok(Some(
                    (
                        StatusCode::OK,
                        archive_headers(&archive_name),
                        reader_to_stream_body(tar_zst),
                    )
                        .into_response(),
                ));
            }
            Err(ExtractError::NotFound) => continue,
            Err(e) => {
                tracing::error!(output_path = %output_root, %rel, error = %e, "Failed to extract path from NAR");
                return Err(anyhow::anyhow!("Failed to extract path from NAR").into());
            }
        }
    }

    Ok(None)
}

#[utoipa::path(
    get,
    path = "/tasks/{project}/{task}/entry-point-downloads",
    operation_id = "downloadEntryPointOutput",
    tag = "tasks",
    summary = "Download newest-commit entry point build output",
    description = "Download the file specified by `nix-support/hydra-build-products` from the build of the specified entry point. The file is part of the current evaluation of the task. This evaluation is the latest run for the latest commit on the branch. Pull request evaluations, evaluations for pinned commits, evaluations for only some attributes and input updates never count. If no such evaluation is available, or the entry point or file is missing in that evaluation, return `404`.\n\nAuthentication:\n- **Public projects** - no credentials required.\n- **Private projects** - supply `?token=GRADxxxx` (API key), **or**\n  authenticate via `Authorization: Bearer` header / `jwt_token` session cookie.\n\nThe `eval` value may contain double-quoted Nix attribute segments\n(e.g. `packages.\"x86_64-linux\".hello`). URL-encode `\"` as `%22`.",
    params(("project" = String, Path), ("task" = String, Path), EntryPointDownloadQuery),
    responses((status = OK, description = "File contents with appropriate `Content-Type` and `Content-Disposition` headers.", body = Binary, content_type = "application/octet-stream"), WebError)
)]
pub async fn get_entry_point_download(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path((project, task)): Path<(String, String)>,
    Query(params): Query<EntryPointDownloadQuery>,
) -> Result<Response, WebError> {
    let found = get_any_task_by_name(&state.db(), project, task)
        .await?
        .filter(|(project, _)| project.public || maybe_user.is_some());
    let Some((project, task)) = found else {
        return Err(match maybe_user {
            None => SharedRefusal::AuthorizationRequired.into(),
            Some(_) => WebError::not_found(Resource::Task),
        });
    };
    can_access_project_resource(
        &state.web_db,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        &project,
        ProjectItemLocation::ItemInTask {
            task: task.id,
            parent_exec_job: None,
        },
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
        Resource::Task,
    )
    .await?;

    let evaluation =
        gradient_db::evaluations::latest_evaluation_status_of_tasks(&state.web_db, &[task.id])
            .await?
            .remove(&task.id)
            .or_not_found(Resource::Evaluation)?;

    let ep = gradient_db::entry_points::by_attribute(&state.web_db, evaluation.id, &params.eval)
        .await?
        .or_not_found(Resource::EntryPoint)?;

    let shared_build = gradient_db::derivation_builds::of_derivation(&state.web_db, ep.derivation)
        .await?
        .or_not_found(Resource::Build)?;

    if shared_build.status != BuildStatus::Completed
        && shared_build.status != BuildStatus::Substituted
    {
        return Err(WebError::not_found(Resource::File));
    }

    let build_outputs =
        gradient_db::derivation_outputs::of_derivation(&state.web_db, ep.derivation).await?;

    match serve_hydra_artifact(
        &state.web_db,
        &state.nar_storage,
        project.id,
        build_outputs,
        &params.filename,
    )
    .await?
    {
        Some(response) => Ok(response),
        None => Err(WebError::not_found(Resource::File)),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn started_evaluation_response_names_the_task_and_links_the_evaluation_page() {
        let evaluation = gradient_types::EvaluationId::now_v7();
        let created = super::build_created_evaluation_response(
            "https://ci.example/",
            "infra",
            "master",
            evaluation,
        );
        assert_eq!(created.id, evaluation.to_string());
        assert_eq!(created.name, "infra/master");
        assert_eq!(
            created.url,
            format!("https://ci.example/project/infra/log/{evaluation}")
        );
    }

    #[test]
    fn first_line_truncated_takes_first_line_and_caps_length() {
        assert_eq!(super::first_line_truncated("", 100), None);
        assert_eq!(
            super::first_line_truncated("   \n x", 100).as_deref(),
            Some("x")
        );
        assert_eq!(
            super::first_line_truncated("hello world\nsecond", 100).as_deref(),
            Some("hello world")
        );
        let long: String = "a".repeat(250);
        assert_eq!(
            super::first_line_truncated(&long, 100)
                .unwrap()
                .chars()
                .count(),
            100
        );
    }
}

#[cfg(test)]
mod entry_point_build_product_nar_file_download_tests {
    use super::*;
    use gradient_fixtures::store_path_content_variants::{
        BUILD_A, FIRST_KEY, SECOND_KEY, SHARED, two_variants_of_one_hash_and_one_untrusted_hash,
    };
    use gradient_test_support::cache_fixture::create_temp_directory_with_one_file_and_get_zstd_compressed_nar;

    #[tokio::test]
    async fn download_returns_bytes_of_content_variant_trusted_by_each_project() {
        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        let derivation = readers.db.shared_build(BUILD_A).await.derivation;
        readers
            .db
            .execute(&format!(
                "INSERT INTO derivation_output (id, derivation, name, hash, package, path_known_after_build, created_at) \
                 VALUES (uuidv7(), '{derivation}', 'out', '{SHARED}', 'shared', false, now()); \
                 INSERT INTO build_product (id, derivation_output, file_type, subtype, name, path, created_at) \
                 SELECT uuidv7(), id, 'file', 'report', 'report.txt', '/nix/store/{SHARED}-shared/report.txt', now() \
                 FROM derivation_output WHERE hash = '{SHARED}' AND name = 'out'"
            ))
            .await;
        let nar_storage_temp_dir = tempfile::TempDir::new().expect("temporary directory");
        let nar_storage = NarStore::local(nar_storage_temp_dir.path()).expect("Local NAR storage");
        for (key, contents) in [(FIRST_KEY, b"first"), (SECOND_KEY, b"other")] {
            nar_storage
                .put(
                    key,
                    create_temp_directory_with_one_file_and_get_zstd_compressed_nar(
                        "report.txt",
                        contents,
                    )
                    .await,
                )
                .await
                .expect("Save the variant");
        }
        let web_db = WebDb::new(readers.db.connection());
        let shared_hash_derivation_outputs: Vec<MDerivationOutput> = readers
            .db
            .rows::<EDerivationOutput>()
            .await
            .into_iter()
            .filter(|derivation_output_row| derivation_output_row.hash.as_deref() == Some(SHARED))
            .collect();

        let mut downloaded_report_texts = Vec::new();
        for project in [readers.project_a, readers.project_b] {
            let response = serve_hydra_artifact(
                &web_db,
                &nar_storage,
                project,
                shared_hash_derivation_outputs.clone(),
                "report.txt",
            )
            .await
            .expect("Download ran")
            .expect("Projects trust an output variant.");
            let build_product_download_response_body_bytes =
                axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .expect("Body content");
            downloaded_report_texts.push(
                String::from_utf8_lossy(&build_product_download_response_body_bytes).into_owned(),
            );
        }

        assert_eq!(
            downloaded_report_texts,
            ["first", "other"],
            "Each project downloads build products from the variant that it trusts. No project downloads build products from a variant that only the other project trusts."
        );
        readers.db.finish().await;
    }
}

#[cfg(test)]
mod page_tests {
    use super::{ENTRY_POINTS_PAGE, ENTRY_POINTS_PAGE_MAX, page_bounds};

    #[test]
    fn the_page_defaults_and_clamps() {
        assert_eq!(page_bounds(None, None), (ENTRY_POINTS_PAGE, 0));
        assert_eq!(page_bounds(Some(0), Some(30)), (ENTRY_POINTS_PAGE, 30));
        assert_eq!(page_bounds(Some(40), None), (40, 0));
        assert_eq!(
            page_bounds(Some(10_000), Some(5)),
            (ENTRY_POINTS_PAGE_MAX, 5)
        );
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;
    use gradient_entity::ids::DerivationOutputId;

    fn output_row(drv: DerivationId, name: &str, hash: &str, package: &str) -> MDerivationOutput {
        MDerivationOutput {
            id: DerivationOutputId::now_v7(),
            derivation: drv,
            name: name.into(),
            hash: Some(hash.into()),
            package: Some(package.into()),
            ..Default::default()
        }
    }

    fn unrealised_row(drv: DerivationId, name: &str) -> MDerivationOutput {
        MDerivationOutput {
            id: DerivationOutputId::now_v7(),
            derivation: drv,
            name: name.into(),
            path_known_after_build: true,
            ..Default::default()
        }
    }

    #[test]
    fn output_paths_are_absolute_store_paths_grouped_per_derivation() {
        let a = DerivationId::now_v7();
        let b = DerivationId::now_v7();
        let rows = vec![
            output_row(a, "out", "aaaa", "hello-1.0"),
            output_row(a, "dev", "bbbb", "hello-1.0-dev"),
            output_row(b, "out", "cccc", "world-2.0"),
        ];

        let grouped = output_paths_by_derivation(&rows);

        assert_eq!(grouped[&a]["out"], "/nix/store/aaaa-hello-1.0");
        assert_eq!(grouped[&a]["dev"], "/nix/store/bbbb-hello-1.0-dev");
        assert_eq!(grouped[&b]["out"], "/nix/store/cccc-world-2.0");
        assert_eq!(grouped.len(), 2);
    }

    #[test]
    fn unresolved_output_paths_are_omitted() {
        let drv = DerivationId::now_v7();
        let rows = vec![
            unrealised_row(drv, "out"),
            output_row(drv, "dev", "bbbb", "hello-dev"),
        ];

        let grouped = output_paths_by_derivation(&rows);

        assert!(!grouped[&drv].contains_key("out"));
        assert_eq!(grouped[&drv]["dev"], "/nix/store/bbbb-hello-dev");
    }

    #[test]
    fn derivation_with_no_resolvable_output_is_absent_entirely() {
        let drv = DerivationId::now_v7();
        let rows = vec![unrealised_row(drv, "out")];

        assert!(output_paths_by_derivation(&rows).is_empty());
    }

    #[test]
    fn attr_filter_accepts_a_concrete_path() {
        assert!(parse_attr_filter("packages.x86_64-linux.hello").is_ok());
        assert!(parse_attr_filter(r#"packages."x86_64-linux".hello"#).is_ok());
    }

    #[test]
    fn attr_filter_rejects_pattern_syntax() {
        for bad in ["", "packages.*.hello", "packages.x86_64-linux.#", "a.b,c.d"] {
            assert!(parse_attr_filter(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn attr_filter_allows_a_quoted_star_segment() {
        assert!(parse_attr_filter(r#"packages.x86_64-linux."*""#).is_ok());
    }

    #[test]
    fn status_filter_expands_the_named_groups() {
        assert_eq!(
            parse_status_filter("active").unwrap(),
            EvaluationStatus::ACTIVE.to_vec()
        );
        assert_eq!(
            parse_status_filter("terminal").unwrap(),
            EvaluationStatus::TERMINAL.to_vec()
        );
    }

    #[test]
    fn status_filter_takes_one_status_by_name_case_insensitively() {
        assert_eq!(
            parse_status_filter("building").unwrap(),
            vec![EvaluationStatus::Building]
        );
        assert_eq!(
            parse_status_filter("Completed").unwrap(),
            vec![EvaluationStatus::Completed]
        );
    }

    #[test]
    fn status_filter_rejects_an_unknown_name() {
        assert!(parse_status_filter("Exploded").is_err());
    }
}
