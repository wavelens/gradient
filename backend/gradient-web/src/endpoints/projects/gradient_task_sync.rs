/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::refusal::ProjectRefusal;
use super::task_parser::{
    CheckedTaskDefinition, GradientTomlError, MAX_GRADIENT_TOML_BYTES, parse_checked_tasks,
};
use crate::access::require_permission;
use crate::audit::{Audit, RequestInfo};
use crate::authorization::ApiKeyContext;
use crate::endpoints::git_host_hooks::glob_matches;
use crate::endpoints::git_host_hooks::installation::event_repo_matches_task;
use crate::endpoints::tasks::management::{insert_task_with_triggers, parse_task_repository_url};
use crate::endpoints::tasks::repository::check_git_host_connection_fits_task;
use crate::error::{WebError, WebResult};
use anyhow::Context;
pub use gradient_api_types::SyncOutcome;
use gradient_db::default_task_triggers::{
    add_polling_trigger_without_webhook, build_task_trigger_row_from_config_and_flags,
    default_task_triggers,
};
use gradient_db::deliveries::trigger_fire::{
    TriggerFire, enqueue_or_increment_trigger_fire_for_post_request,
};
use gradient_db::git_host_connections::{
    load_connection_with_shared_lock, set_installation_suspended,
};
use gradient_db::lookup::by_id;
use gradient_db::{DbContext, project_git_repository as repositories};
use gradient_git_host::ParsedPushEvent;
use gradient_sources::SourceError;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::input::vec_to_hex;
use gradient_types::permissions::{Permission, mask_grants};
use gradient_types::triggers::{TriggerConfig, TriggerType};
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, TransactionTrait};
use std::collections::HashMap;
use tracing::{error, info};
use uuid::Uuid;

const GRADIENT_CONFIG_FILE_NAME: &str = "gradient.toml";

pub(crate) const SYNC_PERMISSIONS: [Permission; 3] = [
    Permission::CreateTask,
    Permission::EditTask,
    Permission::ManageTriggers,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncStarter {
    Push,
    Person,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SyncError {
    #[error(
        "This project's definition is in the state file. This repository's isn't. Only repositories in the state file can update tasks for this project. Add the repository to `task_repositories` in the state file, or remove it here."
    )]
    UiAddedRepoInManagedProject,
    #[error(
        "The account that added this repository disappeared. Without an account, pushes can't update tasks. A member with the right permissions can run a manual sync. Later pushes then use that member's permissions."
    )]
    AddingAccountDeleted,
    #[error(
        "The account that added this repository is inactive. A push can't update the tasks. A manual sync by a member with the needed permissions makes later pushes use the permissions of that member."
    )]
    AccountInactive,
    #[error(
        "The account that added this repository does not have `{0}` permission on this project. Task updates from a push only use the permissions of this account. Restore the permissions, or start a manual sync so later pushes use the permissions of the signed-in user."
    )]
    AddedByLacksPermission(&'static str),
    #[error("This repository can't use its Git host connection right now: {0}")]
    GitHostNotAllowed(String),
    #[error("Gradient cannot read gradient.toml from the default branch: {0}")]
    GradientTomlReadFailed(String),
    #[error("The default branch has no gradient.toml in the top directory of the repository.")]
    MissingGradientToml,
    #[error(transparent)]
    InvalidConfig(#[from] GradientTomlError),
    #[error(
        "The project already has tasks with these names that don't belong to this repository entry: {0}. Rename or delete those tasks, or rename them in gradient.toml. No tasks changed."
    )]
    ConflictingTaskNames(String),
    #[error(
        "Another sync or a change to this repository entry happened at the same time. This sync changed no task. Start a new sync if the tasks are out of date."
    )]
    SupersededByNewerSync,
    #[error("The sync failed due to a server error. Details are in the server log.")]
    ServerError(#[source] anyhow::Error),
}

impl From<DbErr> for SyncError {
    fn from(error: DbErr) -> Self {
        Self::ServerError(error.into())
    }
}

impl From<WebError> for SyncError {
    fn from(error: WebError) -> Self {
        Self::ServerError(anyhow::anyhow!("{error:?}"))
    }
}

impl From<SyncError> for WebError {
    fn from(error: SyncError) -> Self {
        match error {
            SyncError::ServerError(cause) => Self::Internal(cause),
            refused => ProjectRefusal::GradientSyncFailed {
                reason: refused.to_string(),
            }
            .into(),
        }
    }
}

