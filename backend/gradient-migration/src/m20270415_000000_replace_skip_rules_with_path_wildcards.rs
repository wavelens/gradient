/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.task
    ADD COLUMN IF NOT EXISTS auto_learn_wildcards text[] DEFAULT '{}'::text[] NOT NULL;
UPDATE public.task SET skip_path_rules = (
    SELECT coalesce(jsonb_agg(
        CASE WHEN coalesce(rule -> 'attributes', '[]'::jsonb) = '[]'::jsonb
            THEN rule || jsonb_build_object('attributes', to_jsonb(may_skip_attributes))
            ELSE rule END ORDER BY position), '[]'::jsonb)
    FROM jsonb_array_elements(skip_path_rules) WITH ORDINALITY AS rules (rule, position)
    WHERE cardinality(may_skip_attributes) > 0
        OR (coalesce(rule -> 'attributes', '[]'::jsonb) <> '[]'::jsonb
            AND rule ->> 'rule' <> 'ignore_path_changes')
)
WHERE skip_path_rules <> '[]'::jsonb;
UPDATE public.task SET auto_learn_wildcards = may_skip_attributes
WHERE auto_learn_skip_rules AND cardinality(may_skip_attributes) > 0;
ALTER TABLE public.task DROP COLUMN may_skip_attributes, DROP COLUMN auto_learn_skip_rules;
"#;

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.task ADD COLUMN auto_learn_skip_rules boolean DEFAULT true NOT NULL;
ALTER TABLE public.task RENAME COLUMN auto_learn_wildcards TO may_skip_attributes;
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
