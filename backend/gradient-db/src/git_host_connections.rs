/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use gradient_entity::task_commit_status_post_attempt as post_attempt;
use gradient_types::*;
use sea_orm::sea_query::{Condition, Expr, ExprTrait, Query};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DbErr, EntityTrait,
    IntoActiveModel, QueryFilter, QueryOrder, QuerySelect, QueryTrait,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitHostConnectionOwnerByDatabaseId {
    Instance,
    Team(TeamId),
    Project(ProjectId),
}

pub async fn list_connections_with_auto_add_project(
    db: &impl ConnectionTrait,
) -> Result<Vec<MGitHostConnection>, DbErr> {
    EGitHostConnection::find()
        .filter(CGitHostConnection::GithubInstallationId.is_not_null())
        .filter(CGitHostConnection::AutoAddProjectId.is_not_null())
        .order_by_asc(CGitHostConnection::Id)
        .all(db)
        .await
}

impl GitHostConnectionOwnerByDatabaseId {
    pub fn of(connection: &MGitHostConnection) -> Self {
        match (connection.project, connection.owner_team) {
            (Some(project), _) => Self::Project(project),
            (None, Some(team)) => Self::Team(team),
            (None, None) => Self::Instance,
        }
    }

    fn condition(self) -> Condition {
        match self {
            Self::Instance => Condition::all()
                .add(CGitHostConnection::Project.is_null())
                .add(CGitHostConnection::OwnerTeam.is_null()),
            Self::Team(team) => Condition::all().add(CGitHostConnection::OwnerTeam.eq(team)),
            Self::Project(project) => Condition::all().add(CGitHostConnection::Project.eq(project)),
        }
    }
}

pub async fn of_owner<C: ConnectionTrait>(
    db: &C,
    owner: GitHostConnectionOwnerByDatabaseId,
) -> Result<Vec<MGitHostConnection>, DbErr> {
    EGitHostConnection::find()
        .filter(owner.condition())
        .order_by_asc(CGitHostConnection::Name)
        .all(db)
        .await
}

pub async fn commit_status_attempt_belongs_to_task<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    attempt: TaskCommitStatusPostAttemptId,
) -> Result<bool, DbErr> {
    let attempt = post_attempt::Entity::find_by_id(attempt).one(db).await?;
    Ok(attempt.is_some_and(|attempt| attempt.task == task))
}

pub async fn list_git_host_connections_available_to_project<C: ConnectionTrait>(
    db: &C,
    project: &MProject,
) -> Result<Vec<MGitHostConnection>, DbErr> {
    let mut available = Condition::any()
        .add(GitHostConnectionOwnerByDatabaseId::Project(project.id).condition())
        .add(GitHostConnectionOwnerByDatabaseId::Instance.condition());
    if let Some(team) = project.owner_team {
        available = available.add(GitHostConnectionOwnerByDatabaseId::Team(team).condition());
    }
    EGitHostConnection::find()
        .filter(available)
        .filter(CGitHostConnection::PendingApproval.eq(false))
        .order_by_asc(CGitHostConnection::Name)
        .all(db)
        .await
}

pub async fn with_ids<C: ConnectionTrait>(
    db: &C,
    ids: &[GitHostConnectionId],
) -> Result<Vec<MGitHostConnection>, DbErr> {
    crate::fetch_in_chunks(ids, |chunk| async move {
        EGitHostConnection::find()
            .filter(CGitHostConnection::Id.is_in(chunk))
            .all(db)
            .await
    })
    .await
}

pub async fn by_name<C: ConnectionTrait>(
    db: &C,
    owner: GitHostConnectionOwnerByDatabaseId,
    name: &str,
) -> Result<Option<MGitHostConnection>, DbErr> {
    EGitHostConnection::find()
        .filter(owner.condition())
        .filter(CGitHostConnection::Name.eq(name))
        .one(db)
        .await
}

pub async fn other_by_name<C: ConnectionTrait>(
    db: &C,
    owner: GitHostConnectionOwnerByDatabaseId,
    name: &str,
    except: GitHostConnectionId,
) -> Result<Option<MGitHostConnection>, DbErr> {
    EGitHostConnection::find()
        .filter(owner.condition())
        .filter(CGitHostConnection::Name.eq(name))
        .filter(CGitHostConnection::Id.ne(except))
        .one(db)
        .await
}

pub async fn by_id_of_owner<C: ConnectionTrait>(
    db: &C,
    owner: GitHostConnectionOwnerByDatabaseId,
    id: GitHostConnectionId,
) -> Result<Option<MGitHostConnection>, DbErr> {
    EGitHostConnection::find_by_id(id)
        .filter(owner.condition())
        .one(db)
        .await
}

