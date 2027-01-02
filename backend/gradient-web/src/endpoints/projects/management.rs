/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{
    AccessRefusal, Caller, caller_project_mask, ensure_name_not_reserved, key_limited_project_mask,
    load_caller_project_permissions_and_require_can_grant, require_permission,
};
use crate::api_spec::ProjectPath;
use crate::audit::{Audit, changed_fields};
use crate::authorization::{ApiKeyContext, MaybeApiKey};
use crate::endpoints::access::{TeamNameAndDisplayName, team_names};
use crate::endpoints::membership::load_permission_mask_by_role_id;
use crate::endpoints::products::{DeletePublishedSbomsQuery, ensure_no_published_sboms};
use crate::endpoints::projects::project_creation::{
    UserWithApiKey, after_create_from_repository_commit,
    create_repository_task_cache_and_evaluation, is_project_name_unavailable,
    resolve_project_names,
};
use crate::endpoints::projects::refusal::ProjectRefusal;
use crate::endpoints::tasks::management::parse_task_repository_url;
use crate::endpoints::teams::grants::{
    apply_owner_team_grant_change_to_workers,
    ensure_caller_can_remove_grant_removed_by_project_owner_team_change, grant_workers,
};
use crate::endpoints::teams::management::lookup_team_id_by_name_if_user_is_team_admin_or_superuser;
use crate::error::{WebError, WebResult, require_create_permission};
use crate::extractors::{JsonBody, Query};
use crate::helpers::{OptionExt, ok_json, paginate};
use crate::names::{NameAvailabilityQuery, ProjectDisplayName, ProjectName};
use crate::permissions::{Permission, PermissionMask, mask_grants, mask_to_vec};
use crate::refusal::SharedRefusal;
use crate::resource::Resource;
use crate::scope::{ProjectScope, Readable, RequiresUnmanaged, can};
use axum::extract::State;
use axum::{Extension, Json};
use gradient_db::products::{ProductOwner, has_products};
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;

pub use gradient_api_types::{
    CreateProjectResponse, MakeProjectRequest, PatchProjectRequest, ProjectResponse, ProjectSummary,
};
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_db::lookup::by_id;
use gradient_db::projects::ProjectEvaluationProgressCounts;
use gradient_db::reserved_names::ReservedNameKind;
use gradient_db::status::EvaluationAborter;
use gradient_db::teams::grants::OwnerTeamGrantChange;
use gradient_scheduler::Scheduler;
use gradient_sources::generate_ssh_key;
use gradient_types::consts::BASE_ROLE_ADMIN_ID;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::{DatabaseTransaction, TransactionTrait};
use serde::Serialize;
use std::sync::Arc;

fn build_project_summary_from_row_teams_progress_and_caller(
    project: MProject,
    owner_team: Option<TeamNameAndDisplayName>,
    evaluations: ProjectEvaluationProgressCounts,
    role: Option<String>,
    permissions: PermissionMask,
) -> ProjectSummary {
    ProjectSummary {
        owner_team,
        id: project.id,
        name: project.name,
        display_name: project.display_name,
        description: project.description,
        public_key: Some(project.public_key),
        public: project.public,
        hide_build_requests: project.hide_build_requests,
        allow_exec_in_build_requests: project.allow_exec_in_build_requests,
        enable_nix_channels: project.enable_nix_channels,
        managed: project.managed,
        created_by: project.created_by,
        created_at: project.created_at,
        running_evaluations: evaluations.running,
        waiting_evaluations: evaluations.waiting,
        role,
        permissions: mask_to_vec(permissions),
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct PublicProjectSummary {
    pub id: ProjectId,
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub created_at: chrono::NaiveDateTime,
}

impl From<MProject> for PublicProjectSummary {
    fn from(project: MProject) -> Self {
        Self {
            id: project.id,
            name: project.name,
            display_name: project.display_name,
            description: project.description,
            created_at: project.created_at,
        }
    }
}

fn build_project_response_api_body_from_project_owner_team_names_caller_role_and_permission_mask(
    project: MProject,
    owner_team: Option<TeamNameAndDisplayName>,
    role: Option<String>,
    permissions: PermissionMask,
    has_products: bool,
) -> ProjectResponse {
    ProjectResponse {
        owner_team,
        id: project.id,
        name: project.name,
        display_name: project.display_name,
        description: project.description,
        public_key: Some(project.public_key),
        public: project.public,
        hide_build_requests: project.hide_build_requests,
        allow_exec_in_build_requests: project.allow_exec_in_build_requests,
        enable_nix_channels: project.enable_nix_channels,
        git_credential_hosts: project.git_credential_hosts,
        has_products,
        managed: project.managed,
        created_by: project
            .created_by
            .filter(|_| mask_grants(permissions, Permission::ViewProject)),
        created_at: project.created_at,
        role,
        permissions: mask_to_vec(permissions),
    }
}

#[utoipa::path(
    get,
    path = "/project-name-available",
    operation_id = "checkProjectNameAvailable",
    tag = "projects",
    summary = "Check project name availability",
    description = "Returns `true` if the caller can use the name. Returns `false` for a name in use and for a name that is reserved after a rename or deletion.",
    params(NameAvailabilityQuery),
    responses((status = OK, description = "Availability result", body = bool, content_type = "application/json"), WebError)
)]
pub async fn get_project_name_available(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Query(NameAvailabilityQuery { name }): Query<NameAvailabilityQuery>,
) -> WebResult<Json<BaseResponse<bool>>> {
    let Ok(name) = ProjectName::try_from(name) else {
        return Ok(ok_json(false));
    };
    let unavailable = is_project_name_unavailable(&state.web_db, name.as_str(), &user).await?;
    Ok(ok_json(!unavailable))
}

