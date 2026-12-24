/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::DeletedResponse;
use super::refusal::TaskRefusal;
use super::repository::check_git_host_connection_fits_task;
use crate::access::{has_permission, require_permission};
use crate::api_spec::TaskPath;
use crate::audit::Audit;
use crate::authorization::ApiKeyContext;
use crate::endpoints::git_host_connections::GitHostConnectionRefusal;
use crate::endpoints::webhooks::{
    ActionDeliveryItem, DeliveryDetail, DeliveryListItem, set_can_resend,
};
use crate::error::{ErrorCode, WebError, WebResult};
use crate::extractors::JsonBody;
use crate::extractors::Query;
use crate::helpers::{OptionExt, ok_json};
use crate::permissions::Permission;
use crate::resource::Resource;
use crate::scope::{Member, Requires, RequiresUnmanaged, TaskScope, can};
use anyhow::Context;
use axum::Json;
use axum::extract::State;
use chrono::Utc;
pub use gradient_api_types::{
    ActionResponse, CreateActionRequest, CreateActionResponse, UpdateActionRequest,
};
use gradient_ci::actions::encrypt_action_secret;
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_db::deliveries::pending::send_again;
use gradient_types::actions::{ActionConfig, ActionType, is_matrix_room_id};
use gradient_types::events::audit::Action;
use gradient_types::events::{EventOwner, names};
use gradient_types::ids::PendingDeliveryId;
use gradient_types::input::{load_secret_bytes, validate_email};
use gradient_types::*;
use gradient_util::http_base_url::{
    url_origin_without_credentials, urls_differ_in_scheme_host_or_port,
};
use gradient_util::http_validation::{
    DestinationUrlRejectedError, parse_and_check_allowed_outbound_url,
};
use sea_orm::ActiveValue::Set;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

pub(super) const MIN_ACTION_TEST_INTERVAL: Duration = Duration::from_secs(5);
const MAX_MAIL_RECIPIENTS: usize = 50;
const MAX_SUBJECT_TEMPLATE_CHARS: usize = 200;

pub fn router() -> OpenApiRouter<Arc<ServerState>> {
    OpenApiRouter::new()
        .routes(routes!(list_actions, create_action))
        .routes(routes!(read_action, update_action, delete_action))
        .routes(routes!(test_action))
        .routes(routes!(regenerate_token))
        .routes(routes!(list_deliveries))
        .routes(routes!(get_delivery))
        .routes(routes!(requeue_failed_delivery))
}

fn encrypt_secret(config: &RuntimeConfig, plain: &str) -> WebResult<String> {
    let key = load_secret_bytes(&config.secrets.crypt_file).context("load the encryption key")?;
    encrypt_action_secret(plain, key.expose())
        .context("encrypt the action secret")
        .map_err(Into::into)
}

async fn validate_mail_settings(
    db: &WebDb,
    config: &RuntimeConfig,
    project: ProjectId,
    cfg: &ActionConfig,
) -> WebResult<()> {
    let ActionConfig::SendMail {
        recipients,
        subject_template,
    } = cfg
    else {
        return Ok(());
    };
    if recipients.is_empty() {
        return Err(TaskRefusal::NoMailRecipients.into());
    }
    if recipients.len() > MAX_MAIL_RECIPIENTS {
        return Err(TaskRefusal::TooManyMailRecipients {
            maximum: MAX_MAIL_RECIPIENTS,
        }
        .into());
    }
    if subject_template
        .as_ref()
        .is_some_and(|subject| subject.chars().count() > MAX_SUBJECT_TEMPLATE_CHARS)
    {
        return Err(TaskRefusal::SubjectTemplateTooLong {
            maximum: MAX_SUBJECT_TEMPLATE_CHARS,
        }
        .into());
    }

    let addresses: Vec<String> = recipients
        .iter()
        .filter(|recipient| !recipient.starts_with("team:"))
        .cloned()
        .collect();
    if let Some(recipient) = addresses.iter().find(|a| validate_email(a).is_err()) {
        return Err(TaskRefusal::InvalidMailRecipient {
            recipient: recipient.clone(),
        }
        .into());
    }
    let blocked = gradient_db::teams::mail::blocked_mail_recipients(
        db,
        &addresses,
        config
            .email
            .as_ref()
            .map(|email| email.unregistered_recipient_domains.as_slice())
            .unwrap_or_default(),
    )
    .await?;
    if !blocked.is_empty() {
        return Err(TaskRefusal::UnconfirmedRecipientOutsideDomains {
            addresses: blocked.join(", "),
        }
        .into());
    }

    for name in recipients.iter().filter_map(|r| r.strip_prefix("team:")) {
        if !gradient_db::teams::mail::team_reaches_project_users(db, project, name).await? {
            return Err(TaskRefusal::TeamWithoutProjectAccess {
                team: name.to_string(),
            }
            .into());
        }
    }
    Ok(())
}

