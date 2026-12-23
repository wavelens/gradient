/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::refusal::TeamRefusal;
use crate::access::{
    AccessRefusal, Caller, ProjectAccess, check_use_secrets_permission,
    ensure_cache_permissions_are_subset_of_caller_permissions, has_cache_permission,
    has_permission, load_caller_project_permissions_and_require_can_grant, load_project,
};
use crate::api_spec::{CachePath, ProjectPath};
use crate::audit::Audit;
use crate::authorization::{ApiKeyContext, MaybeApiKey, reject_api_key_authentication};
use crate::endpoints::membership::load_permission_mask_by_role_id;
use crate::endpoints::teams::workers::reauth_team_workers;
use crate::error::{WebError, WebResult};
use crate::extractors::{JsonBody, Path};
use crate::helpers::{OptionExt, ok_json};
use crate::permissions::{CachePermission, Permission};
use crate::refusal::{Change, SharedRefusal};
use crate::resource::Resource;
use crate::scope::{CacheScope, ProjectScope, Requires, RequiresUnmanaged, can};
use axum::extract::State;
use axum::{Extension, Json};
pub use gradient_api_types::{
    GrantCacheRequest, GrantProjectRequest, PatchCacheGrantRequest, PatchProjectGrantRequest,
    TeamGrantEntry,
};
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_db::lookup::{by_ids, get_any_cache_by_name, get_any_project_by_name};
use gradient_scheduler::Scheduler;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::TransactionTrait;
use std::collections::HashMap;
use std::sync::Arc;

fn build_team_grant_entry_from_team_row_role_and_flags(
    team: &MTeam,
    role: Option<String>,
    users: bool,
    workers: bool,
    pending: bool,
) -> TeamGrantEntry {
    TeamGrantEntry {
        team: team.name.clone(),
        display_name: team.display_name.clone(),
        role,
        users,
        workers,
        pending,
    }
}

fn is_state_file_grant(source: TeamGrantSource, parent_managed: bool) -> bool {
    match source {
        TeamGrantSource::State => true,
        TeamGrantSource::Owner => parent_managed,
        TeamGrantSource::Manual | TeamGrantSource::EveryProjectWorkerGrant => false,
    }
}

async fn find_team(db: &WebDb, name: &str) -> WebResult<MTeam> {
    gradient_db::teams::by_name(db, name)
        .await?
        .or_not_found(Resource::Team)
}

fn grant_permission(includes_users: bool) -> Permission {
    if includes_users {
        Permission::ManageMembers
    } else {
        Permission::ManageWorkers
    }
}

fn required_permissions_for_team_project_grant_patch(
    body: &PatchProjectGrantRequest,
) -> Vec<Permission> {
    let changes_users = body.role.is_some() || body.users.is_some();
    let changes_workers = body.workers.is_some();
    let mut permissions = Vec::new();
    if changes_users || !changes_workers {
        permissions.push(Permission::ManageMembers);
    }
    if changes_workers {
        permissions.push(Permission::ManageWorkers);
    }
    permissions
}

pub(crate) async fn ensure_caller_can_remove_grant_removed_by_project_owner_team_change(
    db: &WebDb,
    user: &MUser,
    api_key: Option<&ApiKeyContext>,
    project: ProjectId,
    grant: &MTeamProject,
) -> WebResult<()> {
    let Some(role) = grant.role else {
        return Ok(());
    };
    if caller_has_team_admin_authority_without_api_key(db, user, api_key, grant.team).await? {
        return Ok(());
    }
    load_caller_project_permissions_and_require_can_grant(
        db,
        Caller::User(user),
        project,
        api_key,
        load_permission_mask_by_role_id::<ERole>(db, role).await?,
    )
    .await
}