type PaginatedProjectSummary = Paginated<ProjectSummary>;

#[utoipa::path(
    get,
    path = "/projects",
    operation_id = "listProjects",
    tag = "projects",
    summary = "List projects",
    description = "List all projects where the current user is a member. Response fields include the role of the caller and `permissions`. `running_evaluations` is the number of tasks whose latest evaluation is in the running state. `waiting_evaluations` is the number of tasks whose latest evaluation is in the `waiting` state. An API key for one project can list only that project.",
    params(PaginationParams),
    responses((status = OK, description = "Project list", body = PaginatedProjectSummary), WebError)
)]
pub async fn get(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(MaybeApiKey(api_key)): Extension<MaybeApiKey>,
    Query(params): Query<PaginationParams>,
) -> WebResult<Json<BaseResponse<Paginated<ProjectSummary>>>> {
    let reachable = gradient_db::projects::reachable_by_user(
        user.id,
        api_key
            .as_ref()
            .and_then(ApiKeyContext::visible_project_ids),
    );
    let listing = paginate(reachable, &state.web_db, &params).await?;

    let project_ids: Vec<ProjectId> = listing.items.iter().map(|o| o.id).collect();
    let evaluations_per_project =
        gradient_db::projects::get_running_and_waiting_evaluation_counts_by_project_id(
            &state.web_db,
            &project_ids,
        )
        .await?;

    let mut grants =
        gradient_db::access::project_grants(&state.web_db, user.id, project_ids).await?;
    let owner_teams = team_names(
        &state.web_db,
        listing
            .items
            .iter()
            .filter_map(|project| project.owner_team),
    )
    .await?;

    let listing = listing.map(|project| {
        let owner_team = project
            .owner_team
            .and_then(|team| owner_teams.get(&team).cloned());
        let evaluations = evaluations_per_project
            .get(&project.id)
            .copied()
            .unwrap_or_default();
        let (role, permissions) = match grants.remove(&project.id) {
            Some(grant) => (
                Some(grant.role),
                key_limited_project_mask(grant.permissions, project.id, api_key.as_ref()),
            ),
            None => (None, 0),
        };
        build_project_summary_from_row_teams_progress_and_caller(
            project,
            owner_team,
            evaluations,
            role,
            permissions,
        )
    });

    Ok(ok_json(listing))
}

