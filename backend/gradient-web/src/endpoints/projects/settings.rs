/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::refusal::ProjectRefusal;
use crate::access::{CacheAccess, Caller, cache_admin_emails, has_cache_permission, load_cache};
use crate::api_spec::ProjectPath;
use crate::audit::Audit;
use crate::endpoints::projects::workers::reauth_project_workers;
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::ok_json;
use crate::resource::Resource;
use crate::scope::{Member, ProjectScope, Requires, RequiresUnmanaged, can};
use axum::extract::State;
use axum::{Extension, Json};
use gradient_api_types::SUBSCRIPTION_REQUESTED_TEXT;
pub use gradient_api_types::{CacheSubscriptionItem, SubscribeCacheRequest, SubscriptionStatus};
use gradient_ci::CiContext;
use gradient_core::ServerState;
use gradient_db::deliveries::release_sbom::enqueue_sign_release_sboms;
use gradient_db::lookup::by_ids;
use gradient_db::{DbContext, WebDb};
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_notify::{SubscriptionEvent, SubscriptionMail};
use gradient_scheduler::Scheduler;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::permissions::{CachePermission, cache_mask_grants};
use gradient_types::*;
use sea_orm::IntoActiveModel;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

const MAX_PENDING_SUBSCRIPTIONS_PER_USER: u64 = 20;

