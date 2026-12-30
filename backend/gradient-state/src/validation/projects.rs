/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::helpers::{EntityLookup, ErrorCollector};
use super::tasks::{
    find_declared_git_host_connection_for_task, format_unknown_connection_name_error_message,
};
use crate::config::{CustomLicenseConfig, FilePatternConfig, LockFileReaderConfig, StateProject};
use gradient_db::project_git_repository::MAX_REPOSITORIES_PER_PROJECT;
use gradient_db::sbom::pgp_key_check::check_public_key;
use gradient_db::sbom::settings_checks::{
    check_contact, check_file_pattern, check_license_ref, check_name, check_pname,
    validate_reader_settings_json,
};
use gradient_db::sbom::settings_reads::MAX_SBOM_ENTRIES_PER_KIND;
use gradient_types::https_git_url_host::{
    normalize_bare_https_git_host, normalize_git_credential_hosts,
};
use gradient_types::input::{check_index_name, check_url_has_no_login};
use gradient_types::nix_channel::validate_nix_channel_name;
use gradient_types::{RepositoryUrl, task_name_prefix_from_url};
use std::collections::{BTreeMap, HashMap, HashSet};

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
        validate_project_sbom(project, errors);
        validate_project_task_repos(lookup, project, errors);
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

fn validate_project_sbom(project: &StateProject, errors: &mut ErrorCollector) {
    let sbom = &project.sbom;
    let option = format!("projects.{}.sbom", project.name);
    if let Some(manufacturer) = &sbom.manufacturer {
        let option = format!("{option}.manufacturer");
        let security_contact = manufacturer.security_contact.as_deref();
        let report_encryption_key = manufacturer.report_encryption_key.as_deref();
        for (field, checked) in [
            ("name", check_name("The name", &manufacturer.name).map(drop)),
            (
                "contact",
                check_contact("The contact", &manufacturer.contact).map(drop),
            ),
            (
                "security_contact",
                security_contact.map_or(Ok(()), |contact| {
                    check_contact("The security contact", contact).map(drop)
                }),
            ),
            (
                "report_encryption_key",
                report_encryption_key.map_or(Ok(()), |key| check_public_key(key).map(drop)),
            ),
        ] {
            errors.record_input_error_at_field(format!("{option}.{field}"), checked);
        }
    }
    for (list, length) in [
        ("custom_licenses", sbom.custom_licenses.len()),
        ("lock_file_parsers", sbom.lock_file_parsers.len()),
        ("file_patterns", sbom.file_patterns.len()),
    ] {
        if length > MAX_SBOM_ENTRIES_PER_KIND {
            let limit = MAX_SBOM_ENTRIES_PER_KIND;
            errors.push(
                format!("{option}.{list}"),
                format!("A project can have at most {limit} of these entries"),
            );
        }
    }
    validate_project_licenses(&option, &sbom.custom_licenses, errors);
    validate_project_lockfile_readers(&option, &sbom.lock_file_parsers, errors);
    record_pattern_errors(&option, &sbom.file_patterns, errors);
}

fn validate_project_licenses(
    option: &str,
    licenses: &[CustomLicenseConfig],
    errors: &mut ErrorCollector,
) {
    let mut refs_seen = HashSet::new();
    for license in licenses {
        let license_ref = &license.license_ref;
        let option = format!("{option}.custom_licenses.{license_ref}");
        errors.record_input_error_at_field(
            format!("{option}.license_ref"),
            check_license_ref(license_ref).map(drop),
        );
        errors.record_input_error_at_field(
            format!("{option}.name"),
            check_name("The name", &license.name).map(drop),
        );
        if !refs_seen.insert(license_ref.trim().to_lowercase()) {
            errors.push(
                format!("{option}.license_ref"),
                format!(
                    "State file has multiple declarations of license '{license_ref}' for this project"
                ),
            );
        }
    }
}

