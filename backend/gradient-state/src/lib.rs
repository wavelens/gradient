/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod config;
pub mod export;
mod provisioning;
mod validation;

pub use config::*;
pub use export::export_state;
pub use validation::{ValidationError, ValidationResult};

use gradient_types::ids::ServerInstanceId;
use sea_orm::DatabaseConnection;
use std::path::Path;

pub struct StateCheckSettings {
    pub delete_state: bool,
    pub email_enabled: bool,
    pub instance_base_url: Option<String>,
}

pub struct LocalServerState {
    pub id: ServerInstanceId,
    pub host_name: String,
    pub state_file_hash: Option<String>,
}

pub fn validate_state_file(path: &str) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let config = StateConfiguration::from_file(path)?;
    Ok(config
        .validate()
        .errors
        .into_iter()
        .map(|e| format!("{}: {}", e.field, e.message))
        .collect())
}

pub async fn load_and_apply_state(
    db: &DatabaseConnection,
    state_file_path: Option<&str>,
    crypt_secret_file: &str,
    credentials_dir: &Path,
    settings: &StateCheckSettings,
    server: &LocalServerState,
    user_url_destination_allowlist: &gradient_util::http_validation::UserUrlDestinationAllowlist,
) -> Result<Vec<gradient_db::status::TransitionChange>, Box<dyn std::error::Error>> {
    let Some(path) = state_file_path else {
        tracing::info!("No state file configured, skipping state management");
        return Ok(Vec::new());
    };

    tracing::info!(path, "Loading state configuration");

    let config = StateConfiguration::from_file(path)?;

    let mut errors = config.validate().errors;
    errors.extend(config.validate_oauth2_sign_in(settings.instance_base_url.as_deref()));
    if !errors.is_empty() {
        let error_messages: Vec<String> = errors
            .iter()
            .map(|e| format!("{}: {}", e.field, e.message))
            .collect();

        return Err(format!(
            "State configuration validation failed:\n{}",
            error_messages.join("\n")
        )
        .into());
    }

    tracing::info!("State configuration validated successfully");

    provisioning::apply_state_to_database(
        db,
        &config,
        crypt_secret_file,
        credentials_dir,
        settings,
        server,
        user_url_destination_allowlist,
    )
    .await
}

#[cfg(test)]
mod tests;
