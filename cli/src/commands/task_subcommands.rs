/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::git_host_connection::{
    print_git_host_connection_line, print_incoming_webhook_delivery_line,
};
use crate::commands::task::{
    FlakeInputCommands, TaskActionCommands, TaskChannelCommands, TaskRepositoryCommands,
    TaskTriggerCommands,
};
use crate::input::{client_from_config, confirm_change, selected_task};
use crate::output::{Color, ExitKind, Output};
use connector::Client;
use connector::api::{
    ActionConfig, ChannelUpdate, CreateActionRequest, CreateFlakeInputOverrideRequest,
    CreateTriggerRequest, FireOutcome, FlakeInputOverrideId, GitHostConnectionSummary,
    TaskActionId, TaskCommitStatusPostAttempt, TaskGitHostChainStepAction, TaskRepositoryResponse,
    TriggerConfig, UpdateActionRequest, UpdateTriggerRequest,
};
use serde::de::DeserializeOwned;

fn parse_json_configuration_from_command_line<T: DeserializeOwned>(config: &str, out: Output) -> T {
    serde_json::from_str(config).unwrap_or_else(|error| {
        out.err(
            ExitKind::Usage,
            format!("Invalid JSON in --config: {error}"),
        )
    })
}

fn find_git_host_connection_by_name_or_uuid<'a>(
    reference: &str,
    repository: &'a TaskRepositoryResponse,
    out: Output,
) -> &'a GitHostConnectionSummary {
    repository
        .available_connections
        .iter()
        .find(|connection| connection.name == reference || connection.id.to_string() == reference)
        .unwrap_or_else(|| {
            out.err(
                ExitKind::Usage,
                format!(
                    "This task has no available connection to the Git host named '{reference}'."
                ),
            )
        })
}

async fn find_task_action_uuid_by_reference(
    client: &Client,
    project: &str,
    task: &str,
    reference: &str,
    out: Output,
) -> String {
    if reference.parse::<TaskActionId>().is_ok() {
        return reference.to_owned();
    }
    let actions = client
        .task_event_actions()
        .list(project, task)
        .await
        .unwrap_or_else(|e| out.fail(e));
    actions
        .into_iter()
        .find(|action| action.name == reference)
        .map(|action| action.id.to_string())
        .unwrap_or_else(|| {
            out.err(
                ExitKind::Usage,
                format!("This task has no action named '{reference}'."),
            )
        })
}

async fn find_override_uuid_by_input_name_or_uuid(
    client: &Client,
    project: &str,
    task: &str,
    reference: &str,
    out: Output,
) -> String {
    if reference.parse::<FlakeInputOverrideId>().is_ok() {
        return reference.to_owned();
    }
    let overrides = client
        .flake_inputs()
        .list(project, task)
        .await
        .unwrap_or_else(|e| out.fail(e));
    overrides
        .into_iter()
        .find(|flake_input| flake_input.input_name == reference)
        .map(|flake_input| flake_input.id.to_string())
        .unwrap_or_else(|| {
            out.err(
                ExitKind::Usage,
                format!(
                    "This task doesn't have an override for a flake input named '{reference}'."
                ),
            )
        })
}

fn print_commit_status_post_attempt_line(out: Output, attempt: &TaskCommitStatusPostAttempt) {
    let result = if attempt.success { "ok" } else { "failed" };
    let status = attempt
        .response_status
        .map_or("-".to_owned(), |status| status.to_string());
    let error = attempt
        .error_message
        .as_deref()
        .map(|error| format!(": {error}"))
        .unwrap_or_default();
    out.human(format!(
        "{:?} {} {result} {status}{error}",
        attempt.delivered_at, attempt.event
    ));
}

