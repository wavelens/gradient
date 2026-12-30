/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::refusal::CacheRefusal;
use crate::access::{
    AccessRefusal, effective_cache_role_and_mask, ensure_name_not_reserved, has_cache_permission,
};
use crate::api_spec::CachePath;
use crate::audit::{Audit, changed_fields};
use crate::authorization::{ApiKeyContext, MaybeApiKey, reject_api_key_authentication};
use crate::endpoints::access::{TeamNameAndDisplayName, team_names};
use crate::endpoints::projects::workers::reauth_project_workers;
use crate::endpoints::teams::management::lookup_team_id_by_name_if_user_is_team_admin_or_superuser;
use crate::error::{WebError, WebResult, require_create_permission};
use crate::extractors::{JsonBody, Query};
use crate::helpers::{CreatedEntityResponse, ok_json};
use crate::names::{CacheDisplayName, CacheName};
use crate::permissions::{
    CachePermission, Permission, cache_mask_grants, cache_mask_to_vec, mask_grants,
};
use crate::resource::Resource;
use crate::scope::{CacheScope, Readable, Requires, RequiresUnmanaged, can};
use anyhow::Context;
use axum::Extension;
use axum::Json;
use axum::extract::State;
pub use gradient_api_types::{
    CacheNameAndDisplayName, CacheResponse, MakeCacheRequest, PatchCacheRequest,
};
use gradient_core::{CacheCreationLimit, ServerState};
use gradient_db::WebDb;
use gradient_db::access::CacheRoleAndPermissionMask;
use gradient_db::reserved_names::{ReservedNameKind, is_reserved_for_others};
use gradient_entity::cache_upstream::CacheUpstreamKind;
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_sources::{format_cache_public_key, generate_signing_key};
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseTransaction, DbErr, TransactionTrait,
};
use std::collections::HashMap;
use std::sync::Arc;

fn build_cache_response_body_from_cache_row_owner_team_names_public_key_and_caller_role_permission_mask(
    cache: MCache,
    owner_team: Option<TeamNameAndDisplayName>,
    public_key: String,
    access: Option<CacheRoleAndPermissionMask>,
    public_caches_using_login: Vec<CacheNameAndDisplayName>,
) -> CacheResponse {
    let (role, permissions) = access.map_or((None, 0), |access| (access.role, access.permissions));
    CacheResponse {
        owner_team,
        id: cache.id,
        name: cache.name,
        display_name: cache.display_name,
        description: cache.description,
        active: cache.active,
        priority: cache.priority,
        local_priority: cache.local_priority,
        max_storage_gb: cache.max_storage_gb,
        pull_through: cache.pull_through,
        public_key,
        public: cache.public,
        created_by: cache
            .created_by
            .filter(|_| cache_mask_grants(permissions, CachePermission::ViewCache)),
        created_at: cache.created_at,
        managed: cache.managed,
        can_edit: cache_mask_grants(permissions, CachePermission::ManageCacheSettings),
        permissions: cache_mask_to_vec(permissions),
        role,
        public_caches_using_login,
    }
}

fn validate_max_storage_gb(value: i64) -> WebResult<i32> {
    i32::try_from(value)
        .ok()
        .filter(|gb| *gb >= 0)
        .ok_or_else(|| CacheRefusal::MaxStorageOutOfRange.into())
}

#[utoipa::path(
    get,
    path = "/cache-name-available",
    operation_id = "checkCacheNameAvailable",
    tag = "caches",
    summary = "Check cache name availability",
    description = "Returns `true` if the caller can use the name. Returns `false` for a name in use and for a name that is reserved after a rename or deletion.",
    params(("name" = String, Query)),
    responses((status = OK, description = "Availability result", body = bool, content_type = "application/json"), WebError)
)]
pub async fn get_cache_name_available(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Query(params): Query<HashMap<String, String>>,
) -> WebResult<Json<BaseResponse<bool>>> {
    let name = params.get("name").cloned().unwrap_or_default();
    let Ok(name) = CacheName::try_from(name) else {
        return Ok(ok_json(false));
    };
    let unavailable = is_cache_name_unavailable(&state.web_db, name.as_str(), &user).await?;
    Ok(ok_json(!unavailable))
}

