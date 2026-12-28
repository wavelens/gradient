/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::gradient_task_sync::{
    SyncStarter, require_sync_permissions, set_created_by_to_starter, sync_repository,
    unsaved_task_with_repository,
};
use super::refusal::ProjectRefusal;
use crate::access::load_membership_with_permissions;
use crate::api_spec::{ProjectPath, ProjectRepositoryPath};
use crate::audit::Audit;
use crate::endpoints::git_host_connections::GitHostConnectionRefusal;
use crate::endpoints::git_host_connections::github_repository_grant::{
    GitHubAppRepositoryGrant, GitHubPushGrantInputs,
};
use crate::endpoints::tasks::error_message_if_caller_can_edit_task;
use crate::endpoints::tasks::management::{parse_task_repository_url, validated_repository};
use crate::endpoints::tasks::repository::{
    choose_git_host_connection_for_new_task, ensure_repository_grant_and_check_connection,
};
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::ok_json;
use crate::permissions::{Permission, mask_grants};
use crate::resource::Resource;
use crate::scope::{Member, ProjectScope, Requires, RequiresUnmanaged, can};
use axum::Json;
pub use gradient_api_types::{
    AddRepositoryRequest, PatchProjectRepositoryGitHostRequest, ProjectTaskRepositorySummary,
    RepositoryTask, SyncOutcome,
};
use gradient_db::project_git_repository::{
    self as repositories, MAX_REPOSITORIES_PER_PROJECT, active_event_connection,
    lock_project_for_update,
};
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use sea_orm::{ConnectionTrait, TransactionTrait};
use std::collections::{HashMap, HashSet};

async fn build_project_task_repository_summaries(
    db: &impl ConnectionTrait,
    entries: Vec<MProjectGitRepository>,
    can_edit_task: bool,
) -> WebResult<Vec<ProjectTaskRepositorySummary>> {
    let ids: Vec<ProjectGitRepositoryId> = entries.iter().map(|entry| entry.id).collect();
    let mut tasks: HashMap<ProjectGitRepositoryId, Vec<RepositoryTask>> = HashMap::new();
    for task in repositories::load_repository_tasks(db, &ids).await? {
        if let Some(repository) = task.source_repository {
            tasks.entry(repository).or_default().push(RepositoryTask {
                name: task.name,
                display_name: task.display_name,
                active: task.active,
            });
        }
    }

    let creators: HashSet<UserId> = entries
        .iter()
        .filter_map(|entry| entry.created_by)
        .collect();
    let usernames: HashMap<UserId, String> =
        gradient_db::users::with_ids(db, &creators.into_iter().collect::<Vec<_>>())
            .await?
            .into_iter()
            .map(|user| (user.id, user.username))
            .collect();
    let connections: HashSet<GitHostConnectionId> = entries
        .iter()
        .filter_map(|entry| entry.git_host_connection)
        .collect();
    let connections: HashMap<GitHostConnectionId, MGitHostConnection> =
        gradient_db::git_host_connections::with_ids(
            db,
            &connections.into_iter().collect::<Vec<_>>(),
        )
        .await?
        .into_iter()
        .map(|connection| (connection.id, connection))
        .collect();

    Ok(entries
        .into_iter()
        .map(|entry| {
            let connection = entry
                .git_host_connection
                .and_then(|connection| connections.get(&connection));
            ProjectTaskRepositorySummary {
                tasks: tasks.remove(&entry.id).unwrap_or_default(),
                git_host_connection_display_name: connection
                    .map(|connection| connection.display_name.clone()),
                sync_on_push: active_event_connection(&entry, connection).is_some(),
                created_by: entry
                    .created_by
                    .and_then(|user| usernames.get(&user).cloned()),
                last_sync_failed: entry.last_sync_error.is_some(),
                last_sync_error: error_message_if_caller_can_edit_task(
                    entry.last_sync_error,
                    can_edit_task,
                ),
                id: entry.id,
                repository: entry.repository,
                git_host_connection: entry.git_host_connection,
                managed: entry.managed,
                created_at: entry.created_at,
                last_applied_commit_hash: entry.last_applied_commit_hash,
                last_failed_commit_hash: entry.last_failed_commit_hash,
                gradient_sync_finished_at: entry.gradient_sync_finished_at,
            }
        })
        .collect())
}

