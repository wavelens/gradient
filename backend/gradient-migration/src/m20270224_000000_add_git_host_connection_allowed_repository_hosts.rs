/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "ALTER TABLE public.git_host_connection ADD COLUMN IF NOT EXISTS allowed_repository_hosts text[] NOT NULL DEFAULT '{}'::text[]",
];

const DOWN_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "ALTER TABLE public.git_host_connection DROP COLUMN IF EXISTS allowed_repository_hosts",
];

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run_all(manager, UP_STATEMENTS).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run_all(manager, DOWN_STATEMENTS).await
    }
}

async fn run_all(manager: &SchemaManager<'_>, statements: &[&str]) -> Result<(), DbErr> {
    for statement in statements {
        manager
            .get_connection()
            .execute_unprepared(statement)
            .await?;
    }
    Ok(())
}