pub(crate) async fn is_cache_name_unavailable<C: ConnectionTrait>(
    db: &C,
    name: &str,
    user: &MUser,
) -> Result<bool, DbErr> {
    Ok(gradient_db::caches::by_name(db, name).await?.is_some()
        || is_reserved_for_others(db, ReservedNameKind::Cache, name, user).await?)
}

type PaginatedCache = Paginated<gradient_api_types::Cache>;

#[utoipa::path(
    get,
    path = "/caches",
    operation_id = "listCaches",
    tag = "caches",
    summary = "List caches",
    description = "List binary caches for the current user in a paginated list. Include caches that belong to the user and caches that other members share with the user. Include caches that project subscriptions make available. Sort the list by display name. API keys with cache scope show only the cache in their scope. Other API keys show caches that projects they can view subscribe to. Keys with cache permission also show caches that include a role for the owner. Keys of a superuser with `readSuperuser` show every cache. Keys with a pinned project limit the list to that project.",
    params(PaginationParams),
    responses((status = OK, description = "Paginated cache list", body = PaginatedCache), WebError)
)]
pub async fn get(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(MaybeApiKey(api_key)): Extension<MaybeApiKey>,
    Query(params): Query<PaginationParams>,
) -> WebResult<Json<BaseResponse<PaginatedCache>>> {
    let condition = match api_key {
        None => gradient_db::caches::visible_to_user(user.id),
        Some(_) if user.superuser => Condition::all(),
        Some(key) => sql_condition_for_caches_api_key_can_list(user.id, &key),
    };
    let listing = crate::helpers::paginate(
        gradient_db::caches::ordered_by_name(condition),
        &state.web_db,
        &params,
    )
    .await?;

    Ok(ok_json(listing.map(gradient_api_types::Cache::from)))
}

fn sql_condition_for_caches_api_key_can_list(user_id: UserId, key: &ApiKeyContext) -> Condition {
    let mut condition = Condition::any().add(Expr::val(false));
    let visible_projects = key.visible_project_ids();
    if visible_projects
        .as_ref()
        .is_none_or(|projects| !projects.is_empty())
    {
        condition = condition.add(
            gradient_db::caches::subscribed_binary_caches_of_projects_visible_to_user(
                user_id,
                visible_projects,
            ),
        );
    }
    let direct_role = gradient_db::caches::binary_caches_with_direct_cache_role_for_user(user_id);
    if key.all_caches_mask != 0 {
        condition = condition.add(direct_role);
    } else {
        let caches = key
            .targets
            .caches
            .iter()
            .filter(|(_, mask)| **mask != 0)
            .map(|(cache, _)| *cache);
        condition = condition.add(direct_role.add(CCache::Id.is_in(caches)));
    }
    condition
}

#[utoipa::path(
    put,
    path = "/caches",
    operation_id = "createCache",
    tag = "caches",
    summary = "Create cache",
    description = "Create a new binary cache with an auto-generated signing key. Only signed-in sessions can call this endpoint. API keys cannot create caches. `owner_team` can place a cache in a team where the caller is an Admin.",
    request_body = MakeCacheRequest,
    responses((status = OK, description = "Cache created", body = CreatedEntityResponse), WebError)
)]
pub async fn put(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    Extension(MaybeApiKey(api_key)): Extension<MaybeApiKey>,
    JsonBody(body): JsonBody<MakeCacheRequest>,
) -> WebResult<Json<BaseResponse<CreatedEntityResponse>>> {
    reject_api_key_authentication(api_key.as_ref())?;
    if let Some(refusal) = cache_creation_refusal(
        &state.config,
        &*state.extensions.cache_creation_limit,
        &user,
    )
    .await?
    {
        return Err(refusal);
    }

    let max_storage_gb = validate_max_storage_gb(body.max_storage_gb.unwrap_or(0))?;

    let existing_cache = gradient_db::caches::by_name(&state.web_db, body.name.as_str()).await?;

    if existing_cache.is_some() {
        return Err(WebError::already_exists(Resource::CacheName));
    }
    ensure_name_not_reserved(
        &state.web_db,
        ReservedNameKind::Cache,
        body.name.as_str(),
        &user,
    )
    .await?;

    let owner_team = match body.owner_team.as_deref() {
        Some(name) => Some(
            lookup_team_id_by_name_if_user_is_team_admin_or_superuser(
                &state.web_db,
                &user,
                api_key.as_ref(),
                name,
            )
            .await?,
        ),
        None => None,
    };

    let (private_key, public_key) =
        generate_signing_key(&state.config.secrets.crypt_file).context("generate signing key")?;

    let tx = state.web_db.inner().begin().await?;
    let cache = insert_cache_with_upstream_and_admin(
        &tx,
        MCache {
            id: CacheId::now_v7(),
            name: body.name.to_string(),
            active: true,
            display_name: body.display_name.trim().to_string(),
            description: body.description.trim().to_string(),
            priority: body.priority,
            local_priority: body.local_priority,
            public_key,
            private_key,
            public: body.public.unwrap_or(false),
            owner_team,
            created_by: Some(user.id),
            created_at: gradient_types::now(),
            max_storage_gb,
            pull_through: body.pull_through.unwrap_or(true),
            ..Default::default()
        },
    )
    .await?;
    tx.commit().await?;

    write_binary_cache_audit_log(&audit, &cache).await;

    let url = frontend_page_urls::cache(&state.config.server.frontend_url, &cache.name);
    Ok(ok_json(CreatedEntityResponse::new(
        cache.id, cache.name, url,
    )))
}