fn status_check_fix_action_to_cli_command(
    action: &TaskGitHostChainStepAction,
    repository: &TaskRepositoryResponse,
) -> String {
    let connection = repository
        .git_host_connection
        .as_ref()
        .map_or("<connection>", |connection| connection.name.as_str());
    match action {
        TaskGitHostChainStepAction::EditRepositoryUrl => {
            "gradient task edit --repository <url>".to_owned()
        }
        TaskGitHostChainStepAction::SelectConnection => {
            "gradient task repository set-connection --connection <connection>".to_owned()
        }
        TaskGitHostChainStepAction::CreateConnection {
            git_host_type,
            base_url,
        } => format!(
            "gradient project git-host-connection create --name <name> --host-type {} --base-url {base_url} --access-token <token>",
            git_host_type.as_deref().unwrap_or("<type>")
        ),
        TaskGitHostChainStepAction::InstallGithubApp { account } => format!(
            "An instance admin can install the GitHub App on {account} under Administration -> Git host connections"
        ),
        TaskGitHostChainStepAction::AddAllowedRepositoryHost { host, .. } => format!(
            "gradient project git-host-connection edit {connection} --allowed-repository-hosts <current hosts>,{host}"
        ),
        TaskGitHostChainStepAction::InstallWebhook => {
            "gradient task repository install-webhook".to_owned()
        }
        TaskGitHostChainStepAction::AddWebhookOnHost { webhook_url } => {
            format!("Add the webhook for URL {webhook_url} on the Git host")
        }
        TaskGitHostChainStepAction::ChangeWebhookSecret => {
            format!("gradient project git-host-connection edit {connection} --secret <secret>")
        }
        TaskGitHostChainStepAction::OpenConnectionSharedByTasks { .. } => {
            format!("gradient project git-host-connection tasks {connection}")
        }
        TaskGitHostChainStepAction::AddTrigger { trigger_type } => {
            format!("gradient task trigger create --config '{{\"type\":\"{trigger_type}\"}}'")
        }
        TaskGitHostChainStepAction::TurnOnReportStatus => {
            "gradient task repository set-connection --report-status true".to_owned()
        }
        TaskGitHostChainStepAction::TestStatusReport => {
            "gradient task repository check-commit-status".to_owned()
        }
    }
}

fn print_task_repository_status_check_steps_with_state_and_fix_command(
    repository: &TaskRepositoryResponse,
    out: Output,
) {
    let chain = &repository.chain;
    for (title, step) in [
        ("Repository", &chain.repository),
        ("Connection", &chain.connection),
        ("Incoming Events", &chain.incoming_events),
        ("Commit Status", &chain.commit_status),
    ] {
        out.human(format!("{title}: {}, {}", step.state, step.detail));
        if let Some(action) = &step.action {
            out.human(format!(
                "  Next: {}",
                status_check_fix_action_to_cli_command(action, repository)
            ));
        }
    }
}

fn print_repository(repository: &TaskRepositoryResponse, out: Output) {
    out.human(format!("Repository: {}", repository.repository));
    print_task_repository_status_check_steps_with_state_and_fix_command(repository, out);
    match &repository.git_host_connection {
        Some(connection) => {
            out.human("Connection");
            print_git_host_connection_line(out, connection);
        }
        None => out.human("Connection: none"),
    }
    let state = if repository.report_status {
        "on"
    } else {
        "off"
    };
    out.human(format!("Commit status report: {state}"));
    if let Some(url) = repository
        .git_host_connection
        .as_ref()
        .and_then(|connection| connection.webhook_url.as_ref())
    {
        out.human(format!("Webhook URL: {url}"));
    }
    if let Some(deploy_key) = &repository.deploy_key {
        out.human(format!("Deploy key: {deploy_key}"));
    }
    if let Some(event) = repository.recent_deliveries.first() {
        out.human("Last Webhook event");
        print_incoming_webhook_delivery_line(out, event);
    }
    if !repository.status_posts.is_empty() {
        out.human("Commit Status Posting");
        repository
            .status_posts
            .iter()
            .for_each(|attempt| print_commit_status_post_attempt_line(out, attempt));
    }
    if !repository.available_connections.is_empty() {
        out.human("Available Connections");
        repository
            .available_connections
            .iter()
            .for_each(|connection| print_git_host_connection_line(out, connection));
    }
}

