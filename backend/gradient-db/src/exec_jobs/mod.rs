/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod attempts;
pub mod closure;
pub mod comments;
pub mod continuations;
pub mod create;
mod dependency_waits;
pub mod dispatch;
pub mod exec_job_metrics;
pub mod keep_vm_running;
pub mod labels;
pub mod nodes;
pub mod outputs;
pub mod phases;
pub mod pull_requests;
pub mod reads;
pub mod run_again;
pub mod settle;
pub mod tokens;
pub mod upcoming;

pub use closure::program_closure;

use gradient_entity::exec_job::ExecJobStatus;
use gradient_types::{BuildAttemptId, EvaluationId, ExecJobAttemptId, MExecJob, WaitingReason};
use sea_orm::{ConnectionTrait, DbErr};
use std::sync::LazyLock;

use crate::evaluations::EvaluationItemFailureAndAbortFlags;
use crate::sql::status::{exec, exec_in};

pub(crate) fn waits_for_manual_start_sql(alias: &str) -> String {
    format!(
        "({alias}.waits_for_manual_start OR EXISTS (SELECT 1 FROM exec_job m \
         WHERE m.entry_point = ANY({alias}.waits_for_entry_points) \
         AND m.waits_for_manual_start AND m.status = {created}))",
        created = exec(ExecJobStatus::Created),
    )
}

pub fn exec_job_waiting_reason(job: &MExecJob) -> Option<WaitingReason> {
    if job.waits_for_manual_start && job.status == ExecJobStatus::Created {
        return Some(WaitingReason::ManualStart);
    }
    job.waiting_reason
        .as_ref()
        .and_then(WaitingReason::from_json)
}

pub fn log_key(attempt: ExecJobAttemptId) -> BuildAttemptId {
    BuildAttemptId::new(attempt.into_inner())
}

static HAS_OPEN_EXEC_JOBS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT EXISTS (SELECT 1 FROM exec_job j WHERE j.evaluation = $1 \
         AND j.status IN ({open}) AND NOT {manual}) AS open",
        open = exec_in(&ExecJobStatus::OPEN),
        manual = waits_for_manual_start_sql("j"),
    )
});

static COUNT_WAITING_EXEC_JOBS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT count(*)::bigint AS waiting FROM exec_job j WHERE j.evaluation = $1 \
         AND j.status IN ({open}) AND j.waiting_reason IS NOT NULL AND NOT {manual}",
        open = exec_in(&ExecJobStatus::OPEN),
        manual = waits_for_manual_start_sql("j"),
    )
});

static SELECT_EXEC_JOB_FAILED_AND_ABORTED_FLAGS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT EXISTS (SELECT 1 FROM exec_job WHERE evaluation = $1 AND status IN ({failed})) \
         AS failed, \
         EXISTS (SELECT 1 FROM exec_job WHERE evaluation = $1 AND status IN ({aborted})) \
         AS aborted",
        failed = exec_in(&[ExecJobStatus::Failed]),
        aborted = exec_in(&[ExecJobStatus::Aborted]),
    )
});

crate::sql_lazy! {
    HAS_OPEN_EXEC_JOBS = || HAS_OPEN_EXEC_JOBS_SQL.as_str(),
        params = [EvaluationId];
    COUNT_WAITING_EXEC_JOBS = || COUNT_WAITING_EXEC_JOBS_SQL.as_str(),
        params = [EvaluationId];
    SELECT_EXEC_JOB_FAILED_AND_ABORTED_FLAGS = || SELECT_EXEC_JOB_FAILED_AND_ABORTED_FLAGS_SQL.as_str(),
        params = [EvaluationId];
}

pub async fn has_open_exec_jobs<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<bool, DbErr> {
    HAS_OPEN_EXEC_JOBS
        .scalar(db, [evaluation.into()], "open")
        .await
}

pub async fn count_waiting_exec_jobs<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<u32, DbErr> {
    let waiting: i64 = COUNT_WAITING_EXEC_JOBS
        .scalar(db, [evaluation.into()], "waiting")
        .await?;
    Ok(u32::try_from(waiting).unwrap_or(u32::MAX))
}

pub async fn read_exec_jobs_failure_and_abort_flags<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<EvaluationItemFailureAndAbortFlags, DbErr> {
    EvaluationItemFailureAndAbortFlags::read(
        db,
        &SELECT_EXEC_JOB_FAILED_AND_ABORTED_FLAGS,
        evaluation,
    )
    .await
}
