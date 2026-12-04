/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "ALTER TABLE public.cache_upstream \
     ADD COLUMN IF NOT EXISTS never_copy_to_cache boolean NOT NULL DEFAULT false",
    "ALTER TABLE public.cache_upstream \
     DROP CONSTRAINT IF EXISTS cache_upstream_never_copy_to_cache_http_without_credential",
    "ALTER TABLE public.cache_upstream \
     ADD CONSTRAINT cache_upstream_never_copy_to_cache_http_without_credential \
     CHECK (NOT never_copy_to_cache OR (kind = 2 AND encrypted_credential IS NULL))",
    "CREATE TABLE IF NOT EXISTS public.upstream_narinfo ( \
        upstream uuid NOT NULL REFERENCES public.cache_upstream(id) ON DELETE CASCADE, \
        store_hash text NOT NULL, \
        narinfo text NULL, \
        checked_at timestamp NOT NULL, \
        PRIMARY KEY (upstream, store_hash))",
    "CREATE INDEX IF NOT EXISTS upstream_narinfo_checked_at \
     ON public.upstream_narinfo (checked_at)",
    "CREATE INDEX IF NOT EXISTS upstream_narinfo_store_hash \
     ON public.upstream_narinfo (store_hash)",
    RIPPLE_MISSING_RUNTIME_DEPS_SQL,
];

pub const RIPPLE_MISSING_RUNTIME_DEPS_SQL: &str = r#"CREATE OR REPLACE FUNCTION public.ripple_missing_runtime_deps(frontier uuid[], down boolean) RETURNS SETOF uuid
    LANGUAGE plpgsql
    AS $$
DECLARE
    wave uuid[] := frontier;
    parents uuid[];
    counts int[];
BEGIN
    WHILE cardinality(wave) > 0 LOOP
        SELECT coalesce(array_agg(x.derivation ORDER BY x.derivation), '{}'),
               coalesce(array_agg(x.n ORDER BY x.derivation), '{}')
          INTO parents, counts
          FROM (SELECT e.derivation, count(*)::int AS n FROM derivation_dependency e
                 WHERE e.dependency = ANY(wave) AND e.kind IN (1, 2)
                 GROUP BY e.derivation) x;
        EXIT WHEN cardinality(parents) = 0;
        PERFORM pg_advisory_xact_lock(643, k)
           FROM (SELECT DISTINCT hashtext(a::text) AS k FROM unnest(parents) AS a ORDER BY k) keys;
        PERFORM 1 FROM derivation_build WHERE derivation = ANY(parents) ORDER BY derivation FOR NO KEY UPDATE;
        WITH moved AS (
            UPDATE derivation_build db
               SET missing_runtime_deps = db.missing_runtime_deps + CASE WHEN down THEN -c.n ELSE c.n END
              FROM unnest(parents, counts) AS c(derivation, n)
             WHERE db.derivation = c.derivation
            RETURNING db.derivation,
                      CASE WHEN down THEN (db.missing_runtime_deps = 0 AND (EXISTS (SELECT 1 FROM derivation_output o2 WHERE o2.derivation = db.derivation) AND NOT EXISTS (SELECT 1 FROM derivation_output o WHERE o.derivation = db.derivation AND o.name <> ALL(db.unneeded_outputs) AND (NOT EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = o.hash) AND NOT (o.external_url IS NOT NULL AND EXISTS (SELECT 1 FROM cache_upstream cu WHERE cu.id = o.verified_by_upstream AND cu.never_copy_to_cache AND cu.active))))))
                           ELSE (db.missing_runtime_deps = c.n AND coalesce((SELECT bool_and(NOT (NOT EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = o.hash) AND NOT (o.external_url IS NOT NULL AND EXISTS (SELECT 1 FROM cache_upstream cu WHERE cu.id = o.verified_by_upstream AND cu.never_copy_to_cache AND cu.active))) OR o.name = ANY(db.unneeded_outputs)) FROM derivation_output o WHERE o.derivation = db.derivation), false))
                      END AS flipped)
        SELECT coalesce(array_agg(derivation ORDER BY derivation), '{}') INTO wave FROM moved WHERE flipped;
        RETURN QUERY SELECT unnest(wave);
    END LOOP;
END $$;"#;

const DOWN_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "DROP TABLE IF EXISTS public.upstream_narinfo",
    "ALTER TABLE public.cache_upstream \
     DROP CONSTRAINT IF EXISTS cache_upstream_never_copy_to_cache_http_without_credential",
    "ALTER TABLE public.cache_upstream DROP COLUMN IF EXISTS never_copy_to_cache",
];

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run_all(manager, UP_STATEMENTS).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run_all(manager, DOWN_STATEMENTS).await?;
        let baseline_ripple = crate::find_function_statement(
            crate::BASELINE_MIGRATION_SQL,
            "ripple_missing_runtime_deps",
        )
        .expect("the ripple function in the baseline")
        .replacen("CREATE FUNCTION", "CREATE OR REPLACE FUNCTION", 1);
        run_all(manager, &[baseline_ripple.as_str()]).await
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