async fn validate_start_target(db: &WebDb, owner: &MTask, cfg: &ActionConfig) -> WebResult<()> {
    let ActionConfig::StartEvaluation { task } = cfg else {
        return Ok(());
    };
    let target = gradient_db::lookup::by_id::<ETask, _>(db, *task).await?;
    if target.is_none_or(|target| target.project != owner.project) {
        return Err(TaskRefusal::StartTaskInOtherProject.into());
    }
    if gradient_db::actions::starts_evaluation_cycle(db, owner.id, *task).await? {
        return Err(TaskRefusal::StartEvaluationStartsOwnTask.into());
    }
    Ok(())
}

async fn validate_open_pr_git_host_connection(
    db: &WebDb,
    task: &MTask,
    action_type: ActionType,
    active: bool,
) -> WebResult<()> {
    if action_type != ActionType::OpenPr || !active {
        return Ok(());
    }
    let connection = task
        .git_host_connection
        .ok_or(GitHostConnectionRefusal::OpenPullRequestNeedsConnection)?;
    let allowed = check_git_host_connection_fits_task(db, task, connection).await?;
    let connection = allowed.connection();
    if !connection.reports_status {
        return Err(GitHostConnectionRefusal::ConnectionCannotReportStatus {
            name: connection.name.clone(),
        }
        .into());
    }
    Ok(())
}

async fn validate_task_flake_lock_update_action(
    db: &WebDb,
    task: TaskId,
    action: Option<TaskActionId>,
    config: &ActionConfig,
    active: bool,
) -> WebResult<()> {
    if active
        && config.opens_flake_lock_pr()
        && gradient_db::actions::other_flake_lock_action_exists(db, task, action).await?
    {
        return Err(TaskRefusal::TaskAlreadyHasActiveFlakeLockUpdateAction.into());
    }
    Ok(())
}

fn validate_task_action_events_for_type(
    action_type: ActionType,
    events: &[String],
) -> Result<(), TaskRefusal> {
    let fixed_events = action_type == ActionType::OpenPr;
    match (fixed_events, events.is_empty()) {
        (true, false) => Err(TaskRefusal::CustomEventsNotAllowed),
        (false, true) => Err(TaskRefusal::ActionHasNoEvents),
        _ if action_type == ActionType::StartEvaluation
            && events.iter().any(|event| event.starts_with("build.")) =>
        {
            Err(TaskRefusal::EvaluationActionHasNoBuildEvents)
        }
        _ => Ok(()),
    }
}

fn validate_destination(
    cfg: &ActionConfig,
    allowlist: &gradient_util::http_validation::UserUrlDestinationAllowlist,
) -> WebResult<()> {
    let url_error = |e: DestinationUrlRejectedError| TaskRefusal::InvalidWebhookUrl(e.to_string());
    match cfg {
        ActionConfig::SendWebRequest { url, .. } => {
            parse_and_check_allowed_outbound_url(url, allowlist).map_err(url_error)?;
        }
        ActionConfig::SendMatrixMessage {
            homeserver,
            room_id,
            access_token,
        } => {
            parse_and_check_allowed_outbound_url(homeserver, allowlist).map_err(url_error)?;
            if access_token.as_deref().is_some_and(|t| t.trim().is_empty()) {
                return Err(TaskRefusal::EmptyAccessToken.into());
            }

            if !is_matrix_room_id(room_id) {
                return Err(TaskRefusal::InvalidMatrixRoomId.into());
            }
        }
        ActionConfig::SendSlackMessage {
            webhook_url: Some(url),
        } => {
            parse_and_check_allowed_outbound_url(url, allowlist).map_err(url_error)?;
        }
        _ => {}
    }

    Ok(())
}

