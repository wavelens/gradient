/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::{DynError, StateApplicator, StateFileManagedUserIdsByUsername, WarningWriters};
use crate::config::StateConfiguration;
use gradient_db::build_request_task::is_build_request_task;
use gradient_db::git_host_connections::{
    GitHostConnectionOwnerByDatabaseId, delete_connection_and_enable_task_polling,
};
use gradient_db::products::{
    DeleteRefusal, ProductOwner, count_published_sboms_for_task_or_project,
    delete_task_or_project_with_published_sboms,
};
use gradient_db::rows::delete_row_if_unreferenced;
use gradient_db::users::{
    delete_account_identity_links_and_clear_scim_external_id,
    revoke_previous_account_holder_access, update_user_and_delete_credentials_when_inactive,
};
use gradient_entity::*;
use gradient_types::git_host::GitHostConnectionOwner;
use gradient_types::*;
use sea_orm::sea_query::{Expr, Query};
use sea_orm::{ActiveModelTrait, ColumnTrait, Condition, EntityTrait, QueryFilter, Set};
use std::collections::{HashMap, HashSet};

const DELETED_PRODUCT_WARNING_RELEASE_LIMIT: usize = 20;

/// Each set is built from the value's `name` field, the same field every `apply_*`
/// writes. The attrset key would unmanage or delete rows whose Nix `name` was overridden away from
/// it.
pub(crate) struct ManagedKeepSets<'a> {
    project_names: HashSet<&'a String>,
    task_keys: HashSet<(&'a str, &'a str)>,
    cache_names: HashSet<&'a String>,
    team_names: HashSet<&'a String>,
}

pub(crate) fn managed_keep_sets(config: &StateConfiguration) -> ManagedKeepSets<'_> {
    ManagedKeepSets {
        project_names: config.projects.values().map(|o| &o.name).collect(),
        task_keys: config
            .tasks
            .values()
            .map(|t| (t.project.as_str(), t.name.as_str()))
            .collect(),
        cache_names: config.caches.values().map(|c| &c.name).collect(),
        team_names: config.teams.values().map(|t| &t.name).collect(),
    }
}

macro_rules! unmark_managed {
    ($db:expr, $entity:ident, $state_set:expr, $name_field:ident, $delete_state:expr, $label:literal) => {{
        let managed = $entity::Entity::find()
            .filter($entity::Column::Managed.eq(true))
            .all($db)
            .await?;
        for model in managed {
            if $state_set.contains(&model.$name_field) {
                continue;
            }
            let label_value = model.$name_field.clone();
            if $delete_state {
                $entity::Entity::delete_by_id(model.id).exec($db).await?;
                tracing::info!(kind = $label, name = %label_value, "Deleted managed entity");
            } else {
                let mut active: $entity::ActiveModel = model.into();
                active.managed = Set(false);
                active.update($db).await?;
                tracing::info!(kind = $label, name = %label_value, "Unmanaged entity");
            }
        }
    }};
}

macro_rules! unmark_managed_outside_state {
    ($db:expr, $entity:ident, $projects:expr) => {
        $entity::Entity::update_many()
            .col_expr($entity::Column::Managed, Expr::value(false))
            .filter($entity::Column::Managed.eq(true))
            .filter($entity::Column::Project.in_subquery($projects))
            .exec($db)
            .await?
    };
}

pub(super) fn log_kept_editable_entry(kind: &str, name: &str, published_sboms: u64) {
    if published_sboms > 0 {
        tracing::warn!(
            kind,
            name,
            published_sboms,
            "The state file stopped declaring this entry. Published SBOMs need to stay available, so the server kept the entry. Users can now edit this entry."
        );
    } else {
        tracing::info!(
            kind,
            name,
            "The state file stopped declaring this entry. Users can now change the entry."
        );
    }
}

pub(super) fn log_deleted_products(kind: &str, name: &str, releases: &[MProductRelease]) {
    if releases.is_empty() {
        tracing::info!(kind, name, "Deleted managed entity");
        return;
    }
    let versions: Vec<&str> = releases
        .iter()
        .take(DELETED_PRODUCT_WARNING_RELEASE_LIMIT)
        .map(|release| release.version.as_deref().unwrap_or("next release"))
        .collect();
    tracing::warn!(
        kind,
        name,
        deleted_releases = releases.len(),
        versions = versions.join(", "),
        "The state file has stopped declaring this entry. The server deleted the entry together with its releases and their answers. A new name in the state file counts as a new entry."
    );
}

