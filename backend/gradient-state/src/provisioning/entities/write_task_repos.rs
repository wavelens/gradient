/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::super::StateApplicator;
use super::super::{DynError, load_git_host_connections_usable_by_project_by_name, lookup_id};
use crate::config::StateProject;
use gradient_db::git_host_connection_repository_grants::{
    StateFileRepositoryGrant, check_git_host_connection_task_repository_access_without_grants,
};
use gradient_db::lookup::by_id;
use gradient_db::project_git_repository as repositories;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use std::collections::{HashMap, HashSet};

impl<'a> StateApplicator<'a> {
    pub(crate) async fn write_project_git_repositories(
        &self,
        projects: &HashMap<String, StateProject>,
    ) -> Result<HashSet<StateFileRepositoryGrant>, DynError> {
        let project_map = self.project_lookup().await?;
        let mut grants = HashSet::new();
        for state_project in projects.values() {
            if state_project.task_repositories.is_empty() {
                continue;
            }
            let project_id = lookup_id(&project_map, &state_project.name, "Project")?;
            let project = by_id::<EProject, _>(self.db, project_id)
                .await?
                .ok_or_else(|| format!("Project '{}' not found", state_project.name))?;
            let connections =
                load_git_host_connections_usable_by_project_by_name(self.db, project_id).await?;
            let mut stored: HashMap<Option<String>, MProjectGitRepository> =
                repositories::list(self.db, project_id)
                    .await?
                    .into_iter()
                    .map(|entry| (repository_url_key(&entry.repository), entry))
                    .collect();
            for declared in &state_project.task_repositories {
                let connection = declared
                    .git_host_connection
                    .as_deref()
                    .map(|name| {
                        connections.get(name).ok_or_else(|| {
                            format!(
                                "Project \"{}\", repository \"{}\": the connection to Git host \"{}\" isn't available in this project",
                                state_project.name, declared.repository, name
                            )
                        })
                    })
                    .transpose()?;
                if let Some(connection) = connection {
                    let fitting = check_git_host_connection_task_repository_access_without_grants(
                        connection,
                        &project,
                        &declared.repository,
                    )
                    .map_err(|refusal| {
                        format!(
                            "Project \"{}\", repository \"{}\": connection to Git host \"{}\" is unavailable: {}",
                            state_project.name, declared.repository, connection.name, refusal
                        )
                    })?;
                    if fitting.needs_grant {
                        grants.insert(StateFileRepositoryGrant::new(
                            connection.id,
                            project_id,
                            &fitting.repository,
                        ));
                    }
                }
                match stored.remove(&repository_url_key(&declared.repository)) {
                    Some(entry)
                        if entry.managed
                            && entry.git_host_connection
                                == connection.map(|connection| connection.id)
                            && entry.repository == declared.repository => {}
                    Some(entry) => {
                        let mut row: AProjectGitRepository = entry.into();
                        row.managed = Set(true);
                        row.repository = Set(declared.repository.clone());
                        repositories::save_repository_and_update_tasks(self.db, row, connection)
                            .await?;
                    }
                    None => {
                        repositories::insert(
                            self.db,
                            project_id,
                            &declared.repository,
                            connection.map(|connection| connection.id),
                            true,
                            project.created_by,
                        )
                        .await?;
                    }
                }
            }
        }
        Ok(grants)
    }
}