async fn load_project_git_repository(
    db: &impl ConnectionTrait,
    project: ProjectId,
    id: ProjectGitRepositoryId,
) -> WebResult<MProjectGitRepository> {
    repositories::one(db, project, id)
        .await?
        .ok_or_else(|| WebError::not_found(Resource::ProjectGitRepository))
}

async fn load_git_repository_summary(
    db: &impl ConnectionTrait,
    project: ProjectId,
    id: ProjectGitRepositoryId,
) -> WebResult<ProjectTaskRepositorySummary> {
    let entry = load_project_git_repository(db, project, id).await?;
    build_project_task_repository_summaries(db, vec![entry], true)
        .await?
        .pop()
        .ok_or_else(|| WebError::not_found(Resource::ProjectGitRepository))
}

fn refuse_state_repo_change(entry: &MProjectGitRepository) -> WebResult<()> {
    if entry.managed {
        return Err(ProjectRefusal::RepositorySetByStateFile {
            repository: entry.repository.clone(),
        }
        .into());
    }
    Ok(())
}

async fn refuse_repository_add(
    db: &impl ConnectionTrait,
    project: ProjectId,
    repository: &RepositoryUrl,
) -> WebResult<()> {
    let listed = repositories::list(db, project).await?;
    if listed.len() >= MAX_REPOSITORIES_PER_PROJECT {
        return Err(
            ProjectRefusal::ListedRepositoryLimitReached(MAX_REPOSITORIES_PER_PROJECT).into(),
        );
    }
    let prefix = task_name_prefix_from_url(repository);
    let url_key = repository_url_key(&repository.to_string());
    for entry in listed {
        if url_key.is_some() && repository_url_key(&entry.repository) == url_key {
            return Err(ProjectRefusal::RepositoryAlreadyListed {
                repository: entry.repository,
            }
            .into());
        }
        if task_name_prefix_from_url(&parse_task_repository_url(&entry.repository)?) == prefix {
            return Err(ProjectRefusal::DuplicateRepositoryName {
                repository: entry.repository,
                name: prefix.trim_end_matches('-').to_owned(),
            }
            .into());
        }
    }
    Ok(())
}

