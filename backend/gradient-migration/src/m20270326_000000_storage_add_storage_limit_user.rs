/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.cached_path
    ADD COLUMN IF NOT EXISTS storage_limit_user uuid REFERENCES public."user"(id) ON DELETE SET NULL;

UPDATE public.cached_path stored
SET storage_limit_user = upload.account
FROM (SELECT DISTINCT ON (producer.cached_path) producer.cached_path,
             coalesce(producer.uploaded_by_user, cache.created_by, project.created_by) AS account
      FROM public.store_path_content_producer producer
      LEFT JOIN public.cache cache ON cache.id = producer.cache
      LEFT JOIN public.project project ON project.id = producer.uploading_member_project_id
      WHERE producer.kind IN (1, 2)
      ORDER BY producer.cached_path, producer.created_at) upload
WHERE upload.cached_path = stored.id
  AND NOT EXISTS (SELECT 1 FROM public.store_path_content_producer worker
                  WHERE worker.cached_path = stored.id AND worker.kind = 0);

CREATE INDEX IF NOT EXISTS "idx-cached_path-storage_limit_user"
    ON public.cached_path (storage_limit_user) WHERE storage_limit_user IS NOT NULL;

CREATE OR REPLACE FUNCTION public.reassign_storage_limit_user() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    UPDATE public.cached_path stored
    SET storage_limit_user = remaining.account
    FROM (
        SELECT charged.id, coalesce(
            (SELECT coalesce(producer.uploaded_by_user, cache.created_by, project.created_by)
             FROM public.store_path_content_producer producer
             LEFT JOIN public.cache cache ON cache.id = producer.cache
             LEFT JOIN public.project project ON project.id = producer.uploading_member_project_id
             WHERE producer.cached_path = charged.id
               AND producer.kind IN (1, 2)
               AND EXISTS (
                   SELECT 1 FROM public.cached_path_signature kept
                   WHERE kept.cached_path = charged.id
                     AND (kept.cache = producer.cache
                          OR EXISTS (SELECT 1 FROM public.project_cache subscribed
                                     WHERE subscribed.project = producer.uploading_member_project_id
                                       AND subscribed.cache = kept.cache)))
             ORDER BY producer.created_at, producer.id
             LIMIT 1),
            (SELECT cache.created_by
             FROM public.cached_path_signature kept
             JOIN public.cache cache ON cache.id = kept.cache
             WHERE kept.cached_path = charged.id
               AND cache.created_by = charged.storage_limit_user
             LIMIT 1)) AS account
        FROM public.cached_path charged
        WHERE charged.id IN (SELECT cached_path FROM deleted_rows)
          AND charged.storage_limit_user IS NOT NULL
          AND EXISTS (SELECT 1 FROM public.cached_path_signature kept
                      WHERE kept.cached_path = charged.id)) remaining
    WHERE remaining.id = stored.id
      AND stored.storage_limit_user IS DISTINCT FROM remaining.account;
    RETURN NULL;
END $$;

DROP TRIGGER IF EXISTS reassign_storage_limit_user ON public.cached_path_signature;
CREATE TRIGGER reassign_storage_limit_user
    AFTER DELETE ON public.cached_path_signature
    REFERENCING OLD TABLE AS deleted_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.reassign_storage_limit_user();
"#;

const DROP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
DROP TRIGGER IF EXISTS reassign_storage_limit_user ON public.cached_path_signature;
DROP FUNCTION IF EXISTS public.reassign_storage_limit_user();
ALTER TABLE public.cached_path DROP COLUMN IF EXISTS storage_limit_user;
"#;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(ADD_SQL).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(DROP_SQL)
            .await?;
        Ok(())
    }
}
