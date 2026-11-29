/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{CacheAccess, Caller, caller_cache_mask, caller_project_mask, load_cache};
use crate::audit::{Audit, changed_fields};
use crate::authorization::{
    MaybeUser, can_disconnect, credential_insert_error_to_http_error, generate_api_key,
    hash_api_key, session_claims,
};
use crate::error::{WebError, WebResult, require_create_permission, unique_violation};
use crate::extractors::{JsonBody, Path, Query};
use crate::helpers::{OptionExt, ok_json, paginate};
use crate::ip_allowlist::normalize_allowed_ips;
use crate::lookup::require;
use crate::permissions::{
    CachePermission, Permission, PermissionMask, available_cache_permissions,
    available_permissions, available_server_permissions, cache_mask_to_vec, cache_mask_to_wire,
    mask_grants, mask_to_vec, mask_with_view_project_permission, parse_cache_permission_list,
    parse_permission_list, project_permission_mask_to_wire_names, server_wide_mask,
    superuser_permissions_mask,
};
use crate::refusal::{Change, Refusal, RefusalStatus, SharedRefusal};
use crate::resource::Resource;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::{Extension, Json};
use gradient_core::LoginMethods;
use gradient_db::lookup::{by_ids, get_any_project_by_name};
use gradient_db::{DbContext, WebDb};
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;

use chrono::Duration;
use gradient_core::ServerState;
use gradient_types::consts::*;
use gradient_types::input::{validate_email, validate_username};
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::{DatabaseConnection, DbErr, IntoActiveModel, SqlErr};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

use crate::password_hashing_and_wrong_sign_in_attempts::{
    WrongPasswordAttemptCountsAndLastAttemptTimesByUserId,
    acquire_password_hashing_slot_with_five_second_timeout,
    password_matches_account_hash_or_dummy_hash,
};
pub use gradient_api_types::{
    ApiKeyInfo, ApiKeyPermissionsResponse, ApiKeyRequest, AuditLogEntry, ConnectedLoginProvider,
    CreateApiKeyRequest, DeleteUserRequest, GetUserSettingsResponse, PatchApiKeyRequest,
    PatchUserSettingsRequest, SessionInfo, UserInfoResponse,
};

#[derive(Debug, thiserror::Error)]
enum UserRefusal {
    #[error("Password confirmation required")]
    PasswordConfirmationRequired,
    #[error("Password confirmation invalid")]
    PasswordConfirmationInvalid,
    #[error("Username confirmation required")]
    UsernameConfirmationRequired,
    #[error("Username confirmation does not match")]
    UsernameConfirmationMismatch,
    #[error("Unknown project or not a member: '{project}'.")]
    UnknownProjectOrNotMember { project: String },
    #[error("API key cannot pin to both a project and a cache.")]
    PinToProjectAndCache,
    #[error("At least one permission is required for an API key.")]
    NoPermissionsSelected,
    #[error("Set API key expiry to at least 1 day.")]
    ApiKeyExpiryShorterThanOneDay,
    #[error("The API can't regenerate a revoked or expired key. Create a new key instead.")]
    ApiKeySecretRegenerationForRevokedOrExpiredKey,
    #[error("API key cannot grant cache permissions you do not hold.")]
    GrantUnheldCachePermissions(Vec<CachePermission>),
    #[error("API key cannot grant project permissions that the owner does not have.")]
    GrantUnheldProjectPermissions(Vec<Permission>),
    #[error(
        "Only keys that are not pinned to a project can have server-wide permissions (`createProject`, `readSuperuser`, `writeSuperuser`)."
    )]
    ServerWidePermissionOnPinnedKey,
    #[error("Only superusers can grant `readSuperuser` or `writeSuperuser` to an API key.")]
    NonSuperuserGrantsSuperuserRightsOnApiKey(Vec<Permission>),
    #[error(
        "Keys pinned to a cache can have only cache permissions. Send them in `cache_permissions` and leave `permissions` empty."
    )]
    ProjectPermissionsOnCachePinnedKey,
    #[error(
        "Keys that are pinned to a project can't have cache permissions. Leave `cache_permissions` empty or unpin the project."
    )]
    CachePermissionsOnPinnedKey,
    #[error(
        "Cannot modify profile of an OIDC user. Your profile is managed by your identity provider."
    )]
    ModifyOidcUserProfile,
    #[error("Invalid version '{version}'.")]
    InvalidVersion { version: String },
    #[error("{}", build_account_deletion_refused_message(.projects, .caches))]
    AccountDeletionRefusedUserStillCreatesProjectsAndCaches {
        projects: Vec<String>,
        caches: Vec<String>,
    },
}

fn build_account_deletion_refused_message(projects: &[String], caches: &[String]) -> String {
    let mut message =
        String::from("Account deletion can't proceed until all created content is gone.");
    if !projects.is_empty() {
        message.push_str(&format!(
            " The projects that were created in the account are {}.",
            format_names_for_error_message(projects)
        ));
    }
    if !caches.is_empty() {
        message.push_str(&format!(
            " {} are the caches that the account created.",
            format_names_for_error_message(caches)
        ));
    }
    message.push_str(" Tasks, actions, Git host connections and webhooks from other projects or teams also prevent account deletion. Delete these items first. Retry account deletion after that.");
    message
}

