/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = "ALTER TABLE public.dispatched_job \
         ADD COLUMN IF NOT EXISTS abort_requested_at timestamp without time zone; \
     ALTER TABLE public.worker_connection \
         ADD COLUMN IF NOT EXISTS recheck_access_at timestamp without time zone; \
     CREATE TABLE IF NOT EXISTS public.drained_worker ( \
         worker_id text PRIMARY KEY, \
         requested_at timestamp without time zone NOT NULL \
     );";

const DROP_SQL: &str = "DROP TABLE IF EXISTS public.drained_worker; \
     ALTER TABLE public.worker_connection DROP COLUMN IF EXISTS recheck_access_at; \
     ALTER TABLE public.dispatched_job DROP COLUMN IF EXISTS abort_requested_at;";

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
