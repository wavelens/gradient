/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::config::*;
use crate::error::{CliError, FileAction};
use crate::input::{ask_for_input, ask_for_password, client_from_config, confirm_change};
use crate::output::{ExitKind, Output};
use clap::Subcommand;
use connector::Client;
use connector::api::{
    ApiKeyCachePermission, ApiKeyInfo, ApiKeyPermissionsResponse, CreateApiKeyRequest,
    CreateSshKeyRequest, DeleteUserRequest, PatchApiKeyRequest, ProjectPermissions,
};
use std::num::NonZeroU32;
use std::path::PathBuf;

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Manage SSH keys for login to the Nix daemon.
    SshPublicKeys {
        #[command(subcommand)]
        cmd: SshKeyCommands,
    },
    /// Management of API Keys
    ApiKeys {
        #[command(subcommand)]
        cmd: LoggedInUserApiKeyCommands,
    },
    /// Manage Login Sessions
    ActiveLoginSessions {
        #[command(subcommand)]
        cmd: LoggedInUserSessionCommands,
    },
    /// Manage projects, caches and team invitations
    Invitations {
        #[command(subcommand)]
        cmd: InvitationCommands,
    },
    /// Manage the accounts of login providers that are linked to this account.
    LinkedExternalLoginAccounts {
        #[command(subcommand)]
        cmd: LinkedLoginProviderIdentityCommands,
    },
    /// Print the settings of the account
    PrintAccountSettings,
    /// Delete the logged-in account and all account data completely. Then log out.
    DeleteAccount {
        /// Current password. Required together with `--json` for accounts that have a password.
        #[arg(long)]
        password: Option<String>,
        /// Enter the username again as confirmation. Accounts without a password require the username together with `--json`.
        #[arg(long = "confirm-username", conflicts_with = "password")]
        confirm_username: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum SshKeyCommands {
    /// List SSH Keys
    List,
    /// Add a Public Key for SSH
    Add {
        /// Key name
        name: String,
        /// OpenSSH public key (such as the contents of ~/.ssh/id_ed25519.pub)
        #[arg(required_unless_present = "file", conflicts_with = "file")]
        public_key: Option<String>,
        /// Read the public key from this file
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Delete SSH Key
    Delete {
        /// SSH key ID from `list`
        id: String,
        /// Delete without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum LoggedInUserApiKeyCommands {
    /// Show the API Keys
    List,
    /// Create an API key. The key can only appear once. The API can't show the key again.
    Create {
        /// Name of the API key
        name: String,
        /// Permissions to grant in all projects. Repeat the option to grant more. `permissions` lists all of them.
        #[arg(long = "permission")]
        permissions: Vec<String>,
        /// Cache permission to grant on every cache. Repeatable. See `permissions` for all of them.
        #[arg(long = "cache-permission")]
        cache_permissions: Vec<String>,
        /// Permissions on one project, written as NAME:permission,permission. Repeatable
        #[arg(long = "project-permission", value_parser = parse_name_and_permissions)]
        project_permission: Vec<(String, Vec<String>)>,
        /// Cache permissions on one cache, written as NAME:permission,permission. Repeatable
        #[arg(long = "named-cache-permission", value_parser = parse_name_and_permissions)]
        named_cache_permission: Vec<(String, Vec<String>)>,
        /// Expire the key after this number of days
        #[arg(long)]
        expires_in_days: Option<NonZeroU32>,
        /// Accept keys only from this IP address or CIDR range. Use the flag more than once.
        #[arg(long = "allowed-ip")]
        allowed_ips: Vec<String>,
    },
    /// Edit the API key. The given permissions, cache permissions, project or cache entries, or IP addresses replace the current ones.
    Edit {
        /// API key name or ID
        key: String,
        /// New Name
        #[arg(long)]
        name: Option<String>,
        /// Permissions to grant in all projects. Repeat the option to grant more. `permissions` lists all of them.
        #[arg(long = "permission")]
        permissions: Vec<String>,
        /// Cache permission to grant on every cache. Repeatable. See `permissions` for all of them.
        #[arg(long = "cache-permission")]
        cache_permissions: Vec<String>,
        /// Permissions on one project, written as NAME:permission,permission. Repeatable
        #[arg(long = "project-permission", value_parser = parse_name_and_permissions)]
        project_permission: Vec<(String, Vec<String>)>,
        /// Cache permissions on one cache, written as NAME:permission,permission. Repeatable
        #[arg(long = "named-cache-permission", value_parser = parse_name_and_permissions)]
        named_cache_permission: Vec<(String, Vec<String>)>,
        /// Accept keys only from this IP address or CIDR range. Use the flag more than once.
        #[arg(long = "allowed-ip")]
        allowed_ips: Vec<String>,
    },
    /// Revoke the API key. Revoked keys remain in the list for the audit trail.
    Revoke {
        /// API key name or ID
        key: String,
        /// Continue without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Delete API key
    Delete {
        /// API key name or ID
        key: String,
        /// Delete without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// List the permissions that an API key can grant
    Permissions,
}

#[derive(Subcommand, Debug)]
pub enum LoggedInUserSessionCommands {
    /// List of Active Sessions
    List {
        /// Page number (first page is 1)
        #[arg(long)]
        page: Option<u64>,
        /// Sessions per page (max 100)
        #[arg(long = "per-page")]
        per_page: Option<u64>,
    },
    /// Revoke the session and sign out the device.
    Revoke {
        /// Session ID from `list`
        id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum InvitationCommands {
    /// List pending invitations
    List,
    /// Accept an invitation
    Accept {
        /// Invitation token from `list`
        token: String,
    },
    /// Decline Invitation
    Decline {
        /// Invitation token from `list`
        token: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum LinkedLoginProviderIdentityCommands {
    /// Show a list of login providers and the link state of each one.
    List,
    /// Unlink the account of a login provider
    Disconnect {
        /// ID of the login provider from `list`
        provider: String,
    },
}

pub async fn handle(cmd: Commands, out: Output) {
    let client = client_from_config(out);
    let user = client.user();

    match cmd {
        Commands::SshPublicKeys { cmd } => match cmd {
            SshKeyCommands::List => match user.get_ssh_keys().await {
                Ok(keys) => {
                    out.ok(&keys);
                    if keys.is_empty() {
                        out.human("No SSH keys.");
                    }
                    for key in keys {
                        out.human(format!("{}: {} {}", key.id, key.name, key.fingerprint));
                    }
                }
                Err(e) => out.fail(e),
            },
            SshKeyCommands::Add {
                name,
                public_key,
                file,
            } => {
                let public_key = match (public_key, file) {
                    (Some(key), _) => key,
                    (None, Some(path)) => std::fs::read_to_string(&path)
                        .unwrap_or_else(|source| {
                            out.fail(CliError::File {
                                action: FileAction::Read,
                                path,
                                reason: source,
                            })
                        })
                        .trim()
                        .to_owned(),
                    (None, None) => out.fail(CliError::MissingArgument("PUBLIC_KEY")),
                };
                match user
                    .add_user_ssh_key(CreateSshKeyRequest { name, public_key })
                    .await
                {
                    Ok(key) => {
                        out.ok(&key);
                        out.human("Added an SSH key.");
                    }
                    Err(e) => out.fail(e),
                }
            }
            SshKeyCommands::Delete { id, yes } => {
                if !confirm_change(&format!("Delete SSH key {id}?"), yes, out) {
                    return;
                }
                match user.delete_user_ssh_key(&id).await {
                    Ok(_) => {
                        out.ok(&serde_json::json!({"deleted": true, "id": id}));
                        out.human("SSH key deleted.");
                    }
                    Err(e) => out.fail(e),
                }
            }
        },

        Commands::ApiKeys { cmd } => {
            match cmd {
                LoggedInUserApiKeyCommands::List => match user.keys().await {
                    Ok(keys) => {
                        out.ok(&keys);
                        print_api_key_list_for_humans(out, &keys);
                    }
                    Err(e) => out.fail(e),
                },
                LoggedInUserApiKeyCommands::Create {
                    name,
                    permissions,
                    cache_permissions,
                    expires_in_days,
                    project_permission,
                    named_cache_permission,
                    allowed_ips,
                } => {
                    match user
                        .create_key(CreateApiKeyRequest {
                            name,
                            permissions,
                            cache_permissions,
                            expires_in_days: expires_in_days.map(NonZeroU32::get),
                            projects: to_project_permissions(project_permission),
                            caches: to_cache_permissions(named_cache_permission),
                            allowed_ips: (!allowed_ips.is_empty()).then_some(allowed_ips),
                        })
                        .await
                    {
                        Ok(token) => {
                            out.ok(&serde_json::json!({"token": token}));
                            out.human(
                                "Copy the API key now. This key is not available after this:",
                            );
                            out.human(token);
                        }
                        Err(e) => out.fail(e),
                    }
                }
                LoggedInUserApiKeyCommands::Edit {
                    key,
                    name,
                    permissions,
                    cache_permissions,
                    project_permission,
                    named_cache_permission,
                    allowed_ips,
                } => {
                    let key = find_user_api_key_by_id_or_name(&client, &key, out).await;
                    match user
                        .edit_api_key(
                            &key.id,
                            PatchApiKeyRequest {
                                name,
                                permissions: (!permissions.is_empty()).then_some(permissions),
                                cache_permissions: (!cache_permissions.is_empty())
                                    .then_some(cache_permissions),
                                projects: (!project_permission.is_empty())
                                    .then(|| to_project_permissions(project_permission)),
                                caches: (!named_cache_permission.is_empty())
                                    .then(|| to_cache_permissions(named_cache_permission)),
                                allowed_ips: (!allowed_ips.is_empty()).then_some(allowed_ips),
                            },
                        )
                        .await
                    {
                        Ok(updated) => {
                            out.ok(&updated);
                            out.human("API key update succeeded.");
                        }
                        Err(e) => out.fail(e),
                    }
                }
                LoggedInUserApiKeyCommands::Revoke { key, yes } => {
                    let key = find_user_api_key_by_id_or_name(&client, &key, out).await;
                    if !confirm_change(&format!("Revoke API key '{}'?", key.name), yes, out) {
                        return;
                    }
                    match user.revoke_key(&key.id).await {
                        Ok(message) => {
                            out.ok(&serde_json::json!({"revoked": true, "id": key.id, "message": message}));
                            out.human(format!("{message}."));
                        }
                        Err(e) => out.fail(e),
                    }
                }
                LoggedInUserApiKeyCommands::Delete { key, yes } => {
                    let key = find_user_api_key_by_id_or_name(&client, &key, out).await;
                    if !confirm_change(&format!("Delete API key '{}'?", key.name), yes, out) {
                        return;
                    }
                    match user.delete_api_key_by_name(&key.name).await {
                        Ok(message) => {
                            out.ok(&serde_json::json!({"deleted": true, "id": key.id, "message": message}));
                            out.human(format!("{message}."));
                        }
                        Err(e) => out.fail(e),
                    }
                }
                LoggedInUserApiKeyCommands::Permissions => match user.key_permissions().await {
                    Ok(catalogue) => {
                        out.ok(&catalogue);
                        print_api_key_permission_catalogue_for_humans(out, &catalogue);
                    }
                    Err(e) => out.fail(e),
                },
            }
        }

        Commands::ActiveLoginSessions { cmd } => match cmd {
            LoggedInUserSessionCommands::List { page, per_page } => {
                match user.list_sessions(page, per_page).await {
                    Ok(sessions) => {
                        out.ok(&sessions);
                        for session in &sessions.items {
                            let current = if session.current { " (current)" } else { "" };
                            let cli_browser_sign_in_session_suffix =
                                if session.is_cli_device_sign_in_session {
                                    " (CLI Sign-In)"
                                } else {
                                    ""
                                };
                            out.human(format!(
                                "{}: {} {}{current}{cli_browser_sign_in_session_suffix}",
                                session.id,
                                session.last_used_at,
                                session.user_agent.as_deref().unwrap_or("-"),
                            ));
                        }
                        out.human(format!(
                            "page {} ({} per page, total {})",
                            sessions.page, sessions.per_page, sessions.total
                        ));
                    }
                    Err(e) => out.fail(e),
                }
            }
            LoggedInUserSessionCommands::Revoke { id } => match user.delete_session(&id).await {
                Ok(message) => {
                    out.ok(&serde_json::json!({"revoked": true, "id": id}));
                    out.human(format!("{message}."));
                }
                Err(e) => out.fail(e),
            },
        },

        Commands::Invitations { cmd } => {
            let result = match cmd {
                InvitationCommands::List => {
                    match user.list_requests_awaiting_my_decision().await {
                        Ok(requests) => {
                            let invites = requests.invites;
                            out.ok(&invites);
                            if invites.is_empty() {
                                out.human("No pending invitations.");
                            }
                            for invite in invites {
                                out.human(format!(
                                    "{} {} as {} from {}: {}",
                                    invite.kind,
                                    invite.scope,
                                    invite.role,
                                    invite.invited_by,
                                    invite.token
                                ));
                            }
                        }
                        Err(e) => out.fail(e),
                    }
                    return;
                }
                InvitationCommands::Accept { token } => user.accept_user_invite(&token).await,
                InvitationCommands::Decline { token } => user.decline_user_invite(&token).await,
            };
            match result {
                Ok(message) => {
                    out.ok(&serde_json::json!({"message": message}));
                    out.human(format!("{message}."));
                }
                Err(e) => out.fail(e),
            }
        }

        Commands::LinkedExternalLoginAccounts { cmd } => match cmd {
            LinkedLoginProviderIdentityCommands::List => match user.get_user_settings().await {
                Ok(settings) => {
                    out.ok(&settings.login_providers);
                    for provider in settings.login_providers {
                        out.human(format!(
                            "{} ({}): connected={}",
                            provider.id, provider.label, provider.connected
                        ));
                    }
                }
                Err(e) => out.fail(e),
            },
            LinkedLoginProviderIdentityCommands::Disconnect { provider } => {
                match user.disconnect_user_linked_login_provider(&provider).await {
                    Ok(message) => {
                        out.ok(&serde_json::json!({"disconnected": true, "provider": provider}));
                        out.human(format!("{message}."));
                    }
                    Err(e) => out.fail(e),
                }
            }
        },

        Commands::PrintAccountSettings => match user.get_user_settings().await {
            Ok(settings) => {
                out.ok(&settings);
                out.human(format!("Username: {}", settings.username));
                out.human(format!("Name: {}", settings.name));
                out.human(format!("Email: {}", settings.email));
                out.human(format!("Password: {}", settings.has_password));
                out.human(format!("Managed: {}", settings.managed));
            }
            Err(e) => out.fail(e),
        },

        Commands::DeleteAccount {
            password,
            confirm_username,
        } => {
            let body = match (password, confirm_username) {
                (Some(password), _) => DeleteUserRequest {
                    password: Some(password),
                    confirm_username: None,
                },
                (None, Some(username)) => DeleteUserRequest {
                    password: None,
                    confirm_username: Some(username),
                },
                (None, None) if out.is_json() => out.fail(CliError::MissingArgument("--password")),
                (None, None) => match user.get_user_settings().await {
                    Ok(settings) if settings.has_password => DeleteUserRequest {
                        password: Some(ask_for_password(out)),
                        confirm_username: None,
                    },
                    Ok(_) => DeleteUserRequest {
                        password: None,
                        confirm_username: Some(ask_for_input("Enter a username to confirm", out)),
                    },
                    Err(e) => out.fail(e),
                },
            };
            match user.delete_own_account(body).await {
                Ok(_) => {
                    set_value(ConfigKey::AuthToken, String::new(), true);
                    out.ok(&serde_json::json!({"deleted": true}));
                    out.human("Account deleted. Logged out.");
                }
                Err(e) => out.fail(e),
            }
        }
    }
}

async fn find_user_api_key_by_id_or_name(client: &Client, key: &str, out: Output) -> ApiKeyInfo {
    let keys = client.user().keys().await.unwrap_or_else(|e| out.fail(e));
    keys.iter()
        .find(|candidate| candidate.id == key)
        .or_else(|| keys.iter().find(|candidate| candidate.name == key))
        .cloned()
        .unwrap_or_else(|| {
            out.err(
                ExitKind::Usage,
                format!("No API keys have name or ID '{key}'."),
            )
        })
}

pub(crate) fn print_api_key_list_for_humans(out: Output, keys: &[ApiKeyInfo]) {
    if keys.is_empty() {
        out.human("No API key found.");
    }
    for key in keys {
        let revoked = if key.revoked_at.is_some() {
            " (revoked)"
        } else {
            ""
        };
        out.human(format!("{}: {}{revoked}", key.id, key.name));
        if !key.permissions.is_empty() {
            out.human(format!(
                "  Project permissions: {}",
                key.permissions.join(", ")
            ));
        }
        if !key.cache_permissions.is_empty() {
            out.human(format!(
                "  Cache permissions: {}",
                key.cache_permissions.join(", ")
            ));
        }
        for entry in &key.projects {
            out.human(format!(
                "  Project {}: {}",
                entry.project,
                entry.permissions.join(", ")
            ));
        }
        for entry in &key.caches {
            out.human(format!(
                "  Cache {}: {}",
                entry.cache,
                entry.permissions.join(", ")
            ));
        }
    }
}

fn print_api_key_permission_catalogue_for_humans(
    out: Output,
    catalogue: &ApiKeyPermissionsResponse,
) {
    let sections = [
        ("Project permissions", &catalogue.available_permissions),
        ("Cache permissions", &catalogue.available_cache),
        (
            "Server-wide permissions",
            &catalogue.server_wide_permissions,
        ),
    ];
    for (label, permissions) in sections {
        if permissions.is_empty() {
            continue;
        }
        out.human(format!("{label}:"));
        for permission in permissions {
            out.human(format!(
                "  {}: {}",
                permission.id, permission.permission_explanation
            ));
        }
    }
}

pub(crate) fn parse_name_and_permissions(value: &str) -> Result<(String, Vec<String>), String> {
    let malformed = || "Write the value as NAME:permission,permission.".to_string();
    let (name, permissions) = value.split_once(':').ok_or_else(malformed)?;
    let permissions: Vec<String> = permissions
        .split(',')
        .map(str::trim)
        .filter(|permission| !permission.is_empty())
        .map(String::from)
        .collect();
    if name.trim().is_empty() || permissions.is_empty() {
        return Err(malformed());
    }
    Ok((name.trim().to_string(), permissions))
}

fn to_project_permissions(entries: Vec<(String, Vec<String>)>) -> Vec<ProjectPermissions> {
    entries
        .into_iter()
        .map(|(project, permissions)| ProjectPermissions {
            project,
            permissions,
        })
        .collect()
}

pub(crate) fn to_cache_permissions(
    entries: Vec<(String, Vec<String>)>,
) -> Vec<ApiKeyCachePermission> {
    entries
        .into_iter()
        .map(|(cache, permissions)| ApiKeyCachePermission { cache, permissions })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::parse_name_and_permissions;

    #[test]
    fn a_name_and_permission_list_parses_into_a_trimmed_pair() {
        assert_eq!(
            parse_name_and_permissions("acme: viewProject,triggerEvaluation"),
            Ok((
                "acme".to_string(),
                vec!["viewProject".to_string(), "triggerEvaluation".to_string()]
            ))
        );
    }

    #[test]
    fn a_value_without_name_colon_or_permissions_is_refused() {
        for value in ["acme", ":viewProject", "acme:", "acme: , "] {
            assert!(parse_name_and_permissions(value).is_err(), "{value}");
        }
    }
}