#[utoipa::path(
    get,
    path = "/",
    operation_id = "listTaskActions",
    tag = "actions",
    summary = "List task actions",
    description = "Callers without the permission `manageActions` can see only the scheme, host and port of the URL for a `send_web_request` action.",
    params(TaskPath),
    responses((status = OK, description = "List of actions", body = Vec<ActionResponse>), WebError)
)]
pub async fn list_actions(
    TaskScope {
        project,
        task: proj,
        user,
        api_key,
        db,
        ..
    }: TaskScope<Member>,
) -> WebResult<Json<BaseResponse<Vec<ActionResponse>>>> {
    let mut rows = gradient_db::actions::of_task(&db.web_db, proj.id).await?;
    remove_url_paths_without_manage_actions(
        &db.web_db,
        user.id,
        project.id,
        api_key.as_ref(),
        &mut rows,
    )
    .await?;

    Ok(ok_json(
        action_rows_to_api_responses_with_newest_delivery(&db.web_db, rows).await?,
    ))
}

async fn remove_url_paths_without_manage_actions(
    db: &WebDb,
    user: UserId,
    project: ProjectId,
    api_key: Option<&ApiKeyContext>,
    rows: &mut [MTaskAction],
) -> WebResult<()> {
    let sends_web_request = |row: &MTaskAction| row.action_type == ActionType::SendWebRequest;
    if !rows.iter().any(sends_web_request)
        || has_permission(db, user, project, Permission::ManageActions, api_key).await?
    {
        return Ok(());
    }
    for row in rows.iter_mut().filter(|row| sends_web_request(row)) {
        if let Some(url) = row.config.get_mut("url") {
            *url = url.as_str().and_then(url_origin_without_credentials).into();
        }
    }
    Ok(())
}

async fn action_rows_to_api_responses_with_newest_delivery(
    db: &WebDb,
    rows: Vec<MTaskAction>,
) -> WebResult<Vec<ActionResponse>> {
    let ids: Vec<TaskActionId> = rows.iter().map(|row| row.id).collect();
    let mut newest = gradient_db::actions::latest_deliveries_by_task_action_ids(db, &ids).await?;
    Ok(rows
        .into_iter()
        .map(|row| ActionResponse {
            last_delivery: newest.remove(&row.id).map(Into::into),
            ..row.into()
        })
        .collect())
}

async fn action_row_to_api_response_with_newest_delivery(
    db: &WebDb,
    row: MTaskAction,
) -> WebResult<Json<BaseResponse<ActionResponse>>> {
    let response = action_rows_to_api_responses_with_newest_delivery(db, vec![row])
        .await?
        .pop()
        .or_not_found(Resource::Action)?;
    Ok(ok_json(response))
}

#[utoipa::path(
    post,
    path = "/",
    operation_id = "createTaskAction",
    tag = "actions",
    summary = "Create task action",
    params(TaskPath),
    request_body = CreateActionRequest,
    responses((status = OK, description = "Action created; token present only for send_web_request", body = CreateActionResponse), WebError)
)]
pub async fn create_action(
    TaskScope {
        project,
        task: proj,
        user,
        api_key,
        ..
    }: TaskScope<RequiresUnmanaged<can::ManageActions>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
    JsonBody(body): JsonBody<CreateActionRequest>,
) -> WebResult<Json<BaseResponse<CreateActionResponse>>> {
    if body.config.action_type() == ActionType::StartEvaluation {
        require_permission(
            &state.web_db,
            &user,
            api_key.as_ref(),
            project.id,
            Permission::TriggerEvaluation,
        )
        .await?;
    }
    if matches!(body.config, ActionConfig::SendMail { .. }) && !state.email.is_enabled() {
        return Err(TaskRefusal::SmtpNotConfigured.into());
    }

    validate_task_action_events_for_type(body.config.action_type(), &body.events)?;
    validate_destination(
        &body.config,
        state.user_supplied_url_http_client.allowlist(),
    )?;
    validate_mail_settings(&state.web_db, &state.config, project.id, &body.config).await?;
    validate_start_target(&state.web_db, &proj, &body.config).await?;
    if matches!(
        body.config,
        ActionConfig::SendMatrixMessage {
            access_token: None,
            ..
        } | ActionConfig::SendSlackMessage { webhook_url: None }
    ) {
        let at = body.config.action_type();
        return Err(TaskRefusal::MissingSecret {
            action_type: at.as_str().to_string(),
            secret_field: at.secret_field().unwrap_or_default().to_string(),
        }
        .into());
    }

    validate_open_pr_git_host_connection(
        &state.web_db,
        &proj,
        body.config.action_type(),
        body.active,
    )
    .await?;
    validate_task_flake_lock_update_action(&state.web_db, proj.id, None, &body.config, body.active)
        .await?;

    let existing = gradient_db::actions::by_name(&state.web_db, proj.id, &body.name).await?;
    if existing.is_some() {
        return Err(TaskRefusal::ActionNameTaken.into());
    }

    let plaintext_token = match &body.config {
        ActionConfig::SendWebRequest { token, .. } => token.clone(),
        _ => None,
    };
    let mut stored_config = body.config.clone();
    if let Some(slot) = stored_config.secret_mut()
        && let Some(plain) = slot.take()
    {
        *slot = Some(encrypt_secret(&state.config, &plain)?);
    }

    let now = Utc::now().naive_utc();
    let action = MTaskAction {
        id: TaskActionId::now_v7(),
        task: proj.id,
        name: body.name,
        action_type: stored_config.action_type(),
        config: serde_json::to_value(&stored_config).context("serialize the action config")?,
        events: serde_json::to_value(&body.events).context("serialize the action events")?,
        active: body.active,
        created_by: Some(user.id),
        created_at: now,
        updated_at: now,
        ..Default::default()
    };

    let m = gradient_db::actions::insert(&state.web_db, action)
        .await
        .map_err(|e| WebError::from_unique_violation(e, TaskRefusal::ActionNameTaken))?;

    record_action_event(&audit, Action::TaskActionCreate, project.id, &m).await;

    Ok(ok_json(CreateActionResponse {
        action: m.into(),
        token: plaintext_token,
    }))
}