pub async fn handle_task_repository_subcommand(cmd: TaskRepositoryCommands, out: Output) {
    let (project, task) = selected_task(out);
    let client = client_from_config(out);
    let api = client.task_repository();
    let current = || async {
        api.get(&project, &task)
            .await
            .unwrap_or_else(|e| out.fail(e))
    };

    match cmd {
        TaskRepositoryCommands::Show => {
            let repository = current().await;
            out.ok(&repository);
            print_repository(&repository, out);
        }

        TaskRepositoryCommands::SetConnection {
            connection,
            no_connection,
            report_status,
        } => {
            let chosen = match connection {
                Some(reference) => Some(
                    find_git_host_connection_by_name_or_uuid(&reference, &current().await, out).id,
                ),
                None => None,
            };
            let connection_change = if no_connection {
                Some(None)
            } else {
                chosen.as_ref().map(Some)
            };
            let saved = api
                .set_task_repository_git_host_connection_and_commit_status_reporting(
                    &project,
                    &task,
                    connection_change,
                    report_status,
                )
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&saved);
            out.human("Saved the connection to the Git host for this task.");
            print_repository(&saved, out);
        }

        TaskRepositoryCommands::CheckCommitStatus => {
            let attempt = api
                .post_pending_test_commit_status_to_last_evaluated_commit(&project, &task)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&attempt);
            print_commit_status_post_attempt_line(out, &attempt);
        }

        TaskRepositoryCommands::InstallDeployKey => {
            let path = api
                .add_project_ssh_public_key_as_read_only_deploy_key(&project, &task)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&serde_json::json!({"installed": true, "repository": path}));
            out.human(format!("Installed deploy key at {path}."));
        }

        TaskRepositoryCommands::InstallWebhook => {
            let path = api
                .create_repository_webhook(&project, &task)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&serde_json::json!({"installed": true, "repository": path}));
            out.human(format!("Installed the webhook at {path}."));
        }
    }
}

