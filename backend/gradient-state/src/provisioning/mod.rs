/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod credentials;
mod entities;
mod lookups;
mod reconciliation;

use crate::config::{LOCAL_WORKER_TEAM_NAME, StateConfiguration};
use crate::{LocalServerState, StateCheckSettings};
use gradient_db::build_request_task::repair_build_request_tasks;
use gradient_db::server_instance::find_other_running_servers;
use gradient_entity::team;
use sea_orm::{
    ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait, QueryFilter,
    TransactionTrait,
};
use std::path::Path;

pub(crate) use credentials::{
    derive_public_key, parse_api_key_hash, parse_password_phc, read_credential,
};
pub(crate) use entities::build_trigger_config;
pub(crate) use lookups::{
    StateFileManagedUserIdsByUsername, choose_row_to_update_from_declared_id_and_name,
    load_git_host_connections_usable_by_project_by_name, lookup_id,
    order_state_entries_with_declared_id_first, parse_optional_uuid_string_as_typed_id,
};

pub(crate) type DynError = Box<dyn std::error::Error>;
pub(crate) type WarningWriters = Vec<Box<dyn FnOnce() + Send>>;

pub(super) async fn apply_state_to_database(
    db: &DatabaseConnection,
    config: &StateConfiguration,
    crypt_secret_file: &str,
    credentials_dir: &Path,
    settings: &StateCheckSettings,
    server: &LocalServerState,
    user_url_destination_allowlist: &gradient_util::http_validation::UserUrlDestinationAllowlist,
) -> Result<Vec<gradient_db::status::TransitionChange>, DynError> {
    tracing::info!("Applying state to database");

    let mut warning_writers = WarningWriters::new();
    let wasm_bytes_by_path =
        entities::load_wasm_programs(db, &config.projects, &mut warning_writers).await?;
    let transaction = db.begin().await?;
    gradient_db::state_file_lock::acquire_apply_lock(&transaction).await?;
    let app = StateApplicator {
        db: &transaction,
        crypt_secret_file,
        credentials_dir,
        host_name: &server.host_name,
        email_enabled: settings.email_enabled,
        serve_url: &settings.serve_url,
        user_url_destination_allowlist,
    };

    let state_users = app.apply_users(&config.users).await?;
    // Teams must exist before projects, for their new-project grants (the local worker's `server`).
    if config.server_team_auto_added
        && team::Entity::find()
            .filter(team::Column::Name.eq(LOCAL_WORKER_TEAM_NAME))
            .filter(team::Column::Managed.eq(false))
            .filter(team::Column::CreatedBy.is_not_null())
            .one(&transaction)
            .await?
            .is_some()
    {
        return Err("The local worker needs the team `server`, but a user already created a team with this name. Rename that team, or declare `teams.server` in the state file to manage the existing team there.".into());
    }
    let team_ids = app.apply_teams(&config.teams, &state_users).await?;
    app.apply_projects_without_members(&config.projects, &team_ids, &state_users)
        .await?;
    app.apply_project_secrets(&config.projects).await?;
    app.apply_project_git_https_credentials(&config.projects)
        .await?;
    app.apply_project_nix_channels(&config.projects).await?;
    app.apply_roles(&config.roles).await?;
    app.apply_project_members(&config.projects, &state_users)
        .await?;
    // Create connections to Git hosts before tasks. Tasks and `open_pr` actions look up a connection by name when they apply state (#332).
    app.apply_git_host_connections(&config.git_host_connections, &team_ids, &state_users)
        .await?;
    let repository_grants = app.write_project_git_repositories(&config.projects).await?;
    app.apply_tasks(&config.tasks, &state_users, repository_grants)
        .await?;
    let transitions = app
        .apply_caches(&config.caches, &team_ids, &state_users)
        .await?;
    app.apply_project_teams(&config.projects, &team_ids).await?;
    app.apply_cache_teams(&config.caches, &team_ids).await?;
    app.apply_api_keys(&config.api_keys, &state_users).await?;
    app.apply_workers(config, &team_ids, &state_users).await?;

    let repaired_tasks = repair_build_request_tasks(&transaction).await?;
    if repaired_tasks > 0 {
        tracing::info!(repaired_tasks, "Repaired the tasks for build-request.");
    }

    let other_servers = find_other_running_servers(&transaction, server.id).await?;
    if config.local_worker.is_some()
        && other_servers
            .iter()
            .any(|other| other.host_name == server.host_name)
    {
        tracing::warn!(
            host = %server.host_name,
            "Another running server also has this host name. Each server with a local worker needs its own host name, because the ID of the local worker comes from the host name. Change `networking.hostName` on one of the servers."
        );
    }
    let server_with_other_state = other_servers.iter().find(|other| {
        other.state_file_hash.is_some() && other.state_file_hash != server.state_file_hash
    });
    if let Some(other) = server_with_other_state {
        tracing::warn!(
            host = %other.host_name,
            "Another server with a different state file is active. This server kept all entries that its own state file doesn't declare. Specify the same state file for all servers on this database."
        );
    } else {
        app.unmark_removed_entities(
            config,
            settings.delete_state,
            &state_users,
            &mut warning_writers,
        )
        .await?;
    }
    let delete_missing_rows = server_with_other_state.is_none();
    app.apply_task_products(
        &config.tasks,
        delete_missing_rows,
        settings.delete_state,
        &mut warning_writers,
    )
    .await?;
    app.apply_project_sbom_settings(
        &config.projects,
        &wasm_bytes_by_path,
        delete_missing_rows,
        &mut warning_writers,
    )
    .await?;
    crate::url_credential_migration::move_credentials_from_urls(&transaction, crypt_secret_file)
        .await?;
    transaction.commit().await?;
    for write in warning_writers {
        write();
    }

    tracing::info!("State applied successfully");
    Ok(transitions)
}

struct StateApplicator<'a> {
    db: &'a DatabaseTransaction,
    crypt_secret_file: &'a str,
    credentials_dir: &'a Path,
    host_name: &'a str,
    email_enabled: bool,
    serve_url: &'a str,
    user_url_destination_allowlist: &'a gradient_util::http_validation::UserUrlDestinationAllowlist,
}
