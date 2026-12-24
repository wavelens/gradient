/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build::BuildStatus;
use gradient_entity::cluster_job::ClusterJobStatus;
use gradient_entity::exec_job::ExecJobStatus;
use gradient_entity::exec_job_continuation::ContinuationStatus;
use gradient_types::exec::{ExecSpec, TaskExecSwitch, exec_refusal};
use gradient_types::{ExecJobId, MExecJob};
use sea_orm::{
    ConnectionTrait, DatabaseTransaction, DbErr, FromQueryResult, TransactionTrait, Value,
};
use std::sync::LazyLock;

use super::create::{insert_clusters, retries_of};
use super::settle::build_in_state;
use crate::build_request_task::{build_request_task_sql, task_exec_switch_sql};
use crate::sql::StatusWrite;
use crate::sql::status::{exec, exec_in};

const FINISHED: [ExecJobStatus; 3] = [
    ExecJobStatus::Completed,
    ExecJobStatus::Failed,
    ExecJobStatus::Aborted,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RunRefusal {
    #[error("the exec job has not finished")]
    Open,
    #[error("{0}")]
    Disabled(&'static str),
    #[error("the program of the exec job is no longer built; start a new evaluation")]
    ProgramGone,
    #[error("the exec spec could not be read")]
    UnreadableSpec,
    #[error("The exec job failed before it started. Start a new evaluation.")]
    CreationFailed,
}

#[derive(Debug, Clone, FromQueryResult)]
struct RunState {
    spec: serde_json::Value,
    finished: bool,
    built: bool,
    created_startable: bool,
    waits_for_manual_start: bool,
    task_enabled: bool,
    build_request_task: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Run {
    FirstStart,
    Again { retries: i32 },
}

static RUN_STATE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT r.spec, {task_enabled} AS task_enabled, {build_request_task} AS build_request_task, \
         NOT EXISTS (SELECT 1 FROM exec_job o \
              WHERE o.entry_point = r.entry_point AND o.status IN ({open})) \
         AND NOT EXISTS (SELECT 1 FROM cluster_member m \
              JOIN cluster_job c ON c.id = m.cluster_job JOIN exec_job o ON o.id = m.exec_job \
              WHERE o.entry_point = r.entry_point AND c.status = {cluster_running}) AS finished, \
         EXISTS (SELECT 1 FROM exec_job o WHERE o.entry_point = r.entry_point \
              AND o.status = {created} AND o.waits_for_manual_start) AS waits_for_manual_start, \
         {program_done} AND (r.image_derivation IS NULL OR {image_done}) AS built, \
         r.requirement->>'architecture' IS NOT NULL AS created_startable \
         FROM exec_job r JOIN evaluation ev ON ev.id = r.evaluation \
         JOIN task t ON t.id = ev.task JOIN project p ON p.id = t.project \
         WHERE r.id = $1",
        task_enabled = task_exec_switch_sql("t", "p"),
        build_request_task = build_request_task_sql("t"),
        open = exec_in(&ExecJobStatus::OPEN),
        created = exec(ExecJobStatus::Created),
        cluster_running = i16::from(ClusterJobStatus::Running),
        program_done = build_in_state("r.program_derivation", &BuildStatus::TERMINAL_SUCCESS),
        image_done = build_in_state("r.image_derivation", &BuildStatus::TERMINAL_SUCCESS),
    )
});

static REQUEUE_FINISHED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE exec_job SET status = {created}, retries_left = $2, message = NULL, \
         waiting_reason = NULL, started_at = NULL, finished_at = NULL, \
         waits_for_manual_start = false, \
         attempts_before_run = COALESCE((SELECT max(a.number) FROM exec_job_attempt a \
              WHERE a.exec_job = exec_job.id), 0) \
         WHERE entry_point = (SELECT entry_point FROM exec_job WHERE id = $1) \
         AND status IN ({finished}) RETURNING *",
        created = exec(ExecJobStatus::Created),
        finished = exec_in(&FINISHED),
    )
});

static START_WAITING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE exec_job SET waits_for_manual_start = false \
         WHERE entry_point = (SELECT entry_point FROM exec_job WHERE id = $1) \
         AND status = {created} AND waits_for_manual_start RETURNING *",
        created = exec(ExecJobStatus::Created),
    )
});

static DELETE_ENDED_CONTINUATIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "DELETE FROM exec_job_continuation c USING exec_job j \
         WHERE j.id = c.exec_job AND c.status <> {queued} \
         AND j.entry_point = (SELECT entry_point FROM exec_job WHERE id = $1)",
        queued = i16::from(ContinuationStatus::Queued),
    )
});

crate::sql_lazy! {
    DELETE_ENDED_CONTINUATIONS_OF_EXEC_JOB = || DELETE_ENDED_CONTINUATIONS_SQL.as_str(),
        params = [NewUuid];
    EXEC_JOB_RUN_STATE = || RUN_STATE_SQL.as_str(),
        params = [NewUuid];
    REQUEUE_FINISHED_EXEC_JOB = || REQUEUE_FINISHED_SQL.as_str(),
        params = [NewUuid, Int(3)],
        status_write = StatusWrite::exec_job(ExecJobStatus::Created);
    START_EXEC_JOB_WAITING_FOR_MANUAL_START = || START_WAITING_SQL.as_str(),
        params = [NewUuid];
}

crate::sql! {
    DELETE_CLUSTER_JOB_OF_EXEC_JOB = "DELETE FROM cluster_job c WHERE c.id IN \
         (SELECT m.cluster_job FROM cluster_member m JOIN exec_job r ON r.id = m.exec_job \
          WHERE r.entry_point = (SELECT entry_point FROM exec_job WHERE id = $1))",
        params = [NewUuid];
}

