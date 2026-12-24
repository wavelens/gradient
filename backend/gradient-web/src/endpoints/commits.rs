/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::authorization::{ApiKeyContext, MaybeApiKey, MaybeUser};
use crate::error::{WebError, WebResult};
use crate::extractors::Path;
use crate::lookup::require;
use crate::resource::Resource;
use axum::extract::State;
use axum::{Extension, Json};
use gradient_core::ServerState;
use gradient_types::*;
use std::collections::HashSet;
use std::sync::Arc;

/// Anything unreachable is mapped to `404`. The endpoint must never confirm or deny a commit the
/// caller cannot see.
#[utoipa::path(
    get,
    path = "/commits/{commit}",
    operation_id = "getCommit",
    tag = "commits",
    summary = "Get commit",
    description = "Returns commit metadata (message, hash, author). Visibility follows the\ncommit's reachability: the caller must be a member of a project\nthat owns an evaluation (or direct build) referencing the commit, or\nthat project must be public. Anonymous callers may read commits\nreachable through public projects only. All other cases return\n`404` so existence isn't leaked.",
    params(("commit" = CommitId, Path)),
    responses((status = OK, description = "Commit", body = gradient_api_types::Commit), WebError)
)]
pub async fn get_commit(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(MaybeApiKey(api_key)): Extension<MaybeApiKey>,
    Path(commit_id): Path<CommitId>,
) -> WebResult<Json<BaseResponse<gradient_api_types::Commit>>> {
    let commit = require::<ECommit>(&state.web_db, commit_id).await?;

    let evaluations = gradient_db::evaluations::of_commit(&state.web_db, commit_id).await?;

    if evaluations.is_empty() {
        return Err(WebError::not_found(Resource::Commit));
    }

    let mut project_ids: HashSet<ProjectId> = HashSet::new();

    let task_ids: Vec<TaskId> = evaluations.iter().filter_map(|e| e.task).collect();
    if !task_ids.is_empty() {
        let tasks = gradient_db::tasks::with_ids(&state.web_db, &task_ids).await?;
        project_ids.extend(tasks.into_iter().map(|p| p.project));
    }

    if project_ids.is_empty() {
        return Err(WebError::not_found(Resource::Commit));
    }

    let project_id_vec: Vec<ProjectId> = project_ids.into_iter().collect();

    let projects = gradient_db::projects::with_ids(&state.web_db, &project_id_vec).await?;

    let any_public = projects.iter().any(|o| o.public);

    let accessible = if any_public {
        true
    } else if let Some(user) = &maybe_user {
        let visible = api_key
            .as_ref()
            .and_then(ApiKeyContext::visible_project_ids);
        let projects = project_id_vec
            .into_iter()
            .filter(|id| visible.as_ref().is_none_or(|visible| visible.contains(id)))
            .collect();
        gradient_db::projects::access_of_user_in(&state.web_db, user.id, projects)
            .await?
            .is_some()
    } else {
        false
    };

    if !accessible {
        return Err(WebError::not_found(Resource::Commit));
    }

    Ok(Json(BaseResponse {
        error: false,
        message: commit.into(),
    }))
}