pub(crate) async fn cache_creation_refusal(
    config: &RuntimeConfig,
    cache_creation_limit: &dyn CacheCreationLimit,
    user: &MUser,
) -> WebResult<Option<WebError>> {
    if let Err(refusal) = require_create_permission(config.permissions.create_cache, user) {
        return Ok(Some(refusal));
    }
    if !cache_creation_limit.allows_another_cache(user).await? {
        return Ok(Some(CacheRefusal::CacheLimitReached.into()));
    }
    Ok(None)
}

pub(crate) async fn insert_cache_with_upstream_and_admin(
    tx: &DatabaseTransaction,
    cache: MCache,
) -> WebResult<MCache> {
    let cache = gradient_db::rows::insert::<ECache, _>(tx, cache)
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::CacheName))?;

    gradient_db::rows::insert::<ECacheUpstream, _>(
        tx,
        MCacheUpstream {
            id: CacheUpstreamId::now_v7(),
            cache: cache.id,
            display_name: NIXOS_CACHE_NAME.to_string(),
            mode: CacheSubscriptionMode::ReadOnly,
            kind: CacheUpstreamKind::Http,
            url: Some(NIXOS_CACHE_URL.to_string()),
            public_key: Some(NIXOS_CACHE_PUBLIC_KEY.to_string()),
            ..Default::default()
        },
    )
    .await?;

    if let Some(user) = cache.created_by {
        gradient_db::rows::insert::<ECacheUser, _>(
            tx,
            MCacheUser {
                id: CacheUserId::now_v7(),
                cache: cache.id,
                user,
                role: BASE_CACHE_ROLE_ADMIN_ID,
            },
        )
        .await?;
    }

    Ok(cache)
}

pub(crate) async fn write_binary_cache_audit_log(audit: &Audit, cache: &MCache) {
    audit
        .write(
            Action::CacheCreate,
            EventOwner::cache(cache.id),
            serde_json::json!({ "cache_id": cache.id.to_string(), "name": cache.name, }),
        )
        .await;
}

#[utoipa::path(
    get,
    path = "/public-caches",
    operation_id = "listPublicCaches",
    tag = "caches",
    summary = "List public caches",
    description = "Returns every public cache. Does not require authentication. Servers that run with `GRADIENT_PUBLIC_LISTING=false` return `404`.",
    responses((status = OK, description = "Public cache list", body = Vec<gradient_api_types::Cache>), WebError)
)]
pub async fn get_public_caches(
    state: State<Arc<ServerState>>,
) -> WebResult<Json<BaseResponse<Vec<gradient_api_types::Cache>>>> {
    let caches = gradient_db::caches::all_public(&state.web_db).await?;

    Ok(ok_json(
        caches
            .into_iter()
            .map(|cache| gradient_api_types::Cache {
                created_by: None,
                ..cache.into()
            })
            .collect(),
    ))
}