#[utoipa::path(
    put,
    path = "/projects",
    operation_id = "createProject",
    tag = "projects",
    summary = "Create project",
    description = "Create a new project for the current user. Response fields include the UUID of the project, the project name, and the URL of the web page for the project. Response fields also include the name of the new task for a request with `repository_url`. A signed-in session can call this endpoint. An API key with `createProject` and no pinned project can also call this endpoint. Include `createTask`, `manageSubscriptions`, and `triggerEvaluation` in the API key for a request with `repository_url`. Set `owner_team` to a team where the caller is Admin. Only a signed-in session of a team Admin or a superuser can set `owner_team`. A key for the API can't set it. Put the project in that team. Members of that team receive the default role for members of the team project. The caller can omit `name` and `display_name` for a request with `repository_url`. Both names use the repository name as the default. Names that are already in use get a suffix such as `-2` or `-3`. Gradient can create one task for the repository of the project. The default wildcard and the default trigger apply to that task. Gradient can subscribe the project for read/write to the oldest active cache that the caller can manage. Gradient can create a cache for the caller if no such cache is available and the caller can create one. The queue can receive the first evaluation of the task. Gradient cannot create anything for an invalid repository URL. Set `name` and `display_name` for a request without `repository_url`.",
    request_body = MakeProjectRequest,
    responses((status = OK, description = "Project created", body = CreateProjectResponse), WebError)
)]
pub async fn put(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Extension(MaybeApiKey(api_key)): Extension<MaybeApiKey>,
    JsonBody(body): JsonBody<MakeProjectRequest>,
) -> WebResult<Json<BaseResponse<CreateProjectResponse>>> {
    ensure_can_create_project(&state.config, &user, api_key.as_ref())?;
    if body.repository_url.is_some() {
        ensure_can_create_project_from_repository_url(api_key.as_ref())?;
    }
    let repository = body
        .repository_url
        .as_deref()
        .map(parse_task_repository_url)
        .transpose()?;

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

    let tx = state.web_db.inner().begin().await?;
    let names = resolve_project_names(
        &tx,
        &user,
        body.name,
        body.display_name,
        repository.as_ref(),
    )
    .await?;
    let (private_key, public_key) =
        generate_ssh_key(&state.config.secrets.crypt_file).map_err(|e| {
            tracing::error!(error = %e, "Failed to generate SSH key");
            WebError::failed_ssh_key_generation()
        })?;
    let created = insert_project_with_memberships(
        &tx,
        MProject {
            id: ProjectId::now_v7(),
            name: names.name,
            display_name: names.display_name,
            description: body.description.trim().to_string(),
            public_key,
            private_key,
            public: body.public.unwrap_or(false),
            hide_build_requests: body.hide_build_requests.unwrap_or(false),
            owner_team,
            created_by: Some(user.id),
            created_at: gradient_types::now(),
            ..Default::default()
        },
    )
    .await?;
    let repository_start = match body.repository_url {
        Some(repository_url) => Some(
            create_repository_task_cache_and_evaluation(
                &tx,
                &state.db(),
                &*state.extensions.cache_creation_limit,
                &audit,
                UserWithApiKey {
                    user: &user,
                    api_key: api_key.as_ref(),
                },
                &created.project,
                repository_url,
            )
            .await?,
        ),
        None => None,
    };
    tx.commit().await?;

    let project = record_project_creation_and_reauthenticate_workers(
        &state.web_db,
        &scheduler,
        &audit,
        created,
    )
    .await;
    let repository_task_name = repository_start
        .as_ref()
        .map(|start| start.task.name.clone());
    if let Some(repository_start) = repository_start {
        after_create_from_repository_commit(&state.db(), &scheduler, &audit, repository_start)
            .await;
    }

    let url = frontend_page_urls::project(&state.config.server.frontend_url, &project.name);
    Ok(ok_json(CreateProjectResponse {
        id: project.id.to_string(),
        name: project.name,
        url,
        repository_task_name,
    }))
}

fn ensure_can_create_project_from_repository_url(api_key: Option<&ApiKeyContext>) -> WebResult<()> {
    let Some(key) = api_key else {
        return Ok(());
    };
    let missing = [
        Permission::CreateTask,
        Permission::ManageSubscriptions,
        Permission::TriggerEvaluation,
    ]
    .into_iter()
    .find(|permission| !mask_grants(key.all_projects_mask, *permission));
    match missing {
        Some(permission) => Err(AccessRefusal::MissingServerWidePermission(permission).into()),
        None => Ok(()),
    }
}

fn ensure_can_create_project(
    config: &RuntimeConfig,
    user: &MUser,
    api_key: Option<&ApiKeyContext>,
) -> WebResult<()> {
    if let Some(key) = api_key
        && !key.may_create_projects()
    {
        return Err(if key.targets.is_empty() {
            AccessRefusal::MissingServerWidePermission(Permission::CreateProject).into()
        } else {
            SharedRefusal::MissingPermission.into()
        });
    }
    require_create_permission(config.permissions.create_project, user)
}

