/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::{
    CreateGitHostConnectionRequest, GitHostConnectionReaderScope, GitHostConnectionResponse,
    GitHostConnectionSummary, GitHostConnectionTaskResponse, GitHostConnectionTestResponse,
    IncomingWebhookDeliveryResponse, PatchGitHostConnectionRequest,
    repository_grant_list_create_delete::{
        self, CreateRepositoryGrantRequest, RepositoryGrantResponse,
    },
};
use crate::audit::Audit;
use crate::error::{WebError, WebResult};
use crate::extractors::{JsonBody, Path};
use crate::helpers::ok_json;
use axum::extract::State;
use axum::{Extension, Json};
use gradient_core::ServerState;
use gradient_db::git_host_connections::GitHostConnectionOwnerByDatabaseId as Owner;
use gradient_types::*;
use std::sync::Arc;

#[utoipa::path(
    get,
    path = "/git-host-connections",
    operation_id = "listInstanceGitHostConnections",
    tag = "admin",
    summary = "List instance git host connections",
    description = "List the Git host connections of the instance. Each installation of a GitHub App has one. Every project can use them.",
    responses((status = OK, description = "Instance Connection", body = Vec<GitHostConnectionSummary>), WebError)
)]
pub async fn list_instance_git_host_connections(
    State(state): State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
) -> WebResult<Json<BaseResponse<Vec<GitHostConnectionSummary>>>> {
    Ok(ok_json(
        super::summaries_of_owner(
            &state.web_db,
            &GitHostConnectionReaderScope::new(&user, None),
            Owner::Instance,
            &super::SummaryOptions {
                serve_url: &state.config.server.serve_url,
                repository: None,
            },
            true,
        )
        .await?,
    ))
}

#[utoipa::path(
    put,
    path = "/git-host-connections",
    operation_id = "createInstanceGitHostConnection",
    tag = "admin",
    summary = "Create instance git host connection",
    description = "Create a Git host connection for the instance. Set `git_host_type` to `github` for an installation of a GitHub App. Pass the `installation_id` of that installation. The connection name is `github-<account>`.",
    request_body = CreateGitHostConnectionRequest,
    responses((status = OK, description = "Connection created", body = GitHostConnectionResponse), WebError)
)]
pub async fn create_instance_git_host_connection(
    State(state): State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    audit: Audit,
    JsonBody(body): JsonBody<CreateGitHostConnectionRequest>,
) -> WebResult<Json<BaseResponse<GitHostConnectionResponse>>> {
    Ok(ok_json(
        super::create(
            &state.ci(),
            Owner::Instance,
            &GitHostConnectionReaderScope::new(&user, None),
            body,
            &audit,
        )
        .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/git-host-connections/{id}",
    operation_id = "getInstanceGitHostConnection",
    tag = "admin",
    summary = "Get instance git host connection",
    params(("id" = GitHostConnectionId, Path)),
    responses((status = OK, description = "Connection", body = GitHostConnectionResponse), WebError)
)]
pub async fn get_instance_git_host_connection(
    State(state): State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Path(id): Path<GitHostConnectionId>,
) -> WebResult<Json<BaseResponse<GitHostConnectionResponse>>> {
    let row = super::load_of_owner(&state.web_db, Owner::Instance, id).await?;
    Ok(ok_json(
        super::response(
            &state.web_db,
            &GitHostConnectionReaderScope::new(&user, None),
            &state.config.server.serve_url,
            row,
        )
        .await?,
    ))
}

#[utoipa::path(
    patch,
    path = "/git-host-connections/{id}",
    operation_id = "patchInstanceGitHostConnection",
    tag = "admin",
    summary = "Update instance git host connection",
    description = "Update a connection to a Git host. Omitted fields keep their current values. Use an empty `access_token` or `base_url` to clear that field. Changes to the scheme, host, or port in `base_url` remove the stored access token, its refresh token, its expiry, and the webhook secret. Changes to `git_host_type` also remove those values. Requests store the `access_token` or `secret` that they carry. Connections that receive events and have no new `secret` get a new webhook secret. Responses show that secret once in `generated_secret`. Requests to a GitHub App connection can change only `auto_add_project`. Requests to a connection that declarative state manages fail.",
    params(("id" = GitHostConnectionId, Path)),
    request_body = PatchGitHostConnectionRequest,
    responses((status = OK, description = "Connection updated", body = GitHostConnectionResponse), WebError)
)]
pub async fn patch_instance_git_host_connection(
    State(state): State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Path(id): Path<GitHostConnectionId>,
    audit: Audit,
    JsonBody(body): JsonBody<PatchGitHostConnectionRequest>,
) -> WebResult<Json<BaseResponse<GitHostConnectionResponse>>> {
    Ok(ok_json(
        super::patch(
            &state.ci(),
            Owner::Instance,
            &GitHostConnectionReaderScope::new(&user, None),
            id,
            body,
            &audit,
        )
        .await?,
    ))
}