fn format_names_for_error_message(names: &[String]) -> String {
    names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl Refusal for UserRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::PasswordConfirmationRequired
            | Self::PasswordConfirmationInvalid
            | Self::UsernameConfirmationRequired
            | Self::UsernameConfirmationMismatch
            | Self::GrantUnheldCachePermissions(_)
            | Self::GrantUnheldProjectPermissions(_)
            | Self::NonSuperuserGrantsSuperuserRightsOnApiKey(_)
            | Self::ModifyOidcUserProfile => RefusalStatus::Forbidden,
            Self::UnknownProjectOrNotMember { .. }
            | Self::ServerWidePermissionOnPinnedKey
            | Self::ProjectPermissionsOnCachePinnedKey
            | Self::CachePermissionsOnPinnedKey
            | Self::PinToProjectAndCache
            | Self::NoPermissionsSelected
            | Self::ApiKeyExpiryShorterThanOneDay
            | Self::ApiKeySecretRegenerationForRevokedOrExpiredKey
            | Self::InvalidVersion { .. } => RefusalStatus::BadRequest,
            Self::AccountDeletionRefusedUserStillCreatesProjectsAndCaches { .. } => {
                RefusalStatus::Conflict
            }
        }
    }

    fn missing_permission_wire_names(&self) -> Vec<&'static str> {
        match self {
            Self::GrantUnheldCachePermissions(permissions) => {
                permissions.iter().map(|p| p.as_wire_name()).collect()
            }
            Self::GrantUnheldProjectPermissions(permissions) => {
                permissions.iter().map(|p| p.as_wire_name()).collect()
            }
            Self::NonSuperuserGrantsSuperuserRightsOnApiKey(permissions) => {
                permissions.iter().map(|p| p.as_wire_name()).collect()
            }
            _ => Vec::new(),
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

fn api_key_info_from_api_key_row_and_pinned_names(key: MApi, pins: &PinNames) -> ApiKeyInfo {
    ApiKeyInfo {
        id: key.id.to_string(),
        name: key.name,
        managed: key.managed,
        permissions: project_permission_mask_to_wire_names(key.permission)
            .into_iter()
            .map(String::from)
            .collect(),
        cache_permissions: cache_mask_to_wire(key.cache_permission)
            .into_iter()
            .map(String::from)
            .collect(),
        project: key.project.and_then(|id| pins.projects.get(&id).cloned()),
        cache: key.cache.and_then(|id| pins.caches.get(&id).cloned()),
        created_at: fmt_dt(key.created_at),
        last_used_at: last_used_or_none(key.last_used_at),
        expires_at: fmt_opt_dt(key.expires_at),
        revoked_at: fmt_opt_dt(key.revoked_at),
        allowed_ips: key.allowed_ips.unwrap_or_default(),
    }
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
        managed: user.managed,
        username: user.username.clone(),
        name: user.name.clone(),
        email: user.email.clone(),
    }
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
    description = "The endpoint can return up to 10 users with usernames that contain the specified query string. No users match an empty query. The member and ownership dialogs use this endpoint for autocomplete.",
    params(("q" = Option<String>, Query)),
    responses((status = OK, description = "Matching users", body = Vec<UserSearchResult>), WebError)
)]
pub async fn get_search(
    state: State<Arc<ServerState>>,
    Query(params): Query<HashMap<String, String>>,
) -> WebResult<Json<BaseResponse<Vec<UserSearchResult>>>> {
    let q = params.get("q").map(|q| q.trim()).unwrap_or_default();
    if q.is_empty() {
        return Ok(ok_json(Vec::new()));
    }

    let users = gradient_db::users::search_by_username(&state.web_db, q, 10).await?;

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
    description = "Completely delete the authenticated user and all related data.\nThis request requires re-authentication. Users with password authentication enter their current\npassword in `password`. Users without a password enter\ntheir username as-is in `confirm_username`. Managed users (created in the NixOS configuration) answer `403`.\nCalls to this endpoint return `409` when users are still the creator of a project, cache, task, action, connection to a Git host, or Webhook. The names of that user's projects and caches appear in `message`.",
    request_body = DeleteUserRequest,
    responses((status = OK, description = "User deleted", body = String, content_type = "application/json"), WebError)
)]
pub(crate) async fn delete(
    state: State<Arc<ServerState>>,
    Extension(wrong_password_counts_by_account): Extension<
        Arc<WrongPasswordAttemptCountsAndLastAttemptTimesByUserId>,
    >,
    audit: Audit,
    Extension(user): Extension<MUser>,
    JsonBody(body): JsonBody<DeleteUserRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    if user.managed {
        return Err(SharedRefusal::StateManaged(Change::Delete, Resource::User).into());
    }
    if user.password.is_some() {
        let provided = body
            .password
            .clone()
            .ok_or(UserRefusal::PasswordConfirmationRequired)?;
        let password_hashing_slot =
            acquire_password_hashing_slot_with_five_second_timeout().await?;
        let recorded_password_attempt = wrong_password_counts_by_account
            .record_password_attempt_or_refuse_with_429_when_wait_is_due_unless_client_network_has_same_account_live_session(
                &state.web_db,
                user.id,
                audit.info().ip.as_deref(),
            )
            .await?;
        if !password_matches_account_hash_or_dummy_hash(
            password_hashing_slot,
            provided,
            user.password.clone(),
        )
        .await?
        {
            return Err(UserRefusal::PasswordConfirmationInvalid.into());
        }
        wrong_password_counts_by_account.remove_wrong_sign_in_attempts_through_recorded_attempt(
            user.id,
            recorded_password_attempt,
        );
    } else {
        let confirm = body
            .confirm_username
            .as_ref()
            .ok_or(UserRefusal::UsernameConfirmationRequired)?;
        if confirm != &user.username {
            return Err(UserRefusal::UsernameConfirmationMismatch.into());
        }
    }

    let user_id = user.id;
    if let Err(err) = gradient_db::rows::delete::<EUser, _>(&state.web_db, user).await {
        return Err(refuse_account_deletion_listing_created_projects_and_caches(
            state.web_db.inner(),
            user_id,
            err,
        )
        .await);
    }

    audit
        .write(Action::UserDelete, EventOwner::default(), None)
        .await;

    let res = BaseResponse {
        error: false,
        message: "User deleted".to_string(),
    };

    Ok(Json(res))
}

