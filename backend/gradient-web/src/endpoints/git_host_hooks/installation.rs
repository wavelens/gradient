/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::delivery_log::tasks_tracking_repository;
use super::payloads::{
    GitHubInstallationPayload, GitHubInstallationRepositoriesPayload, GitHubRepository,
};
use crate::audit::Audit;
use crate::endpoints::git_host_connections::github_repository_grant::{
    GitHubPushGrantInputs, RepositoryPushPermission,
    create_repository_grant_from_github_push_access, find_user_by_github_id,
};
use crate::endpoints::projects::gradient_task_sync::start_gradient_toml_syncs;
use crate::error::WebResult;
use crate::helpers::OptionExt;
use crate::permissions::{Permission, mask_grants};
use crate::resource::Resource;
use anyhow::Context;
use gradient_ci::github_app_connection::GithubAppConnectionInput;
use gradient_ci::parse_owner_repo;
use gradient_db::default_task_triggers::replace_default_triggers;
use gradient_db::git_host_connection_repository_grants::filter_task_ids_by_git_host_connection_repository_grants;
use gradient_db::git_host_connections::{
    delete_connection_and_enable_task_polling, set_installation_suspended,
};
use gradient_db::lookup::by_id;
use gradient_db::project_git_repository::{
    load_repositories_for_host_connection, set_github_app_has_no_access,
};
use gradient_db::{DbContext, WebDb};
use gradient_git_host::github_app::UserPushAccess;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DatabaseConnection, TransactionTrait};
use std::collections::HashSet;
use tracing::{info, warn};

pub(super) async fn handle_github_installation(
    db: &WebDb,
    body: &[u8],
) -> WebResult<Option<MGitHostConnection>> {
    let payload: GitHubInstallationPayload = match serde_json::from_slice(body) {
        Ok(p) => p,
        Err(e) => {
            warn!(error = %e, "Failed to parse GitHub installation payload");
            return Ok(None);
        }
    };
    let installation_id = payload.installation.id;

    if payload.action == "deleted" {
        let txn = db.begin().await?;
        if let Some(connection) =
            gradient_db::git_host_connections::by_github_installation_id(&txn, installation_id)
                .await?
        {
            delete_connection_and_enable_task_polling(&txn, connection)
                .await
                .context(
                    "Failed to delete the Git host connection for the installation of the GitHub App",
                )?;
        }
        txn.commit().await?;
        return Ok(None);
    }

    let Some(creator) = gradient_db::access::superusers(db)
        .await?
        .into_iter()
        .next()
    else {
        warn!(
            installation_id,
            "No instance administrator for the connection to the Git host for the installation of the GitHub App. Skipping."
        );
        return Ok(None);
    };
    let account_login = payload.installation.account.login.as_str();
    let sender = payload.sender.and_then(|sender| sender.id);
    let sender_is_known = match sender {
        Some(sender) => find_user_by_github_id(db, sender).await?.is_some(),
        None => false,
    };
    let connection = crate::endpoints::git_host_connections::save_github_app_installation_and_link_tasks_when_new(
        db.inner(),
        GithubAppConnectionInput {
            installation_id,
            account_login: Some(account_login),
            installer_github_user_id: sender.and_then(|sender| i64::try_from(sender).ok()),
            approved: sender_is_known,
            creator: creator.id,
        },
        Default::default(),
    )
    .await
    .inspect_err(|e| warn!(error = %e, installation_id, "Failed to save the connection to the Git host for the installation of the GitHub App."))?;
    if connection.pending_approval {
        if let Some(suspended) = suspension_of_action(&payload.action) {
            set_installation_suspended(db.inner(), connection.id, suspended).await?;
        }
        info!(installation_id, connection = %connection.id, "Saved the GitHub App installation. There's no Gradient user linked to the GitHub account that installed the App. Approval is pending.");
        return Ok(None);
    }
    info!(installation_id, connection = %connection.id, account_login, "Stored a connection to the git host for the installation of the GitHub App.");
    Ok(Some(connection))
}

fn suspension_of_action(action: &str) -> Option<bool> {
    match action {
        "suspend" => Some(true),
        "unsuspend" => Some(false),
        _ => None,
    }
}

