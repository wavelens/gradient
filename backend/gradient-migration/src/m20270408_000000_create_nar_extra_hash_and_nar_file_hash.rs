/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
CREATE TABLE IF NOT EXISTS public.nar_extra_hash (
    cached_path uuid NOT NULL REFERENCES public.cached_path (id) ON DELETE CASCADE,
    algorithm smallint NOT NULL,
    digest text NOT NULL,
    PRIMARY KEY (cached_path, algorithm)
);
CREATE TABLE IF NOT EXISTS public.nar_file_hash (
    cached_path uuid NOT NULL REFERENCES public.cached_path (id) ON DELETE CASCADE,
    file_path text NOT NULL,
    algorithm smallint NOT NULL,
    digest text NOT NULL,
    PRIMARY KEY (cached_path, file_path, algorithm)
);
CREATE TABLE IF NOT EXISTS public.nar_file_hash_complete (
    cached_path uuid NOT NULL REFERENCES public.cached_path (id) ON DELETE CASCADE,
    algorithm smallint NOT NULL,
    PRIMARY KEY (cached_path, algorithm)
);
CREATE INDEX IF NOT EXISTS idx_evaluation_sbom_active ON public.evaluation (id)
    WHERE kind = 5 AND status = ANY (ARRAY[0, 1, 2, 3, 4, 8]);
"#;

const DROP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
DROP INDEX IF EXISTS public.idx_evaluation_sbom_active;
DROP TABLE IF EXISTS public.nar_file_hash_complete;
DROP TABLE IF EXISTS public.nar_file_hash;
DROP TABLE IF EXISTS public.nar_extra_hash;
"#;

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
