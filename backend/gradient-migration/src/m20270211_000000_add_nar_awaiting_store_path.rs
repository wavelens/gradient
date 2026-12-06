/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently::run;

const MAKE_FILE_HASH_NULLABLE_ADD_NAR_CHECK: &str = "
ALTER TABLE public.cached_path ALTER COLUMN file_hash DROP NOT NULL;
ALTER TABLE public.cached_path DROP CONSTRAINT IF EXISTS cached_path_file_hash_nar_hash_nar_size_not_null;
ALTER TABLE public.cached_path DROP CONSTRAINT IF EXISTS cached_path_nar_hash_nar_size_not_null;
ALTER TABLE public.cached_path ADD CONSTRAINT cached_path_nar_hash_nar_size_not_null
    CHECK (nar_hash IS NOT NULL AND nar_size IS NOT NULL) NOT VALID;
";

const VALIDATE_NAR_HASH_SIZE_NOT_NULL: &str =
    "ALTER TABLE public.cached_path VALIDATE CONSTRAINT cached_path_nar_hash_nar_size_not_null;";

const CREATE_NAR_AWAITING_STORE_PATH_SQL: &str = "
CREATE TABLE IF NOT EXISTS public.nar_awaiting_store_path (
    cached_path_id uuid PRIMARY KEY REFERENCES public.cached_path (id) ON DELETE CASCADE,
    attempts integer NOT NULL DEFAULT 0,
    last_error text,
    next_attempt_at timestamp without time zone DEFAULT (now() AT TIME ZONE 'UTC'),
    created_at timestamp without time zone NOT NULL DEFAULT (now() AT TIME ZONE 'UTC')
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
    fn use_transaction(&self) -> Option<bool> {
        Some(false)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run(
            manager,
            vec![
                MAKE_FILE_HASH_NULLABLE_ADD_NAR_CHECK.to_owned(),
                VALIDATE_NAR_HASH_SIZE_NOT_NULL.to_owned(),
                CREATE_NAR_AWAITING_STORE_PATH_SQL.to_owned(),
            ],
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(DOWN_SQL)
            .await?;
        Ok(())
    }
}
