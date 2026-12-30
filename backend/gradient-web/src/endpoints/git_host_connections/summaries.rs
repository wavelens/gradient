/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Readers see webhook deliveries on a shared connection only for repositories of tasks in projects that they can view. Admins of the connection see all deliveries.

use super::{GitHostConnectionSummary, IncomingWebhookDeliveryResponse, name_owner, webhook_url};
use crate::authorization::ApiKeyContext;
use crate::endpoints::git_host_connections::github_repository_grant::{
    linked_account_can_grant, user_has_github_login,
};
use crate::endpoints::git_host_connections::repository_fit_for_git_host_connection;
use crate::endpoints::git_host_hooks::{SkippedTaskEntry, tasks_in_other_projects};
use crate::endpoints::tasks::repository::task_commit_status_post_attempt_from_row_with_details_only_for_task_editor;
use crate::error::WebResult;
use crate::permissions::{Permission, mask_grants};
use gradient_db::git_host_connections::{self as connections, GitHostConnectionOwnerByDatabaseId};
use gradient_entity::incoming_webhook_delivery;
use gradient_types::flake_url::repo_identity;
use gradient_types::git_host::GitHostConnectionOwner;
use gradient_types::*;
use std::collections::{HashMap, HashSet};

pub(crate) struct GitHostConnectionReaderScope<'a> {
    pub(crate) user: &'a MUser,
    pub(crate) visible_project_ids: Option<Vec<ProjectId>>,
}

impl<'a> GitHostConnectionReaderScope<'a> {
    pub(crate) fn new(user: &'a MUser, api_key: Option<&ApiKeyContext>) -> Self {
        Self {
            user,
            visible_project_ids: api_key.and_then(ApiKeyContext::visible_project_ids),
        }
    }
}

pub(crate) async fn project_names_visible_to_reader(
    db: &impl sea_orm::ConnectionTrait,
    reader: &GitHostConnectionReaderScope<'_>,
    project_ids: impl IntoIterator<Item = ProjectId>,
) -> WebResult<HashMap<ProjectId, String>> {
    let candidates: Vec<ProjectId> = project_ids
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .filter(|project| {
            reader
                .visible_project_ids
                .as_ref()
                .is_none_or(|visible| visible.contains(project))
        })
        .collect();
    if candidates.is_empty() {
        return Ok(HashMap::new());
    }
    let user = reader.user;
    let grants = if user.superuser {
        HashMap::new()
    } else {
        gradient_db::access::project_grants(db, user.id, candidates.clone()).await?
    };
    Ok(gradient_db::projects::with_ids(db, &candidates)
        .await?
        .into_iter()
        .filter(|project| {
            user.superuser
                || project.public
                || grants
                    .get(&project.id)
                    .is_some_and(|grant| mask_grants(grant.permissions, Permission::ViewProject))
        })
        .map(|project| (project.id, project.name))
        .collect())
}

pub(crate) struct ReaderWebhookVisibility {
    project_names: HashMap<ProjectId, String>,
    limited_to_repositories: HashMap<GitHostConnectionId, HashSet<String>>,
}

impl ReaderWebhookVisibility {
    pub(crate) async fn of(
        db: &impl sea_orm::ConnectionTrait,
        reader: &GitHostConnectionReaderScope<'_>,
        connections: Vec<(&MGitHostConnection, bool)>,
        mut projects: Vec<ProjectId>,
    ) -> WebResult<Self> {
        projects.extend(connections.iter().filter_map(|(row, _)| row.project));
        let project_names = project_names_visible_to_reader(db, reader, projects).await?;
        let mut limited_to_repositories: HashMap<GitHostConnectionId, HashSet<String>> =
            connections
                .iter()
                .filter(|(connection, can_manage)| match connection.project {
                    Some(owner) => !project_names.contains_key(&owner),
                    None => {
                        reader.visible_project_ids.is_some()
                            || !(*can_manage || reader.user.superuser)
                    }
                })
                .map(|(connection, _)| (connection.id, HashSet::new()))
                .collect();
        let limited: Vec<GitHostConnectionId> = limited_to_repositories.keys().copied().collect();
        let projects: Vec<ProjectId> = project_names.keys().copied().collect();
        for (connection, repository) in
            connections::repositories_of_project_tasks_by_connection(db, &projects, &limited)
                .await?
        {
            if let (Some(repositories), Some(identity)) = (
                limited_to_repositories.get_mut(&connection),
                repo_identity(&repository),
            ) {
                repositories.insert(identity);
            }
        }
        Ok(Self {
            project_names,
            limited_to_repositories,
        })
    }

