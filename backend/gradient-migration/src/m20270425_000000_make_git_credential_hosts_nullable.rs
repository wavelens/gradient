/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.project
    ALTER COLUMN git_credential_hosts DROP DEFAULT,
    ALTER COLUMN git_credential_hosts DROP NOT NULL;
UPDATE public.project SET git_credential_hosts = NULL WHERE git_credential_hosts = '{}'::text[];
"#;

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
UPDATE public.project SET git_credential_hosts = '{}'::text[] WHERE git_credential_hosts IS NULL;
ALTER TABLE public.project
    ALTER COLUMN git_credential_hosts SET DEFAULT '{}'::text[],
    ALTER COLUMN git_credential_hosts SET NOT NULL;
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
