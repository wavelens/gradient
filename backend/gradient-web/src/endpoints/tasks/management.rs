/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::TaskResponse;
use super::refusal::TaskRefusal;
use super::refuse_setting_of_repo_task;
use super::repository::{
    check_git_host_connection_fits_task, choose_git_host_connection_for_new_task,
};
use super::triggers::{
    default_new_task_triggers, refuse_if_too_many_triggers,
    validate_trigger_config_and_return_config_to_store,
};
use crate::access::{
    AccessRefusal, Caller, ProjectAccess, caller_project_mask, check_secret_use_permission,
    has_permission, load_project, require_permission,
};
use crate::api_spec::{ProjectPath, TaskPath};
use crate::audit::{Audit, changed_fields};
use crate::authorization::MaybeApiKey;
use crate::endpoints::evals::task_run_history::get_last_n_evaluation_runs_by_latest_evaluation_id;
use crate::endpoints::git_host_connections::github_repository_grant::{
    GitHubAppRepositoryGrant, GitHubPushGrantInputs,
};
use crate::endpoints::products::{DeletePublishedSbomsQuery, ensure_no_published_sboms};
use crate::endpoints::projects::project_creation::{
    ProjectNames, first_available_task_name, repository_names_from_url,
};
use crate::endpoints::sbom_settings::custom_licenses::license_audit_metadata;
use crate::endpoints::sbom_settings::lock_file_readers::build_copied_reader_audit_json;
use crate::endpoints::sbom_settings::{manufacturer_audit_metadata, manufacturer_response};
use crate::error::{ErrorCode, WebError, WebResult};
use crate::extractors::{JsonBody, Path, Query};
use crate::helpers::{CreatedEntityResponse, ok_json, paginate};
use crate::names::{NameAvailabilityQuery, TaskDisplayName, TaskName};
use crate::permissions::Permission;
use crate::refusal::{Change, SharedRefusal};
use crate::resource::Resource;
use crate::scope::{Member, ProjectScope, Readable, Requires, RequiresUnmanaged, TaskScope, can};
use axum::extract::State;
use axum::{Extension, Json};
use gradient_db::WebDb;
use gradient_db::audit_log::AuditLogWithEvents;
use gradient_db::default_task_triggers::build_task_trigger_row_from_config_and_flags;
use gradient_db::deliveries::trigger_fire::enqueue_default_trigger_fire_for_settings_change;
use gradient_db::git_host_connection_repository_grants::load_task_project_and_grants_and_check_given_git_host_connection_for_task_repository_access;
use gradient_db::products::{ProductOwner, lock_project_rows};
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;

use crate::endpoints::tasks::build_task_response_from_task_row_latest_evaluation_recent_evaluation_bars_triggers_and_caller_permission_mask;
pub use gradient_api_types::{
    DuplicateTaskRequest, MakeTaskRequest, PatchTaskRequest, TransferOwnershipRequest,
    TransferSkipped,
};
use gradient_ci::product_releases::{
    EditProductsPermissions, MoveTaskError, MovedTaskWithCopiedSbom,
    move_with_sbom_answers_and_settings,
};
use gradient_core::ServerState;
use gradient_db::DbContext;
use gradient_db::status::EvaluationAborter;
use gradient_scheduler::Scheduler;
use gradient_sources::{SourceError, resolve_remote_ref};
use gradient_types::consts::*;
use gradient_types::input::{
    InputError, check_allowed_uri_prefix_has_remote_nix_scheme, check_url_has_no_login,
    redact_credentials, redact_credentials_in_text, vec_to_hex,
};
use gradient_types::path_tracking::validate_path_rules;
use gradient_types::triggers::{ConcurrencyPolicy, TriggerConfig};
use gradient_types::wildcard::Wildcard;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::{DatabaseTransaction, TransactionTrait};
use serde::Deserialize;
use std::sync::Arc;

const TASK_RECENT_EVALUATION_RUN_COUNT: u64 = 5;

#[derive(Deserialize, Debug, utoipa::ToSchema)]
pub struct CheckRepositoryRequest {
    pub repository: Option<String>,
}

#[derive(Deserialize, Debug, utoipa::ToSchema)]
pub struct RepositoryAccessCheckRequest {
    pub repository: String,
}

async fn fetch_remote_repository_head_commit_with_project_ssh_key(
    db: &DbContext,
    project: &MProject,
    repository: &RepositoryUrl,
) -> Result<Vec<u8>, String> {
    resolve_remote_ref(db, project, repository, None, None)
        .await
        .map_err(|e| {
            warn_repository_check_failed_without_username_and_password(&e, repository);
            e.short_reason_for_user()
        })
}

fn warn_repository_check_failed_without_username_and_password(
    error: &SourceError,
    repository: &RepositoryUrl,
) {
    tracing::warn!(
        error = %redact_credentials_in_text(&error.to_string()),
        repository = repository.git_connection_url_for_log_without_username_password_and_query(),
        "Repository check failed"
    );
}

pub(crate) fn parse_task_repository_url(repository: &str) -> WebResult<RepositoryUrl> {
    let repository = repository.trim();
    Ok(check_url_has_no_login(repository)
        .and_then(|()| repository.parse::<RepositoryUrl>())
        .map_err(|e| TaskRefusal::InvalidRepositoryUrl(e.to_string()))?)
}

fn address_matches_ignoring_login(sent: &str, stored: &str) -> bool {
    sent.trim() == stored || sent.trim() == redact_credentials(stored)
}

pub(crate) fn validated_repository(repository: String) -> WebResult<String> {
    parse_task_repository_url(&repository)?;
    Ok(repository.trim().to_owned())
}

fn validate_extra_allowed_uri_prefixes(prefixes: Vec<String>) -> WebResult<Vec<String>> {
    Ok(prefixes
        .iter()
        .map(|prefix| {
            check_url_has_no_login(prefix)?;
            check_allowed_uri_prefix_has_remote_nix_scheme(prefix.trim())
        })
        .collect::<Result<Vec<_>, _>>()?)
}

fn validate_auto_learn_wildcards(patterns: &[String]) -> WebResult<Vec<String>> {
    Ok(Wildcard::parse_optional_patterns(patterns)
        .map_err(|e| TaskRefusal::InvalidWildcard(e.to_string()))?)
}

