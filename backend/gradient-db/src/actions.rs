/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use gradient_types::*;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel,
    Order, QueryFilter, QueryOrder, QuerySelect,
};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

pub async fn of_task<C: ConnectionTrait>(db: &C, task: TaskId) -> Result<Vec<MTaskAction>, DbErr> {
    ETaskAction::find()
        .filter(CTaskAction::Task.eq(task))
        .all(db)
        .await
}

pub async fn record_test_action_fired_if_due<C: ConnectionTrait>(
    db: &C,
    action: TaskActionId,
    now: NaiveDateTime,
    minimum_interval: Duration,
) -> Result<bool, DbErr> {
    let updated = ETaskAction::update_many()
        .col_expr(CTaskAction::LastFiredAt, Expr::value(now))
        .filter(CTaskAction::Id.eq(action))
        .filter(
            Condition::any()
                .add(CTaskAction::LastFiredAt.is_null())
                .add(CTaskAction::LastFiredAt.lte(now - minimum_interval)),
        )
        .exec(db)
        .await?;
    Ok(updated.rows_affected == 1)
}

pub async fn active_flake_lock_update_actions<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> Result<Vec<(TaskActionId, ActionConfig)>, DbErr> {
    Ok(ETaskAction::find()
        .filter(CTaskAction::Task.eq(task))
        .filter(CTaskAction::Active.eq(true))
        .filter(CTaskAction::ActionType.eq(ActionType::OpenPr))
        .order_by_asc(CTaskAction::Id)
        .all(db)
        .await?
        .into_iter()
        .filter_map(|action| Some((action.id, serde_json::from_value(action.config).ok()?)))
        .filter(|(_, config): &(_, ActionConfig)| config.opens_flake_lock_pr())
        .collect())
}

pub async fn other_flake_lock_action_exists<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    action: Option<TaskActionId>,
) -> Result<bool, DbErr> {
    Ok(active_flake_lock_update_actions(db, task)
        .await?
        .into_iter()
        .any(|(id, _)| Some(id) != action))
}

pub async fn has_active_open_pr<C: ConnectionTrait>(db: &C, task: TaskId) -> Result<bool, DbErr> {
    Ok(ETaskAction::find()
        .filter(CTaskAction::Task.eq(task))
        .filter(CTaskAction::Active.eq(true))
        .filter(CTaskAction::ActionType.eq(ActionType::OpenPr))
        .one(db)
        .await?
        .is_some())
}

pub async fn starts_evaluation_cycle<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    target: TaskId,
) -> Result<bool, DbErr> {
    let mut checked = HashSet::new();
    let mut targets = HashSet::from([target]);
    while !targets.is_empty() {
        if targets.contains(&task) {
            return Ok(true);
        }
        checked.extend(targets.iter().copied());
        targets = ETaskAction::find()
            .filter(CTaskAction::Task.is_in(targets))
            .filter(CTaskAction::ActionType.eq(ActionType::StartEvaluation))
            .all(db)
            .await?
            .into_iter()
            .filter_map(
                |action| match serde_json::from_value::<ActionConfig>(action.config) {
                    Ok(ActionConfig::StartEvaluation { task }) => Some(task),
                    _ => None,
                },
            )
            .filter(|next| !checked.contains(next))
            .collect();
    }
    Ok(false)
}

pub async fn by_id_in_task<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    id: TaskActionId,
) -> Result<Option<MTaskAction>, DbErr> {
    ETaskAction::find()
        .filter(CTaskAction::Id.eq(id))
        .filter(CTaskAction::Task.eq(task))
        .one(db)
        .await
}

pub async fn by_name<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    name: &str,
) -> Result<Option<MTaskAction>, DbErr> {
    ETaskAction::find()
        .filter(CTaskAction::Task.eq(task))
        .filter(CTaskAction::Name.eq(name))
        .one(db)
        .await
}

pub async fn insert<C: ConnectionTrait>(db: &C, action: MTaskAction) -> Result<MTaskAction, DbErr> {
    action.into_active_model().insert(db).await
}

