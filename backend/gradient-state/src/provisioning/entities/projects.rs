/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::super::StateApplicator;
use super::super::{DynError, StateFileManagedUserIdsByUsername};
use super::super::{
    choose_row_to_update_from_declared_id_and_name, derive_public_key, lookup_id,
    order_state_entries_with_declared_id_first, parse_optional_uuid_string_as_typed_id,
    read_credential,
};
use crate::config::*;
use crate::validation::invalid_git_host_error_message;
use anyhow::Result;
use gradient_db::state_file_takeover::TakenRowKey;
use gradient_entity::*;
use gradient_types::consts::{BASE_ROLE_ADMIN_ID, BASE_ROLE_VIEW_ID, BASE_ROLE_WRITE_ID};
use gradient_types::*;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, Set};
use std::collections::{HashMap, HashSet};

fn git_credential_hosts(state_project: &StateProject) -> Vec<String> {
    state_project
        .git_credential_hosts
        .clone()
        .unwrap_or_else(|| {
            state_project
                .git_https_credentials
                .iter()
                .map(|credential| credential.host.clone())
                .collect()
        })
}

impl<'a> StateApplicator<'a> {
    /// Membership reconciliation is happening later in `apply_project_members`. It must run after
    /// `apply_roles` to resolve custom project roles inserted in the same pass.
    pub(crate) async fn apply_projects_without_members(
        &self,
        state_projects: &HashMap<String, StateProject>,
        team_ids: &HashMap<String, TeamId>,
        state_users: &StateFileManagedUserIdsByUsername,
    ) -> Result<(), DynError> {
        for state_project in
            order_state_entries_with_declared_id_first(state_projects.values(), |p| {
                (&p.id, &p.name)
            })
        {
            let owner_team = state_project
                .owner_team
                .as_deref()
                .map(|team| lookup_id(team_ids, team, "Team"))
                .transpose()?;
            let (private_key, _) = read_credential(
                self.credentials_dir,
                "project",
                &state_project.name,
                "private_key",
                "private key file",
            )?;
            let private_key = private_key.trim();

            let public_key = derive_public_key(private_key)?;
            let encrypted_private_key = self.encrypt_to_b64(private_key, "SSH private key")?;

            let declared_id = parse_optional_uuid_string_as_typed_id::<ProjectId>(
                "Project",
                &state_project.name,
                state_project.id.as_deref(),
            )?;
            let row_with_declared_id = match declared_id {
                Some(id) => project::Entity::find_by_id(id).one(self.db).await?,
                None => None,
            };
            let row_with_name = project::Entity::find()
                .filter(project::Column::Name.eq(&state_project.name))
                .one(self.db)
                .await?;
            let existing_project = choose_row_to_update_from_declared_id_and_name(
                "Project",
                &state_project.name,
                declared_id,
                row_with_declared_id,
                row_with_name,
                |project| project.id,
            )?;
            if let Some(existing) = &existing_project {
                self.warn_user_row_taken_without_id(
                    &state_project.name,
                    TakenRowKey::Project(existing.id),
                    existing.id,
                    existing.managed,
                    state_project.id.as_deref(),
                )
                .await?;
            }
            let created_by_id = state_users.resolve_creator_username_to_state_account_id(
                &state_project.created_by,
                &format!("project '{}'", state_project.name),
                existing_project.as_ref().map(|project| project.created_by),
            )?;

            let git_credential_hosts =
                normalize_git_credential_hosts(&git_credential_hosts(state_project))
                    .map_err(|host| invalid_git_host_error_message(&host))?;

            let now = now();

            if let Some(existing) = existing_project {
                let mut project: project::ActiveModel = existing.into();
                project.name = Set(state_project.name.clone());
                project.display_name = Set(state_project.display_name.clone());
                project.description = Set(state_project.description.clone().unwrap_or_default());
                project.public_key = Set(public_key);
                project.private_key = Set(encrypted_private_key.clone());
                project.created_by = Set(created_by_id);
                project.public = Set(state_project.public);
                project.hide_build_requests = Set(state_project.hide_build_requests);
                project.allow_exec_in_build_requests =
                    Set(state_project.allow_exec_in_build_requests);
                project.enable_nix_channels = Set(state_project.enable_nix_channels);
                project.git_credential_hosts = Set(git_credential_hosts);
                project.managed = Set(true);
                project.owner_team = Set(owner_team);
                project.update(self.db).await?;
                tracing::info!(name = %state_project.name, "Updated managed project");
            } else {
                let project_id = declared_id.unwrap_or_else(ProjectId::now_v7);
                let project = project::Model {
                    deleting_server_instance: None,
                    deleting_run_id: None,
                    owner_team,
                    id: project_id,
                    name: state_project.name.clone(),
                    display_name: state_project.display_name.clone(),
                    description: state_project.description.clone().unwrap_or_default(),
                    public_key,
                    private_key: encrypted_private_key,
                    public: state_project.public,
                    hide_build_requests: state_project.hide_build_requests,
                    allow_exec_in_build_requests: state_project.allow_exec_in_build_requests,
                    enable_nix_channels: state_project.enable_nix_channels,
                    git_credential_hosts,
                    created_by: created_by_id,
                    created_at: now,
                    managed: true,
                }
                .into_active_model();

                project.insert(self.db).await?;
                // No worker can be connected yet. State is applied before the proto endpoint is
                // serving, and no re-auth request is needed.
                gradient_db::teams::grants::upsert_project_owner_team_grant(
                    self.db, project_id, owner_team,
                )
                .await?;
                gradient_db::teams::grants::insert_worker_grants_for_teams_that_grant_workers_on_every_new_project(
                    self.db, project_id,
                )
                .await?;
                tracing::info!(name = %state_project.name, "Created managed project");
            }
        }

        Ok(())
    }

