/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for statement in [
            "SET LOCAL lock_timeout = '5s'",
            "ALTER TABLE public.\"user\" \
             ADD COLUMN IF NOT EXISTS pending_email text, \
             ADD COLUMN IF NOT EXISTS password_reset_token_hash text, \
             ADD COLUMN IF NOT EXISTS password_reset_token_expires_at timestamp",
            "CREATE UNIQUE INDEX IF NOT EXISTS user_password_reset_token_hash_key \
             ON public.\"user\" (password_reset_token_hash) \
             WHERE password_reset_token_hash IS NOT NULL",
        ] {
            db.execute_unprepared(statement).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE public.\"user\" \
                 DROP COLUMN IF EXISTS pending_email, \
                 DROP COLUMN IF EXISTS password_reset_token_hash, \
                 DROP COLUMN IF EXISTS password_reset_token_expires_at",
            )
            .await?;
        Ok(())
    }
}
