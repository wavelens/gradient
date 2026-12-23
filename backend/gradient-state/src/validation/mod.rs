/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod api_keys;
mod caches;
mod git_host_connections;
mod helpers;
mod projects;
mod roles;
mod tasks;
mod teams;
mod users;
mod workers;

use crate::config::StateConfiguration;
use helpers::{EntityLookup, ErrorCollector};
pub(crate) use projects::invalid_git_host_error_message;

#[derive(Debug, Clone, thiserror::Error)]
#[error("Validation error in field '{field}': {message}")]
pub struct ValidationError {
    pub field: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct ValidationResult {
    pub errors: Vec<ValidationError>,
    pub is_valid: bool,
}

impl StateConfiguration {
    pub fn validate_oauth2_sign_in(&self, instance_base_url: Option<&str>) -> Vec<ValidationError> {
        let mut errors = ErrorCollector::new();
        git_host_connections::validate_oauth2_sign_in(self, instance_base_url, &mut errors);
        errors.into_errors()
    }

    pub fn validate(&self) -> ValidationResult {
        let lookup = EntityLookup::new(self);
        let mut errors = ErrorCollector::new();

        for path in &self.unknown_state_paths {
            errors.push(path.clone(), "Unknown field".to_owned());
        }
        errors.extend(self.duplicate_entry_errors.iter().cloned());
        users::validate(&lookup, &mut errors);
        projects::validate(&lookup, &mut errors);
        tasks::validate(&lookup, &mut errors);
        git_host_connections::validate(&lookup, &mut errors);
        caches::validate(&lookup, &mut errors);
        roles::validate(&lookup, &mut errors);
        teams::validate(&lookup, &mut errors);
        api_keys::validate(&lookup, &mut errors);
        workers::validate(&lookup, &mut errors);

        let errors = errors.into_errors();
        ValidationResult {
            is_valid: errors.is_empty(),
            errors,
        }
    }
}
