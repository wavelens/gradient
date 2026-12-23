/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::lookup::by_id;
use gradient_types::*;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter};

pub const MAX_CONSECUTIVE_AUTO_STARTS: i16 = 10;

pub async fn consecutive_auto_start_count_for_next_evaluation<C: ConnectionTrait>(
    db: &C,
    source: EvaluationId,
) -> Result<Option<i16>, DbErr> {
    let prior = by_id::<EEvaluation, _>(db, source)
        .await?
        .map_or(0, |evaluation| evaluation.prior_auto_start_count);
    Ok((prior < MAX_CONSECUTIVE_AUTO_STARTS).then_some(prior + 1))
}

pub async fn write_evaluation_start_fields<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    auto_start_count: i16,
    parent_exec_job: Option<ExecJobId>,
) -> Result<(), DbErr> {
    let mut update = EEvaluation::update_many()
        .col_expr(
            CEvaluation::PriorAutoStartCount,
            Expr::value(auto_start_count),
        )
        .filter(CEvaluation::Id.eq(evaluation));
    if let Some(job) = parent_exec_job {
        update = update.col_expr(CEvaluation::ParentExecJob, Expr::value(job));
    }
    update.exec(db).await?;
    Ok(())
}
