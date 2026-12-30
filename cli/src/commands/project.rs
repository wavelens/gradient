/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::NoOwnerArguments;
use crate::commands::api_key_commands::{ApiKeySubcommands, run_api_key_subcommand};
use crate::commands::completion;
use crate::commands::delete_with_published_sboms::delete_with_published_sboms;
use crate::commands::git_host_connection::{
    GitHostConnectionSubcommands, resolve_git_host_connection_available_to_project,
    run_git_host_connection_subcommand,
};
use crate::commands::mcp_command_run_decisions::{
    McpToolCommandPermission::McpToolMayRunCommand, NOT_AVAILABLE_BECAUSE_COMMAND_USES_LOCAL_FILES,
    UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES,
};
use crate::commands::user_access::access_reasons_to_comma_separated_text;
use crate::commands::webhook::{WebhookSubcommands, run_webhook_subcommand};
use crate::config::*;
use crate::error::CliError;
use crate::input::{
    CommandLineFormField, ask_for_choice, client_from_config, confirm_change, handle_input,
    is_interactive, read_secret, selected_project,
};
use crate::output::{ExitKind, Output};
use clap::Subcommand;
use clap_complete::engine::ArgValueCompleter;
use connector::api::{
    AddMemberRequest, AddNixChannelRequest, AddRepositoryRequest, CacheSubscriptionMode,
    CreateProjectSshKeyRequest, GrantProjectRequest, MakeProjectRequest, PatchProjectGrantRequest,
    PatchProjectNixChannelRequest, PatchProjectRepositoryGitHostRequest, PatchProjectRequest,
    ProjectDisplayName, ProjectName, ProjectTaskRepositorySummary, PutProjectSecretRequest,
    RemoveMemberRequest, RevokeInvitationRequest, SUBSCRIPTION_REQUESTED_TEXT,
    SubscribeCacheRequest, SubscriptionStatus, TaskRepositoryFetchStatus, TeamRole,
};
use connector::api_keys::ProjectOrCacheOwner;
use connector::git_host_connections::GitHostConnectionSetOwner;
use connector::webhooks::WebhookResource;
use connector::{Client, ConnectorError};

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Select the project later commands act on
    #[command(add = NOT_AVAILABLE_BECAUSE_COMMAND_USES_LOCAL_FILES)]
    Select {
        /// Project name
        #[arg(add = ArgValueCompleter::new(completion::complete_projects))]
        project: String,
    },
    /// Create a project with missing fields opened in $EDITOR, then select it unless `--json` is set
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
        /// Team for the project. Default: the only team with Admin role for the user (any team for a superuser)
        #[arg(long)]
        team: Option<String>,
    },
    /// Show the selected project
    #[command(add = McpToolMayRunCommand)]
    Show,
    /// Display everyone with access to the selected project, along with role and source of access.
    #[command(add = McpToolMayRunCommand)]
    Access,
    /// List the projects of the current user
    #[command(add = McpToolMayRunCommand)]
    List,
    /// Edit the selected project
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
        /// Turn Nix channels on or off for the project
        #[arg(long)]
        enable_nix_channels: Option<bool>,
    },
    /// Delete the selected project
    #[command(add = McpToolMayRunCommand)]
    Delete {
        /// Delete without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
        /// Also delete the published SBOMs of the project
        #[arg(long)]
        delete_published_sboms: bool,
    },
    /// Manage members of the selected project
    User {
        #[command(subcommand)]
        cmd: UserCommands,
    },
    /// Manage the SSH key of the selected project
    Ssh {
        #[command(subcommand)]
        cmd: SshCommands,
    },
    /// Manage the API keys of the selected project. These keys belong to the project, not to a user.
    ApiKeys {
        #[command(subcommand)]
        cmd: ApiKeySubcommands<NoOwnerArguments>,
    },
    /// Manage the SSH keys that can log in for remote builds of the selected project
    LoginSshKeys {
        #[command(subcommand)]
        cmd: ProjectSshKeyCommands,
    },
    /// Manage the caches the selected project is pushing to
    Cache {
        #[command(subcommand)]
        cmd: CacheCommands,
    },
    /// Manage the secrets that exec jobs can request for the selected project. Values are write-only.
    Secret {
        #[command(subcommand)]
        cmd: ProjectSecretCommands,
    },
    /// Manage the Nix channels of the selected project
    Channel {
        #[command(subcommand)]
        cmd: ProjectChannelCommands,
    },
    /// Manage the Git repositories that define tasks of the selected project in gradient.toml
    TaskRepository {
        #[command(subcommand)]
        cmd: ProjectTaskRepoCommands,
    },
    /// Print the SOPS recipient to encrypt the sops files in the repository
    #[command(add = McpToolMayRunCommand)]
    ShowSopsRecipient,
    /// Allow visitors to view selected projects without login.
    #[command(add = McpToolMayRunCommand)]
    MakePublic {
        /// Continue without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Restrict the selected project to its members.
    #[command(add = McpToolMayRunCommand)]
    MakeProjectPrivate,
    /// Manage teams that can access the selected project
    TeamGrant {
        #[command(subcommand)]
        cmd: ProjectTeamGrantCommands,
    },
    /// Manage pending membership invitations for the selected project.
    PendingMembershipInvitation {
        #[command(subcommand)]
        cmd: ProjectPendingInvitationCommands,
    },
    /// Manage webhooks for the selected project.
    Webhook {
        #[command(subcommand)]
        cmd: WebhookSubcommands<NoOwnerArguments>,
    },
    /// Manage connections to Git hosts for the selected project, its team, or the instance.
    GitHostConnection {
        /// Connection owner: `instance`, `team/<name>` or `project/<name>`. Default: the selected project.
        #[arg(long, global = true)]
        owner: Option<GitHostConnectionSetOwner>,
        #[command(subcommand)]
        cmd: GitHostConnectionSubcommands,
    },
}

