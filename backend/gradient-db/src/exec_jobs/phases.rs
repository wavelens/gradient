/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::exec::Phase;
use gradient_types::{
    CExecJobAttempt, CExecJobPhase, EExecJob, EExecJobAttempt, EExecJobPhase, ExecJobAttemptId,
    ExecJobId, ExecJobPhaseId, MExecJob, MExecJobPhase,
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect,
};

use super::reads::ExecJobPhaseRow;

pub const MAX_PHASE_ROWS_PER_ATTEMPT: u64 = 2_000;

pub async fn record<C: ConnectionTrait>(
    db: &C,
    attempt: ExecJobAttemptId,
    name: String,
    payload: Vec<u8>,
    finish_on_abort: bool,
) -> Result<Option<MExecJob>, DbErr> {
    let Some(open) = EExecJobAttempt::find_by_id(attempt)
        .filter(CExecJobAttempt::EndedAt.is_null())
        .one(db)
        .await?
    else {
        return Ok(None);
    };
    let recorded = EExecJobPhase::find()
        .filter(CExecJobPhase::Attempt.eq(attempt))
        .count(db)
        .await?;
    if recorded >= MAX_PHASE_ROWS_PER_ATTEMPT {
        return Ok(None);
    }
    if recorded + 1 == MAX_PHASE_ROWS_PER_ATTEMPT {
        tracing::warn!(%attempt, limit = MAX_PHASE_ROWS_PER_ATTEMPT, "The attempt reached the limit of recorded phases. The server ignores further phases of this attempt.");
    }
    crate::rows::insert::<EExecJobPhase, _>(
        db,
        MExecJobPhase {
            id: ExecJobPhaseId::now_v7(),
            exec_job: open.exec_job,
            attempt,
            name,
            payload,
            created_at: gradient_types::now(),
            finish_on_abort,
        },
    )
    .await?;
    EExecJob::find_by_id(open.exec_job).one(db).await
}

pub async fn of_attempt<C: ConnectionTrait>(
    db: &C,
    attempt: ExecJobAttemptId,
) -> Result<Vec<ExecJobPhaseRow>, DbErr> {
    EExecJobPhase::find()
        .select_only()
        .column(CExecJobPhase::Attempt)
        .column(CExecJobPhase::Name)
        .column(CExecJobPhase::FinishOnAbort)
        .column(CExecJobPhase::CreatedAt)
        .filter(CExecJobPhase::Attempt.eq(attempt))
        .order_by_asc(CExecJobPhase::CreatedAt)
        .order_by_asc(CExecJobPhase::Id)
        .into_model::<ExecJobPhaseRow>()
        .all(db)
        .await
}

pub async fn latest<C: ConnectionTrait>(db: &C, job: ExecJobId) -> Result<Option<Phase>, DbErr> {
    Ok(EExecJobPhase::find()
        .filter(CExecJobPhase::ExecJob.eq(job))
        .order_by_desc(CExecJobPhase::CreatedAt)
        .order_by_desc(CExecJobPhase::Id)
        .one(db)
        .await?
        .map(|phase| Phase {
            name: phase.name,
            payload: phase.payload,
        }))
}