fn validate_project_lockfile_readers(
    option: &str,
    readers: &[LockFileReaderConfig],
    errors: &mut ErrorCollector,
) {
    let mut files_seen = HashSet::new();
    for reader in readers {
        let option = format!("{option}.lock_file_parsers.{}", reader.name);
        let pname = reader.pname.as_deref();
        for (field, checked) in [
            ("name", check_name("The name", &reader.name).map(drop)),
            (
                "file_pattern",
                check_file_pattern(&reader.file_pattern).map(drop),
            ),
            ("pname", check_pname(pname).map(drop)),
            (
                "settings",
                validate_reader_settings_json(reader.settings.as_ref()).map(drop),
            ),
        ] {
            errors.record_input_error_at_field(format!("{option}.{field}"), checked);
        }
        if reader.settings.is_some() && reader.wasm_path.is_some() {
            errors.push(
                format!("{option}.wasm_path"),
                "The reader of the lock file can accept either `settings` or `wasm_path`, never both.",
            );
        }
        let files = (
            reader.file_pattern.trim().to_lowercase(),
            pname.map(str::trim),
        );
        if !files_seen.insert(files) {
            errors.push(
                format!("{option}.file_pattern"),
                "Other lock file readers in this project already read the same file",
            );
        }
    }
}

fn record_pattern_errors(
    option: &str,
    patterns: &[FilePatternConfig],
    errors: &mut ErrorCollector,
) {
    let mut patterns_seen = HashSet::new();
    for pattern in patterns {
        let file_pattern = &pattern.file_pattern;
        let option = format!("{option}.file_patterns.{file_pattern}.file_pattern");
        errors.record_input_error_at_field(&option, check_file_pattern(file_pattern).map(drop));
        if !patterns_seen.insert(file_pattern.trim().to_lowercase()) {
            errors.push(
                option,
                format!(
                    "Multiple declarations of the file pattern \"{file_pattern}\" for this project appear in the state file"
                ),
            );
        }
    }
}

fn validate_project_task_repos(
    lookup: &EntityLookup,
    project: &StateProject,
    errors: &mut ErrorCollector,
) {
    let repository_count = project.task_repositories.len();
    if repository_count > MAX_REPOSITORIES_PER_PROJECT {
        errors.push(
            format!("projects.{}.task_repositories", project.name),
            format!(
                "Projects can have at most {MAX_REPOSITORIES_PER_PROJECT} repositories. This list has {repository_count}."
            ),
        );
    }
    let mut names_seen: HashMap<String, &str> = HashMap::new();
    for (index, entry) in project.task_repositories.iter().enumerate() {
        let field = format!("projects.{}.task_repositories.{index}", project.name);
        let url = match check_url_has_no_login(&entry.repository)
            .and_then(|()| entry.repository.parse::<RepositoryUrl>())
        {
            Ok(url) => url,
            Err(error) => {
                errors.push(format!("{field}.repository"), error.to_string());
                continue;
            }
        };
        if let Some(other) = names_seen.insert(task_name_prefix_from_url(&url), &entry.repository) {
            errors.push(
                format!("{field}.repository"),
                format!(
                    "Repository '{}' has the same name as '{}'. Task names start with the repository name, so each repository needs a distinct name.",
                    entry.repository, other
                ),
            );
        }
        let Some(name) = entry.git_host_connection.as_deref() else {
            continue;
        };
        match find_declared_git_host_connection_for_task(lookup, &project.name, name) {
            None => errors.push(
                format!("{field}.git_host_connection"),
                format_unknown_connection_name_error_message(name, &project.name),
            ),
            Some(connection) => {
                if let Some(Err(reason)) = connection
                    .address()
                    .map(|address| address.check_repository(&entry.repository))
                {
                    errors.push(
                        format!("{field}.git_host_connection"),
                        format!(
                            "Repository does not match connection '{}': {}",
                            connection.name, reason
                        ),
                    );
                }
            }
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
