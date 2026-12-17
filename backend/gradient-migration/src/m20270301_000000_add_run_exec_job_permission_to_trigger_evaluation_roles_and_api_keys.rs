/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "UPDATE public.role SET permission = permission | (1::bigint << 21) WHERE permission & (1::bigint << 12) <> 0",
    "UPDATE public.api SET permission = permission | (1::bigint << 21) WHERE permission & (1::bigint << 12) <> 0",
    "UPDATE public.api_key_project_cache_permission SET permission = permission | (1::bigint << 21) WHERE project IS NOT NULL AND permission & (1::bigint << 12) <> 0",
];

const DOWN_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "UPDATE public.role SET permission = permission & ~(1::bigint << 21)",
    "UPDATE public.api SET permission = permission & ~(1::bigint << 21)",
    "UPDATE public.api_key_project_cache_permission SET permission = permission & ~(1::bigint << 21) WHERE project IS NOT NULL",
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for statement in UP_STATEMENTS {
            db.execute_unprepared(statement).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for statement in DOWN_STATEMENTS {
            db.execute_unprepared(statement).await?;
        }
        Ok(())
    }
}