pub(super) async fn switch_task_triggers_for_coverage(
    db: &DbContext,
    connection: &MGitHostConnection,
    payload: &GitHubInstallationRepositoriesPayload,
) -> WebResult<()> {
    let (receives_events, repositories) = match payload.action.as_str() {
        "suspend" => (false, None),
        "unsuspend" => (true, None),
        "removed" => (false, Some(&payload.repositories_removed)),
        "added" => (true, Some(&payload.repositories_added)),
        "created" => (true, Some(&payload.repositories)),
        _ => return Ok(()),
    };
    let names: Option<HashSet<String>> = repositories.map(|repositories| {
        repositories
            .iter()
            .map(|repository| repository.full_name.to_ascii_lowercase())
            .collect()
    });
    let is_affected = |repository: &str| {
        names
            .as_ref()
            .is_none_or(|names| repo_identity(repository).is_some_and(|name| names.contains(&name)))
    };
    let txn = db.web_db.begin().await?;
    let mut connection = connection.clone();
    if let Some(suspended) = suspension_of_action(&payload.action) {
        set_installation_suspended(&txn, connection.id, suspended).await?;
        connection.installation_suspended = suspended;
    }
    let mut listed = load_repositories_for_host_connection(&txn, connection.id).await?;
    listed.retain(|entry| is_affected(&entry.repository));
    if repositories.is_some() {
        let ids: Vec<ProjectGitRepositoryId> = listed.iter().map(|entry| entry.id).collect();
        set_github_app_has_no_access(&txn, &ids, !receives_events).await?;
    }
    let mut tasks: Vec<TaskId> =
        gradient_db::git_host_connections::list_unmanaged_tasks(&txn, connection.id)
            .await?
            .into_iter()
            .filter(|task| !receives_events || task.source_repository.is_none())
            .filter(|task| is_affected(&task.repository))
            .map(|task| task.id)
            .collect();
    if receives_events {
        let granted =
            filter_task_ids_by_git_host_connection_repository_grants(&txn, connection.id, &tasks)
                .await?;
        tasks.retain(|task| granted.contains(task));
    }
    replace_default_triggers(&txn, receives_events.then_some(&connection), &tasks).await?;
    txn.commit().await?;
    if receives_events {
        start_gradient_toml_syncs(db, listed);
    }
    Ok(())
}

struct InstallationPushPermission<'a> {
    installer: u64,
    repositories: &'a [String],
}

impl RepositoryPushPermission for InstallationPushPermission<'_> {
    async fn user_can_push(
        &self,
        _installation_id: i64,
        github_user_id: u64,
        owner: &str,
        repo: &str,
    ) -> anyhow::Result<UserPushAccess> {
        let full_name = format!("{owner}/{repo}").to_ascii_lowercase();
        Ok(if !self.repositories.contains(&full_name) {
            UserPushAccess::RepositoryNotInInstallation
        } else if github_user_id == self.installer {
            UserPushAccess::CanPush
        } else {
            UserPushAccess::NoPushAccess
        })
    }
}

pub(super) async fn link_installed_repositories(
    db: &DatabaseConnection,
    audit: &Audit,
    connection: &MGitHostConnection,
    installer: Option<u64>,
    repositories: &[GitHubRepository],
) -> WebResult<()> {
    let Some(installer) = installer else {
        return Ok(());
    };
    let Some(user) = find_user_by_github_id(db, installer).await? else {
        return Ok(());
    };
    let installed: Vec<String> = repositories
        .iter()
        .map(|repository| repository.full_name.to_ascii_lowercase())
        .collect();
    let github = InstallationPushPermission {
        installer,
        repositories: &installed,
    };
    let inputs = GitHubPushGrantInputs {
        github: &github,
        audit,
        user: Some(user.id),
    };
    for full_name in &installed {
        let unlinked = tasks_tracking_repository(db, &format!("https://github.com/{full_name}"))
            .await?
            .into_iter()
            .filter(|task| {
                !task.managed
                    && task.source_repository.is_none()
                    && task.git_host_connection.is_none()
            });
        for task in unlinked {
            if !may_edit_task(db, &user, &task).await? {
                continue;
            }
            let project = by_id::<EProject, _>(db, task.project)
                .await?
                .or_not_found(Resource::Project)?;
            create_repository_grant_from_github_push_access(
                db,
                &inputs,
                connection,
                &project,
                &task.repository,
            )
            .await?;
        }
    }
    Ok(())
}

async fn may_edit_task(db: &impl ConnectionTrait, user: &MUser, task: &MTask) -> WebResult<bool> {
    Ok(user.superuser
        || gradient_db::access::project_permission_mask(db, task.project, user.id)
            .await?
            .is_some_and(|mask| mask_grants(mask, Permission::EditTask)))
}

