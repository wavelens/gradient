/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "ALTER TABLE public.cache_upstream \
     ADD COLUMN IF NOT EXISTS want_mass_query boolean NOT NULL DEFAULT false",
    "ALTER TABLE public.cache_upstream \
     ADD COLUMN IF NOT EXISTS nix_cache_info_fetched_at timestamp without time zone",
];

const DOWN_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "ALTER TABLE public.cache_upstream DROP COLUMN IF EXISTS nix_cache_info_fetched_at",
    "ALTER TABLE public.cache_upstream DROP COLUMN IF EXISTS want_mass_query",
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