#[utoipa::path(
    get,
    path = "/{id}",
    operation_id = "getTaskAction",
    tag = "actions",
    summary = "Get task action",
    description = "Callers without the permission `manageActions` can see only the scheme, host and port of the URL for a `send_web_request` action.",
    params(TaskPath, ("id" = TaskActionId, Path)),
    responses((status = OK, description = "Action (token stripped)", body = ActionResponse), WebError)
)]
pub async fn read_action(
    TaskScope {
        project,
        task: proj,
        user,
        api_key,
        db,
        params,
        ..
    }: TaskScope<Member>,
) -> WebResult<Json<BaseResponse<ActionResponse>>> {
    let id: TaskActionId = params.param("id")?;

    let mut row = gradient_db::actions::by_id_in_task(&db.web_db, proj.id, id)
        .await?
        .or_not_found(Resource::Action)?;
    remove_url_paths_without_manage_actions(
        &db.web_db,
        user.id,
        project.id,
        api_key.as_ref(),
        std::slice::from_mut(&mut row),
    )
    .await?;

    action_row_to_api_response_with_newest_delivery(&db.web_db, row).await
}

#[utoipa::path(
    patch,
    path = "/{id}",
    operation_id = "updateTaskAction",
    tag = "actions",
    summary = "Update task action",
    params(TaskPath, ("id" = TaskActionId, Path)),
    request_body = UpdateActionRequest,
    responses((status = OK, description = "Action updated", body = ActionResponse), WebError)
)]
pub async fn update_action(
    TaskScope {
        project,
        task: proj,
        user,
        api_key,
        params,
        ..
    }: TaskScope<RequiresUnmanaged<can::ManageActions>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
    JsonBody(body): JsonBody<UpdateActionRequest>,
) -> WebResult<Json<BaseResponse<ActionResponse>>> {
    let id: TaskActionId = params.param("id")?;

    let row = gradient_db::actions::by_id_in_task(&state.web_db, proj.id, id)
        .await?
        .or_not_found(Resource::Action)?;

    let existing_type = row.action_type;
    if existing_type == ActionType::StartEvaluation {
        require_permission(
            &state.web_db,
            &user,
            api_key.as_ref(),
            project.id,
            Permission::TriggerEvaluation,
        )
        .await?;
    }

    if let Some(ref new_cfg) = body.config {
        if new_cfg.action_type() != existing_type {
            return Err(TaskRefusal::ActionTypeChange.into());
        }

        validate_destination(new_cfg, state.user_supplied_url_http_client.allowlist())?;
        validate_mail_settings(&state.web_db, &state.config, project.id, new_cfg).await?;
        validate_start_target(&state.web_db, &proj, new_cfg).await?;
    }

    if let Some(ref evs) = body.events {
        validate_task_action_events_for_type(existing_type, evs)?;
    }
    validate_open_pr_git_host_connection(
        &state.web_db,
        &proj,
        existing_type,
        body.active.unwrap_or(row.active),
    )
    .await?;
    let stored: ActionConfig =
        serde_json::from_value(row.config.clone()).context("parse the stored action config")?;
    validate_task_flake_lock_update_action(
        &state.web_db,
        proj.id,
        Some(id),
        body.config.as_ref().unwrap_or(&stored),
        body.active.unwrap_or(row.active),
    )
    .await?;

    let read_at = row.updated_at;
    let mut active: ATaskAction = row.into();

    if let Some(new_cfg) = body.config {
        let mut stored_cfg = new_cfg;
        if let Some(slot) = stored_cfg.secret_mut()
            && let Some(plain) = slot.take()
        {
            *slot = Some(encrypt_secret(&state.config, &plain)?);
        } else {
            if let (
                ActionConfig::SendMatrixMessage {
                    homeserver: stored_homeserver,
                    access_token: Some(_),
                    ..
                },
                ActionConfig::SendMatrixMessage { homeserver, .. },
            ) = (&stored, &stored_cfg)
                && urls_differ_in_scheme_host_or_port(stored_homeserver, homeserver)
            {
                return Err(TaskRefusal::StoredAccessTokenWouldBeSentToNewMatrixHomeserver.into());
            }
            if let (
                ActionConfig::SendWebRequest {
                    url: stored_url,
                    token: Some(_),
                    ..
                },
                ActionConfig::SendWebRequest { url, .. },
            ) = (&stored, &stored_cfg)
                && urls_differ_in_scheme_host_or_port(stored_url, url)
            {
                return Err(TaskRefusal::WebRequestUrlChangedWithoutNewSigningToken.into());
            }
            stored_cfg.keep_secret_from(stored);
        }

        active.config =
            Set(serde_json::to_value(&stored_cfg).context("serialize the action config")?);
    }

    if let Some(name) = body.name {
        active.name = Set(name);
    }
    if let Some(evs) = body.events {
        active.events = Set(serde_json::to_value(&evs).context("serialize the action events")?);
    }
    if let Some(a) = body.active {
        active.active = Set(a);
    }
    active.updated_at = Set(Utc::now().naive_utc());

    let updated = gradient_db::actions::update(&state.web_db, active, read_at)
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::Action))?
        .or_not_found(Resource::Action)?;

    record_action_event(&audit, Action::TaskActionUpdate, project.id, &updated).await;

    action_row_to_api_response_with_newest_delivery(&state.web_db, updated).await
}

