/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const CREATE_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS public.unapproved_fork_store_paths (
    project uuid NOT NULL REFERENCES public.project(id) ON DELETE CASCADE,
    store_path_hash text NOT NULL,
    evaluation uuid NOT NULL REFERENCES public.evaluation(id) ON DELETE CASCADE,
    PRIMARY KEY (project, store_path_hash)
);
CREATE INDEX IF NOT EXISTS "idx-unapproved_fork_store_paths-evaluation"
    ON public.unapproved_fork_store_paths (evaluation);
"#;

const DROP_SQL: &str = "DROP TABLE IF EXISTS public.unapproved_fork_store_paths;";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(CREATE_SQL)
            .await?;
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
