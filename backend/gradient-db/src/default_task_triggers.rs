/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::git_host_connections::can_receive_events;
use chrono::NaiveDateTime;
use gradient_types::triggers::TriggerConfig;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::{ConnectionTrait, DbErr};
use std::collections::HashMap;

pub const DEFAULT_PULL_REQUEST_ACTIONS: [&str; 3] = ["opened", "synchronize", "reopened"];

pub fn default_push_and_pull_request_trigger_suggestions() -> Vec<TriggerConfig> {
    vec![
        TriggerConfig::ReporterPush {
            branches: vec![],
            tags: vec![],
            releases_only: false,
            include_flake_inputs: false,
            path_filter: ChangedFilePathFilter::default(),
        },
        TriggerConfig::ReporterPullRequest {
            branches: vec![],
            actions: DEFAULT_PULL_REQUEST_ACTIONS.map(String::from).to_vec(),
            require_approval: true,
            path_filter: ChangedFilePathFilter::default(),
        },
    ]
}

pub fn default_task_triggers(connection: Option<&MGitHostConnection>) -> Vec<TriggerConfig> {
    if connection.is_some_and(|connection| {
        can_receive_events(connection) && connection.github_installation_id.is_some()
    }) {
        default_push_and_pull_request_trigger_suggestions()
    } else {
        vec![TriggerConfig::Polling {
            interval_secs: 300,
            branch: None,
            path_filter: ChangedFilePathFilter::default(),
        }]
    }
}

fn works_without_webhook(config: &TriggerConfig) -> bool {
    match config {
        TriggerConfig::Polling { .. }
        | TriggerConfig::Time { .. }
        | TriggerConfig::PostRequest { .. } => true,
        TriggerConfig::ReporterPush { .. }
        | TriggerConfig::ReporterPullRequest { .. }
        | TriggerConfig::ReporterPullRequestComment { .. }
        | TriggerConfig::NixChannelPolling { .. } => false,
    }
}

pub async fn replace_default_triggers(
    db: &impl ConnectionTrait,
    connection: Option<&MGitHostConnection>,
    tasks: &[TaskId],
) -> Result<(), DbErr> {
    let polling = default_task_triggers(None);
    let wanted = default_task_triggers(connection);
    let replaced = if wanted == polling {
        default_push_and_pull_request_trigger_suggestions()
    } else {
        polling.clone()
    };
    let mut triggers_by_task: HashMap<TaskId, Vec<MTaskTrigger>> = HashMap::new();
    for trigger in crate::triggers::of_tasks(db, tasks).await? {
        triggers_by_task
            .entry(trigger.task)
            .or_default()
            .push(trigger);
    }
    let now = gradient_types::now();
    for (task, mut triggers) in triggers_by_task {
        triggers.sort_by_key(|trigger| trigger.id);
        let (active, inactive): (Vec<MTaskTrigger>, Vec<MTaskTrigger>) =
            triggers.into_iter().partition(|trigger| trigger.active);
        if are_unedited_defaults(&active, &replaced) {
            for trigger in active {
                let mut deactivated: ATaskTrigger = trigger.into();
                deactivated.active = Set(false);
                deactivated.is_default = Set(false);
                deactivated.updated_at = Set(now);
                crate::triggers::update(db, deactivated).await?;
            }
            for (position, config) in wanted.iter().enumerate() {
                enable_or_insert_trigger(db, task, &inactive, config, position == 0, now).await?;
            }
        } else {
            let mut configs: Vec<TriggerConfig> = active
                .iter()
                .filter_map(|trigger| {
                    TriggerConfig::parse_row(trigger.trigger_type, &trigger.config).ok()
                })
                .collect();
            let stored = configs.len();
            add_polling_trigger_without_webhook(connection, &mut configs);
            for config in &configs[stored..] {
                enable_or_insert_trigger(db, task, &inactive, config, false, now).await?;
            }
        }
    }
    Ok(())
}

pub fn add_polling_trigger_without_webhook(
    connection: Option<&MGitHostConnection>,
    triggers: &mut Vec<TriggerConfig>,
) {
    if connection.is_none_or(|connection| !can_receive_events(connection))
        && triggers_are_webhook_only(triggers)
    {
        triggers.extend(default_task_triggers(None));
    }
}

fn triggers_are_webhook_only(configs: &[TriggerConfig]) -> bool {
    configs.iter().any(|config| {
        config
            .trigger_type()
            .starts_evaluation_from_git_host_webhook()
    }) && !configs.iter().any(works_without_webhook)
}

async fn enable_or_insert_trigger(
    db: &impl ConnectionTrait,
    task: TaskId,
    inactive: &[MTaskTrigger],
    config: &TriggerConfig,
    is_default: bool,
    now: NaiveDateTime,
) -> Result<(), DbErr> {
    let existing = inactive.iter().find(|trigger| {
        trigger.encrypted_secret.is_none()
            && TriggerConfig::parse_row(trigger.trigger_type, &trigger.config)
                .is_ok_and(|stored| &stored == config)
    });
    match existing {
        Some(trigger) => {
            let mut activated: ATaskTrigger = trigger.clone().into();
            activated.active = Set(true);
            activated.is_default = Set(is_default || trigger.is_default);
            activated.updated_at = Set(now);
            crate::triggers::update(db, activated).await?;
        }
        None => {
            let row =
                build_task_trigger_row_from_config_and_flags(task, config, true, is_default, now);
            crate::triggers::insert(db, row).await?;
        }
    }
    Ok(())
}

fn are_unedited_defaults(triggers: &[MTaskTrigger], defaults: &[TriggerConfig]) -> bool {
    triggers.len() == defaults.len()
        && triggers
            .iter()
            .zip(defaults)
            .enumerate()
            .all(|(position, (trigger, default))| {
                trigger.active
                    && trigger.is_default == (position == 0)
                    && trigger.encrypted_secret.is_none()
                    && TriggerConfig::parse_row(trigger.trigger_type, &trigger.config)
                        .is_ok_and(|config| &config == default)
            })
}

pub fn build_task_trigger_row_from_config_and_flags(
    task: TaskId,
    config: &TriggerConfig,
    active: bool,
    is_default: bool,
    now: NaiveDateTime,
) -> MTaskTrigger {
    MTaskTrigger {
        id: TaskTriggerId::now_v7(),
        task,
        trigger_type: config.trigger_type(),
        config: config.to_db_json(),
        active,
        is_default,
        created_at: now,
        updated_at: now,
        ..Default::default()
    }
}
