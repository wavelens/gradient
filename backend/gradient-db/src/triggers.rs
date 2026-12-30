/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use crate::git_host_connection_repository_grants::filter_task_ids_by_git_host_connection_repository_grants;
use chrono::NaiveDateTime;
use gradient_types::triggers::TriggerType;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, FromQueryResult,
    IntoActiveModel, QueryFilter, Value, sea_query::Expr,
};

pub const MAX_TRIGGERS_PER_TASK: usize = 50;

pub async fn of_task<C: ConnectionTrait>(db: &C, task: TaskId) -> Result<Vec<MTaskTrigger>, DbErr> {
    ETaskTrigger::find()
        .filter(CTaskTrigger::Task.eq(task))
        .all(db)
        .await
}

pub async fn of_tasks<C: ConnectionTrait>(
    db: &C,
    tasks: &[TaskId],
) -> Result<Vec<MTaskTrigger>, DbErr> {
    if tasks.is_empty() {
        return Ok(Vec::new());
    }
    ETaskTrigger::find()
        .filter(CTaskTrigger::Task.is_in(tasks.iter().copied()))
        .all(db)
        .await
}

pub async fn by_id_in_task<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    id: TaskTriggerId,
) -> Result<Option<MTaskTrigger>, DbErr> {
    ETaskTrigger::find()
        .filter(CTaskTrigger::Id.eq(id))
        .filter(CTaskTrigger::Task.eq(task))
        .one(db)
        .await
}

/// Read the default branch from the latest evaluation that any of these triggers started. Triggers with their own branch from before can still return the old branch until they start another evaluation.
pub async fn default_branches_from_triggers<C: ConnectionTrait>(
    db: &C,
    tasks: &[TaskId],
    triggers: &[TaskTriggerId],
) -> Result<HashMap<TaskId, String>, DbErr> {
    if triggers.is_empty() {
        return Ok(HashMap::new());
    }
    let tasks: Vec<uuid::Uuid> = tasks.iter().map(|task| task.into_inner()).collect();
    let triggers: Vec<uuid::Uuid> = triggers.iter().map(|id| id.into_inner()).collect();
    let statement = NEWEST_BRANCH_BUILT_BY_TRIGGERS.bind([tasks.into(), triggers.into()]);
    let rows = TaskWithBranch::find_by_statement(statement).all(db).await?;
    let branches = rows.into_iter().filter_map(|row| {
        let name = branch_key::branch_name(&row.branch)?.to_owned();
        Some((row.task, name))
    });
    Ok(branches.collect())
}

#[derive(FromQueryResult)]
struct TaskWithBranch {
    task: TaskId,
    branch: String,
}

crate::sql_fn! {
    NEWEST_BRANCH_BUILT_BY_TRIGGERS = || format!(
        "SELECT t.id AS task, newest.branch FROM task t \
         CROSS JOIN LATERAL ( \
             SELECT e.branch FROM evaluation e \
             WHERE e.task = t.id AND e.trigger = ANY($2::uuid[]) AND starts_with(e.branch, '{}') \
             ORDER BY e.created_at DESC, e.id DESC LIMIT 1) newest \
         WHERE t.id = ANY($1::uuid[])",
        branch_key::branch(""),
    ),
        params = [TaskIds(64), NewUuids(64)];
}

pub async fn default_of_task<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> Result<Option<MTaskTrigger>, DbErr> {
    ETaskTrigger::find()
        .filter(CTaskTrigger::Task.eq(task))
        .filter(CTaskTrigger::IsDefault.eq(true))
        .one(db)
        .await
}

pub async fn make_default<C: ConnectionTrait>(
    db: &C,
    trigger: MTaskTrigger,
) -> Result<MTaskTrigger, DbErr> {
    ETaskTrigger::update_many()
        .col_expr(CTaskTrigger::IsDefault, Expr::value(false))
        .filter(CTaskTrigger::Task.eq(trigger.task))
        .filter(CTaskTrigger::IsDefault.eq(true))
        .exec(db)
        .await?;
    let mut active: ATaskTrigger = trigger.into();
    active.is_default = Set(true);
    active.updated_at = Set(gradient_types::now());
    active.update(db).await
}

pub async fn insert<C: ConnectionTrait>(
    db: &C,
    trigger: MTaskTrigger,
) -> Result<MTaskTrigger, DbErr> {
    trigger.into_active_model().insert(db).await
}

pub async fn update<C: ConnectionTrait>(
    db: &C,
    trigger: ATaskTrigger,
) -> Result<MTaskTrigger, DbErr> {
    trigger.update(db).await
}

pub async fn delete<C: ConnectionTrait>(db: &C, trigger: MTaskTrigger) -> Result<(), DbErr> {
    trigger.into_active_model().delete(db).await?;
    Ok(())
}

