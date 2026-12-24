/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{Caller, caller_cache_mask};
use crate::audit::{Audit, changed_fields};
use crate::authorization::{ApiKeyContext, MaybeUser, can_disconnect, session_claims};
use crate::endpoints::api_key::{self, fmt_dt};
use crate::error::{WebError, WebResult, require_create_permission};
use crate::extractors::{JsonBody, Path, Query};
use crate::helpers::{OptionExt, listings_restricted_for_user, ok_json, paginate};
use crate::lookup::require;
use crate::permissions::{
    available_cache_permissions, available_permissions, available_server_permissions,
    cache_mask_to_wire, project_permission_mask_to_wire_names,
};
use crate::refusal::{Change, Refusal, RefusalStatus, SharedRefusal};
use crate::resource::Resource;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::{Extension, Json};
use gradient_core::LoginMethods;
use gradient_db::WebDb;
use gradient_db::lookup::by_ids;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;

use chrono::Duration;
use gradient_core::ServerState;
use gradient_types::input::{validate_email, validate_username};
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

use super::password::{send_credentials_changed_mail, verify_current_password};
use crate::password_hashing_and_wrong_sign_in_attempts::PasswordAttemptLimit;
pub use gradient_api_types::{
    ApiKeyCachePermission, ApiKeyInfo, ApiKeyPermissionsResponse, ApiKeyRequest, AuditLogEntry,
    ConnectedLoginProvider, CreateApiKeyRequest, DeleteUserRequest, GetUserSettingsResponse,
    PatchApiKeyRequest, PatchUserSettingsRequest, ProjectPermissions, SessionInfo,
    UserInfoResponse,
};

#[derive(Debug, thiserror::Error)]
enum UserRefusal {
    #[error("Username confirmation required")]
    UsernameConfirmationRequired,
    #[error("Username confirmation does not match")]
    UsernameConfirmationMismatch,
    #[error(
        "Cannot modify profile of an OIDC user. Your profile is managed by your identity provider."
    )]
    ModifyOidcUserProfile,
    #[error(
        "This account can't be deleted because it created these objects: {objects}. Delete them first."
    )]
    UserHasCreatedObjects { objects: String },
    #[error("Invalid version '{version}'.")]
    InvalidVersion { version: String },
}

impl Refusal for UserRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::UsernameConfirmationRequired
            | Self::UsernameConfirmationMismatch
            | Self::ModifyOidcUserProfile => RefusalStatus::Forbidden,
            Self::UserHasCreatedObjects { .. } => RefusalStatus::Conflict,
            Self::InvalidVersion { .. } => RefusalStatus::BadRequest,
        }
    }
}

fn build_user_info_response_from_user_row_and_cache_creation_permission(
    user: &MUser,
    can_create_cache: bool,
) -> UserInfoResponse {
    UserInfoResponse {
        id: user.id.to_string(),
        username: user.username.clone(),
        name: user.name.clone(),
        email: user.email.clone(),
        email_verified: user.email_verified,
        superuser: user.superuser,
        last_seen_version: user.last_seen_version.clone(),
        can_create_cache,
    }
}

#[derive(Deserialize, Debug, utoipa::ToSchema)]
pub struct SeenVersionRequest {
    pub version: String,
}

fn is_version(version: &str) -> bool {
    (1..=64).contains(&version.len())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
}

#[derive(Serialize, Debug, utoipa::ToSchema)]
pub struct ApiKeyVisibleProjectOrCacheWithPermissions {
    pub name: String,
    pub display_name: String,
    pub permissions: Vec<&'static str>,
}

#[derive(Serialize, Debug, utoipa::ToSchema)]
pub struct ApiKeyVisibleProjectsAndCachesWithPermissionsResponse {
    pub projects: Vec<ApiKeyVisibleProjectOrCacheWithPermissions>,
    pub caches: Vec<ApiKeyVisibleProjectOrCacheWithPermissions>,
    pub create_project: bool,
}