async fn refuse_account_deletion_listing_created_projects_and_caches(
    db: &DatabaseConnection,
    user_id: UserId,
    err: DbErr,
) -> WebError {
    if !matches!(
        err.sql_err(),
        Some(SqlErr::ForeignKeyConstraintViolation(_))
    ) {
        return err.into();
    }
    match gradient_db::users::list_project_and_cache_names_created_by_user(db, user_id.into()).await
    {
        Ok((projects, caches)) => {
            UserRefusal::AccountDeletionRefusedUserStillCreatesProjectsAndCaches {
                projects,
                caches,
            }
            .into()
        }
        Err(err) => err.into(),
    }
}

fn fmt_dt(dt: chrono::NaiveDateTime) -> String {
    dt.and_utc().to_rfc3339()
}

fn fmt_opt_dt(dt: Option<chrono::NaiveDateTime>) -> Option<String> {
    dt.map(fmt_dt)
}

fn last_used_or_none(dt: chrono::NaiveDateTime) -> Option<String> {
    if dt == *NULL_TIME {
        None
    } else {
        Some(fmt_dt(dt))
    }
}

async fn resolve_project_pin(
    db: &DbContext,
    user_id: UserId,
    name: Option<String>,
) -> WebResult<Option<ProjectId>> {
    let Some(name) = name else {
        return Ok(None);
    };
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let unknown = || UserRefusal::UnknownProjectOrNotMember {
        project: trimmed.to_string(),
    };
    let project = get_any_project_by_name(db, trimmed.into())
        .await?
        .ok_or_else(unknown)?;
    let is_member = crate::access::can_view_project(&db.web_db, user_id, project.id, None).await?;
    if !is_member {
        return Err(unknown().into());
    }
    Ok(Some(project.id))
}

async fn resolve_cache_pin(
    db: &DbContext,
    user: &MUser,
    name: Option<String>,
) -> WebResult<Option<CacheId>> {
    let Some(name) = name.filter(|name| !name.trim().is_empty()) else {
        return Ok(None);
    };
    let cache = load_cache(
        db,
        Caller::User(user),
        None,
        name.trim().to_string(),
        CacheAccess::Readable,
    )
    .await?;
    Ok(Some(cache.id))
}

enum ApiKeyPin {
    Project(ProjectId),
    Cache(CacheId),
    NotPinned,
}

impl ApiKeyPin {
    fn of_at_most_one_of_project_id_and_cache_id(
        project: Option<ProjectId>,
        cache: Option<CacheId>,
    ) -> WebResult<Self> {
        match (project, cache) {
            (Some(_), Some(_)) => Err(UserRefusal::PinToProjectAndCache.into()),
            (Some(project), None) => Ok(Self::Project(project)),
            (None, Some(cache)) => Ok(Self::Cache(cache)),
            (None, None) => Ok(Self::NotPinned),
        }
    }
}

struct ApiKeyProjectAndCachePermissionBitmasks {
    project_and_server_permission_bitmask: PermissionMask,
    cache_permission_bitmask: PermissionMask,
}

struct PinNames {
    projects: HashMap<ProjectId, String>,
    caches: HashMap<CacheId, String>,
}

impl PinNames {
    async fn of(db: &WebDb, keys: &[MApi]) -> WebResult<Self> {
        let project_ids: Vec<ProjectId> = keys.iter().filter_map(|k| k.project).collect();
        let cache_ids: Vec<CacheId> = keys.iter().filter_map(|k| k.cache).collect();
        Ok(Self {
            projects: by_ids::<EProject, _>(db, &project_ids)
                .await?
                .into_iter()
                .map(|(id, project)| (id, project.name))
                .collect(),
            caches: by_ids::<ECache, _>(db, &cache_ids)
                .await?
                .into_iter()
                .map(|(id, cache)| (id, cache.name))
                .collect(),
        })
    }
}