#[utoipa::path(
    get,
    path = "/caches/{cache}",
    operation_id = "getCache",
    tag = "caches",
    summary = "Get cache",
    description = "Return the details of a cache. All callers can view public caches. Cache members and members of a subscribed project can view private caches. The visibility is the same as GET /caches. Other callers get a 404. Use permissions for the actions that a caller can run on this cache. Cache members get the permissions of their own cache role. The value of role is their strongest cache role. Members of a subscribed project get viewCache and readStore. role is null for every caller who isn't a cache member.",
    params(CachePath),
    responses((status = OK, description = "Cache details", body = CacheResponse), WebError)
)]
pub async fn get_cache(
    CacheScope {
        cache,
        user: maybe_user,
        api_key,
        ..
    }: CacheScope<Readable>,
    state: State<Arc<ServerState>>,
) -> WebResult<Json<BaseResponse<CacheResponse>>> {
    let public_key = format_cache_public_key(
        &state.config.secrets.crypt_file,
        cache.clone(),
        state.config.server.serve_url.clone(),
    )
    .context("derive public key")?;

    let access = match &maybe_user {
        Some(user) => {
            effective_cache_role_and_mask(&state.web_db, user.id, cache.id, api_key.as_ref())
                .await?
        }
        None => None,
    };
    let owner_team = team_names(&state.web_db, cache.owner_team)
        .await?
        .into_values()
        .next();
    let public_caches_using_login = if cache.public {
        Vec::new()
    } else {
        let base = state.config.server.serve_url.trim_end_matches('/');
        let url = format!("{base}/cache/{}", cache.name);
        let with_trailing_slash = format!("{url}/");
        gradient_db::caches::upstream::public_caches_for_urls(
            &state.web_db,
            &[url, with_trailing_slash],
        )
        .await?
        .into_iter()
        .map(|cache| CacheNameAndDisplayName {
            name: cache.name,
            display_name: cache.display_name,
        })
        .collect()
    };

    Ok(ok_json(build_cache_response_body_from_cache_row_owner_team_names_public_key_and_caller_role_permission_mask(
        cache, owner_team, public_key, access, public_caches_using_login,
    )))
}

