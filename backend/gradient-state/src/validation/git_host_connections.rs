/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::helpers::{EntityLookup, ErrorCollector};
use crate::config::StateConfiguration;
use gradient_types::git_host::{
    GitHostConnectionOwner, GitHostType, MissingGitHostConnectionSetting,
};
use gradient_types::input::check_index_name;
use gradient_util::http_base_url::{ValidatedHttpBaseUrl, urls_differ_in_scheme_host_or_port};
use std::collections::HashSet;

pub(super) fn validate(lookup: &EntityLookup, errors: &mut ErrorCollector) {
    let mut seen: HashSet<(GitHostConnectionOwner, &str)> = HashSet::new();
    let mut ids_seen: HashSet<uuid::Uuid> = HashSet::new();
    for (label, connection) in &lookup.config.git_host_connections {
        let field = |key: &str| format!("git_host_connections.{label}.{key}");
        errors.record_input_error_at_field(field("name"), check_index_name(&connection.name));

        if let Some(id) = &connection.id {
            match id.trim().parse::<uuid::Uuid>() {
                Ok(parsed) if !ids_seen.insert(parsed) => errors.push(
                    field("id"),
                    format!("Connection ID '{}' to the git host is a duplicate.", id),
                ),
                Ok(_) => {}
                Err(_) => errors.push(field("id"), format!("Invalid UUID '{}'", id)),
            }
        }

        let owner = match connection.owner.parse::<GitHostConnectionOwner>() {
            Ok(owner) => Some(owner),
            Err(message) => {
                errors.push(field("owner"), message);
                None
            }
        };
        match &owner {
            Some(GitHostConnectionOwner::Project { name }) if !lookup.project_exists(name) => {
                errors.push(field("owner"), format!("Project '{}' does not exist", name));
            }
            Some(GitHostConnectionOwner::Team { name }) if !lookup.team_exists(name) => {
                errors.push(field("owner"), format!("Team '{}' does not exist", name));
            }
            _ => {}
        }
        if let Some(owner) = &owner
            && !seen.insert((owner.clone(), connection.name.as_str()))
        {
            errors.push(
                field("name"),
                format!(
                    "Connection name '{}' to the git host is a duplicate for owner '{}'.",
                    connection.name, owner
                ),
            );
        }

        if !lookup.creator_is_blank_or_user_exists(&connection.created_by) {
            errors.push(
                field("created_by"),
                format!("User '{}' does not exist", connection.created_by),
            );
        }

        let git_host_type = connection.git_host_type();
        if git_host_type.is_none() {
            errors.push(
                field("git_host_type"),
                format!(
                    "Invalid git_host_type '{}': expected gitea/forgejo/gitlab/github",
                    connection.git_host_type
                ),
            );
        }

        if connection.oauth2_sign_in {
            if connection.access_token_file.is_some() {
                errors.push(
                    field("access_token_file"),
                    "Delete `access_token_file`. A connection with `oauth2_sign_in` receives an access token from the Sign in button on the page of Git host connections for the project.",
                );
            }
            if !matches!(
                git_host_type,
                None | Some(GitHostType::Gitea | GitHostType::Forgejo)
            ) {
                errors.push(
                    field("git_host_type"),
                    "oauth2_sign_in needs git_host_type 'gitea' or 'forgejo'.",
                );
            }
            if !matches!(owner, None | Some(GitHostConnectionOwner::Project { .. })) {
                errors.push(
                    field("owner"),
                    "oauth2_sign_in needs an owner in the 'project/<name>' form. Perform the sign-in on the Git host connection page for that project.",
                );
            }
        }

        let is_github = git_host_type == Some(GitHostType::GitHub);
        match connection.address().map(|address| address.base_url) {
            Some(Some(base_url)) => {
                if let Err(e) = base_url.parse::<ValidatedHttpBaseUrl>() {
                    errors.push(field("base_url"), format!("Invalid base_url: {e}"));
                }
            }
            Some(None) if !is_github => {
                errors.push(
                    field("base_url"),
                    "Connections to Gitea or Forgejo need a base_url, the http or https address of the Git host.",
                );
            }
            _ => {}
        }
        if let Err(e) = gradient_types::git_host::normalize_allowed_repository_hosts(
            connection.allowed_repository_hosts.clone(),
        ) {
            errors.push(field("allowed_repository_hosts"), e.to_string());
        }
        if is_github && connection.installation_id.is_none_or(|id| id <= 0) {
            errors.push(
                field("installation_id"),
                "git_host_type 'github' requires a positive installation_id",
            );
        }
        if is_github
            && connection
                .account_login
                .as_deref()
                .is_none_or(|login| login.trim().is_empty())
        {
            errors.push(
                field("account_login"),
                "The git_host_type 'github' needs the account_login of the installation. Only repositories that belong to that account fit this connection.",
            );
        }
        let capabilities = connection.capabilities();
        if let Err(missing) = capabilities.check() {
            let (key, message) = match missing {
                MissingGitHostConnectionSetting::Capability => (
                    "receives_events",
                    "Enable `receives_events`, `reports_status`, or both.",
                ),
                MissingGitHostConnectionSetting::BaseUrlOrAccessTokenForStatus => (
                    if capabilities.has_base_url {
                        "access_token_file"
                    } else {
                        "base_url"
                    },
                    "Provide base_url and access_token_file for reports_status.",
                ),
                MissingGitHostConnectionSetting::WebhookSecretForEvents => (
                    "secret_file",
                    "Provide `secret_file` with the webhook secret for `receives_events`, or set `receives_events = false`.",
                ),
            };
            errors.push(field(key), message);
        }
        if connection.auto_add_project.is_some() && !is_github {
            errors.push(
                field("auto_add_project"),
                "Only connections with git_host_type 'github' can set auto_add_project.",
            );
        }
        if let Some(defaults) = &connection.auto_add_task_defaults {
            if !is_github {
                errors.push(
                    field("auto_add_task_defaults"),
                    "Only connections with git_host_type 'github' can change auto_add_task_defaults.",
                );
            }
            if let Err(e) = defaults.to_auto_added_task_defaults() {
                errors.push(field("auto_add_task_defaults"), e.to_string());
            }
        }
        if connection.installation_id.is_some()
            && !(is_github && owner == Some(GitHostConnectionOwner::Instance))
        {
            errors.push(
                field("installation_id"),
                "Set owner to 'instance' and git_host_type to 'github' for installation_id.",
            );
        }
    }
}

pub(super) fn validate_oauth2_sign_in(
    config: &StateConfiguration,
    instance_base_url: Option<&str>,
    errors: &mut ErrorCollector,
) {
    for (label, connection) in &config.git_host_connections {
        if !connection.oauth2_sign_in {
            continue;
        }
        let Some(instance) = instance_base_url else {
            errors.push(
                format!("git_host_connections.{label}.oauth2_sign_in"),
                "oauth2_sign_in needs the OAuth2 application of this server. Configure `services.gradient.giteaApp`.",
            );
            continue;
        };
        let base_url = connection.base_url.as_deref().map(str::trim);
        if base_url.is_some_and(|url| urls_differ_in_scheme_host_or_port(url, instance)) {
            errors.push(
                format!("git_host_connections.{label}.base_url"),
                format!(
                    "The `oauth2_sign_in` option needs a `base_url` with the scheme, host and port of the OAuth2 application instance \"{instance}\"."
                ),
            );
        }
    }
}
