/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = "
ALTER TABLE public.cached_path ALTER COLUMN file_hash DROP NOT NULL;
ALTER TABLE public.cached_path DROP CONSTRAINT IF EXISTS cached_path_file_hash_nar_hash_nar_size_not_null;
ALTER TABLE public.cached_path DROP CONSTRAINT IF EXISTS cached_path_nar_hash_nar_size_not_null;
ALTER TABLE public.cached_path ADD CONSTRAINT cached_path_nar_hash_nar_size_not_null
    CHECK (nar_hash IS NOT NULL AND nar_size IS NOT NULL);

CREATE TABLE IF NOT EXISTS public.nar_awaiting_store_path (
    cached_path_id uuid PRIMARY KEY REFERENCES public.cached_path (id) ON DELETE CASCADE,
    attempts integer NOT NULL DEFAULT 0,
    last_error text,
    next_attempt_at timestamptz DEFAULT now(),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS nar_awaiting_store_path_next_attempt_at_idx
    ON public.nar_awaiting_store_path (next_attempt_at)
    WHERE next_attempt_at IS NOT NULL;
";

const DOWN_SQL: &str = "
DROP TABLE IF EXISTS public.nar_awaiting_store_path;
";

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
