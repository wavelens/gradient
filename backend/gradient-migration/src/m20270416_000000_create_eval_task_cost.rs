/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
CREATE TABLE IF NOT EXISTS public.eval_task_cost (
    task uuid PRIMARY KEY REFERENCES public.task(id) ON DELETE CASCADE,
    single_worker_mean_ms double precision NOT NULL,
    single_worker_measured_at timestamp without time zone NOT NULL,
    worker_count smallint,
    total_member_shard_span_ms double precision,
    split_measured_at timestamp without time zone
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
