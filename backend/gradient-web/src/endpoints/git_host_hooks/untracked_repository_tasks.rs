/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::delivery_log::tasks_tracking_repository;
use super::payloads::GitHubRepository;
use crate::audit::{Audit, RequestInfo};
use crate::endpoints::git_host_connections::GitHostConnectionRefusal;
use crate::endpoints::tasks::management::{
    create_task_with_triggers, write_task_creation_audit_log,
};
use crate::error::WebResult;
use anyhow::Context;
use gradient_api_types::MakeTaskRequest;
use gradient_core::FlakeNixAnswerCache;
use gradient_db::DbContext;
use gradient_db::default_task_triggers::DEFAULT_PULL_REQUEST_ACTIONS;
use gradient_db::git_host_connection_repository_grants::{
    GitHostConnectionRepositoryGrantCheck, GitRepositoryOwnerAndName,
    NewGitHostConnectionRepositoryGrant,
    check_git_host_connection_task_repository_access_with_grants,
    check_git_host_connection_task_repository_access_without_grants, grant_covers_repository,
    of_connection,
};
use gradient_db::git_host_connections::list_connections_with_auto_add_project;
use gradient_db::lookup::{by_id, lock_for_admin_change};
use gradient_db::project_git_repository::load_repository_project_ids;
use gradient_entity::git_host_connection_repository_grant::RepositoryGrantSource;
use gradient_git_host::{InstallationRepository, InstallationTokenClient, ParsedPullRequestEvent};
use gradient_types::input::vec_to_hex;
use gradient_types::*;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_util::supervision::{Pass, PassError};
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, TransactionTrait};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::{info, warn};

pub(super) trait RepositoryHasFlakeFile {
    async fn has_flake_nix(
        &self,
        installation_id: i64,
        full_name: &str,
        git_ref: Option<&str>,
    ) -> anyhow::Result<bool>;
}

pub(super) trait InstallationRepositories {
    async fn installation_repositories(
        &self,
        installation_id: i64,
    ) -> anyhow::Result<Vec<InstallationRepository>>;
}

pub(super) struct GitHubAppRepositoryClient<'a> {
    http: &'a HttpClientForUserSuppliedUrls,
    app: Option<&'a GitHubAppConfig>,
    installation_clients: Mutex<HashMap<i64, InstallationTokenClient>>,
    flake_nix_presence: &'a FlakeNixAnswerCache,
}

impl<'a> GitHubAppRepositoryClient<'a> {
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

impl RepositoryHasFlakeFile for GitHubAppRepositoryClient<'_> {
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

impl InstallationRepositories for GitHubAppRepositoryClient<'_> {
    async fn installation_repositories(
        &self,
        installation_id: i64,
    ) -> anyhow::Result<Vec<InstallationRepository>> {
        self.installation_token_client(installation_id)
            .await?
            .list_installation_repositories()
            .await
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

pub(super) fn can_create_task_for_untracked_repository(parsed: &ParsedPullRequestEvent) -> bool {
    parsed.is_fork == Some(false) && DEFAULT_PULL_REQUEST_ACTIONS.contains(&parsed.action.as_str())
}

#[derive(Debug)]
pub(super) enum TaskCreationOutcome {
    NoProjectForNewTasks,
    AlreadyTracked,
    NoFlakeNix,
    Created(Box<MTask>),
}

pub(super) async fn add_task_for_untracked_repository(
    db: &DbContext,
    flake: &impl RepositoryHasFlakeFile,
    connections: &[GitHostConnectionId],
    body: &[u8],
    commit_hash: &[u8],
) {
    let Some(repository) = repository_to_add_from_webhook(body, commit_hash) else {
        return;
    };
    let candidates = match list_connections_with_auto_add_project(&db.web_db).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!(error = %e, repository = %repository.full_name, "Failed to look up connections that add tasks for new repositories.");
            return;
        }
    };
    for connection in candidates
        .iter()
        .filter(|connection| connections.contains(&connection.id))
    {
        try_add_tasks_for_repositories(db, flake, connection, [repository.clone()]).await;
    }
}

