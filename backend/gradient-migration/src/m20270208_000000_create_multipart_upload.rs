/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = "CREATE TABLE IF NOT EXISTS public.multipart_upload ( \
         temporary_nar_storage_key text PRIMARY KEY, \
         upload_id text NOT NULL, \
         worker_connection uuid, \
         lease_expires_at timestamp without time zone NOT NULL, \
         created_at timestamp without time zone NOT NULL \
     );";

const DROP_SQL: &str = "DROP TABLE IF EXISTS public.multipart_upload;";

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