pub(crate) struct NewProjectWithGrants {
    pub project: MProject,
    owner_grant: OwnerTeamGrantChange,
    worker_grants: Vec<MTeamProject>,
}

pub(crate) async fn insert_project_with_memberships(
    tx: &DatabaseTransaction,
    project: MProject,
) -> WebResult<NewProjectWithGrants> {
    let project = gradient_db::rows::insert::<EProject, _>(tx, project)
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::ProjectName))?;

    if let Some(user) = project.created_by {
        gradient_db::rows::insert::<EProjectUser, _>(
            tx,
            MProjectUser {
                id: ProjectUserId::now_v7(),
                project: project.id,
                user,
                role: BASE_ROLE_ADMIN_ID,
            },
        )
        .await?;
    }

    let owner_grant = gradient_db::teams::grants::upsert_project_owner_team_grant(
        tx,
        project.id,
        project.owner_team,
    )
    .await?;
    let worker_grants =
        gradient_db::teams::grants::insert_worker_grants_for_teams_that_grant_workers_on_every_new_project(
            tx, project.id,
        )
        .await?;

    Ok(NewProjectWithGrants {
        project,
        owner_grant,
        worker_grants,
    })
}

pub(crate) async fn record_project_creation_and_reauthenticate_workers(
    db: &WebDb,
    scheduler: &Scheduler,
    audit: &Audit,
    created: NewProjectWithGrants,
) -> MProject {
    let NewProjectWithGrants {
        project,
        owner_grant,
        worker_grants,
    } = created;
    audit
        .write(
            Action::ProjectCreate,
            EventOwner::project(project.id),
            serde_json::json!({ "project_id": project.id.to_string(), "name": project.name, }),
        )
        .await;

    // A connected worker is learning about the new project only when it re-auths.
    if let Err(e) =
        apply_owner_team_grant_change_to_workers(db, scheduler, project.id, owner_grant).await
    {
        tracing::warn!(project = %project.id, error = %e, "Failed to read the workers of the team to request re-authentication for the new project");
    }
    for grant in worker_grants {
        if let Err(e) = grant_workers(db, scheduler, grant.team, project.id).await {
            tracing::warn!(team = %grant.team, error = %e, "Failed to read the workers of the team to request re-authentication for the new project");
        }
    }
    project
}

type PaginatedPublicProjectSummary = Paginated<PublicProjectSummary>;

#[utoipa::path(
    get,
    path = "/public-projects",
    operation_id = "listPublicProjects",
    tag = "projects",
    summary = "List public projects",
    description = "Returns a paginated list of all public projects, ordered by name. Does not require authentication. Servers that run with `GRADIENT_PUBLIC_LISTING=false` return `404`.",
    params(PaginationParams),
    responses((status = OK, description = "Paginated public project list", body = PaginatedPublicProjectSummary), WebError)
)]
pub async fn get_public_projects(
    state: State<Arc<ServerState>>,
    Query(params): Query<PaginationParams>,
) -> WebResult<Json<BaseResponse<Paginated<PublicProjectSummary>>>> {
    let listing = paginate(gradient_db::projects::all_public(), &state.web_db, &params).await?;

    Ok(ok_json(listing.map(PublicProjectSummary::from)))
}

#[utoipa::path(
    get,
    path = "/projects/{project}",
    operation_id = "getProject",
    tag = "projects",
    summary = "Get project",
    params(ProjectPath),
    responses((status = OK, description = "Project details", body = ProjectResponse), WebError)
)]
pub async fn get_project(
    ProjectScope {
        project,
        user: maybe_user,
        api_key,
        ..
    }: ProjectScope<Readable>,
    state: State<Arc<ServerState>>,
) -> WebResult<Json<BaseResponse<ProjectResponse>>> {
    let role = match maybe_user {
        Some(ref user) => {
            gradient_db::access::project_role_names(&state.web_db, user.id, vec![project.id])
                .await?
                .remove(&project.id)
        }
        None => None,
    };
    let permissions = caller_project_mask(
        &state.web_db,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        project.id,
        api_key.as_ref(),
    )
    .await?;

    let owner_team = team_names(&state.web_db, project.owner_team)
        .await?
        .into_values()
        .next();

    let has_products = has_products(&state.web_db, project.id).await?;
    Ok(ok_json(build_project_response_api_body_from_project_owner_team_names_caller_role_and_permission_mask(
        project,
        owner_team,
        role,
        permissions,
        has_products,
    )))
}

