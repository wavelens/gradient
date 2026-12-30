/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const EDIT_TASK_BIT: i64 = 1 << 11;
const EDIT_PRODUCTS_BIT: i64 = 1 << 23;

const EDIT_PRODUCTS_PERMISSION_TABLES: [(&str, &str); 3] = [
    ("role", "TRUE"),
    ("api", "TRUE"),
    ("api_key_project_cache_permission", "project IS NOT NULL"),
];

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("SET LOCAL lock_timeout = '5s'")
            .await?;
        db.execute_unprepared(&format!(
            "UPDATE public.role SET permission = permission | {EDIT_PRODUCTS_BIT}::bigint \
             WHERE permission & {EDIT_TASK_BIT}::bigint <> 0"
        ))
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("SET LOCAL lock_timeout = '5s'")
            .await?;
        for (table, filter) in EDIT_PRODUCTS_PERMISSION_TABLES {
            db.execute_unprepared(&format!(
                "UPDATE public.{table} SET permission = permission & ~({EDIT_PRODUCTS_BIT}::bigint) \
                 WHERE {filter} AND permission & {EDIT_PRODUCTS_BIT}::bigint <> 0"
            ))
            .await?;
        }
        Ok(())
    }
}