async fn record_action_event(audit: &Audit, action: Action, project: ProjectId, row: &MTaskAction) {
    let owner = EventOwner::task(project, row.task);
    let metadata = serde_json::json!({
        "action_id": row.id.to_string(),
        "name": row.name,
        "action_type": row.action_type,
    });
    audit.write(action, owner, metadata).await;
}

async fn record_action_updated_event(
    audit: &Audit,
    project: ProjectId,
    row: &MTaskAction,
    field: &str,
    value: serde_json::Value,
) {
    let owner = EventOwner::task(project, row.task);
    let metadata = serde_json::json!({
        "action_id": row.id.to_string(),
        "name": row.name,
        "action_type": row.action_type,
        (field): value,
    });
    audit.write(Action::TaskActionUpdate, owner, metadata).await;
}

#[utoipa::path(
    delete,
    path = "/{id}",
    operation_id = "deleteTaskAction",
    tag = "actions",
    summary = "Delete task action",
    params(TaskPath, ("id" = TaskActionId, Path)),
    responses((status = OK, description = "Action deleted", body = DeletedResponse), WebError)
)]
pub async fn delete_action(
    TaskScope {
        project,
        task: proj,
        db,
        params,
        ..
    }: TaskScope<RequiresUnmanaged<can::ManageActions>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<DeletedResponse>>> {
    let id: TaskActionId = params.param("id")?;

    let row = gradient_db::actions::by_id_in_task(&db.web_db, proj.id, id)
        .await?
        .or_not_found(Resource::Action)?;

    gradient_db::actions::delete(&db.web_db, row.clone()).await?;

    record_action_event(&audit, Action::TaskActionDelete, project.id, &row).await;

    Ok(ok_json(DeletedResponse::deleted()))
}

#[utoipa::path(
    post,
    path = "/{id}/test",
    operation_id = "testTaskAction",
    tag = "actions",
    summary = "Fire action now (synthetic test)",
    description = "Run an action right now with a synthetic test event and no event matching. Skip the action run for `open_pr` actions. Run a connectivity check against the task repository instead. No changes occur. Git hosts reject pull requests against placeholder commits. All tests go into the delivery history of the action. Store the connectivity check there as event `test.connectivity`. Return 400 for an invalid action configuration. Return 502 for an unreachable receiver or a rejected request. The message can include the reason. A `start_evaluation` action starts a real evaluation. This test needs the `triggerEvaluation` permission and an active action.",
    params(TaskPath, ("id" = TaskActionId, Path)),
    responses((status = OK, description = "Action fired", body = serde_json::Value), WebError)
)]
pub async fn test_action(
    TaskScope {
        task: proj,
        user,
        api_key,
        params,
        ..
    }: TaskScope<Requires<can::ManageActions>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<serde_json::Value>>> {
    let ci = state.ci();
    let id: TaskActionId = params.param("id")?;
    let project: String = params.param("project")?;
    let task: String = params.param("task")?;

    let action = gradient_db::actions::by_id_in_task(&state.web_db, proj.id, id)
        .await?
        .or_not_found(Resource::Action)?;

    let action_type = action.action_type;
    if action_type == ActionType::StartEvaluation {
        require_permission(
            &state.web_db,
            &user,
            api_key.as_ref(),
            proj.project,
            Permission::TriggerEvaluation,
        )
        .await?;
        if !action.active {
            return Err(TaskRefusal::ActionSwitchedOff.into());
        }
    }

    if !gradient_db::actions::record_test_action_fired_if_due(
        &state.web_db,
        action.id,
        gradient_types::now(),
        MIN_ACTION_TEST_INTERVAL,
    )
    .await?
    {
        return Err(TaskRefusal::TestTooSoon.into());
    }

    record_action_updated_event(&audit, proj.project, &action, "test", true.into()).await;

    // Git hosts reject pull requests for the placeholder owner, repository, and commit that synthetic tests use. The open_pr action can only check connectivity.
    if action_type == ActionType::OpenPr {
        gradient_ci::actions::test_git_host_action(&ci, &action, &proj)
            .await
            .map_err(test_failure)?;

        return Ok(ok_json(serde_json::Value::Null));
    }

    let event = action
        .events
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .unwrap_or(names::EVALUATION_COMPLETED)
        .to_string();

    let now = chrono::Utc::now();
    let content = serde_json::json!({
        "synthetic": true,
        "event": event,
        "project": project,
        "task": task,
        "id": "00000000-0000-0000-0000-000000000000",
        "status": "ok",
        "time": now.to_rfc3339(),
        "link": test_fire_link(&ci, proj.id, &project, &task).await?,
        "owner": "gradient-test",
        "repo": task,
        "sha": "0000000000000000000000000000000000000000",
        "context": "gradient/test-fire",
    });

    let envelope = serde_json::json!({
        "event": event,
        "at": now.to_rfc3339(),
        "content": content,
    });
    let status = gradient_ci::actions::execute_action(&ci, action, &event, envelope, None)
        .await
        .map_err(test_failure)?;
    if let Some(status) = status.filter(|s| !(200..300).contains(s)) {
        return Err(WebError::BadGateway(
            ErrorCode::BAD_GATEWAY,
            format!("The receiving server responded with HTTP status {status}."),
        ));
    }

    Ok(ok_json(serde_json::Value::Null))
}

fn test_failure(error: anyhow::Error) -> WebError {
    match error.downcast_ref::<gradient_ci::ActionError>() {
        Some(
            gradient_ci::ActionError::UrlRejected { .. }
            | gradient_ci::ActionError::RepositoryUnparsable { .. }
            | gradient_ci::ActionError::InvalidPullRequestBranchName { .. },
        ) => WebError::BadRequest(ErrorCode::VALIDATION, format!("{error:#}")),
        Some(
            gradient_ci::ActionError::CryptKeyUnreadable { .. }
            | gradient_ci::ActionError::TaskNotFound { .. }
            | gradient_ci::ActionError::InvalidEvaluationId,
        ) => WebError::Internal(error),
        None => {
            tracing::warn!(error = format!("{error:#}"), "Action test failed");
            WebError::BadGateway(
                ErrorCode::BAD_GATEWAY,
                action_test_error_user_reason(&error),
            )
        }
    }
}

fn action_test_error_user_reason(error: &anyhow::Error) -> String {
    let Some(http) = error
        .chain()
        .find_map(|e| e.downcast_ref::<reqwest::Error>())
    else {
        return "The action failed. Check the server logs for details.".to_owned();
    };
    let host = http
        .url()
        .and_then(|url| url.host_str())
        .unwrap_or("the destination");
    if http.is_timeout() {
        format!("{host} didn't respond in time")
    } else if http.is_connect() {
        format!("failed to connect to {host}")
    } else {
        format!("request to {host} failed")
    }
}

async fn test_fire_link(
    ci: &gradient_ci::CiContext,
    task_id: TaskId,
    project: &str,
    task: &str,
) -> WebResult<String> {
    let frontend_url = &ci.db.config.server.frontend_url;
    let latest = gradient_db::evaluations::latest_of_task(&ci.db.web_db, task_id, 1).await?;
    Ok(match latest.first() {
        Some(evaluation) => frontend_page_urls::evaluation(frontend_url, project, evaluation.id),
        None => frontend_page_urls::task(frontend_url, project, task),
    })
}

#[utoipa::path(
    post,
    path = "/{id}/regenerate-token",
    operation_id = "regenerateActionToken",
    tag = "actions",
    summary = "Regenerate send_web_request token",
    description = "Invalidates the current token and returns a new one in plaintext. Only valid for send_web_request actions.",
    params(TaskPath, ("id" = TaskActionId, Path)),
    responses((status = OK, description = "New token (one-time reveal)", body = serde_json::Value), WebError)
)]
pub async fn regenerate_token(
    TaskScope {
        task: proj, params, ..
    }: TaskScope<Requires<can::ManageActions>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<serde_json::Value>>> {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use rand::RngExt as _;
    let id: TaskActionId = params.param("id")?;

    let existing = gradient_db::actions::by_id_in_task(&state.web_db, proj.id, id)
        .await?
        .or_not_found(Resource::Action)?;

    if existing.action_type != ActionType::SendWebRequest {
        return Err(TaskRefusal::TokenRegenerationNotSupported.into());
    }

    let mut raw = [0u8; 32];
    rand::rng().fill(&mut raw);
    let plaintext_token = format!("gat_{}", URL_SAFE_NO_PAD.encode(raw));

    let encrypted = encrypt_secret(&state.config, &plaintext_token)?;

    let mut cfg: ActionConfig = serde_json::from_value(existing.config.clone())
        .context("parse the stored action config")?;
    if let ActionConfig::SendWebRequest { token: t, .. } = &mut cfg {
        *t = Some(encrypted);
    }

    let read_at = existing.updated_at;
    let mut am: ATaskAction = existing.into();
    am.config = Set(cfg.to_db_json());
    am.updated_at = Set(Utc::now().naive_utc());
    let updated = gradient_db::actions::update(&state.web_db, am, read_at)
        .await
        .map_err(|e| WebError::from_db_err(e, Resource::Action))?
        .or_not_found(Resource::Action)?;

    record_action_event(
        &audit,
        Action::TaskActionTokenRegenerated,
        proj.project,
        &updated,
    )
    .await;
    Ok(ok_json(serde_json::json!({ "token": plaintext_token })))
}

#[derive(Deserialize, Debug, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ActionDeliveryListQuery {
    pub limit: Option<u64>,
    pub offset: Option<u64>,
}

