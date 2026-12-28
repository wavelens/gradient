/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::error_message_if_caller_can_edit_task;
use super::refusal::TaskRefusal;
use super::repository_status_check::{
    TaskRepositoryStatusCheckInput,
    check_task_repository_readable_git_host_webhook_and_commit_status,
};
use crate::access::load_membership_with_permissions;
use crate::api_spec::TaskPath;
use crate::audit::Audit;
use crate::authorization::ApiKeyContext;
use crate::endpoints::git_host_connections::github_repository_grant::{
    GitHubAppRepositoryGrant, GitHubPushGrantInputs, RepositoryGrantCreationOutcome,
    RepositoryPushPermission, create_repository_grant_from_github_push_access,
    repo_owner_has_github_app_installation,
};
use crate::endpoints::git_host_connections::{
    self as connections, GitHostConnectionRefusal, GitHostConnectionSummary,
    IncomingWebhookDeliveryResponse, repository_fits_connection_with_known_host,
};
use crate::endpoints::git_host_hooks::repo_identity;
use crate::endpoints::tasks::repository_fetch_status_for_task_row_when_caller_can_edit_task;
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::{OptionExt, ok_json};
use crate::permissions::{Permission, mask_grants};
use crate::resource::Resource;
use crate::scope::{Member, RequiresUnmanaged, TaskScope, can};
use axum::Json;
use axum::extract::State;
pub use gradient_api_types::{TaskCommitStatusPostAttempt, TaskRepositoryResponse};
use gradient_ci::task_commit_status_posting::{
    CommitStatusTestSendError, post_success_test_status_and_record_attempt,
};
use gradient_core::ServerState;
use gradient_db::DbContext;
use gradient_db::default_task_triggers::replace_default_triggers;
use gradient_db::deliveries::pending::{can_send_again_row_ids, send_again};
use gradient_db::git_host_connection_repository_grants::{
    GitHostConnectionRepositoryAccessProof, GitHostConnectionRepositoryGrantError,
    check_git_host_connection_task_repository_access_with_grants,
    load_task_project_and_grants_and_check_given_git_host_connection_for_task_repository_access,
};
use gradient_db::git_host_connections::{
    commit_status_attempt_belongs_to_task, list_git_host_connections_available_to_project,
};
use gradient_entity::incoming_webhook_delivery::DeliveryResult;
use gradient_git_host::{GitHostRegistry, WebhookEventKind};
use gradient_sources::format_public_key;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::ids::{PendingDeliveryId, TaskCommitStatusPostAttemptId};
use gradient_types::input::check_repository_url_is_ssh;
use gradient_types::triggers::TriggerType;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::TransactionTrait;
use serde::Deserialize;
use std::sync::Arc;

const STATUS_POST_LIST_LIMIT: u64 = 10;
const RECENT_DELIVERY_LIST_LIMIT: usize = 10;

pub(crate) fn task_commit_status_post_attempt_from_row_with_details_only_for_task_editor(
    row: gradient_entity::task_commit_status_post_attempt::Model,
    can_edit_task: bool,
) -> TaskCommitStatusPostAttempt {
    TaskCommitStatusPostAttempt {
        id: row.id,
        event: row.event,
        success: row.success,
        response_status: row.response_status,
        error_message: error_message_if_caller_can_edit_task(row.error_message, can_edit_task),
        delivered_at: row.delivered_at,
        can_resend: false,
    }
}

async fn load_latest_commit_status_attempts(
    db: &gradient_db::WebDb,
    task: TaskId,
    can_edit_task: bool,
) -> Result<Vec<TaskCommitStatusPostAttempt>, sea_orm::DbErr> {
    let mut attempts: Vec<TaskCommitStatusPostAttempt> =
        gradient_db::git_host_connections::commit_status_post_attempts_of_task(
            db,
            task,
            STATUS_POST_LIST_LIMIT,
        )
        .await?
        .into_iter()
        .map(|row| {
            task_commit_status_post_attempt_from_row_with_details_only_for_task_editor(
                row,
                can_edit_task,
            )
        })
        .collect();
    if can_edit_task {
        let failed: Vec<PendingDeliveryId> = attempts
            .iter()
            .filter(|attempt| !attempt.success)
            .map(|attempt| PendingDeliveryId::new(attempt.id.into_inner()))
            .collect();
        let resendable = can_send_again_row_ids(db, &failed).await?;
        for attempt in &mut attempts {
            attempt.can_resend =
                resendable.contains(&PendingDeliveryId::new(attempt.id.into_inner()));
        }
    }
    Ok(attempts)
}