pub(super) fn start_adding_tasks_for_new_repositories(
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
        let flake = GitHubAppRepositoryClient::new(&db, &flake_nix_presence);
        try_add_tasks_for_repositories(
            &db,
            &flake,
            &connection,
            repositories.into_iter().map(RepositoryToAdd::from),
        )
        .await;
    });
}

pub(crate) struct CreateUntrackedRepositoryTasks {
    db: DbContext,
    flake_nix_presence: Arc<FlakeNixAnswerCache>,
}

impl CreateUntrackedRepositoryTasks {
    pub(crate) fn new(db: DbContext, flake_nix_presence: Arc<FlakeNixAnswerCache>) -> Self {
        Self {
            db,
            flake_nix_presence,
        }
    }
}

impl Pass for CreateUntrackedRepositoryTasks {
    const NAME: &'static str = "create_untracked_repository_tasks";
    const BUDGET: Duration = Duration::from_secs(30 * 60);
    const RUN_AT_START: bool = true;

    fn period(&self) -> Duration {
        Duration::from_secs(24 * 60 * 60)
    }

    fn wake(&self) -> Option<Arc<Notify>> {
        Some(Arc::clone(&self.db.wake.create_untracked_repository_tasks))
    }

    async fn run(&self) -> Result<(), PassError> {
        let github = GitHubAppRepositoryClient::new(&self.db, &self.flake_nix_presence);
        create_tasks_for_auto_add_connections(&self.db, &github).await?;
        Ok(())
    }
}

async fn create_tasks_for_auto_add_connections(
    db: &DbContext,
    github: &(impl RepositoryHasFlakeFile + InstallationRepositories),
) -> Result<(), DbErr> {
    for connection in list_connections_with_auto_add_project(&db.web_db).await? {
        let Some(installation_id) = connection.github_installation_id else {
            continue;
        };
        let repositories = match github.installation_repositories(installation_id).await {
            Ok(repositories) => repositories,
            Err(e) => {
                warn!(error = %e, connection = %connection.id, "Failed to list the repositories of an installation of the GitHub App. Gradient can't add tasks for these repositories until the next scan.");
                continue;
            }
        };
        try_add_tasks_for_repositories(
            db,
            github,
            &connection,
            repositories
                .into_iter()
                .filter(|repository| !repository.archived)
                .map(|repository| RepositoryToAdd {
                    full_name: repository.full_name,
                    git_ref: None,
                }),
        )
        .await;
    }
    Ok(())
}

async fn try_add_tasks_for_repositories(
    db: &DbContext,
    flake: &impl RepositoryHasFlakeFile,
    connection: &MGitHostConnection,
    repositories: impl IntoIterator<Item = RepositoryToAdd>,
) {
    for repository in repositories {
        if let Err(e) = create_task_in_auto_add_project(db, flake, connection, &repository).await {
            warn!(error = %e, repository = %repository.full_name, connection = %connection.id, "Failed to add a task for a repository that no task tracks.");
        }
    }
}

async fn has_allowed_repository_task(
    db: &impl ConnectionTrait,
    connection: &MGitHostConnection,
    url: &str,
) -> Result<bool, DbErr> {
    let projects: Vec<ProjectId> = tasks_tracking_repository(db, url)
        .await?
        .into_iter()
        .filter(|task| repository_url_key(&task.repository) == repository_url_key(url))
        .map(|task| task.project)
        .chain(load_repository_project_ids(db, url).await?)
        .collect();
    let Some((owner, name)) = parse_owner_repo(url).filter(|_| !projects.is_empty()) else {
        return Ok(false);
    };
    let repository = GitRepositoryOwnerAndName { owner, name };
    let allowed_projects: HashSet<ProjectId> = of_connection(db, connection.id)
        .await?
        .into_iter()
        .filter(|grant| grant_covers_repository(grant, &repository))
        .map(|grant| grant.project)
        .chain(connection.project)
        .chain(connection.auto_add_project_id)
        .collect();
    Ok(projects
        .iter()
        .any(|project| allowed_projects.contains(project)))
}