#[derive(Debug, Default)]
struct TaskDefChanges {
    created: Vec<MTask>,
    updated: Vec<MTask>,
    deactivated: Vec<MTask>,
}

pub(crate) async fn require_sync_permissions(
    db: &DbContext,
    user: &MUser,
    api_key: Option<&ApiKeyContext>,
    project: ProjectId,
) -> WebResult<()> {
    for permission in SYNC_PERMISSIONS {
        require_permission(&db.web_db, user, api_key, project, permission).await?;
    }
    Ok(())
}

pub(crate) async fn start_default_branch_syncs(
    db: &DbContext,
    connection: GitHostConnectionId,
    push: &ParsedPushEvent,
) -> Result<(), DbErr> {
    let is_default_branch = !push.is_tag
        && push
            .default_branch
            .as_ref()
            .is_none_or(|default_branch| *default_branch == push.ref_name);
    if !is_default_branch {
        return Ok(());
    }
    let mut listed =
        repositories::load_repositories_for_host_connection(&db.web_db, connection).await?;
    listed.retain(|entry| event_repo_matches_task(&push.repository_urls, &entry.repository));
    if listed.is_empty() {
        return Ok(());
    }
    let ids: Vec<ProjectGitRepositoryId> = listed.iter().map(|entry| entry.id).collect();
    set_installation_suspended(&db.web_db, connection, false).await?;
    repositories::set_github_app_has_no_access(&db.web_db, &ids, false).await?;
    start_gradient_toml_syncs(db, listed);
    Ok(())
}

pub(crate) fn start_gradient_toml_syncs(db: &DbContext, listed: Vec<MProjectGitRepository>) {
    let db = db.clone();
    db.shutdown.clone().spawn(async move {
        let audit = Audit::new(db.clone(), RequestInfo::default());
        for repository in listed {
            match sync_repository(&db, &audit, &repository, SyncStarter::Push).await {
                Ok(outcome) => info!(repository = %repository.id, commit = %outcome.commit_hash, "Updated the tasks defined in gradient.toml after an event from the Git host."),
                Err(error) => info!(repository = %repository.id, %error, "The event from the Git host didn't update the task defined in gradient.toml."),
            }
        }
    });
}

pub(crate) async fn sync_repository(
    db: &DbContext,
    audit: &Audit,
    repository: &MProjectGitRepository,
    started_by: SyncStarter,
) -> Result<SyncOutcome, SyncError> {
    let sync = repositories::set_latest_sync_id(&db.web_db, repository.id).await?;
    let mut read_commit = None;
    match apply_gradient_config(db, repository, sync, started_by, &mut read_commit).await {
        Ok((commit_hash, changes)) => {
            write_task_change_audit_log(audit, repository, started_by, &commit_hash, &changes)
                .await;
            let names = |tasks: Vec<MTask>| tasks.into_iter().map(|task| task.name).collect();
            Ok(SyncOutcome {
                commit_hash,
                created_tasks: names(changes.created),
                updated_tasks: names(changes.updated),
                deactivated_tasks: names(changes.deactivated),
            })
        }
        Err(failure) => {
            if let SyncError::ServerError(cause) = &failure {
                error!(repository = %repository.id, error = format!("{cause:#}"), "The sync of gradient.toml failed.");
            }
            repositories::store_sync_failure_if_latest(
                &db.web_db,
                repository.id,
                sync,
                read_commit.as_deref(),
                &failure.to_string(),
            )
            .await?;
            Err(failure)
        }
    }
}