fn build_session_info_from_login_session_row_marking_if_current(
    session: MSession,
    current_session: Option<SessionId>,
) -> SessionInfo {
    SessionInfo {
        id: session.id.to_string(),
        user_agent: session.user_agent,
        ip: session.ip,
        created_at: fmt_dt(session.created_at),
        last_used_at: fmt_dt(session.last_used_at),
        expires_at: fmt_dt(session.expires_at),
        remember_me: session.remember_me,
        current: Some(session.id) == current_session,
        is_cli_device_sign_in_session: session.is_cli_device_sign_in_session,
    }
}

fn build_get_user_settings_response_from_user_login_identities_and_login_methods(
    user: &MUser,
    identities: &[MUserIdentity],
    methods: &LoginMethods,
    scim_enabled: bool,
) -> GetUserSettingsResponse {
    let has_password = user.password.is_some();
    GetUserSettingsResponse {
        is_oidc: has_oidc_identity(identities, methods),
        has_password,
        login_providers: methods
            .providers
            .iter()
            .map(|p| ConnectedLoginProvider {
                id: p.id().to_owned(),
                label: p.label().to_owned(),
                connected: identities.iter().any(|i| i.issuer == p.issuer()),
                can_disconnect: can_disconnect(methods, has_password, identities, p.issuer()),
            })
            .collect(),
        managed: is_managed_by_scim_or_state_file(user, scim_enabled),
        username: user.username.clone(),
        name: user.name.clone(),
        email: user.email.clone(),
        pending_email: user.pending_email.clone(),
    }
}

pub(super) fn is_managed_by_scim_or_state_file(user: &MUser, scim_enabled: bool) -> bool {
    user.managed
        && (scim_enabled || user.account_origin != AccountOrigin::ScimProvisionedByIdentityProvider)
}

fn has_oidc_identity(identities: &[MUserIdentity], methods: &LoginMethods) -> bool {
    identities
        .iter()
        .any(|i| !methods.providers.iter().any(|p| p.issuer() == i.issuer))
}

#[derive(Serialize, Deserialize, Debug, utoipa::ToSchema)]
pub struct UserSearchResult {
    pub id: String,
    pub username: String,
    pub name: String,
}

impl From<MUser> for UserSearchResult {
    fn from(user: MUser) -> Self {
        Self {
            id: user.id.to_string(),
            username: user.username,
            name: user.name,
        }
    }
}

#[utoipa::path(
    get,
    path = "/user/search",
    operation_id = "searchUsers",
    tag = "user",
    summary = "Search users by username",
    description = "Return up to 10 active users whose usernames contain the query. No users match an empty query. The `trust.restrictListings` server option can limit matches to exact usernames or email addresses. Superusers always search all accounts, including inactive accounts.",
    params(("q" = Option<String>, Query)),
    responses((status = OK, description = "Matching users", body = Vec<UserSearchResult>), WebError)
)]
pub async fn get_search(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Query(params): Query<HashMap<String, String>>,
) -> WebResult<Json<BaseResponse<Vec<UserSearchResult>>>> {
    let q = params.get("q").map(|q| q.trim()).unwrap_or_default();
    if q.is_empty() {
        return Ok(ok_json(Vec::new()));
    }

    let users = if listings_restricted_for_user(&state.config, &user) {
        gradient_db::users::search_by_exact_match(&state.web_db, q).await?
    } else {
        gradient_db::users::search_by_username(&state.web_db, q, user.superuser, 10).await?
    };

    let results = users.into_iter().map(UserSearchResult::from).collect();

    Ok(ok_json(results))
}

