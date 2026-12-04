/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::can_view_project;
use crate::api_spec::TaskPath;
use crate::endpoints::channels::{
    ChannelDownloadRefusal, channel_branch_evaluation_from_parts, channel_update_from_row,
    task_channel_url,
};
use crate::error::{WebError, WebResult};
use crate::helpers::ok_json;
use crate::scope::{Readable, TaskScope};
use axum::Json;
use axum::extract::State;
use gradient_api_types::{ChannelUpdatePublishFailure, TaskChannelResponse};
use gradient_core::ServerState;
use gradient_db::channel_updates::{
    latest_evaluation, latest_for_task, pending_delivery_error_with_time,
};
use gradient_db::lookup::by_id;
use gradient_db::task_board::cached_build_status_counts;
use gradient_types::*;
use std::sync::Arc;

const MAX_HISTORY_UPDATES: u64 = 50;
const NON_MEMBER_ERROR_TEXT: &str =
    "Publishing the newest channel update failed. Project members can see the error details.";

#[utoipa::path(
    get,
    path = "/tasks/{project}/{task}/channel",
    operation_id = "getTaskChannel",
    tag = "tasks",
    summary = "Get the channel of a task",
    description = "The endpoint can report the channel URL, the current updates, the latest evaluation of the channel branch (status, build count), the latest 50 updates and the last publish failure. Only project members can view the error text of the last publish failure. Other callers get generic text. Tasks that don't publish a channel return 404.\n\n**Access:** Anyone for public projects, members with the `viewProject` permission otherwise.",
    params(TaskPath),
    responses((status = OK, description = "Channel of the task", body = TaskChannelResponse), WebError)
)]
pub async fn get_task_channel(
    TaskScope {
        project,
        task,
        user,
        api_key,
        ..
    }: TaskScope<Readable>,
    state: State<Arc<ServerState>>,
) -> WebResult<Json<BaseResponse<TaskChannelResponse>>> {
    let Some(channel_branch) = task
        .channel_branch
        .clone()
        .filter(|_| task.kind == TaskKind::BuildAndPublishChannel)
    else {
        return Err(ChannelDownloadRefusal::NotAChannelTask.into());
    };
    let url = task_channel_url(&state.config.server.serve_url, &project.name, &task.name);
    let history: Vec<_> = latest_for_task(&state.web_db, task.id, MAX_HISTORY_UPDATES)
        .await?
        .into_iter()
        .map(|update| channel_update_from_row(&url, update))
        .collect();

    let latest_evaluation = match latest_evaluation(&state.web_db, task.id, &channel_branch).await?
    {
        Some(evaluation) => {
            let commit = by_id::<ECommit, _>(&state.web_db, evaluation.commit).await?;
            let status_counts = cached_build_status_counts(
                &state.web_db,
                &state.memory.build_status_counts,
                &[(evaluation.id, evaluation.graph_version)],
            )
            .await?;
            Some(channel_branch_evaluation_from_parts(
                evaluation.id,
                commit.as_ref().map_or(&[][..], |commit| &commit.hash),
                evaluation.status,
                evaluation.created_at,
                &status_counts
                    .get(&evaluation.id)
                    .cloned()
                    .unwrap_or_default(),
            ))
        }
        None => None,
    };

    let caller_is_member = match &user {
        Some(user) => {
            user.superuser
                || can_view_project(&state.web_db, user.id, project.id, api_key.as_ref()).await?
        }
        None => false,
    };
    let last_failure = pending_delivery_error_with_time(&state.web_db, task.id)
        .await?
        .map(|delivery| ChannelUpdatePublishFailure {
            error: if caller_is_member {
                delivery.last_error.unwrap_or_default()
            } else {
                NON_MEMBER_ERROR_TEXT.to_owned()
            },
            attempts: delivery.attempts,
            next_attempt_at: delivery.next_attempt_at,
            failed_at: delivery.failed_at,
        });

    Ok(ok_json(TaskChannelResponse {
        url,
        channel_branch,
        current_update: history.first().cloned(),
        latest_evaluation,
        history,
        last_failure,
    }))
}