async fn held_cache_permissions(
    db: &WebDb,
    user: &MUser,
    cache_id: CacheId,
    wire: &[String],
) -> WebResult<i64> {
    let mask = parse_cache_permission_list(wire, "GET /user/keys/permissions")?;
    if mask == 0 {
        return Err(UserRefusal::NoPermissionsSelected.into());
    }
    let granted = caller_cache_mask(db, Caller::User(user), cache_id, None).await?;
    if mask & !granted != 0 {
        return Err(
            UserRefusal::GrantUnheldCachePermissions(cache_mask_to_vec(mask & !granted)).into(),
        );
    }
    Ok(mask)
}

async fn reject_api_key_permissions_not_held_by_owner(
    db: &WebDb,
    create_project: gradient_types::CreatePermission,
    user: &MUser,
    project: Option<ProjectId>,
    wire: &[String],
) -> WebResult<PermissionMask> {
    let requested = parse_permission_list(wire, "GET /user/keys/permissions")?;
    if requested == 0 {
        return Err(UserRefusal::NoPermissionsSelected.into());
    }
    let mask = mask_with_view_project_permission(requested);
    match project {
        Some(_) if mask & server_wide_mask() != 0 => {
            Err(UserRefusal::ServerWidePermissionOnPinnedKey.into())
        }
        Some(project) => {
            let granted = caller_project_mask(db, Caller::User(user), project, None).await?;
            if mask & !granted != 0 {
                return Err(UserRefusal::GrantUnheldProjectPermissions(mask_to_vec(
                    mask & !granted,
                ))
                .into());
            }
            Ok(mask)
        }
        None => {
            if mask_grants(mask, Permission::CreateProject) {
                require_create_permission(create_project, user)?;
            }
            if mask & superuser_permissions_mask() != 0 && !user.superuser {
                return Err(
                    UserRefusal::NonSuperuserGrantsSuperuserRightsOnApiKey(mask_to_vec(
                        mask & superuser_permissions_mask(),
                    ))
                    .into(),
                );
            }
            Ok(mask)
        }
    }
}

async fn validate_api_key_permission_lists_against_pin_and_owner_grants_returning_stored_bitmasks(
    db: &WebDb,
    create_project: gradient_types::CreatePermission,
    user: &MUser,
    pin: &ApiKeyPin,
    permissions: &[String],
    cache_permissions: &[String],
) -> WebResult<ApiKeyProjectAndCachePermissionBitmasks> {
    let (project_and_server_permission_bitmask, cache_permission_bitmask) = match pin {
        ApiKeyPin::Cache(_) if !permissions.is_empty() => {
            return Err(UserRefusal::ProjectPermissionsOnCachePinnedKey.into());
        }
        ApiKeyPin::Project(_) if !cache_permissions.is_empty() => {
            return Err(UserRefusal::CachePermissionsOnPinnedKey.into());
        }
        ApiKeyPin::Cache(cache) => (
            0,
            held_cache_permissions(db, user, *cache, cache_permissions).await?,
        ),
        ApiKeyPin::Project(project) => (
            reject_api_key_permissions_not_held_by_owner(
                db,
                create_project,
                user,
                Some(*project),
                permissions,
            )
            .await?,
            0,
        ),
        ApiKeyPin::NotPinned => {
            let project_mask = if permissions.is_empty() {
                0
            } else {
                reject_api_key_permissions_not_held_by_owner(
                    db,
                    create_project,
                    user,
                    None,
                    permissions,
                )
                .await?
            };
            let cache_mask =
                parse_cache_permission_list(cache_permissions, "GET /user/keys/permissions")?;
            if project_mask == 0 && cache_mask == 0 {
                return Err(UserRefusal::NoPermissionsSelected.into());
            }
            (project_mask, cache_mask)
        }
    };
    Ok(ApiKeyProjectAndCachePermissionBitmasks {
        project_and_server_permission_bitmask,
        cache_permission_bitmask,
    })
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
    let api_keys = gradient_db::api_keys::of_user(&state.web_db, user.id).await?;

    let pins = PinNames::of(&state.web_db, &api_keys).await?;

    let infos: Vec<ApiKeyInfo> = api_keys
        .into_iter()
        .map(|k| api_key_info_from_api_key_row_and_pinned_names(k, &pins))
        .collect();

    Ok(ok_json(infos))
}

