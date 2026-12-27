/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.worker_registration
    ADD COLUMN IF NOT EXISTS can_manage_workers boolean NOT NULL DEFAULT false,
    ADD COLUMN IF NOT EXISTS max_added_workers integer NOT NULL DEFAULT 50 CHECK (max_added_workers >= 0);
ALTER TABLE public.team_worker
    ADD COLUMN IF NOT EXISTS can_manage_workers boolean NOT NULL DEFAULT false,
    ADD COLUMN IF NOT EXISTS max_added_workers integer NOT NULL DEFAULT 50 CHECK (max_added_workers >= 0);
UPDATE public.worker_registration SET can_manage_workers = true WHERE gradient_ci;
UPDATE public.team_worker SET can_manage_workers = true WHERE gradient_ci;
ALTER TABLE public.worker_connection
    ADD COLUMN IF NOT EXISTS proxy_worker_id text,
    ADD COLUMN IF NOT EXISTS display_name text;
CREATE INDEX IF NOT EXISTS "idx-worker_connection-proxy_worker_id"
    ON public.worker_connection (proxy_worker_id)
    WHERE disconnected_at IS NULL AND proxy_worker_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS public.proxy_added_workers (
    worker_id text PRIMARY KEY,
    proxy_worker_id text NOT NULL,
    display_name text NOT NULL,
    sign_in_token_hash text,
    proxy_proof jsonb NOT NULL,
    added_at timestamp without time zone NOT NULL
);
CREATE INDEX IF NOT EXISTS "idx-proxy_added_workers-proxy_worker_id"
    ON public.proxy_added_workers (proxy_worker_id);
"#;

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
DROP TABLE IF EXISTS public.proxy_added_workers;
DROP INDEX IF EXISTS public."idx-worker_connection-proxy_worker_id";
UPDATE public.worker_connection SET reason = 0 WHERE reason = 3;
ALTER TABLE public.worker_connection
    DROP COLUMN IF EXISTS display_name,
    DROP COLUMN IF EXISTS proxy_worker_id;
ALTER TABLE public.team_worker
    DROP COLUMN IF EXISTS max_added_workers,
    DROP COLUMN IF EXISTS can_manage_workers;
ALTER TABLE public.worker_registration
    DROP COLUMN IF EXISTS max_added_workers,
    DROP COLUMN IF EXISTS can_manage_workers;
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
