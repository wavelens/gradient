/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "ALTER TABLE public.cache_upstream \
     ADD COLUMN IF NOT EXISTS never_copy_to_cache boolean NOT NULL DEFAULT false",
    "ALTER TABLE public.cache_upstream \
     ADD CONSTRAINT cache_upstream_never_copy_to_cache_http_without_credential \
     CHECK (NOT never_copy_to_cache OR (kind = 2 AND encrypted_credential IS NULL))",
    "CREATE TABLE IF NOT EXISTS public.upstream_narinfo ( \
        upstream uuid NOT NULL REFERENCES public.cache_upstream(id) ON DELETE CASCADE, \
        store_hash text NOT NULL, \
        narinfo text NULL, \
        checked_at timestamp NOT NULL, \
        PRIMARY KEY (upstream, store_hash))",
    "CREATE INDEX IF NOT EXISTS upstream_narinfo_checked_at \
     ON public.upstream_narinfo (checked_at)",
    "CREATE INDEX IF NOT EXISTS upstream_narinfo_store_hash \
     ON public.upstream_narinfo (store_hash)",
];

const DOWN_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "DROP TABLE IF EXISTS public.upstream_narinfo",
    "ALTER TABLE public.cache_upstream \
     DROP CONSTRAINT IF EXISTS cache_upstream_never_copy_to_cache_http_without_credential",
    "ALTER TABLE public.cache_upstream DROP COLUMN IF EXISTS never_copy_to_cache",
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