#[utoipa::path(
    get,
    path = "/user/keys/{api_id}/reach",
    operation_id = "getUserKeyReach",
    tag = "user",
    summary = "List what an API key can reach",
    description = "Projects and caches that the API key can access appear in the list, with the key permissions for each resource. Unpinned keys with cache permissions list all caches that include a role for the owner. Key permissions cannot exceed the current roles of the owner. Changes to the owner roles can change the list. `create_project` is true if the key can call `PUT /projects`. All keys can still read public projects and public caches. These items don't appear in the list.",
    params(("api_id" = ApiId, Path)),
    responses((status = OK, description = "Projects and caches the key can reach", body = ApiKeyVisibleProjectsAndCachesWithPermissionsResponse), WebError)
)]
pub async fn get_key_visible_projects_and_caches_with_permissions(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Path(api_id): Path<ApiId>,
) -> WebResult<Json<BaseResponse<ApiKeyVisibleProjectsAndCachesWithPermissionsResponse>>> {
    let api_key = require::<EApi>(&state.web_db, api_id).await?;
    if api_key.owned_by != user.id {
        return Err(WebError::not_found(Resource::ApiKey));
    }

    if let Some(cache_id) = api_key.cache {
        let cache = gradient_db::lookup::by_id::<ECache, _>(&state.web_db, cache_id)
            .await?
            .or_not_found(Resource::Cache)?;
        let held = caller_cache_mask(&state.web_db, Caller::User(&user), cache_id, None).await?;
        let caches = vec![ApiKeyVisibleProjectOrCacheWithPermissions {
            name: cache.name,
            display_name: cache.display_name,
            permissions: cache_mask_to_wire(held & api_key.cache_permission),
        }]
        .into_iter()
        .filter(|cache| !cache.permissions.is_empty())
        .collect();
        return Ok(ok_json(
            ApiKeyVisibleProjectsAndCachesWithPermissionsResponse {
                projects: Vec::new(),
                caches,
                create_project: false,
            },
        ));
    }

    let projects =
        gradient_db::projects::all_reachable_by_user(&state.web_db, user.id, api_key.project)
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
            let held = grants.remove(&project.id)?.permissions & api_key.permission;
            (held != 0).then(|| ApiKeyVisibleProjectOrCacheWithPermissions {
                name: project.name,
                display_name: project.display_name,
                permissions: project_permission_mask_to_wire_names(held),
            })
        })
        .collect();
    let create_project = api_key.project.is_none()
        && mask_grants(api_key.permission, Permission::CreateProject)
        && require_create_permission(state.config.permissions.create_project, &user).is_ok();
    let caches = if api_key.project.is_none() && api_key.cache_permission != 0 {
        list_reachable_caches_for_unpinned_api_key(&state.web_db, &user, api_key.cache_permission)
            .await?
    } else {
        Vec::new()
    };

    Ok(ok_json(
        ApiKeyVisibleProjectsAndCachesWithPermissionsResponse {
            projects,
            caches,
            create_project,
        },
    ))
}