#[utoipa::path(
    get,
    path = "/{id}/deliveries",
    operation_id = "listActionDeliveries",
    tag = "actions",
    summary = "List action deliveries",
    params(TaskPath, ("id" = TaskActionId, Path), ActionDeliveryListQuery),
    responses((status = OK, description = "Paginated delivery list", body = Vec<ActionDeliveryItem>), WebError)
)]
pub async fn list_deliveries(
    TaskScope {
        task: proj,
        db,
        params,
        ..
    }: TaskScope<Member>,
    Query(q): Query<ActionDeliveryListQuery>,
) -> WebResult<Json<BaseResponse<Vec<DeliveryListItem<TaskActionDeliveryId>>>>> {
    let id: TaskActionId = params.param("id")?;

    let action = gradient_db::actions::by_id_in_task(&db.web_db, proj.id, id)
        .await?
        .or_not_found(Resource::Action)?;

    let limit = q.limit.unwrap_or(50).min(200);
    let offset = q.offset.unwrap_or(0);

    let rows = gradient_db::actions::deliveries_of(&db.web_db, id, limit, offset).await?;

    let mut deliveries: Vec<DeliveryListItem<TaskActionDeliveryId>> =
        rows.into_iter().map(Into::into).collect();
    set_can_resend(&db.web_db, &mut deliveries, action.active).await?;
    Ok(ok_json(deliveries))
}

