/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::api_spec::ProjectPath;
use crate::endpoints::channels::{
    channel_branch_evaluation_from_parts, channel_update_tarball_url, task_channel_url,
};
use crate::error::{WebError, WebResult};
use crate::helpers::ok_json;
use crate::scope::{ProjectScope, Readable};
use axum::Json;
use axum::extract::State;
use gradient_api_types::{ChannelUpdate, TaskChannelSummary};
use gradient_core::ServerState;
use gradient_db::channel_updates::channel_tasks_with_latest_state;
use gradient_db::task_board::cached_build_status_counts;
use gradient_types::*;
use std::sync::Arc;

#[utoipa::path(
    get,
    path = "/projects/{project}/published-channels",
    operation_id = "listProjectPublishedNixChannels",
    tag = "projects",
    summary = "List the published Nix channels of a project",
    description = "All tasks in a project that publish Nix channels, sorted by name. Each entry lists the channel URL, the current update and the latest evaluation of the channel branch. That evaluation includes its status and build counts.\n\n**Access:** Anyone for public projects, members with the `viewProject` permission otherwise.",
    params(ProjectPath),
    responses((status = OK, description = "Published Nix channels of the project", body = Vec<TaskChannelSummary>), WebError)
)]
pub async fn list_published_nix_channels(
    ProjectScope { project, .. }: ProjectScope<Readable>,
    state: State<Arc<ServerState>>,
) -> WebResult<Json<BaseResponse<Vec<TaskChannelSummary>>>> {
    let rows = channel_tasks_with_latest_state(&state.web_db, project.id).await?;
    let evaluations_with_graph_version: Vec<_> = rows
        .iter()
        .filter_map(|row| Some((row.evaluation_id?, row.evaluation_graph_version?)))
        .collect();
    let status_counts = cached_build_status_counts(
        &state.web_db,
        &state.memory.build_status_counts,
        &evaluations_with_graph_version,
    )
    .await?;

    Ok(ok_json(
        rows.into_iter()
            .map(|row| {
                let url =
                    task_channel_url(&state.config.server.serve_url, &project.name, &row.name);
                let current_update = match (row.update_id, row.update_advanced_at) {
                    (Some(id), Some(advanced_at)) => Some(ChannelUpdate {
                        id,
                        evaluation: row.update_evaluation,
                        commit: hex::encode(row.update_commit_hash.unwrap_or_default()),
                        advanced_at,
                        has_default_nix: row.update_has_default_nix.unwrap_or_default(),
                        tarball_url: row
                            .update_tarball
                            .map(|_| channel_update_tarball_url(&url, id)),
                    }),
                    _ => None,
                };
                let latest_evaluation = match (
                    row.evaluation_id,
                    row.evaluation_status,
                    row.evaluation_created_at,
                ) {
                    (Some(id), Some(status), Some(created_at)) => {
                        Some(channel_branch_evaluation_from_parts(
                            id,
                            row.evaluation_commit_hash.as_deref().unwrap_or_default(),
                            status,
                            created_at,
                            &status_counts.get(&id).cloned().unwrap_or_default(),
                        ))
                    }
                    _ => None,
                };
                TaskChannelSummary {
                    name: row.name,
                    display_name: row.display_name,
                    channel_branch: row.channel_branch,
                    url,
                    current_update,
                    latest_evaluation,
                }
            })
            .collect(),
    ))
}