pub(super) async fn caller_has_team_admin_authority_without_api_key(
    db: &WebDb,
    user: &MUser,
    api_key: Option<&ApiKeyContext>,
    team: TeamId,
) -> WebResult<bool> {
    if reject_api_key_authentication(api_key).is_err() {
        return Ok(false);
    }
    Ok(user.superuser
        || gradient_db::teams::team_role_of(db, team, user.id).await? == Some(TeamRole::Admin))
}

async fn project_role(db: &WebDb, project: ProjectId, name: &str) -> WebResult<RoleId> {
    Ok(
        gradient_db::roles::by_name::<ERole, _>(db, CRole::Name, name, CRole::Project, project)
            .await?
            .or_not_found(Resource::Role)?
            .id,
    )
}

async fn cache_role(db: &WebDb, cache: CacheId, name: &str) -> WebResult<RoleId> {
    Ok(gradient_db::roles::by_name::<ECacheRole, _>(
        db,
        CCacheRole::Name,
        name,
        CCacheRole::Cache,
        cache,
    )
    .await?
    .or_not_found(Resource::Role)?
    .id)
}

pub(crate) async fn grant_workers(
    db: &WebDb,
    scheduler: &Scheduler,
    team: TeamId,
    project: ProjectId,
) -> WebResult<()> {
    let workers = gradient_db::teams::team_worker_ids(db, team).await?;
    reauth_team_workers(scheduler, &workers).await;
    if let Err(e) = gradient_ci::unpark_no_workers_for_project(db, project).await {
        tracing::warn!(error = %e, project_id = %project, "failed to unpark evaluations after a team grant");
    }
    Ok(())
}

async fn take_workers(db: &WebDb, scheduler: &Scheduler, team: TeamId) -> WebResult<()> {
    let workers = gradient_db::teams::team_worker_ids(db, team).await?;
    reauth_team_workers(scheduler, &workers).await;
    Ok(())
}

pub(crate) async fn apply_owner_team_grant_change_to_workers(
    db: &WebDb,
    scheduler: &Scheduler,
    project: ProjectId,
    change: gradient_db::teams::grants::OwnerTeamGrantChange,
) -> WebResult<()> {
    for grant in change.removed.iter().filter(|grant| grant.includes_workers) {
        take_workers(db, scheduler, grant.team).await?;
    }
    if let Some(grant) = change.added.filter(|grant| grant.includes_workers) {
        grant_workers(db, scheduler, grant.team, project).await?;
    }
    Ok(())
}

fn project_role_name(roles: &HashMap<RoleId, String>, role: Option<RoleId>) -> Option<String> {
    role.and_then(|id| roles.get(&id).cloned())
}