#[utoipa::path(
    get,
    path = "/{id}/deliveries/{delivery_id}",
    operation_id = "getActionDelivery",
    tag = "actions",
    summary = "Get action delivery detail",
    params(TaskPath, ("id" = TaskActionId, Path), ("delivery_id" = TaskActionDeliveryId, Path)),
    responses((status = OK, description = "Delivery with request/response bodies", body = DeliveryDetail<TaskActionDeliveryId>), WebError)
)]
pub async fn get_delivery(
    TaskScope {
        task: proj,
        db,
        params,
        ..
    }: TaskScope<Member>,
) -> WebResult<Json<BaseResponse<DeliveryDetail<TaskActionDeliveryId>>>> {
    let action_id: TaskActionId = params.param("id")?;
    let delivery_id: TaskActionDeliveryId = params.param("delivery_id")?;

    let action = gradient_db::actions::by_id_in_task(&db.web_db, proj.id, action_id)
        .await?
        .or_not_found(Resource::Action)?;

    let mut detail: DeliveryDetail<TaskActionDeliveryId> =
        gradient_db::actions::delivery_of(&db.web_db, action_id, delivery_id)
            .await?
            .or_not_found(Resource::Delivery)?
            .into();
    set_can_resend(
        &db.web_db,
        std::slice::from_mut(&mut detail.item),
        action.active,
    )
    .await?;

    Ok(ok_json(detail))
}