#[utoipa::path(
    patch,
    path = "/caches/{cache}",
    operation_id = "patchCache",
    tag = "caches",
    summary = "Update cache",
    description = "Updates one or more cache fields. Requires `manageCacheSettings`. Managed caches cannot be edited via the API. Changes to `owner_team` also need `manageCacheMembers` and Admin of the new team. Only a signed-in session of a team Admin or a superuser can set `owner_team`. A key for the API can't set it.",
    params(CachePath),
    request_body = PatchCacheRequest,
    responses((status = OK, description = "Updated", body = String, content_type = "application/json"), WebError)
)]
pub async fn patch_cache(
    CacheScope {
        cache,
        user,
        api_key,
        ..
    }: CacheScope<RequiresUnmanaged<can::ManageCacheSettings>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
    JsonBody(body): JsonBody<PatchCacheRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let cache_id = cache.id;
    let prev_max_storage_gb = cache.max_storage_gb;
    let owner_team = match &body.owner_team {
        None => None,
        Some(owner_team) => {
            if !has_cache_permission(
                &state.web_db,
                user.id,
                cache_id,
                CachePermission::ManageCacheMembers,
                api_key.as_ref(),
            )
            .await?
            {
                return Err(AccessRefusal::MissingCachePermission(
                    CachePermission::ManageCacheMembers,
                )
                .into());
            }
            Some(match owner_team.as_deref() {
                Some(name) => Some(
                    lookup_team_id_by_name_if_user_is_team_admin_or_superuser(
                        &state.web_db,
                        &user,
                        api_key.as_ref(),
                        name,
                    )
                    .await?,
                ),
                None => None,
            })
        }
    };
    let fields = changed_fields([
        ("owner_team", owner_team.is_some()),
        ("name", body.name.is_some()),
        ("display_name", body.display_name.is_some()),
        ("description", body.description.is_some()),
        ("priority", body.priority.is_some()),
        ("local_priority", body.local_priority.is_some()),
        ("max_storage_gb", body.max_storage_gb.is_some()),
        ("pull_through", body.pull_through.is_some()),
    ]);
    let mut acache: ACache = cache.into();

    if let Some(name) = body.name {
        if gradient_db::caches::by_name(&state.web_db, name.as_str())
            .await?
            .is_some()
        {
            return Err(WebError::already_exists(Resource::CacheName));
        }
        ensure_name_not_reserved(&state.web_db, ReservedNameKind::Cache, name.as_str(), &user)
            .await?;
        acache.name = Set(name.into_inner());
    }

    if let Some(display_name) = body.display_name {
        let display_name = CacheDisplayName::try_from(display_name.trim().to_string())?;
        acache.display_name = Set(display_name.into_inner());
    }

    if let Some(description) = body.description {
        acache.description = Set(description.trim().to_string());
    }

    if let Some(priority) = body.priority {
        acache.priority = Set(priority);
    }

    if let Some(local_priority) = body.local_priority {
        acache.local_priority = Set(local_priority);
    }

    if let Some(pull_through) = body.pull_through {
        acache.pull_through = Set(pull_through);
    }

    if let Some(owner_team) = owner_team {
        acache.owner_team = Set(owner_team);
    }

    let mut raised_limit = false;
    if let Some(max_storage_gb) = body.max_storage_gb {
        let max_storage_gb = validate_max_storage_gb(max_storage_gb)?;
        raised_limit = max_storage_gb == 0 || max_storage_gb > prev_max_storage_gb;
        acache.max_storage_gb = Set(max_storage_gb);
    }

    gradient_db::rows::update::<ECache, _>(&state.web_db, acache)
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::CacheName))?;

    if raised_limit {
        let project_ids: Vec<ProjectId> =
            gradient_db::projects::caches::subscriptions_to(&state.web_db, cache_id)
                .await?
                .into_iter()
                .map(|oc| oc.project)
                .collect();
        for project in project_ids {
            if let Err(e) = gradient_ci::unpark_storage_full_for_project(
                &state.web_db,
                project,
                state.config.cache.max_storage_gb,
            )
            .await
            {
                tracing::warn!(error = %e, project_id = %project, "failed to unpark storage-full evals");
            }
        }
    }

    audit
        .write(Action::CacheUpdate, EventOwner::cache(cache_id), fields)
        .await;

    Ok(ok_json("Cache updated".to_string()))
}

async fn ensure_user_manages_cache_subscriptions(
    db: &WebDb,
    user: &MUser,
    projects: &[ProjectId],
) -> WebResult<()> {
    if user.superuser {
        return Ok(());
    }
    let grants = gradient_db::access::project_grants(db, user.id, projects.to_vec()).await?;
    let count = projects
        .iter()
        .filter(|project| {
            !grants.get(project).is_some_and(|grant| {
                mask_grants(grant.permissions, Permission::ManageSubscriptions)
            })
        })
        .count();
    if count > 0 {
        return Err(CacheRefusal::SubscribedProjectsNotAdministered { count }.into());
    }
    Ok(())
}

