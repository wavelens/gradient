/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::{CExecJobComment, EExecJobComment, ExecJobId, MExecJobComment, TaskId};
use sea_orm::sea_query::OnConflict;
use sea_orm::{ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, Value};

crate::sql! {
    NEWEST_APP_EXEC_JOB_WITH_PR_BRANCH_COMMENT_TEXT = "SELECT c.exec_job, c.text, c.updated_at \
         FROM evaluation ev JOIN exec_job j ON j.evaluation = ev.id \
         JOIN entry_point e ON e.id = j.entry_point \
         JOIN exec_job_comment c ON c.exec_job = j.id \
         WHERE ev.task = $1 AND ev.branch = $2 AND e.eval = $3 \
         ORDER BY ev.created_at DESC, j.id DESC LIMIT 1",
        params = [TaskId, Text("pull/1"), Text("apps.x86_64-linux.probe")];
}

pub async fn save_latest<C: ConnectionTrait>(
    db: &C,
    job: ExecJobId,
    text: &str,
) -> Result<(), DbErr> {
    let row = MExecJobComment {
        exec_job: job,
        text: text.to_owned(),
        updated_at: gradient_types::now(),
    };
    EExecJobComment::insert(row.into_active_model())
        .on_conflict(
            OnConflict::column(CExecJobComment::ExecJob)
                .update_columns([CExecJobComment::Text, CExecJobComment::UpdatedAt])
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;

    Ok(())
}

pub async fn newest_on_branch<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    branch: &str,
    entry_point: &str,
) -> Result<Option<MExecJobComment>, DbErr> {
    EExecJobComment::find()
        .from_raw_sql(NEWEST_APP_EXEC_JOB_WITH_PR_BRANCH_COMMENT_TEXT.bind([
            Value::Uuid(Some(task.into_inner())),
            Value::String(Some(branch.to_owned())),
            Value::String(Some(entry_point.to_owned())),
        ]))
        .one(db)
        .await
}
