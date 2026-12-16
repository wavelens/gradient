/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::helpers::{EntityLookup, ErrorCollector};
use crate::config::{ApiKeyOwnerName, StateApiKey};
use gradient_types::permissions::{CachePermission, Permission};

pub(super) fn validate(lookup: &EntityLookup, errors: &mut ErrorCollector) {
    for api_key in lookup.config.api_keys.values() {
        let owner_field = format!("api_keys.{}.owned_by", api_key.name);
        match api_key.parse_owner() {
            ApiKeyOwnerName::User(user) if !lookup.user_exists(user) => {
                errors.push(owner_field, format!("User '{}' does not exist", user))
            }
            ApiKeyOwnerName::Project(project) if !lookup.project_exists(project) => {
                errors.push(owner_field, format!("Project '{}' does not exist", project))
            }
            ApiKeyOwnerName::Cache(cache) if !lookup.cache_exists(cache) => {
                errors.push(owner_field, format!("Cache '{}' does not exist", cache))
            }
            _ => {}
        }
        validate_targets_within_owner(api_key, errors);
        if api_key.permissions.is_empty()
            && api_key.cache_permissions.is_empty()
            && api_key.projects.is_empty()
            && api_key.caches.is_empty()
        {
            errors.push(
                format!("api_keys.{}.permissions", api_key.name),
                "Declare at least one entry in `permissions`, `cache_permissions`, `projects` or `caches`.",
            );
        }
        validate_all_projects_permissions(lookup, api_key, errors);
        validate_cache_permission_names(
            format!("api_keys.{}.cache_permissions", api_key.name),
            &api_key.cache_permissions,
            errors,
        );
        validate_project_entries(lookup, api_key, errors);
        validate_cache_entries(lookup, api_key, errors);
    }
}

fn validate_targets_within_owner(api_key: &StateApiKey, errors: &mut ErrorCollector) {
    let owner = api_key.parse_owner();
    if matches!(owner, ApiKeyOwnerName::User(_)) {
        return;
    }
    if !api_key.permissions.is_empty() || !api_key.cache_permissions.is_empty() {
        errors.push(
            format!("api_keys.{}.permissions", api_key.name),
            "A project key or cache key can't have `permissions` or `cache_permissions`. Put its permissions in `projects` and `caches`.",
        );
    }
    for project in api_key.projects.keys() {
        if owner != ApiKeyOwnerName::Project(project) {
            errors.push(
                format!("api_keys.{}.projects.{}", api_key.name, project),
                format!(
                    "Project '{}' is outside the key's owner. A project key can name only its own project. A cache key can't name a project.",
                    project
                ),
            );
        }
    }
    if let ApiKeyOwnerName::Cache(own_cache) = owner {
        for cache in api_key.caches.keys().filter(|cache| *cache != own_cache) {
            errors.push(
                format!("api_keys.{}.caches.{}", api_key.name, cache),
                format!(
                    "Cache '{}' is outside the key's owner. A cache key can name only its own cache.",
                    cache
                ),
            );
        }
    }
}

fn validate_all_projects_permissions(
    lookup: &EntityLookup,
    api_key: &StateApiKey,
    errors: &mut ErrorCollector,
) {
    let field = format!("api_keys.{}.permissions", api_key.name);
    let has_entries = !api_key.projects.is_empty() || !api_key.caches.is_empty();
    for wire in &api_key.permissions {
        match Permission::from_wire_name(wire) {
            None => errors.push(field.clone(), format!("Unknown permission '{}'", wire)),
            Some(permission) if permission.is_server_wide() && has_entries => errors.push(
                field.clone(),
                format!(
                    "Permission '{}' can apply to the whole server. Remove the permission or the `projects` and `caches` entries.",
                    wire
                ),
            ),
            Some(Permission::ReadSuperuser | Permission::WriteSuperuser)
                if lookup.user_exists(&api_key.owned_by)
                    && !lookup.user_is_superuser(&api_key.owned_by) =>
            {
                errors.push(
                    field.clone(),
                    format!(
                        "Permission '{}' can apply only to an owner with superuser rights. Make user '{}' a superuser or remove this permission.",
                        wire, api_key.owned_by
                    ),
                )
            }
            Some(_) => {}
        }
    }
}

fn validate_project_entries(
    lookup: &EntityLookup,
    api_key: &StateApiKey,
    errors: &mut ErrorCollector,
) {
    for (project, permissions) in &api_key.projects {
        let field = format!("api_keys.{}.projects.{}", api_key.name, project);
        if !lookup.project_exists(project) {
            errors.push(
                field.clone(),
                format!("Project '{}' does not exist", project),
            );
        }
        if permissions.is_empty() {
            errors.push(
                field.clone(),
                "Declare at least one permission for this entry.",
            );
        }
        for wire in permissions {
            match Permission::from_wire_name(wire) {
                None => errors.push(field.clone(), format!("Unknown permission '{}'", wire)),
                Some(permission) if permission.is_server_wide() => errors.push(
                    field.clone(),
                    format!(
                        "Permission '{}' can apply only to the whole server, not to one project. Remove it from this entry.",
                        wire
                    ),
                ),
                Some(_) => {}
            }
        }
    }
}

fn validate_cache_entries(
    lookup: &EntityLookup,
    api_key: &StateApiKey,
    errors: &mut ErrorCollector,
) {
    for (cache, permissions) in &api_key.caches {
        let field = format!("api_keys.{}.caches.{}", api_key.name, cache);
        if !lookup.cache_exists(cache) {
            errors.push(field.clone(), format!("Cache '{}' does not exist", cache));
        }
        if permissions.is_empty() {
            errors.push(
                field.clone(),
                "Declare at least one permission for this entry.",
            );
        }
        validate_cache_permission_names(field, permissions, errors);
    }
}

fn validate_cache_permission_names(field: String, wires: &[String], errors: &mut ErrorCollector) {
    for wire in wires {
        if CachePermission::from_wire_name(wire).is_none() {
            errors.push(
                field.clone(),
                format!("Unknown cache permission '{}'", wire),
            );
        }
    }
}