#[utoipa::path(
    get,
    path = "/projects/{project}/teams",
    operation_id = "listProjectTeams",
    tag = "teams",
    summary = "List project team grants",
    description = "Includes pending requests.",
    params(ProjectPath),
    responses((status = OK, description = "OK", body = Vec<TeamGrantEntry>), WebError)
)]
pub async fn get_project_teams(
    ProjectScope { project, db, .. }: ProjectScope<Requires<can::ViewProject>>,
) -> WebResult<Json<BaseResponse<Vec<TeamGrantEntry>>>> {
    let grants = gradient_db::teams::grants::grants_of_project(&db.web_db, project.id).await?;
    let requests =
        gradient_db::teams::requests::requests_of_project(&db.web_db, project.id).await?;

    let team_ids: Vec<TeamId> = grants
        .iter()
        .map(|g| g.team)
        .chain(requests.iter().map(|r| r.team))
        .collect();
    let teams: HashMap<TeamId, MTeam> = by_ids::<ETeam, _>(&db.web_db, &team_ids).await?;
    let role_ids: Vec<RoleId> = grants
        .iter()
        .filter_map(|g| g.role)
        .chain(requests.iter().filter_map(|r| r.role))
        .collect();
    let roles = crate::helpers::role_names(&db.web_db, role_ids).await?;

    let entry = |team: TeamId, role, users, workers, pending| {
        teams.get(&team).map(|team| {
            build_team_grant_entry_from_team_row_role_and_flags(
                team,
                project_role_name(&roles, role),
                users,
                workers,
                pending,
            )
        })
    };
    let items = grants
        .iter()
        .filter_map(|g| entry(g.team, g.role, g.includes_users, g.includes_workers, false))
        .chain(
            requests
                .iter()
                .filter_map(|r| entry(r.team, r.role, r.includes_users, r.includes_workers, true)),
        )
        .collect();

    Ok(ok_json(items))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/teams",
    operation_id = "grantProjectTeam",
    tag = "teams",
    summary = "Grant a team on a project",
    description = "Needs `manageMembers` when the grant includes users and `manageWorkers` when it includes workers.\nA grant is active at once when the caller is Admin in the team (or a superuser).\nOtherwise a request waits for a team Admin and the answer is `Request sent`.\nA role in a grant can include only the caller's permissions in that project.",
    params(("project" = String, Path)),
    request_body = GrantProjectRequest,
    responses((status = OK, description = "`Team granted` or `Request sent`", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_project_team(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path(project): Path<String>,
    JsonBody(body): JsonBody<GrantProjectRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let db = state.db();
    if !body.users && !body.workers {
        return Err(TeamRefusal::EmptyGrant.into());
    }
    let permission = grant_permission(body.users);
    let project = load_project(
        &db,
        Caller::User(&user),
        api_key.as_ref(),
        project,
        ProjectAccess::Require {
            permission,
            reject_managed: true,
        },
    )
    .await?;
    if body.users
        && body.workers
        && !has_permission(
            &state.web_db,
            user.id,
            project.id,
            Permission::ManageWorkers,
            api_key.as_ref(),
        )
        .await?
    {
        return Err(AccessRefusal::MissingProjectPermission(Permission::ManageWorkers).into());
    }
    if body.workers {
        check_use_secrets_permission(&state.web_db, &user, api_key.as_ref(), project.id).await?;
    }

    let team = find_team(&state.web_db, &body.team).await?;
    let role = match (body.users, body.role.as_deref()) {
        (true, Some(name)) => Some(project_role(&state.web_db, project.id, name).await?),
        (true, None) => {
            return Err(TeamRefusal::RoleRequiredForUsers.into());
        }
        (false, _) => None,
    };
    if let Some(role) = role {
        load_caller_project_permissions_and_require_can_grant(
            &state.web_db,
            Caller::User(&user),
            project.id,
            api_key.as_ref(),
            load_permission_mask_by_role_id::<ERole>(&state.web_db, role).await?,
        )
        .await?;
    }
    if gradient_db::teams::grants::project_grant(&state.web_db, team.id, project.id)
        .await?
        .is_some()
    {
        return Err(WebError::already_exists(Resource::TeamGrant));
    }

    let payload =
        serde_json::json!({ "team_id": team.id.to_string(), "project_id": project.id.to_string() });
    let owner = EventOwner::project(project.id);

    if !caller_has_team_admin_authority_without_api_key(
        &state.web_db,
        &user,
        api_key.as_ref(),
        team.id,
    )
    .await?
    {
        gradient_db::teams::requests::add_project_request(
            &state.web_db,
            MTeamProjectRequest {
                id: TeamProjectRequestId::now_v7(),
                team: team.id,
                project: project.id,
                role,
                includes_users: body.users,
                includes_workers: body.workers,
                requested_by: Some(user.id),
                created_at: gradient_types::now(),
            },
        )
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::TeamRequest))?;
        audit.write(Action::TeamRequestCreate, owner, payload).await;
        return Ok(ok_json("Request sent".to_string()));
    }

    let tx = state.web_db.inner().begin().await?;
    gradient_db::teams::grants::grant_project(
        &tx,
        MTeamProject {
            id: TeamProjectId::now_v7(),
            team: team.id,
            project: project.id,
            role,
            includes_users: body.users,
            includes_workers: body.workers,
            grant_source: TeamGrantSource::Manual,
            created_at: gradient_types::now(),
        },
    )
    .await
    .map_err(|e| WebError::from_db_err(e, Resource::TeamGrant))?;
    tx.commit().await?;
    if body.workers {
        grant_workers(&state.web_db, &scheduler, team.id, project.id).await?;
    }

    audit.write(Action::TeamGrantCreate, owner, payload).await;
    Ok(ok_json("Team granted".to_string()))
}

#[utoipa::path(
    patch,
    path = "/projects/{project}/teams/{team}",
    operation_id = "patchProjectTeam",
    tag = "teams",
    summary = "Change a project team grant",
    description = "Needs the project permission of the changed part. Turning on users or workers also needs Admin in the team.\nRole changes require the caller to have every permission of both the current role and the new role.",
    params(("project" = String, Path), ("team" = String, Path)),
    request_body = PatchProjectGrantRequest,
    responses((status = OK, description = "OK", body = String, content_type = "application/json"), WebError)
)]
pub async fn patch_project_team(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path((project, team)): Path<(String, String)>,
    JsonBody(body): JsonBody<PatchProjectGrantRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let db = state.db();
    let permissions = required_permissions_for_team_project_grant_patch(&body);
    let project = load_project(
        &db,
        Caller::User(&user),
        api_key.as_ref(),
        project,
        ProjectAccess::Require {
            permission: permissions[0],
            reject_managed: true,
        },
    )
    .await?;
    for &permission in &permissions[1..] {
        if !has_permission(
            &state.web_db,
            user.id,
            project.id,
            permission,
            api_key.as_ref(),
        )
        .await?
        {
            return Err(SharedRefusal::MissingPermission.into());
        }
    }
    let team = find_team(&state.web_db, &team).await?;
    let grant = gradient_db::teams::grants::project_grant(&state.web_db, team.id, project.id)
        .await?
        .or_not_found(Resource::TeamGrant)?;
    if grant.grant_source == TeamGrantSource::State {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::TeamGrant).into());
    }

    let users = body.users.unwrap_or(grant.includes_users);
    let workers = body.workers.unwrap_or(grant.includes_workers);
    if !users && !workers {
        return Err(TeamRefusal::EmptyGrantAfterUpdate.into());
    }
    let turns_on_users = users && !grant.includes_users;
    let turns_on_workers = workers && !grant.includes_workers;
    if turns_on_workers {
        check_use_secrets_permission(&state.web_db, &user, api_key.as_ref(), project.id).await?;
    }
    if (turns_on_users || turns_on_workers)
        && !caller_has_team_admin_authority_without_api_key(
            &state.web_db,
            &user,
            api_key.as_ref(),
            team.id,
        )
        .await?
    {
        return Err(if turns_on_workers {
            TeamRefusal::WorkersNeedTeamAdmin
        } else {
            TeamRefusal::UserAccessNeedsTeamAdmin
        }
        .into());
    }
    let role = match (users, body.role.as_deref()) {
        (true, Some(name)) => Some(project_role(&state.web_db, project.id, name).await?),
        (true, None) => grant
            .role
            .ok_or(TeamRefusal::RoleRequiredForUsers)
            .map(Some)?,
        (false, _) => None,
    };
    if body.role.is_some() || body.users.is_some() {
        let mut changed_permissions = 0;
        for role in grant.role.into_iter().chain(role) {
            changed_permissions |=
                load_permission_mask_by_role_id::<ERole>(&state.web_db, role).await?;
        }
        load_caller_project_permissions_and_require_can_grant(
            &state.web_db,
            Caller::User(&user),
            project.id,
            api_key.as_ref(),
            changed_permissions,
        )
        .await?;
    }

    let had_workers = grant.includes_workers;
    let read = grant.clone();
    let mut active: ATeamProject = grant.into();
    active.includes_users = Set(users);
    active.includes_workers = Set(workers);
    active.role = Set(role);
    active.grant_source = Set(TeamGrantSource::Manual);
    gradient_db::teams::grants::update_project_grant(&state.web_db, active, &read)
        .await?
        .or_not_found(Resource::TeamGrant)?;

    match (had_workers, workers) {
        (false, true) => grant_workers(&state.web_db, &scheduler, team.id, project.id).await?,
        (true, false) => take_workers(&state.web_db, &scheduler, team.id).await?,
        _ => {}
    }

    audit.write(Action::TeamGrantUpdate, EventOwner::project(project.id), serde_json::json!({ "team_id": team.id.to_string(), "project_id": project.id.to_string() }))
    .await;
    Ok(ok_json("Team grant updated".to_string()))
}

