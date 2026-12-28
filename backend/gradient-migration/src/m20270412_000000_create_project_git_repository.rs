/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
CREATE TABLE IF NOT EXISTS public.project_git_repository (
    id uuid NOT NULL,
    project uuid NOT NULL,
    repository text NOT NULL,
    git_host_connection uuid,
    github_app_has_no_access boolean DEFAULT false NOT NULL,
    managed boolean DEFAULT false NOT NULL,
    created_by uuid,
    created_at timestamp without time zone NOT NULL,
    latest_sync_id uuid,
    last_applied_commit_hash text,
    gradient_sync_finished_at timestamp without time zone,
    last_sync_error text,
    last_failed_commit_hash text,
    CONSTRAINT project_git_repository_pkey PRIMARY KEY (id),
    CONSTRAINT "uq-project_git_repository-project-repository" UNIQUE (project, repository),
    CONSTRAINT "fk-project_git_repository-project" FOREIGN KEY (project)
        REFERENCES public.project(id) ON DELETE CASCADE,
    CONSTRAINT "fk-project_git_repository-git_host_connection" FOREIGN KEY (git_host_connection)
        REFERENCES public.git_host_connection(id) ON DELETE SET NULL,
    CONSTRAINT "fk-project_git_repository-created_by" FOREIGN KEY (created_by)
        REFERENCES public."user"(id) ON DELETE SET NULL
);
CREATE INDEX IF NOT EXISTS "idx-project_git_repository-git_host_connection"
    ON public.project_git_repository USING btree (git_host_connection) WHERE (git_host_connection IS NOT NULL);
CREATE INDEX IF NOT EXISTS "idx-project_git_repository-created_by"
    ON public.project_git_repository USING btree (created_by) WHERE (created_by IS NOT NULL);
ALTER TABLE public.git_host_connection
    ADD COLUMN IF NOT EXISTS installation_suspended boolean DEFAULT false NOT NULL;
ALTER TABLE public.task ADD COLUMN IF NOT EXISTS source_repository uuid;
ALTER TABLE public.task DROP CONSTRAINT IF EXISTS "fk-task-source_repository";
ALTER TABLE public.task ADD CONSTRAINT "fk-task-source_repository" FOREIGN KEY (source_repository)
    REFERENCES public.project_git_repository(id) ON DELETE SET NULL;
CREATE INDEX IF NOT EXISTS "idx-task-source_repository"
    ON public.task USING btree (source_repository) WHERE (source_repository IS NOT NULL);
"#;

const DOWN_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.task DROP COLUMN IF EXISTS source_repository;
ALTER TABLE public.git_host_connection DROP COLUMN IF EXISTS installation_suspended;
DROP TABLE IF EXISTS public.project_git_repository;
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