impl<'a> StateApplicator<'a> {
    pub(crate) async fn unmark_removed_entities(
        &self,
        config: &StateConfiguration,
        delete_state: bool,
        state_users: &StateFileManagedUserIdsByUsername,
        warning_writers: &mut WarningWriters,
    ) -> Result<(), DynError> {
        let ManagedKeepSets {
            project_names,
            task_keys,
            cache_names,
            mut team_names,
        } = managed_keep_sets(config);
        let project_lookup = self.project_lookup().await?;
        let worker_keys: HashSet<(String, ProjectId)> = config
            .workers
            .values()
            .flat_map(|worker| {
                worker.projects.iter().filter_map(|project| {
                    project_lookup
                        .get(project)
                        .map(|peer_id| (worker.worker_id.clone(), *peer_id))
                })
            })
            .collect();
        let project_name_by_id: HashMap<ProjectId, String> = project_lookup
            .into_iter()
            .map(|(name, id)| (id, name))
            .collect();

        let db = self.db;

        let managed_projects = project::Entity::find()
            .filter(project::Column::Managed.eq(true))
            .all(db)
            .await?;
        for managed in managed_projects {
            if project_names.contains(&managed.name) {
                continue;
            }
            let owner = ProductOwner::Project(managed.id);
            let name = managed.name.clone();
            if !self
                .delete_missing_or_keep_editable(
                    owner,
                    "project",
                    &name,
                    delete_state,
                    warning_writers,
                )
                .await?
            {
                let mut active: project::ActiveModel = managed.into();
                active.managed = Set(false);
                active.update(db).await?;
            }
        }
        unmark_managed!(db, cache, cache_names, name, delete_state, "cache");
        self.delete_undeclared_api_keys(&config.api_keys, state_users)
            .await?;
        let local_workers_of_other_hosts = team_worker::Entity::find()
            .filter(team_worker::Column::HostName.ne(self.host_name))
            .all(db)
            .await?;
        let teams_of_other_hosts: Vec<String> = team::Entity::find()
            .filter(team::Column::Id.is_in(local_workers_of_other_hosts.iter().map(|w| w.team)))
            .all(db)
            .await?
            .into_iter()
            .map(|team| team.name)
            .collect();
        team_names.extend(&teams_of_other_hosts);
        unmark_managed!(db, team, team_names, name, delete_state, "team");
        self.make_retained_parent_children_editable().await?;

        self.unmark_removed_tasks(
            &task_keys,
            &project_name_by_id,
            delete_state,
            warning_writers,
        )
        .await?;
        self.make_unmanaged_sbom_items_editable().await?;
        self.delete_removed_repositories(config, &project_name_by_id)
            .await?;
        let team_name_by_id: HashMap<TeamId, String> = team::Entity::find()
            .all(db)
            .await?
            .into_iter()
            .map(|team| (team.id, team.name))
            .collect();
        self.delete_or_unmark_managed_git_host_connections_not_declared_in_state(
            config,
            &project_name_by_id,
            &team_name_by_id,
            delete_state,
        )
        .await?;

        let managed_workers = worker_registration::Entity::find()
            .filter(worker_registration::Column::Managed.eq(true))
            .all(db)
            .await?;
        for reg in managed_workers {
            let key = (reg.worker_id.clone(), reg.peer_id);
            if !worker_keys.contains(&key) {
                let worker_id = reg.worker_id.clone();
                let peer_id = reg.peer_id;
                if delete_state {
                    worker_registration::Entity::delete_by_id(reg.id)
                        .exec(db)
                        .await?;
                    tracing::info!(
                        worker_id,
                        %peer_id,
                        "Deleted worker registration"
                    );
                } else {
                    let mut active: worker_registration::ActiveModel = reg.into();
                    active.managed = Set(false);
                    active.active = Set(false);
                    active.update(db).await?;
                    tracing::info!(
                        worker_id,
                        %peer_id,
                        "Deactivated worker registration no longer declared in state"
                    );
                }
            }
        }

        let team_worker_ids: HashSet<&String> = config
            .workers
            .values()
            .filter(|w| w.team.is_some())
            .map(|w| &w.worker_id)
            .collect();
        let managed_team_workers = team_worker::Entity::find()
            .filter(team_worker::Column::Managed.eq(true))
            .filter(
                Condition::any()
                    .add(team_worker::Column::HostName.is_null())
                    .add(team_worker::Column::HostName.eq(self.host_name)),
            )
            .all(db)
            .await?;
        for worker in managed_team_workers {
            if team_worker_ids.contains(&worker.worker_id) {
                continue;
            }
            let worker_id = worker.worker_id.clone();
            if delete_state {
                team_worker::Entity::delete_by_id(worker.id)
                    .exec(db)
                    .await?;
                tracing::info!(worker_id, "Deleted team worker");
            } else {
                let mut active: team_worker::ActiveModel = worker.into();
                active.managed = Set(false);
                active.active = Set(false);
                active.update(db).await?;
                tracing::info!(
                    worker_id,
                    "Deactivated team worker no longer declared in state"
                );
            }
        }

        self.remove_undeclared_accounts(state_users, delete_state)
            .await?;
        self.unmark_removed_roles(config, &project_name_by_id, delete_state)
            .await?;
        self.remove_undeclared_roles(config, delete_state).await
    }