async fn list_reachable_caches_for_unpinned_api_key(
    db: &WebDb,
    user: &MUser,
    api_key_cache_permission_mask: PermissionMask,
) -> WebResult<Vec<ApiKeyVisibleProjectOrCacheWithPermissions>> {
    let masks = gradient_db::access::load_cache_permission_masks_for_user(db, user.id).await?;
    let ids: Vec<CacheId> = masks.keys().copied().collect();
    let mut caches: Vec<ApiKeyVisibleProjectOrCacheWithPermissions> = by_ids::<ECache, _>(db, &ids)
        .await?
        .into_iter()
        .filter_map(|(id, cache)| {
            let held = masks.get(&id).copied().unwrap_or(0) & api_key_cache_permission_mask;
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
    description = "Create a new API key. The caller can get the full key (with the `GRAD` prefix) once. A second request can't retrieve that key. Use this value as `Authorization: Bearer GRAD<key>`. Pass `expires_in_days` to expire the key automatically. Omit this field to create a key with no expiry. Project and server-wide permissions go in `permissions`. Cache permissions go in `cache_permissions`. A key pinned to a project can hold only `permissions`. A key pinned to a cache can hold only `cache_permissions`. An unpinned key can hold both. No key can exceed the permissions of its owner. A key pinned to a project or cache can grant only the caller's permissions at that location. A caller in a project subscribed to a cache is a read-only member of that cache. That caller can create a read-only key for the cache. Grant `viewProject` to all keys with project permissions. Use `createProject` only for unpinned keys with an owner who can create projects. Only unpinned keys with a superuser owner use `readSuperuser` and `writeSuperuser`. The first can let the key use the owner's superuser permissions on GET, HEAD, and OPTIONS requests. The second can let the key use those permissions on all other requests.",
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
    let db = state.db();
    if body.cache.is_some() && body.project.is_some() {
        return Err(UserRefusal::PinToProjectAndCache.into());
    }
    if body.expires_in_days == Some(0) {
        return Err(UserRefusal::ApiKeyExpiryShorterThanOneDay.into());
    }
    if body.name.trim().is_empty() {
        return Err(SharedRefusal::EmptyField("name").into());
    }

    let existing_api_key =
        gradient_db::api_keys::by_owner_and_name(&state.web_db, user.id, &body.name).await?;
    if existing_api_key.is_some() {
        return Err(WebError::already_exists(Resource::ApiKeyName));
    }

    let expires_at = body
        .expires_in_days
        .map(|days| gradient_types::now() + Duration::days(days as i64));

    let cache_pin = resolve_cache_pin(&db, &user, body.cache.clone()).await?;
    let project_pin = resolve_project_pin(&db, user.id, body.project.clone()).await?;
    let pin = ApiKeyPin::of_at_most_one_of_project_id_and_cache_id(project_pin, cache_pin)?;
    let masks =
        validate_api_key_permission_lists_against_pin_and_owner_grants_returning_stored_bitmasks(
            &state.web_db,
            state.config.permissions.create_project,
            &user,
            &pin,
            &body.permissions,
            &body.cache_permissions,
        )
        .await?;

    let allowed_ips = normalize_allowed_ips(body.allowed_ips.clone())?;
    let raw_key = generate_api_key();
    let api_key = MApi {
        id: ApiId::now_v7(),
        owned_by: user.id,
        name: body.name.clone(),
        key: hash_api_key(&raw_key),
        last_used_at: *NULL_TIME,
        created_at: gradient_types::now(),
        expires_at,
        permission: masks.project_and_server_permission_bitmask,
        cache_permission: masks.cache_permission_bitmask,
        project: project_pin,
        cache: cache_pin,
        allowed_ips,
        ..Default::default()
    };

    let inserted =
        gradient_db::users::insert_credential_after_locking_user_row_and_rechecking_authorisation(
            state.web_db.inner(),
            user.id,
            gradient_db::users::VerifiedFactForSessionOrCredentialCreation::ExistingSignInSession(
                session.id,
            ),
            |tx| Box::pin(async move { gradient_db::rows::insert::<EApi, _>(tx, api_key).await }),
        )
        .await
        .map_err(|e| {
            credential_insert_error_to_http_error(e, |e| {
                WebError::from_db_err(e, Resource::ApiKeyName)
            })
        })?;

    audit.write(Action::ApiKeyCreate, EventOwner::default(), serde_json::json!({ "api_key_id": inserted.id.to_string(), "name": body.name, "expires_in_days": body.expires_in_days, "permissions_mask": masks.project_and_server_permission_bitmask, "cache_permissions_mask": masks.cache_permission_bitmask, "project_id": project_pin.map(|id| id.to_string()), "cache_id": cache_pin.map(|id| id.to_string()), }))
    .await;

    Ok(Json(BaseResponse {
        error: false,
        message: format!("GRAD{}", raw_key),
    }))
}

#[utoipa::path(
    patch,
    path = "/user/keys/{api_id}",
    operation_id = "patchUserKey",
    tag = "user",
    summary = "Update an API key's configurable options",
    description = "Edit key name, permissions and pins in place. New `permissions` and `cache_permissions` lists replace existing lists completely. Omitted lists stay unchanged. Pin changes to cache clear project permissions. Pin changes to project clear cache permissions. A key can't set pins to both project and cache. A pinned key can keep only a subset of caller permissions for that project or cache. State-managed keys stay read-only. Calls that use API key auth can't reach this endpoint. Use a session instead.",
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
    let db = state.db();
    let api_key = require::<EApi>(&state.web_db, api_id).await?;
    if api_key.owned_by != user.id {
        return Err(WebError::not_found(Resource::ApiKey));
    }
    if api_key.managed {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::ApiKey).into());
    }

    let previous_mask = api_key.permission;
    let previous_cache_mask = api_key.cache_permission;
    let previous_project = api_key.project;
    let previous_cache = api_key.cache;
    let previous_name = api_key.name.clone();
    let mut active: AApi = api_key.into_active_model();

    if let Some(name) = body.name {
        if name.trim().is_empty() {
            return Err(SharedRefusal::EmptyField("name").into());
        }
        if name != previous_name {
            let clash =
                gradient_db::api_keys::other_with_name(&state.web_db, user.id, &name, api_id)
                    .await?;
            if clash.is_some() {
                return Err(WebError::already_exists(Resource::ApiKeyName));
            }
        }
        active.name = Set(name);
    }
    let new_project = match body.project.clone() {
        Some(name) => resolve_project_pin(&db, user.id, name).await?,
        None => previous_project,
    };
    let new_cache = match body.cache.clone() {
        Some(name) => resolve_cache_pin(&db, &user, name).await?,
        None => previous_cache,
    };
    let pin = ApiKeyPin::of_at_most_one_of_project_id_and_cache_id(new_project, new_cache)?;
    let mut new_mask = previous_mask;
    let mut new_cache_mask = previous_cache_mask;
    if body.permissions.is_some()
        || body.cache_permissions.is_some()
        || body.project.is_some()
        || body.cache.is_some()
    {
        let permissions = body.permissions.unwrap_or_else(|| match pin {
            ApiKeyPin::Cache(_) => Vec::new(),
            _ => project_permission_mask_to_wire_names(previous_mask)
                .into_iter()
                .map(str::to_string)
                .collect(),
        });
        let cache_permissions = body.cache_permissions.unwrap_or_else(|| match pin {
            ApiKeyPin::Project(_) => Vec::new(),
            _ => cache_mask_to_wire(previous_cache_mask)
                .into_iter()
                .map(str::to_string)
                .collect(),
        });
        let masks =
            validate_api_key_permission_lists_against_pin_and_owner_grants_returning_stored_bitmasks(
                &state.web_db,
                state.config.permissions.create_project,
                &user,
                &pin,
                &permissions,
                &cache_permissions,
            )
            .await?;
        new_mask = masks.project_and_server_permission_bitmask;
        new_cache_mask = masks.cache_permission_bitmask;
    }
    active.project = Set(new_project);
    active.cache = Set(new_cache);
    active.permission = Set(new_mask);
    active.cache_permission = Set(new_cache_mask);
    if let Some(canon) = normalize_allowed_ips(body.allowed_ips)? {
        active.allowed_ips = Set(if canon.is_empty() { None } else { Some(canon) });
    }

    let updated = gradient_db::rows::update::<EApi, _>(&state.web_db, active)
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::ApiKeyName))?;

    audit.write(Action::ApiKeyUpdate, EventOwner::default(), serde_json::json!({ "api_key_id": api_id.to_string(), "previous_name": previous_name, "new_name": updated.name, "previous_permissions_mask": previous_mask, "new_permissions_mask": new_mask, "previous_cache_permissions_mask": previous_cache_mask, "new_cache_permissions_mask": new_cache_mask, "previous_project_id": previous_project.map(|i| i.to_string()), "new_project_id": new_project.map(|i| i.to_string()), "previous_cache_id": previous_cache.map(|i| i.to_string()), "new_cache_id": new_cache.map(|i| i.to_string()), }))
    .await;

    let pins = PinNames::of(&state.web_db, std::slice::from_ref(&updated)).await?;
    Ok(ok_json(api_key_info_from_api_key_row_and_pinned_names(
        updated, &pins,
    )))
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
    let api_key = gradient_db::api_keys::by_owner_and_name(&state.web_db, user.id, &body.name)
        .await?
        .or_not_found(Resource::ApiKey)?;

    if api_key.managed {
        return Err(SharedRefusal::StateManaged(Change::Delete, Resource::ApiKey).into());
    }

    let api_key_id = api_key.id;
    gradient_db::rows::delete::<EApi, _>(&state.web_db, api_key).await?;

    audit
        .write(
            Action::ApiKeyDelete,
            EventOwner::default(),
            serde_json::json!({ "api_key_id": api_key_id.to_string(), "name": body.name, }),
        )
        .await;

    let res = BaseResponse {
        error: false,
        message: "API-Key deleted".to_string(),
    };

    Ok(Json(res))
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
    let api_key = require::<EApi>(&state.web_db, api_id).await?;

    if api_key.owned_by != user.id {
        return Err(WebError::not_found(Resource::ApiKey));
    }
    if api_key.managed {
        return Err(SharedRefusal::StateManaged(Change::Revoke, Resource::ApiKey).into());
    }
    if api_key.revoked_at.is_some() {
        return Ok(ok_json("API-Key already revoked".to_string()));
    }

    gradient_db::api_keys::revoke(&state.web_db, api_key, gradient_types::now()).await?;

    audit
        .write(
            Action::ApiKeyRevoke,
            EventOwner::default(),
            serde_json::json!({ "api_key_id": api_id.to_string() }),
        )
        .await;

    Ok(ok_json("API-Key revoked".to_string()))
}

