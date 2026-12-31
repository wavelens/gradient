/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
CREATE TABLE IF NOT EXISTS public.task_attribute_missed_failures (
    attribute_build_learning uuid NOT NULL,
    task uuid NOT NULL,
    skipped_failed_builds integer DEFAULT 0 NOT NULL,
    CONSTRAINT task_attribute_missed_failures_pkey PRIMARY KEY (attribute_build_learning, task),
    CONSTRAINT "fk-task_attribute_missed_failures-attribute_build_learning"
        FOREIGN KEY (attribute_build_learning)
        REFERENCES public.attribute_build_learning(id) ON DELETE CASCADE,
    CONSTRAINT "fk-task_attribute_missed_failures-task" FOREIGN KEY (task)
        REFERENCES public.task(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS "idx-task_attribute_missed_failures-task"
    ON public.task_attribute_missed_failures (task);
ALTER TABLE public.attribute_build_learning
    DROP COLUMN IF EXISTS skippable_target_failures;
"#;

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.attribute_build_learning
    ADD COLUMN IF NOT EXISTS skippable_target_failures integer DEFAULT 0 NOT NULL;
DROP TABLE IF EXISTS public.task_attribute_missed_failures;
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
