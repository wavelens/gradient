/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::RepositoryFit;
use super::repository_grant_list_create_delete::{create_grant_and_link_tasks, write_audit};
use crate::audit::Audit;
use crate::error::WebResult;
use anyhow::Context;
use gradient_db::git_host_connection_repository_grants::{
    GitHostConnectionRepositoryGrantCheck, GitRepositoryOwnerAndName,
    NewGitHostConnectionRepositoryGrant,
    check_git_host_connection_task_repository_access_with_grants,
    check_git_host_connection_task_repository_access_without_grants, of_connection_and_project,
};
use gradient_git_host::github_app::UserPushAccess;
use gradient_types::events::audit::Action;
use gradient_types::*;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use sea_orm::{TransactionSession, TransactionTrait};

pub(crate) const GITHUB_LOGIN_ISSUER: &str = "https://github.com";

pub(crate) trait RepositoryPushPermission {
    async fn user_can_push(
        &self,
        installation_id: i64,
        github_user_id: u64,
        owner: &str,
        repo: &str,
    ) -> anyhow::Result<UserPushAccess>;
}

pub(crate) struct GitHubAppRepositoryGrant<'a> {
    http: &'a HttpClientForUserSuppliedUrls,
    app: Option<&'a GitHubAppConfig>,
}

impl<'a> GitHubAppRepositoryGrant<'a> {
    pub(crate) fn new(http: &'a HttpClientForUserSuppliedUrls, config: &'a RuntimeConfig) -> Self {
        Self {
            http,
            app: config.github_app.as_ref(),
        }
    }
}

impl RepositoryPushPermission for GitHubAppRepositoryGrant<'_> {
    async fn user_can_push(
        &self,
        installation_id: i64,
        github_user_id: u64,
        owner: &str,
        repo: &str,
    ) -> anyhow::Result<UserPushAccess> {
        let app = self.app.context("This server has no GitHub App.")?;
        let pem = tokio::fs::read_to_string(&app.private_key_file)
            .await
            .context("read GitHub App private key")?;
        gradient_git_host::github_app::user_can_push(
            self.http,
            app.app_id,
            &pem,
            installation_id,
            github_user_id,
            owner,
            repo,
        )
        .await
    }
}

pub(crate) struct GitHubPushGrantInputs<'a, P: RepositoryPushPermission> {
    pub(crate) github: &'a P,
    pub(crate) audit: &'a Audit,
    pub(crate) user: UserId,
}

#[derive(Debug)]
pub(crate) enum RepositoryGrantCreationOutcome {
    GrantExists,
    GrantNotApplicable,
    NoLinkedGithubAccount,
    AccountCannotPush(GitRepositoryOwnerAndName),
    RepositoryNotInInstallation(GitRepositoryOwnerAndName),
    GitHubRequestFailed(anyhow::Error),
}

pub(crate) fn is_instance_owned_github_app_connection(connection: &MGitHostConnection) -> bool {
    connection.project.is_none()
        && connection.owner_team.is_none()
        && connection.github_installation_id.is_some()
        && connection.account_login.is_some()
}

pub(crate) fn owner_is_installation_account(connection: &MGitHostConnection, owner: &str) -> bool {
    connection
        .account_login
        .as_deref()
        .is_some_and(|login| login.eq_ignore_ascii_case(owner))
}

pub(crate) fn repo_owner_has_github_app_installation(
    connections: &[MGitHostConnection],
    repository: &str,
) -> bool {
    parse_owner_repo(repository).is_some_and(|(owner, _)| {
        connections.iter().any(|connection| {
            is_instance_owned_github_app_connection(connection)
                && owner_is_installation_account(connection, &owner)
        })
    })
}

pub(crate) fn is_github_login(identity: &MUserIdentity) -> bool {
    identity.issuer.trim_end_matches('/') == GITHUB_LOGIN_ISSUER
}

pub(crate) fn github_user_id_from_logins(identities: &[MUserIdentity]) -> Option<u64> {
    identities
        .iter()
        .find(|identity| is_github_login(identity))
        .and_then(|identity| identity.subject.parse().ok())
}

pub(crate) async fn user_has_github_login(
    db: &impl sea_orm::ConnectionTrait,
    user: UserId,
) -> WebResult<bool> {
    let identities = gradient_db::user_identities::of_user(db, user).await?;
    Ok(github_user_id_from_logins(&identities).is_some())
}

pub(crate) fn linked_account_can_grant(
    connection: &MGitHostConnection,
    has_github_login: bool,
    repository: &str,
    fit: &RepositoryFit,
) -> bool {
    has_github_login
        && fit.fits
        && is_instance_owned_github_app_connection(connection)
        && parse_owner_repo(repository)
            .is_some_and(|(owner, _)| owner_is_installation_account(connection, &owner))
}