#[derive(Deserialize, Debug, utoipa::ToSchema)]
pub struct TaskRepositoryConnectionAndCommitStatusPatchRequest {
    /// Omitted fields stay unchanged. Set git_host_connection to JSON null to detach the connection and disable commit status reporting.
    #[serde(
        default,
        deserialize_with = "gradient_api_types::deserialize_optional_field"
    )]
    #[schema(value_type = Option<GitHostConnectionId>)]
    pub git_host_connection: Option<Option<GitHostConnectionId>>,
    #[serde(default)]
    #[schema(required = false, value_type = bool)]
    pub report_status: Option<bool>,
}

async fn recent_incoming_webhook_deliveries_for_task_repository(
    db: &impl sea_orm::ConnectionTrait,
    reader: &connections::GitHostConnectionReaderScope<'_>,
    connection: &MGitHostConnection,
    task_repository: &str,
) -> WebResult<Vec<IncomingWebhookDeliveryResponse>> {
    let task_identity = repo_identity(task_repository);
    let deliveries = connections::deliveries_of_connection(db, reader, connection, false).await?;
    Ok(deliveries
        .into_iter()
        .filter(|d| match (&d.repository, &task_identity) {
            (Some(repository), Some(task)) => repo_identity(repository).as_ref() == Some(task),
            _ => true,
        })
        .take(RECENT_DELIVERY_LIST_LIMIT)
        .collect())
}

async fn missing_trigger_type_for_delivery(
    db: &impl sea_orm::ConnectionTrait,
    task: &MTask,
    connection: Option<&GitHostConnectionSummary>,
    delivery: Option<&IncomingWebhookDeliveryResponse>,
) -> WebResult<Option<TriggerType>> {
    let (Some(connection), Some(delivery)) = (connection, delivery) else {
        return Ok(None);
    };
    if delivery.result != DeliveryResult::NoMatchingTask {
        return Ok(None);
    }
    let Some(provider) = GitHostType::from_path_segment(&connection.git_host_type)
        .and_then(|host| GitHostRegistry::with_builtin().get(host).cloned())
    else {
        return Ok(None);
    };
    let trigger_type = match provider.classify_event(&delivery.event) {
        WebhookEventKind::Push => TriggerType::ReporterPush,
        WebhookEventKind::PullRequest => TriggerType::ReporterPullRequest,
        _ => return Ok(None),
    };
    let has_trigger = gradient_db::triggers::of_task(db, task.id)
        .await?
        .iter()
        .any(|trigger| trigger.active && trigger.trigger_type == trigger_type);
    Ok((!has_trigger).then_some(trigger_type))
}

