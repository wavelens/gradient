/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.evaluation
    ADD COLUMN IF NOT EXISTS excluded_from_task_status boolean DEFAULT false NOT NULL;
UPDATE public.evaluation e SET excluded_from_task_status = true
WHERE e.kind = 1 OR e.branch LIKE 'pull/%' OR e.branch LIKE 'refs/heads/gh-readonly-queue/%'
   OR EXISTS (SELECT 1 FROM public.task_trigger tt WHERE tt.id = e."trigger" AND tt.trigger_type = 2);
"#;

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.evaluation DROP COLUMN IF EXISTS excluded_from_task_status;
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
