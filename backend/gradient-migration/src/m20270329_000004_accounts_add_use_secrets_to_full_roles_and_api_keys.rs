/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const USE_SECRETS_BIT: i64 = 1 << 22;
const EVERY_EARLIER_PROJECT_PERMISSION: i64 = (1 << 22) - 1 - (0b111 << 15);

const TABLES: [(&str, &str); 3] = [
    ("role", "TRUE"),
    ("api", "TRUE"),
    ("api_key_project_cache_permission", "project IS NOT NULL"),
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("SET LOCAL lock_timeout = '5s'")
            .await?;
        for (table, filter) in TABLES {
            db.execute_unprepared(&format!(
                "UPDATE public.{table} SET permission = permission | {USE_SECRETS_BIT}::bigint \
                 WHERE {filter} AND permission & {EVERY_EARLIER_PROJECT_PERMISSION}::bigint \
                 = {EVERY_EARLIER_PROJECT_PERMISSION}::bigint"
            ))
            .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("SET LOCAL lock_timeout = '5s'")
            .await?;
        for (table, filter) in TABLES {
            db.execute_unprepared(&format!(
                "UPDATE public.{table} SET permission = permission & ~({USE_SECRETS_BIT}::bigint) \
                 WHERE {filter}"
            ))
            .await?;
        }
        Ok(())
    }
}
