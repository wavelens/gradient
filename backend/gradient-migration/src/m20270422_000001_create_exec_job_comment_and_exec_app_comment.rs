/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
CREATE TABLE IF NOT EXISTS public.exec_job_comment (
    exec_job uuid PRIMARY KEY REFERENCES public.exec_job (id) ON DELETE CASCADE,
    text text NOT NULL,
    updated_at timestamp without time zone NOT NULL
);
CREATE TABLE IF NOT EXISTS public.exec_app_comment (
    id uuid PRIMARY KEY,
    task uuid NOT NULL REFERENCES public.task (id) ON DELETE CASCADE,
    pr_number bigint NOT NULL,
    entry_point_name text NOT NULL,
    comment_id bigint,
    last_request_at timestamp without time zone NOT NULL,
    UNIQUE (task, pr_number, entry_point_name)
);
"#;

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
DROP TABLE IF EXISTS public.exec_app_comment;
DROP TABLE IF EXISTS public.exec_job_comment;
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