pub async fn run_gradient_task_action_subcommand(cmd: TaskActionCommands, out: Output) {
    let (project, task) = selected_task(out);
    let client = client_from_config(out);
    let actions = client.task_event_actions();

    match cmd {
        TaskActionCommands::List => {
            let list = actions
                .list(&project, &task)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&list);
            if list.is_empty() {
                out.human("No actions.");
            }
            for action in &list {
                let color = if action.active {
                    Color::Plain
                } else {
                    Color::White
                };
                out.human(out.paint(
                    &format!("{}: {} [{}]", action.name, action.id, action.action_type),
                    color,
                ));
            }
        }

        TaskActionCommands::Show { action } => {
            let id =
                find_task_action_uuid_by_reference(&client, &project, &task, &action, out).await;
            let action = actions
                .get(&project, &task, &id)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&action);
            out.human(format!("{} ({})", action.name, action.id));
            out.human(format!("{}, active: {}", action.action_type, action.active));
            out.human(action.events.join(", "));
            out.human(serde_json::to_string_pretty(&action.config).unwrap_or_default());
        }

        TaskActionCommands::Create {
            name,
            config,
            events,
            inactive,
        } => {
            let body = CreateActionRequest {
                name,
                config: parse_json_configuration_from_command_line::<ActionConfig>(&config, out),
                events,
                active: !inactive,
            };
            let created = actions
                .create(&project, &task, &body)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&created);
            out.human("Created action.");
            if let Some(token) = &created.token {
                out.human(format!("Web request token (shown only once): {token}"));
            }
        }

        TaskActionCommands::Edit {
            action,
            name,
            config,
            events,
            active,
        } => {
            if name.is_none() && config.is_none() && events.is_none() && active.is_none() {
                out.err(
                    ExitKind::Usage,
                    "Nothing to change. Specify at least one flag.",
                );
            }
            let id =
                find_task_action_uuid_by_reference(&client, &project, &task, &action, out).await;
            let body = UpdateActionRequest {
                name,
                config: config.map(|config| {
                    parse_json_configuration_from_command_line::<ActionConfig>(&config, out)
                }),
                events,
                active,
            };
            let updated = actions
                .update(&project, &task, &id, &body)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&updated);
            out.human("Updated action.");
        }

        TaskActionCommands::Delete { action, yes } => {
            if !confirm_change(
                &format!("Delete action '{action}' of task '{project}/{task}'?"),
                yes,
                out,
            ) {
                return;
            }
            let id =
                find_task_action_uuid_by_reference(&client, &project, &task, &action, out).await;
            let deleted = actions
                .delete(&project, &task, &id)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&deleted);
            out.human("Removed the action.");
        }

        TaskActionCommands::Deliveries {
            action,
            limit,
            offset,
        } => {
            let id =
                find_task_action_uuid_by_reference(&client, &project, &task, &action, out).await;
            let deliveries = actions
                .list_delivery_history(&project, &task, &id, limit, offset)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&deliveries);
            if deliveries.is_empty() {
                out.human("No deliveries.");
            }
            for delivery in &deliveries {
                let result = delivery
                    .response_status
                    .map(|status| status.to_string())
                    .or_else(|| delivery.error_message.clone())
                    .unwrap_or_default();
                let color = if delivery.success {
                    Color::Green
                } else {
                    Color::Red
                };
                out.human(format!(
                    "{:?} {} {} {}",
                    delivery.delivered_at,
                    delivery.event,
                    out.paint(&result, color),
                    delivery.id
                ));
            }
        }

        TaskActionCommands::Delivery { action, delivery } => {
            let id =
                find_task_action_uuid_by_reference(&client, &project, &task, &action, out).await;
            let delivery = actions
                .get_task_action_delivery_with_bodies(&project, &task, &id, &delivery)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&delivery);
            out.human(format!(
                "{:?} {} {} {}ms",
                delivery.item.delivered_at,
                delivery.item.event,
                delivery
                    .item
                    .response_status
                    .map(|status| status.to_string())
                    .unwrap_or_default(),
                delivery.item.duration_ms
            ));
            if let Some(error) = &delivery.item.error_message {
                out.human(error);
            }
            out.human("");
            out.human(&delivery.request_body);
            if let Some(response) = &delivery.response_body {
                out.human("");
                out.human(response);
            }
        }

        TaskActionCommands::Test { action } => {
            let id =
                find_task_action_uuid_by_reference(&client, &project, &task, &action, out).await;
            let result = actions
                .test(&project, &task, &id)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&result);
            out.human("Action executed.");
        }
    }
}