#[utoipa::path(
    post,
    path = "/user/keys/{api_id}/regenerate",
    operation_id = "regenerateUserKey",
    tag = "user",
    summary = "Regenerate an API key",
    description = "Replace the key secret. The name, permissions, pins, allowed IPs and expiry stay the same. Requests with the old secret fail right away. Clients receive the new full key (with the ``GRAD`` prefix) one time. Requests to regenerate revoked keys, expired keys or state-managed keys fail. Calls that use API key authentication cannot reach this endpoint. Use a session instead.",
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
    let api_key = require::<EApi>(&state.web_db, api_id).await?;
    if api_key.owned_by != user.id {
        return Err(WebError::not_found(Resource::ApiKey));
    }
    if api_key.managed {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::ApiKey).into());
    }
    if !api_key.is_usable_at(gradient_types::now()) {
        return Err(UserRefusal::ApiKeySecretRegenerationForRevokedOrExpiredKey.into());
    }

    let raw_key = generate_api_key();
    let key_hash = hash_api_key(&raw_key);
    gradient_db::users::insert_credential_after_locking_user_row_and_rechecking_authorisation(
        state.web_db.inner(),
        user.id,
        gradient_db::users::VerifiedFactForSessionOrCredentialCreation::ExistingSignInSession(
            session.id,
        ),
        |tx| {
            Box::pin(async move {
                gradient_db::api_keys::set_api_key_secret_hash_and_clear_last_used_at(
                    tx, api_key, key_hash,
                )
                .await
            })
        },
    )
    .await
    .map_err(|e| credential_insert_error_to_http_error(e, WebError::from))?;

    audit
        .write(
            Action::ApiKeyRegenerateSecret,
            EventOwner::default(),
            serde_json::json!({ "api_key_id": api_id.to_string() }),
        )
        .await;

    Ok(ok_json(format!("GRAD{raw_key}")))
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
    description = "Update one or more fields of a user profile. Only fields present in the request body change. Managed users (accounts declared in NixOS configuration) can't change through the API. A new `email` must be a valid address. No other account can have that address. The comparison is case-insensitive. Changes to the address always leave that address unverified. A server with outgoing email can send a new verification email. When email verification is on, sign-in can continue only with a verified address.",
    request_body = PatchUserSettingsRequest,
    responses((status = OK, description = "Settings updated", body = String, content_type = "application/json"), WebError)
)]
pub async fn patch_settings(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    JsonBody(body): JsonBody<PatchUserSettingsRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    if user.managed {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::User).into());
    }

    let identities = gradient_db::user_identities::of_user(&state.web_db, user.id).await?;
    if has_oidc_identity(&identities, &state.login_methods()) {
        return Err(UserRefusal::ModifyOidcUserProfile.into());
    }

    let user_id = user.id;
    let previous_email_address = user.email.clone();
    let verification_email_recipient_name = user.name.clone();
    let mut new_email_verification_token = None;
    let fields = changed_fields([
        ("username", body.username.is_some()),
        ("name", body.name.is_some()),
        ("email", body.email.is_some()),
    ]);
    let mut auser: AUser = user.into();

    if let Some(username) = body.username {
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

        new_email_verification_token =
            mark_email_unverified_and_replace_verification_token_if_email_changed_case_insensitively(
                &mut auser,
                &email,
                &previous_email_address,
                state.email.is_enabled(),
            )
            .map(|token| (email.clone(), token));

        auser.email = Set(email);
    }

    gradient_db::rows::update::<EUser, _>(&state.web_db, auser)
        .await
        .map_err(|e| match unique_violation(&e) {
            Some(constraint) if constraint.contains("email") => {
                WebError::already_exists(Resource::Email)
            }
            Some(_) => WebError::already_exists(Resource::Username),
            None => e.into(),
        })?;

    if let Some((email, token)) = new_email_verification_token
        && let Err(e) = state
            .email
            .send_verification_email(
                &email,
                &verification_email_recipient_name,
                &token,
                &state.config.server.serve_url,
            )
            .await
    {
        tracing::warn!(error = %e, "Failed to send verification email");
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

fn mark_email_unverified_and_replace_verification_token_if_email_changed_case_insensitively(
    auser: &mut AUser,
    email: &str,
    previous_email_address: &str,
    email_sending_is_configured: bool,
) -> Option<String> {
    if email.eq_ignore_ascii_case(previous_email_address) {
        return None;
    }

    let token = email_sending_is_configured.then(gradient_notify::generate_token);
    auser.email_verified = Set(false);
    auser.email_verification_token = Set(token.clone());
    auser.email_verification_token_expires = Set(token
        .as_ref()
        .map(|_| gradient_types::now() + Duration::hours(24)));
    token
}

#[cfg(test)]
mod tests {
    use super::{PinNames, api_key_info_from_api_key_row_and_pinned_names, is_version};
    use gradient_types::permissions::{CachePermission, cache_mask_from};
    use gradient_types::{CacheId, MApi};

    #[test]
    fn the_user_info_mirrors_the_email_verification_of_the_user_row() {
        for verified in [true, false] {
            let user = gradient_types::MUser {
                email_verified: verified,
                ..Default::default()
            };
            let info = super::build_user_info_response_from_user_row_and_cache_creation_permission(
                &user, false,
            );
            assert_eq!(info.email_verified, verified);
        }
    }

    fn verified_user_row() -> gradient_types::AUser {
        gradient_types::MUser {
            email: "owner@example.com".into(),
            email_verified: true,
            email_verification_token: Some("old-token".into()),
            ..Default::default()
        }
        .into()
    }

    #[test]
    fn changing_email_when_email_sending_is_disabled_marks_email_unverified_and_creates_no_verification_token()
     {
        let mut auser = verified_user_row();
        let token =
            super::mark_email_unverified_and_replace_verification_token_if_email_changed_case_insensitively(
                &mut auser,
                "victim@example.com",
                "owner@example.com",
                false,
            );
        assert_eq!(token, None);
        assert_eq!(auser.email_verified, sea_orm::ActiveValue::Set(false));
        assert_eq!(
            auser.email_verification_token,
            sea_orm::ActiveValue::Set(None)
        );
    }

    #[test]
    fn test_saving_same_email_with_any_letter_case_keeps_email_verified_flag() {
        for email in ["owner@example.com", "Owner@Example.com"] {
            let mut auser = verified_user_row();
            let token =
                super::mark_email_unverified_and_replace_verification_token_if_email_changed_case_insensitively(
                    &mut auser,
                    email,
                    "owner@example.com",
                    true,
                );
            assert_eq!(token, None, "{email}");
            assert!(!auser.email_verified.is_set(), "{email}");
        }
    }

    #[test]
    fn a_cache_pinned_key_lists_its_cache_and_cache_permissions() {
        let cache = CacheId::now_v7();
        let key = MApi {
            cache_permission: cache_mask_from(&[
                CachePermission::ViewCache,
                CachePermission::WriteStore,
            ]),
            cache: Some(cache),
            ..Default::default()
        };
        let pins = PinNames {
            projects: Default::default(),
            caches: [(cache, "nix-cache".to_string())].into(),
        };

        let info = api_key_info_from_api_key_row_and_pinned_names(key, &pins);

        assert_eq!(info.cache.as_deref(), Some("nix-cache"));
        assert_eq!(info.project, None);
        assert!(info.permissions.is_empty());
        assert_eq!(info.cache_permissions, ["viewCache", "writeStore"]);
    }

    #[test]
    fn the_refused_deletion_message_skips_the_kinds_the_user_did_not_create() {
        let message = super::build_account_deletion_refused_message(&["pa".into()], &[]);
        assert!(message.contains("`pa`"), "{message}");
        assert!(!message.contains("caches"), "{message}");
        assert!(!message.contains("none"), "{message}");
        let message = super::build_account_deletion_refused_message(&[], &["ca".into()]);
        assert!(message.contains("`ca`"), "{message}");
        assert!(!message.contains("projects that"), "{message}");
    }

    #[test]
    fn seen_versions_are_release_names_only() {
        assert!(is_version("2.1.0"));
        assert!(is_version("2.1.0-rc1+build.5"));
        assert!(!is_version(""));
        assert!(!is_version("2.1.0 <b>"));
        assert!(!is_version(&"1".repeat(65)));
    }
}
