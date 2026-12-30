/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.task
    ADD COLUMN IF NOT EXISTS deleting_server_instance uuid,
    ADD COLUMN IF NOT EXISTS deleting_run_id uuid;
ALTER TABLE public.project
    ADD COLUMN IF NOT EXISTS deleting_server_instance uuid,
    ADD COLUMN IF NOT EXISTS deleting_run_id uuid;
"#;

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.project
    DROP COLUMN IF EXISTS deleting_run_id,
    DROP COLUMN IF EXISTS deleting_server_instance;
ALTER TABLE public.task
    DROP COLUMN IF EXISTS deleting_run_id,
    DROP COLUMN IF EXISTS deleting_server_instance;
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
