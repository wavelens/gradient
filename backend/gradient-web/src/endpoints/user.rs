/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{CacheAccess, Caller, caller_cache_mask, caller_project_mask, load_cache};
use crate::audit::{Audit, changed_fields};
use crate::authorization::{
    ApiKeyContext, ApiKeyTargetMasks, MaybeUser, can_disconnect,
    credential_insert_error_to_http_error, generate_api_key, hash_api_key, session_claims,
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
use sea_orm::{IntoActiveModel, TransactionTrait};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

use crate::password_hashing_and_wrong_sign_in_attempts::{
    WrongPasswordAttemptCountsAndLastAttemptTimesByUserId,
    acquire_password_hashing_slot_with_five_second_timeout,
    password_matches_account_hash_or_dummy_hash,
};
pub use gradient_api_types::{
    ApiKeyCachePermission, ApiKeyInfo, ApiKeyPermissionsResponse, ApiKeyRequest, AuditLogEntry,
    ConnectedLoginProvider, CreateApiKeyRequest, DeleteUserRequest, GetUserSettingsResponse,
    PatchApiKeyRequest, PatchUserSettingsRequest, ProjectPermissions, SessionInfo,
    UserInfoResponse,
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
        "Server-wide permissions (`createProject`, `readSuperuser`, `writeSuperuser`) go only in `permissions` of a key without `projects` or `caches` entries."
    )]
    ServerWidePermissionOnScopedKey,
    #[error("List each project and cache at most once. Multiple entries use the name {name}.")]
    DuplicateProjectOrCache { name: String },
    #[error("Only superusers can grant `readSuperuser` or `writeSuperuser` to an API key.")]
    NonSuperuserGrantsSuperuserRightsOnApiKey(Vec<Permission>),
    #[error(
        "Cannot modify profile of an OIDC user. Your profile is managed by your identity provider."
    )]
    ModifyOidcUserProfile,
    #[error("Invalid version '{version}'.")]
    InvalidVersion { version: String },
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
            | Self::ServerWidePermissionOnScopedKey
            | Self::DuplicateProjectOrCache { .. }
            | Self::NoPermissionsSelected
            | Self::ApiKeyExpiryShorterThanOneDay
            | Self::ApiKeySecretRegenerationForRevokedOrExpiredKey
            | Self::InvalidVersion { .. } => RefusalStatus::BadRequest,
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

fn build_api_key_info(
    key: MApi,
    targets: &ApiKeyTargetMasks,
    names: &ApiKeyProjectCacheNames,
) -> ApiKeyInfo {
    ApiKeyInfo {
        id: key.id.to_string(),
        name: key.name,
        managed: key.managed,
        permissions: wire_names(project_permission_mask_to_wire_names(key.permission)),
        cache_permissions: wire_names(cache_mask_to_wire(key.cache_permission)),
        projects: names.to_project_permissions(targets),
        caches: names.to_cache_permission_entries(targets),
        created_at: fmt_dt(key.created_at),
        last_used_at: last_used_or_none(key.last_used_at),
        expires_at: fmt_opt_dt(key.expires_at),
        revoked_at: fmt_opt_dt(key.revoked_at),
        allowed_ips: key.allowed_ips.unwrap_or_default(),
    }
}

