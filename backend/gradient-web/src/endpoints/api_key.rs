/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{CacheAccess, Caller, caller_cache_mask, caller_project_mask, load_cache};
use crate::audit::Audit;
use crate::authorization::{
    ApiKeyTargetMasks, credential_insert_error_to_http_error, generate_api_key, hash_api_key,
};
use crate::error::{WebError, WebResult, require_create_permission};
use crate::helpers::OptionExt;
use crate::ip_allowlist::normalize_allowed_ips;
use crate::lookup::require;
use crate::permissions::{
    CachePermission, Permission, PermissionMask, cache_mask_to_vec, cache_mask_to_wire,
    mask_grants, mask_to_vec, mask_with_view_project_permission, parse_cache_permission_list,
    parse_permission_list, project_permission_mask_to_wire_names, server_wide_mask,
    superuser_permissions_mask,
};
use crate::refusal::{Change, Refusal, RefusalStatus, SharedRefusal};
use crate::resource::Resource;
use chrono::Duration;
use gradient_api_types::{
    ApiKeyCachePermission, ApiKeyInfo, CreateApiKeyRequest, PatchApiKeyRequest, ProjectPermissions,
};
use gradient_db::api_keys::AllowedProjectCachePermissions;
use gradient_db::lookup::{by_ids, get_any_project_by_name};
use gradient_db::{DbContext, WebDb};
use gradient_types::consts::NULL_TIME;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::{IntoActiveModel, TransactionTrait};
use std::collections::HashMap;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ApiKeyRequestRefusal {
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
        "'{name}' is outside the key's owner. A project key can name only its project and the caches linked to that project. A cache key can name only its cache."
    )]
    NameNotAllowedForKey { name: String },
    #[error(
        "The project can grant fewer permissions on cache `{name}` than the key can request. A project key can have `readStore` only on caches that the project can read. The key can have `writeStore` only on caches that the project can write."
    )]
    ProjectLacksCachePermission { name: String },
    #[error(
        "Only user keys can have `permissions` or `cache_permissions` for all projects and caches. Give a project key or cache key its permissions in `projects` and `caches`."
    )]
    AllScopePermissionsNotAllowed,
}

impl Refusal for ApiKeyRequestRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::GrantUnheldCachePermissions(_)
            | Self::GrantUnheldProjectPermissions(_)
            | Self::NonSuperuserGrantsSuperuserRightsOnApiKey(_) => RefusalStatus::Forbidden,
            Self::UnknownProjectOrNotMember { .. }
            | Self::NoPermissionsSelected
            | Self::ApiKeyExpiryShorterThanOneDay
            | Self::ApiKeySecretRegenerationForRevokedOrExpiredKey
            | Self::ServerWidePermissionOnScopedKey
            | Self::DuplicateProjectOrCache { .. }
            | Self::NameNotAllowedForKey { .. }
            | Self::ProjectLacksCachePermission { .. }
            | Self::AllScopePermissionsNotAllowed => RefusalStatus::BadRequest,
        }
    }

    fn missing_permission_wire_names(&self) -> Vec<&'static str> {
        match self {
            Self::GrantUnheldCachePermissions(permissions) => {
                permissions.iter().map(|p| p.as_wire_name()).collect()
            }
            Self::GrantUnheldProjectPermissions(permissions)
            | Self::NonSuperuserGrantsSuperuserRightsOnApiKey(permissions) => {
                permissions.iter().map(|p| p.as_wire_name()).collect()
            }
            _ => Vec::new(),
        }
    }
}

pub(crate) fn build_api_key_info(
    key: MApi,
    targets: &ApiKeyTargetMasks,
    names: &ApiKeyProjectCacheNames,
    created_by: Option<String>,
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
        created_by,
    }
}

fn wire_names(names: Vec<&'static str>) -> Vec<String> {
    names.into_iter().map(String::from).collect()
}