#[utoipa::path(
    patch,
    path = "/projects/{project}",
    operation_id = "patchProject",
    tag = "projects",
    summary = "Update project",
    description = "Update one or more fields of a project. The API can't edit managed projects. API calls need an admin role for the project. Changes to `owner_team` also need the `manageMembers` permission. Callers need Admin permission in the new team. Callers also need all permissions of the team's default role for members on team projects. They also need `manageWorkers` and `useSecrets` in the project if the new team gives its workers to every new project. Only a signed-in session of a team Admin or a superuser can set `owner_team`. A key for the API can't set it.",
    params(ProjectPath),
    request_body = PatchProjectRequest,
    responses((status = OK, description = "Updated", body = String, content_type = "application/json"), WebError)
)]
pub async fn patch_project(
    ProjectScope {
        project,
        db,
        user,
        api_key,
        ..
    }: ProjectScope<RequiresUnmanaged<can::ManageProjectSettings>>,
    audit: Audit,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    JsonBody(body): JsonBody<PatchProjectRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let owner_team = match &body.owner_team {
        None => None,
        Some(owner_team) => {
            require_permission(
                &db.web_db,
                &user,
                api_key.as_ref(),
                project.id,
                Permission::ManageMembers,
            )
            .await?;
            Some(match owner_team.as_deref() {
                Some(name) => {
                    let new_project_owner_team_id =
                        lookup_team_id_by_name_if_user_is_team_admin_or_superuser(
                            &db.web_db,
                            &user,
                            api_key.as_ref(),
                            name,
                        )
                        .await?;
                    let new_project_owner_team =
                        by_id::<ETeam, _>(&db.web_db, new_project_owner_team_id)
                            .await?
                            .or_not_found(Resource::Team)?;
                    if let (true, Some(new_project_role_id_given_to_team_users)) = (
                        new_project_owner_team.new_project_users,
                        new_project_owner_team.new_project_role,
                    ) {
                        load_caller_project_permissions_and_require_can_grant(
                            &db.web_db,
                            Caller::User(&user),
                            project.id,
                            api_key.as_ref(),
                            load_permission_mask_by_role_id::<ERole>(
                                &db.web_db,
                                new_project_role_id_given_to_team_users,
                            )
                            .await?,
                        )
                        .await?;
                    }
                    if new_project_owner_team.new_project_workers
                        && gradient_db::teams::grants::project_grant(
                            &db.web_db,
                            new_project_owner_team_id,
                            project.id,
                        )
                        .await?
                        .is_none()
                    {
                        for permission in [Permission::ManageWorkers, Permission::UseSecrets] {
                            require_permission(
                                &db.web_db,
                                &user,
                                api_key.as_ref(),
                                project.id,
                                permission,
                            )
                            .await?;
                        }
                    }
                    Some(new_project_owner_team_id)
                }
                None => None,
            })
        }
    };
    if let Some(owner_team) = owner_team {
        for grant in
            gradient_db::teams::grants::load_project_owned_team_grants_to_remove_on_owner_change(
                &db.web_db, project.id, owner_team,
            )
            .await?
        {
            ensure_caller_can_remove_grant_removed_by_project_owner_team_change(
                &db.web_db,
                &user,
                api_key.as_ref(),
                project.id,
                &grant,
            )
            .await?;
        }
    }
    let git_credential_hosts = match &body.git_credential_hosts {
        Some(hosts) => {
            require_permission(
                &db.web_db,
                &user,
                api_key.as_ref(),
                project.id,
                Permission::ManageSshKey,
            )
            .await?;
            Some(
                hosts
                    .as_deref()
                    .map(normalize_git_credential_hosts)
                    .transpose()
                    .map_err(|host| ProjectRefusal::GitCredentialHostIsNotBareHost { host })?,
            )
        }
        None => None,
    };
    let fields = changed_fields([
        ("owner_team", owner_team.is_some()),
        ("git_credential_hosts", git_credential_hosts.is_some()),
        ("name", body.name.is_some()),
        ("display_name", body.display_name.is_some()),
        ("description", body.description.is_some()),
        ("hide_build_requests", body.hide_build_requests.is_some()),
        (
            "allow_exec_in_build_requests",
            body.allow_exec_in_build_requests.is_some(),
        ),
        ("enable_nix_channels", body.enable_nix_channels.is_some()),
    ]);
    let project_id = project.id;
    let mut aproject: AProject = project.into();

    if let Some(name) = body.name {
        let existing_project = gradient_db::projects::by_name(&db.web_db, name.as_str()).await?;

        match existing_project {
            Some(existing) if existing.id != project_id => {
                return Err(WebError::already_exists(Resource::ProjectName));
            }
            Some(_) => {}
            None => {
                ensure_name_not_reserved(
                    &db.web_db,
                    ReservedNameKind::Project,
                    name.as_str(),
                    &user,
                )
                .await?;
            }
        }

        aproject.name = Set(name.into_inner());
    }

    if let Some(display_name) = body.display_name {
        let display_name = ProjectDisplayName::try_from(display_name.trim().to_string())?;
        aproject.display_name = Set(display_name.into_inner());
    }

    crate::patch_field_with!(aproject, body, description, |s: String| s
        .trim()
        .to_string());

    crate::patch_field!(aproject, body, hide_build_requests);
    crate::patch_field!(aproject, body, allow_exec_in_build_requests);
    crate::patch_field!(aproject, body, enable_nix_channels);

    if let Some(hosts) = git_credential_hosts {
        aproject.git_credential_hosts = Set(hosts);
    }

    if let Some(owner_team) = owner_team {
        aproject.owner_team = Set(owner_team);
    }

    let tx = db.web_db.inner().begin().await?;
    let project = gradient_db::rows::update::<EProject, _>(&tx, aproject)
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::ProjectName))?;
    let owner_grant = match owner_team {
        Some(owner_team) => Some(
            gradient_db::teams::grants::upsert_project_owner_team_grant(
                &tx, project.id, owner_team,
            )
            .await?,
        ),
        None => None,
    };
    tx.commit().await?;
    if let Some(owner_grant) = owner_grant {
        apply_owner_team_grant_change_to_workers(&db.web_db, &scheduler, project.id, owner_grant)
            .await?;
    }

    audit
        .write(
            Action::ProjectUpdate,
            EventOwner::project(project.id),
            fields,
        )
        .await;

    let res = BaseResponse {
        error: false,
        message: project.id.to_string(),
    };

    Ok(Json(res))
}

