/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::delivery_log::tasks_tracking_repository;
use super::payloads::GitHubRepository;
use crate::audit::{Audit, RequestInfo};
use crate::endpoints::git_host_connections::GitHostConnectionRefusal;
use crate::endpoints::projects::project_creation::queue_first_evaluation;
use crate::endpoints::tasks::management::{
    create_task_with_triggers, write_task_creation_audit_log,
};
use crate::error::WebResult;
use crate::helpers::OptionExt;
use crate::resource::Resource;
use anyhow::Context;
use gradient_api_types::MakeTaskRequest;
use gradient_core::FlakeNixAnswerCache;
use gradient_db::git_host_connection_repository_grants::{
    GitHostConnectionRepositoryGrantCheck, NewGitHostConnectionRepositoryGrant,
    check_git_host_connection_task_repository_access_with_grants,
    check_git_host_connection_task_repository_access_without_grants,
};
use gradient_db::lookup::{by_id, lock_for_admin_change};
use gradient_db::{DbContext, WebDb};
use gradient_entity::git_host_connection_repository_grant::RepositoryGrantSource;
use gradient_git_host::InstallationTokenClient;
use gradient_types::consts::DEFAULT_TASK_WILDCARD;
use gradient_types::input::vec_to_hex;
use gradient_types::*;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, TransactionTrait};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;
use tracing::{info, warn};

pub(super) trait RepositoryHasFlakeFile {
    async fn has_flake_nix(
        &self,
        installation_id: i64,
        full_name: &str,
        git_ref: Option<&str>,
    ) -> anyhow::Result<bool>;
}

pub(super) struct GitHubAppInstallationTokenApiCall<'a> {
    http: &'a HttpClientForUserSuppliedUrls,
    app: Option<&'a GitHubAppConfig>,
    installation_clients: Mutex<HashMap<i64, InstallationTokenClient>>,
    flake_nix_presence: &'a FlakeNixAnswerCache,
}

impl<'a> GitHubAppInstallationTokenApiCall<'a> {
    pub(super) fn new(db: &'a DbContext, flake_nix_presence: &'a FlakeNixAnswerCache) -> Self {
        Self {
            http: &db.user_supplied_url_http_client,
            app: db.config.github_app.as_ref(),
            installation_clients: Mutex::default(),
            flake_nix_presence,
        }
    }

    async fn installation_token_client(
        &self,
        installation_id: i64,
    ) -> anyhow::Result<InstallationTokenClient> {
        let cached = self
            .installation_clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&installation_id)
            .cloned();
        if let Some(client) = cached {
            return Ok(client);
        }
        let app = self.app.context("This server has no GitHub App.")?;
        let pem = tokio::fs::read_to_string(&app.private_key_file)
            .await
            .context("read GitHub App private key")?;
        let client = InstallationTokenClient::new_for_installation(
            self.http,
            app.app_id,
            &pem,
            installation_id,
        )
        .await?;
        self.installation_clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(installation_id, client.clone());
        Ok(client)
    }
}