pub async fn update<C: ConnectionTrait>(
    db: &C,
    action: ATaskAction,
    read_at: NaiveDateTime,
) -> Result<Option<MTaskAction>, DbErr> {
    crate::rows::update_where::<ETaskAction, _>(
        db,
        action,
        Condition::all().add(CTaskAction::UpdatedAt.eq(read_at)),
    )
    .await
}

pub async fn delete<C: ConnectionTrait>(db: &C, action: MTaskAction) -> Result<(), DbErr> {
    action.into_active_model().delete(db).await?;
    Ok(())
}

pub async fn deliveries_of<C: ConnectionTrait>(
    db: &C,
    action: TaskActionId,
    limit: u64,
    offset: u64,
) -> Result<Vec<MTaskActionDelivery>, DbErr> {
    ETaskActionDelivery::find()
        .filter(CTaskActionDelivery::ActionId.eq(action))
        .order_by(CTaskActionDelivery::DeliveredAt, Order::Desc)
        .limit(limit)
        .offset(offset)
        .all(db)
        .await
}

pub async fn latest_deliveries_by_task_action_ids<C: ConnectionTrait>(
    db: &C,
    actions: &[TaskActionId],
) -> Result<HashMap<TaskActionId, MTaskActionDelivery>, DbErr> {
    if actions.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = ETaskActionDelivery::find()
        .distinct_on([CTaskActionDelivery::ActionId])
        .filter(CTaskActionDelivery::ActionId.is_in(actions.iter().copied()))
        .order_by(CTaskActionDelivery::ActionId, Order::Asc)
        .order_by(CTaskActionDelivery::DeliveredAt, Order::Desc)
        .all(db)
        .await?;
    Ok(rows.into_iter().map(|row| (row.action_id, row)).collect())
}