#[utoipa::path(
    delete,
    path = "/projects/{project}/teams/{team}",
    operation_id = "removeProjectTeam",
    tag = "teams",
    summary = "Remove a project team grant",
    description = "Allowed for Admin in the team, or on the project for `manageWorkers` when the grant includes only workers and `manageMembers` otherwise. Removing workers aborts their running jobs of the project.\nThis endpoint can't delete grants declared in the state file.\nWithout a grant, the pending request is withdrawn instead.\nCallers without team Admin also need all permissions of the grant role.",
    params(("project" = String, Path), ("team" = String, Path)),
    responses((status = OK, description = "`Team grant removed` or `Request withdrawn`", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_project_team(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path((project, team)): Path<(String, String)>,
) -> WebResult<Json<BaseResponse<String>>> {
    let db = state.db();
    let (Some(project), Some(team)) = (
        get_any_project_by_name(&db, project).await?,
        gradient_db::teams::by_name(&state.web_db, &team).await?,
    ) else {
        return Err(WebError::not_found(Resource::TeamGrant));
    };
    let grant =
        gradient_db::teams::grants::project_grant(&state.web_db, team.id, project.id).await?;
    let (request, includes_users) = match &grant {
        Some(grant) => (None, grant.includes_users),
        None => {
            let request =
                gradient_db::teams::requests::project_request(&state.web_db, team.id, project.id)
                    .await?
                    .or_not_found(Resource::TeamGrant)?;
            let includes_users = request.includes_users;
            (Some(request), includes_users)
        }
    };

    let team_admin = caller_has_team_admin_authority_without_api_key(
        &state.web_db,
        &user,
        api_key.as_ref(),
        team.id,
    )
    .await?;
    if !team_admin
        && !has_permission(
            &state.web_db,
            user.id,
            project.id,
            grant_permission(includes_users),
            api_key.as_ref(),
        )
        .await?
    {
        return Err(WebError::not_found(Resource::TeamGrant));
    }
    if grant
        .as_ref()
        .is_some_and(|grant| is_state_file_grant(grant.grant_source, project.managed))
    {
        return Err(SharedRefusal::StateManaged(Change::Delete, Resource::TeamGrant).into());
    }
    if !team_admin && let Some(role) = grant.as_ref().and_then(|grant| grant.role) {
        load_caller_project_permissions_and_require_can_grant(
            &state.web_db,
            Caller::User(&user),
            project.id,
            api_key.as_ref(),
            load_permission_mask_by_role_id::<ERole>(&state.web_db, role).await?,
        )
        .await?;
    }

    let payload =
        serde_json::json!({ "team_id": team.id.to_string(), "project_id": project.id.to_string() });
    let Some(grant) = grant else {
        if let Some(request) = request {
            gradient_db::teams::requests::remove_project_request(&state.web_db, request).await?;
            audit
                .write(
                    Action::TeamRequestWithdraw,
                    EventOwner::project(project.id),
                    payload,
                )
                .await;
        }
        return Ok(ok_json("Request withdrawn".to_string()));
    };
    let had_workers = grant.includes_workers;
    gradient_db::teams::grants::revoke_project_grant(&state.web_db, grant).await?;
    if had_workers {
        take_workers(&state.web_db, &scheduler, team.id).await?;
    }

    audit
        .write(
            Action::TeamGrantRemove,
            EventOwner::project(project.id),
            payload,
        )
        .await;
    Ok(ok_json("Team grant removed".to_string()))
}

fn cache_role_name(roles: &HashMap<RoleId, String>, role: RoleId) -> Option<String> {
    roles.get(&role).cloned()
}

#[utoipa::path(
    get,
    path = "/caches/{cache}/teams",
    operation_id = "listCacheTeams",
    tag = "teams",
    summary = "List cache team grants",
    description = "Includes pending requests.",
    params(CachePath),
    responses((status = OK, description = "OK", body = Vec<TeamGrantEntry>), WebError)
)]
pub async fn get_cache_teams(
    CacheScope { cache, db, .. }: CacheScope<Requires<can::ViewCache>>,
) -> WebResult<Json<BaseResponse<Vec<TeamGrantEntry>>>> {
    let grants = gradient_db::teams::grants::grants_of_cache(&db.web_db, cache.id).await?;
    let requests = gradient_db::teams::requests::requests_of_cache(&db.web_db, cache.id).await?;

    let team_ids: Vec<TeamId> = grants
        .iter()
        .map(|g| g.team)
        .chain(requests.iter().map(|r| r.team))
        .collect();
    let teams: HashMap<TeamId, MTeam> = by_ids::<ETeam, _>(&db.web_db, &team_ids).await?;
    let role_ids: Vec<RoleId> = grants
        .iter()
        .map(|g| g.role)
        .chain(requests.iter().map(|r| r.role))
        .collect();
    let roles: HashMap<RoleId, String> = by_ids::<ECacheRole, _>(&db.web_db, &role_ids)
        .await?
        .into_iter()
        .map(|(id, role)| (id, role.name))
        .collect();

    let entry = |team: TeamId, role, pending| {
        teams.get(&team).map(|team| {
            build_team_grant_entry_from_team_row_role_and_flags(
                team,
                cache_role_name(&roles, role),
                true,
                false,
                pending,
            )
        })
    };
    let items = grants
        .iter()
        .filter_map(|g| entry(g.team, g.role, false))
        .chain(requests.iter().filter_map(|r| entry(r.team, r.role, true)))
        .collect();

    Ok(ok_json(items))
}