    fn allow(&self, delivery: &incoming_webhook_delivery::Model) -> bool {
        match self
            .limited_to_repositories
            .get(&delivery.git_host_connection)
        {
            None => true,
            Some(repositories) => delivery
                .repository
                .as_deref()
                .and_then(repo_identity)
                .is_some_and(|identity| repositories.contains(&identity)),
        }
    }

    pub(crate) async fn visible_delivery_responses(
        &self,
        db: &impl sea_orm::ConnectionTrait,
        deliveries: Vec<incoming_webhook_delivery::Model>,
    ) -> WebResult<Vec<IncomingWebhookDeliveryResponse>> {
        let visible: Vec<(incoming_webhook_delivery::Model, Vec<SkippedTaskEntry>)> = deliveries
            .into_iter()
            .filter(|delivery| self.allow(delivery))
            .map(|delivery| {
                let skipped = SkippedTaskEntry::list_of(&delivery);
                (delivery, skipped)
            })
            .collect();
        let task_ids: Vec<TaskId> = visible
            .iter()
            .flat_map(|(_, skipped)| skipped.iter().map(|entry| entry.task))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let tasks: HashMap<TaskId, MTask> = gradient_db::tasks::with_ids(db, &task_ids)
            .await?
            .into_iter()
            .map(|task| (task.id, task))
            .collect();
        Ok(visible
            .into_iter()
            .map(|(delivery, skipped)| {
                let detail = self.skipped_tasks_text(&skipped, &tasks);
                let mut response = IncomingWebhookDeliveryResponse::from(delivery);
                response.detail = response.detail.or(detail);
                response
            })
            .collect())
    }

    fn skipped_tasks_text(
        &self,
        skipped: &[SkippedTaskEntry],
        tasks: &HashMap<TaskId, MTask>,
    ) -> Option<String> {
        let (visible, hidden): (Vec<_>, Vec<_>) = skipped
            .iter()
            .filter_map(|entry| Some((entry, tasks.get(&entry.task)?)))
            .partition(|(_, task)| self.project_names.contains_key(&task.project));
        let mut parts: Vec<String> = visible
            .into_iter()
            .map(|(entry, task)| format!("{}: {}", task.name, entry.reason.text()))
            .collect();
        parts.extend(tasks_in_other_projects(hidden.len()));
        (!parts.is_empty()).then(|| parts.join("; "))
    }
}

pub(crate) struct SummaryOptions<'a> {
    pub(crate) serve_url: &'a str,
    pub(crate) repository: Option<&'a str>,
}

pub(crate) struct ConnectionToSummarize {
    pub(crate) connection: MGitHostConnection,
    pub(crate) can_manage: bool,
}