    async fn make_retained_parent_children_editable(&self) -> Result<(), DynError> {
        project_git_repository::Entity::update_many()
            .col_expr(project_git_repository::Column::Managed, Expr::value(false))
            .filter(project_git_repository::Column::Managed.eq(true))
            .filter(
                project_git_repository::Column::Project.in_subquery(
                    Query::select()
                        .column(project::Column::Id)
                        .from(project::Entity)
                        .and_where(project::Column::Managed.eq(false))
                        .to_owned(),
                ),
            )
            .exec(self.db)
            .await?;
        team_project::Entity::update_many()
            .col_expr(
                team_project::Column::GrantSource,
                Expr::value(TeamGrantSource::Manual),
            )
            .filter(team_project::Column::GrantSource.eq(TeamGrantSource::State))
            .filter(
                team_project::Column::Project.in_subquery(
                    Query::select()
                        .column(project::Column::Id)
                        .from(project::Entity)
                        .and_where(project::Column::Managed.eq(false))
                        .to_owned(),
                ),
            )
            .exec(self.db)
            .await?;
        team_cache::Entity::update_many()
            .col_expr(
                team_cache::Column::GrantSource,
                Expr::value(TeamGrantSource::Manual),
            )
            .filter(team_cache::Column::GrantSource.eq(TeamGrantSource::State))
            .filter(
                team_cache::Column::Cache.in_subquery(
                    Query::select()
                        .column(cache::Column::Id)
                        .from(cache::Entity)
                        .and_where(cache::Column::Managed.eq(false))
                        .to_owned(),
                ),
            )
            .exec(self.db)
            .await?;
        team_user::Entity::update_many()
            .col_expr(
                team_user::Column::Source,
                Expr::value(TeamMemberSource::Api),
            )
            .filter(team_user::Column::Source.eq(TeamMemberSource::State))
            .filter(
                team_user::Column::Team.in_subquery(
                    Query::select()
                        .column(team::Column::Id)
                        .from(team::Entity)
                        .and_where(team::Column::Managed.eq(false))
                        .to_owned(),
                ),
            )
            .exec(self.db)
            .await?;
        Ok(())
    }

    async fn remove_undeclared_accounts(
        &self,
        state_users: &StateFileManagedUserIdsByUsername,
        delete_state: bool,
    ) -> Result<(), DynError> {
        let state_accounts = user::Entity::find()
            .filter(user::Column::AccountOrigin.eq(AccountOrigin::DeclaredInStateFile))
            .filter(
                Condition::any()
                    .add(user::Column::Managed.eq(true))
                    .add_option(delete_state.then(|| user::Column::Active.eq(false))),
            )
            .all(self.db)
            .await?;
        for account in state_accounts {
            if state_users.contains_user_id(account.id) {
                continue;
            }
            let username = account.username.clone();
            if delete_state {
                if delete_row_if_unreferenced::<user::Entity>(self.db, account.id).await? {
                    tracing::info!(%username, "Deleted managed user");
                    continue;
                }
                revoke_previous_account_holder_access(self.db, account.id).await?;
                delete_account_identity_links_and_clear_scim_external_id(self.db, account.id)
                    .await?;
                if !account.managed {
                    continue;
                }
                tracing::warn!(
                    %username,
                    "Other objects still reference this user. Gradient disabled the user instead of deleting the account."
                );
            }
            let mut active: user::ActiveModel = account.into();
            active.managed = Set(false);
            active.superuser = Set(false);
            active.active = Set(false);
            update_user_and_delete_credentials_when_inactive(self.db, active).await?;
            tracing::info!(%username, "Deactivated user no longer declared in state");
        }
        Ok(())
    }