#[utoipa::path(
    get,
    path = "/projects/{project}/task-repositories",
    operation_id = "listProjectTaskRepositories",
    tag = "projects",
    summary = "List project repositories",
    description = "List the Git repositories that define the project's tasks in gradient.toml. Each entry includes the last applied commit, the result of the last sync and the tasks. Only members who can edit tasks can view the text of sync errors.",
    params(ProjectPath),
    responses((status = OK, description = "Repositories by URL", body = Vec<ProjectTaskRepositorySummary>), WebError)
)]
pub async fn list_project_git_repositories(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        ..
    }: ProjectScope<Member>,
) -> WebResult<Json<BaseResponse<Vec<ProjectTaskRepositorySummary>>>> {
    let can_edit_task =
        load_membership_with_permissions(&db.web_db, user.id, project.id, api_key.as_ref())
            .await?
            .is_some_and(|mask| mask_grants(mask, Permission::EditTask));
    let entries = repositories::list(&db.web_db, project.id).await?;
    Ok(ok_json(
        build_project_task_repository_summaries(&db.web_db, entries, can_edit_task).await?,
    ))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/task-repositories",
    operation_id = "addProjectTaskRepository",
    tag = "projects",
    summary = "Add a project repository",
    description = "Add a Git repository to a project. Gradient can read gradient.toml from the top-level directory of the default branch and create its tasks. Task names start with the repository name. Callers need createTask, editTask and manageTriggers. Subsequent syncs after a push use the permissions of the caller account. A failed first sync doesn't cancel the addition. Find the reason in `last_sync_error`.",
    params(ProjectPath),
    request_body = AddRepositoryRequest,
    responses((status = OK, description = "Repository added", body = ProjectTaskRepositorySummary), WebError)
)]
pub async fn add_project_git_repository(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        ..
    }: ProjectScope<RequiresUnmanaged<can::CreateTask>>,
    audit: Audit,
    JsonBody(body): JsonBody<AddRepositoryRequest>,
) -> WebResult<Json<BaseResponse<ProjectTaskRepositorySummary>>> {
    require_sync_permissions(&db, &user, api_key.as_ref(), project.id).await?;
    let repository = validated_repository(body.repository)?;
    let url = parse_task_repository_url(&repository)?;
    refuse_repository_add(&db.web_db, project.id, &url).await?;
    let (connection, _) = choose_git_host_connection_for_new_task(
        db.web_db.inner(),
        &GitHubPushGrantInputs {
            github: &GitHubAppRepositoryGrant::new(&db.user_supplied_url_http_client, &db.config),
            audit: &audit,
            user: Some(user.id),
        },
        &project,
        &repository,
        body.git_host_connection,
        None,
    )
    .await?;
    let tx = db.web_db.inner().begin().await?;
    lock_project_for_update(&tx, project.id).await?;
    refuse_repository_add(&tx, project.id, &url).await?;
    let entry = repositories::insert(
        &tx,
        project.id,
        &repository,
        connection,
        false,
        Some(user.id),
    )
    .await
    .map_err(|e| WebError::from_db_err(e, Resource::ProjectGitRepository))?;
    tx.commit().await?;
    audit
        .write(
            Action::ProjectTaskRepositoryCreated,
            EventOwner::project(project.id),
            serde_json::json!({
                "repository": entry.repository,
                "git_host_connection": entry.git_host_connection.map(|id| id.to_string()),
            }),
        )
        .await;

    let first_sync = sync_repository(&db, &audit, &entry, SyncStarter::Person).await;
    if let Err(error) = first_sync {
        tracing::debug!(repository = %entry.id, %error, "first sync of a listed repository failed");
    }
    Ok(ok_json(
        load_git_repository_summary(&db.web_db, project.id, entry.id).await?,
    ))
}