#[utoipa::path(
    post,
    path = "/{id}/deliveries/{delivery_id}/resend",
    operation_id = "resendActionDelivery",
    tag = "actions",
    summary = "Send a failed action delivery again",
    description = "Re-queue a failed or pending delivery and start a fresh retry period of 24 hours. Return 409 for deliveries in the delivered or sending state, deliveries already deleted from the queue and inactive actions.",
    params(TaskPath, ("id" = TaskActionId, Path), ("delivery_id" = TaskActionDeliveryId, Path)),
    responses((status = OK, description = "The delivery waits in the queue", body = serde_json::Value), WebError)
)]
pub async fn requeue_failed_delivery(
    TaskScope {
        task: proj, params, ..
    }: TaskScope<Requires<can::ManageActions>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<serde_json::Value>>> {
    let action_id: TaskActionId = params.param("id")?;
    let delivery_id: TaskActionDeliveryId = params.param("delivery_id")?;

    let action = gradient_db::actions::by_id_in_task(&state.web_db, proj.id, action_id)
        .await?
        .or_not_found(Resource::Action)?;
    gradient_db::actions::delivery_of(&state.web_db, action_id, delivery_id)
        .await?
        .or_not_found(Resource::Delivery)?;
    let queue_id = PendingDeliveryId::new(delivery_id.into_inner());
    if !action.active || !send_again(&state.web_db, queue_id).await? {
        return Err(TaskRefusal::FailedMessageNotResendable.into());
    }

    record_action_updated_event(
        &audit,
        proj.project,
        &action,
        "resent_delivery_id",
        delivery_id.to_string().into(),
    )
    .await;
    Ok(ok_json(serde_json::Value::Null))
}

#[cfg(test)]
mod tests {
    use super::test_failure;
    use crate::error::WebError;

    #[test]
    fn an_unknown_failure_hides_its_details() {
        let error = anyhow::anyhow!("open /var/lib/gradient/internal-host.example/key")
            .context("send to the Git host");
        let WebError::BadGateway(_, reason) = test_failure(error) else {
            panic!("an unknown failure reads as a bad gateway");
        };
        assert!(!reason.contains("internal-host"), "{reason}");
    }
}
