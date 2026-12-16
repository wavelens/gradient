/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::audit::Audit;
use crate::endpoints::api_key;
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::ok_json;
use crate::scope::{ProjectScope, Requires, can};
use axum::extract::State;
use axum::{Extension, Json};
use gradient_api_types::{ApiKeyInfo, CreateApiKeyRequest, PatchApiKeyRequest};
use gradient_core::ServerState;
use gradient_types::*;
use std::sync::Arc;

#[utoipa::path(
    get,
    path = "/projects/{project}/api-keys",
    operation_id = "getProjectKeys",
    tag = "projects",
    summary = "List project API keys",
    description = "List the API keys that belong to a project. These keys have no user. The caller needs the project permission `manageProjectApiAndLoginKeys` and a session.",
    params(("project" = String, Path)),
    responses((status = OK, description = "Project API keys", body = Vec<ApiKeyInfo>), WebError)
)]
pub async fn list_project_keys(
    ProjectScope { project, db, .. }: ProjectScope<Requires<can::ManageProjectApiAndLoginKeys>>,
) -> WebResult<Json<BaseResponse<Vec<ApiKeyInfo>>>> {
    Ok(ok_json(
        api_key::list_keys_for_owner(&db.web_db, ApiKeyOwner::Project(project.id)).await?,
    ))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/api-keys",
    operation_id = "createProjectKey",
    tag = "projects",
    summary = "Create a project API key",
    description = "Create an API key for a project. The key doesn't belong to a user. The key can reach only this project and the linked caches of the project. Set permissions in `projects` and `caches`. Requests with server-wide permissions fail. Requests with `permissions` or `cache_permissions` fail. A key can't hold permissions that the caller doesn't have. Successful calls return the full key with the `GRAD` prefix once. The caller needs the project permission `manageProjectApiAndLoginKeys` and a session.",
    params(("project" = String, Path)),
    request_body = CreateApiKeyRequest,
    responses((status = OK, description = "New API key", body = String, content_type = "application/json"), WebError)
)]
pub async fn create_project_api_key(
    ProjectScope { project, user, .. }: ProjectScope<Requires<can::ManageProjectApiAndLoginKeys>>,
    State(state): State<Arc<ServerState>>,
    audit: Audit,
    Extension(session): Extension<MSession>,
    JsonBody(body): JsonBody<CreateApiKeyRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let secret = api_key::create_key_for_owner(
        &state.db(),
        &audit,
        ApiKeyOwner::Project(project.id),
        &user,
        &session,
        body,
    )
    .await?;
    Ok(ok_json(secret))
}

#[utoipa::path(
    patch,
    path = "/projects/{project}/api-keys/{api_id}",
    operation_id = "patchProjectKey",
    tag = "projects",
    summary = "Update a project API key",
    description = "Edit the name of a project key, its permissions, its project and cache entries and its allowed IP addresses. The same limits apply as for a new project key. The caller needs the project permission `manageProjectApiAndLoginKeys` and a session.",
    params(("project" = String, Path), ("api_id" = ApiId, Path)),
    request_body = PatchApiKeyRequest,
    responses((status = OK, description = "Updated key", body = ApiKeyInfo), WebError)
)]
pub async fn update_api_key(
    ProjectScope {
        project,
        user,
        params,
        ..
    }: ProjectScope<Requires<can::ManageProjectApiAndLoginKeys>>,
    State(state): State<Arc<ServerState>>,
    audit: Audit,
    JsonBody(body): JsonBody<PatchApiKeyRequest>,
) -> WebResult<Json<BaseResponse<ApiKeyInfo>>> {
    let info = api_key::update_api_key(
        &state.db(),
        &audit,
        ApiKeyOwner::Project(project.id),
        &user,
        params.param("api_id")?,
        body,
    )
    .await?;
    Ok(ok_json(info))
}

#[utoipa::path(
    delete,
    path = "/projects/{project}/api-keys/{api_id}",
    operation_id = "deleteProjectKey",
    tag = "projects",
    summary = "Delete a project API key",
    description = "Delete a project key. Requests to delete a state-managed key fail. The caller needs the project permission `manageProjectApiAndLoginKeys` and a session.",
    params(("project" = String, Path), ("api_id" = ApiId, Path)),
    responses((status = OK, description = "Key deleted", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_project_api_key(
    ProjectScope {
        project,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::ManageProjectApiAndLoginKeys>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    let key = api_key::load_owned_api_key(
        &db.web_db,
        ApiKeyOwner::Project(project.id),
        params.param("api_id")?,
    )
    .await?;
    api_key::delete_api_key(&db.web_db, &audit, key).await?;
    Ok(ok_json("API-Key deleted".to_string()))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/api-keys/{api_id}/revoke",
    operation_id = "revokeProjectKey",
    tag = "projects",
    summary = "Revoke a project API key",
    description = "Mark a project key as revoked without deleting the key. Revoked keys fail authentication immediately. The caller needs the project permission `manageProjectApiAndLoginKeys` and a session.",
    params(("project" = String, Path), ("api_id" = ApiId, Path)),
    responses((status = OK, description = "Key revoked", body = String, content_type = "application/json"), WebError)
)]
pub async fn revoke_api_key(
    ProjectScope {
        project,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::ManageProjectApiAndLoginKeys>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    Ok(ok_json(
        api_key::revoke_api_key(
            &db.web_db,
            &audit,
            ApiKeyOwner::Project(project.id),
            params.param("api_id")?,
        )
        .await?,
    ))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/api-keys/{api_id}/regenerate",
    operation_id = "regenerateProjectKey",
    tag = "projects",
    summary = "Regenerate a project API key",
    description = "Replace the secret of a project key and return the new full key once. Requests that use the old secret fail immediately. The caller needs the project permission `manageProjectApiAndLoginKeys` and a session.",
    params(("project" = String, Path), ("api_id" = ApiId, Path)),
    responses((status = OK, description = "New API key", body = String, content_type = "application/json"), WebError)
)]
pub async fn regenerate_key(
    ProjectScope {
        project,
        user,
        params,
        ..
    }: ProjectScope<Requires<can::ManageProjectApiAndLoginKeys>>,
    State(state): State<Arc<ServerState>>,
    audit: Audit,
    Extension(session): Extension<MSession>,
) -> WebResult<Json<BaseResponse<String>>> {
    let secret = api_key::replace_api_key_secret(
        &state.db(),
        &audit,
        ApiKeyOwner::Project(project.id),
        &user,
        &session,
        params.param("api_id")?,
    )
    .await?;
    Ok(ok_json(secret))
}
