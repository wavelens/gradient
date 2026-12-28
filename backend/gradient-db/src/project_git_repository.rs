/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::default_task_triggers::replace_default_triggers;
use crate::git_host_connections::can_receive_events;
use gradient_types::*;
use sea_orm::sea_query::Expr;
use sea_orm::sea_query::extension::postgres::PgExpr;
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect,
};
use uuid::Uuid;

pub const MAX_REPOSITORIES_PER_PROJECT: usize = 100;
const SYNC_ERROR_LIMIT: usize = 2000;

pub async fn list<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<MProjectGitRepository>, DbErr> {
    EProjectGitRepository::find()
        .filter(CProjectGitRepository::Project.eq(project))
        .order_by_asc(CProjectGitRepository::Repository)
        .all(db)
        .await
}

pub async fn one<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    id: ProjectGitRepositoryId,
) -> Result<Option<MProjectGitRepository>, DbErr> {
    EProjectGitRepository::find_by_id(id)
        .filter(CProjectGitRepository::Project.eq(project))
        .one(db)
        .await
}

pub async fn lock_project_for_update<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<(), DbErr> {
    EProject::find_by_id(project)
        .lock_exclusive()
        .one(db)
        .await?;
    Ok(())
}

pub async fn insert<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    repository: &str,
    git_host_connection: Option<GitHostConnectionId>,
    managed: bool,
    created_by: Option<UserId>,
) -> Result<MProjectGitRepository, DbErr> {
    crate::rows::insert::<EProjectGitRepository, _>(
        db,
        MProjectGitRepository {
            id: ProjectGitRepositoryId::now_v7(),
            project,
            repository: repository.to_owned(),
            git_host_connection,
            managed,
            created_by,
            created_at: gradient_types::now(),
            ..Default::default()
        },
    )
    .await
}

pub async fn update<C: ConnectionTrait>(
    db: &C,
    repository: AProjectGitRepository,
) -> Result<MProjectGitRepository, DbErr> {
    crate::rows::update::<EProjectGitRepository, _>(db, repository).await
}

pub async fn save_repository_and_update_tasks<C: ConnectionTrait>(
    db: &C,
    repository: AProjectGitRepository,
    connection: Option<&MGitHostConnection>,
) -> Result<MProjectGitRepository, DbErr> {
    let mut row = repository;
    let connection_id = connection.map(|connection| connection.id);
    if row.git_host_connection.as_ref() != &connection_id {
        row.git_host_connection = Set(connection_id);
        row.github_app_has_no_access = Set(false);
    }
    let saved = update(db, row).await?;
    let tasks = load_repository_tasks(db, &[saved.id]).await?;
    let task_ids: Vec<TaskId> = tasks.iter().map(|task| task.id).collect();
    for task in tasks {
        let connection_changed = task.git_host_connection != saved.git_host_connection;
        if !connection_changed && task.repository == saved.repository {
            continue;
        }
        let mut row: ATask = task.into();
        row.repository = Set(saved.repository.clone());
        if connection_changed {
            row.git_host_connection = Set(saved.git_host_connection);
            row.report_status = Set(connection.is_some_and(|connection| connection.reports_status));
        }
        crate::tasks::update(db, row).await?;
    }
    if active_event_connection(&saved, connection).is_none() {
        replace_default_triggers(db, None, &task_ids).await?;
    }
    Ok(saved)
}

pub async fn update_task_polling_for_connection<C: ConnectionTrait>(
    db: &C,
    connection: &MGitHostConnection,
) -> Result<(), DbErr> {
    for entry in load_repositories_for_host_connection(db, connection.id).await? {
        save_repository_and_update_tasks(db, entry.into(), Some(connection)).await?;
    }
    Ok(())
}

pub fn active_event_connection<'a>(
    repository: &MProjectGitRepository,
    connection: Option<&'a MGitHostConnection>,
) -> Option<&'a MGitHostConnection> {
    connection
        .filter(|connection| can_receive_events(connection) && !repository.github_app_has_no_access)
}

