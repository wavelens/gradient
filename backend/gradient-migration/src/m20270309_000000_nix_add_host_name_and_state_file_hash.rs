/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = "SET LOCAL lock_timeout = '5s'; \
     ALTER TABLE public.team_worker ADD COLUMN IF NOT EXISTS host_name character varying; \
     ALTER TABLE public.server_instance ADD COLUMN IF NOT EXISTS state_file_hash character varying;";

const DROP_SQL: &str = "SET LOCAL lock_timeout = '5s'; \
     ALTER TABLE public.server_instance DROP COLUMN IF EXISTS state_file_hash; \
     ALTER TABLE public.team_worker DROP COLUMN IF EXISTS host_name;";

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
