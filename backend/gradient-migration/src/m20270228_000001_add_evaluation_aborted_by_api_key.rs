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
        db.execute_unprepared("SET LOCAL lock_timeout = '5s'")
            .await?;
        db.execute_unprepared(
            "ALTER TABLE public.evaluation ADD COLUMN IF NOT EXISTS aborted_by_api_key_id uuid REFERENCES public.api(id) ON UPDATE CASCADE ON DELETE SET NULL",
        )
        .await?;
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS idx_evaluation_aborted_by_api_key_id ON public.evaluation (aborted_by_api_key_id) WHERE aborted_by_api_key_id IS NOT NULL",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("SET LOCAL lock_timeout = '5s'")
            .await?;
        db.execute_unprepared(
            "ALTER TABLE public.evaluation DROP COLUMN IF EXISTS aborted_by_api_key_id",
        )
        .await?;
        Ok(())
    }
}
