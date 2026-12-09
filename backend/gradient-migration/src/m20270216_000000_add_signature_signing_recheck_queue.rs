/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
CREATE TABLE IF NOT EXISTS public.cached_path_signature_signing_recheck (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    store_path_hash text,
    cached_path uuid,
    derivation uuid,
    CONSTRAINT "chk-cached_path_signature_signing_recheck-at_most_one_change" CHECK (num_nonnulls(store_path_hash, cached_path, derivation) <= 1)
);

CREATE INDEX IF NOT EXISTS "idx-cached_path_signature-pending_store_path_hash" ON public.cached_path_signature USING btree (store_path_hash) WHERE signature IS NULL;
DROP INDEX IF EXISTS public."idx-cached_path_signature-pending";

CREATE OR REPLACE FUNCTION public.queue_sign_sweep_recheck_all_unsigned_cached_path_signatures() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    INSERT INTO public.cached_path_signature_signing_recheck DEFAULT VALUES;
    RETURN NULL;
END $$;

CREATE OR REPLACE FUNCTION public.queue_cached_path_signature_signing_recheck_signature_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        INSERT INTO public.cached_path_signature_signing_recheck (store_path_hash)
        SELECT DISTINCT changed.store_path_hash
        FROM (VALUES (OLD.store_path_hash), (NEW.store_path_hash)) changed(store_path_hash);
    ELSE
        INSERT INTO public.cached_path_signature_signing_recheck (store_path_hash)
        SELECT DISTINCT store_path_hash FROM inserted_or_deleted_rows;
    END IF;
    RETURN NULL;
END $$;

CREATE OR REPLACE FUNCTION public.queue_cached_path_signature_signing_recheck_producer_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        INSERT INTO public.cached_path_signature_signing_recheck (cached_path)
        SELECT DISTINCT changed.cached_path
        FROM (VALUES (OLD.cached_path), (NEW.cached_path)) changed(cached_path);
    ELSE
        INSERT INTO public.cached_path_signature_signing_recheck (cached_path)
        SELECT DISTINCT cached_path FROM inserted_or_deleted_rows;
    END IF;
    RETURN NULL;
END $$;

CREATE OR REPLACE FUNCTION public.queue_cached_path_signature_signing_recheck_build_job_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        INSERT INTO public.cached_path_signature_signing_recheck (derivation)
        SELECT DISTINCT changed.derivation
        FROM (VALUES (OLD.derivation), (NEW.derivation)) changed(derivation);
    ELSE
        INSERT INTO public.cached_path_signature_signing_recheck (derivation)
        SELECT DISTINCT derivation FROM inserted_or_deleted_rows;
    END IF;
    RETURN NULL;
END $$;

CREATE OR REPLACE FUNCTION public.queue_cached_path_signature_signing_recheck_output_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        INSERT INTO public.cached_path_signature_signing_recheck (store_path_hash)
        SELECT DISTINCT changed.hash
        FROM (VALUES (OLD.hash), (NEW.hash)) changed(hash)
        WHERE changed.hash IS NOT NULL;
    ELSE
        INSERT INTO public.cached_path_signature_signing_recheck (store_path_hash)
        SELECT DISTINCT hash FROM inserted_or_deleted_rows WHERE hash IS NOT NULL;
    END IF;
    RETURN NULL;
END $$;

CREATE OR REPLACE TRIGGER enqueue_signable_change_after_insert AFTER INSERT ON public.cached_path_signature
    REFERENCING NEW TABLE AS inserted_or_deleted_rows FOR EACH STATEMENT
    EXECUTE FUNCTION public.queue_cached_path_signature_signing_recheck_signature_change();
CREATE OR REPLACE TRIGGER enqueue_signable_change_after_update
    AFTER UPDATE OF signature, previous_signing_key_signature, cached_path, cache ON public.cached_path_signature
    FOR EACH ROW WHEN (OLD.signature IS DISTINCT FROM NEW.signature
                       OR OLD.previous_signing_key_signature IS DISTINCT FROM NEW.previous_signing_key_signature
                       OR OLD.cached_path IS DISTINCT FROM NEW.cached_path
                       OR OLD.cache IS DISTINCT FROM NEW.cache)
    EXECUTE FUNCTION public.queue_cached_path_signature_signing_recheck_signature_change();

