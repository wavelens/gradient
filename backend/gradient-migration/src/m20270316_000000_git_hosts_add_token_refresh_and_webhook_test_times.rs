/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.git_host_connection
    ADD COLUMN IF NOT EXISTS refresh_token_exchange_started_at timestamp without time zone;
ALTER TABLE public.webhook
    ADD COLUMN IF NOT EXISTS last_test_sent_at timestamp without time zone;
"#;

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.git_host_connection DROP COLUMN IF EXISTS refresh_token_exchange_started_at;
ALTER TABLE public.webhook DROP COLUMN IF EXISTS last_test_sent_at;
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