pub async fn set_last_fired<C: ConnectionTrait>(
    db: &C,
    trigger: MTaskTrigger,
    at: NaiveDateTime,
) -> Result<MTaskTrigger, DbErr> {
    let mut active: ATaskTrigger = trigger.into();
    active.last_fired_at = Set(Some(at));
    active.updated_at = Set(at);
    active.update(db).await
}

fn active_triggers_sql(trigger_type: TriggerType) -> String {
    format!(
        "SELECT pt.* FROM task_trigger pt \
         JOIN task p ON pt.task = p.id \
         WHERE pt.active = true \
           AND p.active = true \
           AND pt.trigger_type = {} \
           AND p.git_host_connection = $1",
        i16::from(trigger_type),
    )
}

crate::sql_fn! {
    ACTIVE_TRIGGERS_FOR_TASKS_USING_GIT_HOST_CONNECTION = || active_triggers_sql(TriggerType::ReporterPullRequest),
        params = [GitHostConnectionId];
}

pub async fn list_active_triggers_of_type_on_tasks_using_git_host_connection<C: ConnectionTrait>(
    db: &C,
    connection: GitHostConnectionId,
    trigger_type: TriggerType,
) -> Result<Vec<MTaskTrigger>, DbErr> {
    let stmt = ACTIVE_TRIGGERS_FOR_TASKS_USING_GIT_HOST_CONNECTION.bind_built(
        active_triggers_sql(trigger_type),
        [Value::Uuid(Some(connection.into_inner()))],
    );
    let triggers = ETaskTrigger::find().from_raw_sql(stmt).all(db).await?;
    let tasks: Vec<TaskId> = triggers.iter().map(|trigger| trigger.task).collect();
    let allowed =
        filter_task_ids_by_git_host_connection_repository_grants(db, connection, &tasks).await?;
    Ok(triggers
        .into_iter()
        .filter(|trigger| allowed.contains(&trigger.task))
        .collect())
}

crate::sql! {
    OTHER_ACTIVE_GIT_HOST_CONNECTIONS_WITH_TRIGGER_TYPE_ON_TASKS = "SELECT DISTINCT c.id AS connection, t.repository FROM task_trigger tt \
         JOIN task t ON t.id = tt.task \
         JOIN git_host_connection c ON c.id = t.git_host_connection \
         WHERE tt.active = true \
           AND t.active = true \
           AND tt.trigger_type = $1 \
           AND c.receives_events = true \
           AND c.pending_approval = false \
           AND c.installation_suspended = false \
           AND c.id <> $2",
        params = [Int(6), GitHostConnectionId];
}

pub async fn list_other_active_git_host_connections_with_trigger_type_on_tasks<
    C: ConnectionTrait,
>(
    db: &C,
    connection: GitHostConnectionId,
    trigger_type: TriggerType,
) -> Result<Vec<(GitHostConnectionId, String)>, DbErr> {
    let stmt = OTHER_ACTIVE_GIT_HOST_CONNECTIONS_WITH_TRIGGER_TYPE_ON_TASKS.bind([
        Value::SmallInt(Some(i16::from(trigger_type))),
        Value::Uuid(Some(connection.into_inner())),
    ]);

    #[derive(FromQueryResult)]
    struct ConnectionRow {
        connection: GitHostConnectionId,
        repository: String,
    }
    Ok(ConnectionRow::find_by_statement(stmt)
        .all(db)
        .await?
        .into_iter()
        .map(|row| (row.connection, row.repository))
        .collect())
}

crate::sql! {
    ACTIVE_PULL_REQUEST_TASK_IDS_FOR_GIT_HOST_CONNECTION = "SELECT DISTINCT tt.task FROM task_trigger tt \
         JOIN task t ON t.id = tt.task \
         WHERE tt.active = true \
           AND t.active = true \
           AND tt.trigger_type IN ($1, $2) \
           AND t.git_host_connection = $3",
        params = [Int(2), Int(6), GitHostConnectionId];
}

pub async fn active_pull_request_task_ids_using_git_host_connection<C: ConnectionTrait>(
    db: &C,
    connection: GitHostConnectionId,
) -> Result<Vec<TaskId>, DbErr> {
    let stmt = ACTIVE_PULL_REQUEST_TASK_IDS_FOR_GIT_HOST_CONNECTION.bind([
        Value::SmallInt(Some(i16::from(TriggerType::ReporterPullRequest))),
        Value::SmallInt(Some(i16::from(TriggerType::ReporterPullRequestComment))),
        Value::Uuid(Some(connection.into_inner())),
    ]);

    #[derive(FromQueryResult)]
    struct TaskRow {
        task: TaskId,
    }
    let tasks: Vec<TaskId> = TaskRow::find_by_statement(stmt)
        .all(db)
        .await?
        .into_iter()
        .map(|row| row.task)
        .collect();
    let allowed =
        filter_task_ids_by_git_host_connection_repository_grants(db, connection, &tasks).await?;
    Ok(tasks
        .into_iter()
        .filter(|task| allowed.contains(task))
        .collect())
}