#[utoipa::path(
    get,
    path = "/projects/{project}/task-name-available",
    operation_id = "checkTaskNameAvailable",
    tag = "tasks",
    summary = "Check task name availability",
    description = "Returns `true` if no task with the given name exists in the project, `false` if it is already taken.",
    params(("project" = String, Path), NameAvailabilityQuery),
    responses((status = OK, description = "Availability result", body = bool, content_type = "application/json"), WebError)
)]
pub async fn get_task_name_available(
    ProjectScope { project, db, .. }: ProjectScope<Member>,
    Query(NameAvailabilityQuery { name }): Query<NameAvailabilityQuery>,
) -> WebResult<Json<BaseResponse<bool>>> {
    if check_task_name(&name).is_err() {
        return Ok(ok_json(false));
    }
    let exists = gradient_db::tasks::by_name(&db.web_db, project.id, &name)
        .await?
        .is_some();
    Ok(ok_json(!exists))
}

type PaginatedTaskResponse = Paginated<TaskResponse>;

#[utoipa::path(
    get,
    path = "/tasks/{project}",
    operation_id = "listTasks",
    tag = "tasks",
    summary = "List tasks",
    description = "Returns all tasks in the given project with full details.",
    params(ProjectPath, PaginationParams),
    responses((status = OK, description = "Task list", body = PaginatedTaskResponse), WebError)
)]
pub async fn get(
    ProjectScope {
        project,
        user: maybe_user,
        api_key,
        db,
        ..
    }: ProjectScope<Readable>,
    Query(params): Query<PaginationParams>,
    state: State<Arc<ServerState>>,
) -> WebResult<Json<BaseResponse<Paginated<TaskResponse>>>> {
    let permissions = caller_project_mask(
        &db.web_db,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        project.id,
        api_key.as_ref(),
    )
    .await?;

    let listing = paginate(
        gradient_db::tasks::of_project(project.id),
        &db.web_db,
        &params,
    )
    .await?;

    let db = &db.web_db;
    let task_ids: Vec<TaskId> = listing.items.iter().map(|p| p.id).collect();
    let latest = gradient_db::evaluations::latest_evaluation_status_of_tasks(db, &task_ids).await?;
    let latest_ids: Vec<EvaluationId> = latest.values().map(|e| e.id).collect();
    let mut recent_evaluations = get_last_n_evaluation_runs_by_latest_evaluation_id(
        db,
        &latest_ids,
        TASK_RECENT_EVALUATION_RUN_COUNT,
    )
    .await?;
    let triggers = gradient_db::triggers::of_tasks(db, &task_ids).await?;

    let listing = listing.map(|p| {
        let latest_evaluation = latest.get(&p.id).copied();
        let recent_evaluations = latest_evaluation
            .and_then(|e| recent_evaluations.remove(&e.id))
            .unwrap_or_default();
        build_task_response_from_task_row_latest_evaluation_recent_evaluation_bars_triggers_and_caller_permission_mask(
            p,
            latest_evaluation,
            recent_evaluations,
            &triggers,
            permissions,
            state.config.scheduler.min_poll_interval_secs.get(),
        )
    });

    Ok(ok_json(listing))
}

#[utoipa::path(
    put,
    path = "/tasks/{project}",
    operation_id = "createTask",
    tag = "tasks",
    summary = "Create task",
    description = "Create a new task in a project. `wildcard` is a selector for an attribute in Nix, such as `packages.x86_64-linux` or `checks`. Entries in `triggers` list the triggers for the new task. The first entry is the default trigger. New tasks without `triggers` get push triggers and pull request triggers. The triggers apply when the selected connection to the Git host is an installation of the GitHub App. Events from GitHub arrive for every repository in that installation. All other cases get one polling trigger for the task. These cases include Gitea, Forgejo, and GitLab connections, where webhooks are added manually to each repository. That trigger can check the default branch of the repository every 300 seconds. Use an empty list to create a task with no triggers. `git_host_connection` selects the connection to the Git host. Without it, the task gets the one connection that fits the repository, if exactly one fits. Team or instance connections fit only projects with a repository grant for that connection and repository, for explicit selection through `git_host_connection` and for automatic selection. The instance GitHub App is the exception. Gradient creates the missing grant if the linked GitHub account of the caller can push to the repository. `report_status` defaults to whether that connection reports commit status. Valid values for `kind` are `build_only` (default) or `build_and_publish_channel`. Tasks of type `build_and_publish_channel` require `channel_branch`. Tasks of type `build_only` don't store the channel branch. They ignore the specified value. Requests without `name` get the repository name. The API can append a suffix like `-2` when tasks in the project already use that name. Requests without `display_name` also get the repository name as the display name. Responses include the name of the new task.",
    params(("project" = String, Path)),
    request_body = MakeTaskRequest,
    responses((status = OK, description = "Created a task.", body = CreatedEntityResponse), WebError)
)]
pub async fn put(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(project): Path<String>,
    JsonBody(body): JsonBody<MakeTaskRequest>,
) -> WebResult<Json<BaseResponse<CreatedEntityResponse>>> {
    parse_task_repository_url(&body.repository)?;

    let project = load_project(
        &state.0.db(),
        Caller::User(&user),
        api_key.as_ref(),
        project,
        ProjectAccess::Require {
            permission: Permission::CreateTask,
            reject_managed: true,
        },
    )
    .await?;
    if body.exec_enabled == Some(true) {
        check_secret_use_permission(&state.web_db, &user, api_key.as_ref(), project.id).await?;
    }

    let tx = state.web_db.inner().begin().await?;
    let task =
        create_task_with_triggers(&tx, &state.db(), &audit, Some(user.id), &project, body).await?;
    tx.commit().await?;

    write_task_creation_audit_log(&audit, &task).await;

    Ok(ok_json(CreatedEntityResponse::new(
        task.id,
        task.name.clone(),
        frontend_page_urls::task(&state.config.server.frontend_url, &project.name, &task.name),
    )))
}