pub async fn delivery_of<C: ConnectionTrait>(
    db: &C,
    action: TaskActionId,
    id: TaskActionDeliveryId,
) -> Result<Option<MTaskActionDelivery>, DbErr> {
    ETaskActionDelivery::find_by_id(id)
        .filter(CTaskActionDelivery::ActionId.eq(action))
        .one(db)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::task_action::ActionType;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::{rows, test_date};
    use gradient_types::GitHostType;

    async fn insert_owner_project_and_task(conn: &sea_orm::DatabaseConnection) -> MTask {
        crate::rows::insert::<EUser, _>(conn, rows::user())
            .await
            .expect("the owner is written");
        crate::rows::insert::<EProject, _>(conn, rows::project())
            .await
            .expect("the project is written");
        crate::rows::insert::<ETask, _>(conn, rows::task())
            .await
            .expect("the task is written")
    }

    fn open_pr_action(
        task: &MTask,
        name: &str,
        active: bool,
        config: serde_json::Value,
    ) -> MTaskAction {
        MTaskAction {
            id: TaskActionId::now_v7(),
            task: task.id,
            name: name.into(),
            action_type: ActionType::OpenPr,
            config,
            events: serde_json::json!([]),
            active,
            created_by: task.created_by,
            created_at: test_date(),
            updated_at: test_date(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn has_active_open_pr_requires_active_action() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let task = insert_owner_project_and_task(&conn).await;
        insert(
            &conn,
            MTaskAction {
                action_type: ActionType::SendWebRequest,
                ..open_pr_action(&task, "hook", true, serde_json::json!({}))
            },
        )
        .await
        .expect("the action is written");
        let paused = insert(
            &conn,
            open_pr_action(&task, "paused", false, serde_json::json!({})),
        )
        .await
        .expect("the action is written");
        assert!(!has_active_open_pr(&conn, task.id).await.unwrap());

        let mut active = paused.into_active_model();
        active.active = sea_orm::Set(true);
        active.update(&conn).await.expect("the action is updated");
        assert!(has_active_open_pr(&conn, task.id).await.unwrap());
        db.finish().await;
    }

    #[tokio::test]
    async fn migration_sets_task_connection_from_active_open_pr() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let task = insert_owner_project_and_task(&conn).await;
        let mut connections = Vec::new();
        for name in ["older-inactive", "active", "other-task"] {
            connections.push(
                crate::rows::insert::<EGitHostConnection, _>(
                    &conn,
                    MGitHostConnection {
                        id: GitHostConnectionId::now_v7(),
                        project: Some(task.project),
                        name: name.into(),
                        display_name: name.into(),
                        git_host_type: GitHostType::Gitea,
                        base_url: Some("https://gitea.example.com".into()),
                        created_by: task.created_by,
                        created_at: test_date(),
                        ..Default::default()
                    },
                )
                .await
                .expect("the connection is written"),
            );
        }
        let with_connection = crate::rows::insert::<ETask, _>(
            &conn,
            MTask {
                id: TaskId::now_v7(),
                name: "with-connection".into(),
                git_host_connection: Some(connections[2].id),
                ..rows::task()
            },
        )
        .await
        .expect("the task is written");
        let config = |connection: GitHostConnectionId| serde_json::json!({ "type": "open_pr", "git_host_connection_id": connection });
        insert(
            &conn,
            open_pr_action(&task, "older", false, config(connections[0].id)),
        )
        .await
        .expect("the action is written");
        insert(
            &conn,
            MTaskAction {
                created_at: test_date() + chrono::Duration::minutes(1),
                ..open_pr_action(&task, "newer", true, config(connections[1].id))
            },
        )
        .await
        .expect("the action is written");
        insert(
            &conn,
            open_pr_action(&with_connection, "kept", true, config(connections[1].id)),
        )
        .await
        .expect("the action is written");

        conn.execute_unprepared(gradient_migration::COPY_OPEN_PR_CONNECTION_TO_TASKS_SQL)
            .await
            .expect("the migration runs");

        let connection_of = async |id: TaskId| {
            ETask::find_by_id(id)
                .one(&conn)
                .await
                .unwrap()
                .unwrap()
                .git_host_connection
        };
        assert_eq!(connection_of(task.id).await, Some(connections[1].id));
        assert_eq!(
            connection_of(with_connection.id).await,
            Some(connections[2].id)
        );
        for action in ETaskAction::find().all(&conn).await.unwrap() {
            assert_eq!(
                action.config,
                serde_json::json!({ "type": "open_pr" }),
                "{}",
                action.name
            );
        }
        db.finish().await;
    }

    #[tokio::test]
    async fn latest_deliveries_by_task_action_ids_returns_newest_delivery_and_skips_actions_without_deliveries()
     {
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
        let action = |name: &str| MTaskAction {
            id: TaskActionId::now_v7(),
            task: task.id,
            name: name.into(),
            action_type: ActionType::SendWebRequest,
            config: serde_json::json!({}),
            events: serde_json::json!([]),
            active: true,
            created_by: task.created_by,
            created_at: test_date(),
            updated_at: test_date(),
            ..Default::default()
        };
        let delivered = insert(&conn, action("delivered"))
            .await
            .expect("the action is written");
        let silent = insert(&conn, action("silent"))
            .await
            .expect("the action is written");
        for (minutes, success, status) in [(0, true, 200), (5, false, 503)] {
            crate::rows::insert::<ETaskActionDelivery, _>(
                &conn,
                MTaskActionDelivery {
                    id: TaskActionDeliveryId::now_v7(),
                    action_id: delivered.id,
                    event: "evaluation.completed".into(),
                    response_status: Some(status),
                    success,
                    delivered_at: test_date() + chrono::Duration::minutes(minutes),
                    ..Default::default()
                },
            )
            .await
            .expect("the delivery is written");
        }

        let newest = latest_deliveries_by_task_action_ids(&conn, &[delivered.id, silent.id])
            .await
            .expect("the deliveries load");

        assert_eq!(newest.len(), 1);
        let row = &newest[&delivered.id];
        assert!(!row.success);
        assert_eq!(row.response_status, Some(503));
        db.finish().await;
    }
}