pub async fn set_github_app_has_no_access<C: ConnectionTrait>(
    db: &C,
    repositories: &[ProjectGitRepositoryId],
    github_app_has_no_access: bool,
) -> Result<(), DbErr> {
    if repositories.is_empty() {
        return Ok(());
    }
    EProjectGitRepository::update_many()
        .col_expr(
            CProjectGitRepository::GithubAppHasNoAccess,
            Expr::value(github_app_has_no_access),
        )
        .filter(CProjectGitRepository::Id.is_in(repositories.iter().copied()))
        .filter(CProjectGitRepository::GithubAppHasNoAccess.ne(github_app_has_no_access))
        .exec(db)
        .await?;
    Ok(())
}

pub async fn delete<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    id: ProjectGitRepositoryId,
) -> Result<bool, DbErr> {
    let result = EProjectGitRepository::delete_many()
        .filter(CProjectGitRepository::Project.eq(project))
        .filter(CProjectGitRepository::Id.eq(id))
        .exec(db)
        .await?;
    Ok(result.rows_affected > 0)
}

pub async fn load_repositories_for_host_connection<C: ConnectionTrait>(
    db: &C,
    connection: GitHostConnectionId,
) -> Result<Vec<MProjectGitRepository>, DbErr> {
    EProjectGitRepository::find()
        .filter(CProjectGitRepository::GitHostConnection.eq(connection))
        .order_by_asc(CProjectGitRepository::Id)
        .all(db)
        .await
}

pub async fn load_repository_project_ids<C: ConnectionTrait>(
    db: &C,
    url: &str,
) -> Result<Vec<ProjectId>, DbErr> {
    let (Some(key), Some((_, name))) = (repository_url_key(url), parse_owner_repo(url)) else {
        return Ok(Vec::new());
    };
    Ok(EProjectGitRepository::find()
        .filter(
            Expr::col(CProjectGitRepository::Repository)
                .ilike(crate::dashboard::ilike_contains(&name)),
        )
        .all(db)
        .await?
        .into_iter()
        .filter(|entry| repository_url_key(&entry.repository).as_ref() == Some(&key))
        .map(|entry| entry.project)
        .collect())
}

pub async fn load_repository_tasks<C: ConnectionTrait>(
    db: &C,
    repositories: &[ProjectGitRepositoryId],
) -> Result<Vec<MTask>, DbErr> {
    if repositories.is_empty() {
        return Ok(Vec::new());
    }
    ETask::find()
        .filter(CTask::SourceRepository.is_in(repositories.iter().copied()))
        .order_by_asc(CTask::Name)
        .all(db)
        .await
}

pub async fn set_latest_sync_id<C: ConnectionTrait>(
    db: &C,
    id: ProjectGitRepositoryId,
) -> Result<Uuid, DbErr> {
    let sync = Uuid::now_v7();
    EProjectGitRepository::update_many()
        .col_expr(CProjectGitRepository::LatestSyncId, Expr::value(sync))
        .filter(CProjectGitRepository::Id.eq(id))
        .exec(db)
        .await?;
    Ok(sync)
}

pub async fn lock_repository_if_latest_sync<C: ConnectionTrait>(
    db: &C,
    id: ProjectGitRepositoryId,
    sync: Uuid,
) -> Result<Option<MProjectGitRepository>, DbErr> {
    Ok(EProjectGitRepository::find_by_id(id)
        .lock_exclusive()
        .one(db)
        .await?
        .filter(|repository| repository.latest_sync_id == Some(sync)))
}

pub async fn record_sync_success<C: ConnectionTrait>(
    db: &C,
    repository: MProjectGitRepository,
    commit_hash: &str,
) -> Result<MProjectGitRepository, DbErr> {
    let mut row: AProjectGitRepository = repository.into();
    row.last_applied_commit_hash = Set(Some(commit_hash.to_owned()));
    row.gradient_sync_finished_at = Set(Some(gradient_types::now()));
    row.last_sync_error = Set(None);
    row.last_failed_commit_hash = Set(None);
    update(db, row).await
}

fn strip_nul_and_cut_sync_error(error: &str) -> String {
    error
        .chars()
        .filter(|c| *c != '\0')
        .take(SYNC_ERROR_LIMIT)
        .collect()
}

