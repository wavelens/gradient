/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const CREATED_BY_FOREIGN_KEYS: [(&str, &str); 6] = [
    ("cache", "fk-cache-created_by"),
    ("git_host_connection", "fk-git_host_connection-created_by"),
    ("project", "fk-project-created_by"),
    ("task", "fk-task-created_by"),
    ("task_action", "fk-task_action-created_by"),
    ("webhook", "webhook_created_by_fkey"),
];

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("SET LOCAL lock_timeout = '5s'")
            .await?;
        for (table, foreign_key) in CREATED_BY_FOREIGN_KEYS {
            db.execute_unprepared(&format!(
                "ALTER TABLE public.{table} ALTER COLUMN created_by DROP NOT NULL, \
                 DROP CONSTRAINT IF EXISTS \"{foreign_key}\", \
                 ADD CONSTRAINT \"{foreign_key}\" FOREIGN KEY (created_by) \
                 REFERENCES public.\"user\"(id) ON DELETE SET NULL"
            ))
            .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for (table, foreign_key) in CREATED_BY_FOREIGN_KEYS {
            db.execute_unprepared(&format!(
                "UPDATE public.{table} SET created_by = (SELECT id FROM public.\"user\" \
                 ORDER BY superuser DESC, created_at LIMIT 1) WHERE created_by IS NULL"
            ))
            .await?;
            db.execute_unprepared(&format!(
                "ALTER TABLE public.{table} ALTER COLUMN created_by SET NOT NULL, \
                 DROP CONSTRAINT IF EXISTS \"{foreign_key}\", \
                 ADD CONSTRAINT \"{foreign_key}\" FOREIGN KEY (created_by) \
                 REFERENCES public.\"user\"(id)"
            ))
            .await?;
        }
        Ok(())
    }
}