#[utoipa::path(
    get,
    path = "/user",
    operation_id = "getUser",
    tag = "user",
    summary = "Get current user",
    description = "Return the id, username, display name and email address of the signed-in user. Return `null` for a request with no session cookie and no API key. Return `401` for a rejected session or API key.",
    responses((status = OK, description = "User info", body = Option<UserInfoResponse>), WebError)
)]
pub async fn get(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(user)): Extension<MaybeUser>,
) -> WebResult<Json<BaseResponse<Option<UserInfoResponse>>>> {
    let Some(user) = user else {
        return Ok(ok_json(None));
    };
    let can_create_cache = state
        .extensions
        .cache_creation_limit
        .allows_another_cache(&user)
        .await?;

    Ok(ok_json(Some(
        build_user_info_response_from_user_row_and_cache_creation_permission(
            &user,
            can_create_cache,
        ),
    )))
}

#[utoipa::path(
    put,
    path = "/user/whats-new",
    operation_id = "putUserSeenVersion",
    tag = "user",
    summary = "Mark release notes as seen",
    description = "Stores the version whose release notes the user saw last. The web UI shows the notes of every newer version once and sends the version it runs here when the user closes them. `last_seen_version` of `GET /user` holds the value and it is empty for an account that never saw any notes.",
    request_body = SeenVersionRequest,
    responses((status = OK, description = "Version stored", body = String, content_type = "application/json"), WebError)
)]
pub async fn put_seen_version(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    JsonBody(body): JsonBody<SeenVersionRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    if !is_version(&body.version) {
        return Err(UserRefusal::InvalidVersion {
            version: body.version,
        }
        .into());
    }

    let mut auser: AUser = user.into();
    auser.last_seen_version = Set(Some(body.version));
    gradient_db::rows::update::<EUser, _>(&state.web_db, auser).await?;

    Ok(ok_json("Version stored".to_string()))
}

#[utoipa::path(
    delete,
    path = "/user",
    operation_id = "deleteUser",
    tag = "user",
    summary = "Delete current user",
    description = "Completely delete the authenticated user and all related data.\nThis request requires re-authentication. Users with password authentication enter their current\npassword in `password`. Users without a password enter\ntheir username as-is in `confirm_username`. Managed users (created in the NixOS configuration) answer `403`.\nRequests fail with `409` while projects, caches, tasks, task actions, webhooks, or connections to Git hosts that the user created still exist.",
    request_body = DeleteUserRequest,
    responses((status = OK, description = "User deleted", body = String, content_type = "application/json"), WebError)
)]
pub(crate) async fn delete(
    state: State<Arc<ServerState>>,
    password_attempt_limit: PasswordAttemptLimit,
    audit: Audit,
    Extension(user): Extension<MUser>,
    JsonBody(body): JsonBody<DeleteUserRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    if is_managed_by_scim_or_state_file(&user, state.config.scim.is_some()) {
        return Err(SharedRefusal::StateManaged(Change::Delete, Resource::User).into());
    }
    if user.password.is_some() {
        verify_current_password(&password_attempt_limit, &user, body.password.clone()).await?;
    } else {
        let confirm = body
            .confirm_username
            .as_ref()
            .ok_or(UserRefusal::UsernameConfirmationRequired)?;
        if confirm != &user.username {
            return Err(UserRefusal::UsernameConfirmationMismatch.into());
        }
    }

    let created =
        gradient_db::user_references::blocking_created_by_references(&state.web_db, user.id)
            .await?;
    if !created.is_empty() {
        return Err(UserRefusal::UserHasCreatedObjects {
            objects: created
                .iter()
                .map(|object| format!("{} {}", object.kind, object.name))
                .collect::<Vec<_>>()
                .join(", "),
        }
        .into());
    }

    gradient_db::rows::delete::<EUser, _>(&state.web_db, user).await?;

    audit
        .write(Action::UserDelete, EventOwner::default(), None)
        .await;

    let res = BaseResponse {
        error: false,
        message: "User deleted".to_string(),
    };

    Ok(Json(res))
}