#[utoipa::path(
    patch,
    path = "/projects/{project}/task-repositories/{repository}",
    operation_id = "updateProjectTaskRepositoryGitHostConnection",
    tag = "projects",
    summary = "Change the connection of a project repository",
    description = "Change the Git host connection for a repository and sync its tasks. All tasks in gradient.toml use this connection. Send null to disconnect. A push can start a sync only if the connection can receive events.",
    params(ProjectRepositoryPath),
    request_body = PatchProjectRepositoryGitHostRequest,
    responses((status = OK, description = "Connection changed", body = ProjectTaskRepositorySummary), WebError)
)]
pub async fn update_project_git_repository_git_host_connection(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        params,
        ..
    }: ProjectScope<RequiresUnmanaged<can::EditTask>>,
    audit: Audit,
    JsonBody(body): JsonBody<PatchProjectRepositoryGitHostRequest>,
) -> WebResult<Json<BaseResponse<ProjectTaskRepositorySummary>>> {
    require_sync_permissions(&db, &user, api_key.as_ref(), project.id).await?;
    let entry =
        load_project_git_repository(&db.web_db, project.id, params.param("repository")?).await?;
    refuse_state_repo_change(&entry)?;
    let connection = match body.git_host_connection {
        Some(id) => Some(
            ensure_repository_grant_and_check_connection(
                db.web_db.inner(),
                &GitHubPushGrantInputs {
                    github: &GitHubAppRepositoryGrant::new(
                        &db.user_supplied_url_http_client,
                        &db.config,
                    ),
                    audit: &audit,
                    user: Some(user.id),
                },
                &project,
                &unsaved_task_with_repository(&entry),
                id,
            )
            .await?
            .connection()
            .clone(),
        ),
        None => None,
    };
    if !connection.as_ref().is_some_and(|row| row.reports_status) {
        for task in repositories::load_repository_tasks(&db.web_db, &[entry.id]).await? {
            if gradient_db::actions::has_active_open_pr(&db.web_db, task.id).await? {
                return Err(GitHostConnectionRefusal::OpenPullRequestNeedsReportStatus.into());
            }
        }
    }

    let previous = entry.git_host_connection;
    let tx = db.web_db.inner().begin().await?;
    let entry =
        repositories::save_repository_and_update_tasks(&tx, entry.into(), connection.as_ref())
            .await?;
    tx.commit().await?;
    audit
        .write(
            Action::ProjectTaskRepositoryGitHostUpdate,
            EventOwner::project(project.id),
            serde_json::json!({
                "repository": entry.repository,
                "from": previous.map(|id| id.to_string()),
                "to": entry.git_host_connection.map(|id| id.to_string()),
            }),
        )
        .await;

    let sync = sync_repository(&db, &audit, &entry, SyncStarter::Person).await;
    if let Err(error) = sync {
        tracing::debug!(repository = %entry.id, %error, "sync after a connection change failed");
    }
    Ok(ok_json(
        load_git_repository_summary(&db.web_db, project.id, entry.id).await?,
    ))
}

#[utoipa::path(
    delete,
    path = "/projects/{project}/task-repositories/{repository}",
    operation_id = "deleteProjectTaskRepository",
    tag = "projects",
    summary = "Remove a project repository",
    description = "Remove a Git repository from the project. Its tasks and their evaluations remain in the project and members can edit the tasks again.",
    params(ProjectRepositoryPath),
    responses((status = OK, description = "Repository removed", body = bool, content_type = "application/json"), WebError)
)]
pub async fn remove_project_git_repository(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::EditTask>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<bool>>> {
    require_sync_permissions(&db, &user, api_key.as_ref(), project.id).await?;
    let entry =
        load_project_git_repository(&db.web_db, project.id, params.param("repository")?).await?;
    refuse_state_repo_change(&entry)?;
    let deleted = repositories::delete(&db.web_db, project.id, entry.id).await?;
    audit
        .write(
            Action::ProjectTaskRepositoryDelete,
            EventOwner::project(project.id),
            serde_json::json!({ "repository": entry.repository }),
        )
        .await;
    Ok(ok_json(deleted))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/task-repositories/{repository}/sync",
    operation_id = "syncProjectTaskRepository",
    tag = "projects",
    summary = "Sync tasks with gradient.toml",
    description = "Read gradient.toml from the default branch and update tasks. Tasks not present in the file become inactive and evaluations remain unchanged. File errors leave tasks unchanged and appear in the response. Callers need createTask, editTask and manageTriggers permissions. Later push events use the permissions of the caller after deletion or disablement of the account that added the repository, or after loss of these permissions.",
    params(ProjectRepositoryPath),
    responses((status = OK, description = "Tasks match gradient.toml", body = SyncOutcome), WebError)
)]
pub async fn apply_gradient_toml_to_tasks(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::EditTask>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<SyncOutcome>>> {
    require_sync_permissions(&db, &user, api_key.as_ref(), project.id).await?;
    let entry =
        load_project_git_repository(&db.web_db, project.id, params.param("repository")?).await?;
    let entry = set_created_by_to_starter(&db, &audit, entry, user.id).await?;
    Ok(ok_json(
        sync_repository(&db, &audit, &entry, SyncStarter::Person).await?,
    ))
}