pub async fn run_flake_input_subcommand(cmd: FlakeInputCommands, out: Output) {
    let (project, task) = selected_task(out);
    let client = client_from_config(out);
    let flake_inputs = client.flake_inputs();
    let print = |flake_input: &connector::api::FlakeInputOverrideOut| {
        out.human(format!(
            "{}: {} ({})",
            flake_input.input_name,
            flake_input.url.as_deref().unwrap_or("-"),
            flake_input.id
        ));
    };

    match cmd {
        FlakeInputCommands::List => {
            let list = flake_inputs
                .list(&project, &task)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&list);
            if list.is_empty() {
                out.human("No flake input overrides.");
            }
            list.iter().for_each(print);
        }

        FlakeInputCommands::Show { input } => {
            let id =
                find_override_uuid_by_input_name_or_uuid(&client, &project, &task, &input, out)
                    .await;
            let flake_input = flake_inputs
                .get(&project, &task, &id)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&flake_input);
            print(&flake_input);
        }

        FlakeInputCommands::Create { input_name, url } => {
            let created = flake_inputs
                .create(
                    &project,
                    &task,
                    &CreateFlakeInputOverrideRequest { input_name, url },
                )
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&created);
            out.human("Created an override for the flake input.");
        }

        FlakeInputCommands::Edit {
            input,
            new_name,
            url,
            clear_url,
        } => {
            if new_name.is_none() && url.is_none() && !clear_url {
                out.err(
                    ExitKind::Usage,
                    "Nothing to change. Specify at least one flag.",
                );
            }
            let id =
                find_override_uuid_by_input_name_or_uuid(&client, &project, &task, &input, out)
                    .await;
            let url = if clear_url {
                Some(None)
            } else {
                url.as_deref().map(Some)
            };
            let updated = flake_inputs
                .update(&project, &task, &id, new_name.as_deref(), url)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&updated);
            out.human("Updated the overrides for flake inputs.");
        }

        FlakeInputCommands::Delete { input, yes } => {
            if !confirm_change(
                &format!(
                    "Delete the override of flake input '{input}' in task '{project}/{task}'?"
                ),
                yes,
                out,
            ) {
                return;
            }
            let id =
                find_override_uuid_by_input_name_or_uuid(&client, &project, &task, &input, out)
                    .await;
            let deleted = flake_inputs
                .delete(&project, &task, &id)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&deleted);
            out.human("Removed the override for flake inputs.");
        }
    }
}

pub async fn run_task_trigger_subcommand(cmd: TaskTriggerCommands, out: Output) {
    let (project, task) = selected_task(out);
    let client = client_from_config(out);
    let tasks = client.tasks();
    let print = |trigger: &connector::api::TriggerOut| {
        let default = if trigger.is_default { " (default)" } else { "" };
        let color = if trigger.active {
            Color::Plain
        } else {
            Color::White
        };
        out.human(out.paint(
            &format!(
                "{}: {} {}{default}",
                trigger.id, trigger.trigger_type, trigger.config
            ),
            color,
        ));
        if let Some(url) = &trigger.post_request_url {
            out.human(format!("URL for POST requests: {url}"));
        }
        if trigger.has_secret {
            out.human("Secret stored.");
        } else if trigger.post_request_url.is_some() {
            out.human("No secret stored. POST requests return 401 before secret creation.");
        }
    };

    match cmd {
        TaskTriggerCommands::List => {
            let list = tasks
                .triggers(&project, &task)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&list);
            if list.is_empty() {
                out.human("There are no triggers.");
            }
            list.iter().for_each(print);
        }

        TaskTriggerCommands::Show { trigger } => {
            let trigger = tasks
                .get_trigger(&project, &task, &trigger)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&trigger);
            print(&trigger);
        }

        TaskTriggerCommands::Create { config, inactive } => {
            let body = CreateTriggerRequest {
                config: parse_json_configuration_from_command_line::<TriggerConfig>(&config, out),
                active: !inactive,
            };
            let created = tasks
                .create_trigger(&project, &task, body)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&created);
            out.human("Created trigger.");
            print(&created);
            print_generated_post_request_trigger_secret_with_warning(out, &created);
        }

        TaskTriggerCommands::Edit {
            trigger,
            config,
            active,
        } => {
            if config.is_none() && active.is_none() {
                out.err(
                    ExitKind::Usage,
                    "Nothing to change. Specify at least one flag.",
                );
            }
            let body = UpdateTriggerRequest {
                config: config.map(|config| {
                    parse_json_configuration_from_command_line::<TriggerConfig>(&config, out)
                }),
                active,
            };
            let updated = tasks
                .update_trigger(&project, &task, &trigger, body)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&updated);
            out.human("Trigger update succeeded.");
            print_generated_post_request_trigger_secret_with_warning(out, &updated);
        }

        TaskTriggerCommands::Delete { trigger, yes } => {
            if !confirm_change(
                &format!("Delete trigger {trigger} of task '{project}/{task}'?"),
                yes,
                out,
            ) {
                return;
            }
            tasks
                .delete_trigger(&project, &task, &trigger)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&serde_json::json!({"deleted": true}));
            out.human("Deleted trigger.");
        }

        TaskTriggerCommands::Test { trigger } => {
            let outcome = tasks
                .test_trigger(&project, &task, &trigger)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&outcome);
            out.human(match outcome {
                FireOutcome::Created { evaluation_id } => {
                    format!("Started evaluation {evaluation_id}.")
                }
                FireOutcome::SkippedSameCommit => {
                    "No evaluation started: the latest commit already has one.".to_owned()
                }
                FireOutcome::SkippedConcurrency => "No evaluation started: another evaluation of the task is active and the concurrency setting is `skip`.".to_owned(),
                FireOutcome::InputUpdateRunning => {
                    "An update of the flake inputs is already active.".to_owned()
                }
                FireOutcome::InputUpdateStarted { evaluation_ids } => {
                    let evaluations: Vec<String> =
                        evaluation_ids.iter().map(ToString::to_string).collect();
                    format!(
                        "Started the update of the flake inputs. Evaluations: {}",
                        evaluations.join(", ")
                    )
                }
            });
        }

        TaskTriggerCommands::Default { trigger } => {
            let trigger = tasks
                .set_default_trigger(&project, &task, &trigger)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&trigger);
            out.human("The trigger is the default.");
        }

        TaskTriggerCommands::RotateTriggerSecret { trigger } => {
            let trigger = tasks
                .replace_trigger_secret(&project, &task, &trigger)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&trigger);
            out.human("Replaced the secret of the trigger.");
            print_generated_post_request_trigger_secret_with_warning(out, &trigger);
        }
    }
}

