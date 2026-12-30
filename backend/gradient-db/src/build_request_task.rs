/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::advisory_locks::SSH_EVALUATION_LOCK_CLASS;
use crate::get_or_insert::insert_row_or_return_stored_row_on_conflict;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, IntoActiveModel};

crate::sql_fn! {
    ACQUIRE_TASK_LOCK = || format!(
        "SELECT pg_advisory_xact_lock({SSH_EVALUATION_LOCK_CLASS}, \
         hashtext($1::uuid::text || ':' || $2::uuid::text || ':' || $3::bool::text))"
    ),
        params = [TaskId, NewUuid, Bool(true)];
}

pub async fn acquire_task_lock(
    tx: &DatabaseTransaction,
    task: TaskId,
    started_by: uuid::Uuid,
    allows_project_credentials_and_privileged_actions: bool,
) -> Result<(), DbErr> {
    tx.execute_raw(ACQUIRE_TASK_LOCK.bind([
        task.into(),
        started_by.into(),
        allows_project_credentials_and_privileged_actions.into(),
    ]))
    .await?;
    Ok(())
}

pub const BUILD_REQUEST_TASK_NAME: &str = "build-request";

pub fn is_build_request_task(task: &MTask) -> bool {
    task.managed && task.name == BUILD_REQUEST_TASK_NAME
}

pub fn task_exec_switch(task: &MTask, project: &MProject) -> exec::TaskExecSwitch {
    if is_build_request_task(task) {
        exec::TaskExecSwitch::BuildRequests {
            allowed: project.allow_exec_in_build_requests,
        }
    } else {
        exec::TaskExecSwitch::Task {
            enabled: task.exec_enabled,
        }
    }
}

pub fn task_exec_switch_sql(task: &str, project: &str) -> String {
    format!(
        "CASE WHEN {task}.managed AND {task}.name = '{BUILD_REQUEST_TASK_NAME}' \
         THEN {project}.allow_exec_in_build_requests ELSE {task}.exec_enabled END"
    )
}

pub fn build_request_task_sql(task: &str) -> String {
    format!("({task}.managed AND {task}.name = '{BUILD_REQUEST_TASK_NAME}')")
}

pub async fn ensure_build_request_task<C: ConnectionTrait>(
    db: &C,
    project: &MProject,
    keep_evaluations: i32,
) -> Result<MTask, DbErr> {
    Ok(insert_row_or_return_stored_row_on_conflict(
        db,
        new_task(project, keep_evaluations).into_active_model(),
        [CTask::Project, CTask::Name],
    )
    .await?
    .stored_row)
}

crate::sql_fn! {
    REPAIR_BUILD_REQUEST_TASKS = || format!(
        "UPDATE task t SET managed = true, created_by = p.created_by \
         FROM project p \
         WHERE p.id = t.project AND t.name = '{BUILD_REQUEST_TASK_NAME}' \
           AND t.repository = '{BUILD_REQUEST_TASK_NAME}' \
           AND (NOT t.managed OR t.created_by IS DISTINCT FROM p.created_by)"
    ),
        params = [],
        tier = Sweep;
}

pub async fn repair_build_request_tasks<C: ConnectionTrait>(db: &C) -> Result<u64, DbErr> {
    Ok(db
        .execute_raw(REPAIR_BUILD_REQUEST_TASKS.stmt())
        .await?
        .rows_affected())
}

