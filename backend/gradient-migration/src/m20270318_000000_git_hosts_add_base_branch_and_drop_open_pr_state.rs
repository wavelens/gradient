/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.evaluation_input_update ADD COLUMN IF NOT EXISTS base_branch text;
DROP TABLE IF EXISTS public.open_pr_state;
"#;

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
CREATE TABLE IF NOT EXISTS public.open_pr_state (
    id uuid PRIMARY KEY,
    task uuid NOT NULL REFERENCES public.task(id) ON DELETE CASCADE,
    action uuid NOT NULL REFERENCES public.task_action(id) ON DELETE CASCADE,
    branch text NOT NULL,
    git_host_pr_number bigint,
    head_commit text,
    status text NOT NULL,
    created_at timestamp without time zone NOT NULL,
    updated_at timestamp without time zone NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS "uq-open_pr_state-task-action-branch"
    ON public.open_pr_state USING btree (task, action, branch);
ALTER TABLE public.evaluation_input_update DROP COLUMN IF EXISTS base_branch;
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
