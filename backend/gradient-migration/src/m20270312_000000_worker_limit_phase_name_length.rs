/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = "UPDATE public.exec_job_phase SET name = left(name, 32) \
     WHERE octet_length(name) > 128; \
     ALTER TABLE public.exec_job_phase DROP CONSTRAINT IF EXISTS exec_job_phase_name_length; \
     ALTER TABLE public.exec_job_phase \
     ADD CONSTRAINT exec_job_phase_name_length CHECK (octet_length(name) <= 128);";

const DROP_SQL: &str =
    "ALTER TABLE public.exec_job_phase DROP CONSTRAINT IF EXISTS exec_job_phase_name_length;";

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