fn new_task(project: &MProject, keep_evaluations: i32) -> MTask {
    MTask {
        id: TaskId::now_v7(),
        project: project.id,
        name: BUILD_REQUEST_TASK_NAME.to_string(),
        active: true,
        display_name: "Build Requests".to_string(),
        description: "Server-managed task for `gradient build` and SSH build submissions."
            .to_string(),
        repository: BUILD_REQUEST_TASK_NAME.to_string(),
        wildcard: "*".to_string(),
        last_check_at: *NULL_TIME,
        created_by: project.created_by,
        created_at: now(),
        managed: true,
        keep_evaluations,
        concurrency: ConcurrencyPolicy::All,
        retry_failed_builds: true,
        sign_outputs: true,
        auto_learn_skip_rules: true,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::shape;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};

    async fn create_test_database_with_project() -> (TestDatabase, MProject) {
        let evaluation = EvaluationId::now_v7();
        let db = shape().evaluation(evaluation).into_database().await;
        let project = db.project_of(evaluation).await;
        let project = db
            .find::<EProject>(project)
            .await
            .expect("the project exists");
        (db, project)
    }

    #[tokio::test]
    async fn a_missing_task_is_created_as_managed() {
        let (db, project) = create_test_database_with_project().await;

        let task = ensure_build_request_task(&db.connection(), &project, 5)
            .await
            .expect("task");

        assert!(task.managed);
        assert_eq!(task.project, project.id);
        assert_eq!(task.created_by, project.created_by);
        assert_eq!(task.name, BUILD_REQUEST_TASK_NAME);
        assert_eq!(task.keep_evaluations, 5);
        assert_eq!(task.kind, TaskKind::BuildOnly);
        assert_eq!(task.channel_branch, None);
        db.finish().await;
    }

    #[tokio::test]
    async fn an_existing_task_is_reused() {
        let (db, project) = create_test_database_with_project().await;
        let conn = db.connection();
        let existing = ensure_build_request_task(&conn, &project, 5)
            .await
            .expect("task");

        let task = ensure_build_request_task(&conn, &project, 9)
            .await
            .expect("task");

        assert_eq!(task, existing);
        let build_request_tasks = db
            .rows::<ETask>()
            .await
            .into_iter()
            .filter(is_build_request_task)
            .count();
        assert_eq!(build_request_tasks, 1);
        db.finish().await;
    }

    #[tokio::test]
    async fn repair_returns_a_released_task_to_the_server() {
        let (db, project) = create_test_database_with_project().await;
        let conn = db.connection();
        let existing = ensure_build_request_task(&conn, &project, 5)
            .await
            .expect("task");
        let mut unmanaged = existing.clone().into_active_model();
        unmanaged.managed = Set(false);
        unmanaged.update(&conn).await.expect("the task is updated");

        let repaired = repair_build_request_tasks(&conn).await.expect("the repair");

        assert_eq!(repaired, 1);
        assert_eq!(db.find::<ETask>(existing.id).await, Some(existing));
        assert_eq!(
            repair_build_request_tasks(&conn).await.expect("the repair"),
            0
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn repair_leaves_a_user_task_with_its_own_repository_alone() {
        let (db, project) = create_test_database_with_project().await;
        let conn = db.connection();
        let mut user_task = new_task(&project, 5);
        user_task.managed = false;
        user_task.repository = "https://example.com/repo.git".to_string();
        let user_task = user_task
            .into_active_model()
            .insert(&conn)
            .await
            .expect("the task is inserted");

        let repaired = repair_build_request_tasks(&conn).await.expect("the repair");

        assert_eq!(repaired, 0);
        assert_eq!(db.find::<ETask>(user_task.id).await, Some(user_task));
        db.finish().await;
    }

    #[test]
    fn the_build_request_task_follows_the_project_checkbox_not_its_own_switch() {
        let build_requests = MTask {
            name: BUILD_REQUEST_TASK_NAME.to_string(),
            managed: true,
            exec_enabled: true,
            ..Default::default()
        };
        let allowed = |allow_exec_in_build_requests| MProject {
            allow_exec_in_build_requests,
            ..Default::default()
        };

        assert_eq!(
            task_exec_switch(&build_requests, &allowed(false)),
            exec::TaskExecSwitch::BuildRequests { allowed: false }
        );
        assert_eq!(
            task_exec_switch(&build_requests, &allowed(true)),
            exec::TaskExecSwitch::BuildRequests { allowed: true }
        );
    }

    #[test]
    fn a_user_task_named_like_the_build_request_task_keeps_its_own_switch() {
        let user_task = MTask {
            name: BUILD_REQUEST_TASK_NAME.to_string(),
            managed: false,
            exec_enabled: false,
            ..Default::default()
        };
        let project = MProject {
            allow_exec_in_build_requests: true,
            ..Default::default()
        };

        assert_eq!(
            task_exec_switch(&user_task, &project),
            exec::TaskExecSwitch::Task { enabled: false }
        );
    }
}
