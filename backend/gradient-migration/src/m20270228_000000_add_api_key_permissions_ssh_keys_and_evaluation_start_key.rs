/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "CREATE TABLE IF NOT EXISTS public.api_key_project_cache_permission (
        id uuid NOT NULL PRIMARY KEY,
        api uuid NOT NULL REFERENCES public.api(id) ON UPDATE CASCADE ON DELETE CASCADE,
        project uuid REFERENCES public.project(id) ON UPDATE CASCADE ON DELETE CASCADE,
        cache uuid REFERENCES public.cache(id) ON UPDATE CASCADE ON DELETE CASCADE,
        permission bigint NOT NULL,
        CONSTRAINT api_key_project_cache_permission_one_target CHECK ((project IS NULL) <> (cache IS NULL))
    )",
    "CREATE UNIQUE INDEX IF NOT EXISTS idx_api_key_project_cache_permission_api_project ON public.api_key_project_cache_permission (api, project) WHERE project IS NOT NULL",
    "CREATE UNIQUE INDEX IF NOT EXISTS idx_api_key_project_cache_permission_api_cache ON public.api_key_project_cache_permission (api, cache) WHERE cache IS NOT NULL",
    "CREATE INDEX IF NOT EXISTS idx_api_key_project_cache_permission_project ON public.api_key_project_cache_permission (project)",
    "CREATE INDEX IF NOT EXISTS idx_api_key_project_cache_permission_cache ON public.api_key_project_cache_permission (cache)",
    "DO $$
    BEGIN
        IF EXISTS (
            SELECT 1 FROM information_schema.columns
            WHERE table_schema = 'public' AND table_name = 'api' AND column_name = 'project'
        ) THEN
            INSERT INTO public.api_key_project_cache_permission (id, api, project, permission)
                SELECT gen_random_uuid(), id, project, permission FROM public.api WHERE project IS NOT NULL;
            INSERT INTO public.api_key_project_cache_permission (id, api, cache, permission)
                SELECT gen_random_uuid(), id, cache, cache_permission FROM public.api WHERE cache IS NOT NULL;
            UPDATE public.api SET permission = 0 WHERE project IS NOT NULL;
            UPDATE public.api SET permission = 0, cache_permission = 0 WHERE cache IS NOT NULL;
            ALTER TABLE public.api DROP COLUMN project, DROP COLUMN cache;
        END IF;
    END $$",
];

const DOWN_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "ALTER TABLE public.api
        ADD COLUMN project uuid REFERENCES public.project(id) ON UPDATE CASCADE ON DELETE SET NULL,
        ADD COLUMN cache uuid REFERENCES public.cache(id) ON UPDATE CASCADE ON DELETE CASCADE",
    "CREATE INDEX idx_api_project ON public.api USING btree (project)",
    "CREATE INDEX idx_api_cache ON public.api USING btree (cache)",
    "UPDATE public.api SET project = target.project, permission = target.permission
        FROM (SELECT DISTINCT ON (api) api, project, permission FROM public.api_key_project_cache_permission
              WHERE project IS NOT NULL ORDER BY api, permission DESC) target
        WHERE target.api = api.id",
    "UPDATE public.api SET cache = target.cache, cache_permission = target.permission
        FROM (SELECT DISTINCT ON (api) api, cache, permission FROM public.api_key_project_cache_permission
              WHERE cache IS NOT NULL ORDER BY api, permission DESC) target
        WHERE target.api = api.id AND api.project IS NULL",
    "DROP TABLE public.api_key_project_cache_permission",
];

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run_all(manager, UP_STATEMENTS).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run_all(manager, DOWN_STATEMENTS).await
    }
}

async fn run_all(manager: &SchemaManager<'_>, statements: &[&str]) -> Result<(), DbErr> {
    for statement in statements {
        manager
            .get_connection()
            .execute_unprepared(statement)
            .await?;
    }
    Ok(())
}