    async fn unmark_removed_tasks(
        &self,
        task_keys: &HashSet<(&str, &str)>,
        project_name_by_id: &HashMap<ProjectId, String>,
        delete_state: bool,
        warning_writers: &mut WarningWriters,
    ) -> Result<(), DynError> {
        let managed_tasks = task::Entity::find()
            .filter(task::Column::Managed.eq(true))
            .all(self.db)
            .await?;
        for managed in managed_tasks {
            if is_build_request_task(&managed) {
                continue;
            }
            let project_name = project_name_by_id
                .get(&managed.project)
                .map_or("", String::as_str);
            if task_keys.contains(&(project_name, managed.name.as_str())) {
                continue;
            }
            let owner = ProductOwner::Task {
                task: managed.id,
                project: managed.project,
            };
            let name = format!("{project_name}/{}", managed.name);
            if !self
                .delete_missing_or_keep_editable(
                    owner,
                    "task",
                    &name,
                    delete_state,
                    warning_writers,
                )
                .await?
            {
                let mut active: task::ActiveModel = managed.into();
                active.managed = Set(false);
                active.update(self.db).await?;
            }
        }
        Ok(())
    }

    async fn delete_missing_or_keep_editable(
        &self,
        owner: ProductOwner,
        kind: &'static str,
        name: &str,
        delete_state: bool,
        warning_writers: &mut WarningWriters,
    ) -> Result<bool, DynError> {
        let published_sboms = if delete_state {
            match delete_task_or_project_with_published_sboms(self.db, owner, 0).await? {
                Err(DeleteRefusal::PublishedSbomsExist { count }) => count,
                Err(DeleteRefusal::DeleteInProgress | DeleteRefusal::NotFoundOrNotInProject) => {
                    return Ok(true);
                }
                Ok(releases) => {
                    let name = name.to_owned();
                    warning_writers.push(Box::new(move || {
                        log_deleted_products(kind, &name, &releases);
                    }));
                    return Ok(true);
                }
            }
        } else {
            count_published_sboms_for_task_or_project(self.db, owner).await?
        };
        log_kept_editable_entry(kind, name, published_sboms);
        Ok(false)
    }

    async fn make_unmanaged_sbom_items_editable(&self) -> Result<(), DynError> {
        let projects = || {
            Query::select()
                .column(project::Column::Id)
                .from(project::Entity)
                .and_where(project::Column::Managed.eq(false))
                .to_owned()
        };
        let tasks = Query::select()
            .column(task::Column::Id)
            .from(task::Entity)
            .and_where(task::Column::Managed.eq(false))
            .to_owned();
        product::Entity::update_many()
            .col_expr(product::Column::Managed, Expr::value(false))
            .filter(product::Column::Managed.eq(true))
            .filter(product::Column::Task.in_subquery(tasks))
            .exec(self.db)
            .await?;
        unmark_managed_outside_state!(self.db, manufacturer, projects());
        unmark_managed_outside_state!(self.db, custom_license, projects());
        unmark_managed_outside_state!(self.db, lock_file_parser, projects());
        unmark_managed_outside_state!(self.db, project_file_pattern, projects());
        Ok(())
    }