#[utoipa::path(
    post,
    path = "/caches/{cache}/teams",
    operation_id = "grantCacheTeam",
    tag = "teams",
    summary = "Grant a team on a cache",
    description = "Needs `manageCacheMembers`.\nA grant is active at once when the caller is Admin in the team (or a superuser).\nOtherwise a request waits for a team Admin and the answer is `Request sent`.\nThe grant role can only inherit the caller's permissions on the cache.",
    params(CachePath),
    request_body = GrantCacheRequest,
    responses((status = OK, description = "`Team granted` or `Request sent`", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_cache_team(
    CacheScope {
        cache,
        user,
        api_key,
        db,
        ..
    }: CacheScope<RequiresUnmanaged<can::ManageCacheMembers>>,
    audit: Audit,
    JsonBody(body): JsonBody<GrantCacheRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let team = find_team(&db.web_db, &body.team).await?;
    let role = cache_role(&db.web_db, cache.id, &body.role).await?;
    ensure_cache_permissions_are_subset_of_caller_permissions(
        &db.web_db,
        Caller::User(&user),
        cache.id,
        api_key.as_ref(),
        load_permission_mask_by_role_id::<ECacheRole>(&db.web_db, role).await?,
    )
    .await?;
    if gradient_db::teams::grants::cache_grant(&db.web_db, team.id, cache.id)
        .await?
        .is_some()
    {
        return Err(WebError::already_exists(Resource::TeamGrant));
    }

    let payload =
        serde_json::json!({ "team_id": team.id.to_string(), "cache_id": cache.id.to_string() });
    let owner = EventOwner::cache(cache.id);

    if !caller_has_team_admin_authority_without_api_key(
        &db.web_db,
        &user,
        api_key.as_ref(),
        team.id,
    )
    .await?
    {
        gradient_db::teams::requests::add_cache_request(
            &db.web_db,
            MTeamCacheRequest {
                id: TeamCacheRequestId::now_v7(),
                team: team.id,
                cache: cache.id,
                role,
                requested_by: Some(user.id),
                created_at: gradient_types::now(),
            },
        )
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::TeamRequest))?;
        audit.write(Action::TeamRequestCreate, owner, payload).await;
        return Ok(ok_json("Request sent".to_string()));
    }

    let tx = db.web_db.inner().begin().await?;
    gradient_db::teams::grants::grant_cache(
        &tx,
        MTeamCache {
            id: TeamCacheId::now_v7(),
            team: team.id,
            cache: cache.id,
            role,
            grant_source: TeamGrantSource::Manual,
            created_at: gradient_types::now(),
        },
    )
    .await
    .map_err(|e| WebError::from_db_err(e, Resource::TeamGrant))?;
    tx.commit().await?;

    audit.write(Action::TeamGrantCreate, owner, payload).await;
    Ok(ok_json("Team granted".to_string()))
}

