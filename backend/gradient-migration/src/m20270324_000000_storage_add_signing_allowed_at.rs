/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
DROP TRIGGER IF EXISTS enqueue_signable_change_after_insert ON public.cached_path_signature;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_update ON public.cached_path_signature;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_insert ON public.store_path_content_producer;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_update ON public.store_path_content_producer;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_insert ON public.build_job;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_delete ON public.build_job;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_update ON public.build_job;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_insert ON public.derivation_output;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_delete ON public.derivation_output;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_update ON public.derivation_output;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_update ON public.cache;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_change ON public.project_cache;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_update ON public.worker_registration;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_update ON public.team_worker;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_change ON public.team_project;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_update ON public.task;
DROP TRIGGER IF EXISTS enqueue_signable_change_after_update ON public.evaluation;
DROP FUNCTION IF EXISTS public.queue_sign_sweep_recheck_all_unsigned_cached_path_signatures();
DROP FUNCTION IF EXISTS public.queue_cached_path_signature_signing_recheck_signature_change();
DROP FUNCTION IF EXISTS public.queue_cached_path_signature_signing_recheck_producer_change();
DROP FUNCTION IF EXISTS public.queue_cached_path_signature_signing_recheck_build_job_change();
DROP FUNCTION IF EXISTS public.queue_cached_path_signature_signing_recheck_output_change();
DROP TABLE IF EXISTS public.cached_path_signature_signing_recheck;

CREATE TABLE IF NOT EXISTS public.removed_store_paths (
    cache uuid NOT NULL REFERENCES public.cache(id) ON DELETE CASCADE,
    store_path_hash text NOT NULL,
    removed_at timestamp without time zone DEFAULT (now() AT TIME ZONE 'UTC') NOT NULL,
    PRIMARY KEY (cache, store_path_hash)
);

-- The default fills every existing row without a table rewrite. Only unsigned rows are written again.
ALTER TABLE public.cached_path_signature
    ADD COLUMN IF NOT EXISTS signing_allowed_at timestamp without time zone DEFAULT (now() AT TIME ZONE 'UTC');
ALTER TABLE public.cached_path_signature ALTER COLUMN signing_allowed_at DROP DEFAULT;

UPDATE public.cached_path_signature unsigned
SET signing_allowed_at = NULL
WHERE unsigned.signature IS NULL
  AND unsigned.previous_signing_key_signature IS NULL
  AND NOT EXISTS (SELECT 1 FROM public.store_path_content_producer upload
                  WHERE upload.cached_path = unsigned.cached_path
                    AND upload.cache = unsigned.cache
                    AND upload.kind = 1
                    AND upload.upload_channel = 0
                    AND NOT EXISTS (SELECT 1 FROM public.store_path_content_producer member
                                    WHERE member.cached_path = upload.cached_path
                                      AND member.uploading_member_project_id IS NOT NULL));

CREATE INDEX IF NOT EXISTS "idx-cached_path_signature-allowed_unsigned"
    ON public.cached_path_signature USING btree (id)
    WHERE signature IS NULL AND signing_allowed_at IS NOT NULL;
DROP INDEX IF EXISTS public."idx-cached_path_signature-pending_store_path_hash";

UPDATE public.cached_path_signature marked
SET reference_closure_established_at_cache_deletion_count = NULL
WHERE marked.reference_closure_established_at_cache_deletion_count IS NOT NULL
  AND marked.cache IN (SELECT DISTINCT cache FROM public.cached_path_signature WHERE signing_allowed_at IS NULL);

UPDATE public.project_cache
SET unsigned_signature_backfill_requested_at = (now() AT TIME ZONE 'UTC')
WHERE sign_outputs
  AND cache IN (SELECT DISTINCT cache FROM public.cached_path_signature WHERE signing_allowed_at IS NULL);

ALTER TABLE public.cached_path_signature
    DROP CONSTRAINT IF EXISTS "chk-cached_path_signature-signature_needs_permission",
    ADD CONSTRAINT "chk-cached_path_signature-signature_needs_permission"
    CHECK (coalesce(signature, previous_signing_key_signature) IS NULL OR signing_allowed_at IS NOT NULL);
"#;

const DROP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.cached_path_signature DROP CONSTRAINT "chk-cached_path_signature-signature_needs_permission";
DROP INDEX public."idx-cached_path_signature-allowed_unsigned";
ALTER TABLE public.cached_path_signature DROP COLUMN signing_allowed_at;
DROP TABLE public.removed_store_paths;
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
        super::m20270216_000000_add_signature_signing_recheck_queue::Migration
            .up(manager)
            .await?;
        super::m20270225_000000_add_sign_outputs_to_task::Migration
            .up(manager)
            .await
    }
}