pub async fn store_sync_failure_if_latest<C: ConnectionTrait>(
    db: &C,
    id: ProjectGitRepositoryId,
    sync: Uuid,
    commit_hash: Option<&str>,
    error: &str,
) -> Result<(), DbErr> {
    EProjectGitRepository::update_many()
        .col_expr(
            CProjectGitRepository::LastSyncError,
            Expr::value(strip_nul_and_cut_sync_error(error)),
        )
        .col_expr(
            CProjectGitRepository::LastFailedCommitHash,
            Expr::value(commit_hash.map(str::to_owned)),
        )
        .col_expr(
            CProjectGitRepository::GradientSyncFinishedAt,
            Expr::value(gradient_types::now()),
        )
        .filter(CProjectGitRepository::Id.eq(id))
        .filter(CProjectGitRepository::LatestSyncId.eq(sync))
        .exec(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::default_task_triggers::{
        build_task_trigger_row_from_config_and_flags, default_task_triggers,
    };
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::rows;
    use gradient_types::triggers::TriggerType;
    use sea_orm::TransactionTrait;

    async fn project_with_user(db: &TestDatabase) -> ProjectId {
        let conn = db.connection();
        crate::rows::insert::<EUser, _>(&conn, rows::user())
            .await
            .unwrap();
        crate::rows::insert::<EProject, _>(&conn, rows::project())
            .await
            .unwrap()
            .id
    }

    #[tokio::test]
    async fn only_the_latest_sync_can_lock_the_repository_or_store_its_failure() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let project = project_with_user(&db).await;
        let repository = insert(&conn, project, "https://a.example/o/r", None, false, None)
            .await
            .unwrap();

        let older = set_latest_sync_id(&conn, repository.id).await.unwrap();
        let newer = set_latest_sync_id(&conn, repository.id).await.unwrap();
        store_sync_failure_if_latest(&conn, repository.id, older, None, "older")
            .await
            .unwrap();

        assert_eq!(
            lock_repository_if_latest_sync(&conn, repository.id, older)
                .await
                .unwrap(),
            None
        );
        let locked = lock_repository_if_latest_sync(&conn, repository.id, newer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(locked.last_sync_error, None);

        store_sync_failure_if_latest(
            &conn,
            repository.id,
            newer,
            None,
            &format!("a\0{}", "b".repeat(5000)),
        )
        .await
        .unwrap();
        let cut = one(&conn, project, repository.id).await.unwrap().unwrap();
        assert_eq!(
            cut.last_sync_error,
            Some(format!("a{}", "b".repeat(SYNC_ERROR_LIMIT - 1)))
        );

        store_sync_failure_if_latest(&conn, repository.id, newer, Some("def"), "newer")
            .await
            .unwrap();
        let failed = one(&conn, project, repository.id).await.unwrap().unwrap();
        assert_eq!(failed.last_sync_error.as_deref(), Some("newer"));
        assert_eq!(failed.last_failed_commit_hash.as_deref(), Some("def"));
        let succeeded = record_sync_success(&conn, failed, "abc").await.unwrap();
        assert_eq!(
            (
                succeeded.last_sync_error,
                succeeded.last_failed_commit_hash,
                succeeded.last_applied_commit_hash.as_deref()
            ),
            (None, None, Some("abc"))
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn tasks_poll_after_their_repository_lost_the_connection_with_events() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let project = project_with_user(&db).await;
        let connection = crate::rows::insert::<EGitHostConnection, _>(
            &conn,
            MGitHostConnection {
                id: GitHostConnectionId::now_v7(),
                project: Some(project),
                name: "github".into(),
                display_name: "GitHub".into(),
                git_host_type: GitHostType::GitHub,
                receives_events: true,
                reports_status: true,
                github_installation_id: Some(1),
                created_by: Some(rows::user().id),
                created_at: gradient_types::now(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let repository = insert(&conn, project, "https://github.com/o/r", None, false, None)
            .await
            .unwrap();
        let task = crate::tasks::insert(
            &conn,
            MTask {
                active: false,
                source_repository: Some(repository.id),
                ..rows::task()
            },
        )
        .await
        .unwrap();
        for (position, config) in default_task_triggers(Some(&connection)).iter().enumerate() {
            let trigger = build_task_trigger_row_from_config_and_flags(
                task.id,
                config,
                true,
                position == 0,
                gradient_types::now(),
            );
            crate::triggers::insert(&conn, trigger).await.unwrap();
        }
        let active_triggers = async || {
            let mut active: Vec<TriggerType> = crate::triggers::of_task(&conn, task.id)
                .await
                .unwrap()
                .into_iter()
                .filter(|trigger| trigger.active)
                .map(|trigger| trigger.trigger_type)
                .collect();
            active.sort_by_key(|trigger_type| i16::from(*trigger_type));
            active
        };

        let connected =
            save_repository_and_update_tasks(&conn, repository.into(), Some(&connection))
                .await
                .unwrap();
        assert_eq!(
            active_triggers().await,
            [TriggerType::ReporterPush, TriggerType::ReporterPullRequest]
        );
        let stored = crate::tasks::of_project(project).one(&conn).await.unwrap();
        assert!(stored.is_some_and(|task| task.report_status));

        set_github_app_has_no_access(&conn, &[connected.id], true)
            .await
            .unwrap();
        let blocked = one(&conn, project, connected.id).await.unwrap().unwrap();
        assert_eq!(active_event_connection(&blocked, Some(&connection)), None);
        let kept = save_repository_and_update_tasks(&conn, blocked.into(), Some(&connection))
            .await
            .unwrap();
        assert!(kept.github_app_has_no_access);

        let disconnected = save_repository_and_update_tasks(&conn, kept.into(), None)
            .await
            .unwrap();
        assert!(!disconnected.github_app_has_no_access);
        let suspended = MGitHostConnection {
            installation_suspended: true,
            ..connection.clone()
        };
        assert_eq!(
            active_event_connection(&disconnected, Some(&suspended)),
            None
        );
        assert_eq!(active_triggers().await, [TriggerType::Polling]);
        let stored = crate::tasks::of_project(project).one(&conn).await.unwrap();
        assert!(
            stored.is_some_and(|task| !task.report_status && task.git_host_connection.is_none())
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn deleting_a_connection_waits_for_a_sync_and_its_new_task_polls() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let project = project_with_user(&db).await;
        let connection = crate::rows::insert::<EGitHostConnection, _>(
            &conn,
            MGitHostConnection {
                id: GitHostConnectionId::now_v7(),
                project: Some(project),
                name: "github".into(),
                display_name: "GitHub".into(),
                git_host_type: GitHostType::GitHub,
                receives_events: true,
                github_installation_id: Some(1),
                created_at: gradient_types::now(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let sync = conn.begin().await.unwrap();
        crate::git_host_connections::load_connection_with_shared_lock(&sync, connection.id)
            .await
            .unwrap();
        let deletion = async {
            let tx = conn.begin().await.unwrap();
            crate::git_host_connections::delete_connection_and_enable_task_polling(
                &tx,
                connection.clone(),
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        };
        let ((), task) = tokio::join!(deletion, async {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let task = crate::tasks::insert(
                &sync,
                MTask {
                    git_host_connection: Some(connection.id),
                    ..rows::task()
                },
            )
            .await
            .unwrap();
            for config in default_task_triggers(Some(&connection)) {
                let trigger = build_task_trigger_row_from_config_and_flags(
                    task.id,
                    &config,
                    true,
                    false,
                    gradient_types::now(),
                );
                crate::triggers::insert(&sync, trigger).await.unwrap();
            }
            sync.commit().await.unwrap();
            task
        });

        let triggers = crate::triggers::of_task(&conn, task.id).await.unwrap();
        assert!(
            triggers
                .iter()
                .any(|trigger| trigger.active && trigger.trigger_type == TriggerType::Polling)
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn removing_a_repository_keeps_its_tasks() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let project = project_with_user(&db).await;
        let repository = insert(&conn, project, "https://a.example/o/r", None, false, None)
            .await
            .unwrap();
        crate::tasks::insert(
            &conn,
            MTask {
                source_repository: Some(repository.id),
                ..rows::task()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            load_repository_tasks(&conn, &[repository.id])
                .await
                .unwrap()
                .len(),
            1
        );

        assert!(delete(&conn, project, repository.id).await.unwrap());

        let tasks = crate::tasks::of_project(project).all(&conn).await.unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].source_repository, None);
        db.finish().await;
    }
}
