/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently::{
    drop_index_sql, run,
};

const EXEC_JOB_ATTEMPT_CHUNK_INDEX: &str = "idx-build_log_chunk-exec_job_attempt-chunk_index";

const ADD_EXEC_JOB_ATTEMPT_SQL: &str = r#"
ALTER TABLE public.build_log_chunk
    ALTER COLUMN build_attempt DROP NOT NULL,
    ADD COLUMN IF NOT EXISTS exec_job_attempt uuid
        CONSTRAINT "fk-build_log_chunk-exec_job_attempt"
        REFERENCES public.exec_job_attempt (id) ON DELETE CASCADE,
    DROP CONSTRAINT IF EXISTS "build_log_chunk-one_attempt",
    ADD CONSTRAINT "build_log_chunk-one_attempt"
    CHECK (num_nonnulls(build_attempt, exec_job_attempt) = 1) NOT VALID;
"#;

const VALIDATE_ONE_ATTEMPT_SQL: &str =
    r#"ALTER TABLE public.build_log_chunk VALIDATE CONSTRAINT "build_log_chunk-one_attempt";"#;

fn create_exec_job_attempt_chunk_index_sql() -> String {
    format!(
        "CREATE UNIQUE INDEX CONCURRENTLY \"{EXEC_JOB_ATTEMPT_CHUNK_INDEX}\" \
         ON public.build_log_chunk (exec_job_attempt, chunk_index) \
         WHERE exec_job_attempt IS NOT NULL;"
    )
}

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
DELETE FROM public.build_log_chunk WHERE build_attempt IS NULL;
ALTER TABLE public.build_log_chunk
    DROP CONSTRAINT IF EXISTS "build_log_chunk-one_attempt",
    DROP COLUMN IF EXISTS exec_job_attempt,
    ALTER COLUMN build_attempt SET NOT NULL;
"#;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        Some(false)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run(
            manager,
            vec![
                ADD_EXEC_JOB_ATTEMPT_SQL.to_owned(),
                VALIDATE_ONE_ATTEMPT_SQL.to_owned(),
                drop_index_sql(EXEC_JOB_ATTEMPT_CHUNK_INDEX),
                create_exec_job_attempt_chunk_index_sql(),
            ],
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(DOWN_SQL)
            .await?;
        Ok(())
    }
}