pub(crate) async fn create_repository_grant_from_github_push_access(
    db: &(impl sea_orm::ConnectionTrait + TransactionTrait),
    inputs: &GitHubPushGrantInputs<'_, impl RepositoryPushPermission>,
    connection: &MGitHostConnection,
    project: &MProject,
    repository: &str,
) -> WebResult<RepositoryGrantCreationOutcome> {
    use RepositoryGrantCreationOutcome::*;
    let (Some(installation_id), true) = (
        connection.github_installation_id,
        is_instance_owned_github_app_connection(connection),
    ) else {
        return Ok(GrantNotApplicable);
    };
    let Ok(GitHostConnectionRepositoryGrantCheck {
        repository: owner_and_name,
        ..
    }) = check_git_host_connection_task_repository_access_without_grants(
        connection, project, repository,
    )
    else {
        return Ok(GrantNotApplicable);
    };
    if !owner_is_installation_account(connection, &owner_and_name.owner)
        || !is_plain_name_segment(&owner_and_name.owner)
        || !is_plain_name_segment(&owner_and_name.name)
    {
        return Ok(GrantNotApplicable);
    }
    let grants = of_connection_and_project(db, connection.id, project.id).await?;
    if check_git_host_connection_task_repository_access_with_grants(
        connection, project, repository, &grants,
    )
    .is_ok()
    {
        return Ok(GrantExists);
    }
    let identities = gradient_db::user_identities::of_user(db, inputs.user).await?;
    let Some(github_user_id) = github_user_id_from_logins(&identities) else {
        return Ok(NoLinkedGithubAccount);
    };
    match inputs
        .github
        .user_can_push(
            installation_id,
            github_user_id,
            &owner_and_name.owner,
            &owner_and_name.name,
        )
        .await
    {
        Err(error) => return Ok(GitHubRequestFailed(error)),
        Ok(UserPushAccess::NoPushAccess) => return Ok(AccountCannotPush(owner_and_name)),
        Ok(UserPushAccess::RepositoryNotInInstallation) => {
            return Ok(RepositoryNotInInstallation(owner_and_name));
        }
        Ok(UserPushAccess::CanPush) => {}
    }
    let txn = db.begin().await?;
    let (grant, linked) = create_grant_and_link_tasks(
        &txn,
        connection,
        project,
        NewGitHostConnectionRepositoryGrant {
            connection: connection.id,
            project: project.id,
            repository_owner: &owner_and_name.owner,
            repository_name: Some(&owner_and_name.name),
            source: RepositoryGrantSource::WriteAccess,
            created_by: Some(inputs.user),
        },
    )
    .await?;
    txn.commit().await?;
    let linked_ids: Vec<TaskId> = linked.iter().map(|task| task.id).collect();
    write_audit(
        inputs.audit,
        Action::GitHostConnectionRepositoryGrantCreate,
        connection,
        &grant,
        None,
        Some(&linked_ids),
    )
    .await;
    Ok(GrantExists)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::RequestInfo;
    use gradient_entity::git_host_connection_repository_grant::Entity as EGrant;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::ids::user_id;
    use gradient_fixtures::{rows, test_date};
    use gradient_test_support::state::TestState;
    use sea_orm::DatabaseConnection;
    use std::sync::Mutex;

    const REPOSITORY: &str = "https://github.com/acme/infra";

    struct RecordingPushPermission {
        answer: Option<UserPushAccess>,
        asked: Mutex<Vec<(i64, u64, String)>>,
    }

    impl RecordingPushPermission {
        fn answering(answer: Option<UserPushAccess>) -> Self {
            Self {
                answer,
                asked: Mutex::new(Vec::new()),
            }
        }

        fn asked(&self) -> Vec<(i64, u64, String)> {
            self.asked.lock().unwrap().clone()
        }
    }

    impl RepositoryPushPermission for RecordingPushPermission {
        async fn user_can_push(
            &self,
            installation_id: i64,
            github_user_id: u64,
            owner: &str,
            repo: &str,
        ) -> anyhow::Result<UserPushAccess> {
            self.asked.lock().unwrap().push((
                installation_id,
                github_user_id,
                format!("{owner}/{repo}"),
            ));
            self.answer.context("GitHub is down")
        }
    }

    async fn insert_acme_github_app_connection(
        db: &DatabaseConnection,
        linked_github_account: bool,
    ) -> (MProject, MGitHostConnection) {
        gradient_db::rows::insert::<EUser, _>(db, rows::user())
            .await
            .unwrap();
        let project = gradient_db::rows::insert::<EProject, _>(db, rows::project())
            .await
            .unwrap();
        gradient_db::rows::insert::<ETask, _>(
            db,
            MTask {
                repository: REPOSITORY.into(),
                ..rows::task()
            },
        )
        .await
        .unwrap();
        if linked_github_account {
            gradient_db::user_identities::insert(db, user_id(), "https://github.com/", "4242")
                .await
                .unwrap();
        }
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
                ..Default::default()
            },
        )
        .await
        .unwrap();
        (project, connection)
    }

    async fn create_grant_from_fake_push(
        db: &DatabaseConnection,
        github: &RecordingPushPermission,
        connection: &MGitHostConnection,
        project: &MProject,
        repository: &str,
    ) -> RepositoryGrantCreationOutcome {
        let state = TestState::new()
            .web_db(db.clone())
            .worker_db(db.clone())
            .build();
        let audit = Audit::new(state.db(), RequestInfo::default());
        let inputs = GitHubPushGrantInputs {
            github,
            audit: &audit,
            user: user_id(),
        };
        create_repository_grant_from_github_push_access(
            db, &inputs, connection, project, repository,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_user_who_can_push_gets_a_grant_for_that_repository_only_and_the_task_uses_the_connection()
     {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (project, connection) = insert_acme_github_app_connection(&db, true).await;
        let github = RecordingPushPermission::answering(Some(UserPushAccess::CanPush));

        let outcome =
            create_grant_from_fake_push(&db, &github, &connection, &project, REPOSITORY).await;

        assert!(matches!(
            outcome,
            RepositoryGrantCreationOutcome::GrantExists
        ));
        assert_eq!(github.asked(), [(9999, 4242, "acme/infra".to_owned())]);
        let grants = test_db.rows::<EGrant>().await;
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].repository_owner, "acme");
        assert_eq!(grants[0].repository_name.as_deref(), Some("infra"));
        assert_eq!(grants[0].source, RepositoryGrantSource::WriteAccess);
        assert_eq!(grants[0].created_by, Some(user_id()));
        let tasks = test_db.rows::<ETask>().await;
        assert_eq!(tasks[0].git_host_connection, Some(connection.id));
        let audit_events: Vec<String> = test_db
            .rows::<EAuditLog>()
            .await
            .into_iter()
            .map(|row| row.event)
            .collect();
        assert_eq!(
            audit_events,
            [Action::GitHostConnectionRepositoryGrantCreate.name()]
        );

        let again =
            create_grant_from_fake_push(&db, &github, &connection, &project, REPOSITORY).await;
        assert!(matches!(again, RepositoryGrantCreationOutcome::GrantExists));
        assert_eq!(github.asked().len(), 1);
        assert_eq!(test_db.rows::<EGrant>().await.len(), 1);
        test_db.finish().await;
    }

    #[tokio::test]
    async fn a_user_who_cannot_push_or_whose_push_check_fails_gets_no_grant() {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (project, connection) = insert_acme_github_app_connection(&db, true).await;

        let refused = create_grant_from_fake_push(
            &db,
            &RecordingPushPermission::answering(Some(UserPushAccess::NoPushAccess)),
            &connection,
            &project,
            REPOSITORY,
        )
        .await;
        let failed = create_grant_from_fake_push(
            &db,
            &RecordingPushPermission::answering(None),
            &connection,
            &project,
            REPOSITORY,
        )
        .await;

        assert!(
            matches!(&refused, RepositoryGrantCreationOutcome::AccountCannotPush(repository) if repository.owner == "acme" && repository.name == "infra"),
            "{refused:?}"
        );
        assert!(
            matches!(
                failed,
                RepositoryGrantCreationOutcome::GitHubRequestFailed(_)
            ),
            "{failed:?}"
        );
        assert!(test_db.rows::<EGrant>().await.is_empty());
        assert_eq!(test_db.rows::<ETask>().await[0].git_host_connection, None);
        test_db.finish().await;
    }

    #[tokio::test]
    async fn github_is_not_asked_without_a_linked_github_account_or_outside_the_instance_github_app()
     {
        let test_db = TestDatabase::create().await;
        let db = test_db.connection();
        let (project, connection) = insert_acme_github_app_connection(&db, false).await;
        let github = RecordingPushPermission::answering(Some(UserPushAccess::CanPush));
        let project_connection = MGitHostConnection {
            project: Some(project.id),
            ..connection.clone()
        };

        let without_account =
            create_grant_from_fake_push(&db, &github, &connection, &project, REPOSITORY).await;
        gradient_db::user_identities::insert(&db, user_id(), "https://github.com", "4242")
            .await
            .unwrap();
        let other_owner = create_grant_from_fake_push(
            &db,
            &github,
            &connection,
            &project,
            "https://github.com/other/infra",
        )
        .await;
        let not_instance_wide =
            create_grant_from_fake_push(&db, &github, &project_connection, &project, REPOSITORY)
                .await;

        assert!(
            matches!(
                without_account,
                RepositoryGrantCreationOutcome::NoLinkedGithubAccount
            ),
            "{without_account:?}"
        );
        assert!(
            matches!(
                other_owner,
                RepositoryGrantCreationOutcome::GrantNotApplicable
            ),
            "{other_owner:?}"
        );
        assert!(
            matches!(
                not_instance_wide,
                RepositoryGrantCreationOutcome::GrantNotApplicable
            ),
            "{not_instance_wide:?}"
        );
        assert!(github.asked().is_empty());
        assert!(test_db.rows::<EGrant>().await.is_empty());
        test_db.finish().await;
    }
}