pub(crate) async fn create_task_with_triggers(
    tx: &DatabaseTransaction,
    db: &DbContext,
    audit: &Audit,
    creator: Option<UserId>,
    project: &MProject,
    body: MakeTaskRequest,
) -> WebResult<MTask> {
    let names = resolve_task_names(
        tx,
        project,
        body.name,
        body.display_name,
        &parse_task_repository_url(&body.repository)?,
    )
    .await?;
    let repository = validated_repository(body.repository)?;

    let wildcard = body
        .wildcard
        .trim()
        .parse::<Wildcard>()
        .map_err(|e| TaskRefusal::InvalidWildcard(e.to_string()))?
        .to_string();

    let kind = body.kind.unwrap_or_default();
    let channel_branch = kind
        .channel_branch_to_store(body.channel_branch.as_deref())
        .map_err(TaskRefusal::from)?;
    let extra_allowed_uri_prefixes =
        validate_extra_allowed_uri_prefixes(body.extra_allowed_uri_prefixes.unwrap_or_default())?;
    let auto_learn_wildcards =
        validate_auto_learn_wildcards(&body.auto_learn_wildcards.unwrap_or_default())?;
    let (git_host_connection, report_status) = choose_git_host_connection_for_new_task(
        tx,
        &GitHubPushGrantInputs {
            github: &GitHubAppRepositoryGrant::new(&db.user_supplied_url_http_client, &db.config),
            audit,
            user: creator,
        },
        project,
        &repository,
        body.git_host_connection,
        body.report_status,
    )
    .await?;

    let trigger_configs = match body.triggers {
        None => default_new_task_triggers(tx, git_host_connection).await?,
        Some(configs) => configs
            .into_iter()
            .map(|config| validate_trigger_config_and_return_config_to_store(project, config))
            .collect::<WebResult<Vec<_>>>()?,
    };
    refuse_if_too_many_triggers(trigger_configs.len())?;

    let now = gradient_types::now();
    insert_task_with_triggers(
        tx,
        MTask {
            id: TaskId::now_v7(),
            project: project.id,
            name: names.name,
            active: true,
            display_name: names.display_name.trim().to_string(),
            description: body.description.trim().to_string(),
            repository,
            wildcard,
            last_check_at: *NULL_TIME,
            created_by: creator,
            created_at: now,
            keep_evaluations: db.config.eval.default_keep_evaluations(),
            concurrency: body.concurrency.unwrap_or_default(),
            wait_for_workers: body.wait_for_workers.unwrap_or(false),
            retry_failed_builds: body.retry_failed_builds.unwrap_or(true),
            sign_outputs: body.sign_outputs.unwrap_or(true),
            multi_node_evaluation: body.multi_node_evaluation.unwrap_or(false),
            exec_enabled: body.exec_enabled.unwrap_or(false),
            restrict_evaluation_fetches: body.restrict_evaluation_fetches.unwrap_or(false),
            extra_allowed_uri_prefixes,
            auto_learn_wildcards,
            enable_compile_cache: body.enable_compile_cache.unwrap_or(false),
            git_host_connection,
            report_status,
            kind,
            channel_branch,
            ..Default::default()
        },
        &trigger_configs,
    )
    .await
}

pub(crate) async fn insert_task_with_triggers(
    tx: &DatabaseTransaction,
    task: MTask,
    triggers: &[TriggerConfig],
) -> WebResult<MTask> {
    let task = gradient_db::tasks::insert(tx, task)
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::TaskName))?;
    for (position, config) in triggers.iter().enumerate() {
        let row = build_task_trigger_row_from_config_and_flags(
            task.id,
            config,
            true,
            position == 0,
            task.created_at,
        );
        gradient_db::triggers::insert(tx, row).await?;
    }
    Ok(task)
}

async fn resolve_task_names(
    tx: &DatabaseTransaction,
    project: &MProject,
    name: Option<TaskName>,
    display_name: Option<TaskDisplayName>,
    repository: &RepositoryUrl,
) -> WebResult<ProjectNames> {
    let derived = repository_names_from_url(repository);
    let name = match name {
        Some(name) => {
            if gradient_db::tasks::by_name(tx, project.id, name.as_str())
                .await?
                .is_some()
            {
                return Err(WebError::already_exists(Resource::TaskName));
            }
            name.into_inner()
        }
        None => first_available_task_name(tx, project.id, &derived.name)
            .await?
            .into_inner(),
    };
    Ok(ProjectNames {
        name,
        display_name: display_name.map_or(derived.display_name, TaskDisplayName::into_inner),
    })
}

pub(crate) async fn write_task_creation_audit_log(audit: &Audit, task: &MTask) {
    audit
        .write(
            Action::TaskCreate,
            EventOwner::task(task.project, task.id),
            serde_json::json!({ "task_id": task.id.to_string(), "name": task.name, }),
        )
        .await;
}

#[utoipa::path(
    get,
    path = "/tasks/{project}/{task}",
    operation_id = "getTask",
    tag = "tasks",
    summary = "Get task",
    params(TaskPath),
    responses((status = OK, description = "Task details", body = TaskResponse), WebError)
)]
pub async fn get_task(
    TaskScope {
        project,
        task,
        user: maybe_user,
        api_key,
        db,
        ..
    }: TaskScope<Readable>,
    state: State<Arc<ServerState>>,
) -> WebResult<Json<BaseResponse<TaskResponse>>> {
    let permissions = caller_project_mask(
        &db.web_db,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        project.id,
        api_key.as_ref(),
    )
    .await?;

    let latest_evaluation =
        gradient_db::evaluations::latest_evaluation_status_of_tasks(&db.web_db, &[task.id])
            .await?
            .remove(&task.id);
    let recent_evaluations = match latest_evaluation {
        Some(latest) => get_last_n_evaluation_runs_by_latest_evaluation_id(
            &db.web_db,
            &[latest.id],
            TASK_RECENT_EVALUATION_RUN_COUNT,
        )
        .await?
        .remove(&latest.id)
        .unwrap_or_default(),
        None => Vec::new(),
    };
    let triggers = gradient_db::triggers::of_task(&db.web_db, task.id).await?;

    Ok(ok_json(build_task_response_from_task_row_latest_evaluation_recent_evaluation_bars_triggers_and_caller_permission_mask(
        task,
        latest_evaluation,
        recent_evaluations,
        &triggers,
        permissions,
        state.config.scheduler.min_poll_interval_secs.get(),
    )))
}

