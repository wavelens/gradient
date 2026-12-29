/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
CREATE TABLE IF NOT EXISTS public.eval_task_cost (
    task uuid NOT NULL REFERENCES public.task(id) ON DELETE CASCADE,
    worker_count smallint NOT NULL,
    recent_eval_ms double precision[] NOT NULL DEFAULT '{}',
    evaluations_since_chosen integer NOT NULL DEFAULT 0,
    PRIMARY KEY (task, worker_count)
);
"#;

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
DROP TABLE IF EXISTS public.eval_task_cost;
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