fn wire_names(names: Vec<&'static str>) -> Vec<String> {
    names.into_iter().map(String::from).collect()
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
    description = "Completely delete the authenticated user and all related data.\nThis request requires re-authentication. Users with password authentication enter their current\npassword in `password`. Users without a password enter\ntheir username as-is in `confirm_username`. Managed users (created in the NixOS configuration) answer `403`.",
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

async fn resolve_project_for_api_key(
    db: &DbContext,
    user_id: UserId,
    name: &str,
) -> WebResult<ProjectId> {
    let trimmed = name.trim();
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
    Ok(project.id)
}

async fn resolve_readable_cache_id(db: &DbContext, user: &MUser, name: &str) -> WebResult<CacheId> {
    let cache = load_cache(
        db,
        Caller::User(user),
        None,
        name.trim().to_string(),
        CacheAccess::Readable,
    )
    .await?;
    Ok(cache.id)
}

struct ApiKeyPermissionMasks {
    all_projects: PermissionMask,
    all_caches: PermissionMask,
    targets: ApiKeyTargetMasks,
}

struct ApiKeyProjectCacheNames {
    projects: HashMap<ProjectId, String>,
    caches: HashMap<CacheId, String>,
}

impl ApiKeyProjectCacheNames {
    async fn of<'a>(
        db: &WebDb,
        targets: impl IntoIterator<Item = &'a ApiKeyTargetMasks>,
    ) -> WebResult<Self> {
        let (mut project_ids, mut cache_ids) = (Vec::new(), Vec::new());
        for target in targets {
            project_ids.extend(target.projects.keys().copied());
            cache_ids.extend(target.caches.keys().copied());
        }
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

    fn to_project_permissions(&self, targets: &ApiKeyTargetMasks) -> Vec<ProjectPermissions> {
        targets
            .projects
            .iter()
            .filter_map(|(id, mask)| {
                Some(ProjectPermissions {
                    project: self.projects.get(id)?.clone(),
                    permissions: wire_names(project_permission_mask_to_wire_names(*mask)),
                })
            })
            .collect()
    }

    fn to_cache_permission_entries(
        &self,
        targets: &ApiKeyTargetMasks,
    ) -> Vec<ApiKeyCachePermission> {
        targets
            .caches
            .iter()
            .filter_map(|(id, mask)| {
                Some(ApiKeyCachePermission {
                    cache: self.caches.get(id)?.clone(),
                    permissions: wire_names(cache_mask_to_wire(*mask)),
                })
            })
            .collect()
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
            Err(UserRefusal::ServerWidePermissionOnScopedKey.into())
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

async fn check_key_permissions(
    db: &DbContext,
    create_project: gradient_types::CreatePermission,
    user: &MUser,
    permissions: &[String],
    cache_permissions: &[String],
    projects: &[ProjectPermissions],
    caches: &[ApiKeyCachePermission],
) -> WebResult<ApiKeyPermissionMasks> {
    let mut targets = ApiKeyTargetMasks::default();
    for entry in projects {
        let project = resolve_project_for_api_key(db, user.id, &entry.project).await?;
        let mask = reject_api_key_permissions_not_held_by_owner(
            &db.web_db,
            create_project,
            user,
            Some(project),
            &entry.permissions,
        )
        .await?;
        if targets.projects.insert(project, mask).is_some() {
            return Err(UserRefusal::DuplicateProjectOrCache {
                name: entry.project.clone(),
            }
            .into());
        }
    }
    for entry in caches {
        let cache = resolve_readable_cache_id(db, user, &entry.cache).await?;
        let mask = held_cache_permissions(&db.web_db, user, cache, &entry.permissions).await?;
        if targets.caches.insert(cache, mask).is_some() {
            return Err(UserRefusal::DuplicateProjectOrCache {
                name: entry.cache.clone(),
            }
            .into());
        }
    }
    let all_projects = if permissions.is_empty() {
        0
    } else {
        reject_api_key_permissions_not_held_by_owner(
            &db.web_db,
            create_project,
            user,
            None,
            permissions,
        )
        .await?
    };
    if !targets.is_empty() && all_projects & server_wide_mask() != 0 {
        return Err(UserRefusal::ServerWidePermissionOnScopedKey.into());
    }
    let all_caches = parse_cache_permission_list(cache_permissions, "GET /user/keys/permissions")?;
    if all_projects == 0 && all_caches == 0 && targets.is_empty() {
        return Err(UserRefusal::NoPermissionsSelected.into());
    }
    Ok(ApiKeyPermissionMasks {
        all_projects,
        all_caches,
        targets,
    })
}

fn audit_target_masks(targets: &ApiKeyTargetMasks) -> serde_json::Value {
    serde_json::json!({
        "projects": targets.projects.iter().map(|(id, mask)| (id.to_string(), *mask)).collect::<HashMap<_, _>>(),
        "caches": targets.caches.iter().map(|(id, mask)| (id.to_string(), *mask)).collect::<HashMap<_, _>>(),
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
    let mut targets = gradient_db::api_keys::target_masks_of(
        &state.web_db,
        &api_keys.iter().map(|key| key.id).collect::<Vec<_>>(),
    )
    .await?;
    let names = ApiKeyProjectCacheNames::of(&state.web_db, targets.values()).await?;

    let infos: Vec<ApiKeyInfo> = api_keys
        .into_iter()
        .map(|key| {
            let key_targets = targets.remove(&key.id).unwrap_or_default();
            build_api_key_info(key, &key_targets, &names)
        })
        .collect();

    Ok(ok_json(infos))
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
    let api_key = require::<EApi>(&state.web_db, api_id).await?;
    if api_key.owned_by != Some(user.id) {
        return Err(WebError::not_found(Resource::ApiKey));
    }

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
    let db = state.db();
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

    let masks = check_key_permissions(
        &db,
        state.config.permissions.create_project,
        &user,
        &body.permissions,
        &body.cache_permissions,
        &body.projects,
        &body.caches,
    )
    .await?;

    let allowed_ips = normalize_allowed_ips(body.allowed_ips.clone())?;
    let targets = masks.targets.clone();
    let raw_key = generate_api_key();
    let api_key = MApi {
        id: ApiId::now_v7(),
        owned_by: Some(user.id),
        name: body.name.clone(),
        key: hash_api_key(&raw_key),
        last_used_at: *NULL_TIME,
        created_at: gradient_types::now(),
        expires_at,
        permission: masks.all_projects,
        cache_permission: masks.all_caches,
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
            |tx| {
                Box::pin(async move {
                    let inserted = gradient_db::rows::insert::<EApi, _>(tx, api_key).await?;
                    gradient_db::api_keys::replace_target_masks(tx, inserted.id, &targets).await?;
                    Ok(inserted)
                })
            },
        )
        .await
        .map_err(|e| {
            credential_insert_error_to_http_error(e, |e| {
                WebError::from_db_err(e, Resource::ApiKeyName)
            })
        })?;

    audit.write(Action::ApiKeyCreate, EventOwner::default(), serde_json::json!({ "api_key_id": inserted.id.to_string(), "name": body.name, "expires_in_days": body.expires_in_days, "permissions_mask": masks.all_projects, "cache_permissions_mask": masks.all_caches, "targets": audit_target_masks(&masks.targets), }))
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
    let db = state.db();
    let api_key = require::<EApi>(&state.web_db, api_id).await?;
    if api_key.owned_by != Some(user.id) {
        return Err(WebError::not_found(Resource::ApiKey));
    }
    if api_key.managed {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::ApiKey).into());
    }

    let previous_mask = api_key.permission;
    let previous_cache_mask = api_key.cache_permission;
    let previous_targets = gradient_db::api_keys::target_masks(&state.web_db, api_id).await?;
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
    let mut new_mask = previous_mask;
    let mut new_cache_mask = previous_cache_mask;
    let mut new_targets = previous_targets.clone();
    if body.permissions.is_some()
        || body.cache_permissions.is_some()
        || body.projects.is_some()
        || body.caches.is_some()
    {
        let names =
            ApiKeyProjectCacheNames::of(&state.web_db, std::iter::once(&previous_targets)).await?;
        let masks = check_key_permissions(
            &db,
            state.config.permissions.create_project,
            &user,
            &body.permissions.unwrap_or_else(|| {
                wire_names(project_permission_mask_to_wire_names(previous_mask))
            }),
            &body
                .cache_permissions
                .unwrap_or_else(|| wire_names(cache_mask_to_wire(previous_cache_mask))),
            &body
                .projects
                .unwrap_or_else(|| names.to_project_permissions(&previous_targets)),
            &body
                .caches
                .unwrap_or_else(|| names.to_cache_permission_entries(&previous_targets)),
        )
        .await?;
        new_mask = masks.all_projects;
        new_cache_mask = masks.all_caches;
        new_targets = masks.targets;
    }
    active.permission = Set(new_mask);
    active.cache_permission = Set(new_cache_mask);
    if let Some(canon) = normalize_allowed_ips(body.allowed_ips)? {
        active.allowed_ips = Set(if canon.is_empty() { None } else { Some(canon) });
    }

    let tx = state.web_db.inner().begin().await?;
    let updated = gradient_db::rows::update::<EApi, _>(&tx, active)
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::ApiKeyName))?;
    gradient_db::api_keys::replace_target_masks(&tx, api_id, &new_targets).await?;
    tx.commit().await?;

    audit.write(Action::ApiKeyUpdate, EventOwner::default(), serde_json::json!({ "api_key_id": api_id.to_string(), "previous_name": previous_name, "new_name": updated.name, "previous_permissions_mask": previous_mask, "new_permissions_mask": new_mask, "previous_cache_permissions_mask": previous_cache_mask, "new_cache_permissions_mask": new_cache_mask, "previous_targets": audit_target_masks(&previous_targets), "new_targets": audit_target_masks(&new_targets), }))
    .await;

    let names = ApiKeyProjectCacheNames::of(&state.web_db, std::iter::once(&new_targets)).await?;
    Ok(ok_json(build_api_key_info(updated, &new_targets, &names)))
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

    if api_key.owned_by != Some(user.id) {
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
    let api_key = require::<EApi>(&state.web_db, api_id).await?;
    if api_key.owned_by != Some(user.id) {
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
    description = "Update one or more fields of a user profile. Only fields present in the request body change. Managed users (accounts declared in NixOS configuration) can't change through the API. A new `email` must be a valid address. No other account can have that address. The comparison is case-insensitive. The changed address can become unverified. The server can send a new verification email if email verification is enabled. Sign-in again can proceed only with a verified address.",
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
    let requires_verification = state
        .config
        .email
        .as_ref()
        .is_some_and(|e| e.require_verification);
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

        if requires_verification && !email.eq_ignore_ascii_case(&previous_email_address) {
            let token = gradient_notify::generate_token();
            auser.email_verified = Set(false);
            auser.email_verification_token = Set(Some(token.clone()));
            auser.email_verification_token_expires =
                Set(Some(gradient_types::now() + Duration::hours(24)));
            new_email_verification_token = Some((email.clone(), token));
        }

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

#[cfg(test)]
mod tests {
    use super::{ApiKeyProjectCacheNames, ApiKeyTargetMasks, build_api_key_info, is_version};
    use gradient_types::permissions::{CachePermission, cache_mask_from};
    use gradient_types::{CacheId, MApi};

    #[test]
    fn a_key_with_a_cache_entry_lists_the_cache_and_its_permissions() {
        let cache = CacheId::now_v7();
        let mut targets = ApiKeyTargetMasks::default();
        targets.caches.insert(
            cache,
            cache_mask_from(&[CachePermission::ViewCache, CachePermission::WriteStore]),
        );
        let names = ApiKeyProjectCacheNames {
            projects: Default::default(),
            caches: [(cache, "nix-cache".to_string())].into(),
        };

        let info = build_api_key_info(MApi::default(), &targets, &names);

        assert_eq!(info.caches.len(), 1);
        assert_eq!(info.caches[0].cache, "nix-cache");
        assert_eq!(info.caches[0].permissions, ["viewCache", "writeStore"]);
        assert!(info.projects.is_empty());
        assert!(info.permissions.is_empty());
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