async fn repository_response(
    db: &DbContext,
    project: &MProject,
    task: &MTask,
    user: &MUser,
    api_key: Option<&ApiKeyContext>,
) -> WebResult<TaskRepositoryResponse> {
    let mask = load_membership_with_permissions(&db.web_db, user.id, project.id, api_key).await?;
    let permitted = |permission| mask.is_some_and(|m| mask_grants(m, permission));
    let can_edit_task = permitted(Permission::EditTask);
    let can_manage_integrations = permitted(Permission::ManageIntegrations);

    let reader = connections::GitHostConnectionReaderScope::new(user, api_key);
    let available_connections = connections::project::available_summaries(
        &db.web_db,
        &reader,
        &connections::SummaryOptions {
            serve_url: &db.config.server.serve_url,
            repository: Some(&task.repository),
        },
        project,
        Some(task),
        can_manage_integrations,
    )
    .await?;
    let git_host_connection = task
        .git_host_connection
        .and_then(|id| available_connections.iter().find(|c| c.id == id).cloned());
    let selected_row = match &git_host_connection {
        Some(selected) => {
            gradient_db::lookup::by_id::<EGitHostConnection, _>(&db.web_db, selected.id).await?
        }
        None => None,
    };
    let (recent_deliveries, connection_has_access_token, total_task_count_for_connection) =
        match &selected_row {
            Some(selected) => (
                recent_incoming_webhook_deliveries_for_task_repository(
                    &db.web_db,
                    &reader,
                    selected,
                    &task.repository,
                )
                .await?,
                selected.access_token.is_some(),
                gradient_db::git_host_connections::task_counts_by_connection_and_project(
                    &db.web_db,
                    &[selected.id],
                )
                .await?
                .into_iter()
                .map(|(_, _, count)| u64::try_from(count).unwrap_or(0))
                .sum(),
            ),
            None => (Vec::new(), false, 0),
        };
    let github_app_has_no_access = match task.source_repository {
        Some(entry) => gradient_db::project_git_repository::one(&db.web_db, project.id, entry)
            .await?
            .is_some_and(|entry| entry.github_app_has_no_access),
        None => false,
    };
    let status_posts =
        load_latest_commit_status_attempts(&db.web_db, task.id, can_edit_task && !task.managed)
            .await?;

    let uses_ssh = check_repository_url_is_ssh(&task.repository);
    let deploy_key =
        uses_ssh.then(|| format_public_key(project.clone(), &db.config.server.serve_url));
    let can_edit = can_edit_task && !task.managed;
    let can_create_connection = can_manage_integrations && !project.managed && !task.managed;
    let fetch = repository_fetch_status_for_task_row_when_caller_can_edit_task(task, can_edit_task);
    let github_app_installed = repo_owner_has_github_app_installation(
        &list_git_host_connections_available_to_project(&db.web_db, project).await?,
        &task.repository,
    );
    let chain = check_task_repository_readable_git_host_webhook_and_commit_status(
        &TaskRepositoryStatusCheckInput {
            repository: &task.repository,
            fetch: fetch.as_ref(),
            connection: git_host_connection.as_ref(),
            connection_has_access_token,
            installation_suspended: selected_row
                .as_ref()
                .is_some_and(|selected| selected.installation_suspended),
            github_app_has_no_access,
            total_task_count_for_connection,
            available_connections: &available_connections,
            report_status: task.report_status,
            newest_delivery: recent_deliveries.first(),
            missing_trigger_type: missing_trigger_type_for_delivery(
                &db.web_db,
                task,
                git_host_connection.as_ref(),
                recent_deliveries.first(),
            )
            .await?,
            newest_status_post: status_posts.first(),
            can_edit_task: can_edit,
            can_manage_integrations,
            can_create_connection,
            github_app_configured: db.config.github_app.is_some(),
            can_install_github_app: can_edit,
            github_app_installed,
        },
    );

    Ok(TaskRepositoryResponse {
        repository: task.repository.clone(),
        uses_ssh,
        deploy_key,
        fetch,
        git_host_connection,
        report_status: task.report_status,
        chain,
        recent_deliveries,
        status_posts,
        available_connections,
        can_edit,
        can_manage_integrations,
        can_create_connection,
    })
}

#[utoipa::path(
    get,
    path = "/tasks/{project}/{task}/repository",
    operation_id = "getTaskRepository",
    tag = "tasks",
    summary = "Get repository connection",
    description = "Show how tasks reach a repository. Include the selected connection to the Git host, reports of commit status, latest webhook events, the last 10 status posts, and selectable connections.",
    params(TaskPath),
    responses((status = OK, description = "Repository connection", body = TaskRepositoryResponse), WebError)
)]
pub async fn get_task_repository(
    TaskScope {
        project,
        task,
        user,
        api_key,
        db,
        ..
    }: TaskScope<Member>,
) -> WebResult<Json<BaseResponse<TaskRepositoryResponse>>> {
    Ok(ok_json(
        repository_response(&db, &project, &task, &user, api_key.as_ref()).await?,
    ))
}

fn refuse_setting_of_repo_task_git_host_connection(task: &MTask) -> WebResult<()> {
    if task.source_repository.is_some() {
        return Err(TaskRefusal::TaskHostOnlyAtRepository {
            repository: task.repository.clone(),
        }
        .into());
    }
    Ok(())
}

pub(crate) async fn check_git_host_connection_fits_task(
    db: &impl sea_orm::ConnectionTrait,
    task: &MTask,
    connection: GitHostConnectionId,
) -> WebResult<GitHostConnectionRepositoryAccessProof> {
    load_task_project_and_grants_and_check_given_git_host_connection_for_task_repository_access(
        db, task, connection,
    )
    .await?
    .map_err(|refusal| {
        GitHostConnectionRefusal::GitHostConnectionCannotActOnTaskRepository {
            id: connection,
            refusal,
        }
        .into()
    })
}