async fn apply_gradient_config(
    db: &DbContext,
    repository: &MProjectGitRepository,
    sync: Uuid,
    started_by: SyncStarter,
    read_commit: &mut Option<String>,
) -> Result<(String, TaskDefChanges), SyncError> {
    let project = load_listed_repo_project(&db.web_db, repository).await?;
    if started_by == SyncStarter::Push && !repository.managed {
        check_adder_active_and_permissions(&db.web_db, repository).await?;
    }

    let source = unsaved_task_with_repository(repository);
    if let Some(connection) = repository.git_host_connection {
        check_git_host_connection_fits_task(&db.web_db, &source, connection)
            .await
            .map_err(|refusal| match refusal {
                WebError::Internal(_) | WebError::DataInconsistency(_) => refusal.into(),
                _ => SyncError::GitHostNotAllowed(refusal.public_message()),
            })?;
    }

    let read_failed = |failure: SourceError| {
        info!(repository = %repository.id, error = %failure, "Gradient failed to read gradient.toml.");
        SyncError::GradientTomlReadFailed(failure.short_reason_for_user())
    };
    let file = gradient_sources::read_remote_file_at_head(
        db,
        &source,
        GRADIENT_CONFIG_FILE_NAME,
        MAX_GRADIENT_TOML_BYTES,
    )
    .await
    .map_err(read_failed)?;
    let commit_hash = vec_to_hex(&file.commit);
    *read_commit = Some(commit_hash.clone());
    let contents = file
        .contents
        .map_err(read_failed)?
        .ok_or(SyncError::MissingGradientToml)?;
    let name_prefix =
        task_name_prefix_from_url(&parse_task_repository_url(&repository.repository)?);
    let mut definitions = parse_checked_tasks(&project, &name_prefix, &contents)?;

    let tx = db.web_db.inner().begin().await?;
    let connection = match repository.git_host_connection {
        Some(connection) => load_connection_with_shared_lock(&tx, connection).await?,
        None => None,
    };
    let locked = repositories::lock_repository_if_latest_sync(&tx, repository.id, sync)
        .await?
        .filter(|locked| locked.git_host_connection == repository.git_host_connection)
        .ok_or(SyncError::SupersededByNewerSync)?;
    load_listed_repo_project(&tx, &locked).await?;
    if started_by == SyncStarter::Push && !locked.managed {
        check_adder_active_and_permissions(&tx, &locked).await?;
    }
    let event_connection = repositories::active_event_connection(&locked, connection.as_ref());
    for definition in &mut definitions {
        let triggers = definition
            .triggers
            .get_or_insert_with(|| default_task_triggers(event_connection));
        add_polling_trigger_without_webhook(event_connection, triggers);
    }
    let changes = apply_checked_definitions_to_tasks(
        &tx,
        db,
        &locked,
        connection.as_ref(),
        &file.branch,
        definitions,
    )
    .await?;
    repositories::record_sync_success(&tx, locked, &commit_hash).await?;
    tx.commit().await?;
    Ok((commit_hash, changes))
}

async fn load_listed_repo_project(
    db: &impl ConnectionTrait,
    repository: &MProjectGitRepository,
) -> Result<MProject, SyncError> {
    let project = by_id::<EProject, _>(db, repository.project)
        .await?
        .context("the project of a listed repository is missing")
        .map_err(SyncError::ServerError)?;
    if project.managed && !repository.managed {
        return Err(SyncError::UiAddedRepoInManagedProject);
    }
    Ok(project)
}

async fn check_adder_active_and_permissions(
    db: &impl ConnectionTrait,
    repository: &MProjectGitRepository,
) -> Result<(), SyncError> {
    let user = match repository.created_by {
        Some(user) => by_id::<EUser, _>(db, user).await?,
        None => None,
    }
    .ok_or(SyncError::AddingAccountDeleted)?;
    if !user.active {
        return Err(SyncError::AccountInactive);
    }
    let mask = gradient_db::access::project_permission_mask(db, repository.project, user.id)
        .await?
        .unwrap_or(0);
    match SYNC_PERMISSIONS
        .into_iter()
        .find(|permission| !mask_grants(mask, *permission))
    {
        Some(missing) => Err(SyncError::AddedByLacksPermission(missing.as_wire_name())),
        None => Ok(()),
    }
}

pub(crate) async fn set_created_by_to_starter(
    db: &DbContext,
    audit: &Audit,
    repository: MProjectGitRepository,
    starter: UserId,
) -> Result<MProjectGitRepository, SyncError> {
    if repository.managed {
        return Ok(repository);
    }
    match check_adder_active_and_permissions(&db.web_db, &repository).await {
        Ok(()) => return Ok(repository),
        Err(error @ SyncError::ServerError(_)) => return Err(error),
        Err(_) => {}
    }
    let previous = repository.created_by;
    let mut row: AProjectGitRepository = repository.into();
    row.created_by = Set(Some(starter));
    let repository = repositories::update(&db.web_db, row).await?;
    audit
        .write(
            Action::ProjectTaskRepositoryPushAccountUpdate,
            EventOwner::project(repository.project),
            serde_json::json!({
                "repository": repository.repository,
                "from": previous.map(|user| user.to_string()),
                "to": starter.to_string(),
            }),
        )
        .await;
    Ok(repository)
}

