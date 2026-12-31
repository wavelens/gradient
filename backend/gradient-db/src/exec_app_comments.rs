/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::{
    CExecAppComment, EExecAppComment, ExecAppCommentId, MExecAppComment, TaskId, now,
};
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, QueryFilter};

pub async fn of_pull_request<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    pr_number: u64,
    entry_point: &str,
) -> Result<Option<MExecAppComment>, DbErr> {
    EExecAppComment::find()
        .filter(CExecAppComment::Task.eq(task))
        .filter(CExecAppComment::PrNumber.eq(pr_number as i64))
        .filter(CExecAppComment::EntryPointName.eq(entry_point))
        .one(db)
        .await
}

pub async fn start_request<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    pr_number: u64,
    entry_point: &str,
) -> Result<ExecAppCommentId, DbErr> {
    let row = MExecAppComment {
        id: ExecAppCommentId::now_v7(),
        task,
        pr_number: pr_number as i64,
        entry_point_name: entry_point.to_owned(),
        comment_id: None,
        last_request_at: now(),
    };
    EExecAppComment::insert(row.into_active_model())
        .on_conflict(
            OnConflict::columns([
                CExecAppComment::Task,
                CExecAppComment::PrNumber,
                CExecAppComment::EntryPointName,
            ])
            .update_column(CExecAppComment::LastRequestAt)
            .to_owned(),
        )
        .exec_with_returning(db)
        .await
        .map(|row| row.id)
}

pub async fn set_comment<C: ConnectionTrait>(
    db: &C,
    id: ExecAppCommentId,
    comment_id: i64,
) -> Result<(), DbErr> {
    EExecAppComment::update_many()
        .col_expr(CExecAppComment::CommentId, Expr::value(comment_id))
        .filter(CExecAppComment::Id.eq(id))
        .exec(db)
        .await?;

    Ok(())
}
