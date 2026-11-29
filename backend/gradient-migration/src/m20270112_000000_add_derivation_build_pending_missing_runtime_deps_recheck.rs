/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

// A trigger can add a shared build to the queue after a change to a row that the missing_runtime_deps
// counter on that shared build can read. The consistency check can then recheck only queued builds and
// their runtime dependent builds. Writes that skip the trigger (TRUNCATE, session_replication_role =
// replica, disabled triggers) don't enter the queue. The last statement can add every existing shared
// build to the queue once, so the first check after this migration can cover the whole table.
const UP: &str = r#"
SET LOCAL lock_timeout = '5s';
CREATE TABLE public.derivation_build_pending_missing_runtime_deps_recheck (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    derivation uuid NOT NULL
);
CREATE FUNCTION public.queue_changed_row_derivations_for_missing_runtime_deps_recheck() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO public.derivation_build_pending_missing_runtime_deps_recheck (derivation)
    SELECT DISTINCT derivation FROM inserted_or_deleted_rows;
    RETURN NULL;
END $$;
CREATE FUNCTION public.queue_old_and_new_row_derivations_for_missing_runtime_deps_recheck() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO public.derivation_build_pending_missing_runtime_deps_recheck (derivation)
    SELECT DISTINCT changed.derivation FROM (VALUES (OLD.derivation), (NEW.derivation)) changed(derivation);
    RETURN NULL;
END $$;
CREATE FUNCTION public.queue_derivations_matching_changed_cached_path_hashes_for_missing_runtime_deps_recheck() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO public.derivation_build_pending_missing_runtime_deps_recheck (derivation)
    SELECT DISTINCT o.derivation FROM public.derivation_output o
     WHERE o.hash IN (SELECT hash FROM inserted_or_deleted_rows);
    RETURN NULL;
END $$;
CREATE FUNCTION public.queue_derivations_matching_cached_path_hash_for_missing_runtime_deps_recheck() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO public.derivation_build_pending_missing_runtime_deps_recheck (derivation)
    SELECT DISTINCT o.derivation FROM public.derivation_output o WHERE o.hash IN (OLD.hash, NEW.hash);
    RETURN NULL;
END $$;
CREATE TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_insert
    AFTER INSERT ON public.derivation_build REFERENCING NEW TABLE AS inserted_or_deleted_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.queue_changed_row_derivations_for_missing_runtime_deps_recheck();
CREATE TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_delete
    AFTER DELETE ON public.derivation_build REFERENCING OLD TABLE AS inserted_or_deleted_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.queue_changed_row_derivations_for_missing_runtime_deps_recheck();
CREATE TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_update
    AFTER UPDATE OF derivation, missing_runtime_deps, unneeded_outputs ON public.derivation_build
    FOR EACH ROW WHEN (OLD.derivation IS DISTINCT FROM NEW.derivation
                       OR OLD.missing_runtime_deps IS DISTINCT FROM NEW.missing_runtime_deps
                       OR OLD.unneeded_outputs IS DISTINCT FROM NEW.unneeded_outputs)
    EXECUTE FUNCTION public.queue_old_and_new_row_derivations_for_missing_runtime_deps_recheck();
CREATE TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_insert
    AFTER INSERT ON public.derivation_output REFERENCING NEW TABLE AS inserted_or_deleted_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.queue_changed_row_derivations_for_missing_runtime_deps_recheck();
CREATE TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_delete
    AFTER DELETE ON public.derivation_output REFERENCING OLD TABLE AS inserted_or_deleted_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.queue_changed_row_derivations_for_missing_runtime_deps_recheck();
CREATE TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_update
    AFTER UPDATE OF derivation, name, hash ON public.derivation_output
    FOR EACH ROW WHEN (OLD.derivation IS DISTINCT FROM NEW.derivation
                       OR OLD.name IS DISTINCT FROM NEW.name
                       OR OLD.hash IS DISTINCT FROM NEW.hash)
    EXECUTE FUNCTION public.queue_old_and_new_row_derivations_for_missing_runtime_deps_recheck();
CREATE TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_insert
    AFTER INSERT ON public.derivation_dependency REFERENCING NEW TABLE AS inserted_or_deleted_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.queue_changed_row_derivations_for_missing_runtime_deps_recheck();
CREATE TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_delete
    AFTER DELETE ON public.derivation_dependency REFERENCING OLD TABLE AS inserted_or_deleted_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.queue_changed_row_derivations_for_missing_runtime_deps_recheck();
CREATE TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_update
    AFTER UPDATE OF derivation, dependency, kind ON public.derivation_dependency
    FOR EACH ROW WHEN (OLD.derivation IS DISTINCT FROM NEW.derivation
                       OR OLD.dependency IS DISTINCT FROM NEW.dependency
                       OR OLD.kind IS DISTINCT FROM NEW.kind)
    EXECUTE FUNCTION public.queue_old_and_new_row_derivations_for_missing_runtime_deps_recheck();
CREATE TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_insert
    AFTER INSERT ON public.cached_path REFERENCING NEW TABLE AS inserted_or_deleted_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.queue_derivations_matching_changed_cached_path_hashes_for_missing_runtime_deps_recheck();
CREATE TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_delete
    AFTER DELETE ON public.cached_path REFERENCING OLD TABLE AS inserted_or_deleted_rows
    FOR EACH STATEMENT EXECUTE FUNCTION public.queue_derivations_matching_changed_cached_path_hashes_for_missing_runtime_deps_recheck();
CREATE TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_update
    AFTER UPDATE OF hash ON public.cached_path
    FOR EACH ROW WHEN (OLD.hash IS DISTINCT FROM NEW.hash)
    EXECUTE FUNCTION public.queue_derivations_matching_cached_path_hash_for_missing_runtime_deps_recheck();
INSERT INTO public.derivation_build_pending_missing_runtime_deps_recheck (derivation)
SELECT derivation FROM public.derivation_build;
"#;

const DOWN: &str = r#"
SET LOCAL lock_timeout = '5s';
DROP TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_insert ON public.cached_path;
DROP TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_delete ON public.cached_path;
DROP TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_update ON public.cached_path;
DROP TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_insert ON public.derivation_dependency;
DROP TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_delete ON public.derivation_dependency;
DROP TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_update ON public.derivation_dependency;
DROP TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_insert ON public.derivation_output;
DROP TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_delete ON public.derivation_output;
DROP TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_update ON public.derivation_output;
DROP TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_insert ON public.derivation_build;
DROP TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_delete ON public.derivation_build;
DROP TRIGGER queue_changed_builds_for_missing_runtime_deps_recheck_after_update ON public.derivation_build;
DROP FUNCTION public.queue_derivations_matching_cached_path_hash_for_missing_runtime_deps_recheck();
DROP FUNCTION public.queue_derivations_matching_changed_cached_path_hashes_for_missing_runtime_deps_recheck();
DROP FUNCTION public.queue_old_and_new_row_derivations_for_missing_runtime_deps_recheck();
DROP FUNCTION public.queue_changed_row_derivations_for_missing_runtime_deps_recheck();
DROP TABLE public.derivation_build_pending_missing_runtime_deps_recheck;
"#;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN).await?;
        Ok(())
    }
}