fn check_report_status_is_possible(
    connection: Option<&MGitHostConnection>,
    report_status: bool,
) -> WebResult<()> {
    match connection {
        Some(row) if report_status && !row.reports_status => {
            Err(GitHostConnectionRefusal::ConnectionCannotReportStatus {
                name: row.name.clone(),
            }
            .into())
        }
        None if report_status => Err(GitHostConnectionRefusal::ReportStatusNeedsConnection.into()),
        _ => Ok(()),
    }
}

async fn create_repository_grant(
    db: &(impl sea_orm::ConnectionTrait + TransactionTrait),
    inputs: &GitHubPushGrantInputs<'_, impl RepositoryPushPermission>,
    connection: &MGitHostConnection,
    project: &MProject,
    repository: &str,
) -> WebResult<()> {
    match create_repository_grant_from_github_push_access(
        db, inputs, connection, project, repository,
    )
    .await?
    {
        RepositoryGrantCreationOutcome::GrantExists => Ok(()),
        RepositoryGrantCreationOutcome::GrantNotApplicable => Err(
            GitHostConnectionRefusal::GitHostConnectionCannotActOnTaskRepository {
                id: connection.id,
                refusal:
                    GitHostConnectionRepositoryGrantError::RepositoryGrantMissingForTaskProject,
            }
            .into(),
        ),
        RepositoryGrantCreationOutcome::NoLinkedGithubAccount => {
            Err(GitHostConnectionRefusal::GitHubAccountNotLinked.into())
        }
        RepositoryGrantCreationOutcome::AccountCannotPush(repository) => {
            Err(GitHostConnectionRefusal::CannotPushToRepository {
                repository: format!("{}/{}", repository.owner, repository.name),
            }
            .into())
        }
        RepositoryGrantCreationOutcome::RepositoryNotInInstallation(repository) => {
            Err(GitHostConnectionRefusal::RepositoryNotInInstallation {
                repository: format!("{}/{}", repository.owner, repository.name),
                owner: repository.owner,
            }
            .into())
        }
        RepositoryGrantCreationOutcome::GitHubRequestFailed(error) => {
            Err(GitHostConnectionRefusal::PushAccessCheckUnavailable {
                reason: format!("{error:#}"),
            }
            .into())
        }
    }
}

pub(crate) async fn ensure_repository_grant_and_check_connection(
    db: &(impl sea_orm::ConnectionTrait + TransactionTrait),
    inputs: &GitHubPushGrantInputs<'_, impl RepositoryPushPermission>,
    project: &MProject,
    task: &MTask,
    connection: GitHostConnectionId,
) -> WebResult<GitHostConnectionRepositoryAccessProof> {
    match load_task_project_and_grants_and_check_given_git_host_connection_for_task_repository_access(
        db, task, connection,
    )
    .await?
    {
        Ok(proof) => Ok(proof),
        Err(GitHostConnectionRepositoryGrantError::RepositoryGrantMissingForTaskProject) => {
            let row = gradient_db::lookup::by_id::<EGitHostConnection, _>(db, connection)
                .await?
                .or_not_found(Resource::GitHostConnection)?;
            create_repository_grant(db, inputs, &row, project, &task.repository).await?;
            check_git_host_connection_fits_task(db, task, connection).await
        }
        Err(refusal) => Err(
            GitHostConnectionRefusal::GitHostConnectionCannotActOnTaskRepository {
                id: connection,
                refusal,
            }
            .into(),
        ),
    }
}

