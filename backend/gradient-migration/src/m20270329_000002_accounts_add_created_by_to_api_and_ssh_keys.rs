/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const KEY_TABLES: [&str; 2] = ["api", "ssh_key"];

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("SET LOCAL lock_timeout = '5s'")
            .await?;
        for table in KEY_TABLES {
            db.execute_unprepared(&format!(
                "ALTER TABLE public.{table} ADD COLUMN IF NOT EXISTS created_by uuid \
                 CONSTRAINT \"fk-{table}-created_by\" REFERENCES public.\"user\"(id) \
                 ON DELETE SET NULL"
            ))
            .await?;
            db.execute_unprepared(&format!(
                "UPDATE public.{table} SET created_by = owned_by \
                 WHERE owned_by IS NOT NULL AND created_by IS NULL"
            ))
            .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in KEY_TABLES {
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    "ALTER TABLE public.{table} DROP COLUMN IF EXISTS created_by"
                ))
                .await?;
        }
        Ok(())
    }
}
