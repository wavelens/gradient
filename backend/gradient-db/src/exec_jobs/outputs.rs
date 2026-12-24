/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::{
    AExecJobOutput, CExecJob, CExecJobOutput, EExecJob, EExecJobOutput, EvaluationId, ExecJobId,
    MExecJobOutput,
};
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder,
    QuerySelect,
};

pub async fn upsert<C: ConnectionTrait>(
    db: &C,
    job: ExecJobId,
    path: &str,
    size: i64,
    content_type: &str,
) -> Result<(), DbErr> {
    let now = gradient_types::now();
    let row: AExecJobOutput = MExecJobOutput {
        exec_job: job,
        path: path.to_owned(),
        size,
        content_type: content_type.to_owned(),
        created_at: now,
        updated_at: now,
    }
    .into_active_model();
    EExecJobOutput::insert(row)
        .on_conflict(
            OnConflict::columns([CExecJobOutput::ExecJob, CExecJobOutput::Path])
                .update_columns([
                    CExecJobOutput::Size,
                    CExecJobOutput::ContentType,
                    CExecJobOutput::UpdatedAt,
                ])
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    Ok(())
}

pub async fn other_output_bytes<C: ConnectionTrait>(
    db: &C,
    job: ExecJobId,
    path: &str,
) -> Result<u64, DbErr> {
    let total: Option<i64> = EExecJobOutput::find()
        .select_only()
        .column_as(
            sea_orm::sea_query::Expr::cust("CAST(COALESCE(SUM(size), 0) AS BIGINT)"),
            "total",
        )
        .filter(CExecJobOutput::ExecJob.eq(job))
        .filter(CExecJobOutput::Path.ne(path))
        .into_tuple()
        .one(db)
        .await?;
    Ok(total.map_or(0, |bytes| u64::try_from(bytes).unwrap_or(0)))
}

pub async fn of_job<C: ConnectionTrait>(
    db: &C,
    job: ExecJobId,
) -> Result<Vec<MExecJobOutput>, DbErr> {
    EExecJobOutput::find()
        .filter(CExecJobOutput::ExecJob.eq(job))
        .order_by_asc(CExecJobOutput::Path)
        .all(db)
        .await
}

pub async fn one<C: ConnectionTrait>(
    db: &C,
    job: ExecJobId,
    path: &str,
) -> Result<Option<MExecJobOutput>, DbErr> {
    EExecJobOutput::find_by_id((job, path.to_owned()))
        .one(db)
        .await
}

pub async fn delete_by_path<C: ConnectionTrait>(
    db: &C,
    job: ExecJobId,
    path: &str,
) -> Result<(), DbErr> {
    EExecJobOutput::delete_by_id((job, path.to_owned()))
        .exec(db)
        .await?;
    Ok(())
}

pub async fn jobs_of_evaluations<C: ConnectionTrait>(
    db: &C,
    evaluations: &[EvaluationId],
) -> Result<Vec<ExecJobId>, DbErr> {
    crate::fetch_in_chunks(evaluations, |chunk| async move {
        EExecJob::find()
            .select_only()
            .column(CExecJob::Id)
            .filter(CExecJob::Evaluation.is_in(chunk))
            .into_tuple()
            .all(db)
            .await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec_jobs::attempts::tests::two_queued_jobs;

    #[tokio::test]
    async fn other_output_bytes_sums_the_other_paths_of_the_same_job() {
        let (db, job, other_job) = two_queued_jobs().await;
        let conn = db.connection();
        upsert(&conn, job, "a.bin", 400, "").await.unwrap();
        upsert(&conn, job, "b.bin", 500, "").await.unwrap();
        upsert(&conn, other_job, "a.bin", 7000, "").await.unwrap();

        assert_eq!(other_output_bytes(&conn, job, "a.bin").await.unwrap(), 500);
        assert_eq!(other_output_bytes(&conn, job, "c.bin").await.unwrap(), 900);
        db.finish().await;
    }
}