    async fn delete_removed_repositories(
        &self,
        config: &StateConfiguration,
        project_name_by_id: &HashMap<ProjectId, String>,
    ) -> Result<(), DynError> {
        let declared: HashSet<(&str, Option<String>)> = config
            .projects
            .values()
            .flat_map(|project| {
                project
                    .task_repositories
                    .iter()
                    .map(|entry| (project.name.as_str(), repository_url_key(&entry.repository)))
            })
            .collect();
        for entry in project_git_repository::Entity::find()
            .filter(project_git_repository::Column::Managed.eq(true))
            .all(self.db)
            .await?
        {
            let project = project_name_by_id
                .get(&entry.project)
                .map_or("", String::as_str);
            if !declared.contains(&(project, repository_url_key(&entry.repository))) {
                project_git_repository::Entity::delete_by_id(entry.id)
                    .exec(self.db)
                    .await?;
            }
        }
        Ok(())
    }

    async fn unmark_removed_roles(
        &self,
        config: &StateConfiguration,
        project_name_by_id: &HashMap<ProjectId, String>,
        delete_state: bool,
    ) -> Result<(), DynError> {
        let role_keys: HashSet<(&str, &str)> = config
            .roles
            .values()
            .map(|r| (r.project.as_str(), r.name.as_str()))
            .collect();
        let managed_roles = role::Entity::find()
            .filter(role::Column::Managed.eq(true))
            .all(self.db)
            .await?;
        for managed in managed_roles {
            let Some(owner_name) = managed.project.and_then(|id| project_name_by_id.get(&id))
            else {
                continue;
            };
            if role_keys.contains(&(owner_name.as_str(), managed.name.as_str())) {
                continue;
            }
            let role_name = managed.name.clone();
            if delete_state {
                if delete_row_if_unreferenced::<role::Entity>(self.db, managed.id).await? {
                    tracing::info!(role = %role_name, "Deleted managed role");
                    continue;
                }
                tracing::warn!(
                    role = %role_name,
                    "Project members or teams still had this role. The server kept the role. The state file no longer managed it."
                );
            }
            let mut active: role::ActiveModel = managed.into();
            active.managed = Set(false);
            active.update(self.db).await?;
            tracing::info!(role = %role_name, "Unmarked managed role");
        }
        Ok(())
    }

    async fn remove_undeclared_roles(
        &self,
        config: &StateConfiguration,
        delete_state: bool,
    ) -> Result<(), DynError> {
        let declared: HashSet<(&str, &str)> = config
            .caches
            .values()
            .flat_map(|cache| {
                cache
                    .roles
                    .iter()
                    .map(|role| (cache.name.as_str(), role.name.as_str()))
            })
            .collect();
        let cache_name_by_id: HashMap<CacheId, String> = cache::Entity::find()
            .all(self.db)
            .await?
            .into_iter()
            .map(|cache| (cache.id, cache.name))
            .collect();
        let managed_roles = cache_role::Entity::find()
            .filter(cache_role::Column::Managed.eq(true))
            .all(self.db)
            .await?;
        for managed in managed_roles {
            let Some(cache_name) = managed.cache.and_then(|id| cache_name_by_id.get(&id)) else {
                continue;
            };
            if declared.contains(&(cache_name.as_str(), managed.name.as_str())) {
                continue;
            }
            let role_name = managed.name.clone();
            if delete_state {
                if !gradient_db::teams::grants::cache_role_granted_to_a_team(self.db, managed.id)
                    .await?
                    && delete_row_if_unreferenced::<cache_role::Entity>(self.db, managed.id).await?
                {
                    tracing::info!(cache = %cache_name, role = %role_name, "Deleted managed cache role");
                    continue;
                }
                tracing::warn!(
                    cache = %cache_name,
                    role = %role_name,
                    "Members or teams still use the cache role. Gradient kept the role, but the state file no longer manages it."
                );
            }
            let mut active: cache_role::ActiveModel = managed.into();
            active.managed = Set(false);
            active.update(self.db).await?;
            tracing::info!(cache = %cache_name, role = %role_name, "Unmarked managed cache role");
        }
        Ok(())
    }