async fn find_git_host_connection_for_new_task(
    db: &(impl sea_orm::ConnectionTrait + TransactionTrait),
    inputs: &GitHubPushGrantInputs<'_, impl RepositoryPushPermission>,
    project: &MProject,
    repository: &str,
) -> WebResult<Option<MGitHostConnection>> {
    let fitting: Vec<MGitHostConnection> =
        list_git_host_connections_available_to_project(db, project)
            .await?
            .into_iter()
            .filter(|row| repository_fits_connection_with_known_host(repository, row))
            .collect();
    if fitting.is_empty() {
        return Ok(None);
    }
    let grants =
        gradient_db::git_host_connection_repository_grants::of_project(db, project.id).await?;
    let granted: Vec<&MGitHostConnection> = fitting
        .iter()
        .filter(|row| {
            check_git_host_connection_task_repository_access_with_grants(
                row, project, repository, &grants,
            )
            .is_ok()
        })
        .collect();
    match (granted.as_slice(), fitting.as_slice()) {
        ([only], _) => Ok(Some((*only).clone())),
        ([], [only]) => {
            match create_repository_grant_from_github_push_access(
                db, inputs, only, project, repository,
            )
            .await?
            {
                RepositoryGrantCreationOutcome::GrantExists => Ok(Some(only.clone())),
                RepositoryGrantCreationOutcome::GitHubRequestFailed(error) => {
                    tracing::warn!(
                        connection = %only.id,
                        project = %project.id,
                        error = format!("{error:#}"),
                        "A new task can't get a connection for the GitHub App. Gradient failed to ask GitHub whether the user's GitHub account can push to the repository."
                    );
                    Ok(None)
                }
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

pub(crate) async fn choose_git_host_connection_for_new_task(
    db: &(impl sea_orm::ConnectionTrait + TransactionTrait),
    inputs: &GitHubPushGrantInputs<'_, impl RepositoryPushPermission>,
    project: &MProject,
    repository: &str,
    requested: Option<GitHostConnectionId>,
    report_status: Option<bool>,
) -> WebResult<(Option<GitHostConnectionId>, bool)> {
    let connection = match requested {
        Some(id) => {
            let refused = |refusal: GitHostConnectionRepositoryGrantError| -> WebError {
                GitHostConnectionRefusal::GitHostConnectionCannotActOnTaskRepository { id, refusal }
                    .into()
            };
            let row = gradient_db::lookup::by_id::<EGitHostConnection, _>(db, id)
                .await?
                .ok_or_else(|| refused(GitHostConnectionRepositoryGrantError::NoConnection))?;
            let grants =
                gradient_db::git_host_connection_repository_grants::of_project(db, project.id)
                    .await?;
            match check_git_host_connection_task_repository_access_with_grants(
                &row, project, repository, &grants,
            ) {
                Ok(_) => {}
                Err(
                    GitHostConnectionRepositoryGrantError::RepositoryGrantMissingForTaskProject,
                ) => {
                    create_repository_grant(db, inputs, &row, project, repository).await?;
                }
                Err(refusal) => return Err(refused(refusal)),
            }
            Some(row)
        }
        None => find_git_host_connection_for_new_task(db, inputs, project, repository).await?,
    };
    let report_status =
        report_status.unwrap_or_else(|| connection.as_ref().is_some_and(|row| row.reports_status));
    check_report_status_is_possible(connection.as_ref(), report_status)?;
    Ok((connection.map(|row| row.id), report_status))
}

#[utoipa::path(
    patch,
    path = "/tasks/{project}/{task}/repository",
    operation_id = "saveTaskRepositoryConnection",
    tag = "tasks",
    summary = "Choose git host connection",
    description = "Select a connection to the Git host for the task and turn reporting of commit status on or off. Allow only connections that belong to the project, the owner team, or the instance. Two checks apply in Gradient. The repository host and the connection match. The owner name and the repository name appear in the repository URL. Reports on commit status work only on a connection with reports_status. Gradient can create the missing repository grant for the GitHub App of the instance if the GitHub account linked to the caller can push to the repository.",
    params(TaskPath),
    request_body = TaskRepositoryConnectionAndCommitStatusPatchRequest,
    responses((status = OK, description = "Repository connection", body = TaskRepositoryResponse), WebError)
)]
pub async fn save_task_repository_connection_and_commit_status(
    TaskScope {
        project,
        task,
        user,
        api_key,
        db,
        ..
    }: TaskScope<RequiresUnmanaged<can::EditTask>>,
    audit: Audit,
    JsonBody(body): JsonBody<TaskRepositoryConnectionAndCommitStatusPatchRequest>,
) -> WebResult<Json<BaseResponse<TaskRepositoryResponse>>> {
    if body
        .git_host_connection
        .is_some_and(|sent| sent != task.git_host_connection)
    {
        refuse_setting_of_repo_task_git_host_connection(&task)?;
    }
    let connection = match body.git_host_connection {
        Some(Some(id)) => Some(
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
                &task,
                id,
            )
            .await?
            .connection()
            .clone(),
        ),
        Some(None) => None,
        None => {
            let task_git_host_connection_available_to_project = match task.git_host_connection {
                Some(current) => {
                    list_git_host_connections_available_to_project(&db.web_db, &project)
                        .await?
                        .into_iter()
                        .find(|row| row.id == current)
                }
                None => None,
            };
            match task_git_host_connection_available_to_project {
                Some(row) if body.report_status == Some(true) => Some(
                    check_git_host_connection_fits_task(&db.web_db, &task, row.id)
                        .await?
                        .connection()
                        .clone(),
                ),
                row => row,
            }
        }
    };
    let report_status = body.report_status.unwrap_or_else(|| {
        task.report_status && connection.as_ref().is_some_and(|row| row.reports_status)
    });
    check_report_status_is_possible(connection.as_ref(), report_status)?;
    if !connection.as_ref().is_some_and(|row| row.reports_status)
        && gradient_db::actions::has_active_open_pr(&db.web_db, task.id).await?
    {
        return Err(GitHostConnectionRefusal::OpenPullRequestNeedsReportStatus.into());
    }

    let connection_changed = task.git_host_connection != connection.as_ref().map(|row| row.id);
    let txn = db.web_db.begin().await?;
    let mut active: ATask = task.into();
    active.git_host_connection = Set(connection.as_ref().map(|row| row.id));
    active.report_status = Set(report_status);
    let task = gradient_db::tasks::update(&txn, active).await?;
    if connection_changed {
        replace_default_triggers(&txn, connection.as_ref(), &[task.id]).await?;
    }
    txn.commit().await?;
    audit
        .write(
            Action::TaskRepositorySettingsReplaced,
            EventOwner::task(project.id, task.id),
            serde_json::json!({
                "git_host_connection": task.git_host_connection.map(|id| id.to_string()),
                "report_status": task.report_status,
            }),
        )
        .await;
    Ok(ok_json(
        repository_response(&db, &project, &task, &user, api_key.as_ref()).await?,
    ))
}

#[utoipa::path(
    post,
    path = "/tasks/{project}/{task}/repository/status-test",
    operation_id = "testTaskCommitStatusReport",
    tag = "tasks",
    summary = "Test commit status report",
    description = "Post a successful test status to the commit of the latest task evaluation. Entries in status_posts record this attempt. Return 409 for a task with no connection for status reports or no evaluated commit.",
    params(TaskPath),
    responses((status = OK, description = "Recorded Attempts", body = TaskCommitStatusPostAttempt), WebError)
)]
pub async fn post_successful_test_status_to_head_commit(
    TaskScope { task, .. }: TaskScope<RequiresUnmanaged<can::EditTask>>,
    State(state): State<Arc<ServerState>>,
) -> WebResult<Json<BaseResponse<TaskCommitStatusPostAttempt>>> {
    let attempt = post_success_test_status_and_record_attempt(&state.ci(), &task)
        .await
        .map_err(
            |error| match error.downcast_ref::<CommitStatusTestSendError>() {
                Some(reason) => WebError::from(GitHostConnectionRefusal::StatusTestNotPossible(
                    reason.to_string(),
                )),
                None => WebError::Internal(error),
            },
        )?;
    Ok(ok_json(
        task_commit_status_post_attempt_from_row_with_details_only_for_task_editor(attempt, true),
    ))
}