#[utoipa::path(
    get,
    path = "/user/keys/permissions",
    operation_id = "getUserKeyPermissions",
    tag = "user",
    summary = "List API-key permission catalogue",
    description = "Return the full set of features that user-managed API keys can grant.\nCreate/edit dialogs use this list to fill the permission checkboxes. Only superusers see `readSuperuser` and `writeSuperuser` in `server_wide_permissions`.",
    responses((status = OK, description = "Permission catalogue", body = ApiKeyPermissionsResponse), WebError)
)]
pub async fn get_key_permissions(
    Extension(user): Extension<MUser>,
) -> WebResult<Json<BaseResponse<ApiKeyPermissionsResponse>>> {
    Ok(ok_json(ApiKeyPermissionsResponse {
        available_permissions: available_permissions(),
        available_cache: available_cache_permissions(),
        server_wide_permissions: available_server_permissions(user.superuser),
    }))
}

#[utoipa::path(
    get,
    path = "/user/keys",
    operation_id = "getUserKeys",
    tag = "user",
    summary = "List API keys",
    description = "Returns all API keys belonging to the authenticated user, including\ncreation, last-used, expiry, and revocation timestamps.",
    responses((status = OK, description = "List of API keys", body = Vec<ApiKeyInfo>), WebError)
)]
pub async fn get_keys(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
) -> WebResult<Json<BaseResponse<Vec<ApiKeyInfo>>>> {
    Ok(ok_json(
        api_key::list_keys_for_owner(&state.web_db, ApiKeyOwner::User(user.id)).await?,
    ))
}

#[utoipa::path(
    get,
    path = "/user/keys/{api_id}/reach",
    operation_id = "getUserKeyReach",
    tag = "user",
    summary = "List what an API key can reach",
    description = "The projects and caches that an API key can access and the key's permissions on each. Keys with `permissions` list all projects of their owner. Keys with `cache_permissions` list all caches with a role for the owner. Entries in `projects` and `caches` add one project and one cache. Key permissions can't exceed the current roles of the owner. A change to the owner's roles can change the list. `create_project` is true when the key can call `PUT /projects`. All keys can still read public projects and public caches. Those items don't appear in the list.",
    params(("api_id" = ApiId, Path)),
    responses((status = OK, description = "Projects and caches the key can reach", body = ApiKeyVisibleProjectsAndCachesWithPermissionsResponse), WebError)
)]
pub async fn get_key_visible_projects_and_caches_with_permissions(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Path(api_id): Path<ApiId>,
) -> WebResult<Json<BaseResponse<ApiKeyVisibleProjectsAndCachesWithPermissionsResponse>>> {
    let api_key =
        api_key::load_owned_api_key(&state.web_db, ApiKeyOwner::User(user.id), api_id).await?;

    let key = ApiKeyContext::from_stored_key(
        &api_key,
        gradient_db::api_keys::target_masks(&state.web_db, api_key.id).await?,
    );
    let projects = gradient_db::projects::all_reachable_by_user(
        &state.web_db,
        user.id,
        key.visible_project_ids(),
    )
    .await?;
    let mut grants = gradient_db::access::project_grants(
        &state.web_db,
        user.id,
        projects.iter().map(|project| project.id).collect(),
    )
    .await?;
    let projects = projects
        .into_iter()
        .filter_map(|project| {
            let held = grants.remove(&project.id)?.permissions & key.project_mask(project.id);
            (held != 0).then(|| ApiKeyVisibleProjectOrCacheWithPermissions {
                name: project.name,
                display_name: project.display_name,
                permissions: project_permission_mask_to_wire_names(held),
            })
        })
        .collect();
    let create_project = key.may_create_projects()
        && require_create_permission(state.config.permissions.create_project, &user).is_ok();
    let caches = list_reachable_caches_with_permissions(&state.web_db, &user, &key).await?;

    Ok(ok_json(
        ApiKeyVisibleProjectsAndCachesWithPermissionsResponse {
            projects,
            caches,
            create_project,
        },
    ))
}