    pub(crate) async fn apply_project_members(
        &self,
        state_projects: &HashMap<String, StateProject>,
        state_users: &StateFileManagedUserIdsByUsername,
    ) -> Result<(), DynError> {
        let project_map = self.project_lookup().await?;

        for state_project in state_projects.values() {
            let project_id = lookup_id(&project_map, &state_project.name, "Project")?;

            let Some(members) = &state_project.members else {
                if state_project.created_by.is_empty() {
                    continue;
                }
                let Some(created_by_id) = state_users
                    .resolve_username_to_user_id(&state_project.created_by, "project creator")
                else {
                    continue;
                };
                let existing = project_user::Entity::find()
                    .filter(project_user::Column::Project.eq(project_id))
                    .filter(project_user::Column::User.eq(created_by_id))
                    .one(self.db)
                    .await?;

                if existing.is_none() {
                    project_user::Model {
                        id: ProjectUserId::now_v7(),
                        project: project_id,
                        user: created_by_id,
                        role: BASE_ROLE_ADMIN_ID,
                    }
                    .into_active_model()
                    .insert(self.db)
                    .await?;
                    tracing::info!(
                        username = %state_project.created_by,
                        project = %state_project.name,
                        "Added admin member to project"
                    );
                }
                continue;
            };
            self.apply_members_for_project(project_id, &state_project.name, members, state_users)
                .await
                .map_err(|e| {
                    format!(
                        "Failed to apply members for project '{}': {}",
                        state_project.name, e
                    )
                })?;
        }

        Ok(())
    }

    pub(crate) async fn apply_members_for_project(
        &self,
        project_id: ProjectId,
        project_name: &str,
        members: &[StateProjectMemberEntry],
        state_users: &StateFileManagedUserIdsByUsername,
    ) -> Result<(), DynError> {
        let custom_roles: HashMap<String, RoleId> = role::Entity::find()
            .filter(role::Column::Project.eq(project_id))
            .filter(role::Column::Managed.eq(true))
            .all(self.db)
            .await?
            .into_iter()
            .map(|r| (r.name, r.id))
            .collect();

        let mut declared_user_ids: HashSet<UserId> = HashSet::new();

        for member in members {
            let role_id = match member.role.as_str() {
                "Admin" => BASE_ROLE_ADMIN_ID,
                "Write" => BASE_ROLE_WRITE_ID,
                "View" => BASE_ROLE_VIEW_ID,
                name => *custom_roles.get(name).ok_or_else(|| -> DynError {
                    format!(
                        "Project '{}' member '{}' references unknown role '{}'",
                        project_name, member.user, name
                    )
                    .into()
                })?,
            };

            let Some(user_id) = state_users.resolve_username_to_user_id(
                &member.user,
                &format!("project '{project_name}' member"),
            ) else {
                continue;
            };
            declared_user_ids.insert(user_id);
            let existing = project_user::Entity::find()
                .filter(project_user::Column::Project.eq(project_id))
                .filter(project_user::Column::User.eq(user_id))
                .one(self.db)
                .await?;
            if let Some(row) = existing {
                if row.role != role_id {
                    let mut active: project_user::ActiveModel = row.into();
                    active.role = Set(role_id);
                    active.update(self.db).await?;
                    tracing::info!(
                        project = %project_name,
                        user = %member.user,
                        "Updated project membership role"
                    );
                }
            } else {
                project_user::Model {
                    id: ProjectUserId::now_v7(),
                    project: project_id,
                    user: user_id,
                    role: role_id,
                }
                .into_active_model()
                .insert(self.db)
                .await?;
                tracing::info!(
                    project = %project_name,
                    user = %member.user,
                    "Added project member"
                );
            }
        }

        let existing = project_user::Entity::find()
            .filter(project_user::Column::Project.eq(project_id))
            .all(self.db)
            .await?;
        for row in existing {
            if !declared_user_ids.contains(&row.user) {
                let user_id = row.user;
                project_user::Entity::delete_by_id(row.id)
                    .exec(self.db)
                    .await?;
                tracing::info!(
                    project = %project_name,
                    %user_id,
                    "Removed project member no longer in state"
                );
            }
        }

        Ok(())
    }
}
