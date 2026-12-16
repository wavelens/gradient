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
use crate::scope::{CacheScope, Requires, can};
use axum::extract::State;
use axum::{Extension, Json};
use gradient_api_types::{ApiKeyInfo, CreateApiKeyRequest, PatchApiKeyRequest};
use gradient_core::ServerState;
use gradient_types::*;
use std::sync::Arc;

#[utoipa::path(
    get,
    path = "/caches/{cache}/api-keys",
    operation_id = "getCacheKeys",
    tag = "caches",
    summary = "List cache API keys",
    description = "List the API keys that belong to a cache. The keys have no user. Callers need cache permission `manageCacheKeys` and a session.",
    params(("cache" = String, Path)),
    responses((status = OK, description = "Cache API keys", body = Vec<ApiKeyInfo>), WebError)
)]
pub async fn list_cache_keys(
    CacheScope { cache, db, .. }: CacheScope<Requires<can::ManageCacheKeys>>,
) -> WebResult<Json<BaseResponse<Vec<ApiKeyInfo>>>> {
    Ok(ok_json(
        api_key::list_keys_for_owner(&db.web_db, ApiKeyOwner::Cache(cache.id)).await?,
    ))
}

#[utoipa::path(
    post,
    path = "/caches/{cache}/api-keys",
    operation_id = "createCacheKey",
    tag = "caches",
    summary = "Create a cache API key",
    description = "Create an API key for a cache, not for a user. The key can access only this cache. Put the key permissions in `caches`. Requests with `permissions`, `cache_permissions`, `projects` or server-wide permissions fail. A key cannot hold permissions that the caller doesn't hold. Successful calls return the full key with the `GRAD` prefix once. The caller needs the cache permission `manageCacheKeys` and a session.",
    params(("cache" = String, Path)),
    request_body = CreateApiKeyRequest,
    responses((status = OK, description = "New API key", body = String, content_type = "application/json"), WebError)
)]
pub async fn create_cache_key(
    CacheScope { cache, user, .. }: CacheScope<Requires<can::ManageCacheKeys>>,
    State(state): State<Arc<ServerState>>,
    audit: Audit,
    Extension(session): Extension<MSession>,
    JsonBody(body): JsonBody<CreateApiKeyRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let secret = api_key::create_key_for_owner(
        &state.db(),
        &audit,
        ApiKeyOwner::Cache(cache.id),
        &user,
        &session,
        body,
    )
    .await?;
    Ok(ok_json(secret))
}

#[utoipa::path(
    patch,
    path = "/caches/{cache}/api-keys/{api_id}",
    operation_id = "patchCacheKey",
    tag = "caches",
    summary = "Update a cache API key",
    description = "Edit the name, permissions and allowed IP addresses of a cache key. The same limits apply as for a new cache key. The caller needs the cache permission `manageCacheKeys` and a session.",
    params(("cache" = String, Path), ("api_id" = ApiId, Path)),
    request_body = PatchApiKeyRequest,
    responses((status = OK, description = "Updated key", body = ApiKeyInfo), WebError)
)]
pub async fn update_api_key(
    CacheScope {
        cache,
        user,
        params,
        ..
    }: CacheScope<Requires<can::ManageCacheKeys>>,
    State(state): State<Arc<ServerState>>,
    audit: Audit,
    JsonBody(body): JsonBody<PatchApiKeyRequest>,
) -> WebResult<Json<BaseResponse<ApiKeyInfo>>> {
    let info = api_key::update_api_key(
        &state.db(),
        &audit,
        ApiKeyOwner::Cache(cache.id),
        &user,
        params.param("api_id")?,
        body,
    )
    .await?;
    Ok(ok_json(info))
}

#[utoipa::path(
    delete,
    path = "/caches/{cache}/api-keys/{api_id}",
    operation_id = "deleteCacheKey",
    tag = "caches",
    summary = "Delete a cache API key",
    description = "Delete a cache key. Requests to delete a state-managed key fail. The caller needs the cache permission `manageCacheKeys` and a session.",
    params(("cache" = String, Path), ("api_id" = ApiId, Path)),
    responses((status = OK, description = "Key deleted", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_api_key(
    CacheScope {
        cache, db, params, ..
    }: CacheScope<Requires<can::ManageCacheKeys>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    let key = api_key::load_owned_api_key(
        &db.web_db,
        ApiKeyOwner::Cache(cache.id),
        params.param("api_id")?,
    )
    .await?;
    api_key::delete_api_key(&db.web_db, &audit, key).await?;
    Ok(ok_json("API-Key deleted".to_string()))
}

#[utoipa::path(
    post,
    path = "/caches/{cache}/api-keys/{api_id}/revoke",
    operation_id = "revokeCacheKey",
    tag = "caches",
    summary = "Revoke a cache API key",
    description = "Mark a cache key as revoked without deleting it. Revoked keys fail authentication immediately. The caller needs the cache permission `manageCacheKeys` and a session.",
    params(("cache" = String, Path), ("api_id" = ApiId, Path)),
    responses((status = OK, description = "Key revoked", body = String, content_type = "application/json"), WebError)
)]
pub async fn revoke_api_key(
    CacheScope {
        cache, db, params, ..
    }: CacheScope<Requires<can::ManageCacheKeys>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    Ok(ok_json(
        api_key::revoke_api_key(
            &db.web_db,
            &audit,
            ApiKeyOwner::Cache(cache.id),
            params.param("api_id")?,
        )
        .await?,
    ))
}

#[utoipa::path(
    post,
    path = "/caches/{cache}/api-keys/{api_id}/regenerate",
    operation_id = "regenerateCacheKey",
    tag = "caches",
    summary = "Regenerate a cache API key",
    description = "Replace the secret of a cache key and return the new full key once. Requests with the old secret fail immediately. The caller needs the cache permission `manageCacheKeys` and a session.",
    params(("cache" = String, Path), ("api_id" = ApiId, Path)),
    responses((status = OK, description = "New API key", body = String, content_type = "application/json"), WebError)
)]
pub async fn regenerate_api_key(
    CacheScope {
        cache,
        user,
        params,
        ..
    }: CacheScope<Requires<can::ManageCacheKeys>>,
    State(state): State<Arc<ServerState>>,
    audit: Audit,
    Extension(session): Extension<MSession>,
) -> WebResult<Json<BaseResponse<String>>> {
    let secret = api_key::replace_api_key_secret(
        &state.db(),
        &audit,
        ApiKeyOwner::Cache(cache.id),
        &user,
        &session,
        params.param("api_id")?,
    )
    .await?;
    Ok(ok_json(secret))
}