pub(crate) fn unsaved_task_with_repository(repository: &MProjectGitRepository) -> MTask {
    MTask {
        id: TaskId::now_v7(),
        project: repository.project,
        repository: repository.repository.clone(),
        git_host_connection: repository.git_host_connection,
        ..Default::default()
    }
}

async fn apply_checked_definitions_to_tasks(
    tx: &DatabaseTransaction,
    db: &DbContext,
    repository: &MProjectGitRepository,
    connection: Option<&MGitHostConnection>,
    default_branch: &str,
    definitions: Vec<CheckedTaskDefinition>,
) -> Result<TaskDefChanges, SyncError> {
    let mut tasks: HashMap<String, MTask> = gradient_db::tasks::of_project(repository.project)
        .all(tx)
        .await?
        .into_iter()
        .map(|task| (task.name.clone(), task))
        .collect();
    let conflicts: Vec<&str> = definitions
        .iter()
        .filter_map(|definition| tasks.get(&definition.name))
        .filter(|task| task.source_repository != Some(repository.id))
        .map(|task| task.name.as_str())
        .collect();
    if !conflicts.is_empty() {
        return Err(SyncError::ConflictingTaskNames(conflicts.join(", ")));
    }

    let mut changes = TaskDefChanges::default();
    for definition in definitions {
        let wanted_triggers = definition.triggers.clone().unwrap_or_default();
        let Some(task) = tasks.remove(&definition.name) else {
            let name = definition.name.clone();
            let task = insert_task_with_triggers(
                tx,
                make_task_row(db, repository, connection, definition),
                &wanted_triggers,
            )
            .await
            .map_err(|refusal| match refusal {
                WebError::Conflict(..) => SyncError::ConflictingTaskNames(name),
                other => other.into(),
            })?;
            enqueue_default_branch_evaluation(tx, &task, default_branch, false).await?;
            changes.created.push(task);
            continue;
        };
        let triggers_changed = sync_gradient_triggers(tx, task.id, &wanted_triggers).await?;
        let evaluation_inputs_changed = !task.active
            || task.wildcard != definition.wildcard
            || task.only_evaluate != definition.only_evaluate;
        let wanted = fill_task_row(task.clone(), repository, connection, definition);
        let updated = gradient_db::tasks::update_changed(tx, &task, &wanted).await?;
        let row_changed = updated.is_some();
        let task = updated.unwrap_or(task);
        if evaluation_inputs_changed || triggers_changed {
            enqueue_default_branch_evaluation(tx, &task, default_branch, evaluation_inputs_changed)
                .await?;
        }
        if row_changed || triggers_changed {
            changes.updated.push(task);
        }
    }

    let mut removed: Vec<MTask> = tasks
        .into_values()
        .filter(|task| task.source_repository == Some(repository.id) && task.active)
        .collect();
    removed.sort_by(|a, b| a.name.cmp(&b.name));
    for task in removed {
        let mut row: ATask = task.into();
        row.active = Set(false);
        changes
            .deactivated
            .push(gradient_db::tasks::update(tx, row).await?);
    }
    Ok(changes)
}

fn make_task_row(
    db: &DbContext,
    repository: &MProjectGitRepository,
    connection: Option<&MGitHostConnection>,
    definition: CheckedTaskDefinition,
) -> MTask {
    let task = MTask {
        id: TaskId::now_v7(),
        project: repository.project,
        source_repository: Some(repository.id),
        name: definition.name.clone(),
        last_check_at: *NULL_TIME,
        created_by: repository.created_by,
        created_at: gradient_types::now(),
        keep_evaluations: db.config.eval.default_keep_evaluations(),
        retry_failed_builds: true,
        sign_outputs: true,
        ..Default::default()
    };
    fill_task_row(task, repository, connection, definition)
}

fn fill_task_row(
    task: MTask,
    repository: &MProjectGitRepository,
    connection: Option<&MGitHostConnection>,
    definition: CheckedTaskDefinition,
) -> MTask {
    let report_status = if task.git_host_connection == repository.git_host_connection {
        task.report_status
    } else {
        connection.is_some_and(|connection| connection.reports_status)
    };
    MTask {
        active: true,
        repository: repository.repository.clone(),
        display_name: definition.display_name,
        description: definition.description,
        wildcard: definition.wildcard,
        concurrency: definition.concurrency,
        only_evaluate: definition.only_evaluate,
        may_skip_attributes: definition.may_skip_attributes,
        auto_learn_skip_rules: definition.auto_learn_skip_rules,
        skip_path_rules: definition.skip_path_rules,
        git_host_connection: repository.git_host_connection,
        report_status,
        ..task
    }
}