#[utoipa::path(
    delete,
    path = "/git-host-connections/{id}",
    operation_id = "deleteInstanceGitHostConnection",
    tag = "admin",
    summary = "Delete instance git host connection",
    description = "Delete a connection to a Git host for the instance. Removal of a connection for a GitHub App doesn't uninstall the App on GitHub. The next install webhook can add it again.",
    params(("id" = GitHostConnectionId, Path)),
    responses((status = OK, description = "Deleted", body = bool, content_type = "application/json"), WebError)
)]
pub async fn delete_instance_git_host_connection(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<GitHostConnectionId>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<bool>>> {
    super::delete(&state.web_db, Owner::Instance, id, &audit).await?;
    Ok(ok_json(true))
}

#[utoipa::path(
    get,
    path = "/git-host-connections/{id}/repository-grants",
    operation_id = "listInstanceGitHostConnectionRepositoryGrants",
    tag = "admin",
    summary = "List repository grants of an instance git host connection",
    description = "List the repositories where each project can use this instance connection. Grants without `repository_name` apply to all repositories in `repository_owner`.",
    params(("id" = GitHostConnectionId, Path)),
    responses((status = OK, description = "Repository Grants", body = Vec<RepositoryGrantResponse>), WebError)
)]
pub async fn list_instance_git_host_connection_repository_grants(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<GitHostConnectionId>,
) -> WebResult<Json<BaseResponse<Vec<RepositoryGrantResponse>>>> {
    Ok(ok_json(
        repository_grant_list_create_delete::list(&state.web_db, Owner::Instance, id).await?,
    ))
}

#[utoipa::path(
    put,
    path = "/git-host-connections/{id}/repository-grants",
    operation_id = "createInstanceGitHostConnectionRepositoryGrant",
    tag = "admin",
    summary = "Create repository grant for an instance git host connection",
    description = "Let tasks of `project` use this instance connection on repository `repository_owner/repository_name`. Omit `repository_name` to grant all repositories of the owner. Both parts stay lowercase in Gradient. Existing grants give a 409 response.",
    params(("id" = GitHostConnectionId, Path)),
    request_body = CreateRepositoryGrantRequest,
    responses((status = OK, description = "Created the repository grant.", body = RepositoryGrantResponse), WebError)
)]
pub async fn create_repository_grant_for_instance_git_host_connection(
    State(state): State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Path(id): Path<GitHostConnectionId>,
    audit: Audit,
    JsonBody(body): JsonBody<CreateRepositoryGrantRequest>,
) -> WebResult<Json<BaseResponse<RepositoryGrantResponse>>> {
    Ok(ok_json(
        repository_grant_list_create_delete::create(
            &state.web_db,
            Owner::Instance,
            id,
            user.id,
            body,
            &audit,
        )
        .await?,
    ))
}

#[utoipa::path(
    delete,
    path = "/git-host-connections/{id}/repository-grants/{grant}",
    operation_id = "deleteInstanceGitHostConnectionRepositoryGrant",
    tag = "admin",
    summary = "Delete repository grant of an instance git host connection",
    description = "Remove the repository permission. Project tasks can no longer use the connection to that repository.",
    params(("id" = GitHostConnectionId, Path), ("grant" = GitHostConnectionRepositoryGrantId, Path)),
    responses((status = OK, description = "Deleted", body = bool, content_type = "application/json"), WebError)
)]
pub async fn delete_instance_git_host_connection_repository_grant(
    State(state): State<Arc<ServerState>>,
    Path((id, grant)): Path<(GitHostConnectionId, GitHostConnectionRepositoryGrantId)>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<bool>>> {
    repository_grant_list_create_delete::delete(&state.web_db, Owner::Instance, id, grant, &audit)
        .await?;
    Ok(ok_json(true))
}

#[utoipa::path(
    get,
    path = "/git-host-connections/{id}/deliveries",
    operation_id = "listInstanceGitHostConnectionDeliveries",
    tag = "admin",
    summary = "List incoming webhook deliveries",
    description = "List the latest 50 webhook deliveries that reached the connection, newest first. Show the HTTP status and result that Gradient returned.",
    params(("id" = GitHostConnectionId, Path)),
    responses((status = OK, description = "Delivery, newest first", body = Vec<IncomingWebhookDeliveryResponse>), WebError)
)]
pub async fn list_instance_git_host_connection_deliveries(
    State(state): State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Path(id): Path<GitHostConnectionId>,
) -> WebResult<Json<BaseResponse<Vec<IncomingWebhookDeliveryResponse>>>> {
    Ok(ok_json(
        super::deliveries(
            &state.web_db,
            &GitHostConnectionReaderScope::new(&user, None),
            Owner::Instance,
            id,
            true,
        )
        .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/git-host-connections/{id}/tasks",
    operation_id = "listInstanceGitHostConnectionTasks",
    tag = "admin",
    summary = "List tasks that use a connection",
    description = "List tasks for all projects that use the instance connection.",
    params(("id" = GitHostConnectionId, Path)),
    responses((status = OK, description = "Tasks that use a connection", body = Vec<GitHostConnectionTaskResponse>), WebError)
)]
pub async fn list_instance_git_host_connection_tasks(
    State(state): State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Path(id): Path<GitHostConnectionId>,
) -> WebResult<Json<BaseResponse<Vec<GitHostConnectionTaskResponse>>>> {
    let connection = super::load_of_owner(&state.web_db, Owner::Instance, id).await?;
    Ok(ok_json(
        super::tasks_using_connection_visible_to_reader(
            &state.web_db,
            connection.id,
            &GitHostConnectionReaderScope::new(&user, None),
        )
        .await?,
    ))
}

#[utoipa::path(
    post,
    path = "/git-host-connections/{id}/test",
    operation_id = "testInstanceGitHostConnection",
    tag = "admin",
    summary = "Test connection",
    description = "Sign in to the Git host with the credentials for the instance connection. Return the account name after a successful sign-in. Return the reason for a failed sign-in.",
    params(("id" = GitHostConnectionId, Path)),
    responses((status = OK, description = "Sign-in result", body = GitHostConnectionTestResponse), WebError)
)]
pub async fn test_instance_git_host_connection(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<GitHostConnectionId>,
) -> WebResult<Json<BaseResponse<GitHostConnectionTestResponse>>> {
    Ok(ok_json(
        super::test(&state.ci(), Owner::Instance, id).await?,
    ))
}