#[derive(Deserialize, utoipa::ToSchema)]
pub struct UpdateCacheSubscriptionRequest {
    /// Left out: on for a subscription that writes to the cache, off for a read-only one.
    #[serde(default)]
    pub sign_outputs: Option<bool>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct SubscribableCache {
    pub name: String,
    pub display_name: String,
    pub owner_team: Option<String>,
    pub owner_team_display_name: Option<String>,
    pub public: bool,
    pub needs_approval: bool,
    pub approvers: Vec<String>,
}

async fn subscription_approvers(
    db: &WebDb,
    caches: &[CacheId],
) -> WebResult<HashMap<CacheId, Vec<String>>> {
    Ok(gradient_db::access::load_active_users_for_caches(
        db,
        caches,
        CachePermission::ManageCacheSubscriptions.bit(),
    )
    .await?
    .into_iter()
    .map(|(cache, users)| (cache, users.into_iter().map(|user| user.username).collect()))
    .collect())
}

#[utoipa::path(
    post,
    path = "/projects/{project}/public",
    operation_id = "makeProjectPublic",
    tag = "projects",
    summary = "Make project public",
    description = "Makes the project, its tasks, evaluations and builds readable without authentication. Requires the manage-project-settings permission; rejects state-managed projects.",
    params(ProjectPath),
    responses((status = OK, description = "Project is now public", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_project_public(
    ProjectScope { project, db, .. }: ProjectScope<RequiresUnmanaged<can::ManageProjectSettings>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    let owner = EventOwner::project(project.id);
    gradient_db::projects::set_public(&db.web_db, project, true).await?;
    audit
        .write(
            Action::ProjectUpdate,
            owner,
            serde_json::json!({ "fields": ["public"], "public": true }),
        )
        .await;

    Ok(ok_json("Project is now public".to_string()))
}

#[utoipa::path(
    delete,
    path = "/projects/{project}/public",
    operation_id = "makeProjectPrivate",
    tag = "projects",
    summary = "Make project private",
    description = "Restricts the project to its members. Requires the manage-project-settings permission; rejects state-managed projects.",
    params(ProjectPath),
    responses((status = OK, description = "Project is now private", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_project_public(
    ProjectScope { project, db, .. }: ProjectScope<RequiresUnmanaged<can::ManageProjectSettings>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    let owner = EventOwner::project(project.id);
    gradient_db::projects::set_public(&db.web_db, project, false).await?;
    audit
        .write(
            Action::ProjectUpdate,
            owner,
            serde_json::json!({ "fields": ["public"], "public": false }),
        )
        .await;

    Ok(ok_json("Project is now private".to_string()))
}

#[utoipa::path(
    get,
    path = "/projects/{project}/subscribe",
    operation_id = "listProjectSubscriptions",
    tag = "projects",
    summary = "List cache subscriptions",
    description = "Returns the binary caches this project currently uses as substituters.",
    params(ProjectPath),
    responses((status = OK, description = "Subscribed caches", body = Vec<CacheSubscriptionItem>), WebError)
)]
pub async fn get_project_subscribe(
    ProjectScope { project, db, .. }: ProjectScope<Member>,
) -> WebResult<Json<BaseResponse<Vec<CacheSubscriptionItem>>>> {
    Ok(ok_json(
        cache_subscription_items(&db.web_db, project.id).await?,
    ))
}

pub(crate) async fn cache_subscription_items(
    db: &WebDb,
    project: ProjectId,
) -> WebResult<Vec<CacheSubscriptionItem>> {
    let project_caches = gradient_db::projects::caches::subscriptions_of(db, project).await?;
    let pending = gradient_db::cache_subscription_requests::of_project(db, project).await?;

    let cache_ids: Vec<CacheId> = project_caches
        .iter()
        .map(|oc| oc.cache)
        .chain(pending.iter().map(|r| r.cache))
        .collect();
    let caches: HashMap<CacheId, MCache> = by_ids::<ECache, _>(db, &cache_ids).await?;

    let mut subscribed: Vec<CacheSubscriptionItem> = project_caches
        .into_iter()
        .filter_map(|subscription| {
            let cache = caches.get(&subscription.cache)?;
            Some(CacheSubscriptionItem {
                id: cache.id,
                name: cache.name.clone(),
                display_name: cache.display_name.clone(),
                public: cache.public,
                mode: subscription.mode,
                status: SubscriptionStatus::Active,
                managed: subscription.managed,
                sign_outputs: subscription.sign_outputs,
                approvers: Vec::new(),
            })
        })
        .collect();
    let pending_caches: Vec<CacheId> = pending.iter().map(|request| request.cache).collect();
    let mut approvers = subscription_approvers(db, &pending_caches).await?;
    for request in pending {
        let Some(cache) = caches.get(&request.cache) else {
            continue;
        };
        subscribed.push(CacheSubscriptionItem {
            id: cache.id,
            name: cache.name.clone(),
            display_name: cache.display_name.clone(),
            public: cache.public,
            sign_outputs: request.mode.writes_build_outputs_to_cache(),
            mode: request.mode,
            status: SubscriptionStatus::Pending,
            managed: false,
            approvers: approvers.remove(&cache.id).unwrap_or_default(),
        });
    }

    Ok(subscribed)
}

#[utoipa::path(
    post,
    path = "/projects/{project}/subscribe/{cache}",
    operation_id = "subscribeProjectToCache",
    tag = "projects",
    summary = "Subscribe to cache, or request a subscription",
    description = "Requires `manageSubscriptions` on the project, and the cache must be\nvisible to the caller.\n\nWhen the caller also holds `manageCacheSubscriptions` on the cache, or is\na superuser, the cache is added to the project's substituters\nimmediately. Otherwise a **subscription request** is recorded instead and\nthe response message is `Subscription requested`; a cache admin then\napproves it through\n`POST /caches/{cache}/subscription-requests/{project}`.",
    params(ProjectPath, ("cache" = String, Path)),
    request_body = Option<SubscribeCacheRequest>,
    responses((status = OK, description = "Subscribed, or subscription requested", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_project_subscribe_cache(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::ManageSubscriptions>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    body: Option<Json<Option<SubscribeCacheRequest>>>,
) -> WebResult<Json<BaseResponse<String>>> {
    let cache: String = params.param("cache")?;

    let cache = load_cache(
        &db,
        Caller::User(&user),
        api_key.as_ref(),
        cache,
        CacheAccess::Readable,
    )
    .await?;

    let already =
        gradient_db::projects::caches::subscription(&state.web_db, project.id, cache.id).await?;

    if already.is_some() {
        return Err(WebError::already_exists(Resource::CacheSubscription));
    }

    let pending = gradient_db::cache_subscription_requests::by_project_and_cache(
        &state.web_db,
        project.id,
        cache.id,
    )
    .await?;

    if pending.is_some() {
        return Err(WebError::already_exists(Resource::SubscriptionRequest));
    }

    let mode = body
        .and_then(|Json(b)| b?.mode)
        .unwrap_or(CacheSubscriptionMode::ReadWrite);
    let owner = EventOwner::project_cache(project.id, cache.id);

    let may_approve = user.superuser
        || has_cache_permission(
            &state.web_db,
            user.id,
            cache.id,
            CachePermission::ManageCacheSubscriptions,
            api_key.as_ref(),
        )
        .await?;

    if !may_approve {
        let pending = gradient_db::cache_subscription_requests::count_undecided_for_user(
            &state.web_db,
            user.id,
        )
        .await?;
        if pending >= MAX_PENDING_SUBSCRIPTIONS_PER_USER {
            return Err(ProjectRefusal::CacheRequestLimitReached {
                max: MAX_PENDING_SUBSCRIPTIONS_PER_USER,
            }
            .into());
        }

        gradient_db::rows::insert::<ECacheSubscriptionRequest, _>(
            &state.web_db,
            MCacheSubscriptionRequest {
                id: CacheSubscriptionRequestId::now_v7(),
                project: project.id,
                cache: cache.id,
                mode: mode.clone(),
                requested_by: user.id,
                created_at: gradient_types::now(),
            },
        )
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::SubscriptionRequest))?;

        if gradient_db::cache_subscription_requests::try_record_mail_send(
            &state.web_db,
            user.id,
            cache.id,
        )
        .await?
        {
            notify_cache_admins(&state.ci(), &project, &cache, &user, &mode).await;
        }
        audit
            .write(
                Action::CacheSubscriptionRequest,
                owner,
                serde_json::json!({ "mode": mode_label(&mode), "approved": false }),
            )
            .await;

        return Ok(ok_json(SUBSCRIPTION_REQUESTED_TEXT.to_string()));
    }

    let subscription =
        insert_project_cache_subscription(state.web_db.inner(), &project, &cache, mode).await?;
    on_cache_subscription_committed(&state.db(), &scheduler, &audit, &subscription).await;

    Ok(ok_json("Cache subscribed".to_string()))
}

pub(crate) async fn insert_project_cache_subscription(
    db: &impl sea_orm::ConnectionTrait,
    project: &MProject,
    cache: &MCache,
    mode: CacheSubscriptionMode,
) -> WebResult<MProjectCache> {
    let writes_to_cache = mode.writes_build_outputs_to_cache();
    let subscription = gradient_db::rows::insert::<EProjectCache, _>(
        db,
        MProjectCache {
            project: project.id,
            cache: cache.id,
            sign_outputs: writes_to_cache,
            mode,
            ..Default::default()
        },
    )
    .await
    .map_err(|e| WebError::from_db_err(e, Resource::CacheSubscription))?;
    if writes_to_cache {
        enqueue_sign_release_sboms(db, project.id).await?;
    }
    Ok(subscription)
}

pub(crate) async fn on_cache_subscription_committed(
    db: &DbContext,
    scheduler: &Scheduler,
    audit: &Audit,
    subscription: &MProjectCache,
) {
    let project = subscription.project;
    let writes_to_cache = subscription.mode.writes_build_outputs_to_cache();

    reauth_project_workers(&db.web_db, scheduler, project).await;

    // Re-queue the evaluations parked with `WaitingReason::NoCache`. Only ReadWrite and WriteOnly
    // subscriptions unblock builds. ReadOnly subscriptions leave the project without a push target.
    if writes_to_cache
        && let Err(e) = gradient_ci::unpark_no_cache_for_project(&db.web_db, project).await
    {
        tracing::warn!(
            error = %e,
            project_id = %project,
            "failed to unpark no-cache evaluations after cache subscription",
        );
    }

    if writes_to_cache {
        db.wake.run_signature_backfill_now.notify_one();
    }
    audit
        .write(
            Action::CacheSubscriptionRequest,
            EventOwner::project_cache(project, subscription.cache),
            serde_json::json!({ "mode": mode_label(&subscription.mode), "approved": true }),
        )
        .await;
}

async fn notify_cache_admins(
    ci: &CiContext,
    project: &MProject,
    cache: &MCache,
    requester: &MUser,
    mode: &CacheSubscriptionMode,
) {
    if !ci.email.is_enabled() {
        return;
    }

    let recipients = match cache_admin_emails(&ci.db.web_db, cache.id).await {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!(error = %e, "failed to resolve cache admin recipients");
            return;
        }
    };

    if let Err(e) = ci
        .email
        .send_subscription_mail(
            &recipients,
            &SubscriptionMail {
                event: SubscriptionEvent::Requested,
                project_display_name: &project.display_name,
                cache_display_name: &cache.display_name,
                mode: mode_label(mode),
                actor: &requester.username,
                link: format!(
                    "{}/caches/{}/subscriptions",
                    ci.db.config.server.serve_url, cache.name
                ),
            },
        )
        .await
    {
        tracing::warn!(error = %e, "failed to send cache subscription request email");
    }
}

pub fn mode_label(mode: &CacheSubscriptionMode) -> &'static str {
    match mode {
        CacheSubscriptionMode::ReadWrite => "read and write",
        CacheSubscriptionMode::ReadOnly => "read only",
        CacheSubscriptionMode::WriteOnly => "write only",
    }
}

#[utoipa::path(
    delete,
    path = "/projects/{project}/subscribe/{cache}",
    operation_id = "unsubscribeProjectFromCache",
    tag = "projects",
    summary = "Unsubscribe from cache, or cancel a pending request",
    description = "Removes a binary cache from the project's substituters. When no\nsubscription exists but a request is still pending, the request is\ncancelled instead. Requires `manageSubscriptions` on the project.",
    params(ProjectPath, ("cache" = String, Path)),
    responses((status = OK, description = "Unsubscribed, or subscription request cancelled", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_project_subscribe_cache(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::ManageSubscriptions>>,
    audit: Audit,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<String>>> {
    let cache: String = params.param("cache")?;

    let cache = load_cache(
        &db,
        Caller::User(&user),
        api_key.as_ref(),
        cache,
        CacheAccess::Readable,
    )
    .await?;

    let subscription =
        gradient_db::projects::caches::subscription(&db.web_db, project.id, cache.id).await?;

    let Some(subscription) = subscription else {
        let request = gradient_db::cache_subscription_requests::by_project_and_cache(
            &db.web_db, project.id, cache.id,
        )
        .await?
        .ok_or(ProjectRefusal::NotSubscribedToCache)?;

        gradient_db::rows::delete::<ECacheSubscriptionRequest, _>(&db.web_db, request).await?;
        audit
            .write(
                Action::CacheSubscriptionCancel,
                EventOwner::project_cache(project.id, cache.id),
                serde_json::json!({ "pending": true }),
            )
            .await;

        return Ok(ok_json("Subscription request cancelled".to_string()));
    };

    if subscription.managed {
        return Err(ProjectRefusal::DeclaredInServerStateConfiguration.into());
    }
    gradient_db::rows::delete::<EProjectCache, _>(&db.web_db, subscription).await?;
    reauth_project_workers(&db.web_db, &scheduler, project.id).await;
    audit
        .write(
            Action::CacheSubscriptionCancel,
            EventOwner::project_cache(project.id, cache.id),
            serde_json::json!({ "pending": false }),
        )
        .await;

    Ok(ok_json("Cache unsubscribed".to_string()))
}

#[utoipa::path(
    patch,
    path = "/projects/{project}/subscribe/{cache}",
    operation_id = "updateProjectCacheSubscription",
    tag = "projects",
    summary = "Change a cache subscription",
    description = "Turn signing of store paths that the project pushed on or off with this cache key. Projects need the `manageSubscriptions` permission. This endpoint can't change subscriptions from server settings.",
    params(ProjectPath, ("cache" = String, Path)),
    request_body = UpdateCacheSubscriptionRequest,
    responses((status = OK, description = "Saved subscriptions", body = String, content_type = "application/json"), WebError)
)]
pub async fn patch_project_subscribe_cache(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::ManageSubscriptions>>,
    audit: Audit,
    JsonBody(body): JsonBody<UpdateCacheSubscriptionRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let cache: String = params.param("cache")?;
    let cache = load_cache(
        &db,
        Caller::User(&user),
        api_key.as_ref(),
        cache,
        CacheAccess::Readable,
    )
    .await?;

    let subscription =
        gradient_db::projects::caches::subscription(&db.web_db, project.id, cache.id)
            .await?
            .ok_or(ProjectRefusal::NotSubscribedToCache)?;
    if subscription.managed {
        return Err(ProjectRefusal::DeclaredInServerStateConfiguration.into());
    }

    let subscription_mode_writes_build_outputs = subscription.mode.writes_build_outputs_to_cache();
    let cache_signs_outputs = body
        .sign_outputs
        .unwrap_or(subscription_mode_writes_build_outputs);
    if cache_signs_outputs && !subscription_mode_writes_build_outputs {
        return Err(ProjectRefusal::SignOutputsRequestedForReadOnlyCacheSubscription.into());
    }
    let mut active = subscription.into_active_model();
    active.sign_outputs = sea_orm::Set(cache_signs_outputs);
    gradient_db::rows::update::<EProjectCache, _>(&db.web_db, active).await?;
    if cache_signs_outputs {
        db.wake.run_signature_backfill_now.notify_one();
    }
    audit
        .write(
            Action::CacheSubscriptionUpdate,
            EventOwner::project_cache(project.id, cache.id),
            serde_json::json!({ "sign_outputs": cache_signs_outputs }),
        )
        .await;

    Ok(ok_json("Subscription saved".to_string()))
}

#[utoipa::path(
    get,
    path = "/projects/{project}/subscribable-caches",
    operation_id = "listSubscribableCaches",
    tag = "projects",
    summary = "List caches for the subscribe dialog",
    description = "The subscription dialog can offer only the caches that the caller can select, in display-name order. Set `needs_approval` to true when the caller cannot approve subscriptions. `approvers` can then list the users who can approve subscriptions, the holders of `manageCacheSubscriptions`. Caches with an existing project subscription, or caches with pending requests, do not appear. Requests to this endpoint need `manageSubscriptions` on the project.",
    params(ProjectPath),
    responses((status = OK, description = "Cache That Projects Can Subscribe To", body = Vec<SubscribableCache>), WebError)
)]
pub async fn get_subscribable_caches(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        ..
    }: ProjectScope<Requires<can::ManageSubscriptions>>,
) -> WebResult<Json<BaseResponse<Vec<SubscribableCache>>>> {
    let taken: std::collections::HashSet<CacheId> =
        gradient_db::projects::caches::subscriptions_of(&db.web_db, project.id)
            .await?
            .into_iter()
            .map(|s| s.cache)
            .chain(
                gradient_db::cache_subscription_requests::of_project(&db.web_db, project.id)
                    .await?
                    .into_iter()
                    .map(|r| r.cache),
            )
            .collect();
    let caches: Vec<MCache> = gradient_db::caches::visible_or_public_to_user(&db.web_db, &user)
        .await?
        .into_iter()
        .filter(|cache| !taken.contains(&cache.id))
        .collect();
    let teams: HashMap<TeamId, MTeam> = by_ids::<ETeam, _>(
        &db.web_db,
        &caches
            .iter()
            .filter_map(|c| c.owner_team)
            .collect::<Vec<_>>(),
    )
    .await?;

    let needing_approval: Vec<CacheId> = if user.superuser {
        Vec::new()
    } else {
        let masks =
            gradient_db::access::load_cache_permission_masks_for_user(&db.web_db, user.id).await?;
        caches
            .iter()
            .map(|cache| cache.id)
            .filter(|cache| {
                let held = masks.get(cache).copied().unwrap_or(0);
                let usable = api_key
                    .as_ref()
                    .map_or(held, |key| held & key.cache_mask(*cache));
                !cache_mask_grants(usable, CachePermission::ManageCacheSubscriptions)
            })
            .collect()
    };
    let mut approvers = subscription_approvers(&db.web_db, &needing_approval).await?;

    let items = caches
        .into_iter()
        .map(|cache| {
            let owner = cache.owner_team.and_then(|team| teams.get(&team));
            let cache_approvers = approvers.remove(&cache.id);
            SubscribableCache {
                name: cache.name,
                display_name: cache.display_name,
                owner_team: owner.map(|t| t.name.clone()),
                owner_team_display_name: owner.map(|t| t.display_name.clone()),
                public: cache.public,
                needs_approval: cache_approvers.is_some(),
                approvers: cache_approvers.unwrap_or_default(),
            }
        })
        .collect();

    Ok(ok_json(items))
}
