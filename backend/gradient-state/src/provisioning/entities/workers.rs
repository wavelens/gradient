/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::super::DynError;
use super::super::{StateApplicator, StateFileManagedUserIdsByUsername};
use super::super::{lookup_id, read_credential};
use crate::config::*;
use anyhow::Result;
use gradient_ci::actions::encrypt_secret_with_file;
use gradient_db::proxy_added_workers::find_added_worker_by_id;
use gradient_entity::*;
use gradient_types::*;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel, QueryFilter, Set,
};
use std::collections::{BTreeSet, HashMap};

impl<'a> StateApplicator<'a> {
    pub(crate) async fn apply_workers(
        &self,
        config: &StateConfiguration,
        team_ids: &HashMap<String, TeamId>,
        state_users: &StateFileManagedUserIdsByUsername,
    ) -> Result<(), DynError> {
        let project_map = self.project_lookup().await?;

        for state_worker in config.workers.values() {
            let worker_id = &state_worker.worker_id;
            if find_added_worker_by_id(self.db, worker_id).await?.is_some() {
                return Err(format!("The state file has worker ID `{worker_id}`, but a proxy already added a worker with that ID. Choose another worker ID.").into());
            }

            let (token, _) = read_credential(
                self.credentials_dir,
                "worker",
                &state_worker.worker_id,
                "token",
                "worker token file",
            )?;
            let token_encrypted = self.encrypt_dial_token(state_worker, token.trim())?;
            let created_by_id = state_worker.created_by.as_deref().and_then(|user| {
                state_users.resolve_username_to_user_id(
                    user,
                    &format!("worker '{}' creator", state_worker.worker_id),
                )
            });

            if let Some(team) = &state_worker.team {
                let team_id = lookup_id(team_ids, team, "Team")?;
                let existing = team_worker::Entity::find()
                    .filter(team_worker::Column::WorkerId.eq(&state_worker.worker_id))
                    .one(self.db)
                    .await?;
                let token_hash = find_or_hash_token(
                    token.trim(),
                    existing.iter().map(|row| row.token_hash.as_str()),
                );
                apply_team_worker(
                    self.db,
                    state_worker,
                    existing,
                    team_id,
                    created_by_id,
                    StoredToken {
                        hash: token_hash,
                        encrypted: token_encrypted,
                    },
                    config
                        .local_worker
                        .as_ref()
                        .filter(|local| local.worker.worker_id == state_worker.worker_id)
                        .map(|_| self.host_name.to_owned()),
                )
                .await?;
                continue;
            }

            let url = state_worker
                .url
                .as_ref()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());

            let projects = state_worker
                .projects
                .iter()
                .map(|name| Ok((lookup_id(&project_map, name, "Project")?, name)))
                .collect::<Result<HashMap<_, _>, DynError>>()?;
            let mut registrations: HashMap<_, _> = worker_registration::Entity::find()
                .filter(worker_registration::Column::PeerId.is_in(projects.keys().copied()))
                .filter(worker_registration::Column::WorkerId.eq(&state_worker.worker_id))
                .all(self.db)
                .await?
                .into_iter()
                .map(|row| (row.peer_id, row))
                .collect();
            let token_hash = find_or_hash_token(
                token.trim(),
                registrations.values().map(|row| row.token_hash.as_str()),
            );

            for (peer_id, project_name) in projects {
                if let Some(existing) = registrations.remove(&peer_id) {
                    let mut reg: worker_registration::ActiveModel = existing.into();
                    reg.token_hash = Set(token_hash.clone());
                    reg.token_encrypted = Set(token_encrypted.clone());
                    reg.managed = Set(true);
                    reg.url = Set(url.clone());
                    reg.display_name = Set(state_worker.display_name.clone());
                    reg.active = Set(state_worker.enabled);
                    reg.enable_network = Set(state_worker.enable_network);
                    reg.enable_secrets = Set(state_worker.enable_secrets);
                    reg.enable_exec = Set(state_worker.enable_exec);
                    reg.enable_eval = Set(state_worker.enable_eval);
                    reg.enable_build = Set(state_worker.enable_build);
                    reg.can_manage_workers = Set(state_worker.can_manage_workers);
                    reg.max_added_workers = Set(state_worker.max_added_workers);
                    reg.created_by = Set(created_by_id);
                    reg.update(self.db).await?;
                    tracing::info!(
                        worker_id = %state_worker.worker_id,
                        project = %project_name,
                        "Updated worker registration"
                    );
                } else {
                    let reg = worker_registration::Model {
                        id: WorkerRegistrationId::now_v7(),
                        peer_id,
                        worker_id: state_worker.worker_id.clone(),
                        token_hash: token_hash.clone(),
                        token_encrypted: token_encrypted.clone(),
                        managed: true,
                        url: url.clone(),
                        display_name: state_worker.display_name.clone(),
                        gradient_ci: false,
                        can_manage_workers: state_worker.can_manage_workers,
                        max_added_workers: state_worker.max_added_workers,
                        active: state_worker.enabled,
                        enable_network: state_worker.enable_network,
                        enable_secrets: state_worker.enable_secrets,
                        enable_exec: state_worker.enable_exec,
                        enable_eval: state_worker.enable_eval,
                        enable_build: state_worker.enable_build,
                        created_by: created_by_id,
                        created_at: now(),
                    }
                    .into_active_model();

                    reg.insert(self.db).await?;
                    tracing::info!(
                        worker_id = %state_worker.worker_id,
                        project = %project_name,
                        "Created worker registration"
                    );
                }
            }
        }