async fn list_reachable_caches_with_permissions(
    db: &WebDb,
    user: &MUser,
    key: &ApiKeyContext,
) -> WebResult<Vec<ApiKeyVisibleProjectOrCacheWithPermissions>> {
    let mut masks = gradient_db::access::load_cache_permission_masks_for_user(db, user.id).await?;
    for cache in key.targets.caches.keys() {
        if !masks.contains_key(cache) {
            let held = caller_cache_mask(db, Caller::User(user), *cache, None).await?;
            masks.insert(*cache, held);
        }
    }
    let ids: Vec<CacheId> = masks.keys().copied().collect();
    let mut caches: Vec<ApiKeyVisibleProjectOrCacheWithPermissions> = by_ids::<ECache, _>(db, &ids)
        .await?
        .into_iter()
        .filter_map(|(id, cache)| {
            let held = masks.get(&id).copied().unwrap_or(0) & key.cache_mask(id);
            (held != 0).then(|| ApiKeyVisibleProjectOrCacheWithPermissions {
                name: cache.name,
                display_name: cache.display_name,
                permissions: cache_mask_to_wire(held),
            })
        })
        .collect();
    caches.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(caches)
}

#[utoipa::path(
    post,
    path = "/user/keys",
    operation_id = "createUserKey",
    tag = "user",
    summary = "Create API key",
    description = "Create a new API key. Successful calls return the full key with the `GRAD` prefix once. Later requests don't return the key. Use this value as `Authorization: Bearer GRAD<key>`.\n\nUse `expires_in_days` to expire the key automatically. Omit the field for a key with no expiry. Use `permissions` for all projects of the owner. Use `cache_permissions` for all caches that grant the owner a role.\n\nUse `projects` and `caches` to grant permissions on a single project and cache, with `project` or `cache` as the project or cache name. Each entry can appear at most once.\n\nA key with only `caches` entries can't use project routes. A key can't exceed the owner's permissions in any project or cache.\n\nMembers of a project with a cache subscription can read that cache and create a read-only key for that cache.\n\nGradient services add `viewProject` to every non-empty list of project permissions.\n\nServer-wide permissions can appear only in `permissions` for a key with no `projects` and `caches` entries. Use `createProject` only with an owner that can create projects. Use `readSuperuser` and `writeSuperuser` only with a superuser owner. The key can then use the owner's superuser permissions on GET, HEAD and OPTIONS requests, or on all other requests.",
    request_body = CreateApiKeyRequest,
    responses((status = OK, description = "New API key", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_keys(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    Extension(session): Extension<MSession>,
    JsonBody(body): JsonBody<CreateApiKeyRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let secret = api_key::create_key_for_owner(
        &state.db(),
        &audit,
        ApiKeyOwner::User(user.id),
        &user,
        &session,
        body,
    )
    .await?;
    Ok(ok_json(secret))
}

#[utoipa::path(
    patch,
    path = "/user/keys/{api_id}",
    operation_id = "patchUserKey",
    tag = "user",
    summary = "Update an API key's configurable options",
    description = "Edit the key name, permissions, project and cache entries and allowed IP addresses. The specified lists (`permissions`, `cache_permissions`, `projects`, `caches`) each replace the current list in full. Lists omitted by the request stay unchanged. The full result must pass a new check against the caller's current permissions. An edit with a permission outside the caller's current permissions cannot succeed. State-managed keys stay read-only. Calls with API key authentication can't reach this endpoint. Use a session.",
    params(("api_id" = ApiId, Path)),
    request_body = PatchApiKeyRequest,
    responses((status = OK, description = "Updated key", body = ApiKeyInfo), WebError)
)]
pub async fn patch_key(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    Path(api_id): Path<ApiId>,
    JsonBody(body): JsonBody<PatchApiKeyRequest>,
) -> WebResult<Json<BaseResponse<ApiKeyInfo>>> {
    let info = api_key::update_api_key(
        &state.db(),
        &audit,
        ApiKeyOwner::User(user.id),
        &user,
        api_id,
        body,
    )
    .await?;
    Ok(ok_json(info))
}