pub(crate) async fn summaries(
    db: &impl sea_orm::ConnectionTrait,
    reader: &GitHostConnectionReaderScope<'_>,
    options: &SummaryOptions<'_>,
    rows: Vec<ConnectionToSummarize>,
) -> WebResult<Vec<GitHostConnectionSummary>> {
    let ids: Vec<GitHostConnectionId> = rows.iter().map(|row| row.connection.id).collect();

    let counts = connections::task_counts_by_connection_and_project(db, &ids).await?;
    let visibility = ReaderWebhookVisibility::of(
        db,
        reader,
        rows.iter()
            .map(|row| (&row.connection, row.can_manage))
            .collect(),
        counts.iter().map(|(_, project, _)| *project).collect(),
    )
    .await?;
    let mut task_counts: HashMap<GitHostConnectionId, u64> = HashMap::new();
    for (connection, project, count) in counts {
        if visibility.project_names.contains_key(&project) {
            *task_counts.entry(connection).or_default() += u64::try_from(count).unwrap_or(0);
        }
    }

    let visible_project_ids: Vec<ProjectId> = visibility.project_names.keys().copied().collect();
    let mut status_posts: HashMap<GitHostConnectionId, _> =
        connections::newest_commit_status_post_attempt_per_connection(
            db,
            &ids,
            &visible_project_ids,
        )
        .await?
        .into_iter()
        .filter_map(|post| Some((post.git_host_connection?, post)))
        .collect();

    let mut newest_visible: HashMap<GitHostConnectionId, incoming_webhook_delivery::Model> =
        HashMap::new();
    for delivery in gradient_db::incoming_deliveries::newest_per_connection_and_repository(db, &ids)
        .await?
        .into_iter()
        .filter(|delivery| visibility.allow(delivery))
    {
        let newer = newest_visible
            .get(&delivery.git_host_connection)
            .is_none_or(|known| known.created_at < delivery.created_at);
        if newer {
            newest_visible.insert(delivery.git_host_connection, delivery);
        }
    }
    let (delivering_connections, deliveries): (Vec<GitHostConnectionId>, Vec<_>) =
        newest_visible.into_iter().unzip();
    let mut last_deliveries: HashMap<GitHostConnectionId, IncomingWebhookDeliveryResponse> =
        delivering_connections
            .into_iter()
            .zip(
                visibility
                    .visible_delivery_responses(db, deliveries)
                    .await?,
            )
            .collect();

    let auto_add_project_names = project_names_visible_to_reader(
        db,
        reader,
        rows.iter()
            .filter_map(|row| row.connection.auto_add_project_id),
    )
    .await?;
    let has_github_login = match options.repository {
        Some(_) => user_has_github_login(db, reader.user.id).await?,
        None => false,
    };
    let mut owner_names: Vec<(GitHostConnectionOwnerByDatabaseId, GitHostConnectionOwner)> =
        Vec::new();
    let mut out = Vec::with_capacity(rows.len());
    for ConnectionToSummarize {
        connection,
        can_manage,
    } in rows
    {
        let owner_id = GitHostConnectionOwnerByDatabaseId::of(&connection);
        let owner = match owner_names.iter().find(|(id, _)| *id == owner_id) {
            Some((_, named)) => named.clone(),
            None => {
                let named = name_owner(db, owner_id).await?;
                owner_names.push((owner_id, named.clone()));
                named
            }
        };
        out.push(GitHostConnectionSummary {
            id: connection.id,
            owner,
            name: connection.name.clone(),
            display_name: connection.display_name.clone(),
            git_host_type: connection.git_host_type.as_path_segment().to_owned(),
            base_url: connection.base_url.clone(),
            allowed_repository_hosts: connection.allowed_repository_hosts.clone(),
            receives_events: connection.receives_events,
            reports_status: connection.reports_status,
            can_manage,
            managed: connection.managed,
            account_login: connection.account_login.clone(),
            github_installation_id: connection.github_installation_id,
            webhook_url: webhook_url(options.serve_url, &connection),
            access_token_expires_at: connection.access_token_expires_at,
            access_token_refreshes_automatically: connection.encrypted_refresh_token.is_some(),
            oauth2_sign_in: connection.oauth2_sign_in,
            last_delivery: last_deliveries.remove(&connection.id),
            refused_signature_count: connection.refused_signature_count,
            last_refused_signature_at: connection.last_refused_signature_at,
            last_status_post: status_posts.remove(&connection.id).map(|post| {
                task_commit_status_post_attempt_from_row_with_details_only_for_task_editor(
                    post, can_manage,
                )
            }),
            task_count: task_counts.get(&connection.id).copied().unwrap_or(0),
            repository_fit: options.repository.map(|repository| {
                let mut fit = repository_fit_for_git_host_connection(repository, &connection);
                fit.linked_account_can_grant =
                    linked_account_can_grant(&connection, has_github_login, repository, &fit);
                fit.missing_allowed_host = fit
                    .missing_allowed_host
                    .filter(|_| can_manage && !connection.managed);
                fit
            }),
            auto_add_project: connection
                .auto_add_project_id
                .and_then(|project| auto_add_project_names.get(&project).cloned()),
            auto_add_task_defaults: connection
                .github_installation_id
                .is_some()
                .then(|| connection.auto_add_task_defaults.clone()),
            pending_approval: connection.pending_approval,
        });
    }
    Ok(out)
}

pub(crate) async fn summaries_of_owner(
    db: &impl sea_orm::ConnectionTrait,
    reader: &GitHostConnectionReaderScope<'_>,
    owner: GitHostConnectionOwnerByDatabaseId,
    options: &SummaryOptions<'_>,
    can_manage: bool,
) -> WebResult<Vec<GitHostConnectionSummary>> {
    let rows = connections::of_owner(db, owner)
        .await?
        .into_iter()
        .map(|connection| ConnectionToSummarize {
            connection,
            can_manage,
        })
        .collect();
    summaries(db, reader, options, rows).await
}
