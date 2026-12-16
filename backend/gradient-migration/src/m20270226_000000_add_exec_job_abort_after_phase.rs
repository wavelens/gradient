/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = "ALTER TABLE public.exec_job_phase \
     ADD COLUMN IF NOT EXISTS finish_on_abort boolean NOT NULL DEFAULT false; \
     ALTER TABLE public.exec_job \
     ADD COLUMN IF NOT EXISTS abort_requested_at timestamp without time zone; \
     ALTER TABLE public.dispatched_job \
     ADD COLUMN IF NOT EXISTS stop_after_phase_requested_at timestamp without time zone;";

const DROP_SQL: &str = "ALTER TABLE public.dispatched_job DROP COLUMN IF EXISTS stop_after_phase_requested_at; \
     ALTER TABLE public.exec_job DROP COLUMN IF EXISTS abort_requested_at; \
     ALTER TABLE public.exec_job_phase DROP COLUMN IF EXISTS finish_on_abort;";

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
