/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
CREATE TABLE IF NOT EXISTS public.derivation_text (
    derivation uuid PRIMARY KEY REFERENCES public.derivation(id) ON DELETE CASCADE,
    compressed_drv bytea STORAGE EXTERNAL NOT NULL
);
CREATE TABLE IF NOT EXISTS public.derivation_text_producer (
    derivation uuid NOT NULL REFERENCES public.derivation_text(derivation) ON DELETE CASCADE,
    worker_registration uuid,
    team_worker uuid,
    writable_cache_uuids uuid[] NOT NULL DEFAULT '{}',
    CONSTRAINT derivation_text_producer_unique
        UNIQUE NULLS NOT DISTINCT (derivation, worker_registration, team_worker)
);
"#;

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
DROP TABLE IF EXISTS public.derivation_text_producer;
DROP TABLE IF EXISTS public.derivation_text;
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