#[utoipa::path(
    post,
    path = "/tasks/{project}/{task}/repository/status-posts/{attempt_id}/resend",
    operation_id = "resendTaskCommitStatusPost",
    tag = "tasks",
    summary = "Send a failed commit status again",
    description = "Re-queue a failed commit status with a new 24-hour retry window. Send the current state of the check to the Git host. Return 409 if the Git host already received the status, a send is underway, or new statuses wait in the queue.",
    params(TaskPath, ("attempt_id" = TaskCommitStatusPostAttemptId, Path)),
    responses((status = OK, description = "The commit status waits in the queue", body = serde_json::Value), WebError)
)]
pub async fn requeue_failed_status_report(
    TaskScope { task, params, .. }: TaskScope<RequiresUnmanaged<can::EditTask>>,
    State(state): State<Arc<ServerState>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<serde_json::Value>>> {
    let attempt_id: TaskCommitStatusPostAttemptId = params.param("attempt_id")?;
    if !commit_status_attempt_belongs_to_task(&state.web_db, task.id, attempt_id).await? {
        return Err(WebError::not_found(Resource::Delivery));
    }
    if !send_again(
        &state.web_db,
        PendingDeliveryId::new(attempt_id.into_inner()),
    )
    .await?
    {
        return Err(GitHostConnectionRefusal::FailedMessageNotResendable.into());
    }
    audit
        .write(
            Action::TaskUpdate,
            EventOwner::task(task.project, task.id),
            serde_json::json!({ "resent_commit_status_id": attempt_id }),
        )
        .await;
    Ok(ok_json(serde_json::Value::Null))
}