#[utoipa::path(
    delete,
    path = "/projects/{project}",
    operation_id = "deleteProject",
    tag = "projects",
    summary = "Delete project",
    description = "Delete a project and all its resources completely. Callers need the **admin** role in the project. The response is `409` with the number of published SBOMs in `published_sboms` if the project has any. Send this number as `delete_published_sboms` to delete them too. This also needs the `editProducts` permission. Another number gets `409` again with the current one. The server won't move tasks to or from the project until the deletion finishes. It also won't allow changes to its products and releases. A second request during deletion gets `409` with code `delete_in_progress`.",
    params(ProjectPath, DeletePublishedSbomsQuery),
    responses((status = OK, description = "Deleted", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_project(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        ..
    }: ProjectScope<RequiresUnmanaged<can::DeleteProject>>,
    Query(query): Query<DeletePublishedSbomsQuery>,
    audit: Audit,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<String>>> {
    let project_id = project.id;
    let owner = ProductOwner::Project(project_id);
    query
        .check_count_and_permission(&db.web_db, &user, api_key.as_ref(), project_id, owner)
        .await?;
    let entry = audit.build_entry_for_request_user(
        Action::ProjectDelete,
        &[EventOwner::project(project_id)],
        serde_json::json!({
            "project_id": project_id.to_string(),
            "project_name": project.name,
            "deleted_published_sboms": query.delete_published_sboms,
        }),
    );
    let aborted_by = EvaluationAborter::User(user.id);
    let deleted = scheduler
        .abort_and_delete_task_or_project(owner, query.delete_published_sboms, aborted_by, entry)
        .await?;
    ensure_no_published_sboms(deleted, owner)?;

    let res = BaseResponse {
        error: false,
        message: "Project deleted".to_string(),
    };

    Ok(Json(res))
}