    async fn delete_or_unmark_managed_git_host_connections_not_declared_in_state(
        &self,
        config: &StateConfiguration,
        project_name_by_id: &HashMap<ProjectId, String>,
        team_name_by_id: &HashMap<TeamId, String>,
        delete_state: bool,
    ) -> Result<(), DynError> {
        let declared: HashSet<(GitHostConnectionOwner, &str)> = config
            .git_host_connections
            .values()
            .filter_map(|c| Some((c.owner.parse().ok()?, c.name.as_str())))
            .collect();
        let managed_connections = EGitHostConnection::find()
            .filter(CGitHostConnection::Managed.eq(true))
            .all(self.db)
            .await?;
        for managed in managed_connections {
            let owner = match GitHostConnectionOwnerByDatabaseId::of(&managed) {
                GitHostConnectionOwnerByDatabaseId::Instance => GitHostConnectionOwner::Instance,
                GitHostConnectionOwnerByDatabaseId::Team(id) => {
                    let Some(name) = team_name_by_id.get(&id) else {
                        continue;
                    };
                    GitHostConnectionOwner::Team { name: name.clone() }
                }
                GitHostConnectionOwnerByDatabaseId::Project(id) => {
                    let Some(name) = project_name_by_id.get(&id) else {
                        continue;
                    };
                    GitHostConnectionOwner::Project { name: name.clone() }
                }
            };
            if declared.contains(&(owner.clone(), managed.name.as_str())) {
                continue;
            }
            let name = managed.name.clone();
            if delete_state {
                delete_connection_and_enable_task_polling(self.db, managed).await?;
                tracing::info!(%owner, %name, "Deleted the managed connection to the Git host.");
            } else {
                let mut active: AGitHostConnection = managed.into();
                active.managed = Set(false);
                active.update(self.db).await?;
                tracing::info!(%owner, %name, "Unmarked Connection to a Managed Git Host");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod keep_set_tests {
    use super::*;

    #[test]
    fn keep_sets_track_inner_name_not_attrset_key() {
        let json = serde_json::json!({
            "users": {
                "alice-key": {
                    "username": "alice",
                    "name": "Alice",
                    "email": "alice@example.com",
                    "password_file": "/dev/null"
                }
            },
            "projects": {
                "acme-key": {
                    "name": "acme",
                    "display_name": "ACME",
                    "private_key_file": "/dev/null",
                    "public": false,
                    "created_by": "alice"
                }
            },
            "tasks": {
                "foo-key": {
                    "name": "main",
                    "project": "acme",
                    "display_name": "Main",
                    "repository": "https://example.com/r.git",
                    "created_by": "alice"
                }
            },
            "caches": {
                "cache-key": {
                    "name": "primary",
                    "display_name": "Primary",
                    "signing_key_file": "/dev/null",
                    "public": false,
                    "created_by": "alice"
                }
            },
            "api_keys": {
                "key-key": {
                    "name": "ci-runner",
                    "key_file": "/dev/null",
                    "owned_by": "alice",
                    "permissions": ["viewProject"]
                }
            }
        });
        let cfg: StateConfiguration = serde_json::from_value(json).unwrap();
        let sets = managed_keep_sets(&cfg);

        let acme = "acme".to_string();
        let acme_key = "acme-key".to_string();
        assert!(sets.project_names.contains(&acme));
        assert!(!sets.project_names.contains(&acme_key));

        assert!(sets.task_keys.contains(&("acme", "main")));
        assert!(!sets.task_keys.contains(&("acme", "foo-key")));
        assert!(!sets.task_keys.contains(&("acme-pr", "main")));

        let primary = "primary".to_string();
        let cache_key = "cache-key".to_string();
        assert!(sets.cache_names.contains(&primary));
        assert!(!sets.cache_names.contains(&cache_key));
    }
}

#[cfg(test)]
mod managed_git_host_connection_reconciliation_tests {
    use super::*;
    use gradient_fixtures::mock::{all_statements, mock_db};
    use sea_orm::{DatabaseConnection, MockExecResult, Statement};

    struct Owners {
        acme: ProjectId,
        other: ProjectId,
        platform: TeamId,
    }

    impl Owners {
        fn new() -> Self {
            Self {
                acme: ProjectId::now_v7(),
                other: ProjectId::now_v7(),
                platform: TeamId::now_v7(),
            }
        }
    }

    fn state_listing_hook_of_acme_and_forge_of_platform_and_instance() -> StateConfiguration {
        let connection = |name: &str, owner: &str| {
            serde_json::json!({
                "name": name,
                "owner": owner,
                "git_host_type": "gitea",
                "created_by": "alice"
            })
        };
        serde_json::from_value(serde_json::json!({
            "git_host_connections": {
                "acme-hook": connection("hook", "project/acme"),
                "platform-forge": connection("forge", "team/platform"),
                "instance-forge": connection("forge", "instance"),
            }
        }))
        .unwrap()
    }

    fn managed_row(
        name: &str,
        project: Option<ProjectId>,
        owner_team: Option<TeamId>,
    ) -> MGitHostConnection {
        MGitHostConnection {
            id: GitHostConnectionId::now_v7(),
            project,
            owner_team,
            name: name.into(),
            managed: true,
            ..Default::default()
        }
    }

    async fn reconcile(db: &DatabaseConnection, owners: &Owners, delete: bool) {
        let transaction = sea_orm::TransactionTrait::begin(db).await.unwrap();
        let app = StateApplicator {
            db: &transaction,
            crypt_secret_file: "",
            credentials_dir: std::path::Path::new(""),
            host_name: "host",
            email_enabled: false,
            serve_url: "",
            user_url_destination_allowlist: &Default::default(),
        };
        let project_name_by_id = HashMap::from([
            (owners.acme, "acme".to_string()),
            (owners.other, "other".to_string()),
        ]);
        let team_name_by_id = HashMap::from([(owners.platform, "platform".to_string())]);
        app.delete_or_unmark_managed_git_host_connections_not_declared_in_state(
            &state_listing_hook_of_acme_and_forge_of_platform_and_instance(),
            &project_name_by_id,
            &team_name_by_id,
            delete,
        )
        .await
        .unwrap();
        transaction.commit().await.unwrap();
    }

    fn mentions(statement: &Statement, id: GitHostConnectionId) -> bool {
        format!("{:?}", statement.values).contains(&id.to_string())
    }

    #[tokio::test]
    async fn delete_mode_deletes_managed_connections_missing_from_state_by_owner_and_name_and_keeps_listed_connection()
     {
        let owners = Owners::new();
        let listed = [
            managed_row("hook", Some(owners.acme), None),
            managed_row("forge", None, Some(owners.platform)),
            managed_row("forge", None, None),
        ];
        let removed = [
            managed_row("hook", Some(owners.other), None),
            managed_row("hook", None, Some(owners.platform)),
            managed_row("hook", None, None),
        ];
        let deleted = MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let mut db = mock_db()
            .append_query_results([listed.iter().chain(&removed).cloned().collect::<Vec<_>>()])
            .append_exec_results(std::iter::repeat_n(deleted, removed.len()));
        for row in &removed {
            db = db
                .append_query_results([vec![row.clone()]])
                .append_query_results([Vec::<MTask>::new()]);
        }
        let db = db.into_connection();

        reconcile(&db, &owners, true).await;

        let deletes: Vec<Statement> = all_statements(db.into_transaction_log())
            .into_iter()
            .filter(|s| s.sql.starts_with("DELETE FROM \"git_host_connection\""))
            .collect();
        assert_eq!(deletes.len(), removed.len());
        for row in &removed {
            assert!(deletes.iter().any(|s| mentions(s, row.id)));
        }
        for row in &listed {
            assert!(!deletes.iter().any(|s| mentions(s, row.id)));
        }
    }

    #[tokio::test]
    async fn removed_connection_is_unmanaged_and_not_deleted_when_delete_mode_is_off() {
        let owners = Owners::new();
        let listed = managed_row("hook", Some(owners.acme), None);
        let removed = managed_row("old-hook", Some(owners.acme), None);
        let db = mock_db()
            .append_query_results([vec![listed.clone(), removed.clone()]])
            .append_query_results([vec![MGitHostConnection {
                managed: false,
                ..removed.clone()
            }]])
            .into_connection();

        reconcile(&db, &owners, false).await;

        let log = all_statements(db.into_transaction_log());
        assert!(!log.iter().any(|s| s.sql.starts_with("DELETE")));
        let updates: Vec<&Statement> = log
            .iter()
            .filter(|s| s.sql.starts_with("UPDATE \"git_host_connection\""))
            .collect();
        assert_eq!(updates.len(), 1);
        assert!(mentions(updates[0], removed.id));
        assert!(format!("{:?}", updates[0].values).contains("Bool(Some(false))"));
    }
}
