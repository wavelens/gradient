/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::helpers::{EntityLookup, ErrorCollector};
use crate::config::StateProject;
use gradient_types::https_git_url_host::{
    normalize_bare_https_git_host, normalize_git_credential_hosts,
};
use gradient_types::input::check_index_name;
use gradient_types::nix_channel::validate_nix_channel_name;
use std::collections::{BTreeMap, HashSet};

pub(super) fn validate(lookup: &EntityLookup, errors: &mut ErrorCollector) {
    let config = lookup.config;
    let mut project_ids_seen = HashSet::new();
    for project in config.projects.values() {
        errors.record_input_error_at_field(
            format!("projects.{}.name", project.name),
            check_index_name(&project.name),
        );
        if !lookup.creator_is_blank_or_user_exists(&project.created_by) {
            errors.push(
                format!("projects.{}.created_by", project.name),
                format!("User '{}' does not exist", project.created_by),
            );
        }

        errors.validate_optional_declared_uuid_and_record_duplicate_error(
            format!("projects.{}.id", project.name),
            "project",
            project.id.as_deref(),
            &mut project_ids_seen,
        );

        let declared_project_role_names: HashSet<&str> = config
            .roles
            .values()
            .filter(|r| r.project == project.name)
            .map(|r| r.name.as_str())
            .collect();
        let mut member_users_seen: HashSet<&str> = HashSet::new();
        for member in project.members.iter().flatten() {
            let builtin = matches!(member.role.as_str(), "Admin" | "Write" | "View");
            if !builtin && !declared_project_role_names.contains(member.role.as_str()) {
                errors.push(
                    format!("projects.{}.members.{}.role", project.name, member.user),
                    format!(
                        "Role '{}' not found for project '{}' (must be Admin/Write/View or a state-managed project role)",
                        member.role, project.name
                    ),
                );
            }
            if !member_users_seen.insert(member.user.as_str()) {
                errors.push(
                    format!("projects.{}.members.{}.user", project.name, member.user),
                    format!(
                        "Duplicate member entry for user '{}' in project '{}'",
                        member.user, project.name
                    ),
                );
            }
            if !lookup.user_exists(&member.user) {
                errors.push(
                    format!("projects.{}.members.{}.user", project.name, member.user),
                    format!("User '{}' does not exist", member.user),
                );
            }
        }

        validate_project_https_git_credentials(project, errors);
        validate_git_credential_hosts(project, errors);
        validate_project_nix_channel_names(project, errors);
    }
}

fn validate_project_nix_channel_names(project: &StateProject, errors: &mut ErrorCollector) {
    for name in project.nix_channels.iter().flat_map(BTreeMap::keys) {
        if let Err(error) = validate_nix_channel_name(name) {
            errors.push(
                format!("projects.{}.nix_channels.{name}", project.name),
                error.to_string(),
            );
        }
    }
}

fn validate_project_https_git_credentials(project: &StateProject, errors: &mut ErrorCollector) {
    let mut hosts_seen: HashSet<String> = HashSet::new();
    for (index, credential) in project.git_https_credentials.iter().enumerate() {
        let field = format!("projects.{}.git_https_credentials.{index}", project.name);
        let host = &credential.host;
        match normalize_bare_https_git_host(host).map(|normalized| hosts_seen.insert(normalized)) {
            Some(false) => errors.push(
                format!("{field}.host"),
                format!("Duplicate credentials for host '{host}'"),
            ),
            Some(true) => {}
            None => errors.push(
                format!("{field}.host"),
                invalid_git_host_error_message(host),
            ),
        }
        if credential.username.trim().is_empty() {
            errors.push(format!("{field}.username"), "Username can't be empty");
        }
        if credential.password_file.trim().is_empty() {
            errors.push(
                format!("{field}.password_file"),
                "password_file cannot be empty",
            );
        }
    }
}

fn validate_git_credential_hosts(project: &StateProject, errors: &mut ErrorCollector) {
    let hosts = project.git_credential_hosts.as_deref().unwrap_or_default();
    if let Err(host) = normalize_git_credential_hosts(hosts) {
        errors.push(
            format!("projects.{}.git_credential_hosts", project.name),
            invalid_git_host_error_message(&host),
        );
    }
}

pub(crate) fn invalid_git_host_error_message(host: &str) -> String {
    format!(
        "Host '{host}' is not a bare hostname with an optional port, like github.com or git.example.com:8443"
    )
}
