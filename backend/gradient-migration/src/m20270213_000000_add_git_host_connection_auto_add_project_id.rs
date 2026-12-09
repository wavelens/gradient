/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = r#"
ALTER TABLE public.git_host_connection
    ADD COLUMN IF NOT EXISTS auto_add_project_id uuid
        CONSTRAINT "fk-git_host_connection-auto_add_project_id"
        REFERENCES public.project(id) ON DELETE SET NULL;
"#;

const DROP_SQL: &str =
    "ALTER TABLE public.git_host_connection DROP COLUMN IF EXISTS auto_add_project_id;";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(ADD_SQL).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(DROP_SQL)
            .await?;
        Ok(())
    }
}