#[utoipa::path(
    delete,
    path = "/user/keys",
    operation_id = "deleteUserKey",
    tag = "user",
    summary = "Delete API key",
    description = "Deletes the API key with the given name. State-managed keys cannot be deleted.",
    request_body = ApiKeyRequest,
    responses((status = OK, description = "Key deleted", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_keys(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    JsonBody(body): JsonBody<ApiKeyRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let key = gradient_db::api_keys::by_owner_and_name(
        &state.web_db,
        ApiKeyOwner::User(user.id),
        &body.name,
    )
    .await?
    .or_not_found(Resource::ApiKey)?;
    api_key::delete_api_key(&state.web_db, &audit, key).await?;
    Ok(ok_json("API-Key deleted".to_string()))
}

#[utoipa::path(
    post,
    path = "/user/keys/{api_id}/revoke",
    operation_id = "revokeUserKey",
    tag = "user",
    summary = "Revoke an API key",
    description = "Marks the key as revoked without deleting the row, so audit trails are\npreserved. A revoked key fails authentication immediately.",
    params(("api_id" = ApiId, Path)),
    responses((status = OK, description = "Key revoked", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_key_revoke(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    Path(api_id): Path<ApiId>,
) -> WebResult<Json<BaseResponse<String>>> {
    Ok(ok_json(
        api_key::revoke_api_key(&state.web_db, &audit, ApiKeyOwner::User(user.id), api_id).await?,
    ))
}

#[utoipa::path(
    post,
    path = "/user/keys/{api_id}/regenerate",
    operation_id = "regenerateUserKey",
    tag = "user",
    summary = "Regenerate an API key",
    description = "Replace the key secret. The name, permissions, project and cache entries, allowed IPs and expiry stay the same. Requests with the old secret fail right away. Clients receive the new full key (with the `GRAD` prefix) one time. Requests to regenerate revoked keys, expired keys or state-managed keys fail. Calls that use API key authentication cannot reach this endpoint. Use a session instead.",
    params(("api_id" = ApiId, Path)),
    responses((status = OK, description = "New API key", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_key_regenerate(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    Extension(session): Extension<MSession>,
    Path(api_id): Path<ApiId>,
) -> WebResult<Json<BaseResponse<String>>> {
    let secret = api_key::replace_api_key_secret(
        &state.db(),
        &audit,
        ApiKeyOwner::User(user.id),
        &user,
        &session,
        api_id,
    )
    .await?;
    Ok(ok_json(secret))
}

type PaginatedSessionInfo = Paginated<SessionInfo>;

#[utoipa::path(
    get,
    path = "/user/sessions",
    operation_id = "getUserSessions",
    tag = "user",
    summary = "List active sessions",
    description = "Return one page of sessions for the caller that are not revoked and not expired. List the session that this request came from first. List other sessions by last used time, newest first. Entries include the user agent and IP from sign-in, plus a ``current`` flag for the session that this request came from.",
    params(PaginationParams),
    responses((status = OK, description = "Active sessions", body = PaginatedSessionInfo), WebError)
)]
pub async fn get_sessions(
    state: State<Arc<ServerState>>,
    headers: HeaderMap,
    Extension(user): Extension<MUser>,
    Query(params): Query<PaginationParams>,
) -> WebResult<Json<BaseResponse<Paginated<SessionInfo>>>> {
    let current_session_id = session_claims(&state.jwt_secret, &headers).map(|claims| claims.jti);
    let listing = paginate(
        gradient_db::sessions::active_sessions_of_user(
            user.id,
            current_session_id,
            gradient_types::now(),
        ),
        &state.web_db,
        &params,
    )
    .await?
    .map(|session| {
        build_session_info_from_login_session_row_marking_if_current(session, current_session_id)
    });

    Ok(ok_json(listing))
}

#[utoipa::path(
    delete,
    path = "/user/sessions/{session_id}",
    operation_id = "deleteUserSession",
    tag = "user",
    summary = "Revoke a session",
    description = "Revokes a single session, immediately invalidating its JWT. Useful for\nsigning out a lost device without changing the password.",
    params(("session_id" = SessionId, Path)),
    responses((status = OK, description = "Session revoked", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_session(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    Extension(caller_session): Extension<MSession>,
    Path(session_id): Path<SessionId>,
) -> WebResult<Json<BaseResponse<String>>> {
    crate::authorization::refuse_cli_session_revoking_other_session(&caller_session, session_id)?;
    let session = require::<ESession>(&state.web_db, session_id).await?;

    if session.user_id != user.id {
        return Err(WebError::not_found(Resource::Session));
    }
    if session.revoked_at.is_some() {
        return Ok(ok_json("Session already revoked".to_string()));
    }

    gradient_db::sessions::revoke(&state.web_db, session, gradient_types::now()).await?;

    audit
        .write(
            Action::SessionRevoke,
            EventOwner::default(),
            serde_json::json!({ "session_id": session_id.to_string() }),
        )
        .await;

    Ok(ok_json("Session revoked".to_string()))
}

type PaginatedAuditLogEntry = Paginated<AuditLogEntry>;

#[utoipa::path(
    get,
    path = "/user/audit-log",
    operation_id = "getUserAuditLog",
    tag = "user",
    summary = "Audit log for the current user",
    description = "Paginated list of audit events recorded for the caller (login,\nlogout, API-key lifecycle, session revocation, account deletion).",
    params(PaginationParams),
    responses((status = OK, description = "Audit entries", body = PaginatedAuditLogEntry), WebError)
)]
pub async fn get_audit_log(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Query(params): Query<PaginationParams>,
) -> WebResult<Json<BaseResponse<Paginated<AuditLogEntry>>>> {
    let listing = paginate(
        gradient_db::audit_log::of_user(user.id),
        &state.web_db,
        &params,
    )
    .await?
    .map(AuditLogEntry::from);

    Ok(ok_json(listing))
}

#[utoipa::path(
    get,
    path = "/user/settings",
    operation_id = "getUserSettings",
    tag = "user",
    summary = "Get user settings",
    description = "Returns the username, display name, and email of the current user.",
    responses((status = OK, description = "User settings", body = GetUserSettingsResponse), WebError)
)]
pub async fn get_settings(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
) -> WebResult<Json<BaseResponse<GetUserSettingsResponse>>> {
    let identities = gradient_db::user_identities::of_user(&state.web_db, user.id).await?;
    let res = BaseResponse {
        error: false,
        message: build_get_user_settings_response_from_user_login_identities_and_login_methods(
            &user,
            &identities,
            &state.login_methods(),
            state.config.scim.is_some(),
        ),
    };

    Ok(Json(res))
}

#[utoipa::path(
    patch,
    path = "/user/settings",
    operation_id = "patchUserSettings",
    tag = "user",
    summary = "Update user settings",
    description = "Update one or more fields of a user profile. Only fields present in the request body change. Managed users (accounts declared in NixOS configuration) can't change through the API. A new `email` must be a valid address. No other account can have that address. The comparison is case-insensitive. An account with a password must send `current_password` with a new `email`. The old address gets a notice. With email verification on, the old address stays in use until the user opens the link in the email to the new address. `pending_email` of `GET /user/settings` holds the new address until then. A request with the current address cancels the change.",
    request_body = PatchUserSettingsRequest,
    responses((status = OK, description = "Settings updated", body = String, content_type = "application/json"), WebError)
)]
pub(crate) async fn patch_settings(
    state: State<Arc<ServerState>>,
    password_attempt_limit: PasswordAttemptLimit,
    audit: Audit,
    Extension(user): Extension<MUser>,
    JsonBody(body): JsonBody<PatchUserSettingsRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    if is_managed_by_scim_or_state_file(&user, state.config.scim.is_some()) {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::User).into());
    }

    let identities = gradient_db::user_identities::of_user(&state.web_db, user.id).await?;
    if has_oidc_identity(&identities, &state.login_methods()) {
        return Err(UserRefusal::ModifyOidcUserProfile.into());
    }

    let user_id = user.id;
    let previous_email_address = user.email.clone();
    let verification_email_recipient_name = user.name.clone();
    let requires_verification = state
        .config
        .email
        .as_ref()
        .is_some_and(|e| e.require_verification);
    let mut new_email_verification_token = None;
    let mut requested_email = None;
    let fields = changed_fields([
        ("username", body.username.is_some()),
        ("name", body.name.is_some()),
        ("email", body.email.is_some()),
    ]);
    let previous_username = user.username.clone();
    let mut auser: AUser = user.clone().into();

    if let Some(username) = body
        .username
        .filter(|username| *username != previous_username)
    {
        if let Err(e) = validate_username(&username) {
            return Err(WebError::invalid_username(e.to_string()));
        }

        let existing_user = gradient_db::users::by_username(&state.web_db, &username).await?;

        if existing_user.is_some_and(|other| other.id != user_id) {
            return Err(WebError::already_exists(Resource::Username));
        }

        auser.username = Set(username);
    }

    if let Some(name) = body.name {
        auser.name = Set(name.into_inner());
    }

    if let Some(email) = body.email {
        if validate_email(&email).is_err() {
            return Err(WebError::invalid_email());
        }

        let existing_user =
            gradient_db::users::by_email_ignoring_case(&state.web_db, &email).await?;

        if existing_user.is_some_and(|other| other.id != user_id) {
            return Err(WebError::already_exists(Resource::Email));
        }

        if email.eq_ignore_ascii_case(&previous_email_address) {
            if user.pending_email.is_some() {
                gradient_db::users::clear_email_tokens(&mut auser);
            }
            auser.email = Set(email);
        } else {
            if user.password.is_some() {
                verify_current_password(&password_attempt_limit, &user, body.current_password)
                    .await?;
            }
            gradient_db::users::clear_email_tokens(&mut auser);
            if requires_verification {
                let token = gradient_notify::generate_token();
                auser.pending_email = Set(Some(email.clone()));
                auser.email_verification_token = Set(Some(token.clone()));
                auser.email_verification_token_expires =
                    Set(Some(gradient_types::now() + Duration::hours(24)));
                new_email_verification_token = Some((email.clone(), token));
            } else {
                auser.email_verified = Set(false);
                auser.email = Set(email.clone());
            }
            requested_email = Some(email);
        }
    }

    gradient_db::rows::update::<EUser, _>(&state.web_db, auser)
        .await
        .map_err(WebError::user_write_error)?;

    if let Some((email, token)) = new_email_verification_token
        && let Err(e) = state
            .email
            .send_verification_email(
                &email,
                &verification_email_recipient_name,
                &frontend_page_urls::email_verification_page_url(
                    &state.config.server.frontend_url,
                    &token,
                ),
            )
            .await
    {
        tracing::warn!(error = %e, "Failed to send verification email");
    }
    if let Some(requested_email) = requested_email {
        send_credentials_changed_mail(
            state.email.as_ref(),
            &previous_email_address,
            "The email address of your Gradient account changes",
            &format!(
                "Someone asked to change the email address of the Gradient account {previous_username} to {requested_email}.\n\nContact an admin of the server if someone else made this change."
            ),
        )
        .await;
    }
    audit
        .write(
            Action::UserUpdateAccountSettings,
            EventOwner::default(),
            fields,
        )
        .await;

    let res = BaseResponse {
        error: false,
        message: "User updated".to_string(),
    };

    Ok(Json(res))
}

#[cfg(test)]
mod tests {
    use super::is_version;

    #[test]
    fn seen_versions_are_release_names_only() {
        assert!(is_version("2.1.0"));
        assert!(is_version("2.1.0-rc1+build.5"));
        assert!(!is_version(""));
        assert!(!is_version("2.1.0 <b>"));
        assert!(!is_version(&"1".repeat(65)));
    }
}