pub async fn by_github_installation_id<C: ConnectionTrait>(
    db: &C,
    installation_id: i64,
) -> Result<Option<MGitHostConnection>, DbErr> {
    EGitHostConnection::find()
        .filter(CGitHostConnection::GithubInstallationId.eq(installation_id))
        .one(db)
        .await
}

pub async fn lock_github_installation_for_update<C: ConnectionTrait>(
    db: &C,
    installation_id: i64,
) -> Result<Option<MGitHostConnection>, DbErr> {
    EGitHostConnection::find()
        .filter(CGitHostConnection::GithubInstallationId.eq(installation_id))
        .lock_exclusive()
        .one(db)
        .await
}

pub fn can_receive_events(connection: &MGitHostConnection) -> bool {
    connection.receives_events && !connection.installation_suspended && !connection.pending_approval
}

pub async fn delete_connection_and_enable_task_polling<C: ConnectionTrait>(
    db: &C,
    connection: MGitHostConnection,
) -> Result<(), DbErr> {
    let locked = EGitHostConnection::find_by_id(connection.id)
        .lock_exclusive()
        .one(db)
        .await?;
    if locked.is_none() {
        return Ok(());
    }
    let tasks: Vec<TaskId> = list_unmanaged_tasks(db, connection.id)
        .await?
        .into_iter()
        .map(|task| task.id)
        .collect();
    crate::default_task_triggers::replace_default_triggers(db, None, &tasks).await?;
    crate::rows::delete::<EGitHostConnection, _>(db, connection).await
}

pub async fn load_connection_with_shared_lock<C: ConnectionTrait>(
    db: &C,
    connection: GitHostConnectionId,
) -> Result<Option<MGitHostConnection>, DbErr> {
    EGitHostConnection::find_by_id(connection)
        .lock_shared()
        .one(db)
        .await
}

pub async fn set_installation_suspended<C: ConnectionTrait>(
    db: &C,
    connection: GitHostConnectionId,
    suspended: bool,
) -> Result<(), DbErr> {
    EGitHostConnection::update_many()
        .col_expr(
            CGitHostConnection::InstallationSuspended,
            Expr::value(suspended),
        )
        .filter(CGitHostConnection::Id.eq(connection))
        .filter(CGitHostConnection::InstallationSuspended.ne(suspended))
        .exec(db)
        .await?;
    Ok(())
}

const PENDING_INSTALLATION_LIST_LIMIT: u64 = 100;

pub async fn pending_approval_of_github_app<C: ConnectionTrait>(
    db: &C,
) -> Result<Vec<MGitHostConnection>, DbErr> {
    EGitHostConnection::find()
        .filter(CGitHostConnection::PendingApproval.eq(true))
        .filter(CGitHostConnection::GithubInstallationId.is_not_null())
        .order_by_desc(CGitHostConnection::CreatedAt)
        .limit(PENDING_INSTALLATION_LIST_LIMIT)
        .all(db)
        .await
}

pub async fn approve_waiting_installation_connection<C: ConnectionTrait>(
    db: &C,
    connection: MGitHostConnection,
) -> Result<MGitHostConnection, DbErr> {
    let mut approved = connection.into_active_model();
    approved.pending_approval = Set(false);
    approved.update(db).await
}

pub async fn write_all_columns_of_git_host_connection<C: ConnectionTrait>(
    db: &C,
    connection: MGitHostConnection,
) -> Result<MGitHostConnection, DbErr> {
    crate::rows::update::<EGitHostConnection, _>(db, connection.into_active_model().reset_all())
        .await
}

pub struct EncryptedRefreshedTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub access_token_expires_at: Option<NaiveDateTime>,
}

pub async fn try_start_token_refresh<C: ConnectionTrait>(
    db: &C,
    connection: &MGitHostConnection,
    abandoned_if_started_before: NaiveDateTime,
) -> Result<bool, DbErr> {
    let updated = EGitHostConnection::update_many()
        .col_expr(
            CGitHostConnection::RefreshTokenExchangeStartedAt,
            Expr::value(gradient_types::now()),
        )
        .filter(CGitHostConnection::Id.eq(connection.id))
        .filter(
            CGitHostConnection::EncryptedRefreshToken
                .eq(connection.encrypted_refresh_token.clone()),
        )
        .filter(
            Condition::any()
                .add(CGitHostConnection::RefreshTokenExchangeStartedAt.is_null())
                .add(
                    CGitHostConnection::RefreshTokenExchangeStartedAt
                        .lt(abandoned_if_started_before),
                ),
        )
        .exec(db)
        .await?;
    Ok(updated.rows_affected == 1)
}