        Ok(())
    }

    fn encrypt_dial_token(
        &self,
        worker: &StateWorker,
        token: &str,
    ) -> Result<Option<String>, DynError> {
        let dialed = worker.url.as_deref().is_some_and(|u| !u.trim().is_empty());
        if !dialed {
            return Ok(None);
        }

        encrypt_secret_with_file(self.crypt_secret_file, token)
            .map(Some)
            .map_err(|e| {
                format!(
                    "Failed to encrypt token for worker '{}': {e}",
                    worker.worker_id
                )
                .into()
            })
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "This hash of worker tokens from state settings cannot call the password module of gradient-web, because gradient-web depends on gradient-state."
)]
fn find_or_hash_token<'a>(token: &str, stored_hashes: impl Iterator<Item = &'a str>) -> String {
    stored_hashes
        .collect::<BTreeSet<_>>()
        .into_iter()
        .find(|hash| password_auth::verify_password(token, hash).is_ok())
        .map_or_else(|| password_auth::generate_hash(token), str::to_owned)
}

struct StoredToken {
    hash: String,
    encrypted: Option<String>,
}

async fn apply_team_worker<C: ConnectionTrait>(
    db: &C,
    worker: &StateWorker,
    existing: Option<team_worker::Model>,
    team: TeamId,
    created_by: Option<UserId>,
    token: StoredToken,
    host_name: Option<String>,
) -> Result<(), DynError> {
    if let Some(row) = existing {
        let mut active: team_worker::ActiveModel = row.into();
        active.team = Set(team);
        active.token_hash = Set(token.hash);
        active.token_encrypted = Set(token.encrypted);
        active.url = Set(worker.url.clone());
        active.display_name = Set(worker.display_name.clone());
        active.enable_network = Set(worker.enable_network);
        active.enable_secrets = Set(worker.enable_secrets);
        active.enable_exec = Set(worker.enable_exec);
        active.enable_eval = Set(worker.enable_eval);
        active.enable_build = Set(worker.enable_build);
        active.can_manage_workers = Set(worker.can_manage_workers);
        active.max_added_workers = Set(worker.max_added_workers);
        active.active = Set(worker.enabled);
        active.managed = Set(true);
        active.host_name = Set(host_name);
        active.update(db).await?;
        tracing::info!(worker_id = %worker.worker_id, "Updated team worker");
        return Ok(());
    }

    team_worker::Model {
        id: TeamWorkerId::now_v7(),
        team,
        worker_id: worker.worker_id.clone(),
        token_hash: token.hash,
        token_encrypted: token.encrypted,
        url: worker.url.clone(),
        display_name: worker.display_name.clone(),
        gradient_ci: false,
        can_manage_workers: worker.can_manage_workers,
        max_added_workers: worker.max_added_workers,
        enable_network: worker.enable_network,
        enable_secrets: worker.enable_secrets,
        enable_exec: worker.enable_exec,
        enable_eval: worker.enable_eval,
        enable_build: worker.enable_build,
        active: worker.enabled,
        managed: true,
        created_by,
        created_at: now(),
        host_name,
    }
    .into_active_model()
    .insert(db)
    .await?;
    tracing::info!(worker_id = %worker.worker_id, "Created team worker");
    Ok(())
}