CREATE OR REPLACE TRIGGER enqueue_signable_change_after_insert AFTER INSERT ON public.store_path_content_producer
    REFERENCING NEW TABLE AS inserted_or_deleted_rows FOR EACH STATEMENT
    EXECUTE FUNCTION public.queue_cached_path_signature_signing_recheck_producer_change();
CREATE OR REPLACE TRIGGER enqueue_signable_change_after_update
    AFTER UPDATE OF cached_path, kind, worker_registration, team_worker, cache, uploading_member_project_id ON public.store_path_content_producer
    FOR EACH ROW WHEN (OLD.cached_path IS DISTINCT FROM NEW.cached_path
                       OR OLD.kind IS DISTINCT FROM NEW.kind
                       OR OLD.worker_registration IS DISTINCT FROM NEW.worker_registration
                       OR OLD.team_worker IS DISTINCT FROM NEW.team_worker
                       OR OLD.cache IS DISTINCT FROM NEW.cache
                       OR OLD.uploading_member_project_id IS DISTINCT FROM NEW.uploading_member_project_id)
    EXECUTE FUNCTION public.queue_cached_path_signature_signing_recheck_producer_change();

CREATE OR REPLACE TRIGGER enqueue_signable_change_after_insert AFTER INSERT ON public.build_job
    REFERENCING NEW TABLE AS inserted_or_deleted_rows FOR EACH STATEMENT
    EXECUTE FUNCTION public.queue_cached_path_signature_signing_recheck_build_job_change();
CREATE OR REPLACE TRIGGER enqueue_signable_change_after_delete AFTER DELETE ON public.build_job
    REFERENCING OLD TABLE AS inserted_or_deleted_rows FOR EACH STATEMENT
    EXECUTE FUNCTION public.queue_cached_path_signature_signing_recheck_build_job_change();
CREATE OR REPLACE TRIGGER enqueue_signable_change_after_update AFTER UPDATE OF derivation, evaluation ON public.build_job
    FOR EACH ROW WHEN (OLD.derivation IS DISTINCT FROM NEW.derivation OR OLD.evaluation IS DISTINCT FROM NEW.evaluation)
    EXECUTE FUNCTION public.queue_cached_path_signature_signing_recheck_build_job_change();

CREATE OR REPLACE TRIGGER enqueue_signable_change_after_insert AFTER INSERT ON public.derivation_output
    REFERENCING NEW TABLE AS inserted_or_deleted_rows FOR EACH STATEMENT
    EXECUTE FUNCTION public.queue_cached_path_signature_signing_recheck_output_change();
CREATE OR REPLACE TRIGGER enqueue_signable_change_after_delete AFTER DELETE ON public.derivation_output
    REFERENCING OLD TABLE AS inserted_or_deleted_rows FOR EACH STATEMENT
    EXECUTE FUNCTION public.queue_cached_path_signature_signing_recheck_output_change();
CREATE OR REPLACE TRIGGER enqueue_signable_change_after_update AFTER UPDATE OF hash, derivation ON public.derivation_output
    FOR EACH ROW WHEN (OLD.hash IS DISTINCT FROM NEW.hash OR OLD.derivation IS DISTINCT FROM NEW.derivation)
    EXECUTE FUNCTION public.queue_cached_path_signature_signing_recheck_output_change();

CREATE OR REPLACE TRIGGER enqueue_signable_change_after_update AFTER UPDATE OF private_key, active ON public.cache
    FOR EACH ROW WHEN (OLD.private_key IS DISTINCT FROM NEW.private_key OR OLD.active IS DISTINCT FROM NEW.active)
    EXECUTE FUNCTION public.queue_sign_sweep_recheck_all_unsigned_cached_path_signatures();
CREATE OR REPLACE TRIGGER enqueue_signable_change_after_change
    AFTER INSERT OR DELETE OR UPDATE OF project, cache, mode, sign_outputs ON public.project_cache
    FOR EACH ROW EXECUTE FUNCTION public.queue_sign_sweep_recheck_all_unsigned_cached_path_signatures();