#[utoipa::path(
    patch,
    path = "/caches/{cache}/teams/{team}",
    operation_id = "patchCacheTeam",
    tag = "teams",
    summary = "Change a cache team grant",
    description = "Needs `manageCacheMembers`.\nRole changes require the caller to have every permission of both the current role and the new role.",
    params(CachePath, ("team" = String, Path)),
    request_body = PatchCacheGrantRequest,
    responses((status = OK, description = "OK", body = String, content_type = "application/json"), WebError)
)]
pub async fn patch_cache_team(
    CacheScope {
        cache,
        user,
        api_key,
        db,
        params,
        ..
    }: CacheScope<RequiresUnmanaged<can::ManageCacheMembers>>,
    audit: Audit,
    JsonBody(body): JsonBody<PatchCacheGrantRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let team: String = params.param("team")?;

    let team = find_team(&db.web_db, &team).await?;
    let grant = gradient_db::teams::grants::cache_grant(&db.web_db, team.id, cache.id)
        .await?
        .or_not_found(Resource::TeamGrant)?;
    if grant.grant_source == TeamGrantSource::State {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::TeamGrant).into());
    }
    let role = cache_role(&db.web_db, cache.id, &body.role).await?;
    ensure_cache_permissions_are_subset_of_caller_permissions(
        &db.web_db,
        Caller::User(&user),
        cache.id,
        api_key.as_ref(),
        load_permission_mask_by_role_id::<ECacheRole>(&db.web_db, grant.role).await?
            | load_permission_mask_by_role_id::<ECacheRole>(&db.web_db, role).await?,
    )
    .await?;

    let mut active: ATeamCache = grant.into();
    active.role = Set(role);
    gradient_db::teams::grants::update_cache_grant(&db.web_db, active).await?;

    audit
        .write(
            Action::TeamGrantUpdate,
            EventOwner::cache(cache.id),
            serde_json::json!({ "team_id": team.id.to_string(), "cache_id": cache.id.to_string() }),
        )
        .await;
    Ok(ok_json("Team grant updated".to_string()))
}

