/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{Caller, ProjectItemAccessRequirement, can_view_project_people};
use crate::authorization::{ApiKeyContext, MaybeApiKey, MaybeUser};
use crate::error::{WebError, WebResult};
use crate::extractors::{DependencyClosurePermit, Path, Query};
use crate::helpers::ok_json;
use crate::resource::Resource;
use crate::store_paths::original_text;
use axum::extract::State;
use axum::{Extension, Json};
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_db::lookup::{by_id, by_ids};
use gradient_types::input::vec_to_hex;
use gradient_types::*;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use super::types::{
    BuildItem, BuildsQuery, EvaluationMessageResponse, EvaluationResponse, PaginatedBuilds,
};
use super::{EvalAccessContext, live_progress, live_progress_status};
use crate::endpoints::evals::types::entry_point_brief_from_row_and_build_status;
use crate::endpoints::evals::types::evaluation_message_response_from_message_row_and_entry_point_ids;
use crate::endpoints::evals::types::{
    load_aborted_by_names, load_started_by_keys,
    new_evaluation_abort_replacement_retry_phase_starts_and_expected_duration,
};
use crate::endpoints::tasks::EvaluationTriggerSummary;
use gradient_api_types::{ContinuedEvaluation, NixChannelPin};
use gradient_db::evaluation_channel_pins;
use gradient_entity::build::BuildStatus;