CREATE OR REPLACE TRIGGER enqueue_signable_change_after_update AFTER UPDATE OF peer_id ON public.worker_registration
    FOR EACH ROW WHEN (OLD.peer_id IS DISTINCT FROM NEW.peer_id)
    EXECUTE FUNCTION public.queue_sign_sweep_recheck_all_unsigned_cached_path_signatures();
CREATE OR REPLACE TRIGGER enqueue_signable_change_after_update AFTER UPDATE OF team ON public.team_worker
    FOR EACH ROW WHEN (OLD.team IS DISTINCT FROM NEW.team)
    EXECUTE FUNCTION public.queue_sign_sweep_recheck_all_unsigned_cached_path_signatures();
CREATE OR REPLACE TRIGGER enqueue_signable_change_after_change
    AFTER INSERT OR UPDATE OF team, project, includes_workers ON public.team_project
    FOR EACH ROW EXECUTE FUNCTION public.queue_sign_sweep_recheck_all_unsigned_cached_path_signatures();
CREATE OR REPLACE TRIGGER enqueue_signable_change_after_update AFTER UPDATE OF name, project ON public.task
    FOR EACH ROW WHEN (OLD.name IS DISTINCT FROM NEW.name OR OLD.project IS DISTINCT FROM NEW.project)
    EXECUTE FUNCTION public.queue_sign_sweep_recheck_all_unsigned_cached_path_signatures();
CREATE OR REPLACE TRIGGER enqueue_signable_change_after_update AFTER UPDATE OF task ON public.evaluation
    FOR EACH ROW WHEN (OLD.task IS DISTINCT FROM NEW.task)
    EXECUTE FUNCTION public.queue_sign_sweep_recheck_all_unsigned_cached_path_signatures();

INSERT INTO public.cached_path_signature_signing_recheck DEFAULT VALUES;
"#;

const DROP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
DROP TRIGGER enqueue_signable_change_after_insert ON public.cached_path_signature;
DROP TRIGGER enqueue_signable_change_after_update ON public.cached_path_signature;
DROP TRIGGER enqueue_signable_change_after_insert ON public.store_path_content_producer;
DROP TRIGGER enqueue_signable_change_after_update ON public.store_path_content_producer;
DROP TRIGGER enqueue_signable_change_after_insert ON public.build_job;
DROP TRIGGER enqueue_signable_change_after_delete ON public.build_job;
DROP TRIGGER enqueue_signable_change_after_update ON public.build_job;
DROP TRIGGER enqueue_signable_change_after_insert ON public.derivation_output;
DROP TRIGGER enqueue_signable_change_after_delete ON public.derivation_output;
DROP TRIGGER enqueue_signable_change_after_update ON public.derivation_output;
DROP TRIGGER enqueue_signable_change_after_update ON public.cache;
DROP TRIGGER enqueue_signable_change_after_change ON public.project_cache;
DROP TRIGGER enqueue_signable_change_after_update ON public.worker_registration;
DROP TRIGGER enqueue_signable_change_after_update ON public.team_worker;
DROP TRIGGER enqueue_signable_change_after_change ON public.team_project;
DROP TRIGGER enqueue_signable_change_after_update ON public.task;
DROP TRIGGER enqueue_signable_change_after_update ON public.evaluation;
DROP FUNCTION public.queue_sign_sweep_recheck_all_unsigned_cached_path_signatures();
DROP FUNCTION public.queue_cached_path_signature_signing_recheck_signature_change();
DROP FUNCTION public.queue_cached_path_signature_signing_recheck_producer_change();
DROP FUNCTION public.queue_cached_path_signature_signing_recheck_build_job_change();
DROP FUNCTION public.queue_cached_path_signature_signing_recheck_output_change();
DROP TABLE public.cached_path_signature_signing_recheck;
DROP INDEX public."idx-cached_path_signature-pending_store_path_hash";
CREATE INDEX "idx-cached_path_signature-pending" ON public.cached_path_signature USING btree (id) WHERE signature IS NULL;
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