#[utoipa::path(
    delete,
    path = "/caches/{cache}/teams/{team}",
    operation_id = "removeCacheTeam",
    tag = "teams",
    summary = "Remove a cache team grant",
    description = "Allowed for `manageCacheMembers` on the cache or Admin in the team.\nThis endpoint can't delete grants declared in the state file.\nWithout a grant, the pending request is withdrawn instead.\nCallers without team Admin also need all permissions of the grant role.",
    params(("cache" = String, Path), ("team" = String, Path)),
    responses((status = OK, description = "`Team grant removed` or `Request withdrawn`", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_cache_team(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path((cache, team)): Path<(String, String)>,
) -> WebResult<Json<BaseResponse<String>>> {
    let db = state.db();
    let (Some(cache), Some(team)) = (
        get_any_cache_by_name(&db, cache).await?,
        gradient_db::teams::by_name(&state.web_db, &team).await?,
    ) else {
        return Err(WebError::not_found(Resource::TeamGrant));
    };
    let grant = gradient_db::teams::grants::cache_grant(&state.web_db, team.id, cache.id).await?;
    let request = match grant {
        Some(_) => None,
        None => Some(
            gradient_db::teams::requests::cache_request(&state.web_db, team.id, cache.id)
                .await?
                .or_not_found(Resource::TeamGrant)?,
        ),
    };

    let team_admin = caller_has_team_admin_authority_without_api_key(
        &state.web_db,
        &user,
        api_key.as_ref(),
        team.id,
    )
    .await?;
    if !team_admin
        && !has_cache_permission(
            &state.web_db,
            user.id,
            cache.id,
            CachePermission::ManageCacheMembers,
            api_key.as_ref(),
        )
        .await?
    {
        return Err(WebError::not_found(Resource::TeamGrant));
    }
    if grant
        .as_ref()
        .is_some_and(|grant| is_state_file_grant(grant.grant_source, cache.managed))
    {
        return Err(SharedRefusal::StateManaged(Change::Delete, Resource::TeamGrant).into());
    }
    if !team_admin && let Some(grant) = &grant {
        ensure_cache_permissions_are_subset_of_caller_permissions(
            &state.web_db,
            Caller::User(&user),
            cache.id,
            api_key.as_ref(),
            load_permission_mask_by_role_id::<ECacheRole>(&state.web_db, grant.role).await?,
        )
        .await?;
    }

    let payload =
        serde_json::json!({ "team_id": team.id.to_string(), "cache_id": cache.id.to_string() });
    let Some(grant) = grant else {
        if let Some(request) = request {
            gradient_db::teams::requests::remove_cache_request(&state.web_db, request).await?;
            audit
                .write(
                    Action::TeamRequestWithdraw,
                    EventOwner::cache(cache.id),
                    payload,
                )
                .await;
        }
        return Ok(ok_json("Request withdrawn".to_string()));
    };
    gradient_db::teams::grants::revoke_cache_grant(&state.web_db, grant).await?;

    audit
        .write(
            Action::TeamGrantRemove,
            EventOwner::cache(cache.id),
            payload,
        )
        .await;
    Ok(ok_json("Team grant removed".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(
        role: Option<&str>,
        users: Option<bool>,
        workers: Option<bool>,
    ) -> PatchProjectGrantRequest {
        PatchProjectGrantRequest {
            role: role.map(str::to_owned),
            users,
            workers,
        }
    }

    #[test]
    fn changing_workers_with_a_role_needs_both_permissions() {
        assert_eq!(
            required_permissions_for_team_project_grant_patch(&patch(Some("x"), None, Some(false))),
            [Permission::ManageMembers, Permission::ManageWorkers]
        );
        assert_eq!(
            required_permissions_for_team_project_grant_patch(&patch(
                None,
                Some(true),
                Some(false)
            )),
            [Permission::ManageMembers, Permission::ManageWorkers]
        );
    }

    #[test]
    fn each_part_alone_needs_only_its_permission() {
        assert_eq!(
            required_permissions_for_team_project_grant_patch(&patch(None, None, Some(true))),
            [Permission::ManageWorkers]
        );
        assert_eq!(
            required_permissions_for_team_project_grant_patch(&patch(Some("x"), Some(true), None)),
            [Permission::ManageMembers]
        );
        assert_eq!(
            required_permissions_for_team_project_grant_patch(&patch(None, None, None)),
            [Permission::ManageMembers]
        );
    }
}