#[cfg(test)]
mod team_worker_tests {
    use super::*;
    use gradient_fixtures::mock::{all_statements, mock_db};
    use sea_orm::MockExecResult;

    fn state_worker(enable_secrets: bool) -> StateWorker {
        StateWorker {
            worker_id: "w1".into(),
            url: None,
            projects: vec![],
            team: Some("platform".into()),
            token_file: "/dev/null".into(),
            display_name: "W".into(),
            created_by: None,
            enable_network: true,
            enable_secrets,
            enable_exec: true,
            enable_eval: true,
            enable_build: true,
            can_manage_workers: true,
            max_added_workers: 7,
            enabled: true,
        }
    }

    async fn inserted_team_worker(worker: &StateWorker) -> sea_orm::Statement {
        let team = TeamId::now_v7();
        let db = mock_db()
            .append_query_results([vec![team_worker::Model {
                team,
                worker_id: "w1".into(),
                ..Default::default()
            }]])
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();

        apply_team_worker(
            &db,
            worker,
            None,
            team,
            None,
            StoredToken {
                hash: "hash".into(),
                encrypted: None,
            },
            None,
        )
        .await
        .unwrap();

        all_statements(db.into_transaction_log())
            .into_iter()
            .find(|s| s.sql.starts_with("INSERT INTO \"team_worker\""))
            .expect("an INSERT INTO team_worker")
    }

    fn inserted_value(statement: &sea_orm::Statement, column: &str) -> sea_orm::Value {
        let columns = statement.sql.split(['(', ')']).nth(1).expect("column list");
        let index = columns
            .split(", ")
            .position(|c| c == format!("\"{column}\""))
            .expect("column in the INSERT");
        statement.values.as_ref().expect("values").0[index].clone()
    }

    #[tokio::test]
    async fn a_declared_team_worker_is_inserted_as_managed() {
        let inserted = inserted_team_worker(&state_worker(true)).await;
        assert_eq!(
            inserted_value(&inserted, "managed"),
            sea_orm::Value::Bool(Some(true))
        );
    }

    #[tokio::test]
    async fn a_declared_team_worker_is_inserted_with_its_worker_management_settings() {
        let inserted = inserted_team_worker(&state_worker(true)).await;
        assert_eq!(
            inserted_value(&inserted, "can_manage_workers"),
            sea_orm::Value::Bool(Some(true))
        );
        assert_eq!(
            inserted_value(&inserted, "max_added_workers"),
            sea_orm::Value::Int(Some(7))
        );
    }

    #[tokio::test]
    async fn a_worker_without_secrets_keeps_network() {
        let inserted = inserted_team_worker(&state_worker(false)).await;
        assert_eq!(
            inserted_value(&inserted, "enable_secrets"),
            sea_orm::Value::Bool(Some(false))
        );
        assert_eq!(
            inserted_value(&inserted, "enable_network"),
            sea_orm::Value::Bool(Some(true))
        );
    }
}