pub(crate) fn repo_identity(url: &str) -> Option<String> {
    parse_owner_repo(url).map(|(owner, repo)| format!("{owner}/{repo}").to_ascii_lowercase())
}

pub(crate) fn event_repo_matches_task(event_repo_urls: &[String], task_repository: &str) -> bool {
    repo_identity(task_repository).is_some_and(|target| {
        event_repo_urls
            .iter()
            .filter_map(|url| repo_identity(url))
            .any(|identity| identity == target)
    })
}

pub(super) fn task_serves_repository(task_repository: &str, owner: &str, repo: &str) -> bool {
    repo_identity(task_repository)
        .is_some_and(|identity| identity == format!("{owner}/{repo}").to_ascii_lowercase())
}

pub(super) async fn resolve_github_app_targets(
    db: &WebDb,
    installation_id: i64,
    client_ip: std::net::IpAddr,
) -> WebResult<Vec<GitHostConnectionId>> {
    use crate::ip_allowlist::is_allowed as ip_allowed;

    let Some(connection) =
        gradient_db::git_host_connections::by_github_installation_id(db, installation_id).await?
    else {
        warn!(
            installation_id,
            "The webhook of the GitHub App received no handling: no connection to the Git host for that installation."
        );
        return Ok(Vec::new());
    };
    if connection.pending_approval {
        info!(installation_id, connection = %connection.id, "Ignored the event because the installation of the GitHub App still had no approval.");
        return Ok(Vec::new());
    }
    if !ip_allowed(
        client_ip,
        connection.allowed_ips.as_deref().unwrap_or_default(),
    ) {
        warn!(installation_id, connection = %connection.id, %client_ip, "GitHub App webhook from a source IP that is not on the allowed_ips list for this connection. Ignore this webhook.");
        return Ok(Vec::new());
    }
    Ok(vec![connection.id])
}

#[cfg(test)]
mod tests {
    use super::event_repo_matches_task;

    #[test]
    fn a_task_url_with_a_flake_directory_matches_its_push() {
        assert!(event_repo_matches_task(
            &["https://github.com/acme/infra.git".into()],
            "https://github.com/acme/infra?dir=nix"
        ));
    }

    #[test]
    fn event_repo_matches_task_is_host_agnostic_on_owner_repo() {
        let event = [
            "https://github.com/NuschtOS/search.nuschtos.de.git".to_string(),
            "git@github.com:NuschtOS/search.nuschtos.de.git".to_string(),
        ];
        for task in [
            "https://github.com/NuschtOS/search.nuschtos.de",
            "https://github.com/nuschtos/search.nuschtos.de.git",
            "git@github.com:NuschtOS/search.nuschtos.de.git",
        ] {
            assert!(event_repo_matches_task(&event, task), "{task}");
        }
    }

    #[test]
    fn event_repo_rejects_a_sibling_repo_in_the_same_project() {
        let event = ["https://github.com/NuschtOS/search.git".to_string()];
        assert!(!event_repo_matches_task(
            &event,
            "https://github.com/NuschtOS/search.nuschtos.de"
        ));
    }

    #[test]
    fn an_event_without_a_readable_repository_address_matches_no_task() {
        for event in [vec![], vec!["not-a-url".to_string()]] {
            assert!(!event_repo_matches_task(
                &event,
                "https://github.com/NuschtOS/search"
            ));
        }
    }

    #[test]
    fn event_repo_unparsable_task_never_matches() {
        let event = ["https://github.com/NuschtOS/search".to_string()];
        assert!(!event_repo_matches_task(&event, "not-a-url"));
    }

    mod installed_repositories {
        use super::super::*;
        use crate::audit::RequestInfo;
        use gradient_db::default_task_triggers::build_task_trigger_row_from_config_and_flags;
        use gradient_entity::git_host_connection_repository_grant::Entity as EGrant;
        use gradient_fixtures::database::TestDatabase;
        use gradient_fixtures::ids::user_id;
        use gradient_fixtures::{rows, test_date};
        use gradient_test_support::state::TestState;
        use gradient_types::consts::BASE_ROLE_WRITE_ID;
        use gradient_types::triggers::{ChangedFilePathFilter, TriggerConfig, TriggerType};

        fn polling_every(interval_secs: u32) -> TriggerConfig {
            TriggerConfig::Polling {
                interval_secs,
                branch: None,
                path_filter: ChangedFilePathFilter::default(),
            }
        }

