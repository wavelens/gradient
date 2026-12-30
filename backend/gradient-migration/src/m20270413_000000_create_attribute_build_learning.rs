/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
CREATE TABLE IF NOT EXISTS public.attribute_build_learning (
    id uuid NOT NULL,
    project uuid NOT NULL,
    repository text NOT NULL,
    branch text NOT NULL,
    attribute text NOT NULL,
    created_at timestamp without time zone NOT NULL,
    last_evaluation_created_at timestamp without time zone,
    latest_is_failure boolean DEFAULT false NOT NULL,
    latest_build_commit_hash bytea,
    gradient_last_counted_at timestamp without time zone,
    skippable_target_failures integer DEFAULT 0 NOT NULL,
    CONSTRAINT attribute_build_learning_pkey PRIMARY KEY (id),
    CONSTRAINT "uq-attribute_build_learning-project-repository-branch-attribute"
        UNIQUE (project, repository, branch, attribute),
    CONSTRAINT "fk-attribute_build_learning-project" FOREIGN KEY (project)
        REFERENCES public.project(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS public.attribute_path_result (
    attribute_build_learning uuid NOT NULL,
    path text NOT NULL,
    rule smallint DEFAULT 0 NOT NULL,
    count_children_separately boolean DEFAULT false NOT NULL,
    successful_changes_since_failure integer DEFAULT 0 NOT NULL,
    path_build_break_count integer DEFAULT 0 NOT NULL,
    last_build_failure_time timestamp without time zone,
    CONSTRAINT attribute_path_result_pkey PRIMARY KEY (attribute_build_learning, path),
    CONSTRAINT "fk-attribute_path_result-attribute_build_learning" FOREIGN KEY (attribute_build_learning)
        REFERENCES public.attribute_build_learning(id) ON DELETE CASCADE
);
ALTER TABLE public.task
    ADD COLUMN IF NOT EXISTS may_skip_attributes text[] DEFAULT '{}'::text[] NOT NULL,
    ADD COLUMN IF NOT EXISTS auto_learn_skip_rules boolean DEFAULT true NOT NULL;
ALTER TABLE public.evaluation
    ADD COLUMN IF NOT EXISTS skipped_attributes text[] DEFAULT '{}'::text[] NOT NULL,
    ADD COLUMN IF NOT EXISTS pr_base_branch_name text,
    ADD COLUMN IF NOT EXISTS original_created_at timestamp without time zone;
"#;

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.evaluation
    DROP COLUMN IF EXISTS original_created_at,
    DROP COLUMN IF EXISTS pr_base_branch_name,
    DROP COLUMN IF EXISTS skipped_attributes;
ALTER TABLE public.task
    DROP COLUMN IF EXISTS auto_learn_skip_rules,
    DROP COLUMN IF EXISTS may_skip_attributes;
DROP TABLE IF EXISTS public.attribute_path_result;
DROP TABLE IF EXISTS public.attribute_build_learning;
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
