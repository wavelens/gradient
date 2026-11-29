/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const CREATE_OR_REPLACE_CLEAR_REFERENCE_CLOSURE_MARK_AND_INCREMENT_CACHE_DELETION_COUNT_FUNCTION_SQL: &str = r#"
CREATE OR REPLACE FUNCTION public.clear_reference_closure_mark_and_increment_cache_deletion_count() RETURNS trigger
    LANGUAGE plpgsql AS $$
DECLARE
    signature_ids_above_deleted_paths uuid[];
BEGIN
    INSERT INTO public.binary_cache_deleted_path_signature_count AS counted (cache, deleted_cached_path_signature_count)
    SELECT deleted.cache, 1
    FROM (SELECT DISTINCT deleted_cached_path_signature.cache FROM deleted_cached_path_signature) deleted
    WHERE EXISTS (SELECT 1 FROM public.cache WHERE cache.id = deleted.cache)
    ORDER BY deleted.cache
    ON CONFLICT (cache) DO UPDATE
        SET deleted_cached_path_signature_count = counted.deleted_cached_path_signature_count + 1;
    signature_ids_above_deleted_paths := ARRAY(
        WITH RECURSIVE store_path_hash_with_deleted_path_in_reference_closure(cache, hash, id) AS (
            SELECT DISTINCT deleted.cache, deleted.store_path_hash, NULL::uuid
            FROM deleted_cached_path_signature deleted
            WHERE EXISTS (SELECT 1 FROM public.cache WHERE cache.id = deleted.cache)
            UNION
            SELECT referrer_signature.cache, referrer_signature.store_path_hash, referrer_signature.id
            FROM store_path_hash_with_deleted_path_in_reference_closure below
            JOIN public.cached_path referrer
              ON public.cached_path_references_to_store_path_hashes(referrer."references") @> ARRAY[below.hash]
            CROSS JOIN LATERAL (
                SELECT signature.cache, signature.store_path_hash, signature.id
                FROM public.cached_path_signature signature
                WHERE signature.cache = below.cache AND signature.store_path_hash = referrer.hash
                OFFSET 0
            ) referrer_signature
        )
        SELECT above_deleted.id FROM store_path_hash_with_deleted_path_in_reference_closure above_deleted
        WHERE above_deleted.id IS NOT NULL
        LIMIT 20001);
    IF cardinality(signature_ids_above_deleted_paths) > 20000 THEN
        UPDATE public.cached_path_signature cleared
        SET reference_closure_established_at_cache_deletion_count = NULL
        WHERE cleared.cache IN (SELECT DISTINCT deleted.cache FROM deleted_cached_path_signature deleted)
          AND cleared.reference_closure_established_at_cache_deletion_count IS NOT NULL;
    ELSE
        UPDATE public.cached_path_signature cleared
        SET reference_closure_established_at_cache_deletion_count = NULL
        WHERE cleared.id = ANY(signature_ids_above_deleted_paths)
          AND cleared.reference_closure_established_at_cache_deletion_count IS NOT NULL;
    END IF;
    RETURN NULL;
END;
$$;
"#;

const DOWN_MIGRATION_RESTORE_PREVIOUS_TRIGGER_FUNCTION_SQL: &str = r#"
CREATE OR REPLACE FUNCTION public.clear_reference_closure_mark_and_increment_cache_deletion_count() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO public.binary_cache_deleted_path_signature_count AS counted (cache, deleted_cached_path_signature_count)
    SELECT deleted.cache, 1
    FROM (SELECT DISTINCT deleted_cached_path_signature.cache FROM deleted_cached_path_signature) deleted
    WHERE EXISTS (SELECT 1 FROM public.cache WHERE cache.id = deleted.cache)
    ORDER BY deleted.cache
    ON CONFLICT (cache) DO UPDATE
        SET deleted_cached_path_signature_count = counted.deleted_cached_path_signature_count + 1;
    UPDATE public.cached_path_signature cleared
    SET reference_closure_established_at_cache_deletion_count = NULL
    WHERE cleared.id = ANY(ARRAY(
        WITH RECURSIVE store_path_hash_with_deleted_path_in_reference_closure(cache, hash, id) AS (
            SELECT DISTINCT deleted.cache, deleted.store_path_hash, NULL::uuid
            FROM deleted_cached_path_signature deleted
            WHERE EXISTS (SELECT 1 FROM public.cache WHERE cache.id = deleted.cache)
            UNION
            SELECT referrer_signature.cache, referrer_signature.store_path_hash, referrer_signature.id
            FROM store_path_hash_with_deleted_path_in_reference_closure below
            JOIN public.cached_path referrer
              ON public.cached_path_references_to_store_path_hashes(referrer."references") @> ARRAY[below.hash]
            JOIN public.cached_path_signature referrer_signature
              ON referrer_signature.cache = below.cache AND referrer_signature.store_path_hash = referrer.hash
        )
        SELECT above_deleted.id FROM store_path_hash_with_deleted_path_in_reference_closure above_deleted
        WHERE above_deleted.id IS NOT NULL))
      AND cleared.reference_closure_established_at_cache_deletion_count IS NOT NULL;
    RETURN NULL;
END;
$$;
"#;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                CREATE_OR_REPLACE_CLEAR_REFERENCE_CLOSURE_MARK_AND_INCREMENT_CACHE_DELETION_COUNT_FUNCTION_SQL,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(DOWN_MIGRATION_RESTORE_PREVIOUS_TRIGGER_FUNCTION_SQL)
            .await?;
        Ok(())
    }
}
