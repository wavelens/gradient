/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::builds::BuildClass;
use crate::commands::delete_with_published_sboms::delete_with_published_sboms;
use crate::commands::git_host_connection::resolve_git_host_connection_available_to_project;
use crate::commands::mcp_command_run_decisions::{
    McpToolCommandPermission::McpToolMayRunCommand, NOT_AVAILABLE_BECAUSE_COMMAND_USES_LOCAL_FILES,
    UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES,
};
use crate::commands::{completion, task_subcommands};
use crate::config::*;
use crate::input::{
    CommandLineFormField, client_from_config, confirm_change, handle_input, selected_project,
    selected_task,
};
use crate::output::{Color, ExitKind, Output};
use clap::{Args, Subcommand};
use clap_complete::engine::ArgValueCompleter;
use connector::Client;
use connector::api::{
    ChangedFilePathFilter, DEFAULT_NIX_CHANNEL_POLLING_INTERVAL_SECS, DuplicateTaskRequest,
    EvaluationStatus, MakeTaskRequest, PatchTaskRequest, TaskDisplayName, TaskKind, TaskName,
    TriggerConfig, default_pr_actions, default_require_approval,
};

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskKindChoice {
    Build,
    Channel,
}

impl From<TaskKindChoice> for TaskKind {
    fn from(choice: TaskKindChoice) -> Self {
        match choice {
            TaskKindChoice::Build => TaskKind::BuildOnly,
            TaskKindChoice::Channel => TaskKind::BuildAndPublishChannel,
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Select the task later commands act on, within the selected project
    #[command(add = NOT_AVAILABLE_BECAUSE_COMMAND_USES_LOCAL_FILES)]
    Select {
        /// Task name
        #[arg(add = ArgValueCompleter::new(completion::complete_tasks))]
        task: String,
    },
    /// Show the selected task with its last evaluation and builds
    #[command(add = McpToolMayRunCommand)]
    Show,
    /// Stream the logs of the selected task's last evaluation
    #[command(add = McpToolMayRunCommand)]
    Log,
    /// Create a task in the selected project with missing fields opened in $EDITOR, then select it unless `--json` is set
    #[command(add = McpToolMayRunCommand)]
    Create {
        /// Name
        #[arg(short, long)]
        name: Option<String>,
        /// Display name
        #[arg(short, long)]
        display_name: Option<String>,
        /// Description
        #[arg(short = 'c', long)]
        description: Option<String>,
        /// Git repository URL
        #[arg(short, long)]
        repository: Option<String>,
        /// Flake attribute wildcard to evaluate
        #[arg(short = 'w', long)]
        wildcard: Option<String>,
        /// Connection name or UUID of `gradient project git-host-connection list`. Omit this flag so the server can select the connection when exactly one connection can match the repository. Team connections and instance connections apply only to a task in a project with a repository grant for that connection and for the task's repository. Team admins create grants for team connections. Superusers create grants for instance connections. Project connections need no grant. Team and instance connections without a grant do not take part in automatic selection.
        #[arg(long)]
        git_host_connection: Option<String>,
        /// Post commit status for task evaluations: true or false. Default: on if the connection can report status.
        #[arg(long)]
        report_status: Option<bool>,
        /// Sign the build outputs of this task with the cache key: true or false. Turn off for tasks that build untrusted code, such as pull requests from forks. Default: true
        #[arg(long)]
        sign_outputs: Option<bool>,
        /// Learn from past builds when pull requests can skip these attributes. Comma-separated wildcard patterns. Default: none
        #[arg(long, value_delimiter = ',', value_name = "PATTERNS")]
        auto_learn_wildcards: Option<Vec<String>>,
        /// Start the Rust build for this task from the compiler files of previous builds. Values: true or false. A failed build reruns without these files. Default: false
        #[arg(long)]
        enable_compile_cache: Option<bool>,
        /// Task kind: `build` for build only. `channel` for publishing commits of `--channel-branch` as a Nix channel. Default: build
        #[arg(long, value_enum)]
        kind: Option<TaskKindChoice>,
        /// The branch of evaluated commits that a task of type `channel` publishes. Required together with `--kind channel`.
        #[arg(long, value_name = "BRANCH")]
        channel_branch: Option<String>,
        #[command(flatten)]
        task_create_trigger_flags: TaskCreateTriggerFlags,
    },
    /// Copy the selected task and its settings, triggers, and actions to a new task for another branch.
    #[command(add = McpToolMayRunCommand)]
    Duplicate {
        /// New task name
        #[arg(short, long)]
        name: String,
        /// Display name for the new task
        #[arg(short, long)]
        display_name: String,
        /// Branch for each trigger of the new task
        #[arg(short, long)]
        branch: String,
    },
    /// List the tasks of the selected project
    #[command(add = McpToolMayRunCommand)]
    List,
    /// Edit the selected task
    #[command(add = McpToolMayRunCommand)]
    Edit {
        /// New name
        #[arg(short, long)]
        new_name: Option<String>,
        /// New display name
        #[arg(short, long)]
        display_name: Option<String>,
        /// New description
        #[arg(short = 'c', long)]
        description: Option<String>,
        /// New Git repository URL
        #[arg(short, long)]
        repository: Option<String>,
        /// New flake attribute wildcard
        #[arg(short = 'w', long)]
        wildcard: Option<String>,
        /// Tasks of the new kind `build` only build. Tasks of the new kind `channel` also publish commits of `--channel-branch` as a Nix channel. Switches to `build` delete the channel branch.
        #[arg(long, value_enum)]
        kind: Option<TaskKindChoice>,
        /// New branch for the evaluated commit that a task of type `channel` can publish.
        #[arg(long, value_name = "BRANCH")]
        channel_branch: Option<String>,
        /// Sign the build outputs of this task with the cache key: true or false. Turn off for tasks that build untrusted code, such as pull requests from forks.
        #[arg(long)]
        sign_outputs: Option<bool>,
        /// Learn from past builds when pull requests can skip these attributes. Comma-separated wildcard patterns replace the current list. Use an empty value to clear the list.
        #[arg(long, value_delimiter = ',', value_name = "PATTERNS")]
        auto_learn_wildcards: Option<Vec<String>>,
        /// Start the Rust build for this task from the compiler files of previous builds. Values: true or false. A failed build reruns without these files.
        #[arg(long)]
        enable_compile_cache: Option<bool>,
    },
    /// Delete the selected task
    #[command(add = McpToolMayRunCommand)]
    Delete {
        /// Delete without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
        /// Also delete the published SBOMs of the task
        #[arg(long)]
        delete_published_sboms: bool,
    },
    /// Start an evaluation of the selected task
    #[command(add = McpToolMayRunCommand)]
    Evaluate,
    /// Move the selected task to another project.
    #[command(add = McpToolMayRunCommand)]
    Transfer {
        /// Name of the target project
        #[arg(add = ArgValueCompleter::new(completion::complete_projects))]
        project: String,
    },
    /// Manage the connection to the Git repository for the selected task.
    Repository {
        #[command(subcommand)]
        cmd: TaskRepositoryCommands,
    },
    /// Manage actions that run on events of the selected task.
    Action {
        #[command(subcommand)]
        cmd: TaskActionCommands,
    },
    /// Manage flake input overrides for the selected task
    FlakeInput {
        #[command(subcommand)]
        cmd: FlakeInputCommands,
    },
    /// Manage the triggers that start an evaluation of the selected task.
    Trigger {
        #[command(subcommand)]
        cmd: TaskTriggerCommands,
    },
    /// Show the Nix channel the selected task publishes.
    Channel {
        #[command(subcommand)]
        cmd: TaskChannelCommands,
    },
}

#[derive(Subcommand, Debug)]
pub enum TaskChannelCommands {
    /// Show the channel URL, the current update, the newest evaluation of the channel branch and the last failure to publish an update.
    #[command(add = McpToolMayRunCommand)]
    Show,
    /// List the updates of the channel, newest first.
    #[command(add = McpToolMayRunCommand)]
    History,
}

#[derive(Subcommand, Debug)]
pub enum TaskRepositoryCommands {
    /// Show the repository for the selected task, the connection to the Git host, commit status reports, and the latest webhook events.
    #[command(add = McpToolMayRunCommand)]
    Show,
    /// Select the connection to the Git host for the selected task and turn commit status reports on or off. Flags not specified keep current values.
    #[command(group(clap::ArgGroup::new("change").required(true).multiple(true).args(["connection", "no_connection", "report_status"])))]
    #[command(add = McpToolMayRunCommand)]
    SetConnection {
        /// Connection name or UUID from the connections available in `gradient task repository show`
        #[arg(long, conflicts_with = "no_connection")]
        connection: Option<String>,
        /// Remove the connection between the task and the Git host. Commit status reports stop.
        #[arg(long)]
        no_connection: bool,
        /// Post commit status for task evaluation: true or false
        #[arg(long)]
        report_status: Option<bool>,
    },
    /// Post a successful test commit status to the commit of the latest evaluation.
    #[command(add = McpToolMayRunCommand)]
    CheckCommitStatus,
    /// Add the SSH key of the project as a read-only deploy key to the repository on the Git host
    #[command(add = McpToolMayRunCommand)]
    InstallDeployKey,
    /// Create a webhook on the Git host to send repository events to Gradient.
    #[command(add = McpToolMayRunCommand)]
    InstallWebhook,
}

#[derive(Subcommand, Debug)]
pub enum TaskActionCommands {
    /// List the actions for the selected task.
    #[command(add = McpToolMayRunCommand)]
    List,
    /// Show Action
    #[command(add = McpToolMayRunCommand)]
    Show {
        /// Action name or UUID
        action: String,
    },
    /// Create an action. The output can only show the `send_web_request` action token, once.
    #[command(add = UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES)]
    Create {
        /// Action Name
        #[arg(short, long)]
        name: String,
        /// Action config is JSON with a `type` field. The JSON `{"type":"send_mail","recipients":["ops@example.com"]}` is an example.
        #[arg(short, long)]
        config: String,
        /// Comma-separated events that trigger the action (e.g. evaluation.completed)
        #[arg(short, long, value_delimiter = ',')]
        events: Vec<String>,
        /// Create an action as inactive
        #[arg(long)]
        inactive: bool,
    },
    /// Change the action. Flags not specified keep their current values.
    #[command(add = McpToolMayRunCommand)]
    Edit {
        /// Action name or UUID
        action: String,
        /// Action Name
        #[arg(short, long)]
        name: Option<String>,
        /// Action config is JSON with a `type` field. The JSON `{"type":"send_mail","recipients":["ops@example.com"]}` is an example.
        #[arg(short, long)]
        config: Option<String>,
        /// Comma-separated events that trigger the action (e.g. evaluation.completed)
        #[arg(short, long, value_delimiter = ',')]
        events: Option<Vec<String>>,
        /// Switch an action on or off: true or false.
        #[arg(long)]
        active: Option<bool>,
    },
    /// Delete action
    #[command(add = McpToolMayRunCommand)]
    Delete {
        /// Action name or UUID
        action: String,
        /// Delete without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// List past deliveries of the action
    #[command(add = McpToolMayRunCommand)]
    Deliveries {
        /// Action name or UUID
        action: String,
        /// Maximum number of entries
        #[arg(long)]
        limit: Option<u64>,
        /// Number of entries to skip
        #[arg(long)]
        offset: Option<u64>,
    },
    /// Show delivery with request body and response body.
    #[command(add = McpToolMayRunCommand)]
    Delivery {
        /// Action name or UUID
        action: String,
        /// Delivery UUID
        delivery: String,
    },
    /// Run the action right now with a test event. Actions for a Git host only check the connection.
    #[command(add = McpToolMayRunCommand)]
    Test {
        /// Action name or UUID
        action: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum FlakeInputCommands {
    /// List the flake input overrides of the selected task
    #[command(add = McpToolMayRunCommand)]
    List,
    /// Display override settings for flake inputs
    #[command(add = McpToolMayRunCommand)]
    Show {
        /// Name of the flake input, or the UUID of the override
        input: String,
    },
    /// Override flake inputs for evaluation of the selected task
    #[command(add = McpToolMayRunCommand)]
    Create {
        /// Name of the flake input (e.g. nixpkgs)
        input_name: String,
        /// Flake reference to use instead (e.g. github:NixOS/nixpkgs/nixos-unstable). Leave this option empty to update the input and preserve the original URL.
        #[arg(long)]
        url: Option<String>,
    },
    /// Change the override for a flake input.
    #[command(add = McpToolMayRunCommand)]
    Edit {
        /// Name of the flake input, or the UUID of the override
        input: String,
        /// Name of the flake input (e.g. nixpkgs)
        #[arg(long)]
        new_name: Option<String>,
        /// Flake reference to use instead (e.g. github:NixOS/nixpkgs/nixos-unstable). Leave this option empty to update the input and preserve the original URL.
        #[arg(long, conflicts_with = "clear_url")]
        url: Option<String>,
        /// Remove the URL and update the input to retain the original URL.
        #[arg(long)]
        clear_url: bool,
    },
    /// Delete flake input overrides
    #[command(add = McpToolMayRunCommand)]
    Delete {
        /// Name of the flake input, or the UUID of the override
        input: String,
        /// Delete without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum TaskTriggerCommands {
    /// List the triggers for the selected task.
    #[command(add = McpToolMayRunCommand)]
    List,
    /// Show trigger
    #[command(add = McpToolMayRunCommand)]
    Show {
        /// Trigger UUID
        trigger: String,
    },
    /// Create a trigger
    #[command(add = UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES)]
    Create {
        /// Specify the trigger configuration as JSON with a `type` field. An example is '{"type":"time","cron":"0 3 * * *"}'
        #[arg(short, long)]
        config: String,
        /// Create the trigger as inactive.
        #[arg(long)]
        inactive: bool,
    },
    /// Change the trigger. Omitted flags keep their current value.
    #[command(add = UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES)]
    Edit {
        /// Trigger UUID
        trigger: String,
        /// Specify the trigger configuration as JSON with a `type` field. An example is '{"type":"time","cron":"0 3 * * *"}'
        #[arg(short, long)]
        config: Option<String>,
        /// Enable or disable the trigger with true or false.
        #[arg(long)]
        active: Option<bool>,
    },
    /// Delete Trigger
    #[command(add = McpToolMayRunCommand)]
    Delete {
        /// Trigger UUID
        trigger: String,
        /// Delete without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Fire the trigger now against the task's current head commit.
    #[command(add = McpToolMayRunCommand)]
    Test {
        /// Trigger UUID
        trigger: String,
    },
    /// Set the trigger to default. Manual evaluations use that branch.
    #[command(add = McpToolMayRunCommand)]
    Default {
        /// Trigger UUID
        trigger: String,
    },
    /// Replace the secret of the post_request trigger. Invalidate the old secret immediately.
    #[command(add = UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES)]
    RotateTriggerSecret {
        /// Trigger UUID
        trigger: String,
    },
}

#[derive(Args, Debug)]
pub struct TaskCreateTriggerFlags {
    /// Branch that the triggers evaluate. Default: the default branch of the repository
    #[arg(short, long)]
    branch: Option<String>,
    /// Triggers to add are `polling`, `cron=<expression>`, `push`, `pr`, `pr-comment=<word>`, `post-request`, or `nix-channel[=<seconds>]`. A `/gradient trigger <word>` comment on a pull request fires the `pr-comment` trigger. Repeat this flag for multiple triggers. Omit this flag to set one polling trigger on the task.
    #[arg(long = "trigger", value_parser = parse_trigger_value)]
    triggers: Vec<CommandLineTrigger>,
    /// Create a task without a default trigger for polling.
    #[arg(long)]
    no_default_trigger: bool,
    /// Path patterns relative to the repository root let `*` stand for any text with `/` present. Polling, POST request, push and pull request triggers start evaluations only for commits that change files that match the pattern. Repeat this flag to specify multiple patterns.
    #[arg(long = "include-path", value_name = "PATTERN")]
    changed_file_path_patterns: Vec<String>,
    /// Path patterns are relative to the repository root. `*` can match any text with `/`. Changes that touch only matching files don't start an evaluation from polling, POST request, push, or pull request triggers. Repeat this flag to specify multiple patterns.
    #[arg(long = "exclude-path", value_name = "PATTERN")]
    excluded_changed_file_path_patterns: Vec<String>,
}

pub(crate) const DEFAULT_POLLING_INTERVAL_SECS: u32 = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandLineTrigger {
    Polling,
    Cron(String),
    Push,
    PullRequest,
    PullRequestComment(String),
    PostRequest,
    NixChannelPolling(u32),
}

pub(crate) fn parse_trigger_value(value: &str) -> Result<CommandLineTrigger, String> {
    let unknown_trigger_error = || {
        format!(
            "Unknown trigger '{value}'. Accepted values are polling, cron=<expression>, push, pr, pr-comment=<word>, post-request, nix-channel[=<seconds>]."
        )
    };
    match value.split_once('=') {
        None if value == "polling" => Ok(CommandLineTrigger::Polling),
        None if value == "push" => Ok(CommandLineTrigger::Push),
        None if value == "pr" => Ok(CommandLineTrigger::PullRequest),
        None if value == "post-request" => Ok(CommandLineTrigger::PostRequest),
        None if value == "nix-channel" => Ok(CommandLineTrigger::NixChannelPolling(
            DEFAULT_NIX_CHANNEL_POLLING_INTERVAL_SECS,
        )),
        Some(("cron", expression)) if !expression.trim().is_empty() => {
            Ok(CommandLineTrigger::Cron(expression.trim().to_owned()))
        }
        Some(("pr-comment", word)) if !word.trim().is_empty() => Ok(
            CommandLineTrigger::PullRequestComment(word.trim().to_owned()),
        ),
        Some(("nix-channel", seconds)) => seconds
            .trim()
            .parse()
            .map(CommandLineTrigger::NixChannelPolling)
            .map_err(|_| unknown_trigger_error()),
        _ => Err(unknown_trigger_error()),
    }
}

async fn print_post_request_trigger_ids_and_secret_creation_hints(
    client: &Client,
    project: &str,
    task: &str,
    out: Output,
) {
    let Ok(triggers) = client.tasks().triggers(project, task).await else {
        return;
    };
    for trigger in triggers.iter().filter(|t| !t.has_secret) {
        if let Some(url) = &trigger.post_request_url {
            out.progress(format!("URL for POST requests: {url}"));
            out.progress(format!(
                "No secret yet. Run `gradient task trigger rotate-trigger-secret {}` to create one.",
                trigger.id
            ));
        }
    }
}

async fn build_optional_task_create_trigger_configs(
    client: &Client,
    project: &str,
    repository: &str,
    TaskCreateTriggerFlags {
        branch,
        mut triggers,
        no_default_trigger,
        changed_file_path_patterns,
        excluded_changed_file_path_patterns,
    }: TaskCreateTriggerFlags,
    out: Output,
) -> Option<Vec<TriggerConfig>> {
    if triggers.is_empty() {
        if no_default_trigger {
            return Some(Vec::new());
        }
        if branch.is_none()
            && changed_file_path_patterns.is_empty()
            && excluded_changed_file_path_patterns.is_empty()
        {
            return None;
        }
        triggers.push(CommandLineTrigger::Polling);
    }

    let path_filter = ChangedFilePathFilter {
        include_paths: changed_file_path_patterns,
        exclude_paths: excluded_changed_file_path_patterns,
    };
    let mut suggestions: Option<Vec<TriggerConfig>> = None;
    let mut configs = Vec::with_capacity(triggers.len());
    for trigger in triggers {
        let config = match trigger {
            CommandLineTrigger::Push | CommandLineTrigger::PullRequest => {
                if suggestions.is_none() {
                    suggestions = Some(
                        client
                            .tasks()
                            .get_webhook_trigger_suggestions_for_repository(project, repository)
                            .await
                            .unwrap_or_else(|e| out.fail(e)),
                    );
                }
                let wants_push = trigger == CommandLineTrigger::Push;
                let mut config = suggestions
                    .iter()
                    .flatten()
                    .find(|config| match config {
                        TriggerConfig::ReporterPush { .. } => wants_push,
                        TriggerConfig::ReporterPullRequest { .. } => !wants_push,
                        _ => false,
                    })
                    .cloned()
                    .unwrap_or_else(|| {
                        out.err(
                            ExitKind::Usage,
                            format!(
                                "No connection in this project receives events from the Git host of {repository}. Create a connection in `gradient project git-host-connection create`. Select it in `--git-host-connection <name>`."
                            ),
                        )
                    });
                if let TriggerConfig::ReporterPush {
                    branches,
                    path_filter: server_suggested_path_filter,
                    ..
                }
                | TriggerConfig::ReporterPullRequest {
                    branches,
                    path_filter: server_suggested_path_filter,
                    ..
                } = &mut config
                {
                    *branches = branch.iter().cloned().collect();
                    server_suggested_path_filter.clone_from(&path_filter);
                }
                config
            }
            other => trigger_config_from_cli(other, branch.clone(), path_filter.clone()),
        };
        configs.push(config);
    }
    Some(configs)
}

pub fn trigger_config_from_cli(
    trigger: CommandLineTrigger,
    branch: Option<String>,
    path_filter: ChangedFilePathFilter,
) -> TriggerConfig {
    match trigger {
        CommandLineTrigger::Polling => TriggerConfig::Polling {
            interval_secs: DEFAULT_POLLING_INTERVAL_SECS,
            branch,
            path_filter,
        },
        CommandLineTrigger::Cron(cron) => TriggerConfig::Time { cron, branch },
        CommandLineTrigger::PostRequest => TriggerConfig::PostRequest {
            branch,
            path_filter,
        },
        CommandLineTrigger::NixChannelPolling(interval_secs) => TriggerConfig::NixChannelPolling {
            interval_secs,
            branch,
        },
        CommandLineTrigger::Push => TriggerConfig::ReporterPush {
            branches: branch.into_iter().collect(),
            tags: Vec::new(),
            releases_only: false,
            include_flake_inputs: false,
            path_filter,
        },
        CommandLineTrigger::PullRequest => TriggerConfig::ReporterPullRequest {
            branches: branch.into_iter().collect(),
            actions: default_pr_actions(),
            require_approval: default_require_approval(),
            path_filter,
        },
        CommandLineTrigger::PullRequestComment(word) => TriggerConfig::ReporterPullRequestComment {
            word,
            branches: branch.into_iter().collect(),
        },
    }
}

fn non_empty_patterns(patterns: Vec<String>) -> Vec<String> {
    patterns
        .into_iter()
        .map(|pattern| pattern.trim().to_owned())
        .filter(|pattern| !pattern.is_empty())
        .collect()
}

pub async fn handle(cmd: Commands, out: Output) {
    match cmd {
        Commands::Select { task } => {
            let project = selected_project(out);

            set_value(
                ConfigKey::SelectedTask,
                format!("{}/{}", project, task),
                true,
            );
            out.ok(&serde_json::json!({"selected": true, "project": project, "task": task}));
            out.human("Task selected in current Project.");
        }

        Commands::Show => {
            let (project, task) = selected_task(out);

            let client = client_from_config(out);

            let details = match client.tasks().details(&project, &task).await {
                Ok(d) => d,
                Err(e) => out.fail(e),
            };

            out.ok(&details);
            if out.is_json() {
                return;
            }
            out.human("===== Task =====");
            out.human(format!("Name: {}", details.name));
            out.human(format!("Description: {}", details.description));
            out.human(format!("Repository: {}", details.repository));
            out.human(format!("Wildcard: {}", details.wildcard));
            if let Some(channel_branch) = &details.channel_branch {
                out.human(format!("Channel branch: {channel_branch}"));
            }
            out.human("");

            if details.last_evaluations.is_empty() {
                out.human("No last evaluation.");
                return;
            }

            let eval_summary = &details.last_evaluations[0];
            let eval = match client.evals().get(&eval_summary.id.to_string()).await {
                Ok(e) => e,
                Err(e) => out.fail(e),
            };

            out.human("===== Evaluation =====");
            out.human(format!("ID: {}", eval.id));
            out.human(format!("Status: {}", eval.status));
            out.human(format!("Commit: {}", eval.commit));
            if let Some(error) = &eval.error {
                out.human(format!("Error: {}", error));
            }
            out.human("");

            let builds = match client.evals().builds(&eval.id.to_string()).await {
                Ok(b) => b,
                Err(e) => out.fail(e),
            };

            if builds.builds.is_empty() {
                out.human("No builds.");
                return;
            }

            out.human("===== Building =====");
            for build in &builds.builds {
                let color = match BuildClass::build_class_from_status_text(&build.status) {
                    BuildClass::Succeeded => Color::Green,
                    BuildClass::Building => Color::Yellow,
                    BuildClass::Queued => Color::White,
                    BuildClass::Failed => Color::Red,
                    BuildClass::AbortedSkippedOrUnknown => Color::Plain,
                };
                out.human(out.paint(&build.name, color));
            }
            out.human("");

            if eval.status != EvaluationStatus::Aborted {
                out.human("===== Log =====");
                if let Err(e) =
                    crate::commands::logstream::stream_eval_logs(&client, &eval.id.to_string(), out)
                        .await
                {
                    out.fail(e);
                }
            }
        }

        Commands::Log => {
            let (project, task) = selected_task(out);

            let client = client_from_config(out);
            let details = match client.tasks().details(&project, &task).await {
                Ok(d) => d,
                Err(e) => out.fail(e),
            };
            let Some(latest) = details.last_evaluations.first() else {
                out.err(ExitKind::Api, "Task has no evaluations yet.");
            };
            if let Err(e) =
                crate::commands::logstream::stream_eval_logs(&client, &latest.id.to_string(), out)
                    .await
            {
                out.fail(e);
            }
        }

        Commands::Create {
            name,
            display_name,
            description,
            repository,
            wildcard,
            git_host_connection,
            report_status,
            sign_outputs,
            auto_learn_wildcards,
            enable_compile_cache,
            kind,
            channel_branch,
            task_create_trigger_flags,
        } => {
            let project = selected_project(out);

            let input_fields = vec![
                CommandLineFormField::new_non_empty("Name", name),
                CommandLineFormField::new_non_empty("Display Name", display_name),
                CommandLineFormField::new_optional_form_field("Description", description),
                CommandLineFormField::new_non_empty("Repository", repository),
                CommandLineFormField::new_non_empty("Wildcard", wildcard),
            ];

            let input = handle_input(input_fields, false, out);
            let name = input.get("Name");

            let repository = input.get("Repository");

            let client = client_from_config(out);
            let git_host_connection = match git_host_connection {
                Some(reference) => Some(
                    resolve_git_host_connection_available_to_project(
                        &client, &project, &reference, out,
                    )
                    .await,
                ),
                None => None,
            };
            let triggers = build_optional_task_create_trigger_configs(
                &client,
                &project,
                &repository,
                task_create_trigger_flags,
                out,
            )
            .await;
            let has_inline_post_request_trigger = triggers
                .iter()
                .flatten()
                .any(|trigger| matches!(trigger, TriggerConfig::PostRequest { .. }));
            match client
                .tasks()
                .create(
                    &project,
                    MakeTaskRequest {
                        name: Some(
                            TaskName::try_from(name.clone()).unwrap_or_else(|e| out.fail(e)),
                        ),
                        display_name: Some(
                            TaskDisplayName::try_from(input.get("Display Name"))
                                .unwrap_or_else(|e| out.fail(e)),
                        ),
                        description: input.get("Description"),
                        repository,
                        wildcard: input.get("Wildcard"),
                        concurrency: None,
                        retry_failed_builds: None,
                        sign_outputs,
                        multi_node_evaluation: None,
                        wait_for_workers: None,
                        exec_enabled: None,
                        restrict_evaluation_fetches: None,
                        extra_allowed_uri_prefixes: None,
                        auto_learn_wildcards: auto_learn_wildcards.map(non_empty_patterns),
                        enable_compile_cache,
                        triggers,
                        git_host_connection,
                        report_status,
                        kind: kind.map(TaskKind::from),
                        channel_branch,
                    },
                )
                .await
            {
                Ok(created) => {
                    if !out.is_json() {
                        set_value(ConfigKey::SelectedTask, format!("{project}/{name}"), true);
                    }
                    out.ok(&created);
                    out.progress("Task created.");
                    out.human(created.id);
                    if has_inline_post_request_trigger && !out.is_json() {
                        print_post_request_trigger_ids_and_secret_creation_hints(
                            &client, &project, &name, out,
                        )
                        .await;
                    }
                    crate::commands::project::print_missing_project_prerequisites(
                        &client,
                        &project,
                        out,
                        |line| out.progress(line),
                    )
                    .await;
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::List => {
            let project = selected_project(out);

            let client = client_from_config(out);
            match client.tasks().list(&project).await {
                Ok(res) => {
                    out.ok(&res);
                    if res.items.is_empty() {
                        out.human("You have no tasks.");
                    } else {
                        for task in res.items {
                            out.human(format!("{}: {}", task.name, task.id));
                        }
                    }
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::Edit {
            new_name,
            display_name,
            description,
            repository,
            wildcard,
            kind,
            channel_branch,
            sign_outputs,
            auto_learn_wildcards,
            enable_compile_cache,
        } => {
            let (project, task) = selected_task(out);

            let client = client_from_config(out);
            let current = match client.tasks().details(&project, &task).await {
                Ok(d) => d,
                Err(e) => out.fail(e),
            };

            let input_fields = vec![
                CommandLineFormField::new_non_empty("Name", new_name).default_value(current.name),
                CommandLineFormField::new_non_empty("Display Name", display_name)
                    .default_value(current.display_name),
                CommandLineFormField::new_optional_form_field("Description", description)
                    .default_value(current.description),
                CommandLineFormField::new_non_empty("Repository", repository)
                    .default_value(current.repository),
                CommandLineFormField::new_non_empty("Wildcard", wildcard)
                    .default_value(current.wildcard),
            ];

            let input = handle_input(
                input_fields,
                kind.is_some()
                    || channel_branch.is_some()
                    || sign_outputs.is_some()
                    || auto_learn_wildcards.is_some()
                    || enable_compile_cache.is_some(),
                out,
            );

            match client
                .tasks()
                .update(
                    &project,
                    &task,
                    PatchTaskRequest {
                        name: input
                            .get_changed_value("Name")
                            .map(|name| TaskName::try_from(name).unwrap_or_else(|e| out.fail(e))),
                        display_name: input.get_changed_value("Display Name"),
                        description: input.get_changed_value("Description"),
                        repository: input.get_changed_value("Repository"),
                        wildcard: input.get_changed_value("Wildcard"),
                        kind: kind.map(TaskKind::from),
                        channel_branch,
                        sign_outputs,
                        auto_learn_wildcards: auto_learn_wildcards.map(non_empty_patterns),
                        enable_compile_cache,
                        ..Default::default()
                    },
                )
                .await
            {
                Ok(_) => {
                    let renamed = input.get("Name");
                    if renamed != task {
                        let old = format!("{project}/{task}");
                        update_or_create_saved_login_in_config_file(|login| {
                            if login.selected_task.as_deref() == Some(old.as_str()) {
                                login.selected_task = Some(format!("{project}/{renamed}"));
                            }
                        });
                    }
                    out.ok(&serde_json::json!({"updated": true}));
                    out.human("Task updated.");
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::Duplicate {
            name,
            display_name,
            branch,
        } => {
            let (project, task) = selected_task(out);

            let client = client_from_config(out);
            match client
                .tasks()
                .duplicate_task(
                    &project,
                    &task,
                    &DuplicateTaskRequest {
                        name: TaskName::try_from(name.clone()).unwrap_or_else(|e| out.fail(e)),
                        display_name: TaskDisplayName::try_from(display_name)
                            .unwrap_or_else(|e| out.fail(e)),
                        branch,
                    },
                )
                .await
            {
                Ok(created) => {
                    out.ok(&created);
                    out.progress(format!("Task duplicated as {name}."));
                    out.human(created.id);
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::Delete {
            yes,
            delete_published_sboms,
        } => {
            let (project, task) = selected_task(out);
            if !confirm_change(&format!("Delete task '{project}/{task}'?"), yes, out) {
                return;
            }

            let client = client_from_config(out);
            let deleted = delete_with_published_sboms(
                async |count| client.tasks().delete(&project, &task, count).await,
                &format!("Task '{project}/{task}'"),
                delete_published_sboms,
                yes,
                out,
            )
            .await;
            if deleted {
                out.ok(&serde_json::json!({"deleted": true}));
                out.human("Task deleted.");
            }
        }

        Commands::Evaluate => {
            let (project, task) = selected_task(out);

            let client = client_from_config(out);
            match client.tasks().evaluate(&project, &task, None).await {
                Ok(created) => {
                    out.ok(&created);
                    out.progress("Task evaluation started.");
                    out.human(created.id);
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::Transfer { project: target } => {
            let (project, task) = selected_task(out);

            let client = client_from_config(out);
            match client
                .tasks()
                .move_task_to_project(&project, &task, &target)
                .await
            {
                Ok(skipped) => {
                    let old = format!("{project}/{task}");
                    update_or_create_saved_login_in_config_file(|login| {
                        if login.selected_task.as_deref() == Some(old.as_str()) {
                            login.selected_task = Some(format!("{target}/{task}"));
                        }
                    });
                    out.ok(&serde_json::json!({
                        "moved": true,
                        "project": target,
                        "task": task,
                        "skipped": skipped,
                    }));
                    out.human(format!("Moved task to project {target}."));
                    let names = [
                        skipped.conflicting_license_ids,
                        skipped.reader_conflict_patterns,
                        skipped.missing_file_patterns,
                        skipped.conflicting_package_names,
                    ]
                    .concat();
                    if !names.is_empty() {
                        let names = names.join(", ");
                        out.human(format!("Not copied to project {target}: {names}"));
                    }
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::Repository { cmd } => {
            task_subcommands::handle_task_repository_subcommand(cmd, out).await
        }
        Commands::Action { cmd } => {
            task_subcommands::run_gradient_task_action_subcommand(cmd, out).await
        }
        Commands::FlakeInput { cmd } => {
            task_subcommands::run_flake_input_subcommand(cmd, out).await
        }
        Commands::Trigger { cmd } => task_subcommands::run_task_trigger_subcommand(cmd, out).await,
        Commands::Channel { cmd } => task_subcommands::run_task_channel_subcommand(cmd, out).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_post_request_trigger_choice_from_trigger_cli_value() {
        assert_eq!(
            parse_trigger_value("post-request"),
            Ok(CommandLineTrigger::PostRequest)
        );
        assert!(
            parse_trigger_value("nope")
                .unwrap_err()
                .contains("post-request")
        );
    }

    #[test]
    fn parses_nix_channel_trigger_with_and_without_interval() {
        assert_eq!(
            parse_trigger_value("nix-channel"),
            Ok(CommandLineTrigger::NixChannelPolling(
                DEFAULT_NIX_CHANNEL_POLLING_INTERVAL_SECS
            ))
        );
        assert_eq!(
            parse_trigger_value("nix-channel=600"),
            Ok(CommandLineTrigger::NixChannelPolling(600))
        );
        assert!(parse_trigger_value("nix-channel=soon").is_err());
    }

    #[test]
    fn pull_request_comment_trigger_needs_a_word_and_filters_the_target_branch() {
        let trigger = parse_trigger_value("pr-comment= nightly ").unwrap();
        assert_eq!(
            trigger_config_from_cli(
                trigger,
                Some("main".into()),
                ChangedFilePathFilter::default()
            ),
            TriggerConfig::ReporterPullRequestComment {
                word: "nightly".into(),
                branches: vec!["main".into()],
            }
        );
        assert!(parse_trigger_value("pr-comment").is_err());
        assert!(parse_trigger_value("pr-comment= ").is_err());
    }
}