pub(super) async fn create_task_in_auto_add_project(
    db: &DbContext,
    flake: &impl RepositoryHasFlakeFile,
    connection: &MGitHostConnection,
    repository: &RepositoryToAdd,
) -> WebResult<TaskCreationOutcome> {
    let Some(installation_id) = connection.github_installation_id else {
        return Ok(TaskCreationOutcome::NoProjectForNewTasks);
    };
    let url = repository.url();
    if has_allowed_repository_task(&db.web_db, connection, &url).await? {
        return Ok(TaskCreationOutcome::AlreadyTracked);
    }
    if !flake
        .has_flake_nix(
            installation_id,
            &repository.full_name,
            repository.git_ref.as_deref(),
        )
        .await?
    {
        return Ok(TaskCreationOutcome::NoFlakeNix);
    }

    let audit = Audit::new(db.clone(), RequestInfo::default());
    let tx = db.web_db.inner().begin().await?;
    let outcome = insert_task_if_repository_untracked(&tx, db, &audit, connection.id, &url).await?;
    tx.commit().await?;
    if let TaskCreationOutcome::Created(task) = &outcome {
        write_task_creation_audit_log(&audit, task).await;
        info!(task = %task.id, repository = %url, connection = %connection.id, "Added a task for a new repository from an installation of the GitHub App.");
    }
    Ok(outcome)
}