        async fn insert_task_with_trigger(
            db: &DatabaseConnection,
            project: ProjectId,
            name: &str,
            repository: &str,
            trigger: TriggerConfig,
        ) -> TaskId {
            let task = gradient_db::rows::insert::<ETask, _>(
                db,
                MTask {
                    id: TaskId::now_v7(),
                    project,
                    name: name.into(),
                    repository: repository.into(),
                    ..rows::task()
                },
            )
            .await
            .unwrap();
            gradient_db::triggers::insert(
                db,
                build_task_trigger_row_from_config_and_flags(
                    task.id,
                    &trigger,
                    true,
                    true,
                    test_date(),
                ),
            )
            .await
            .unwrap();
            task.id
        }

        async fn trigger_active_flags(
            db: &DatabaseConnection,
            task: TaskId,
        ) -> Vec<(TriggerType, bool)> {
            let mut triggers = gradient_db::triggers::of_task(db, task).await.unwrap();
            triggers.sort_by_key(|trigger| (!trigger.is_default, trigger.id));
            triggers
                .into_iter()
                .map(|trigger| (trigger.trigger_type, trigger.active))
                .collect()
        }

        #[tokio::test]
        async fn installing_the_app_links_tasks_the_installer_can_edit_and_switches_only_unedited_polling()
         {
            let test_db = TestDatabase::create().await;
            let db = test_db.connection();
            gradient_db::rows::insert::<EUser, _>(&db, rows::user())
                .await
                .unwrap();
            gradient_db::user_identities::insert(&db, user_id(), "https://github.com", "4242")
                .await
                .unwrap();
            gradient_db::rows::insert::<ERole, _>(&db, rows::write_role())
                .await
                .unwrap();
            let project = gradient_db::rows::insert::<EProject, _>(&db, rows::project())
                .await
                .unwrap();
            gradient_db::rows::insert::<EProjectUser, _>(
                &db,
                rows::project_member(BASE_ROLE_WRITE_ID),
            )
            .await
            .unwrap();
            let foreign =
                gradient_db::rows::insert::<EProject, _>(&db, rows::project_named("other"))
                    .await
                    .unwrap();
            let untouched = insert_task_with_trigger(
                &db,
                project.id,
                "infra",
                "https://github.com/acme/infra",
                polling_every(300),
            )
            .await;
            let edited = insert_task_with_trigger(
                &db,
                project.id,
                "infra-nix",
                "https://github.com/acme/infra?dir=nix",
                polling_every(60),
            )
            .await;
            let not_editable = insert_task_with_trigger(
                &db,
                foreign.id,
                "infra",
                "https://github.com/acme/infra",
                polling_every(300),
            )
            .await;
            let connection = gradient_db::rows::insert::<EGitHostConnection, _>(
                &db,
                MGitHostConnection {
                    id: GitHostConnectionId::now_v7(),
                    name: "github-acme".into(),
                    display_name: "GitHub".into(),
                    git_host_type: GitHostType::GitHub,
                    receives_events: true,
                    reports_status: true,
                    github_installation_id: Some(9999),
                    account_login: Some("acme".into()),
                    created_by: Some(user_id()),
                    created_at: test_date(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let state = TestState::new()
                .web_db(db.clone())
                .worker_db(db.clone())
                .build();
            let audit = Audit::new(state.db(), RequestInfo::default());

            link_installed_repositories(
                &db,
                &audit,
                &connection,
                Some(4242),
                &[GitHubRepository {
                    full_name: "acme/infra".into(),
                }],
            )
            .await
            .unwrap();

            let tasks = test_db.rows::<ETask>().await;
            let connection_of = |task: TaskId| {
                tasks
                    .iter()
                    .find(|row| row.id == task)
                    .and_then(|row| row.git_host_connection)
            };
            assert_eq!(connection_of(untouched), Some(connection.id));
            assert_eq!(connection_of(edited), Some(connection.id));
            assert_eq!(connection_of(not_editable), None);
            assert_eq!(
                trigger_active_flags(&db, untouched).await,
                [
                    (TriggerType::ReporterPush, true),
                    (TriggerType::Polling, false),
                    (TriggerType::ReporterPullRequest, true)
                ]
            );
            assert_eq!(
                trigger_active_flags(&db, edited).await,
                [(TriggerType::Polling, true)]
            );
            assert_eq!(
                trigger_active_flags(&db, not_editable).await,
                [(TriggerType::Polling, true)]
            );
            let grants = test_db.rows::<EGrant>().await;
            assert_eq!(grants.len(), 1);
            assert_eq!(grants[0].project, project.id);
            test_db.finish().await;
        }
    }
}