#[utoipa::path(
    patch,
    path = "/tasks/{project}/{task}",
    operation_id = "patchTask",
    tag = "tasks",
    summary = "Update task",
    description = "Update one or more fields of a task. Changes to `repository`, `wildcard`, `only_evaluate`, `exec_enabled`, `multi_node_evaluation`, `restrict_evaluation_fetches` or `extra_allowed_uri_prefixes` trigger a re-evaluation of the latest commit. Other fields take effect at the next evaluation. Valid values for `kind` are `build_only` (default) or `build_and_publish_channel`. Tasks of type `build_and_publish_channel` require `channel_branch`. Tasks of type `build_only` don't store the channel branch. They ignore the specified value.",
    params(TaskPath),
    request_body = PatchTaskRequest,
    responses((status = OK, description = "Updated", body = String, content_type = "application/json"), WebError)
)]
pub async fn patch_task(
    TaskScope {
        project,
        task,
        user,
        api_key,
        db,
        ..
    }: TaskScope<RequiresUnmanaged<can::EditTask>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
    JsonBody(body): JsonBody<PatchTaskRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    if let Some(setting) = first_defined_setting_change(&task, &body) {
        refuse_setting_of_repo_task(&task, setting)?;
    }
    let owner = EventOwner::task(project.id, task.id);
    let kind = body.kind.unwrap_or(task.kind);
    let channel_branch = kind
        .channel_branch_to_store(
            body.channel_branch
                .as_deref()
                .or(task.channel_branch.as_deref()),
        )
        .map_err(TaskRefusal::from)?;
    let fields = changed_fields([
        ("kind", body.kind.is_some()),
        ("channel_branch", channel_branch != task.channel_branch),
        ("name", body.name.is_some()),
        ("display_name", body.display_name.is_some()),
        ("description", body.description.is_some()),
        ("repository", body.repository.is_some()),
        ("wildcard", body.wildcard.is_some()),
        ("keep_evaluations", body.keep_evaluations.is_some()),
        ("concurrency", body.concurrency.is_some()),
        ("wait_for_workers", body.wait_for_workers.is_some()),
        ("retry_failed_builds", body.retry_failed_builds.is_some()),
        ("sign_outputs", body.sign_outputs.is_some()),
        (
            "multi_node_evaluation",
            body.multi_node_evaluation.is_some(),
        ),
        ("exec_enabled", body.exec_enabled.is_some()),
        ("only_evaluate", body.only_evaluate.is_some()),
        (
            "restrict_evaluation_fetches",
            body.restrict_evaluation_fetches.is_some(),
        ),
        (
            "extra_allowed_uri_prefixes",
            body.extra_allowed_uri_prefixes.is_some(),
        ),
        ("auto_learn_wildcards", body.auto_learn_wildcards.is_some()),
        ("enable_compile_cache", body.enable_compile_cache.is_some()),
        ("skip_path_rules", body.skip_path_rules.is_some()),
    ]);
    let repository_changed = body
        .repository
        .as_deref()
        .is_some_and(|url| !address_matches_ignoring_login(url, &task.repository));
    let runs_exec_jobs = body.exec_enabled.unwrap_or(task.exec_enabled);
    if runs_exec_jobs && (repository_changed || !task.exec_enabled) {
        check_secret_use_permission(&db.web_db, &user, api_key.as_ref(), project.id).await?;
    }
    if let (true, Some(repository), Some(connection)) = (
        repository_changed,
        body.repository.as_deref(),
        task.git_host_connection,
    ) {
        let task_with_new_repository_url = MTask {
            repository: repository.trim().to_owned(),
            ..task.clone()
        };
        check_git_host_connection_fits_task(&db.web_db, &task_with_new_repository_url, connection)
            .await?;
    }
    let evaluation_inputs_changed = repository_changed
        || body
            .wildcard
            .as_deref()
            .is_some_and(|wildcard| wildcard.trim() != task.wildcard)
        || body
            .only_evaluate
            .is_some_and(|only_evaluate| only_evaluate != task.only_evaluate)
        || body
            .exec_enabled
            .is_some_and(|enabled| enabled != task.exec_enabled)
        || body
            .multi_node_evaluation
            .is_some_and(|multi_node| multi_node != task.multi_node_evaluation)
        || body
            .restrict_evaluation_fetches
            .is_some_and(|restrict| restrict != task.restrict_evaluation_fetches)
        || body
            .extra_allowed_uri_prefixes
            .as_ref()
            .is_some_and(|prefixes| *prefixes != task.extra_allowed_uri_prefixes);
    let mut atask: ATask = task.into();
    let mut patcher = TaskPatcher::new(&state, &mut atask);

    if let Some(name) = body.name {
        patcher.apply_name(&project, name).await?;
    }
    if let Some(display_name) = body.display_name {
        patcher.apply_display_name(display_name)?;
    }
    if let Some(description) = body.description {
        patcher.atask.description = Set(description.trim().to_string());
    }
    if let Some(repository) = body.repository.filter(|_| repository_changed) {
        patcher.apply_repository(repository)?;
    }
    if let Some(wildcard) = body.wildcard {
        patcher.apply_wildcard(wildcard)?;
    }
    if let Some(keep) = body.keep_evaluations {
        patcher.apply_keep_evaluations(keep)?;
    }
    if let Some(concurrency) = body.concurrency {
        patcher.apply_concurrency(concurrency)?;
    }
    if let Some(wait_for_workers) = body.wait_for_workers {
        patcher.atask.wait_for_workers = Set(wait_for_workers);
    }
    if let Some(retry_failed_builds) = body.retry_failed_builds {
        patcher.atask.retry_failed_builds = Set(retry_failed_builds);
    }
    if let Some(sign_outputs) = body.sign_outputs {
        patcher.atask.sign_outputs = Set(sign_outputs);
    }
    if let Some(multi_node_evaluation) = body.multi_node_evaluation {
        patcher.atask.multi_node_evaluation = Set(multi_node_evaluation);
    }
    if let Some(exec_enabled) = body.exec_enabled {
        patcher.atask.exec_enabled = Set(exec_enabled);
    }
    if let Some(only_evaluate) = body.only_evaluate {
        patcher.atask.only_evaluate = Set(only_evaluate);
    }
    if let Some(restrict_evaluation_fetches) = body.restrict_evaluation_fetches {
        patcher.atask.restrict_evaluation_fetches = Set(restrict_evaluation_fetches);
    }
    if let Some(prefixes) = body.extra_allowed_uri_prefixes {
        patcher.atask.extra_allowed_uri_prefixes =
            Set(validate_extra_allowed_uri_prefixes(prefixes)?);
    }
    if let Some(patterns) = body.auto_learn_wildcards {
        patcher.atask.auto_learn_wildcards = Set(validate_auto_learn_wildcards(&patterns)?);
    }
    if let Some(enable_compile_cache) = body.enable_compile_cache {
        patcher.atask.enable_compile_cache = Set(enable_compile_cache);
    }
    if let Some(rules) = body.skip_path_rules {
        patcher.atask.skip_path_rules = Set(validate_path_rules(&rules)
            .map_err(|error| WebError::BadRequest(ErrorCode::VALIDATION, error))?);
    }
    atask.kind = Set(kind);
    atask.channel_branch = Set(channel_branch);

    if evaluation_inputs_changed {
        atask.force_evaluation = Set(true);
    }
    if repository_changed {
        atask.last_fetch_at = Set(None);
        atask.last_fetch_ok_at = Set(None);
        atask.last_fetch_error = Set(None);
    }
    let transaction = state.web_db.begin().await?;
    if repository_changed {
        lock_project_rows(&transaction, &[project.id]).await?;
    }
    let task = gradient_db::tasks::update(&transaction, atask)
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::TaskName))?;
    if evaluation_inputs_changed {
        enqueue_default_trigger_fire_for_settings_change(&transaction, task.id).await?;
    }
    transaction.commit().await?;
    if body.sign_outputs == Some(true) {
        db.wake.run_signature_backfill_now.notify_one();
    }

    audit.write(Action::TaskUpdate, owner, fields).await;

    Ok(ok_json("Task updated".to_string()))
}