pub async fn requeue<C>(
    db: &C,
    job: ExecJobId,
    instance_enabled: bool,
) -> Result<Result<Vec<MExecJob>, RunRefusal>, DbErr>
where
    C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
{
    let id = Value::Uuid(Some(job.into_inner()));
    let Some(state) = RunState::find_by_statement(EXEC_JOB_RUN_STATE.bind([id.clone()]))
        .one(db)
        .await?
    else {
        return Ok(Ok(Vec::new()));
    };
    match next_run(&state, instance_enabled) {
        Ok(Run::FirstStart) => start_waiting(db, id).await.map(Ok),
        Ok(Run::Again { retries }) => requeue_finished(db, id, retries).await.map(Ok),
        Err(refusal) => Ok(Err(refusal)),
    }
}

async fn start_waiting<C: ConnectionTrait>(db: &C, id: Value) -> Result<Vec<MExecJob>, DbErr> {
    MExecJob::find_by_statement(START_EXEC_JOB_WAITING_FOR_MANUAL_START.bind([id]))
        .all(db)
        .await
}

async fn requeue_finished<C>(db: &C, id: Value, retries: i32) -> Result<Vec<MExecJob>, DbErr>
where
    C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
{
    let txn = db.begin().await?;
    let rows = MExecJob::find_by_statement(
        REQUEUE_FINISHED_EXEC_JOB.bind([id.clone(), Value::Int(Some(retries))]),
    )
    .all(&txn)
    .await?;
    txn.execute_raw(DELETE_ENDED_CONTINUATIONS_OF_EXEC_JOB.bind([id.clone()]))
        .await?;
    txn.execute_raw(DELETE_CLUSTER_JOB_OF_EXEC_JOB.bind([id]))
        .await?;
    insert_clusters(&txn, &rows).await?;
    txn.commit().await?;
    Ok(rows)
}

fn next_run(state: &RunState, instance_enabled: bool) -> Result<Run, RunRefusal> {
    if state.waits_for_manual_start {
        return switches_on(state, instance_enabled).map(|()| Run::FirstStart);
    }
    if !state.finished {
        return Err(RunRefusal::Open);
    }
    switches_on(state, instance_enabled)?;
    if !state.created_startable {
        return Err(RunRefusal::CreationFailed);
    }
    if !state.built {
        return Err(RunRefusal::ProgramGone);
    }
    serde_json::from_value::<ExecSpec>(state.spec.clone())
        .map(|spec| Run::Again {
            retries: retries_of(&spec),
        })
        .map_err(|_| RunRefusal::UnreadableSpec)
}

fn switches_on(state: &RunState, instance_enabled: bool) -> Result<(), RunRefusal> {
    let switch = if state.build_request_task {
        TaskExecSwitch::BuildRequests {
            allowed: state.task_enabled,
        }
    } else {
        TaskExecSwitch::Task {
            enabled: state.task_enabled,
        }
    };
    match exec_refusal(instance_enabled, switch) {
        Some(message) => Err(RunRefusal::Disabled(message)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finished_job() -> RunState {
        RunState {
            spec: serde_json::to_value(ExecSpec {
                retries: 2,
                ..ExecSpec::default()
            })
            .unwrap(),
            finished: true,
            built: true,
            created_startable: true,
            waits_for_manual_start: false,
            task_enabled: true,
            build_request_task: false,
        }
    }

    fn job_waiting_for_its_start() -> RunState {
        RunState {
            finished: false,
            built: false,
            waits_for_manual_start: true,
            ..finished_job()
        }
    }

    #[test]
    fn a_finished_job_runs_again_with_the_retries_of_its_spec() {
        assert_eq!(
            next_run(&finished_job(), true),
            Ok(Run::Again { retries: 2 })
        );
    }

    #[test]
    fn a_job_waiting_for_its_manual_start_starts_even_before_its_build() {
        assert_eq!(
            next_run(&job_waiting_for_its_start(), true),
            Ok(Run::FirstStart)
        );
    }

    #[test]
    fn a_job_waiting_for_its_manual_start_still_needs_its_switches() {
        let state = RunState {
            task_enabled: false,
            ..job_waiting_for_its_start()
        };
        assert_eq!(
            next_run(&state, true).map_err(|refusal| refusal.to_string()),
            Err("exec jobs are disabled for this task".to_owned())
        );
    }

    #[test]
    fn an_open_job_is_refused_before_its_switches() {
        let state = RunState {
            finished: false,
            task_enabled: false,
            ..finished_job()
        };
        assert_eq!(next_run(&state, true), Err(RunRefusal::Open));
    }

    #[test]
    fn a_switch_still_off_is_named_in_the_refusal() {
        let state = RunState {
            task_enabled: false,
            ..finished_job()
        };
        assert_eq!(
            next_run(&state, true).map_err(|refusal| refusal.to_string()),
            Err("exec jobs are disabled for this task".to_owned())
        );
        assert_eq!(
            next_run(&finished_job(), false).map_err(|refusal| refusal.to_string()),
            Err("exec jobs are disabled on this instance".to_owned())
        );
    }

    #[test]
    fn a_program_no_longer_built_or_an_unreadable_spec_is_refused() {
        let unbuilt = RunState {
            built: false,
            ..finished_job()
        };
        assert_eq!(next_run(&unbuilt, true), Err(RunRefusal::ProgramGone));
        let refused_at_creation = RunState {
            created_startable: false,
            ..finished_job()
        };
        assert_eq!(
            next_run(&refused_at_creation, true),
            Err(RunRefusal::CreationFailed)
        );
        let unreadable = RunState {
            spec: serde_json::json!({ "nodes": "two" }),
            ..finished_job()
        };
        assert_eq!(next_run(&unreadable, true), Err(RunRefusal::UnreadableSpec));
    }
}
