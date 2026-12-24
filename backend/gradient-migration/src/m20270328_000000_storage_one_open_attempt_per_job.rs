/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
UPDATE public.exec_job_attempt a
SET ended_at = (now() AT TIME ZONE 'UTC'), end_reason = 4
WHERE a.ended_at IS NULL AND EXISTS (
    SELECT 1 FROM public.exec_job_attempt newer
    WHERE newer.exec_job = a.exec_job AND newer.ended_at IS NULL AND newer.number > a.number
);
UPDATE public.exec_job_token t SET revoked = true
FROM public.exec_job_attempt a
WHERE a.id = t.attempt AND a.ended_at IS NOT NULL AND NOT t.revoked;
DROP INDEX IF EXISTS public."idx-exec_job_attempt-open";
CREATE UNIQUE INDEX IF NOT EXISTS "uq-exec_job_attempt-open"
    ON public.exec_job_attempt (exec_job) WHERE (ended_at IS NULL);
"#;

const DOWN_SQL: &str = r#"
DROP INDEX IF EXISTS public."uq-exec_job_attempt-open";
CREATE INDEX IF NOT EXISTS "idx-exec_job_attempt-open"
    ON public.exec_job_attempt USING btree (exec_job) WHERE (ended_at IS NULL);
"#;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP_SQL).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(DOWN_SQL)
            .await?;
        Ok(())
    }
}