#[utoipa::path(
    get,
    path = "/evals/{evaluation}",
    operation_id = "getEvaluation",
    tag = "evals",
    summary = "Get evaluation",
    description = "Returns the evaluation record including status, commit, and timestamps.",
    params(("evaluation" = EvaluationId, Path)),
    responses((status = OK, description = "Evaluation", body = EvaluationResponse), WebError)
)]
pub async fn get_evaluation(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(evaluation_id): Path<EvaluationId>,
) -> WebResult<Json<BaseResponse<EvaluationResponse>>> {
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key.as_ref());
    let ctx = EvalAccessContext::load(
        &state.web_db,
        evaluation_id,
        caller,
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    let evaluation = ctx.evaluation;
    let show_people =
        can_view_project_people(&state.web_db, caller, api_key.as_ref(), ctx.project_id).await?;

    let commit_hash = by_id::<ECommit, _>(&state.web_db, evaluation.commit)
        .await?
        .map(|c| vec_to_hex(&c.hash))
        .unwrap_or_default();

    let all_messages =
        gradient_db::evaluations::messages::of_evaluation(&state.web_db, evaluation.id).await?;
    let error_count = all_messages
        .iter()
        .filter(|m| m.level == gradient_entity::evaluation_message::MessageLevel::Error)
        .count() as u64;
    let warning_count = all_messages
        .iter()
        .filter(|m| m.level == gradient_entity::evaluation_message::MessageLevel::Warning)
        .count() as u64;
    let mut error_messages: Vec<&gradient_entity::evaluation_message::Model> = all_messages
        .iter()
        .filter(|m| m.level == gradient_entity::evaluation_message::MessageLevel::Error)
        .collect();
    error_messages.sort_by_key(|m| m.created_at);

    let error = (!error_messages.is_empty()).then(|| {
        error_messages
            .iter()
            .map(|m| m.message.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    });

    let ep_rows = gradient_db::entry_points::of_evaluation(&state.web_db, evaluation.id).await?;
    let entry_points = if ep_rows.is_empty() {
        vec![]
    } else {
        let drv_ids: Vec<DerivationId> = ep_rows.iter().map(|ep| ep.derivation).collect();
        let status_by_drv = gradient_db::build_jobs::evaluation_build_statuses(
            &state.web_db,
            evaluation.id,
            &drv_ids,
        )
        .await?;
        ep_rows
            .into_iter()
            .map(|ep| {
                let build_status = status_by_drv
                    .get(&ep.derivation)
                    .copied()
                    .unwrap_or(BuildStatus::Queued);
                entry_point_brief_from_row_and_build_status(ep, build_status)
            })
            .collect()
    };

    let waiting_reason = WaitingReason::from_status_and_json_if_waiting(
        evaluation.status,
        evaluation.waiting_reason.as_ref(),
    );

    let triggered_by = match evaluation.started_by.filter(|_| show_people) {
        Some(uid) => by_id::<EUser, _>(&state.web_db, uid).await?.map(|u| u.name),
        None => None,
    };
    let evaluation_with_people = if show_people {
        std::slice::from_ref(&evaluation)
    } else {
        &[]
    };
    let started_by_key = load_started_by_keys(&state.web_db, evaluation_with_people)
        .await?
        .remove(&evaluation.id);
    let aborted_by = load_aborted_by_names(&state.web_db, evaluation_with_people)
        .await?
        .remove(&evaluation.id);
    let expected_duration_ms = match evaluation.task.filter(|_| evaluation.status.is_active()) {
        Some(task) => gradient_db::evaluations::expected_duration::get_median_duration_ms_of_last_ten_completed_evaluations_for_task_on_branch_excluding_retries(
            &state.web_db,
            task,
            &evaluation.branch,
        )
        .await?,
        None => None,
    };
    let history = new_evaluation_abort_replacement_retry_phase_starts_and_expected_duration(
        &evaluation,
        aborted_by,
        expected_duration_ms,
    );

    let trigger = if let Some(trigger_id) = evaluation.trigger {
        by_id::<ETaskTrigger, _>(&state.web_db, trigger_id)
            .await?
            .map(|t| EvaluationTriggerSummary::new(trigger_id, t.trigger_type))
    } else {
        None
    };

    let prioritized =
        gradient_db::scheduling::priority::evaluations_with_qos(&state.web_db, &[evaluation.id])
            .await?
            .contains(&evaluation.id);
    let progress = live_progress(
        &state.memory.eval_progress,
        evaluation.id,
        evaluation.status,
        Instant::now(),
    );
    let expected_thunks = match evaluation
        .task
        .filter(|_| live_progress_status(evaluation.status))
    {
        Some(task) => {
            gradient_db::evaluations::expected_thunks::expected_thunks(&state.web_db, task).await?
        }
        None => None,
    };
    let pinned_channel_versions = evaluation_channel_pins::list(&state.web_db, evaluation.id)
        .await?
        .into_iter()
        .map(|pin| NixChannelPin {
            name: pin.name,
            url: pin.url,
            locked_url: pin.locked_url,
            nar_hash: pin.nar_hash,
            last_modified: pin.last_modified,
        })
        .collect();
    let started_at = evaluation.started_at();
    let res = BaseResponse {
        error: false,
        message: EvaluationResponse {
            id: evaluation.id,
            task: evaluation.task,
            project_name: ctx.project_name,
            task_name: ctx.task_name,
            task_display_name: ctx.task_display_name,
            repository: state
                .project_mapper(ctx.project_id)
                .await?
                .outbound_if_store_path(&evaluation.repository),
            commit: commit_hash,
            wildcard: evaluation.wildcard,
            only_evaluate: evaluation.only_evaluate,
            status: evaluation.status,
            previous: evaluation.previous,
            next: evaluation.next,
            created_at: evaluation.created_at,
            started_at,
            finished_at: evaluation.finished_at,
            updated_at: evaluation.updated_at,
            error_count,
            warning_count,
            error,
            entry_points,
            prioritized,
            trigger,
            triggered_by,
            started_by_key,
            waiting_reason,
            progress,
            expected_thunks,
            flake_generated: evaluation.flake_generated,
            pinned_channel_versions,
            history,
        },
    };

    Ok(Json(res))
}

fn continued_by_another_evaluation(job: &MBuildJob, shared_build: &MDerivationBuild) -> bool {
    job.status_at_evaluation_end.is_some_and(|saved| {
        matches!(saved, BuildStatus::Aborted | BuildStatus::DependencyFailed)
            && saved != shared_build.status
    })
}

async fn continued_evaluations_visible_to_caller(
    db: &WebDb,
    caller: Caller<'_>,
    api_key: Option<&ApiKeyContext>,
    evaluations: HashSet<EvaluationId>,
) -> WebResult<HashMap<EvaluationId, Option<String>>> {
    let mut visible = HashMap::with_capacity(evaluations.len());
    for evaluation in evaluations {
        let project = match EvalAccessContext::load(
            db,
            evaluation,
            caller,
            api_key,
            ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
        )
        .await
        {
            Ok(ctx) => Some(ctx.project_name),
            Err(WebError::NotFound(..)) => None,
            Err(e) => return Err(e),
        };
        visible.insert(evaluation, project);
    }
    Ok(visible)
}

fn status_rank(status: BuildStatus) -> u32 {
    use gradient_entity::build::BuildStatus::*;
    match status {
        Building => 0,
        FailedPermanent | FailedTimeout | FailedTransient => 1,
        DependencyFailed => 2,
        Aborted => 3,
        Created | Queued => 4,
        Completed | Substituted => 5,
        Skipped => 6,
    }
}

#[utoipa::path(
    get,
    path = "/evals/{evaluation}/builds",
    operation_id = "listEvaluationBuilds",
    tag = "evals",
    summary = "List evaluation builds",
    description = "Return the `.drv` builds for an evaluation, sorted by status (Building, then FailedTransient/FailedPermanent/FailedTimeout, then DependencyFailed, then Aborted, then Created/Queued, then Completed/Substituted, then Skipped) and then by display name. Support pagination through optional `limit` and `offset` query parameters. Use an optional `scope` to limit the list to the build-time dependency closure of one package.\n\nEach item is a per-evaluation `build_job`; its `id` is used for log,\ndownloads, and dependency-graph endpoints. The build *state* (status,\ntiming, log) comes from the global `derivation_build` row, a shared build for\nevery evaluation that needs the same derivation, so a derivation is\nbuilt once and the outcome is reused across evaluations and projects.",
    params(("evaluation" = EvaluationId, Path), BuildsQuery),
    responses((status = OK, description = "Sort the paginated build list by build status (running -> failed -> dependency failed -> cancelled -> queued -> completed). Use dependency layer (`depth`) as the next sort key. Use derivation name within the layer as the last sort key. Put the entry point first in the list within one status. Put each build before its dependencies.", body = PaginatedBuilds), WebError)
)]
pub async fn get_evaluation_builds(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(evaluation_id): Path<EvaluationId>,
    Query(query): Query<BuildsQuery>,
) -> WebResult<Json<BaseResponse<PaginatedBuilds>>> {
    let ctx = EvalAccessContext::load(
        &state.web_db,
        evaluation_id,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    let evaluation = ctx.evaluation;
    let mapper = state.project_mapper(ctx.project_id).await?;

    let jobs = gradient_db::build_jobs::of_evaluation(&state.web_db, evaluation.id).await?;

    let jobs = if let Some(scope) = query.scope {
        let root =
            gradient_db::build_jobs::by_id_in_evaluation(&state.web_db, evaluation.id, scope)
                .await?
                .ok_or_else(|| WebError::not_found(Resource::Build))?
                .derivation;
        let _permit =
            DependencyClosurePermit::acquire(&state.memory.dependency_closure_permits).await?;
        let allowed =
            gradient_db::graph::closure::reachable_through_build_inputs(&state.web_db, &[root])
                .await?;

        jobs.into_iter()
            .filter(|j| allowed.contains(&j.derivation))
            .collect()
    } else {
        jobs
    };

    let shared_build_ids: Vec<DerivationBuildId> = jobs
        .iter()
        .map(|j| j.derivation_build)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let shared_builds: HashMap<DerivationBuildId, MDerivationBuild> =
        by_ids::<EDerivationBuild, _>(&state.web_db, &shared_build_ids).await?;

    let drv_ids: Vec<DerivationId> = jobs
        .iter()
        .map(|j| j.derivation)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let derivations =
        gradient_db::graph::reachability::derivations_by_id(&state.web_db, &drv_ids).await?;

    let layers = gradient_db::graph::layers::dependency_layers(
        &drv_ids.iter().copied().collect(),
        &gradient_db::graph::layers::eval_dependency_edges(&state.web_db, evaluation.id).await?,
    );

    let mut sorted: Vec<(u32, u32, &str, &MBuildJob, BuildStatus)> = jobs
        .iter()
        .filter_map(|j| {
            let drv = derivations.get(&j.derivation)?;
            let status =
                gradient_db::build_jobs::build_status(j, shared_builds.get(&j.derivation_build)?);
            let layer = layers.get(&j.derivation).copied().unwrap_or(0);
            Some((status_rank(status), layer, drv.name.as_str(), j, status))
        })
        .collect();
    sorted.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(b.2))
    });

    let total = sorted.len();
    let active_count = sorted
        .iter()
        .filter(|(_, _, _, _, status)| !status.is_terminal_success())
        .count();

    let offset = query.offset.unwrap_or(0).min(total);
    let limit = query.limit.unwrap_or(total.saturating_sub(offset));
    let page_slice: Vec<&(u32, u32, &str, &MBuildJob, BuildStatus)> =
        sorted.iter().skip(offset).take(limit).collect();

    let page_drv_ids: Vec<DerivationId> = page_slice
        .iter()
        .map(|(_, _, _, j, _)| j.derivation)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut has_artefacts: HashSet<DerivationId> = HashSet::new();
    if !page_drv_ids.is_empty() {
        let outputs =
            gradient_db::derivation_outputs::of_derivations(&state.web_db, &page_drv_ids).await?;
        let output_to_drv: HashMap<DerivationOutputId, DerivationId> =
            outputs.iter().map(|o| (o.id, o.derivation)).collect();
        let output_ids: Vec<DerivationOutputId> = outputs.iter().map(|o| o.id).collect();
        for bp in gradient_db::build_products::of_outputs(&state.web_db, &output_ids).await? {
            if let Some(&drv) = output_to_drv.get(&bp.derivation_output) {
                has_artefacts.insert(drv);
            }
        }
    }

    let entry_points = gradient_db::entry_points::attribute_paths_by_derivation_id(
        &state.web_db,
        evaluation.id,
        &page_drv_ids,
    )
    .await?;

    // The latest attempt is looked up for the whole page at once. A per-build query here was an N+1
    // that made large build lists take ~10s (#391).
    let page_shared_build_ids: Vec<DerivationBuildId> = page_slice
        .iter()
        .map(|(_, _, _, j, _)| j.derivation_build)
        .collect();
    let attempts = gradient_db::scheduling::build_attempt::latest_attempts(
        &state.web_db,
        &page_shared_build_ids,
    )
    .await?;
    let with_qos = gradient_db::scheduling::priority::shared_builds_with_qos(
        &state.web_db,
        &page_shared_build_ids,
    )
    .await?;
    let continued_shared_build_ids: Vec<DerivationBuildId> = page_slice
        .iter()
        .filter(|(_, _, _, j, _)| {
            shared_builds
                .get(&j.derivation_build)
                .is_some_and(|build| continued_by_another_evaluation(j, build))
        })
        .map(|(_, _, _, j, _)| j.derivation_build)
        .collect();
    let continued_in = gradient_db::build_jobs::newest_build_jobs_in_later_evaluations(
        &state.web_db,
        &evaluation,
        &continued_shared_build_ids,
    )
    .await?;
    let continued_evaluations = continued_evaluations_visible_to_caller(
        &state.web_db,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        continued_in.values().map(|job| job.evaluation).collect(),
    )
    .await?;

    let mut page = Vec::with_capacity(page_slice.len());
    for (_, layer, _, j, status) in &page_slice {
        let drv = derivations
            .get(&j.derivation)
            .expect("derivation hydrated above");
        let shared_build = shared_builds
            .get(&j.derivation_build)
            .expect("shared build hydrated above");
        let attempt = attempts.get(&j.derivation_build).filter(|_| {
            j.status_at_evaluation_end
                .is_none_or(|saved| saved == shared_build.status)
        });
        let build_time_ms = attempt.and_then(|a| a.duration_ms());

        page.push(BuildItem {
            id: j.id,
            name: original_text(&mapper, drv.drv_path()),
            status: format!("{:?}", status),
            has_artefacts: has_artefacts.contains(&j.derivation),
            updated_at: shared_build.updated_at,
            build_time_ms,
            build_started_at: attempt.and_then(|a| a.build_started_at),
            dispatched_job: attempt.and_then(|a| a.dispatched_job),
            depth: *layer,
            prioritized: with_qos.contains(&j.derivation_build),
            ifd: drv.ifd,
            continued_in_evaluation: continued_in.get(&j.derivation_build).and_then(|job| {
                let project = continued_evaluations.get(&job.evaluation)?;
                Some(ContinuedEvaluation {
                    project: project.clone(),
                    evaluation: project.as_ref().map(|_| job.evaluation),
                    build: project.as_ref().map(|_| job.id),
                    other_evaluation_finished: job.status_at_evaluation_end.is_some(),
                })
            }),
            entry_points: entry_points.get(&j.derivation).cloned().unwrap_or_default(),
        });
    }

    let res = BaseResponse {
        error: false,
        message: PaginatedBuilds {
            builds: page,
            total,
            active_count,
        },
    };

    Ok(Json(res))
}