pub(crate) fn fmt_dt(dt: chrono::NaiveDateTime) -> String {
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

fn audit_owner(owner: ApiKeyOwner) -> EventOwner {
    match owner {
        ApiKeyOwner::User(_) => EventOwner::default(),
        ApiKeyOwner::Project(project) => EventOwner::project(project),
        ApiKeyOwner::Cache(cache) => EventOwner::cache(cache),
    }
}

async fn resolve_project_for_api_key(
    db: &DbContext,
    user_id: UserId,
    name: &str,
) -> WebResult<ProjectId> {
    let trimmed = name.trim();
    let unknown = || ApiKeyRequestRefusal::UnknownProjectOrNotMember {
        project: trimmed.to_string(),
    };
    let project = get_any_project_by_name(db, trimmed.into())
        .await?
        .ok_or_else(unknown)?;
    let is_member = crate::access::has_permission(
        &db.web_db,
        user_id,
        project.id,
        Permission::ViewProject,
        None,
    )
    .await?;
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

async fn resolve_project_and_cache_ids(
    db: &WebDb,
    owner: ApiKeyOwner,
) -> WebResult<
    Option<(
        HashMap<String, ProjectId>,
        HashMap<String, CacheId>,
        AllowedProjectCachePermissions,
    )>,
> {
    let Some(allowed) = gradient_db::api_keys::get_owner_projects_and_caches(db, owner).await?
    else {
        return Ok(None);
    };
    let project_ids: Vec<ProjectId> = allowed.projects.iter().copied().collect();
    let cache_ids: Vec<CacheId> = allowed.caches.keys().copied().collect();
    Ok(Some((
        by_ids::<EProject, _>(db, &project_ids)
            .await?
            .into_iter()
            .map(|(id, project)| (project.name, id))
            .collect(),
        by_ids::<ECache, _>(db, &cache_ids)
            .await?
            .into_iter()
            .map(|(id, cache)| (cache.name, id))
            .collect(),
        allowed,
    )))
}

fn name_not_allowed_for_key(name: &str) -> WebError {
    ApiKeyRequestRefusal::NameNotAllowedForKey {
        name: name.trim().to_string(),
    }
    .into()
}

struct ApiKeyPermissionMasks {
    all_projects: PermissionMask,
    all_caches: PermissionMask,
    targets: ApiKeyTargetMasks,
}

pub(crate) struct ApiKeyProjectCacheNames {
    pub(crate) projects: HashMap<ProjectId, String>,
    pub(crate) caches: HashMap<CacheId, String>,
}

impl ApiKeyProjectCacheNames {
    pub(crate) async fn of<'a>(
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
        return Err(ApiKeyRequestRefusal::NoPermissionsSelected.into());
    }
    let granted = caller_cache_mask(db, Caller::User(user), cache_id, None).await?;
    if mask & !granted != 0 {
        return Err(
            ApiKeyRequestRefusal::GrantUnheldCachePermissions(cache_mask_to_vec(mask & !granted))
                .into(),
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
        return Err(ApiKeyRequestRefusal::NoPermissionsSelected.into());
    }
    let mask = mask_with_view_project_permission(requested);
    match project {
        Some(_) if mask & server_wide_mask() != 0 => {
            Err(ApiKeyRequestRefusal::ServerWidePermissionOnScopedKey.into())
        }
        Some(project) => {
            let granted = caller_project_mask(db, Caller::User(user), project, None).await?;
            if mask & !granted != 0 {
                return Err(
                    ApiKeyRequestRefusal::GrantUnheldProjectPermissions(mask_to_vec(
                        mask & !granted,
                    ))
                    .into(),
                );
            }
            Ok(mask)
        }
        None => {
            if mask_grants(mask, Permission::CreateProject) {
                require_create_permission(create_project, user)?;
            }
            if mask & superuser_permissions_mask() != 0 && !user.superuser {
                return Err(
                    ApiKeyRequestRefusal::NonSuperuserGrantsSuperuserRightsOnApiKey(mask_to_vec(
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
    editor: &MUser,
    owner: ApiKeyOwner,
    permissions: &[String],
    cache_permissions: &[String],
    projects: &[ProjectPermissions],
    caches: &[ApiKeyCachePermission],
) -> WebResult<ApiKeyPermissionMasks> {
    let create_project = db.config.permissions.create_project;
    let owner_targets = resolve_project_and_cache_ids(&db.web_db, owner).await?;
    if owner_targets.is_some() && !(permissions.is_empty() && cache_permissions.is_empty()) {
        return Err(ApiKeyRequestRefusal::AllScopePermissionsNotAllowed.into());
    }
    let mut targets = ApiKeyTargetMasks::default();
    for entry in projects {
        let project = match &owner_targets {
            Some((allowed, _, _)) => *allowed
                .get(entry.project.trim())
                .ok_or_else(|| name_not_allowed_for_key(&entry.project))?,
            None => resolve_project_for_api_key(db, editor.id, &entry.project).await?,
        };
        let mask = reject_api_key_permissions_not_held_by_owner(
            &db.web_db,
            create_project,
            editor,
            Some(project),
            &entry.permissions,
        )
        .await?;
        if targets.projects.insert(project, mask).is_some() {
            return Err(ApiKeyRequestRefusal::DuplicateProjectOrCache {
                name: entry.project.clone(),
            }
            .into());
        }
    }
    for entry in caches {
        let cache = match &owner_targets {
            Some((_, allowed, _)) => *allowed
                .get(entry.cache.trim())
                .ok_or_else(|| name_not_allowed_for_key(&entry.cache))?,
            None => resolve_readable_cache_id(db, editor, &entry.cache).await?,
        };
        let mask = held_cache_permissions(&db.web_db, editor, cache, &entry.permissions).await?;
        if let Some((_, _, allowed)) = &owner_targets
            && allowed.excess_cache_permissions(cache, mask) != 0
        {
            return Err(ApiKeyRequestRefusal::ProjectLacksCachePermission {
                name: entry.cache.trim().to_string(),
            }
            .into());
        }
        if targets.caches.insert(cache, mask).is_some() {
            return Err(ApiKeyRequestRefusal::DuplicateProjectOrCache {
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
            editor,
            None,
            permissions,
        )
        .await?
    };
    if !targets.is_empty() && all_projects & server_wide_mask() != 0 {
        return Err(ApiKeyRequestRefusal::ServerWidePermissionOnScopedKey.into());
    }
    let all_caches = parse_cache_permission_list(cache_permissions, "GET /user/keys/permissions")?;
    if all_projects == 0 && all_caches == 0 && targets.is_empty() {
        return Err(ApiKeyRequestRefusal::NoPermissionsSelected.into());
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

pub(crate) async fn load_owned_api_key(
    db: &WebDb,
    owner: ApiKeyOwner,
    api_id: ApiId,
) -> WebResult<MApi> {
    let api_key = require::<EApi>(db, api_id).await?;
    if api_key.owner() != Some(owner) {
        return Err(WebError::not_found(Resource::ApiKey));
    }
    Ok(api_key)
}

pub(crate) async fn list_keys_for_owner(
    db: &WebDb,
    owner: ApiKeyOwner,
) -> WebResult<Vec<ApiKeyInfo>> {
    let api_keys = gradient_db::api_keys::list_by_owner(db, owner).await?;
    let mut targets = gradient_db::api_keys::target_masks_of(
        db,
        &api_keys.iter().map(|key| key.id).collect::<Vec<_>>(),
    )
    .await?;
    let names = ApiKeyProjectCacheNames::of(db, targets.values()).await?;
    let creators =
        gradient_db::users::usernames_by_id(db, api_keys.iter().map(|key| key.created_by)).await?;
    Ok(api_keys
        .into_iter()
        .map(|key| {
            let key_targets = targets.remove(&key.id).unwrap_or_default();
            let created_by = key.created_by.and_then(|id| creators.get(&id).cloned());
            build_api_key_info(key, &key_targets, &names, created_by)
        })
        .collect())
}

pub(crate) async fn create_key_for_owner(
    db: &DbContext,
    audit: &Audit,
    owner: ApiKeyOwner,
    editor: &MUser,
    session: &MSession,
    body: CreateApiKeyRequest,
) -> WebResult<String> {
    if body.expires_in_days == Some(0) {
        return Err(ApiKeyRequestRefusal::ApiKeyExpiryShorterThanOneDay.into());
    }
    if body.name.trim().is_empty() {
        return Err(SharedRefusal::EmptyField("name").into());
    }
    if gradient_db::api_keys::by_owner_and_name(&db.web_db, owner, &body.name)
        .await?
        .is_some()
    {
        return Err(WebError::already_exists(Resource::ApiKeyName));
    }

    let masks = check_key_permissions(
        db,
        editor,
        owner,
        &body.permissions,
        &body.cache_permissions,
        &body.projects,
        &body.caches,
    )
    .await?;

    let targets = masks.targets.clone();
    let raw_key = generate_api_key();
    let api_key = MApi {
        id: ApiId::now_v7(),
        name: body.name.clone(),
        key: hash_api_key(&raw_key),
        last_used_at: *NULL_TIME,
        created_at: gradient_types::now(),
        expires_at: body
            .expires_in_days
            .map(|days| gradient_types::now() + Duration::days(days as i64)),
        permission: masks.all_projects,
        cache_permission: masks.all_caches,
        allowed_ips: normalize_allowed_ips(body.allowed_ips.clone())?,
        created_by: Some(editor.id),
        ..Default::default()
    }
    .set_owner_columns(owner);

    let inserted =
        gradient_db::users::insert_credential_after_locking_user_row_and_rechecking_authorisation(
            db.web_db.inner(),
            editor.id,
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

    audit.write(Action::ApiKeyCreate, audit_owner(owner), serde_json::json!({ "api_key_id": inserted.id.to_string(), "name": body.name, "expires_in_days": body.expires_in_days, "permissions_mask": masks.all_projects, "cache_permissions_mask": masks.all_caches, "targets": audit_target_masks(&masks.targets), }))
    .await;

    Ok(format!("GRAD{raw_key}"))
}

pub(crate) async fn update_api_key(
    db: &DbContext,
    audit: &Audit,
    owner: ApiKeyOwner,
    editor: &MUser,
    api_id: ApiId,
    body: PatchApiKeyRequest,
) -> WebResult<ApiKeyInfo> {
    let api_key = load_owned_api_key(&db.web_db, owner, api_id).await?;
    if api_key.managed {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::ApiKey).into());
    }

    let allowed_ips = normalize_allowed_ips(body.allowed_ips)?;
    if allowed_ips
        .as_deref()
        .is_some_and(|ips| ips != api_key.allowed_ips.as_deref().unwrap_or_default())
    {
        ensure_editor_holds_key_permissions(db, editor, owner, &api_key).await?;
    }

    let previous_mask = api_key.permission;
    let previous_cache_mask = api_key.cache_permission;
    let previous_targets = gradient_db::api_keys::target_masks(&db.web_db, api_id).await?;
    let previous_name = api_key.name.clone();
    let mut active: AApi = api_key.into_active_model();

    if let Some(name) = body.name {
        if name.trim().is_empty() {
            return Err(SharedRefusal::EmptyField("name").into());
        }
        if name != previous_name
            && gradient_db::api_keys::other_with_name(&db.web_db, owner, &name, api_id)
                .await?
                .is_some()
        {
            return Err(WebError::already_exists(Resource::ApiKeyName));
        }
        active.name = Set(name);
    }
    let mut new_mask = previous_mask;
    let mut new_cache_mask = previous_cache_mask;
    let mut new_targets = previous_targets.clone();
    let changes_permissions = body.permissions.is_some()
        || body.cache_permissions.is_some()
        || body.projects.is_some()
        || body.caches.is_some();
    if changes_permissions {
        let names =
            ApiKeyProjectCacheNames::of(&db.web_db, std::iter::once(&previous_targets)).await?;
        let masks = check_key_permissions(
            db,
            editor,
            owner,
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
        active.permission = Set(new_mask);
        active.cache_permission = Set(new_cache_mask);
    }
    if let Some(canon) = allowed_ips {
        active.allowed_ips = Set(if canon.is_empty() { None } else { Some(canon) });
    }

    let tx = db.web_db.inner().begin().await?;
    let updated = gradient_db::rows::update::<EApi, _>(&tx, active)
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::ApiKeyName))?;
    if changes_permissions {
        gradient_db::api_keys::replace_target_masks(&tx, api_id, &new_targets).await?;
    }
    tx.commit().await?;

    audit.write(Action::ApiKeyUpdate, audit_owner(owner), serde_json::json!({ "api_key_id": api_id.to_string(), "previous_name": previous_name, "new_name": updated.name, "previous_permissions_mask": previous_mask, "new_permissions_mask": new_mask, "previous_cache_permissions_mask": previous_cache_mask, "new_cache_permissions_mask": new_cache_mask, "previous_targets": audit_target_masks(&previous_targets), "new_targets": audit_target_masks(&new_targets), }))
    .await;

    let names = ApiKeyProjectCacheNames::of(&db.web_db, std::iter::once(&new_targets)).await?;
    let created_by = gradient_db::users::usernames_by_id(&db.web_db, [updated.created_by])
        .await?
        .into_values()
        .next();
    Ok(build_api_key_info(
        updated,
        &new_targets,
        &names,
        created_by,
    ))
}

pub(crate) async fn delete_api_key(db: &WebDb, audit: &Audit, api_key: MApi) -> WebResult<()> {
    if api_key.managed {
        return Err(SharedRefusal::StateManaged(Change::Delete, Resource::ApiKey).into());
    }
    let (api_key_id, name) = (api_key.id, api_key.name.clone());
    let owner = api_key.owner().or_not_found(Resource::ApiKey)?;
    gradient_db::rows::delete::<EApi, _>(db, api_key).await?;
    audit
        .write(
            Action::ApiKeyDelete,
            audit_owner(owner),
            serde_json::json!({ "api_key_id": api_key_id.to_string(), "name": name, }),
        )
        .await;
    Ok(())
}

pub(crate) async fn revoke_api_key(
    db: &WebDb,
    audit: &Audit,
    owner: ApiKeyOwner,
    api_id: ApiId,
) -> WebResult<String> {
    let api_key = load_owned_api_key(db, owner, api_id).await?;
    if api_key.managed {
        return Err(SharedRefusal::StateManaged(Change::Revoke, Resource::ApiKey).into());
    }
    if api_key.revoked_at.is_some() {
        return Ok("API-Key already revoked".to_string());
    }
    gradient_db::api_keys::revoke(db, api_key, gradient_types::now()).await?;
    audit
        .write(
            Action::ApiKeyRevoke,
            audit_owner(owner),
            serde_json::json!({ "api_key_id": api_id.to_string() }),
        )
        .await;
    Ok("API-Key revoked".to_string())
}

async fn ensure_editor_holds_key_permissions(
    db: &DbContext,
    editor: &MUser,
    owner: ApiKeyOwner,
    api_key: &MApi,
) -> WebResult<()> {
    if owner.user().is_some() {
        return Ok(());
    }
    let targets = gradient_db::api_keys::target_masks(&db.web_db, api_key.id).await?;
    let names = ApiKeyProjectCacheNames::of(&db.web_db, std::iter::once(&targets)).await?;
    check_key_permissions(
        db,
        editor,
        owner,
        &wire_names(project_permission_mask_to_wire_names(api_key.permission)),
        &wire_names(cache_mask_to_wire(api_key.cache_permission)),
        &names.to_project_permissions(&targets),
        &names.to_cache_permission_entries(&targets),
    )
    .await?;
    Ok(())
}

pub(crate) async fn replace_api_key_secret(
    db: &DbContext,
    audit: &Audit,
    owner: ApiKeyOwner,
    editor: &MUser,
    session: &MSession,
    api_id: ApiId,
) -> WebResult<String> {
    let api_key = load_owned_api_key(&db.web_db, owner, api_id).await?;
    if api_key.managed {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::ApiKey).into());
    }
    if !api_key.is_usable_at(gradient_types::now()) {
        return Err(ApiKeyRequestRefusal::ApiKeySecretRegenerationForRevokedOrExpiredKey.into());
    }
    ensure_editor_holds_key_permissions(db, editor, owner, &api_key).await?;

    let raw_key = generate_api_key();
    let key_hash = hash_api_key(&raw_key);
    gradient_db::users::insert_credential_after_locking_user_row_and_rechecking_authorisation(
        db.web_db.inner(),
        editor.id,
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
            audit_owner(owner),
            serde_json::json!({ "api_key_id": api_id.to_string() }),
        )
        .await;

    Ok(format!("GRAD{raw_key}"))
}

#[cfg(test)]
mod tests {
    use super::{ApiKeyProjectCacheNames, ApiKeyTargetMasks, build_api_key_info};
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

        let info = build_api_key_info(MApi::default(), &targets, &names, None);

        assert_eq!(info.caches.len(), 1);
        assert_eq!(info.caches[0].cache, "nix-cache");
        assert_eq!(info.caches[0].permissions, ["viewCache", "writeStore"]);
        assert!(info.projects.is_empty());
        assert!(info.permissions.is_empty());
    }
}
