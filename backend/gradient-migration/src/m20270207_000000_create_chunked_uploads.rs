/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = "CREATE TABLE IF NOT EXISTS public.chunked_uploads ( \
         kind smallint NOT NULL, \
         owner uuid NOT NULL, \
         name text NOT NULL, \
         upload_try_id uuid NOT NULL, \
         received_bytes bigint NOT NULL, \
         chunk_ids uuid[] NOT NULL, \
         updated_at timestamp without time zone NOT NULL, \
         PRIMARY KEY (kind, owner, name) \
     );";

const DROP_SQL: &str = "DROP TABLE IF EXISTS public.chunked_uploads;";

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