async fn sync_gradient_triggers(
    tx: &DatabaseTransaction,
    task: TaskId,
    wanted: &[TriggerConfig],
) -> Result<bool, DbErr> {
    let mut stored: Vec<MTaskTrigger> = gradient_db::triggers::of_task(tx, task)
        .await?
        .into_iter()
        .filter(|trigger| trigger.trigger_type != TriggerType::PostRequest)
        .collect();
    stored.sort_by_key(|trigger| trigger.id);
    let mut kept = Vec::with_capacity(wanted.len());
    for config in wanted {
        let position = stored.iter().position(|trigger| {
            TriggerConfig::parse_row(trigger.trigger_type, &trigger.config)
                .is_ok_and(|stored| stored == *config)
        });
        kept.push(position.map(|position| stored.remove(position)));
    }

    let mut changed = !stored.is_empty();
    for unwanted in stored {
        gradient_db::triggers::delete(tx, unwanted).await?;
    }
    let now = gradient_types::now();
    let mut first = None;
    for (config, trigger) in wanted.iter().zip(kept) {
        let trigger = match trigger {
            Some(trigger) if trigger.active => trigger,
            Some(trigger) => {
                changed = true;
                let mut row: ATaskTrigger = trigger.into();
                row.active = Set(true);
                row.updated_at = Set(now);
                gradient_db::triggers::update(tx, row).await?
            }
            None => {
                changed = true;
                let row =
                    build_task_trigger_row_from_config_and_flags(task, config, true, false, now);
                gradient_db::triggers::insert(tx, row).await?
            }
        };
        first.get_or_insert(trigger);
    }
    if let Some(first) = first.filter(|trigger| !trigger.is_default) {
        gradient_db::triggers::make_default(tx, first).await?;
    }
    Ok(changed)
}

fn pick_default_branch_trigger(
    triggers: Vec<MTaskTrigger>,
    default_branch: &str,
) -> Option<MTaskTrigger> {
    triggers.into_iter().find(|trigger| {
        trigger.active
            && match TriggerConfig::parse_row(trigger.trigger_type, &trigger.config) {
                Ok(TriggerConfig::Polling { branch, .. }) => branch
                    .filter(|branch| !branch.is_empty())
                    .is_none_or(|branch| branch == default_branch),
                Ok(TriggerConfig::ReporterPush {
                    branches,
                    releases_only: false,
                    ..
                }) => glob_matches(&branches, default_branch),
                _ => false,
            }
    })
}

async fn enqueue_default_branch_evaluation(
    tx: &DatabaseTransaction,
    task: &MTask,
    default_branch: &str,
    force_evaluation: bool,
) -> Result<(), DbErr> {
    let triggers = gradient_db::triggers::of_task(tx, task.id).await?;
    let Some(trigger) = pick_default_branch_trigger(triggers, default_branch) else {
        return Ok(());
    };
    if force_evaluation {
        let mut row: ATask = task.clone().into();
        row.force_evaluation = Set(true);
        gradient_db::tasks::update(tx, row).await?;
    }
    enqueue_or_increment_trigger_fire_for_post_request(
        tx,
        &TriggerFire {
            trigger: trigger.id,
            last_fired_at: trigger.last_fired_at,
            requires_force_evaluation: force_evaluation,
        },
    )
    .await
}

async fn write_task_change_audit_log(
    audit: &Audit,
    repository: &MProjectGitRepository,
    started_by: SyncStarter,
    commit_hash: &str,
    changes: &TaskDefChanges,
) {
    let groups = [
        (Action::TaskCreate, &changes.created),
        (Action::TaskUpdate, &changes.updated),
        (Action::TaskActiveFlagChanged, &changes.deactivated),
    ];
    for (action, tasks) in groups {
        for task in tasks {
            let owner = EventOwner::task(task.project, task.id);
            let details = serde_json::json!({
                "task_id": task.id.to_string(),
                "name": task.name,
                "active": task.active,
                "gradient_toml_repository": repository.repository,
                "gradient_toml_commit": commit_hash,
                "started_by_push": started_by == SyncStarter::Push,
            });
            match started_by {
                SyncStarter::Person => audit.write(action, owner, details).await,
                SyncStarter::Push => {
                    audit
                        .write_as(repository.created_by, action, owner, details)
                        .await;
                }
            }
        }
    }
}
