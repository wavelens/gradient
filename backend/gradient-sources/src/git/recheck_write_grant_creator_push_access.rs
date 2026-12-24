/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Context;
use gradient_db::DbContext;
use gradient_db::git_host_connection_repository_grants::{
    GitHostConnectionRepositoryGrantError, TaskRepositoryConnectionGrantResult,
    load_task_git_host_connection_project_and_grants_and_check_repository_access,
};
use gradient_db::user_identities::linked_github_user_id;
use gradient_git_host::github_app::{UserPushAccess, user_can_push};
use gradient_types::*;
use gradient_util::latest::Latest;
use sea_orm::{ConnectionTrait, DbErr};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

type PushAccessCache = Latest<(GitHostConnectionRepositoryGrantId, Option<UserId>), bool>;

const ANSWER_LIFETIME: Duration = Duration::from_secs(10 * 60);

static PUSH_ACCESS_CACHE: LazyLock<PushAccessCache> =
    LazyLock::new(|| Latest::new(ANSWER_LIFETIME));

pub async fn recheck_task_write_access(
    ctx: &DbContext,
    task: &MTask,
) -> Result<TaskRepositoryConnectionGrantResult, DbErr> {
    let result = load_task_git_host_connection_project_and_grants_and_check_repository_access(
        &ctx.worker_db,
        task,
    )
    .await?;
    let Ok(proof) = &result else {
        return Ok(result);
    };
    let (Some(grant), Some(installation_id), Some(app)) = (
        proof.user_write_access_grant(),
        proof.connection().github_installation_id,
        ctx.config.github_app.as_ref(),
    ) else {
        return Ok(result);
    };
    let repository = proof.repository();
    let ask_github = async |github_user_id| {
        let pem = tokio::fs::read_to_string(&app.private_key_file)
            .await
            .context("read GitHub App private key")?;
        user_can_push(
            &ctx.user_supplied_url_http_client,
            app.app_id,
            &pem,
            installation_id,
            github_user_id,
            &repository.owner,
            &repository.name,
        )
        .await
    };
    if creator_still_has_push_access(
        &ctx.worker_db,
        &PUSH_ACCESS_CACHE,
        Instant::now(),
        grant,
        ask_github,
    )
    .await?
    {
        Ok(result)
    } else {
        Ok(Err(
            GitHostConnectionRepositoryGrantError::GrantCreatorNoPushAccess,
        ))
    }
}

async fn creator_still_has_push_access(
    db: &impl ConnectionTrait,
    cache: &PushAccessCache,
    now: Instant,
    grant: &MGitHostConnectionRepositoryGrant,
    ask_github: impl AsyncFnOnce(u64) -> anyhow::Result<UserPushAccess>,
) -> Result<bool, DbErr> {
    let key = (grant.id, grant.created_by);
    if let Some(known) = cache.get(&key, now) {
        return Ok(known);
    }
    let github_user_id = match grant.created_by {
        Some(creator) => linked_github_user_id(db, creator).await?,
        None => None,
    };
    let can_push = match github_user_id {
        None => false,
        Some(github_user_id) => match ask_github(github_user_id).await {
            Ok(access) => access == UserPushAccess::CanPush,
            Err(error) => {
                tracing::warn!(
                    grant = %grant.id,
                    error = %format!("{error:#}"),
                    "Failed to verify push access for the creator of the repository grant. Gradient can continue to use this grant until the next check."
                );
                return Ok(true);
            }
        },
    };
    if !can_push {
        tracing::warn!(
            grant = %grant.id,
            project = %grant.project,
            refusal = %GitHostConnectionRepositoryGrantError::GrantCreatorNoPushAccess
        );
    }
    cache.set(key, can_push, now);
    Ok(can_push)
}

#[cfg(test)]
mod tests {
    use super::*;

    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::ids::user_id;
    use gradient_fixtures::{rows, test_date};

    fn write_access_grant(created_by: Option<UserId>) -> MGitHostConnectionRepositoryGrant {
        MGitHostConnectionRepositoryGrant {
            id: GitHostConnectionRepositoryGrantId::now_v7(),
            git_host_connection: GitHostConnectionId::now_v7(),
            project: rows::project().id,
            repository_owner: "acme".into(),
            repository_name: Some("infra".into()),
            source: RepositoryGrantSource::WriteAccess,
            created_by,
            created_at: test_date(),
        }
    }

    #[tokio::test]
    async fn only_a_creator_who_can_push_keeps_the_grant_usable() {
        let database = TestDatabase::create().await;
        let db = database.connection();
        gradient_db::rows::insert::<EUser, _>(&db, rows::user())
            .await
            .unwrap();
        let cache = Latest::new(ANSWER_LIFETIME);
        let now = Instant::now();
        let unasked = async |_| panic!("GitHub is not asked without a linked account");

        for creator in [None, Some(user_id())] {
            let grant = write_access_grant(creator);
            assert!(
                !creator_still_has_push_access(&db, &cache, now, &grant, unasked)
                    .await
                    .unwrap()
            );
        }

        gradient_db::user_identities::insert(&db, user_id(), "https://github.com", "4242")
            .await
            .unwrap();
        for (answer, usable) in [
            (UserPushAccess::CanPush, true),
            (UserPushAccess::NoPushAccess, false),
            (UserPushAccess::RepositoryNotInInstallation, false),
        ] {
            let grant = write_access_grant(Some(user_id()));
            let asked = async |github_user_id| {
                assert_eq!(github_user_id, 4242);
                Ok(answer)
            };
            assert_eq!(
                creator_still_has_push_access(&db, &cache, now, &grant, asked)
                    .await
                    .unwrap(),
                usable
            );
            assert_eq!(
                creator_still_has_push_access(&db, &cache, now, &grant, unasked)
                    .await
                    .unwrap(),
                usable
            );
        }
        database.finish().await;
    }

    #[tokio::test]
    async fn an_unanswered_check_keeps_the_grant_and_is_asked_again() {
        let database = TestDatabase::create().await;
        let db = database.connection();
        gradient_db::rows::insert::<EUser, _>(&db, rows::user())
            .await
            .unwrap();
        gradient_db::user_identities::insert(&db, user_id(), "https://github.com", "4242")
            .await
            .unwrap();
        let cache = Latest::new(ANSWER_LIFETIME);
        let now = Instant::now();
        let grant = write_access_grant(Some(user_id()));

        let while_down = creator_still_has_push_access(&db, &cache, now, &grant, async |_| {
            anyhow::bail!("GitHub is down")
        })
        .await
        .unwrap();
        let after = creator_still_has_push_access(&db, &cache, now, &grant, async |_| {
            Ok(UserPushAccess::NoPushAccess)
        })
        .await
        .unwrap();

        assert!(while_down);
        assert!(!after);
        database.finish().await;
    }
}
