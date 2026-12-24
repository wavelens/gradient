/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const CREATE_SQL: &str = "CREATE TABLE IF NOT EXISTS public.metric_aggregation_end_time ( \
         statement text PRIMARY KEY, \
         aggregated_before timestamp without time zone NOT NULL \
     ); \
     ALTER TABLE public.yearly_instance_recap_snapshot \
         ADD COLUMN IF NOT EXISTS calculation_version smallint NOT NULL DEFAULT 1;";

const DROP_SQL: &str = "ALTER TABLE public.yearly_instance_recap_snapshot \
         DROP COLUMN IF EXISTS calculation_version; \
     DROP TABLE IF EXISTS public.metric_aggregation_end_time;";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(CREATE_SQL)
            .await?;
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