#[utoipa::path(
    get,
    path = "/evals/{evaluation}/messages",
    operation_id = "listEvaluationMessages",
    tag = "evals",
    summary = "List evaluation messages",
    description = "Returns all structured messages (errors, warnings, notices) recorded during\nthe evaluation. Each message carries a `level`, a human-readable `message`,\nand an optional `source` tag that identifies where the message originated\n(e.g. `\"flake-prefetch\"`, `\"nix-eval\"`, `\"nix-eval:<attr>\"`, `\"db-insert\"`).\nMessages scoped to specific entry points list their entry-point UUIDs in\nthe `entry_points` array; evaluation-wide messages have an empty array.",
    params(("evaluation" = EvaluationId, Path)),
    responses((status = OK, description = "Message list", body = Vec<EvaluationMessageResponse>), WebError)
)]
pub async fn get_evaluation_messages(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(evaluation_id): Path<EvaluationId>,
) -> WebResult<Json<BaseResponse<Vec<EvaluationMessageResponse>>>> {
    let ctx = EvalAccessContext::load(
        &state.web_db,
        evaluation_id,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    let evaluation = ctx.evaluation;

    let messages = gradient_db::evaluations::messages::of_evaluation_oldest_first(
        &state.web_db,
        evaluation.id,
    )
    .await?;

    let msg_ids: Vec<EvaluationMessageId> = messages.iter().map(|m| m.id).collect();

    let ep_rows = if msg_ids.is_empty() {
        vec![]
    } else {
        gradient_db::evaluations::messages::entry_points_of_messages(&state.web_db, msg_ids).await?
    };

    let mut ep_map: std::collections::HashMap<EvaluationMessageId, Vec<EntryPointId>> =
        std::collections::HashMap::new();
    for row in ep_rows {
        ep_map.entry(row.message).or_default().push(row.entry_point);
    }

    let result: Vec<EvaluationMessageResponse> = messages
        .into_iter()
        .map(|m| {
            let entry_points = ep_map.get(&m.id).cloned().unwrap_or_default();
            evaluation_message_response_from_message_row_and_entry_point_ids(m, entry_points)
        })
        .collect();

    Ok(ok_json(result))
}
