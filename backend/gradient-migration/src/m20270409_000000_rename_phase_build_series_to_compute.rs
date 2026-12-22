/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

fn rename_series_sql(from: &str, to: &str) -> String {
    format!(
        "UPDATE public.metric_rollup SET metric = replace(metric, '{from}', '{to}') \
         WHERE metric LIKE '{from}%'"
    )
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(&rename_series_sql("phase.build.", "phase.compute."))
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(&rename_series_sql("phase.compute.", "phase.build."))
            .await?;
        Ok(())
    }
}