#[utoipa::path(
    delete,
    path = "/caches/{cache}",
    operation_id = "deleteCache",
    tag = "caches",
    summary = "Delete cache",
    description = "Deletes the cache. Requires `deleteCache`. Callers other than superusers also need `manageSubscriptions` in every subscribed project. Managed caches cannot be deleted via the API.",
    params(CachePath),
    responses((status = OK, description = "Deleted", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_cache(
    CacheScope {
        cache, db, user, ..
    }: CacheScope<RequiresUnmanaged<can::DeleteCache>>,
    audit: Audit,
    Extension(scheduler): Extension<Arc<gradient_scheduler::Scheduler>>,
) -> WebResult<Json<BaseResponse<String>>> {
    let cache_id = cache.id;
    let cache_name = cache.name.clone();

    let subscribing_projects: Vec<ProjectId> =
        gradient_db::projects::caches::subscriptions_to(&db.web_db, cache.id)
            .await?
            .into_iter()
            .map(|oc| oc.project)
            .collect();

    ensure_user_manages_cache_subscriptions(&db.web_db, &user, &subscribing_projects).await?;

    gradient_db::caches::demotion::delete_cache_releasing_upstream_holds(&db, cache).await?;
    for project in &subscribing_projects {
        reauth_project_workers(&db.web_db, &scheduler, *project).await;
    }

    audit.write(Action::CacheDelete, EventOwner::cache(cache_id), serde_json::json!({ "cache_id": cache_id.to_string(), "cache_name": cache_name, "subscribing_projects": subscribing_projects.iter().map(|o| o.to_string()).collect::<Vec<_>>(), })).await;

    Ok(ok_json("Cache deleted".to_string()))
}

#[utoipa::path(
    post,
    path = "/caches/{cache}/active",
    operation_id = "enableCache",
    tag = "caches",
    summary = "Enable cache",
    description = "Also allowed on a state-managed cache. The next server start restores the declared `active` value.",
    params(CachePath),
    responses((status = OK, description = "Enabled", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_cache_active(
    CacheScope { cache, db, .. }: CacheScope<Requires<can::ManageCacheSettings>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    let owner = EventOwner::cache(cache.id);
    gradient_db::caches::set_active(&db.web_db, cache, true).await?;
    audit
        .write(
            Action::CacheUpdate,
            owner,
            serde_json::json!({ "fields": ["active"], "active": true }),
        )
        .await;

    Ok(ok_json("Cache enabled".to_string()))
}

#[utoipa::path(
    delete,
    path = "/caches/{cache}/active",
    operation_id = "disableCache",
    tag = "caches",
    summary = "Disable cache",
    description = "Also allowed on a state-managed cache. The next server start restores the declared `active` value.",
    params(CachePath),
    responses((status = OK, description = "Disabled", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_cache_active(
    CacheScope { cache, db, .. }: CacheScope<Requires<can::ManageCacheSettings>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    let owner = EventOwner::cache(cache.id);
    gradient_db::caches::set_active(&db.web_db, cache, false).await?;
    audit
        .write(
            Action::CacheUpdate,
            owner,
            serde_json::json!({ "fields": ["active"], "active": false }),
        )
        .await;

    Ok(ok_json("Cache disabled".to_string()))
}

#[utoipa::path(
    post,
    path = "/caches/{cache}/public",
    operation_id = "makeCachePublic",
    tag = "caches",
    summary = "Make cache public",
    description = "Makes the cache readable without authentication, by the API and by Nix clients.",
    params(CachePath),
    responses((status = OK, description = "Cache is now public", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_cache_public(
    CacheScope { cache, db, .. }: CacheScope<RequiresUnmanaged<can::ManageCacheSettings>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    let owner = EventOwner::cache(cache.id);
    gradient_db::caches::set_public(&db.web_db, cache, true).await?;
    audit
        .write(
            Action::CacheUpdate,
            owner,
            serde_json::json!({ "fields": ["public"], "public": true }),
        )
        .await;

    Ok(ok_json("Cache is now public".to_string()))
}

#[utoipa::path(
    delete,
    path = "/caches/{cache}/public",
    operation_id = "makeCachePrivate",
    tag = "caches",
    summary = "Make cache private",
    description = "Requires credentials to read the cache, by the API and by Nix clients.",
    params(CachePath),
    responses((status = OK, description = "Cache is now private", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_cache_public(
    CacheScope { cache, db, .. }: CacheScope<RequiresUnmanaged<can::ManageCacheSettings>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    let owner = EventOwner::cache(cache.id);
    gradient_db::caches::set_public(&db.web_db, cache, false).await?;
    audit
        .write(
            Action::CacheUpdate,
            owner,
            serde_json::json!({ "fields": ["public"], "public": false }),
        )
        .await;

    Ok(ok_json("Cache is now private".to_string()))
}

#[cfg(test)]
mod tests {
    use super::validate_max_storage_gb;

    #[test]
    fn validate_max_storage_gb_accepts_zero_and_positive() {
        assert_eq!(validate_max_storage_gb(0).ok(), Some(0));
        assert_eq!(validate_max_storage_gb(500).ok(), Some(500));
        assert_eq!(
            validate_max_storage_gb(i64::from(i32::MAX)).ok(),
            Some(i32::MAX)
        );
    }

    #[test]
    fn validate_max_storage_gb_rejects_negative_and_too_large() {
        assert!(validate_max_storage_gb(-1).is_err());
        assert!(validate_max_storage_gb(i64::from(i32::MAX) + 1).is_err());
    }
}
