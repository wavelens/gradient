/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::super::StateApplicator;
use super::super::{DynError, lookup_id};
use crate::config::StateProject;
use gradient_types::ProjectId;
use gradient_types::nix_channel::{validate_nix_channel_name, validate_nix_channel_url};
use std::collections::HashMap;

impl<'a> StateApplicator<'a> {
    pub(crate) async fn apply_project_nix_channels(
        &self,
        projects: &HashMap<String, StateProject>,
    ) -> Result<(), DynError> {
        let project_map = self.project_lookup().await?;

        for project in projects.values() {
            let project_id = lookup_id(&project_map, &project.name, "Project")?;
            self.apply_nix_channels_of_project(project_id, project)
                .await?;
        }

        Ok(())
    }

    async fn apply_nix_channels_of_project(
        &self,
        project_id: ProjectId,
        project: &StateProject,
    ) -> Result<(), DynError> {
        let names: Vec<String> = project.nix_channels.keys().cloned().collect();
        for (name, url) in &project.nix_channels {
            let url = validate_nix_channel_name(name)
                .map_err(|error| error.to_string())
                .and_then(|()| {
                    validate_nix_channel_url(url, self.user_url_destination_allowlist)
                        .map_err(|error| error.to_string())
                })
                .map_err(|error| {
                    format!("Project '{}' Nix channel '{name}': {error}", project.name)
                })?;
            gradient_db::project_nix_channels::upsert(
                self.db,
                project_id,
                name,
                url.as_str(),
                true,
            )
            .await?;
        }

        let removed =
            gradient_db::project_nix_channels::delete_managed_except(self.db, project_id, &names)
                .await?;
        if removed > 0 {
            tracing::info!(project = %project.name, removed, "Removed Nix channels of the project no longer in state");
        }

        Ok(())
    }
}