fn first_defined_setting_change(task: &MTask, body: &PatchTaskRequest) -> Option<&'static str> {
    let differs = |sent: Option<&str>, stored: &str| sent.is_some_and(|sent| sent.trim() != stored);
    [
        (
            "name",
            differs(body.name.as_ref().map(TaskName::as_str), &task.name),
        ),
        (
            "display_name",
            differs(body.display_name.as_deref(), &task.display_name),
        ),
        (
            "description",
            differs(body.description.as_deref(), &task.description),
        ),
        (
            "repository",
            body.repository
                .as_deref()
                .is_some_and(|url| !address_matches_ignoring_login(url, &task.repository)),
        ),
        (
            "wildcard",
            differs(body.wildcard.as_deref(), &task.wildcard),
        ),
        (
            "concurrency",
            body.concurrency
                .is_some_and(|concurrency| concurrency != task.concurrency),
        ),
        (
            "only_evaluate",
            body.only_evaluate
                .is_some_and(|only_evaluate| only_evaluate != task.only_evaluate),
        ),
        (
            "auto_learn_wildcards",
            body.auto_learn_wildcards
                .as_ref()
                .is_some_and(|patterns| *patterns != task.auto_learn_wildcards),
        ),
        (
            "enable_compile_cache",
            body.enable_compile_cache
                .is_some_and(|enabled| enabled != task.enable_compile_cache),
        ),
        (
            "skip_path_rules",
            body.skip_path_rules
                .as_ref()
                .is_some_and(|rules| *rules != task.skip_path_rules.0),
        ),
    ]
    .into_iter()
    .find_map(|(setting, changed)| changed.then_some(setting))
}

struct TaskPatcher<'a> {
    state: &'a State<Arc<ServerState>>,
    atask: &'a mut ATask,
}

impl<'a> TaskPatcher<'a> {
    fn new(state: &'a State<Arc<ServerState>>, atask: &'a mut ATask) -> Self {
        Self { state, atask }
    }

    async fn apply_name(&mut self, project: &MProject, name: TaskName) -> WebResult<()> {
        let existing =
            gradient_db::tasks::by_name(&self.state.web_db, project.id, name.as_str()).await?;
        if existing.is_some_and(|existing| &existing.id != self.atask.id.as_ref()) {
            return Err(WebError::already_exists(Resource::TaskName));
        }
        self.atask.name = Set(name.into_inner());
        Ok(())
    }

    fn apply_display_name(&mut self, display_name: String) -> WebResult<()> {
        let display_name = TaskDisplayName::try_from(display_name.trim().to_string())?;
        self.atask.display_name = Set(display_name.into_inner());
        Ok(())
    }

    fn apply_repository(&mut self, repository: String) -> WebResult<()> {
        self.atask.repository = Set(validated_repository(repository)?);
        Ok(())
    }

    fn apply_wildcard(&mut self, wildcard: String) -> WebResult<()> {
        let wildcard = wildcard
            .trim()
            .parse::<Wildcard>()
            .map_err(|e| TaskRefusal::InvalidWildcard(e.to_string()))?
            .to_string();
        self.atask.wildcard = Set(wildcard);
        Ok(())
    }

    fn apply_keep_evaluations(&mut self, keep: i32) -> WebResult<()> {
        if keep < 1 {
            return Err(TaskRefusal::KeepEvaluationsBelowMinimum.into());
        }
        if let Some(global_max) = self.state.config.eval.keep_evaluations_max()
            && keep > global_max
        {
            return Err(TaskRefusal::KeepEvaluationsAboveMaximum {
                maximum: global_max,
            }
            .into());
        }
        self.atask.keep_evaluations = Set(keep);
        Ok(())
    }

    fn apply_concurrency(&mut self, concurrency: ConcurrencyPolicy) -> WebResult<()> {
        self.atask.concurrency = Set(concurrency);
        Ok(())
    }
}