pub async fn run_task_channel_subcommand(cmd: TaskChannelCommands, out: Output) {
    let (project, task) = selected_task(out);
    let client = client_from_config(out);
    let channel_state = client
        .tasks()
        .channel(&project, &task)
        .await
        .unwrap_or_else(|e| out.fail(e));
    out.ok(&channel_state);
    let print_channel_update = |update: &ChannelUpdate| {
        let line = format!("{}  {}  {}", update.advanced_at, update.commit, update.id);
        match update.tarball_url {
            Some(_) => out.human(line),
            None => out.human(out.paint(&format!("{line}  (tarball removed)"), Color::White)),
        }
    };

    match cmd {
        TaskChannelCommands::Show => {
            out.human(format!("URL: {}", channel_state.url));
            out.human(format!("Channel branch: {}", channel_state.channel_branch));
            match &channel_state.current_update {
                Some(update) => {
                    out.human("Current update:");
                    print_channel_update(update);
                }
                None => out.human("No channel update yet."),
            }
            if let Some(evaluation) = &channel_state.latest_evaluation {
                out.human(format!(
                    "Newest evaluation of the channel branch: {} {} at {} ({})",
                    evaluation.id, evaluation.status, evaluation.commit, evaluation.created_at
                ));
            }
            if let Some(failure) = &channel_state.last_failure {
                out.human(out.paint(
                    &format!(
                        "Last failure to publish an update (attempt {}): {}",
                        failure.attempts, failure.error
                    ),
                    Color::Red,
                ));
                match failure.failed_at {
                    Some(failed_at) => out.human(format!("Gave up at {failed_at}")),
                    None => out.human(format!("Next attempt at {}", failure.next_attempt_at)),
                }
            }
        }

        TaskChannelCommands::History => {
            if channel_state.history.is_empty() {
                out.human("No channel update yet.");
            }
            channel_state.history.iter().for_each(print_channel_update);
        }
    }
}

fn print_generated_post_request_trigger_secret_with_warning(
    out: Output,
    trigger: &connector::api::TriggerOut,
) {
    if let Some(secret) = &trigger.generated_secret {
        out.human(format!("Trigger secret: {secret}"));
        out.human(
            "Store the trigger secret in a safe place. No way to show the secret again. Enter the secret in the system for POST requests.",
        );
    }
}