pub async fn store_tokens_if_refresh_unchanged<C: ConnectionTrait>(
    db: &C,
    connection: &MGitHostConnection,
    tokens: EncryptedRefreshedTokens,
) -> Result<bool, DbErr> {
    let updated = EGitHostConnection::update_many()
        .col_expr(
            CGitHostConnection::AccessToken,
            Expr::value(tokens.access_token),
        )
        .col_expr(
            CGitHostConnection::EncryptedRefreshToken,
            Expr::value(tokens.refresh_token),
        )
        .col_expr(
            CGitHostConnection::AccessTokenExpiresAt,
            Expr::value(tokens.access_token_expires_at),
        )
        .col_expr(
            CGitHostConnection::RefreshTokenExchangeStartedAt,
            Expr::value(Option::<NaiveDateTime>::None),
        )
        .filter(CGitHostConnection::Id.eq(connection.id))
        .filter(
            CGitHostConnection::EncryptedRefreshToken
                .eq(connection.encrypted_refresh_token.clone()),
        )
        .exec(db)
        .await?;
    Ok(updated.rows_affected == 1)
}

pub async fn clear_refresh_start<C: ConnectionTrait>(
    db: &C,
    connection: GitHostConnectionId,
) -> Result<(), DbErr> {
    EGitHostConnection::update_many()
        .col_expr(
            CGitHostConnection::RefreshTokenExchangeStartedAt,
            Expr::value(Option::<NaiveDateTime>::None),
        )
        .filter(CGitHostConnection::Id.eq(connection))
        .exec(db)
        .await?;
    Ok(())
}

pub async fn count_refused_signature<C: ConnectionTrait>(
    db: &C,
    connection: GitHostConnectionId,
) -> Result<(), DbErr> {
    EGitHostConnection::update_many()
        .col_expr(
            CGitHostConnection::RefusedSignatureCount,
            Expr::col(CGitHostConnection::RefusedSignatureCount).add(1),
        )
        .col_expr(
            CGitHostConnection::LastRefusedSignatureAt,
            Expr::value(gradient_types::now()),
        )
        .filter(CGitHostConnection::Id.eq(connection))
        .exec(db)
        .await?;
    Ok(())
}

const POST_ATTEMPTS_KEPT_PER_TASK: u64 = 50;

pub async fn record_commit_status_post_attempt<C: ConnectionTrait>(
    db: &C,
    attempt: post_attempt::Model,
) -> Result<(), DbErr> {
    let task = attempt.task;
    crate::rows::upsert_row::<post_attempt::Entity, _>(db, attempt).await?;
    let kept = Query::select()
        .column(post_attempt::Column::Id)
        .from(post_attempt::Entity)
        .and_where(post_attempt::Column::Task.eq(task))
        .order_by(post_attempt::Column::DeliveredAt, sea_orm::Order::Desc)
        .limit(POST_ATTEMPTS_KEPT_PER_TASK)
        .to_owned();
    post_attempt::Entity::delete_many()
        .filter(post_attempt::Column::Task.eq(task))
        .filter(post_attempt::Column::Id.not_in_subquery(kept))
        .exec(db)
        .await?;
    Ok(())
}

pub async fn newest_commit_status_post_attempt_per_connection<C: ConnectionTrait>(
    db: &C,
    connections: &[GitHostConnectionId],
    task_projects: &[ProjectId],
) -> Result<Vec<post_attempt::Model>, DbErr> {
    if connections.is_empty() || task_projects.is_empty() {
        return Ok(Vec::new());
    }
    let tasks_of_projects = Query::select()
        .column(CTask::Id)
        .from(gradient_entity::task::Entity)
        .and_where(CTask::Project.is_in(task_projects.iter().copied()))
        .to_owned();
    post_attempt::Entity::find()
        .distinct_on([post_attempt::Column::GitHostConnection])
        .filter(post_attempt::Column::GitHostConnection.is_in(connections.iter().copied()))
        .filter(post_attempt::Column::Task.in_subquery(tasks_of_projects))
        .order_by_asc(post_attempt::Column::GitHostConnection)
        .order_by_desc(post_attempt::Column::DeliveredAt)
        .all(db)
        .await
}

pub async fn task_counts_by_connection_and_project<C: ConnectionTrait>(
    db: &C,
    connections: &[GitHostConnectionId],
) -> Result<Vec<(GitHostConnectionId, ProjectId, i64)>, DbErr> {
    if connections.is_empty() {
        return Ok(Vec::new());
    }
    ETask::find()
        .select_only()
        .column(CTask::GitHostConnection)
        .column(CTask::Project)
        .column_as(CTask::Id.count(), "task_count")
        .filter(CTask::GitHostConnection.is_in(connections.iter().copied()))
        .group_by(CTask::GitHostConnection)
        .group_by(CTask::Project)
        .into_tuple()
        .all(db)
        .await
}