#[derive(Subcommand, Debug)]
pub enum UserCommands {
    /// List members
    #[command(add = McpToolMayRunCommand)]
    List,
    /// Add a member
    #[command(add = McpToolMayRunCommand)]
    Add {
        /// Username
        user: String,
        /// Role: View, Write or Admin (default: Write)
        role: Option<String>,
        /// Add the user immediately without sending an invite. Valid for instance admins, members of the owner team and users who already have access from a team grant.
        #[arg(long)]
        add_as_member_immediately: bool,
    },
    /// Remove a member
    #[command(add = McpToolMayRunCommand)]
    Remove {
        /// Username
        #[arg(add = ArgValueCompleter::new(completion::complete_project_users))]
        user: String,
        /// Continue without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum SshCommands {
    /// Print the public SSH key used to fetch repositories
    #[command(add = McpToolMayRunCommand)]
    Show,
    /// Replace the SSH key pair and print the new public key
    #[command(add = McpToolMayRunCommand)]
    Recreate,
}

#[derive(Subcommand, Debug)]
pub enum ProjectSshKeyCommands {
    /// List the SSH keys
    #[command(add = McpToolMayRunCommand)]
    List,
    /// Add an SSH public key
    #[command(add = UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES)]
    Add {
        /// Key name
        name: String,
        /// OpenSSH public key (such as the contents of ~/.ssh/id_ed25519.pub)
        public_key: String,
    },
    /// Delete an SSH key
    #[command(add = UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES)]
    Delete {
        /// SSH key ID from `list`
        id: String,
        /// Delete without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum CacheCommands {
    /// List subscribed caches
    #[command(add = McpToolMayRunCommand)]
    List,
    /// Subscribe to a cache
    #[command(add = McpToolMayRunCommand)]
    Add {
        /// Cache name
        #[arg(add = ArgValueCompleter::new(completion::complete_caches))]
        cache: String,
        /// Access mode: ReadWrite, ReadOnly, or WriteOnly
        #[arg(long)]
        mode: Option<CacheSubscriptionMode>,
    },
    /// Unsubscribe from a cache
    #[command(add = McpToolMayRunCommand)]
    Remove {
        /// Cache name
        #[arg(add = ArgValueCompleter::new(completion::complete_subscribed_caches))]
        cache: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProjectSecretCommands {
    /// List secret names
    #[command(add = McpToolMayRunCommand)]
    List,
    /// Display the timestamp of the last secret update and the person who made it. Never display the value.
    #[command(add = McpToolMayRunCommand)]
    Show {
        /// Secret name
        name: String,
    },
    /// Create or replace a secret. The command can read the value from piped stdin or a hidden prompt with no `--value` argument.
    #[command(add = UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES)]
    Set {
        /// Secret name
        name: String,
        /// Secret value. Flag values can remain in shell history or the process list. Use stdin instead.
        #[arg(long)]
        value: Option<String>,
    },
    /// Delete a secret
    #[command(add = UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES)]
    Delete {
        /// Secret name
        name: String,
        /// Delete without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProjectChannelCommands {
    /// List the Nix channels of the selected project
    #[command(add = McpToolMayRunCommand)]
    List,
    /// Add a Nix channel to the selected project
    #[command(add = McpToolMayRunCommand)]
    Add {
        /// Channel name, used in lookup paths like <nixpkgs>
        name: String,
        /// Channel URL, for example https://channels.nixos.org/nixos-unstable
        url: String,
    },
    /// Change the URL of a Nix channel
    #[command(add = McpToolMayRunCommand)]
    Update {
        /// Channel name, used in lookup paths like <nixpkgs>
        #[arg(add = ArgValueCompleter::new(completion::project_channel_names))]
        name: String,
        /// Channel URL, for example https://channels.nixos.org/nixos-unstable
        url: String,
    },
    /// Remove a Nix channel
    #[command(add = McpToolMayRunCommand)]
    Remove {
        /// Channel name, used in lookup paths like <nixpkgs>
        #[arg(add = ArgValueCompleter::new(completion::project_channel_names))]
        name: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProjectTaskRepoCommands {
    /// List the repositories, their tasks and the result of the last sync
    #[command(add = McpToolMayRunCommand)]
    List,
    /// Add a repository and create the tasks defined by its gradient.toml
    #[command(add = McpToolMayRunCommand)]
    Add {
        /// URL of the Git repository, without user name or password
        repository: String,
        /// Name or UUID of the Git host connection for all tasks in the repository. A push can start a sync only when events from the Git host reach the connection. The server can pick that connection when this flag is absent and exactly one connection can match the repository.
        #[arg(long)]
        git_host_connection: Option<String>,
    },
    /// Change the repository connection to the Git host and sync tasks
    #[command(add = McpToolMayRunCommand)]
    #[command(group(clap::ArgGroup::new("change").required(true).args(["git_host_connection", "no_git_host_connection"])))]
    Update {
        /// Repository name, URL or UUID
        #[arg(add = ArgValueCompleter::new(completion::project_task_repo_urls))]
        repository: String,
        /// Name or UUID for a new connection to a Git host
        #[arg(long)]
        git_host_connection: Option<String>,
        /// Remove the connection from the repository and its tasks. Pushes no longer start a sync.
        #[arg(long)]
        no_git_host_connection: bool,
    },
    /// Read gradient.toml from the default branch and update the tasks
    #[command(add = McpToolMayRunCommand)]
    Sync {
        /// Repository name, URL or UUID
        #[arg(add = ArgValueCompleter::new(completion::project_task_repo_urls))]
        repository: String,
    },
    /// Remove a repository from the project. Its tasks stay and become editable.
    #[command(add = McpToolMayRunCommand)]
    Remove {
        /// Repository name, URL or UUID
        #[arg(add = ArgValueCompleter::new(completion::project_task_repo_urls))]
        repository: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProjectTeamGrantCommands {
    /// List grants for a team (including pending requests)
    #[command(add = McpToolMayRunCommand)]
    List,
    /// Grant team access. A non-admin user can send a request to the team admin.
    #[command(add = McpToolMayRunCommand)]
    Add {
        /// Team name
        team: String,
        /// Role of team users in a project: `View`, `Write` or `Admin`
        #[arg(long)]
        role: Option<String>,
        /// Allow access for team users
        #[arg(long)]
        users: bool,
        /// Build the project on the team workers.
        #[arg(long)]
        workers: bool,
    },
    /// Edit the role or access of a team grant.
    #[command(add = McpToolMayRunCommand)]
    Edit {
        /// Team name
        team: String,
        /// Role of team users in a project: `View`, `Write` or `Admin`
        #[arg(long)]
        role: Option<String>,
        /// Grant (true) or revoke (false) access rights for team users.
        #[arg(long)]
        users: Option<bool>,
        /// Allow team workers to run builds for the project (`true`) or stop the builds (`false`).
        #[arg(long)]
        workers: Option<bool>,
    },
    /// Delete the team grant or withdraw the pending request.
    #[command(add = McpToolMayRunCommand)]
    Remove {
        /// Team name
        team: String,
        /// Continue without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProjectPendingInvitationCommands {
    /// List pending invitations
    #[command(add = McpToolMayRunCommand)]
    List,
    /// Cancel a user's pending invitations
    #[command(add = McpToolMayRunCommand)]
    Revoke {
        /// Username
        user: String,
    },
}

pub async fn handle(cmd: Commands, out: Output) {
    match cmd {
        Commands::Select { project } => {
            let memberships = membership_names(out).await;
            if !memberships.iter().any(|o| o == &project) {
                out.err(
                    ExitKind::Usage,
                    format!(
                        "You are not a member of project '{}'. Your projects: {}",
                        project,
                        if memberships.is_empty() {
                            "(none)".to_string()
                        } else {
                            memberships.join(", ")
                        }
                    ),
                );
            }
            set_value(ConfigKey::SelectedProject, project.clone(), true);
            out.ok(&serde_json::json!({"selected": true, "project": project}));
            out.human("Project selected.");
        }

        Commands::Create {
            name,
            display_name,
            description,
            team,
        } => {
            let input_fields = vec![
                CommandLineFormField::new_non_empty("Name", name),
                CommandLineFormField::new_non_empty("Display Name", display_name),
                CommandLineFormField::new_optional_form_field("Description", description),
            ];

            let input = handle_input(input_fields, false, out);
            let name = input.get("Name");

            let client = client_from_config(out);
            let owner_team = match team {
                Some(team) => Some(team),
                None => get_single_owner_team_name_for_new_project(&client).await,
            };
            match client
                .projects()
                .create(MakeProjectRequest {
                    name: Some(ProjectName::try_from(name.clone()).unwrap_or_else(|e| out.fail(e))),
                    display_name: Some(
                        ProjectDisplayName::try_from(input.get("Display Name"))
                            .unwrap_or_else(|e| out.fail(e)),
                    ),
                    description: input.get("Description"),
                    hide_build_requests: None,
                    public: None,
                    owner_team: owner_team.clone(),
                    repository_url: None,
                })
                .await
            {
                Ok(created) => {
                    if !out.is_json() {
                        set_value(ConfigKey::SelectedProject, name.clone(), true);
                    }
                    out.ok(&created);
                    match owner_team {
                        Some(team) => out.progress(format!("Created project in team {team}.")),
                        None => out.progress("Project created."),
                    }
                    out.human(created.id);
                    print_missing_project_prerequisites(&client, &name, out, |line| {
                        out.progress(line)
                    })
                    .await;
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::Access => {
            let project = selected_project(out);

            let client = client_from_config(out);
            match client.projects().list_project_access(&project).await {
                Ok(people) => {
                    out.ok(&people);
                    if people.is_empty() {
                        out.human("No people have access.");
                    }
                    for person in people {
                        out.human(format!(
                            "{}: {} ({})",
                            person.user,
                            person.role.as_deref().unwrap_or("-"),
                            access_reasons_to_comma_separated_text(&person.reasons)
                        ));
                    }
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::Show => {
            let project = selected_project(out);

            let client = client_from_config(out);
            match client.projects().get(&project).await {
                Ok(details) => {
                    out.ok(&details);
                    out.human(format!("Name: {}", details.name));
                    out.human(format!("Description: {}", details.description));
                    print_missing_project_prerequisites(&client, &project, out, |line| {
                        out.human(line)
                    })
                    .await;
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::List => {
            let client = client_from_config(out);
            match client.projects().list().await {
                Ok(res) => {
                    out.ok(&res);
                    if res.items.is_empty() {
                        out.human("You have no projects.");
                    } else {
                        for project in res.items {
                            out.human(format!("{}: {}", project.name, project.id));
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
            enable_nix_channels,
        } => {
            let project = selected_project(out);

            let client = client_from_config(out);
            let current = match client.projects().get(&project).await {
                Ok(o) => o,
                Err(e) => out.fail(e),
            };

            let input_fields = vec![
                CommandLineFormField::new_non_empty("Name", new_name).default_value(current.name),
                CommandLineFormField::new_non_empty("Display Name", display_name)
                    .default_value(current.display_name),
                CommandLineFormField::new_optional_form_field("Description", description)
                    .default_value(current.description),
            ];

            let input = handle_input(input_fields, enable_nix_channels.is_some(), out);

            match client
                .projects()
                .update(
                    &project,
                    PatchProjectRequest {
                        name: input.get_changed_value("Name").map(|name| {
                            ProjectName::try_from(name).unwrap_or_else(|e| out.fail(e))
                        }),
                        display_name: input.get_changed_value("Display Name"),
                        description: input.get_changed_value("Description"),
                        hide_build_requests: None,
                        allow_exec_in_build_requests: None,
                        enable_nix_channels,
                        git_credential_hosts: None,
                        owner_team: None,
                    },
                )
                .await
            {
                Ok(_) => {
                    let renamed = input.get("Name");
                    if renamed != project {
                        update_or_create_saved_login_in_config_file(|login| {
                            if login.selected_project.as_deref() == Some(project.as_str()) {
                                login.selected_project = Some(renamed.clone());
                            }
                            let prefix = format!("{project}/");
                            if let Some(task) = login
                                .selected_task
                                .as_deref()
                                .and_then(|selected| selected.strip_prefix(&prefix))
                            {
                                login.selected_task = Some(format!("{renamed}/{task}"));
                            }
                        });
                    }
                    out.ok(&serde_json::json!({"updated": true}));
                    out.human("Project updated.");
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::Delete {
            yes,
            delete_published_sboms,
        } => {
            let project = selected_project(out);
            if !confirm_change(&format!("Delete project \"{project}\"?"), yes, out) {
                return;
            }

            let client = client_from_config(out);
            let deleted = delete_with_published_sboms(
                async |count| client.projects().delete(&project, count).await,
                &format!("Project '{project}'"),
                delete_published_sboms,
                yes,
                out,
            )
            .await;
            if deleted {
                out.ok(&serde_json::json!({"deleted": true}));
                out.human("Project deleted.");
            }
        }

        Commands::User { cmd } => {
            let project = selected_project(out);

            let client = client_from_config(out);

            match cmd {
                UserCommands::List => match client.projects().users(&project).await {
                    Ok(users) => {
                        out.ok(&users);
                        if users.is_empty() {
                            out.human("You have no users.");
                        } else {
                            for user in users {
                                out.human(format!("{}: {}", user.name, user.id));
                            }
                        }
                    }
                    Err(e) => out.fail(e),
                },

                UserCommands::Add {
                    user,
                    role,
                    add_as_member_immediately,
                } => {
                    if role
                        .as_deref()
                        .map(|r| r != "View" && r != "Write" && r != "Admin")
                        .unwrap_or(false)
                    {
                        out.err(
                            ExitKind::Usage,
                            "Role must be either 'View', 'Write' or 'Admin'.",
                        );
                    }

                    match client
                        .projects()
                        .add_user(
                            &project,
                            AddMemberRequest {
                                user,
                                role: role.unwrap_or_else(|| "Write".to_string()),
                                add_as_member_immediately,
                            },
                        )
                        .await
                    {
                        Ok(message) => {
                            out.ok(&serde_json::json!({"added": true, "message": message}));
                            out.human(format!("{message}."));
                        }
                        Err(e) => out.fail(e),
                    }
                }

                UserCommands::Remove { user, yes } => {
                    if !confirm_change(
                        &format!("Remove member '{user}' from project '{project}'?"),
                        yes,
                        out,
                    ) {
                        return;
                    }
                    match client
                        .projects()
                        .remove_user(&project, RemoveMemberRequest { user })
                        .await
                    {
                        Ok(_) => {
                            out.ok(&serde_json::json!({"removed": true}));
                            out.human("User removed.");
                        }
                        Err(e) => out.fail(e),
                    }
                }
            }
        }

        Commands::Ssh { cmd } => {
            let project = selected_project(out);

            let client = client_from_config(out);

            match cmd {
                SshCommands::Show => match client.projects().ssh_key(&project).await {
                    Ok(key) => {
                        out.ok(&serde_json::json!({"public_key": key}));
                        out.human(format!("Public Key: {}", key));
                    }
                    Err(e) => out.fail(e),
                },

                SshCommands::Recreate => match client.projects().regenerate_ssh(&project).await {
                    Ok(key) => {
                        out.ok(&serde_json::json!({"public_key": key}));
                        out.human(format!("New Public Key: {}", key));
                    }
                    Err(e) => out.fail(e),
                },
            }
        }

        Commands::ApiKeys { cmd } => {
            run_api_key_subcommand(
                cmd,
                |_| ProjectOrCacheOwner::Project(selected_project(out)),
                out,
            )
            .await
        }

        Commands::LoginSshKeys { cmd } => {
            let project = selected_project(out);
            let client = client_from_config(out);
            let projects = client.projects();
            match cmd {
                ProjectSshKeyCommands::List => match projects.login_ssh_keys(&project).await {
                    Ok(keys) => {
                        out.ok(&keys);
                        if keys.is_empty() {
                            out.human("No SSH key found.");
                        }
                        for key in keys {
                            out.human(format!(
                                "{}: {} {} ({})",
                                key.id,
                                key.name,
                                key.fingerprint,
                                key.permissions.join(", ")
                            ));
                        }
                    }
                    Err(e) => out.fail(e),
                },
                ProjectSshKeyCommands::Add { name, public_key } => match projects
                    .add_login_ssh_key(&project, CreateProjectSshKeyRequest { name, public_key })
                    .await
                {
                    Ok(key) => {
                        out.ok(&key);
                        out.human(format!("Added SSH key {}: {}", key.id, key.fingerprint));
                    }
                    Err(e) => out.fail(e),
                },
                ProjectSshKeyCommands::Delete { id, yes } => {
                    if !confirm_change(
                        &format!("Delete SSH key {id} of project '{project}'?"),
                        yes,
                        out,
                    ) {
                        return;
                    }
                    match projects.delete_login_ssh_key(&project, &id).await {
                        Ok(message) => {
                            out.ok(
                                &serde_json::json!({"deleted": true, "id": id, "message": message}),
                            );
                            out.human(format!("{message}."));
                        }
                        Err(e) => out.fail(e),
                    }
                }
            }
        }

        Commands::Cache { cmd } => {
            let project = selected_project(out);

            let client = client_from_config(out);

            match cmd {
                CacheCommands::List => match client.projects().subscriptions(&project).await {
                    Ok(caches) => {
                        out.ok(&caches);
                        if caches.is_empty() {
                            out.human("You have no caches subscribed.");
                        } else {
                            for cache in caches {
                                out.human(format!("{}: {}", cache.name, cache.id));
                            }
                        }
                    }
                    Err(e) => out.fail(e),
                },

                CacheCommands::Add { cache, mode } => {
                    match client
                        .projects()
                        .subscribe(&project, &cache, SubscribeCacheRequest { mode })
                        .await
                    {
                        Ok(answer) => {
                            let subscribed = answer != SUBSCRIPTION_REQUESTED_TEXT;
                            out.ok(&serde_json::json!({
                                "subscribed": subscribed,
                                "requested": !subscribed,
                            }));
                            out.human(if subscribed {
                                "Subscribed to cache."
                            } else {
                                "Subscription requested. The cache administrator must approve before builds can use this cache."
                            });
                        }
                        Err(e) => out.fail(e),
                    }
                }

                CacheCommands::Remove { cache } => {
                    match client.projects().unsubscribe(&project, &cache).await {
                        Ok(_) => {
                            out.ok(&serde_json::json!({"unsubscribed": true}));
                            out.human("Unsubscribed from cache.");
                        }
                        Err(e) => out.fail(e),
                    }
                }
            }
        }

        Commands::Webhook { cmd } => {
            run_webhook_subcommand(
                cmd,
                |_| WebhookResource::Project(selected_project(out)),
                out,
            )
            .await
        }

        Commands::GitHostConnection { owner, cmd } => {
            let owner =
                owner.unwrap_or_else(|| GitHostConnectionSetOwner::Project(selected_project(out)));
            run_git_host_connection_subcommand(cmd, owner, out).await
        }

        Commands::Secret { cmd } => {
            let project = selected_project(out);
            let client = client_from_config(out);
            let projects = client.projects();

            match cmd {
                ProjectSecretCommands::List => {
                    match projects.list_secret_summaries(&project).await {
                        Ok(secrets) => {
                            out.ok(&secrets);
                            if secrets.is_empty() {
                                out.human("No secrets in the project.");
                            }
                            for secret in secrets {
                                out.human(format!("{}: {:?}", secret.name, secret.updated_at));
                            }
                        }
                        Err(e) => out.fail(e),
                    }
                }

                ProjectSecretCommands::Show { name } => {
                    match projects.get_project_secret_summary(&project, &name).await {
                        Ok(secret) => {
                            out.ok(&secret);
                            out.human(format!("Name: {}", secret.name));
                            out.human(format!("Updated at: {:?}", secret.updated_at));
                            if let Some(by) = &secret.updated_by {
                                out.human(format!("Updated by: {by}"));
                            }
                            out.human(format!("Managed: {}", secret.managed));
                        }
                        Err(e) => out.fail(e),
                    }
                }

                ProjectSecretCommands::Set { name, value } => {
                    let value = read_secret(&name, "--value", value, out);
                    match projects
                        .put_project_secret(&project, &name, PutProjectSecretRequest { value })
                        .await
                    {
                        Ok(secret) => {
                            out.ok(&secret);
                            out.human("Secret saved.");
                        }
                        Err(e) => out.fail(e),
                    }
                }

                ProjectSecretCommands::Delete { name, yes } => {
                    if !confirm_change(
                        &format!("Delete secret '{name}' of project '{project}'?"),
                        yes,
                        out,
                    ) {
                        return;
                    }
                    match projects.delete_project_secret(&project, &name).await {
                        Ok(_) => {
                            out.ok(&serde_json::json!({"deleted": true, "name": name}));
                            out.human("Deleted the secret.");
                        }
                        Err(e) => out.fail(e),
                    }
                }
            }
        }

        Commands::Channel { cmd } => {
            let project = selected_project(out);
            let client = client_from_config(out);
            let projects = client.projects();

            let saved = match cmd {
                ProjectChannelCommands::List => {
                    match projects.list_project_nix_channels(&project).await {
                        Ok(channels) => {
                            out.ok(&channels);
                            if channels.is_empty() {
                                out.human("No Nix channels in the project.");
                            }
                            for channel in channels {
                                out.human(format!("{}: {}", channel.name, channel.url));
                            }
                        }
                        Err(e) => out.fail(e),
                    }
                    return;
                }
                ProjectChannelCommands::Add { name, url } => {
                    projects
                        .add_project_nix_channel(&project, AddNixChannelRequest { name, url })
                        .await
                }
                ProjectChannelCommands::Update { name, url } => {
                    projects
                        .update_project_nix_channel_url(
                            &project,
                            &name,
                            PatchProjectNixChannelRequest { url },
                        )
                        .await
                }
                ProjectChannelCommands::Remove { name } => {
                    match projects.delete_project_nix_channel(&project, &name).await {
                        Ok(_) => {
                            out.ok(&serde_json::json!({"deleted": true, "name": name}));
                            out.human("Removed the Nix channel.");
                        }
                        Err(e) => out.fail(e),
                    }
                    return;
                }
            };
            match saved {
                Ok(channel) => {
                    out.ok(&channel);
                    out.human("Nix channel saved.");
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::TaskRepository { cmd } => {
            let project = selected_project(out);
            let client = client_from_config(out);
            run_task_repo_subcommand(&client, &project, cmd, out).await;
        }

        Commands::ShowSopsRecipient => {
            let project = selected_project(out);
            let client = client_from_config(out);
            match client.projects().get_project_sops_recipient(&project).await {
                Ok(recipient) => {
                    out.ok(&recipient);
                    if let Some(age) = &recipient.age {
                        out.human(format!("age: {age}"));
                    }
                    out.human(format!("ssh: {}", recipient.ssh));
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::MakePublic { yes } => {
            let project = selected_project(out);
            if !confirm_change(
                &format!("Let anyone view project \"{project}\" without a login?"),
                yes,
                out,
            ) {
                return;
            }
            let client = client_from_config(out);
            match client.projects().make_project_public(&project).await {
                Ok(_) => {
                    out.ok(&serde_json::json!({"public": true, "project": project}));
                    out.human("The project is now public.");
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::MakeProjectPrivate => {
            let project = selected_project(out);
            let client = client_from_config(out);
            match client.projects().make_project_private(&project).await {
                Ok(_) => {
                    out.ok(&serde_json::json!({"public": false, "project": project}));
                    out.human("The project is now private.");
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::TeamGrant { cmd } => {
            let project = selected_project(out);
            let client = client_from_config(out);
            let projects = client.projects();

            let result = match cmd {
                ProjectTeamGrantCommands::List => {
                    match projects.list_project_team_grants(&project).await {
                        Ok(grants) => {
                            out.ok(&grants);
                            if grants.is_empty() {
                                out.human("No teams have access to the project.");
                            }
                            for grant in grants {
                                out.human(format!(
                                    "{}: role={} users={} workers={} pending={}",
                                    grant.team,
                                    grant.role.as_deref().unwrap_or("-"),
                                    grant.users,
                                    grant.workers,
                                    grant.pending
                                ));
                            }
                        }
                        Err(e) => out.fail(e),
                    }
                    return;
                }
                ProjectTeamGrantCommands::Add {
                    team,
                    role,
                    users,
                    workers,
                } => {
                    projects
                        .grant_team_access_to_project(
                            &project,
                            GrantProjectRequest {
                                team,
                                role,
                                users,
                                workers,
                            },
                        )
                        .await
                }
                ProjectTeamGrantCommands::Edit {
                    team,
                    role,
                    users,
                    workers,
                } => {
                    projects
                        .update_project_team_grant(
                            &project,
                            &team,
                            PatchProjectGrantRequest {
                                role,
                                users,
                                workers,
                            },
                        )
                        .await
                }
                ProjectTeamGrantCommands::Remove { team, yes } => {
                    if !confirm_change(
                        &format!("Remove team '{team}' from project '{project}'?"),
                        yes,
                        out,
                    ) {
                        return;
                    }
                    projects.remove_project_team_grant(&project, &team).await
                }
            };
            match result {
                Ok(message) => {
                    out.ok(&serde_json::json!({"message": message}));
                    out.human(format!("{message}."));
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::PendingMembershipInvitation { cmd } => {
            let project = selected_project(out);
            let client = client_from_config(out);
            let projects = client.projects();

            match cmd {
                ProjectPendingInvitationCommands::List => {
                    match projects.list_pending_project_invitations(&project).await {
                        Ok(invitations) => {
                            out.ok(&invitations);
                            if invitations.is_empty() {
                                out.human("No pending invitations in the project.");
                            }
                            for invitation in invitations {
                                out.human(format!(
                                    "{}: {} until {:?}",
                                    invitation.user, invitation.role, invitation.expires_at
                                ));
                            }
                        }
                        Err(e) => out.fail(e),
                    }
                }
                ProjectPendingInvitationCommands::Revoke { user } => {
                    match projects
                        .revoke_project_invitation(&project, RevokeInvitationRequest { user })
                        .await
                    {
                        Ok(_) => {
                            out.ok(&serde_json::json!({"revoked": true}));
                            out.human("Invitation revoked.");
                        }
                        Err(e) => out.fail(e),
                    }
                }
            }
        }
    }
}

async fn get_single_owner_team_name_for_new_project(client: &Client) -> Option<String> {
    let teams = client.teams().list().await.ok()?;
    let signed_in_user_is_superuser = teams
        .iter()
        .any(|team| !matches!(team.role, TeamRole::Admin))
        && client.user().get().await.is_ok_and(|user| user.superuser);
    let mut teams_signed_in_user_may_use_as_new_project_owner_team = teams
        .into_iter()
        .filter(|team| signed_in_user_is_superuser || matches!(team.role, TeamRole::Admin));
    match (
        teams_signed_in_user_may_use_as_new_project_owner_team.next(),
        teams_signed_in_user_may_use_as_new_project_owner_team.next(),
    ) {
        (Some(team), None) => Some(team.name),
        _ => None,
    }
}

pub async fn print_missing_project_prerequisites(
    client: &Client,
    project: &str,
    out: Output,
    print_line: impl Fn(&str),
) {
    if out.is_json() {
        return;
    }
    let Ok(readiness) = client.projects().get_project_readiness(project).await else {
        return;
    };
    if readiness.workers.ready {
        print_line("Worker: Ready");
    } else {
        print_line(
            "Evaluation cannot run before worker registration. `gradient worker register --display-name <name>`",
        );
    }
    for team in readiness.workers.teams_granted_without_workers {
        print_line(&format!(
            "There are {workers} workers on team {team}, but the grant doesn't include them: gradient project team-grant edit {team} --workers true",
            workers = team.workers,
            team = team.name,
        ));
    }
    if readiness.cache.ready {
        print_line("Cache: Ready");
    } else {
        print_line(
            "Wait for a cache subscription before evaluation: gradient project cache add <cache>",
        );
    }
    for pending in readiness
        .cache
        .subscriptions
        .iter()
        .filter(|subscription| matches!(subscription.status, SubscriptionStatus::Pending))
    {
        print_line(&format!(
            "Subscription to {cache} pending approval from {approvers}",
            cache = pending.name,
            approvers = pending.approvers.join(", "),
        ));
    }
    match readiness.repository.status {
        TaskRepositoryFetchStatus::Verified => print_line("Git access: verified"),
        TaskRepositoryFetchStatus::Unchecked => print_line("Git access: not checked yet"),
        TaskRepositoryFetchStatus::Failing => {
            for task in readiness
                .repository
                .tasks
                .iter()
                .filter(|task| task.status == TaskRepositoryFetchStatus::Failing)
            {
                print_line(&format!(
                    "Git access: failed to fetch task {task}",
                    task = task.name
                ));
            }
        }
    }
}

async fn membership_names(out: Output) -> Vec<String> {
    if get_value(ConfigKey::AuthToken, true).is_none() {
        out.fail(CliError::NotLoggedIn);
    }
    let client = client_from_config(out);
    match client.projects().list().await {
        Ok(res) => res.items.into_iter().map(|i| i.name).collect(),
        Err(ConnectorError::Unauthorized(_)) => out.fail(CliError::NotLoggedIn),
        Err(e) => out.fail(e),
    }
}

/// Login is never blocked on a list failure.
pub async fn post_login_project_setup(client: &Client, saved_project: Option<&str>, out: Output) {
    let projects: Vec<String> = match client.projects().list().await {
        Ok(res) => res.items.into_iter().map(|i| i.name).collect(),
        Err(_) => return,
    };
    match decide_project_onboarding(&projects, saved_project) {
        ProjectOnboarding::Keep(_) => {}
        ProjectOnboarding::AutoSelect(name) => {
            set_value(ConfigKey::SelectedProject, name.clone(), true);
            out.human(format!("Selected project {name}."));
        }
        ProjectOnboarding::Choose(names) if is_interactive(out) => {
            out.human("You belong to multiple projects:");
            match ask_for_choice("Project", &names, out) {
                Some(name) => {
                    set_value(ConfigKey::SelectedProject, name.clone(), true);
                    out.human(format!("Selected project {name}."));
                }
                None => out.human("Select one later with `gradient project select <name>`."),
            }
        }
        ProjectOnboarding::Choose(names) => {
            out.human("You belong to multiple projects:");
            for n in &names {
                out.human(format!("  {n}"));
            }
            out.human("Select one with `gradient project select <name>`.");
        }
        ProjectOnboarding::None => out.human(
            "You are not a member of any project yet. Create one with `gradient project create`.",
        ),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ProjectOnboarding {
    Keep(String),
    AutoSelect(String),
    Choose(Vec<String>),
    None,
}

pub fn decide_project_onboarding(projects: &[String], current: Option<&str>) -> ProjectOnboarding {
    if let Some(sel) = current
        && projects.iter().any(|o| o == sel)
    {
        return ProjectOnboarding::Keep(sel.to_string());
    }
    match projects {
        [] => ProjectOnboarding::None,
        [one] => ProjectOnboarding::AutoSelect(one.clone()),
        _ => ProjectOnboarding::Choose(projects.to_vec()),
    }
}

fn print_repository_line(out: Output, entry: &ProjectTaskRepositorySummary) {
    let names: Vec<&str> = entry
        .tasks
        .iter()
        .filter(|task| task.active)
        .map(|task| task.name.as_str())
        .collect();
    out.human(format!("{}: {}", entry.repository, names.join(", ")));
    match (&entry.last_sync_error, &entry.last_applied_commit_hash) {
        (Some(error), _) => out.human(format!("  The last sync failed: {error}")),
        _ if entry.last_sync_failed => {
            out.human("  The last sync failed. Members who can edit tasks can see the reason.");
        }
        (None, Some(commit)) => {
            out.human(format!("  Tasks match gradient.toml at commit {commit}."));
        }
        (None, None) => out.human(
            "  The first sync is still to come. Push to the default branch or run `gradient project task-repository sync`.",
        ),
    }
    if let Some(commit) = &entry.last_failed_commit_hash {
        out.human(format!("  The commit of the failed sync is {commit}."));
    }
    if !entry.sync_on_push {
        out.human(
            "  A push doesn't start a sync. There are no connections that receive events from this repository.",
        );
    }
}

async fn find_repository_by_arg(
    client: &Client,
    project: &str,
    argument: &str,
    out: Output,
) -> ProjectTaskRepositorySummary {
    client
        .projects()
        .list_project_task_repositories(project)
        .await
        .unwrap_or_else(|e| out.fail(e))
        .into_iter()
        .find(|entry| {
            let url = entry.repository.trim_end_matches('/');
            let url = url.strip_suffix(".git").unwrap_or(url);
            entry.id.to_string() == argument
                || entry.repository == argument
                || url == argument
                || url
                    .rsplit(['/', ':'])
                    .next()
                    .is_some_and(|name| name.eq_ignore_ascii_case(argument))
        })
        .unwrap_or_else(|| {
            out.err(
                ExitKind::Usage,
                format!(
                    "This project has no repository named {argument}. Check the name with `gradient project task-repository list`."
                ),
            )
        })
}

async fn run_task_repo_subcommand(
    client: &Client,
    project: &str,
    cmd: ProjectTaskRepoCommands,
    out: Output,
) {
    let projects = client.projects();
    let connection_id = async |reference: Option<String>| match reference {
        Some(reference) => Some(
            resolve_git_host_connection_available_to_project(client, project, &reference, out)
                .await,
        ),
        None => None,
    };
    let saved = match cmd {
        ProjectTaskRepoCommands::List => {
            let entries = projects
                .list_project_task_repositories(project)
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&entries);
            if entries.is_empty() {
                out.human("The project has no repositories with task definitions.");
            }
            for entry in &entries {
                print_repository_line(out, entry);
            }
            return;
        }
        ProjectTaskRepoCommands::Sync { repository } => {
            let entry = find_repository_by_arg(client, project, &repository, out).await;
            let outcome = projects
                .sync_tasks(project, &entry.id.to_string())
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&outcome);
            for (change, names) in [
                ("Created", &outcome.created_tasks),
                ("Updated", &outcome.updated_tasks),
                ("Deactivated", &outcome.deactivated_tasks),
            ] {
                if !names.is_empty() {
                    out.human(format!("{change}: {}", names.join(", ")));
                }
            }
            out.human(format!(
                "Tasks match gradient.toml at commit {}.",
                outcome.commit_hash
            ));
            return;
        }
        ProjectTaskRepoCommands::Remove { repository } => {
            let entry = find_repository_by_arg(client, project, &repository, out).await;
            projects
                .delete_project_git_repo(project, &entry.id.to_string())
                .await
                .unwrap_or_else(|e| out.fail(e));
            out.ok(&serde_json::json!({"deleted": true, "repository": entry.repository}));
            out.human("Removed the repository. Its tasks stay in the project.");
            return;
        }
        ProjectTaskRepoCommands::Add {
            repository,
            git_host_connection,
        } => {
            let git_host_connection = connection_id(git_host_connection).await;
            projects
                .add_project_git_repository(
                    project,
                    AddRepositoryRequest {
                        repository,
                        git_host_connection,
                    },
                )
                .await
        }
        ProjectTaskRepoCommands::Update {
            repository,
            git_host_connection,
            no_git_host_connection: _,
        } => {
            let entry = find_repository_by_arg(client, project, &repository, out).await;
            let git_host_connection = connection_id(git_host_connection).await;
            projects
                .set_git_repo_host_connection(
                    project,
                    &entry.id.to_string(),
                    PatchProjectRepositoryGitHostRequest {
                        git_host_connection,
                    },
                )
                .await
        }
    };
    let entry = saved.unwrap_or_else(|e| out.fail(e));
    out.ok(&entry);
    print_repository_line(out, &entry);
}

#[cfg(test)]
mod tests {
    use super::{ProjectOnboarding, decide_project_onboarding};

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_projects_yields_none() {
        assert_eq!(
            decide_project_onboarding(&[], None),
            ProjectOnboarding::None
        );
    }

    #[test]
    fn single_project_auto_selects() {
        assert_eq!(
            decide_project_onboarding(&v(&["solo"]), None),
            ProjectOnboarding::AutoSelect("solo".into())
        );
    }

    #[test]
    fn multiple_projects_prompt_choice() {
        assert_eq!(
            decide_project_onboarding(&v(&["a", "b"]), None),
            ProjectOnboarding::Choose(v(&["a", "b"]))
        );
    }

    #[test]
    fn valid_current_selection_is_kept() {
        assert_eq!(
            decide_project_onboarding(&v(&["a", "b"]), Some("b")),
            ProjectOnboarding::Keep("b".into())
        );
    }

    #[test]
    fn stale_current_selection_falls_through() {
        assert_eq!(
            decide_project_onboarding(&v(&["a"]), Some("c")),
            ProjectOnboarding::AutoSelect("a".into())
        );
    }
}