#[utoipa::path(
    delete,
    path = "/tasks/{project}/{task}",
    operation_id = "deleteTask",
    tag = "tasks",
    summary = "Delete task",
    description = "Delete the task completely, along with its evaluations, products and releases. The response is `409` with the number of published SBOMs in `published_sboms` if the task has any. Send this number as `delete_published_sboms` to delete them too. This also needs the `editProducts` permission. Another number gets `409` again with the current one. Until a task is deleted, the server doesn't allow moving the task to another project or changing the task's products and releases. A second request during deletion gets `409` with code `delete_in_progress`.",
    params(TaskPath, DeletePublishedSbomsQuery),
    responses((status = OK, description = "Deleted", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_task(
    TaskScope {
        project: project_row,
        task,
        user,
        api_key,
        db,
        ..
    }: TaskScope<RequiresUnmanaged<can::EditTask>>,
    Query(query): Query<DeletePublishedSbomsQuery>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    if task.source_repository.is_some() && task.active {
        return Err(TaskRefusal::TaskStillDefined.into());
    }
    let task_id = task.id;
    let owner = ProductOwner::Task {
        task: task_id,
        project: project_row.id,
    };
    query
        .check_count_and_permission(&db.web_db, &user, api_key.as_ref(), project_row.id, owner)
        .await?;
    let entry = audit.build_entry_for_request_user(
        Action::TaskDelete,
        &[EventOwner::task(project_row.id, task_id)],
        serde_json::json!({
            "project_id": project_row.id.to_string(),
            "task_id": task_id.to_string(),
            "task_name": task.name,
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
        message: "Task deleted".to_string(),
    };

    Ok(Json(res))
}

#[utoipa::path(
    post,
    path = "/tasks/{project}/{task}/active",
    operation_id = "enableTask",
    tag = "tasks",
    summary = "Enable task",
    description = "Sets the task's active flag to true so it will be evaluated on new commits. Requires Admin or Write role; rejects state-managed tasks.",
    params(TaskPath),
    responses((status = OK, description = "Enabled", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_task_active(
    scope: TaskScope<RequiresUnmanaged<can::EditTask>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    set_task_active_flag_and_write_audit_log(scope, &audit, true).await
}

#[utoipa::path(
    delete,
    path = "/tasks/{project}/{task}/active",
    operation_id = "disableTask",
    tag = "tasks",
    summary = "Disable task",
    description = "Sets the task's active flag to false, pausing automatic evaluations. Requires Admin or Write role; rejects state-managed tasks.",
    params(TaskPath),
    responses((status = OK, description = "Disabled", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_task_active(
    scope: TaskScope<RequiresUnmanaged<can::EditTask>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    set_task_active_flag_and_write_audit_log(scope, &audit, false).await
}

async fn set_task_active_flag_and_write_audit_log(
    TaskScope { task, db, .. }: TaskScope<RequiresUnmanaged<can::EditTask>>,
    audit: &Audit,
    active: bool,
) -> WebResult<Json<BaseResponse<String>>> {
    refuse_setting_of_repo_task(&task, "active")?;
    let owner = EventOwner::task(task.project, task.id);
    let mut atask: ATask = task.into();
    atask.active = Set(active);
    gradient_db::tasks::update(&db.web_db, atask).await?;
    audit
        .write(
            Action::TaskActiveFlagChanged,
            owner,
            serde_json::json!({ "active": active }),
        )
        .await;

    let message = if active {
        "Task enabled"
    } else {
        "Task disabled"
    };
    Ok(ok_json(message.to_string()))
}

#[utoipa::path(
    post,
    path = "/tasks/{project}/{task}/check-repository",
    operation_id = "checkTaskRepository",
    tag = "tasks",
    summary = "Check repository accessibility",
    description = "Tests whether Gradient can clone the task's repository using the project's SSH key and returns the remote head commit. A `repository` in the body is tested instead of the saved URL, so a new URL can be checked before saving it. A check of the saved URL updates the `repository_fetch` of the task. Requires Admin or Write role; rejects state-managed tasks.\nThe endpoint can return ``400`` with ``code: \"repository_unreachable\"`` and a short reason. Repository fetch failures can have one of three causes - no repository at the URL, denied access, or an unreachable server.",
    params(TaskPath),
    request_body = Option<CheckRepositoryRequest>,
    responses((status = OK, description = "Repository is accessible", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_task_check_repository(
    TaskScope {
        project, task, db, ..
    }: TaskScope<RequiresUnmanaged<can::EditTask>>,
    body: Option<Json<Option<CheckRepositoryRequest>>>,
) -> WebResult<Json<BaseResponse<String>>> {
    let requested = body.and_then(|Json(b)| b?.repository);
    let checks_saved_url = requested
        .as_deref()
        .is_none_or(|url| address_matches_ignoring_login(url, &task.repository));
    let repository = match requested.as_deref().filter(|_| !checks_saved_url) {
        Some(requested) => parse_task_repository_url(requested)?,
        None => task
            .repository
            .parse()
            .map_err(|e: InputError| TaskRefusal::InvalidRepositoryUrl(e.to_string()))?,
    };
    let result =
        fetch_remote_repository_head_commit_with_project_ssh_key(&db, &project, &repository).await;
    if checks_saved_url {
        gradient_db::tasks::record_fetch(
            &db.web_db,
            task.id,
            gradient_types::now(),
            result.as_ref().err().map(String::as_str),
        )
        .await?;
    }
    let head = result.map_err(|reason| TaskRefusal::RepositoryCheckFailed { reason })?;

    let res = BaseResponse {
        error: false,
        message: vec_to_hex(&head),
    };

    Ok(Json(res))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/repository-check",
    operation_id = "checkProjectRepository",
    tag = "tasks",
    summary = "Check repository access before creating a task",
    description = "Test whether Gradient can clone `repository` with the SSH key of the project. Return the head commit of the remote. Use this check before task creation, for example in the task wizard. Callers need create-task permission. Reject state-managed projects. Return `400` with `code: \"repository_unreachable\"` and a short reason after a failed check.",
    params(ProjectPath),
    request_body = RepositoryAccessCheckRequest,
    responses((status = OK, description = "Repository is accessible", body = String, content_type = "application/json"), WebError)
)]
pub async fn check_project_repository_can_be_cloned(
    ProjectScope { project, db, .. }: ProjectScope<RequiresUnmanaged<can::CreateTask>>,
    JsonBody(body): JsonBody<RepositoryAccessCheckRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let repository = parse_task_repository_url(&body.repository)?;
    let head = fetch_remote_repository_head_commit_with_project_ssh_key(&db, &project, &repository)
        .await
        .map_err(|reason| TaskRefusal::RepositoryCheckFailed { reason })?;
    Ok(ok_json(vec_to_hex(&head)))
}

#[utoipa::path(
    post,
    path = "/tasks/{project}/{task}/duplicate",
    operation_id = "duplicateTask",
    tag = "tasks",
    summary = "Duplicate task",
    description = "Create a copy of a task with a new `name` and `display_name`. Task settings, exec settings, triggers, and actions carry over to the copy. All triggers in the copy run with `branch`. Requests need create-task permission in the project. A copy of a task with triggers also needs the manage-triggers permission, a copy of a task with actions the manage-actions permission. A copy of a task with enabled exec jobs also needs the use-secrets permission in a project with secrets. Requests for state-managed projects fail. Return the UUID, the name, and the URL of the web page for the new task.",
    params(TaskPath),
    request_body = DuplicateTaskRequest,
    responses((status = OK, description = "Created a copy of the task.", body = CreatedEntityResponse), WebError)
)]
pub async fn duplicate_task(
    state: State<Arc<ServerState>>,
    TaskScope {
        project,
        task,
        user,
        api_key,
        db,
        ..
    }: TaskScope<Requires<can::CreateTask>>,
    audit: Audit,
    JsonBody(body): JsonBody<DuplicateTaskRequest>,
) -> WebResult<Json<BaseResponse<CreatedEntityResponse>>> {
    if project.managed {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::Project).into());
    }
    let branch = body.branch.trim();
    if branch.is_empty() {
        return Err(SharedRefusal::EmptyField("branch").into());
    }
    if gradient_db::tasks::by_name(&db.web_db, project.id, body.name.as_str())
        .await?
        .is_some()
    {
        return Err(WebError::already_exists(Resource::TaskName));
    }

    let now = gradient_types::now();
    let source_id = task.id;
    let channel_branch = task
        .kind
        .channel_branch_to_store(Some(branch))
        .map_err(TaskRefusal::from)?;
    let copy = MTask {
        id: TaskId::now_v7(),
        name: body.name.into_inner(),
        display_name: body.display_name.trim().to_string(),
        last_evaluation: None,
        last_check_at: *NULL_TIME,
        force_evaluation: false,
        created_by: Some(user.id),
        created_at: now,
        managed: false,
        last_fetch_at: None,
        last_fetch_ok_at: None,
        last_fetch_error: None,
        channel_branch,
        deleting_server_instance: None,
        deleting_run_id: None,
        source_repository: None,
        ..task
    };
    let triggers = gradient_db::triggers::of_task(&db.web_db, source_id).await?;
    let actions = gradient_db::actions::of_task(&db.web_db, source_id).await?;
    let starts_evaluations = actions
        .iter()
        .any(|action| action.action_type == gradient_types::actions::ActionType::StartEvaluation);
    for (copied, permission) in [
        (!triggers.is_empty(), Permission::ManageTriggers),
        (!actions.is_empty(), Permission::ManageActions),
        (starts_evaluations, Permission::TriggerEvaluation),
    ] {
        if copied {
            require_permission(&db.web_db, &user, api_key.as_ref(), project.id, permission).await?;
        }
    }
    if copy.exec_enabled {
        check_secret_use_permission(&db.web_db, &user, api_key.as_ref(), project.id).await?;
    }

    let txn = db.web_db.begin().await?;
    let copy = gradient_db::tasks::insert(&txn, copy)
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::TaskName))?;
    for trigger in triggers {
        let config = match TriggerConfig::parse_row(trigger.trigger_type, &trigger.config) {
            Ok(config) => config.with_branch(branch.to_owned()).to_db_json(),
            Err(_) => trigger.config.clone(),
        };
        let row = MTaskTrigger {
            id: TaskTriggerId::now_v7(),
            task: copy.id,
            config,
            last_fired_at: None,
            encrypted_secret: None,
            created_at: now,
            updated_at: now,
            ..trigger
        };
        gradient_db::triggers::insert(&txn, row).await?;
    }
    for action in actions {
        let row = MTaskAction {
            id: TaskActionId::now_v7(),
            task: copy.id,
            last_fired_at: None,
            created_by: Some(user.id),
            created_at: now,
            updated_at: now,
            ..action
        };
        gradient_db::actions::insert(&txn, row).await?;
    }
    txn.commit().await?;

    audit
        .write(
            Action::TaskCreate,
            EventOwner::task(project.id, copy.id),
            serde_json::json!({ "task_id": copy.id.to_string(), "name": copy.name, "duplicate_of": source_id.to_string() }),
        )
        .await;

    Ok(ok_json(CreatedEntityResponse::new(
        copy.id,
        copy.name.clone(),
        frontend_page_urls::task(&state.config.server.frontend_url, &project.name, &copy.name),
    )))
}

#[utoipa::path(
    post,
    path = "/tasks/{project}/{task}/transfer",
    operation_id = "transferTask",
    tag = "tasks",
    summary = "Move task to another project",
    description = "Move the task to the project in the request body. The caller needs edit-task permission in the current project and create-task permission in the target project. Callers of a task with products also need the `editProducts` permission on the target project. Callers of a task with published SBOMs need the `editProducts` permission on the current project too. Next the server can copy the SBOM settings into the target project. That covers answers for all products, custom licenses, lockfile readers and manufacturers. Values that already exist in the target project stay as they are and audit logs record every copy. Everything that differs in the target project and every file pattern that the server did not copy appear in the response. Reject tasks and target projects under state management. The endpoint rejects the move with `409` before any change if the target project would have too many custom licenses or lock file readers. The message includes the numbers. Return `409` while the task has running evaluations or exec jobs. A task can use a connection to a Git host in repository settings or in an action to open a pull request. Reject that task if the connection is unavailable to the target project. A connection of the instance or of a team also needs a grant for the task repository in the target project. Return `409` for a name already present in the target project. The response is `409` with code `delete_in_progress` while the server deletes the task or one of the two projects. Both projects receive the audit event. People with access to the target project can read the task's earlier evaluations, builds and logs after the transfer.",
    params(TaskPath),
    request_body = TransferOwnershipRequest,
    responses((status = OK, description = "What the move did not copy", body = TransferSkipped), WebError)
)]
pub async fn post_task_transfer(
    TaskScope {
        project,
        task,
        user,
        api_key,
        db,
        ..
    }: TaskScope<RequiresUnmanaged<can::EditTask>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
    JsonBody(body): JsonBody<TransferOwnershipRequest>,
) -> WebResult<Json<BaseResponse<TransferSkipped>>> {
    if task.source_repository.is_some() {
        return Err(TaskRefusal::TaskCannotMove.into());
    }
    let api_key_ref = api_key.as_ref();

    let new_project = load_project(
        &db,
        Caller::User(&user),
        api_key_ref,
        body.project.clone(),
        ProjectAccess::Require {
            permission: Permission::CreateTask,
            reject_managed: true,
        },
    )
    .await?;

    if new_project.id == project.id {
        return Err(TaskRefusal::AlreadyInProject.into());
    }
    if task.exec_enabled {
        check_secret_use_permission(&db.web_db, &user, api_key_ref, new_project.id).await?;
    }
    if task_uses_git_host_connection_unusable_by_target_project(&db.web_db, &task, &new_project)
        .await?
    {
        return Err(TaskRefusal::TaskUsesGitHostConnectionTargetProjectCannotUse.into());
    }
    let can_edit_products = async |project: ProjectId| {
        let permission = Permission::EditProducts;
        has_permission(&db.web_db, user.id, project, permission, api_key_ref).await
    };
    let permissions = EditProductsPermissions {
        can_edit_products_in_source_project: can_edit_products(project.id).await?,
        can_edit_products_in_target_project: can_edit_products(new_project.id).await?,
    };
    let ctx = state.ci();
    let tx = ctx.db.worker_db.begin().await?;
    let moved =
        move_with_sbom_answers_and_settings(&tx, task, new_project.id, user.id, permissions).await;
    let moved = moved.map_err(|error| match error {
        MoveTaskError::TaskIsRunning => {
            TaskRefusal::TaskCannotMoveProjectWhileRunningEvaluationsOrExecJobs.into()
        }
        MoveTaskError::TaskNotFound => WebError::not_found(Resource::Task),
        MoveTaskError::NotAllowedToEditProducts(missing_in) => {
            let is_target = missing_in == new_project.id;
            let missing_in = if is_target { &new_project } else { &project };
            AccessRefusal::MissingPermissionInProject {
                permission: Permission::EditProducts,
                project: missing_in.name.clone(),
            }
            .into()
        }
        MoveTaskError::ExceedsMaximum(error) => TaskRefusal::MoveExceedsMaximum(error).into(),
        MoveTaskError::Lock(error) => error.into(),
        MoveTaskError::Database(error) => WebError::from_db_err(error, Resource::Task),
    })?;
    let logs = collect_task_move_audit_logs(&tx, &audit, project.id, &moved).await?;
    for log in &logs {
        log.save(&tx).await?;
    }
    tx.commit().await?;
    moved.publish_moved_task_state(&ctx);
    for log in logs {
        log.log_and_emit(&ctx.db.events);
    }

    let copied = moved.copied;
    Ok(ok_json(TransferSkipped {
        conflicting_package_names: copied.conflicting_package_names.into_iter().collect(),
        conflicting_license_ids: copied.conflicting_license_ids,
        reader_conflict_patterns: copied.reader_conflict_patterns,
        missing_file_patterns: copied.missing_file_patterns,
    }))
}

async fn collect_task_move_audit_logs(
    db: &DatabaseTransaction,
    audit: &Audit,
    from: ProjectId,
    moved: &MovedTaskWithCopiedSbom,
) -> WebResult<Vec<AuditLogWithEvents>> {
    let MovedTaskWithCopiedSbom { task, copied, .. } = moved;
    let mut entries = Vec::new();
    if let Some((before, after)) = &copied.manufacturer_before_after {
        let before = manufacturer_response(db, before.clone()).await?;
        let after = manufacturer_response(db, Some(after.clone())).await?;
        let metadata = manufacturer_audit_metadata(&before, &after);
        entries.push((Action::ProjectManufacturerUpdate, metadata));
    }
    let licenses = copied.licenses.iter().map(license_audit_metadata);
    entries.extend(licenses.map(|metadata| (Action::ProjectCustomLicenseCreate, metadata)));
    let readers = copied.readers.iter().map(build_copied_reader_audit_json);
    entries.extend(readers.map(|metadata| (Action::ProjectLockFileParserCreate, metadata)));
    if !copied.answer_group_ids.is_empty() {
        let metadata = serde_json::json!({ "answer_group_ids": copied.answer_group_ids });
        entries.push((Action::SbomAnswerCreate, metadata));
    }
    let both = [from, task.project].map(|project| EventOwner::task(project, task.id));
    let metadata = serde_json::json!({
        "task": task.name,
        "from_project_id": from.to_string(),
        "to_project_id": task.project.to_string(),
    });
    let move_entry = audit.build_entry_for_request_user(Action::TaskMoveToProject, &both, metadata);
    let copies = entries.into_iter().map(|(action, mut metadata)| {
        metadata["task_id"] = task.id.to_string().into();
        metadata["from_project_id"] = from.to_string().into();
        let owner = EventOwner::project(task.project);
        audit.build_entry_for_request_user(action, &[owner], metadata)
    });
    Ok(std::iter::once(move_entry).chain(copies).collect())
}

async fn task_uses_git_host_connection_unusable_by_target_project(
    db: &WebDb,
    task: &MTask,
    target: &MProject,
) -> WebResult<bool> {
    let Some(connection) = task.git_host_connection else {
        return Ok(false);
    };
    let task_with_target_project = MTask {
        project: target.id,
        ..task.clone()
    };
    Ok(
        load_task_project_and_grants_and_check_given_git_host_connection_for_task_repository_access(
            db,
            &task_with_target_project,
            connection,
        )
        .await?
        .is_err(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_check_failed_log_hides_user_name_and_password_from_url_and_error_text() {
        let log_output_temp_file = tempfile::NamedTempFile::new().unwrap();
        let captured_log_format_subscriber = tracing_subscriber::fmt()
            .with_writer(Arc::new(log_output_temp_file.reopen().unwrap()))
            .with_ansi(false)
            .finish();
        let git_error_with_user_name_and_password_in_repository_url = SourceError::GitCommand(
            "failed to fetch 'https://alice:s3cret@git.example.com/o/r': 401".to_owned(),
        );

        tracing::subscriber::with_default(captured_log_format_subscriber, || {
            warn_repository_check_failed_without_username_and_password(
                &git_error_with_user_name_and_password_in_repository_url,
                &"https://alice:s3cret@git.example.com/o/r".parse().unwrap(),
            )
        });

        let captured_log_output_text =
            std::fs::read_to_string(log_output_temp_file.path()).unwrap();
        assert!(
            captured_log_output_text.contains("Repository check failed")
                && !captured_log_output_text.contains("alice")
                && !captured_log_output_text.contains("s3cret"),
            "The warning from the repository check does show the user name or password: {captured_log_output_text}"
        );
    }
}