impl RepositoryHasFlakeFile for GitHubAppInstallationTokenApiCall<'_> {
    async fn has_flake_nix(
        &self,
        installation_id: i64,
        full_name: &str,
        git_ref: Option<&str>,
    ) -> anyhow::Result<bool> {
        let key = git_ref.map(|commit| (installation_id, full_name.to_owned(), commit.to_owned()));
        if let Some(known) = key
            .as_ref()
            .and_then(|key| self.flake_nix_presence.get(key, Instant::now()))
        {
            return Ok(known);
        }
        let present = self
            .installation_token_client(installation_id)
            .await?
            .has_flake_nix(full_name, git_ref)
            .await?;
        if let Some(key) = key {
            self.flake_nix_presence.set(key, present, Instant::now());
        }
        Ok(present)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RepositoryToAdd {
    pub(super) full_name: String,
    pub(super) git_ref: Option<String>,
}

impl RepositoryToAdd {
    fn url(&self) -> String {
        format!("https://github.com/{}", self.full_name)
    }
}

impl From<GitHubRepository> for RepositoryToAdd {
    fn from(repository: GitHubRepository) -> Self {
        Self {
            full_name: repository.full_name,
            git_ref: None,
        }
    }
}

pub(super) fn repository_to_add_from_webhook(
    body: &[u8],
    commit_hash: &[u8],
) -> Option<RepositoryToAdd> {
    let payload: serde_json::Value = serde_json::from_slice(body).ok()?;
    let full_name = payload["repository"]["full_name"].as_str()?;
    Some(RepositoryToAdd {
        full_name: full_name.to_owned(),
        git_ref: (!commit_hash.is_empty()).then(|| vec_to_hex(commit_hash)),
    })
}

#[derive(Debug)]
pub(super) enum RepoTaskOutcome {
    NoProjectForNewRepo,
    AlreadyTracked,
    NoFlakeNix,
    Created(Box<MTask>),
}

pub(super) async fn create_task_for_new_repository(
    db: &DbContext,
    flake: &impl RepositoryHasFlakeFile,
    connection: GitHostConnectionId,
    repository: &RepositoryToAdd,
) -> WebResult<RepoTaskOutcome> {
    let Some(row) = by_id::<EGitHostConnection, _>(&db.web_db, connection).await? else {
        return Ok(RepoTaskOutcome::NoProjectForNewRepo);
    };
    let (Some(_), Some(installation_id)) = (row.auto_add_project_id, row.github_installation_id)
    else {
        return Ok(RepoTaskOutcome::NoProjectForNewRepo);
    };
    let url = repository.url();
    if task_builds_repo_url(&db.web_db, &url, &row).await? {
        return Ok(RepoTaskOutcome::AlreadyTracked);
    }
    if !flake
        .has_flake_nix(
            installation_id,
            &repository.full_name,
            repository.git_ref.as_deref(),
        )
        .await?
    {
        return Ok(RepoTaskOutcome::NoFlakeNix);
    }

    let audit = Audit::new(db.clone(), RequestInfo::default());
    let tx = db.web_db.inner().begin().await?;
    let outcome = create_task_for_untracked_repository(&tx, db, &audit, connection, &url).await?;
    tx.commit().await?;
    if let RepoTaskOutcome::Created(task) = &outcome {
        write_task_creation_audit_log(&audit, task).await;
        info!(task = %task.id, repository = %url, %connection, "Added a task for a new repository from an installation of the GitHub App.");
    }
    Ok(outcome)
}

pub(super) async fn auto_add_task_connections(
    db: &impl ConnectionTrait,
    connections: &[GitHostConnectionId],
    repository: &RepositoryToAdd,
) -> Result<Vec<GitHostConnectionId>, DbErr> {
    let url = repository.url();
    let mut adding = Vec::new();
    for &connection in connections {
        let Some(row) = by_id::<EGitHostConnection, _>(db, connection).await? else {
            continue;
        };
        if row.auto_add_project_id.is_some()
            && row.github_installation_id.is_some()
            && !task_builds_repo_url(db, &url, &row).await?
        {
            adding.push(connection);
        }
    }
    Ok(adding)
}

async fn task_builds_repo_url(
    db: &impl ConnectionTrait,
    url: &str,
    connection: &MGitHostConnection,
) -> Result<bool, DbErr> {
    Ok(tasks_tracking_repository(db, url)
        .await?
        .iter()
        .any(|task| {
            task.git_host_connection == Some(connection.id)
                || Some(task.project) == connection.auto_add_project_id
        }))
}

pub(super) fn spawn_added_repository_evaluations(
    db: DbContext,
    flake_nix_presence: Arc<FlakeNixAnswerCache>,
    connection: MGitHostConnection,
    repositories: Vec<GitHubRepository>,
) {
    if connection.auto_add_project_id.is_none() || repositories.is_empty() {
        return;
    }
    let shutdown = db.shutdown.clone();
    shutdown.spawn(async move {
        let flake = GitHubAppInstallationTokenApiCall::new(&db, &flake_nix_presence);
        queue_added_repository_evaluations(&db, &flake, &connection, repositories).await;
    });
}

async fn queue_added_repository_evaluations(
    db: &DbContext,
    flake: &impl RepositoryHasFlakeFile,
    connection: &MGitHostConnection,
    repositories: Vec<GitHubRepository>,
) {
    for repository in repositories.into_iter().map(RepositoryToAdd::from) {
        let queued =
            match create_task_for_new_repository(db, flake, connection.id, &repository).await {
                Ok(RepoTaskOutcome::Created(task)) => {
                    queue_first_evaluation_of(&db.web_db, &task).await
                }
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            };
        if let Err(e) = queued {
            warn!(error = %e, repository = %repository.full_name, connection = %connection.id, "Failed to add a task for a repository that no task tracks.");
        }
    }
}

async fn queue_first_evaluation_of(web_db: &WebDb, task: &MTask) -> WebResult<()> {
    let tx = web_db.inner().begin().await?;
    queue_first_evaluation(&tx, task).await?;
    tx.commit().await?;
    Ok(())
}

async fn create_task_for_untracked_repository(
    tx: &DatabaseTransaction,
    db: &DbContext,
    audit: &Audit,
    connection: GitHostConnectionId,
    url: &str,
) -> WebResult<RepoTaskOutcome> {
    let Some(connection) = lock_for_admin_change::<EGitHostConnection, _>(tx, connection).await?
    else {
        return Ok(RepoTaskOutcome::NoProjectForNewRepo);
    };
    let Some(project) = connection.auto_add_project_id else {
        return Ok(RepoTaskOutcome::NoProjectForNewRepo);
    };
    let Some(project) = by_id::<EProject, _>(tx, project).await? else {
        return Ok(RepoTaskOutcome::NoProjectForNewRepo);
    };
    if task_builds_repo_url(tx, url, &connection).await? {
        return Ok(RepoTaskOutcome::AlreadyTracked);
    }
    let user = by_id::<EUser, _>(tx, connection.created_by)
        .await?
        .or_not_found(Resource::User)?;
    ensure_repository_grant(tx, &connection, &project, url).await?;
    let task = create_task_with_triggers(
        tx,
        db,
        audit,
        &user,
        &project,
        MakeTaskRequest {
            name: None,
            display_name: None,
            description: String::new(),
            repository: url.to_owned(),
            wildcard: DEFAULT_TASK_WILDCARD.to_owned(),
            concurrency: None,
            wait_for_workers: None,
            retry_failed_builds: None,
            multi_node_evaluation: None,
            exec_enabled: None,
            restrict_evaluation_fetches: None,
            extra_allowed_uri_prefixes: None,
            triggers: None,
            git_host_connection: Some(connection.id),
            report_status: None,
            kind: None,
            channel_branch: None,
        },
    )
    .await?;
    Ok(RepoTaskOutcome::Created(Box::new(task)))
}

async fn ensure_repository_grant(
    tx: &DatabaseTransaction,
    connection: &MGitHostConnection,
    project: &MProject,
    url: &str,
) -> WebResult<()> {
    let GitHostConnectionRepositoryGrantCheck {
        repository,
        needs_grant,
    } = check_git_host_connection_task_repository_access_without_grants(connection, project, url)
        .map_err(|refusal| {
        GitHostConnectionRefusal::GitHostConnectionCannotActOnTaskRepository {
            id: connection.id,
            refusal,
        }
    })?;
    if !needs_grant {
        return Ok(());
    }
    let grants =
        gradient_db::git_host_connection_repository_grants::of_project(tx, project.id).await?;
    if check_git_host_connection_task_repository_access_with_grants(
        connection, project, url, &grants,
    )
    .is_ok()
    {
        return Ok(());
    }
    gradient_db::git_host_connection_repository_grants::insert(
        tx,
        NewGitHostConnectionRepositoryGrant {
            connection: connection.id,
            project: project.id,
            repository_owner: &repository.owner,
            repository_name: Some(&repository.name),
            source: RepositoryGrantSource::Admin,
            created_by: Some(connection.created_by),
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::git_host_connection_repository_grant::Entity as EGrant;
    use gradient_entity::pending_delivery::{self, PendingDeliveryKind};
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::ids::user_id;
    use gradient_fixtures::{rows, test_date};
    use gradient_test_support::state::TestState;
    use sea_orm::DatabaseConnection;
    use std::sync::Mutex;

    struct FixedFlakeFileAnswerRecorder {
        has_flake: bool,
        asked: Mutex<Vec<(i64, String, Option<String>)>>,
    }

    impl FixedFlakeFileAnswerRecorder {
        fn answering(has_flake: bool) -> Self {
            Self {
                has_flake,
                asked: Mutex::new(Vec::new()),
            }
        }

        fn asked(&self) -> Vec<(i64, String, Option<String>)> {
            self.asked.lock().unwrap().clone()
        }
    }

    impl RepositoryHasFlakeFile for FixedFlakeFileAnswerRecorder {
        async fn has_flake_nix(
            &self,
            installation_id: i64,
            full_name: &str,
            git_ref: Option<&str>,
        ) -> anyhow::Result<bool> {
            self.asked.lock().unwrap().push((
                installation_id,
                full_name.to_owned(),
                git_ref.map(str::to_owned),
            ));
            Ok(self.has_flake)
        }
    }

    async fn insert_acme_auto_add_connection(
        db: &DatabaseConnection,
        auto_add: bool,
    ) -> (MProject, MGitHostConnection) {
        gradient_db::rows::insert::<EUser, _>(db, rows::user())
            .await
            .unwrap();
        let project = gradient_db::rows::insert::<EProject, _>(db, rows::project())
            .await
            .unwrap();
        let connection = gradient_db::rows::insert::<EGitHostConnection, _>(
            db,
            MGitHostConnection {
                id: GitHostConnectionId::now_v7(),
                name: "github-acme".into(),
                display_name: "GitHub".into(),
                git_host_type: GitHostType::GitHub,
                receives_events: true,
                reports_status: true,
                github_installation_id: Some(9999),
                account_login: Some("acme".into()),
                created_by: user_id(),
                created_at: test_date(),
                auto_add_project_id: auto_add.then_some(project.id),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        (project, connection)
    }

    fn state_of(db: &DatabaseConnection) -> DbContext {
        TestState::new()
            .web_db(db.clone())
            .worker_db(db.clone())
            .build()
            .db()
    }

    fn infra_at(git_ref: Option<&str>) -> RepositoryToAdd {
        RepositoryToAdd {
            full_name: "acme/infra".into(),
            git_ref: git_ref.map(str::to_owned),
        }
    }

    #[tokio::test]
    async fn a_new_flake_repository_gets_one_task_with_push_and_pull_request_triggers() {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (project, connection) = insert_acme_auto_add_connection(&db, true).await;
        gradient_db::rows::insert::<ETask, _>(
            &db,
            MTask {
                name: "infra".into(),
                repository: "https://github.com/other/infra".into(),
                ..rows::task()
            },
        )
        .await
        .unwrap();
        let state = state_of(&db);
        let github = FixedFlakeFileAnswerRecorder::answering(true);

        let created =
            create_task_for_new_repository(&state, &github, connection.id, &infra_at(Some("abc")))
                .await
                .unwrap();
        let again = create_task_for_new_repository(&state, &github, connection.id, &infra_at(None))
            .await
            .unwrap();

        let RepoTaskOutcome::Created(task) = created else {
            panic!("expected a new task, got {created:?}");
        };
        assert!(
            matches!(again, RepoTaskOutcome::AlreadyTracked),
            "{again:?}"
        );
        assert_eq!(
            github.asked(),
            [(9999, "acme/infra".to_owned(), Some("abc".to_owned()))]
        );
        assert_eq!(
            (task.project, task.name.as_str(), task.repository.as_str()),
            (project.id, "infra-2", "https://github.com/acme/infra")
        );
        assert_eq!(task.git_host_connection, Some(connection.id));
        assert_eq!(task.created_by, user_id());
        let triggers: Vec<_> = test_db
            .rows::<ETaskTrigger>()
            .await
            .into_iter()
            .filter(|trigger| trigger.task == task.id)
            .collect();
        assert_eq!(triggers.len(), 2);
        let grants = test_db.rows::<EGrant>().await;
        assert_eq!(grants.len(), 1);
        assert_eq!(
            (
                grants[0].repository_owner.as_str(),
                grants[0].repository_name.as_deref()
            ),
            ("acme", Some("infra"))
        );
        assert_eq!(grants[0].source, RepositoryGrantSource::Admin);
        test_db.finish().await;
    }

    #[tokio::test]
    async fn task_in_another_project_does_not_block_auto_adding() {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (project, connection) = insert_acme_auto_add_connection(&db, true).await;
        let other = gradient_db::rows::insert::<EProject, _>(
            &db,
            rows::project_with_id(ProjectId::now_v7(), "other"),
        )
        .await
        .unwrap();
        gradient_db::rows::insert::<ETask, _>(
            &db,
            MTask {
                id: TaskId::now_v7(),
                project: other.id,
                repository: "https://github.com/acme/infra".into(),
                ..rows::task()
            },
        )
        .await
        .unwrap();
        let state = state_of(&db);

        let created = create_task_for_new_repository(
            &state,
            &FixedFlakeFileAnswerRecorder::answering(true),
            connection.id,
            &infra_at(None),
        )
        .await
        .unwrap();

        let RepoTaskOutcome::Created(task) = created else {
            panic!("expected a new task, got {created:?}");
        };
        assert_eq!(task.project, project.id);
        test_db.finish().await;
    }

    #[tokio::test]
    async fn no_task_without_flake_nix_or_without_the_setting() {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (_, connection) = insert_acme_auto_add_connection(&db, false).await;
        let state = state_of(&db);
        let github = FixedFlakeFileAnswerRecorder::answering(false);

        let setting_off =
            create_task_for_new_repository(&state, &github, connection.id, &infra_at(None))
                .await
                .unwrap();
        gradient_db::git_host_connections::write_all_columns_of_git_host_connection(
            &db,
            MGitHostConnection {
                auto_add_project_id: Some(rows::project().id),
                ..connection.clone()
            },
        )
        .await
        .unwrap();
        let no_flake =
            create_task_for_new_repository(&state, &github, connection.id, &infra_at(None))
                .await
                .unwrap();

        assert!(
            matches!(setting_off, RepoTaskOutcome::NoProjectForNewRepo),
            "{setting_off:?}"
        );
        assert!(
            matches!(no_flake, RepoTaskOutcome::NoFlakeNix),
            "{no_flake:?}"
        );
        assert_eq!(github.asked().len(), 1);
        assert!(test_db.rows::<ETask>().await.is_empty());
        test_db.finish().await;
    }

    #[tokio::test]
    async fn repositories_added_to_the_installation_get_a_task_and_a_first_evaluation() {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (_, connection) = insert_acme_auto_add_connection(&db, true).await;
        let state = state_of(&db);

        queue_added_repository_evaluations(
            &state,
            &FixedFlakeFileAnswerRecorder::answering(true),
            &connection,
            vec![GitHubRepository {
                full_name: "acme/infra".into(),
            }],
        )
        .await;

        let tasks = test_db.rows::<ETask>().await;
        assert_eq!(tasks.len(), 1);
        let default_trigger = test_db
            .rows::<ETaskTrigger>()
            .await
            .into_iter()
            .find(|trigger| trigger.is_default)
            .unwrap();
        let queued: Vec<_> = test_db
            .rows::<pending_delivery::Entity>()
            .await
            .into_iter()
            .filter(|delivery| delivery.kind == PendingDeliveryKind::TriggerFire)
            .collect();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].payload["trigger"], default_trigger.id.to_string());
        assert_eq!(default_trigger.task, tasks[0].id);
        test_db.finish().await;
    }

    #[test]
    fn the_webhook_repository_and_commit_become_the_flake_check_target() {
        let body = br#"{"repository":{"full_name":"acme/infra"}}"#;

        assert_eq!(
            repository_to_add_from_webhook(body, &[0xab, 0x01]),
            Some(infra_at(Some("ab01")))
        );
        assert_eq!(
            repository_to_add_from_webhook(body, &[]),
            Some(infra_at(None))
        );
        assert_eq!(repository_to_add_from_webhook(b"{}", &[0xab]), None);
    }
}
