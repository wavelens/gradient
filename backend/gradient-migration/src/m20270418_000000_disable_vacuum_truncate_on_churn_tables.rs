/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

/// Autovacuum shortens the file of an emptied table while it holds an exclusive lock on the table and it waits for the disk before it releases the lock. On a slow disk, statements on these tables then fail because they wait too long for the lock.
const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.derivation_build_pending_missing_runtime_deps_recheck SET (vacuum_truncate = false);
ALTER TABLE public.evaluation_shared_build_delta SET (vacuum_truncate = false);
ALTER TABLE public.nar_awaiting_store_path SET (vacuum_truncate = false);
ALTER TABLE public.store_path_pending_runtime_dependency_recheck SET (vacuum_truncate = false);
"#;

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.derivation_build_pending_missing_runtime_deps_recheck RESET (vacuum_truncate);
ALTER TABLE public.evaluation_shared_build_delta RESET (vacuum_truncate);
ALTER TABLE public.nar_awaiting_store_path RESET (vacuum_truncate);
ALTER TABLE public.store_path_pending_runtime_dependency_recheck RESET (vacuum_truncate);
"#;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP_SQL).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(DOWN_SQL)
            .await?;
        Ok(())
    }
}
