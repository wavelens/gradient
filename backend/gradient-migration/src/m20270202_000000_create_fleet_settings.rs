/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = "CREATE TABLE IF NOT EXISTS public.fleet_settings ( \
         id smallint PRIMARY KEY DEFAULT 1 CHECK (id = 1), \
         draining boolean NOT NULL DEFAULT false, \
         changed_at timestamp without time zone, \
         changed_by uuid \
     );";

const DROP_SQL: &str = "DROP TABLE IF EXISTS public.fleet_settings;";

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
