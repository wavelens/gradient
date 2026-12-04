/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = "CREATE TABLE IF NOT EXISTS public.evaluation_hold ( \
         evaluation uuid NOT NULL, \
         server_instance uuid NOT NULL, \
         created_at timestamp without time zone NOT NULL, \
         PRIMARY KEY (evaluation, server_instance) \
     ); \
     CREATE INDEX IF NOT EXISTS evaluation_hold_server_instance_idx \
         ON public.evaluation_hold (server_instance);";

const DROP_SQL: &str = "DROP TABLE IF EXISTS public.evaluation_hold;";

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