async fn insert_task_if_repository_untracked(
    tx: &DatabaseTransaction,
    db: &DbContext,
    audit: &Audit,
    connection: GitHostConnectionId,
    url: &str,
) -> WebResult<TaskCreationOutcome> {
    let Some(connection) = lock_for_admin_change::<EGitHostConnection, _>(tx, connection).await?
    else {
        return Ok(TaskCreationOutcome::NoProjectForNewTasks);
    };
    let Some(project) = connection.auto_add_project_id else {
        return Ok(TaskCreationOutcome::NoProjectForNewTasks);
    };
    let Some(project) = by_id::<EProject, _>(tx, project).await? else {
        return Ok(TaskCreationOutcome::NoProjectForNewTasks);
    };
    if has_allowed_repository_task(tx, &connection, url).await? {
        return Ok(TaskCreationOutcome::AlreadyTracked);
    }
    ensure_repository_grant(tx, &connection, &project, url).await?;
    let defaults = connection.auto_add_task_defaults.clone();
    let task = create_task_with_triggers(
        tx,
        db,
        audit,
        connection.created_by,
        &project,
        MakeTaskRequest {
            name: None,
            display_name: None,
            description: String::new(),
            repository: url.to_owned(),
            wildcard: defaults.wildcard.join(","),
            concurrency: None,
            wait_for_workers: None,
            retry_failed_builds: None,
            sign_outputs: None,
            multi_node_evaluation: None,
            exec_enabled: None,
            restrict_evaluation_fetches: None,
            extra_allowed_uri_prefixes: None,
            auto_learn_wildcards: None,
            enable_compile_cache: None,
            triggers: Some(defaults.triggers),
            git_host_connection: Some(connection.id),
            report_status: Some(defaults.report_status && connection.reports_status),
            kind: None,
            channel_branch: None,
        },
    )
    .await?;
    Ok(TaskCreationOutcome::Created(Box::new(task)))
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
            source: RepositoryGrantSource::AutoAddProject,
            created_by: connection.created_by,
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_api_types::AutoAddedTaskDefaults;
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
        repositories: Vec<InstallationRepository>,
        asked: Mutex<Vec<(i64, String, Option<String>)>>,
    }

    impl FixedFlakeFileAnswerRecorder {
        fn answering(has_flake: bool) -> Self {
            Self {
                has_flake,
                repositories: Vec::new(),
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

    impl InstallationRepositories for FixedFlakeFileAnswerRecorder {
        async fn installation_repositories(
            &self,
            _installation_id: i64,
        ) -> anyhow::Result<Vec<InstallationRepository>> {
            Ok(self.repositories.clone())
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
                created_by: Some(user_id()),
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

    fn installation_repository(full_name: &str, archived: bool) -> InstallationRepository {
        InstallationRepository {
            full_name: full_name.into(),
            archived,
        }
    }

    async fn insert_task_for(db: &DatabaseConnection, project: ProjectId, repository: &str) {
        gradient_db::rows::insert::<ETask, _>(
            db,
            MTask {
                id: TaskId::now_v7(),
                project,
                repository: repository.into(),
                ..rows::task()
            },
        )
        .await
        .unwrap();
    }

    async fn grant_infra_to(
        db: &DatabaseConnection,
        connection: &MGitHostConnection,
        project: &MProject,
    ) {
        gradient_db::git_host_connection_repository_grants::insert(
            db,
            NewGitHostConnectionRepositoryGrant {
                connection: connection.id,
                project: project.id,
                repository_owner: "acme",
                repository_name: Some("infra"),
                source: RepositoryGrantSource::Admin,
                created_by: None,
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_new_flake_repository_gets_one_task_with_the_default_settings_of_the_connection() {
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
            create_task_in_auto_add_project(&state, &github, &connection, &infra_at(Some("abc")))
                .await
                .unwrap();
        let again = create_task_in_auto_add_project(&state, &github, &connection, &infra_at(None))
            .await
            .unwrap();

        let TaskCreationOutcome::Created(task) = created else {
            panic!("expected a new task, got {created:?}");
        };
        assert!(
            matches!(again, TaskCreationOutcome::AlreadyTracked),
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
        assert_eq!(
            (task.wildcard.as_str(), task.report_status),
            (
                "packages.*.*,checks.*.*,devShells.*.*,nixosConfigurations.*.config.system.build.toplevel",
                true
            )
        );
        assert_eq!(task.git_host_connection, Some(connection.id));
        assert_eq!(task.created_by, Some(user_id()));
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
                grants[0].repository_name.as_deref(),
                grants[0].source
            ),
            ("acme", Some("infra"), RepositoryGrantSource::AutoAddProject)
        );
        test_db.finish().await;
    }

    #[tokio::test]
    async fn only_tasks_of_projects_with_access_to_the_repository_stop_a_new_task() {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (project, connection) = insert_acme_auto_add_connection(&db, true).await;
        let url = "https://github.com/acme/infra";
        let stranger = gradient_db::rows::insert::<EProject, _>(
            &db,
            MProject {
                id: ProjectId::now_v7(),
                name: "stranger".into(),
                ..rows::project()
            },
        )
        .await
        .unwrap();
        insert_task_for(&db, stranger.id, url).await;
        insert_task_for(&db, project.id, "https://git.example.com/acme/infra").await;

        assert!(
            !has_allowed_repository_task(&db, &connection, url)
                .await
                .unwrap()
        );

        grant_infra_to(&db, &connection, &stranger).await;
        assert!(
            has_allowed_repository_task(&db, &connection, url)
                .await
                .unwrap()
        );
        test_db.finish().await;
    }

    #[tokio::test]
    async fn changed_defaults_of_the_connection_shape_the_added_task() {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (_, connection) = insert_acme_auto_add_connection(&db, true).await;
        let connection =
            gradient_db::git_host_connections::write_all_columns_of_git_host_connection(
                &db,
                MGitHostConnection {
                    auto_add_task_defaults: AutoAddedTaskDefaults {
                        wildcard: vec!["packages.x86_64-linux.*".into()],
                        report_status: false,
                        triggers: vec![TriggerConfig::ReporterPush {
                            branches: vec!["main".into()],
                            tags: Vec::new(),
                            releases_only: false,
                            include_flake_inputs: false,
                            path_filter: Default::default(),
                        }],
                    },
                    ..connection
                },
            )
            .await
            .unwrap();
        let state = state_of(&db);

        let created = create_task_in_auto_add_project(
            &state,
            &FixedFlakeFileAnswerRecorder::answering(true),
            &connection,
            &infra_at(None),
        )
        .await
        .unwrap();

        let TaskCreationOutcome::Created(task) = created else {
            panic!("expected a new task, got {created:?}");
        };
        assert_eq!(
            (task.wildcard.as_str(), task.report_status),
            ("packages.x86_64-linux.*", false)
        );
        let triggers = test_db.rows::<ETaskTrigger>().await;
        assert_eq!(triggers.len(), 1);
        assert_eq!(triggers[0].trigger_type, TriggerType::ReporterPush);
        test_db.finish().await;
    }

    #[tokio::test]
    async fn a_task_in_a_project_with_a_grant_blocks_auto_adding() {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (_, connection) = insert_acme_auto_add_connection(&db, true).await;
        let other = gradient_db::rows::insert::<EProject, _>(
            &db,
            rows::project_with_id(ProjectId::now_v7(), "other"),
        )
        .await
        .unwrap();
        insert_task_for(&db, other.id, "https://github.com/acme/infra.git").await;
        grant_infra_to(&db, &connection, &other).await;
        let state = state_of(&db);
        let github = FixedFlakeFileAnswerRecorder::answering(true);

        let outcome =
            create_task_in_auto_add_project(&state, &github, &connection, &infra_at(None))
                .await
                .unwrap();

        assert!(
            matches!(outcome, TaskCreationOutcome::AlreadyTracked),
            "{outcome:?}"
        );
        assert!(github.asked().is_empty());
        assert_eq!(test_db.rows::<ETask>().await.len(), 1);
        test_db.finish().await;
    }

    #[tokio::test]
    async fn project_listed_repository_gets_no_default_task() {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (project, connection) = insert_acme_auto_add_connection(&db, true).await;
        gradient_db::project_git_repository::insert(
            &db,
            project.id,
            "https://github.com/acme/infra.git",
            Some(connection.id),
            false,
            None,
        )
        .await
        .unwrap();
        let github = FixedFlakeFileAnswerRecorder::answering(true);

        let outcome =
            create_task_in_auto_add_project(&state_of(&db), &github, &connection, &infra_at(None))
                .await
                .unwrap();

        assert!(
            matches!(outcome, TaskCreationOutcome::AlreadyTracked),
            "{outcome:?}"
        );
        assert!(github.asked().is_empty());
        assert!(test_db.rows::<ETask>().await.is_empty());
        test_db.finish().await;
    }

    #[tokio::test]
    async fn no_task_without_flake_nix_or_without_the_setting() {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (project, connection) = insert_acme_auto_add_connection(&db, false).await;
        let state = state_of(&db);

        let setting_off = create_task_in_auto_add_project(
            &state,
            &FixedFlakeFileAnswerRecorder::answering(true),
            &connection,
            &infra_at(None),
        )
        .await
        .unwrap();
        let connection =
            gradient_db::git_host_connections::write_all_columns_of_git_host_connection(
                &db,
                MGitHostConnection {
                    auto_add_project_id: Some(project.id),
                    ..connection
                },
            )
            .await
            .unwrap();
        let no_flake = create_task_in_auto_add_project(
            &state,
            &FixedFlakeFileAnswerRecorder::answering(false),
            &connection,
            &infra_at(None),
        )
        .await
        .unwrap();

        assert!(
            matches!(setting_off, TaskCreationOutcome::NoProjectForNewTasks),
            "{setting_off:?}"
        );
        assert!(
            matches!(no_flake, TaskCreationOutcome::NoFlakeNix),
            "{no_flake:?}"
        );
        assert!(test_db.rows::<ETask>().await.is_empty());
        test_db.finish().await;
    }

    #[tokio::test]
    async fn repositories_added_to_the_installation_get_a_task_but_no_evaluation() {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (_, connection) = insert_acme_auto_add_connection(&db, true).await;
        let state = state_of(&db);

        try_add_tasks_for_repositories(
            &state,
            &FixedFlakeFileAnswerRecorder::answering(true),
            &connection,
            [RepositoryToAdd::from(GitHubRepository {
                full_name: "acme/infra".into(),
            })],
        )
        .await;

        assert_eq!(test_db.rows::<ETask>().await.len(), 1);
        assert!(
            test_db
                .rows::<pending_delivery::Entity>()
                .await
                .iter()
                .all(|delivery| delivery.kind != PendingDeliveryKind::TriggerFire)
        );
        test_db.finish().await;
    }

    #[tokio::test]
    async fn the_scan_adds_tasks_only_for_untracked_repositories_that_are_not_archived() {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (project, _) = insert_acme_auto_add_connection(&db, true).await;
        insert_task_for(&db, project.id, "https://github.com/acme/tracked").await;
        let state = state_of(&db);
        let github = FixedFlakeFileAnswerRecorder {
            repositories: vec![
                installation_repository("acme/infra", false),
                installation_repository("acme/old", true),
                installation_repository("acme/tracked", false),
            ],
            ..FixedFlakeFileAnswerRecorder::answering(true)
        };

        create_tasks_for_auto_add_connections(&state, &github)
            .await
            .unwrap();

        assert_eq!(github.asked(), [(9999, "acme/infra".to_owned(), None)]);
        let mut repositories: Vec<_> = test_db
            .rows::<ETask>()
            .await
            .into_iter()
            .map(|task| task.repository)
            .collect();
        repositories.sort();
        assert_eq!(
            repositories,
            [
                "https://github.com/acme/infra",
                "https://github.com/acme/tracked"
            ]
        );
        test_db.finish().await;
    }

    #[tokio::test]
    async fn the_push_that_adds_a_task_also_starts_its_evaluation() {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (_, connection) = insert_acme_auto_add_connection(&db, true).await;
        let state = TestState::new()
            .web_db(db.clone())
            .worker_db(db.clone())
            .build();
        let scheduler = Arc::new(gradient_scheduler::Scheduler::new(Arc::clone(&state)));
        let ci = state.ci();
        let body = serde_json::to_vec(&serde_json::json!({
            "ref": "refs/heads/main",
            "after": "abcdef0123456789abcdef0123456789abcdef01",
            "repository": {
                "full_name": "acme/infra",
                "clone_url": "https://github.com/acme/infra.git",
                "ssh_url": "git@github.com:acme/infra.git",
            },
            "installation": { "id": 9999 },
        }))
        .unwrap();
        let Some(gradient_git_host::PushOutcome::Build(push)) =
            gradient_git_host::ParsedPushEvent::from_github(&body)
        else {
            panic!("the push payload is parsed");
        };

        add_task_for_untracked_repository(
            &ci.db,
            &FixedFlakeFileAnswerRecorder::answering(true),
            &[connection.id],
            &body,
            &push.commit_hash,
        )
        .await;
        let outcome = super::super::route_github_app_push(&ci, &scheduler, &[connection.id], push)
            .await
            .expect("the push is processed");

        let tasks = test_db.rows::<ETask>().await;
        assert_eq!(tasks.len(), 1);
        assert_eq!(outcome.queued.len(), 1, "{:?}", outcome.skipped);
        test_db.finish().await;
    }

    #[test]
    fn only_pull_requests_from_the_same_repository_can_add_tasks() {
        let pull_request = |action: &str, is_fork: Option<bool>| ParsedPullRequestEvent {
            sender_login: None,
            commit_hash: vec![0xab],
            repository_urls: vec!["https://github.com/acme/infra".into()],
            action: action.into(),
            base_branch: Some("main".into()),
            pr_number: Some(1),
            pr_author: Some("mallory".into()),
            is_fork,
            head_repo_owner_login: None,
            unknown_author_requires_approval: true,
            head_repo_clone_url: None,
            title: None,
        };

        assert!(can_create_task_for_untracked_repository(&pull_request(
            "opened",
            Some(false)
        )));
        assert!(!can_create_task_for_untracked_repository(&pull_request(
            "opened",
            Some(true)
        )));
        assert!(!can_create_task_for_untracked_repository(&pull_request(
            "opened", None
        )));
        assert!(!can_create_task_for_untracked_repository(&pull_request(
            "closed",
            Some(false)
        )));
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
