/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::exec_job::ExecJobStatus;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::sea_query::Expr;
use sea_orm::sea_query::extension::postgres::PgExpr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel,
    Iterable, JoinType, ModelTrait, QueryFilter, QueryOrder, QuerySelect, RelationTrait, Select,
};

pub async fn by_name<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    name: &str,
) -> Result<Option<MTask>, DbErr> {
    ETask::find()
        .filter(CTask::Project.eq(project))
        .filter(CTask::Name.eq(name))
        .one(db)
        .await
}

pub fn of_project(project: ProjectId) -> Select<ETask> {
    ETask::find()
        .filter(CTask::Project.eq(project))
        .order_by_asc(CTask::Name)
        .order_by_asc(CTask::Id)
}

pub async fn insert<C: ConnectionTrait>(db: &C, task: MTask) -> Result<MTask, DbErr> {
    task.into_active_model().insert(db).await
}

pub async fn update<C: ConnectionTrait>(db: &C, task: ATask) -> Result<MTask, DbErr> {
    task.update(db).await
}

pub async fn update_changed<C: ConnectionTrait>(
    db: &C,
    stored: &MTask,
    wanted: &MTask,
) -> Result<Option<MTask>, DbErr> {
    let mut row: ATask = stored.clone().into();
    for column in CTask::iter() {
        let value = wanted.get(column);
        if value != stored.get(column) {
            row.set(column, value);
        }
    }
    if !row.is_changed() {
        return Ok(None);
    }
    row.update(db).await.map(Some)
}

pub async fn move_to_project<C: ConnectionTrait>(
    db: &C,
    task: MTask,
    project: ProjectId,
) -> Result<Option<MTask>, DbErr> {
    let read_project = task.project;
    let mut task: ATask = task.into();
    task.project = Set(project);
    crate::rows::update_where::<ETask, _>(
        db,
        task,
        Condition::all().add(CTask::Project.eq(read_project)),
    )
    .await
}

pub async fn task_has_active_evaluation_or_unfinished_exec_job<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> Result<bool, DbErr> {
    let active_evaluation_id: Option<EvaluationId> = EEvaluation::find()
        .select_only()
        .column(CEvaluation::Id)
        .filter(CEvaluation::Task.eq(task))
        .filter(CEvaluation::Status.is_in(EvaluationStatus::ACTIVE))
        .into_tuple()
        .one(db)
        .await?;
    if active_evaluation_id.is_some() {
        return Ok(true);
    }
    let unfinished_exec_job_id: Option<ExecJobId> = EExecJob::find()
        .select_only()
        .column(CExecJob::Id)
        .join(
            JoinType::InnerJoin,
            gradient_entity::exec_job::Relation::Evaluation.def(),
        )
        .filter(CEvaluation::Task.eq(task))
        .filter(CExecJob::Status.is_in(ExecJobStatus::OPEN))
        .into_tuple()
        .one(db)
        .await?;
    Ok(unfinished_exec_job_id.is_some())
}

const FETCH_ERROR_LIMIT: usize = 2000;

pub async fn record_fetch<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    at: NaiveDateTime,
    error: Option<&str>,
) -> Result<(), DbErr> {
    let error = error.map(|e| e.chars().take(FETCH_ERROR_LIMIT).collect::<String>());
    let mut update = ETask::update_many()
        .col_expr(CTask::LastFetchAt, Expr::value(at))
        .filter(CTask::Id.eq(task));
    if error.is_none() {
        update = update.col_expr(CTask::LastFetchOkAt, Expr::value(at));
    }
    update
        .col_expr(CTask::LastFetchError, Expr::value(error))
        .exec(db)
        .await?;
    Ok(())
}

pub async fn with_ids<C: ConnectionTrait>(db: &C, ids: &[TaskId]) -> Result<Vec<MTask>, DbErr> {
    crate::fetch_in_chunks(ids, |chunk| async move {
        ETask::find().filter(CTask::Id.is_in(chunk)).all(db).await
    })
    .await
}

pub async fn with_repository_containing<C: ConnectionTrait>(
    db: &C,
    fragment: &str,
) -> Result<Vec<MTask>, DbErr> {
    ETask::find()
        .filter(Expr::col(CTask::Repository).ilike(crate::dashboard::ilike_contains(fragment)))
        .all(db)
        .await
}

pub async fn of_projects<C: ConnectionTrait>(
    db: &C,
    projects: Vec<ProjectId>,
) -> Result<Vec<MTask>, DbErr> {
    ETask::find()
        .filter(CTask::Project.is_in(projects))
        .all(db)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::rows;

    #[tokio::test]
    async fn only_a_different_row_is_written() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        crate::rows::insert::<EUser, _>(&conn, rows::user())
            .await
            .expect("the owner is written");
        crate::rows::insert::<EProject, _>(&conn, rows::project())
            .await
            .expect("the project is written");
        let task = crate::rows::insert::<ETask, _>(&conn, rows::task())
            .await
            .expect("the task is written");

        assert_eq!(update_changed(&conn, &task, &task).await.unwrap(), None);
        let wanted = MTask {
            wildcard: "packages.*".to_owned(),
            ..task.clone()
        };
        assert_eq!(
            update_changed(&conn, &task, &wanted).await.unwrap(),
            Some(wanted)
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn repository_lookup_ignores_letter_case() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        crate::rows::insert::<EUser, _>(&conn, rows::user())
            .await
            .expect("the owner is written");
        crate::rows::insert::<EProject, _>(&conn, rows::project())
            .await
            .expect("the project is written");
        crate::rows::insert::<ETask, _>(
            &conn,
            MTask {
                repository: "https://git.example.com/Acme/App.git".into(),
                ..rows::task()
            },
        )
        .await
        .expect("the task is written");
        let tasks = with_repository_containing(&conn, "app")
            .await
            .expect("the lookup runs");
        assert_eq!(tasks.len(), 1);
        db.finish().await;
    }
}
