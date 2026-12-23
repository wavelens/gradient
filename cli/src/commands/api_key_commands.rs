/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::logged_in_user_account_group_commands::{
    parse_name_and_permissions, print_api_key_list_for_humans, to_cache_permissions,
};
use crate::commands::mcp_command_run_decisions::{
    McpToolCommandPermission::McpToolMayRunCommand,
    UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES,
};
use crate::input::{client_from_config, confirm_change};
use crate::output::{ExitKind, Output};
use clap::{Args, Subcommand};
use connector::Client;
use connector::api::{
    ApiKeyCachePermission, ApiKeyInfo, CreateApiKeyRequest, PatchApiKeyRequest, ProjectPermissions,
};
use connector::api_keys::ProjectOrCacheOwner;
use std::num::NonZeroU32;

#[derive(Subcommand, Debug)]
pub enum ApiKeySubcommands<OwnerArgs: Args> {
    /// List the API keys
    #[command(add = McpToolMayRunCommand)]
    List {
        #[command(flatten)]
        owner: OwnerArgs,
    },
    /// Create an API key and print it once. The API can't show the key again.
    #[command(add = UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES)]
    Create {
        #[command(flatten)]
        owner: OwnerArgs,
        /// Name of the API key. The frontend can display this name as the initiator of actions such as build requests over SSH.
        name: String,
        /// Permission on the owning project or cache. Repeat the flag to grant more.
        #[arg(long = "permission")]
        permissions: Vec<String>,
        /// Cache permissions on a cache linked to the project, written as NAME:permission,permission. Repeatable
        #[arg(long = "named-cache-permission", value_parser = parse_name_and_permissions)]
        named_cache_permission: Vec<(String, Vec<String>)>,
        /// Expire the key after this number of days
        #[arg(long)]
        expires_in_days: Option<NonZeroU32>,
        /// Accept keys only from this IP address or CIDR range. Use the flag more than once.
        #[arg(long = "allowed-ip")]
        allowed_ips: Vec<String>,
    },
    /// Edit the API key. The given permissions, cache entries or IP addresses replace the current ones.
    #[command(add = UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES)]
    Edit {
        #[command(flatten)]
        owner: OwnerArgs,
        /// API key name or ID
        key: String,
        /// New Name
        #[arg(long)]
        name: Option<String>,
        /// Permission on the owning project or cache. Repeat the flag to grant more.
        #[arg(long = "permission")]
        permissions: Vec<String>,
        /// Cache permissions on a cache linked to the project, written as NAME:permission,permission. Repeatable
        #[arg(long = "named-cache-permission", value_parser = parse_name_and_permissions)]
        named_cache_permission: Vec<(String, Vec<String>)>,
        /// Accept keys only from this IP address or CIDR range. Use the flag more than once.
        #[arg(long = "allowed-ip")]
        allowed_ips: Vec<String>,
    },
    /// Revoke the API key. Revoked keys remain in the list for the audit trail.
    #[command(add = UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES)]
    Revoke {
        #[command(flatten)]
        owner: OwnerArgs,
        /// API key name or ID
        key: String,
        /// Continue without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Replace the API key with a new one and print it once. The old key stops working.
    #[command(add = UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES)]
    Regenerate {
        #[command(flatten)]
        owner: OwnerArgs,
        /// API key name or ID
        key: String,
    },
    /// Delete the API key
    #[command(add = UNAVAILABLE_BECAUSE_COMMAND_REVEALS_OR_SETS_SECRET_VALUES)]
    Delete {
        #[command(flatten)]
        owner: OwnerArgs,
        /// API key name or ID
        key: String,
        /// Delete without a confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

struct OwnTargetPermissions {
    projects: Option<Vec<ProjectPermissions>>,
    caches: Option<Vec<ApiKeyCachePermission>>,
}

fn own_target_permissions(
    owner: &ProjectOrCacheOwner,
    permissions: Vec<String>,
    named_cache_permission: Vec<(String, Vec<String>)>,
) -> OwnTargetPermissions {
    let named_caches =
        (!named_cache_permission.is_empty()).then(|| to_cache_permissions(named_cache_permission));
    match owner {
        ProjectOrCacheOwner::Project(project) => OwnTargetPermissions {
            projects: (!permissions.is_empty()).then(|| {
                vec![ProjectPermissions {
                    project: project.clone(),
                    permissions,
                }]
            }),
            caches: named_caches,
        },
        ProjectOrCacheOwner::Cache(cache) => {
            let own = (!permissions.is_empty()).then(|| ApiKeyCachePermission {
                cache: cache.clone(),
                permissions,
            });
            let caches: Vec<_> = own
                .into_iter()
                .chain(named_caches.into_iter().flatten())
                .collect();
            OwnTargetPermissions {
                projects: None,
                caches: (!caches.is_empty()).then_some(caches),
            }
        }
    }
}

async fn find_api_key_by_id_or_name(
    client: &Client,
    owner: &ProjectOrCacheOwner,
    key: &str,
    out: Output,
) -> ApiKeyInfo {
    let keys = client
        .owned_api_keys()
        .list(owner)
        .await
        .unwrap_or_else(|e| out.fail(e));
    keys.iter()
        .find(|candidate| candidate.id == key)
        .or_else(|| keys.iter().find(|candidate| candidate.name == key))
        .cloned()
        .unwrap_or_else(|| {
            out.err(
                ExitKind::Usage,
                format!("No API key with name or ID '{key}'."),
            )
        })
}

fn print_new_token(out: Output, token: String) {
    out.ok(&serde_json::json!({"token": token}));
    out.human("Copy the API key now. This key doesn't show again.");
    out.human(token);
}

pub async fn run_api_key_subcommand<OwnerArgs: Args>(
    cmd: ApiKeySubcommands<OwnerArgs>,
    owner_of: impl Fn(&OwnerArgs) -> ProjectOrCacheOwner,
    out: Output,
) {
    let client = client_from_config(out);
    let keys = client.owned_api_keys();
    match cmd {
        ApiKeySubcommands::List { owner } => match keys.list(&owner_of(&owner)).await {
            Ok(list) => {
                out.ok(&list);
                print_api_key_list_for_humans(out, &list);
            }
            Err(e) => out.fail(e),
        },
        ApiKeySubcommands::Create {
            owner,
            name,
            permissions,
            named_cache_permission,
            expires_in_days,
            allowed_ips,
        } => {
            let owner = owner_of(&owner);
            let targets = own_target_permissions(&owner, permissions, named_cache_permission);
            let request = CreateApiKeyRequest {
                name,
                permissions: Vec::new(),
                cache_permissions: Vec::new(),
                expires_in_days: expires_in_days.map(NonZeroU32::get),
                projects: targets.projects.unwrap_or_default(),
                caches: targets.caches.unwrap_or_default(),
                allowed_ips: (!allowed_ips.is_empty()).then_some(allowed_ips),
            };
            match keys.create(&owner, request).await {
                Ok(token) => print_new_token(out, token),
                Err(e) => out.fail(e),
            }
        }
        ApiKeySubcommands::Edit {
            owner,
            key,
            name,
            permissions,
            named_cache_permission,
            allowed_ips,
        } => {
            let owner = owner_of(&owner);
            let key = find_api_key_by_id_or_name(&client, &owner, &key, out).await;
            let targets = own_target_permissions(&owner, permissions, named_cache_permission);
            let request = PatchApiKeyRequest {
                name,
                permissions: None,
                cache_permissions: None,
                projects: targets.projects,
                caches: targets.caches,
                allowed_ips: (!allowed_ips.is_empty()).then_some(allowed_ips),
            };
            match keys.edit(&owner, &key.id, request).await {
                Ok(updated) => {
                    out.ok(&updated);
                    out.human("API key update succeeded.");
                }
                Err(e) => out.fail(e),
            }
        }
        ApiKeySubcommands::Revoke { owner, key, yes } => {
            let owner = owner_of(&owner);
            let key = find_api_key_by_id_or_name(&client, &owner, &key, out).await;
            if !confirm_change(&format!("Revoke API key '{}'?", key.name), yes, out) {
                return;
            }
            match keys.revoke(&owner, &key.id).await {
                Ok(message) => {
                    out.ok(&serde_json::json!({"revoked": true, "id": key.id, "message": message}));
                    out.human(format!("{message}."));
                }
                Err(e) => out.fail(e),
            }
        }
        ApiKeySubcommands::Regenerate { owner, key } => {
            let owner = owner_of(&owner);
            let key = find_api_key_by_id_or_name(&client, &owner, &key, out).await;
            match keys.regenerate(&owner, &key.id).await {
                Ok(token) => print_new_token(out, token),
                Err(e) => out.fail(e),
            }
        }
        ApiKeySubcommands::Delete { owner, key, yes } => {
            let owner = owner_of(&owner);
            let key = find_api_key_by_id_or_name(&client, &owner, &key, out).await;
            if !confirm_change(&format!("Delete API key '{}'?", key.name), yes, out) {
                return;
            }
            match keys.delete(&owner, &key.id).await {
                Ok(message) => {
                    out.ok(&serde_json::json!({"deleted": true, "id": key.id, "message": message}));
                    out.human(format!("{message}."));
                }
                Err(e) => out.fail(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_key_permissions_target_the_project_and_named_caches() {
        let targets = own_target_permissions(
            &ProjectOrCacheOwner::Project("web".into()),
            vec!["triggerEvaluation".into()],
            vec![("main".into(), vec!["readStore".into()])],
        );

        let projects = targets.projects.expect("project entries");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].project, "web");
        assert_eq!(projects[0].permissions, ["triggerEvaluation"]);
        let caches = targets.caches.expect("cache entries");
        assert_eq!(caches.len(), 1);
        assert_eq!(caches[0].cache, "main");
    }

    #[test]
    fn cache_key_permissions_target_the_cache() {
        let targets = own_target_permissions(
            &ProjectOrCacheOwner::Cache("main".into()),
            vec!["writeStore".into()],
            Vec::new(),
        );

        assert!(targets.projects.is_none());
        let caches = targets.caches.expect("cache entries");
        assert_eq!(caches.len(), 1);
        assert_eq!(caches[0].cache, "main");
        assert_eq!(caches[0].permissions, ["writeStore"]);
    }

    #[test]
    fn project_key_with_only_named_caches_keeps_its_project_permissions() {
        let targets = own_target_permissions(
            &ProjectOrCacheOwner::Project("web".into()),
            Vec::new(),
            vec![("main".into(), vec!["readStore".into()])],
        );

        assert!(targets.projects.is_none());
        assert_eq!(targets.caches.expect("cache entries")[0].cache, "main");
    }

    #[test]
    fn project_key_with_only_project_permissions_keeps_its_cache_entries() {
        let targets = own_target_permissions(
            &ProjectOrCacheOwner::Project("web".into()),
            vec!["triggerEvaluation".into()],
            Vec::new(),
        );

        assert_eq!(targets.projects.expect("project entries")[0].project, "web");
        assert!(targets.caches.is_none());
    }
}