pub async fn repositories_of_project_tasks_by_connection<C: ConnectionTrait>(
    db: &C,
    projects: &[ProjectId],
    connections: &[GitHostConnectionId],
) -> Result<Vec<(GitHostConnectionId, String)>, DbErr> {
    if connections.is_empty() || projects.is_empty() {
        return Ok(Vec::new());
    }
    ETask::find()
        .select_only()
        .column(CTask::GitHostConnection)
        .column(CTask::Repository)
        .filter(CTask::Project.is_in(projects.iter().copied()))
        .filter(CTask::GitHostConnection.is_in(connections.iter().copied()))
        .into_tuple()
        .all(db)
        .await
}

pub async fn tasks_using_connection<C: ConnectionTrait>(
    db: &C,
    connection: GitHostConnectionId,
) -> Result<Vec<MTask>, DbErr> {
    ETask::find()
        .filter(CTask::GitHostConnection.eq(connection))
        .order_by_asc(CTask::Name)
        .all(db)
        .await
}

pub async fn list_unmanaged_tasks<C: ConnectionTrait>(
    db: &C,
    connection: GitHostConnectionId,
) -> Result<Vec<MTask>, DbErr> {
    ETask::find()
        .filter(CTask::GitHostConnection.eq(connection))
        .filter(CTask::Managed.eq(false))
        .all(db)
        .await
}

pub async fn link_tasks_to_connection<C: ConnectionTrait>(
    db: &C,
    tasks: &[TaskId],
    connection: GitHostConnectionId,
    report_status: bool,
) -> Result<Vec<TaskId>, DbErr> {
    if tasks.is_empty() {
        return Ok(Vec::new());
    }
    let mut update = ETask::update_many()
        .col_expr(CTask::GitHostConnection, Expr::value(connection))
        .col_expr(CTask::ReportStatus, Expr::value(report_status))
        .filter(CTask::Id.is_in(tasks.iter().copied()))
        .filter(CTask::GitHostConnection.is_null())
        .into_query();
    update.returning_col(CTask::Id);
    db.query_all(&update)
        .await?
        .iter()
        .map(|row| Ok(TaskId::new(row.try_get("", "id")?)))
        .collect()
}

pub async fn commit_status_post_attempts_of_task<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    limit: u64,
) -> Result<Vec<post_attempt::Model>, DbErr> {
    post_attempt::Entity::find()
        .filter(post_attempt::Column::Task.eq(task))
        .order_by_desc(post_attempt::Column::DeliveredAt)
        .limit(limit)
        .all(db)
        .await
}

#[cfg(test)]
mod legacy_gitea_connection_without_base_url_update_tests;

#[cfg(test)]
mod tests {
    use gradient_fixtures::ids::{project_id, user_id};

    #[tokio::test]
    async fn test_link_tasks_to_connection_returns_only_updated_task_ids() {
        use gradient_entity::ids::{GitHostConnectionId, TaskId};
        use gradient_entity::{git_host_connection, project, task, user};

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        crate::rows::insert::<user::Entity, _>(&connection, gradient_fixtures::rows::user())
            .await
            .expect("user");
        crate::rows::insert::<project::Entity, _>(&connection, gradient_fixtures::rows::project())
            .await
            .expect("project");
        let existing_connection = GitHostConnectionId::now_v7();
        let new_connection = GitHostConnectionId::now_v7();
        for (id, name) in [(existing_connection, "existing"), (new_connection, "new")] {
            crate::rows::insert::<git_host_connection::Entity, _>(
                &connection,
                git_host_connection::Model {
                    id,
                    name: name.into(),
                    display_name: name.into(),
                    created_by: Some(user_id()),
                    created_at: gradient_fixtures::test_date(),
                    base_url: Some("https://gitea.example.com".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("connection");
        }
        let without_connection = TaskId::now_v7();
        let with_connection = TaskId::now_v7();
        for (id, name, git_host_connection) in [
            (without_connection, "without", None),
            (with_connection, "with", Some(existing_connection)),
        ] {
            crate::rows::insert::<task::Entity, _>(
                &connection,
                task::Model {
                    id,
                    project: project_id(),
                    name: name.into(),
                    repository: "https://gitea.example.com/acme/app".into(),
                    git_host_connection,
                    ..gradient_fixtures::rows::task()
                },
            )
            .await
            .expect("task");
        }

        let linked = super::link_tasks_to_connection(
            &connection,
            &[without_connection, with_connection],
            new_connection,
            true,
        )
        .await
        .expect("link tasks");

        assert_eq!(
            linked,
            vec![without_connection],
            "Only tasks without a connection receive a link. Results include only their IDs."
        );
        assert_eq!(
            db.find::<task::Entity>(with_connection)
                .await
                .expect("task remains")
                .git_host_connection,
            Some(existing_connection),
            "Tasks that already have a connection keep that connection."
        );
        db.finish().await;
    }
}
