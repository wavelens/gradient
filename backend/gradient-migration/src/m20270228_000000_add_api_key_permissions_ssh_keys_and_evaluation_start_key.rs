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
    "ALTER TABLE public.api
        ALTER COLUMN owned_by DROP NOT NULL,
        ADD COLUMN IF NOT EXISTS owned_by_project uuid REFERENCES public.project(id) ON UPDATE CASCADE ON DELETE CASCADE,
        ADD COLUMN IF NOT EXISTS cache_id uuid REFERENCES public.cache(id) ON UPDATE CASCADE ON DELETE CASCADE",
    "ALTER TABLE public.api DROP CONSTRAINT IF EXISTS api_one_owner",
    "ALTER TABLE public.api ADD CONSTRAINT api_one_owner CHECK (num_nonnulls(owned_by, owned_by_project, cache_id) = 1)",
    "CREATE UNIQUE INDEX IF NOT EXISTS idx_api_owned_by_project_name ON public.api (owned_by_project, name) WHERE owned_by_project IS NOT NULL",
    "CREATE UNIQUE INDEX IF NOT EXISTS idx_api_cache_id_name ON public.api (cache_id, name) WHERE cache_id IS NOT NULL",
    "ALTER TABLE public.evaluation ADD COLUMN IF NOT EXISTS started_by_api_key_id uuid REFERENCES public.api(id) ON UPDATE CASCADE ON DELETE SET NULL",
    "CREATE INDEX IF NOT EXISTS idx_evaluation_started_by_api_key_id ON public.evaluation (started_by_api_key_id) WHERE started_by_api_key_id IS NOT NULL",
    "CREATE TABLE IF NOT EXISTS public.project_ssh_key (
        id uuid NOT NULL PRIMARY KEY,
        project uuid NOT NULL REFERENCES public.project(id) ON UPDATE CASCADE ON DELETE CASCADE,
        name text NOT NULL,
        public_key text NOT NULL,
        fingerprint text NOT NULL UNIQUE,
        permission bigint NOT NULL,
        created_at timestamp without time zone NOT NULL,
        last_used_at timestamp without time zone
    )",
    "CREATE UNIQUE INDEX IF NOT EXISTS idx_project_ssh_key_project_name ON public.project_ssh_key (project, name)",
    "ALTER TABLE public.evaluation ADD COLUMN IF NOT EXISTS started_by_ssh_key_id uuid REFERENCES public.project_ssh_key(id) ON UPDATE CASCADE ON DELETE SET NULL",
    "CREATE INDEX IF NOT EXISTS idx_evaluation_started_by_ssh_key_id ON public.evaluation (started_by_ssh_key_id) WHERE started_by_ssh_key_id IS NOT NULL",
    "UPDATE public.role SET permission = permission | (1::bigint << 20) WHERE permission & (1::bigint << 9) <> 0",
];

const DOWN_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "UPDATE public.role SET permission = permission & ~(1::bigint << 20)",
    "ALTER TABLE public.evaluation DROP COLUMN started_by_api_key_id, DROP COLUMN started_by_ssh_key_id",
    "DROP TABLE public.project_ssh_key",
    "DELETE FROM public.api WHERE owned_by IS NULL",
    "ALTER TABLE public.api
        DROP CONSTRAINT api_one_owner,
        DROP COLUMN owned_by_project,
        DROP COLUMN cache_id,
        ALTER COLUMN owned_by SET NOT NULL",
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
