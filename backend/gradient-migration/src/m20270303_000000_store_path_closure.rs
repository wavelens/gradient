/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "CREATE TABLE IF NOT EXISTS public.store_path_reference ( \
        referrer text NOT NULL, \
        referenced text NOT NULL, \
        PRIMARY KEY (referrer, referenced), \
        CHECK (referrer <> referenced))",
    "CREATE INDEX IF NOT EXISTS \"idx-store_path_reference-referenced\" \
     ON public.store_path_reference (referenced) INCLUDE (referrer)",
    "CREATE TABLE IF NOT EXISTS public.path_closure_completeness ( \
        hash text PRIMARY KEY, \
        missing_references integer NOT NULL DEFAULT 0, \
        is_missing boolean NOT NULL DEFAULT false)",
    "DROP TRIGGER IF EXISTS queue_changed_builds_for_missing_runtime_deps_recheck_after_del \
     ON public.derivation_dependency",
    "DROP TRIGGER IF EXISTS queue_changed_builds_for_missing_runtime_deps_recheck_after_ins \
     ON public.derivation_dependency",
    "DROP TRIGGER IF EXISTS queue_changed_builds_for_missing_runtime_deps_recheck_after_upd \
     ON public.derivation_dependency",
    FILL_REFERENCES_FROM_STORED_REFERENCES_SQL,
    FILL_REFERENCES_FROM_RUNTIME_EDGES_OF_UNKNOWN_REFERRERS_SQL,
    INSERT_MISSING_PATH_CLOSURE_ROWS_SQL,
    RECOUNT_PATH_CLOSURE_COMPLETENESS_SQL,
    RECOUNT_MISSING_RUNTIME_DEPS_SQL,
    DROP_RUNTIME_EDGES_SQL,
    "DROP INDEX IF EXISTS public.\"idx-cached_path-references\"",
    "DROP INDEX IF EXISTS public.\"idx-derivation_output-references_list\"",
    ADJUST_UNRECORDED_INPUT_COUNTS_SQL,
    "DROP INDEX IF EXISTS public.\"idx-derivation_dependency-runtime\"",
    "DROP FUNCTION IF EXISTS public.ripple_missing_runtime_deps(uuid[], boolean)",
    RECOMPUTE_MISSING_RUNTIME_DEPS_SQL,
    QUEUE_REFERRER_DERIVATIONS_SQL,
    "DROP TRIGGER IF EXISTS queue_referrer_builds_missing_runtime_deps_recheck_after_ins \
     ON public.store_path_reference",
    "CREATE TRIGGER queue_referrer_builds_missing_runtime_deps_recheck_after_ins \
     AFTER INSERT ON public.store_path_reference \
     REFERENCING NEW TABLE AS inserted_or_deleted_rows FOR EACH STATEMENT \
     EXECUTE FUNCTION public.queue_referrer_derivations_for_missing_runtime_deps_recheck()",
    "DROP TRIGGER IF EXISTS queue_referrer_builds_missing_runtime_deps_recheck_after_del \
     ON public.store_path_reference",
    "CREATE TRIGGER queue_referrer_builds_missing_runtime_deps_recheck_after_del \
     AFTER DELETE ON public.store_path_reference \
     REFERENCING OLD TABLE AS inserted_or_deleted_rows FOR EACH STATEMENT \
     EXECUTE FUNCTION public.queue_referrer_derivations_for_missing_runtime_deps_recheck()",
    "CREATE TABLE IF NOT EXISTS public.derivation_runtime_dependency ( \
        derivation uuid NOT NULL, \
        dependency uuid NOT NULL, \
        PRIMARY KEY (derivation, dependency), \
        CONSTRAINT \"fk-derivation_runtime_dependency-derivation\" FOREIGN KEY (derivation) \
            REFERENCES public.derivation(id) ON DELETE CASCADE, \
        CONSTRAINT \"fk-derivation_runtime_dependency-dependency\" FOREIGN KEY (dependency) \
            REFERENCES public.derivation(id) ON DELETE CASCADE, \
        CHECK (derivation <> dependency))",
    FILL_DERIVATION_RUNTIME_DEPENDENCY_SQL,
    "CREATE INDEX IF NOT EXISTS \"idx-derivation_runtime_dependency-dependency\" \
     ON public.derivation_runtime_dependency (dependency) INCLUDE (derivation)",
    "CREATE TABLE IF NOT EXISTS public.store_path_pending_runtime_dependency_recheck ( \
        id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, \
        hash text NOT NULL)",
    INSERT_DERIVATION_PAIRS_OF_INSERTED_REFERENCES_SQL,
    REMOVE_UNSUPPORTED_DERIVATIONS_SQL,
    INSERT_DERIVATION_RUNTIME_DEPENDENCIES_SQL,
    UPDATE_DERIVATION_OUTPUT_REFERENCES_SQL,
    "DROP TRIGGER IF EXISTS store_path_reference_after_insert_add_runtime_dependency_pairs \
     ON public.store_path_reference",
    "CREATE TRIGGER store_path_reference_after_insert_add_runtime_dependency_pairs \
     AFTER INSERT ON public.store_path_reference \
     REFERENCING NEW TABLE AS inserted_references FOR EACH STATEMENT \
     EXECUTE FUNCTION public.store_path_reference_insert_derivation_pairs()",
    "DROP TRIGGER IF EXISTS remove_unsupported_derivations_after_delete \
     ON public.store_path_reference",
    "CREATE TRIGGER remove_unsupported_derivations_after_delete \
     AFTER DELETE ON public.store_path_reference \
     REFERENCING OLD TABLE AS deleted_references FOR EACH STATEMENT \
     EXECUTE FUNCTION public.remove_unsupported_derivations()",
    "DROP TRIGGER IF EXISTS derivation_output_add_runtime_dependency ON public.derivation_output",
    "CREATE TRIGGER derivation_output_add_runtime_dependency \
     AFTER INSERT ON public.derivation_output \
     REFERENCING NEW TABLE AS inserted_outputs FOR EACH STATEMENT \
     EXECUTE FUNCTION public.insert_derivation_runtime_dependencies()",
    "DROP TRIGGER IF EXISTS move_derivation_runtime_dependency_after_output_hash_update \
     ON public.derivation_output",
    "CREATE TRIGGER move_derivation_runtime_dependency_after_output_hash_update \
     AFTER UPDATE OF derivation, hash ON public.derivation_output FOR EACH ROW \
     WHEN (OLD.derivation IS DISTINCT FROM NEW.derivation OR OLD.hash IS DISTINCT FROM NEW.hash) \
     EXECUTE FUNCTION public.update_derivation_output_references()",
    "DELETE FROM public.derivation_build_pending_missing_runtime_deps_recheck",
];

const FILL_DERIVATION_RUNTIME_DEPENDENCY_SQL: &str = "INSERT INTO public.derivation_runtime_dependency (derivation, dependency) \
     SELECT ro.derivation, po.derivation FROM public.store_path_reference r \
     JOIN public.derivation_output ro ON ro.hash = r.referrer \
     JOIN public.derivation_output po ON po.hash = r.referenced \
     WHERE ro.derivation <> po.derivation \
     ON CONFLICT DO NOTHING";

const INSERT_DERIVATION_PAIRS_OF_INSERTED_REFERENCES_SQL: &str = r#"CREATE OR REPLACE FUNCTION public.store_path_reference_insert_derivation_pairs() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    INSERT INTO public.derivation_runtime_dependency (derivation, dependency)
    SELECT DISTINCT ro.derivation, po.derivation FROM inserted_references r
     CROSS JOIN LATERAL (SELECT o.derivation FROM public.derivation_output o
                          WHERE o.hash = r.referrer OFFSET 0) ro
     CROSS JOIN LATERAL (SELECT o.derivation FROM public.derivation_output o
                          WHERE o.hash = r.referenced OFFSET 0) po
     WHERE ro.derivation <> po.derivation
     ORDER BY 1, 2
    ON CONFLICT DO NOTHING;
    INSERT INTO public.store_path_pending_runtime_dependency_recheck (hash)
    SELECT DISTINCT referrer FROM inserted_references;
    RETURN NULL;
END $$;"#;

const REMOVE_UNSUPPORTED_DERIVATIONS_SQL: &str = r#"CREATE OR REPLACE FUNCTION public.remove_unsupported_derivations() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    DELETE FROM public.derivation_runtime_dependency e
     USING (SELECT DISTINCT ro.derivation, po.derivation AS dependency FROM deleted_references r
             CROSS JOIN LATERAL (SELECT o.derivation FROM public.derivation_output o
                                  WHERE o.hash = r.referrer OFFSET 0) ro
             CROSS JOIN LATERAL (SELECT o.derivation FROM public.derivation_output o
                                  WHERE o.hash = r.referenced OFFSET 0) po
             WHERE ro.derivation <> po.derivation) c
     WHERE e.derivation = c.derivation AND e.dependency = c.dependency
       AND NOT EXISTS (SELECT 1 FROM public.derivation_output ro
                         JOIN public.store_path_reference r ON r.referrer = ro.hash
                         JOIN public.derivation_output po ON po.hash = r.referenced
                        WHERE ro.derivation = c.derivation AND po.derivation = c.dependency);
    INSERT INTO public.store_path_pending_runtime_dependency_recheck (hash)
    SELECT DISTINCT referrer FROM deleted_references;
    RETURN NULL;
END $$;"#;

const INSERT_DERIVATION_RUNTIME_DEPENDENCIES_SQL: &str = r#"CREATE OR REPLACE FUNCTION public.insert_derivation_runtime_dependencies() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    INSERT INTO public.derivation_runtime_dependency (derivation, dependency)
    SELECT o.derivation, po.derivation FROM inserted_outputs o
     CROSS JOIN LATERAL (SELECT p.derivation FROM public.store_path_reference r
                           JOIN public.derivation_output p ON p.hash = r.referenced
                          WHERE r.referrer = o.hash OFFSET 0) po
     WHERE po.derivation <> o.derivation
    UNION
    SELECT ro.derivation, o.derivation FROM inserted_outputs o
     CROSS JOIN LATERAL (SELECT p.derivation FROM public.store_path_reference r
                           JOIN public.derivation_output p ON p.hash = r.referrer
                          WHERE r.referenced = o.hash OFFSET 0) ro
     WHERE ro.derivation <> o.derivation
     ORDER BY 1, 2
    ON CONFLICT DO NOTHING;
    INSERT INTO public.store_path_pending_runtime_dependency_recheck (hash)
    SELECT DISTINCT hash FROM inserted_outputs WHERE hash IS NOT NULL;
    RETURN NULL;
END $$;"#;

const UPDATE_DERIVATION_OUTPUT_REFERENCES_SQL: &str = r#"CREATE OR REPLACE FUNCTION public.update_derivation_output_references() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    DELETE FROM public.derivation_runtime_dependency e
     WHERE (e.derivation = OLD.derivation OR e.dependency = OLD.derivation)
       AND NOT EXISTS (SELECT 1 FROM public.derivation_output ro
                         JOIN public.store_path_reference r ON r.referrer = ro.hash
                         JOIN public.derivation_output po ON po.hash = r.referenced
                        WHERE ro.derivation = e.derivation AND po.derivation = e.dependency);
    INSERT INTO public.derivation_runtime_dependency (derivation, dependency)
    SELECT NEW.derivation, po.derivation FROM public.store_path_reference r
      JOIN public.derivation_output po ON po.hash = r.referenced
     WHERE r.referrer = NEW.hash AND po.derivation <> NEW.derivation
    UNION
    SELECT ro.derivation, NEW.derivation FROM public.store_path_reference r
      JOIN public.derivation_output ro ON ro.hash = r.referrer
     WHERE r.referenced = NEW.hash AND ro.derivation <> NEW.derivation
     ORDER BY 1, 2
    ON CONFLICT DO NOTHING;
    INSERT INTO public.store_path_pending_runtime_dependency_recheck (hash)
    SELECT h FROM (VALUES (OLD.hash), (NEW.hash)) AS changed(h) WHERE h IS NOT NULL;
    RETURN NULL;
END $$;"#;

pub const INSERT_MISSING_PATH_CLOSURE_ROWS_SQL: &str = "INSERT INTO public.path_closure_completeness (hash) \
     SELECT referrer FROM public.store_path_reference \
     UNION SELECT referenced FROM public.store_path_reference \
     UNION SELECT hash FROM public.derivation_output WHERE hash IS NOT NULL \
     ON CONFLICT (hash) DO NOTHING";

pub const FILL_REFERENCES_FROM_STORED_REFERENCES_SQL: &str = r#"INSERT INTO public.store_path_reference (referrer, referenced)
SELECT DISTINCT s.hash, x.hash
FROM (SELECT cp.hash, cp."references" AS refs FROM public.cached_path cp
      WHERE cp."references" IS NOT NULL
      UNION ALL
      SELECT o.hash, o.references_list FROM public.derivation_output o
      WHERE o.hash IS NOT NULL AND o.references_list IS NOT NULL) s
CROSS JOIN LATERAL (
    SELECT split_part(regexp_replace(t.token, '^/nix/store/', ''), '-', 1) AS hash
    FROM unnest(string_to_array(s.refs, ' ')) AS t(token)) x
WHERE x.hash ~ '^[0-9a-df-np-sv-z]{32}$' AND x.hash <> s.hash
ON CONFLICT DO NOTHING"#;

const FILL_REFERENCES_FROM_RUNTIME_EDGES_OF_UNKNOWN_REFERRERS_SQL: &str = r#"DO $$ BEGIN
IF EXISTS (SELECT 1 FROM information_schema.columns
           WHERE table_schema = 'public' AND table_name = 'derivation_dependency' AND column_name = 'kind') THEN
INSERT INTO public.store_path_reference (referrer, referenced)
SELECT DISTINCT ro.hash, po.hash
FROM public.derivation_dependency e
JOIN public.derivation_output ro ON ro.derivation = e.derivation AND ro.hash IS NOT NULL
JOIN public.derivation_output po ON po.derivation = e.dependency AND po.hash IS NOT NULL
WHERE e.kind IN (1, 2) AND ro.hash <> po.hash
  AND NOT EXISTS (SELECT 1 FROM public.cached_path cp
                  WHERE cp.hash = ro.hash AND cp."references" IS NOT NULL)
  AND NOT EXISTS (SELECT 1 FROM public.derivation_output known
                  WHERE known.hash = ro.hash AND known.references_list IS NOT NULL)
ON CONFLICT DO NOTHING;
END IF;
END $$"#;

const DROP_RUNTIME_EDGES_SQL: &str = r#"DO $$ BEGIN
IF EXISTS (SELECT 1 FROM information_schema.columns
           WHERE table_schema = 'public' AND table_name = 'derivation_dependency' AND column_name = 'kind') THEN
DELETE FROM public.derivation_dependency WHERE kind = 1;
ALTER TABLE public.derivation_dependency DROP COLUMN kind;
END IF;
END $$"#;

pub const RECOUNT_PATH_CLOSURE_COMPLETENESS_SQL: &str = r#"WITH RECURSIVE stored(hash) AS MATERIALIZED (
    SELECT cp.hash FROM public.cached_path cp
    UNION
    SELECT ho.hash FROM public.derivation_output ho
    JOIN public.cache_upstream cu ON cu.id = ho.verified_by_upstream
    WHERE ho.hash IS NOT NULL AND ho.external_url IS NOT NULL
      AND cu.never_copy_to_cache AND cu.active
), missing(hash) AS (
    SELECT o.hash FROM public.derivation_output o
    WHERE o.hash IS NOT NULL AND NOT EXISTS (SELECT 1 FROM stored s WHERE s.hash = o.hash)
    UNION
    SELECT r.referrer FROM missing m
    JOIN public.store_path_reference r ON r.referenced = m.hash
    WHERE EXISTS (SELECT 1 FROM stored s WHERE s.hash = r.referrer)
), counts AS (
    SELECT r.referrer AS hash, count(*)::int AS n
    FROM public.store_path_reference r JOIN missing m ON m.hash = r.referenced
    GROUP BY r.referrer
), computed AS (
    SELECT c.hash, coalesce(n.n, 0) AS n, m.hash IS NOT NULL AS is_missing
    FROM public.path_closure_completeness c LEFT JOIN counts n ON n.hash = c.hash
    LEFT JOIN missing m ON m.hash = c.hash
)
UPDATE public.path_closure_completeness c
   SET missing_references = x.n, is_missing = x.is_missing
  FROM computed x
 WHERE c.hash = x.hash AND (c.missing_references <> x.n OR c.is_missing <> x.is_missing)"#;

const RECOUNT_MISSING_RUNTIME_DEPS_SQL: &str = r#"UPDATE public.derivation_build db SET missing_runtime_deps = x.n
FROM (SELECT b.id,
             (SELECT count(*)::int FROM public.derivation_output o
              JOIN public.path_closure_completeness pc
                ON pc.hash = o.hash AND pc.missing_references > 0
              WHERE o.derivation = b.derivation AND o.name <> ALL(b.unneeded_outputs)) AS n
      FROM public.derivation_build b) x
WHERE db.id = x.id AND db.missing_runtime_deps <> x.n"#;

pub const ADJUST_UNRECORDED_INPUT_COUNTS_SQL: &str = r#"CREATE OR REPLACE FUNCTION public.adjust_unrecorded_input_counts(frontier uuid[], down boolean) RETURNS SETOF uuid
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
                 WHERE e.dependency = ANY(wave)
                 GROUP BY e.derivation) x;
        EXIT WHEN cardinality(parents) = 0;
        PERFORM 1 FROM derivation WHERE id = ANY(parents) ORDER BY id FOR NO KEY UPDATE;
        WITH moved AS (
            UPDATE derivation d
               SET unrecorded_input_closure_count = d.unrecorded_input_closure_count + CASE WHEN down THEN -c.n ELSE c.n END
              FROM unnest(parents, counts) AS c(id, n)
             WHERE d.id = c.id
            RETURNING d.id, (d.inputs_recorded AND d.unrecorded_input_closure_count = CASE WHEN down THEN 0 ELSE c.n END) AS flipped)
        SELECT coalesce(array_agg(id ORDER BY id), '{}') INTO wave FROM moved WHERE flipped;
        RETURN QUERY SELECT unnest(wave);
    END LOOP;
END $$;"#;

pub const RECOMPUTE_MISSING_RUNTIME_DEPS_SQL: &str = r#"CREATE OR REPLACE FUNCTION public.recompute_missing_runtime_deps(frontier text[]) RETURNS TABLE(derivation uuid, complete boolean)
    LANGUAGE plpgsql
    AS $$
#variable_conflict use_column
DECLARE
    wave text[] := ARRAY(SELECT DISTINCT h FROM unnest(frontier) AS h WHERE h IS NOT NULL ORDER BY h);
    flipped text[];
    crossed text[];
BEGIN
    WHILE cardinality(wave) > 0 LOOP
        PERFORM pg_advisory_xact_lock(643, k)
           FROM (SELECT DISTINCT hashtext(o.derivation::text) AS k FROM derivation_output o
                  WHERE o.hash = ANY(wave) ORDER BY k) keys;
        INSERT INTO path_closure_completeness (hash) SELECT unnest(wave) ON CONFLICT (hash) DO NOTHING;
        PERFORM 1 FROM path_closure_completeness WHERE hash = ANY(wave) ORDER BY hash FOR NO KEY UPDATE;
        WITH computed AS MATERIALIZED (
            SELECT c.hash, c.missing_references AS was_missing_references, c.is_missing AS was_missing,
                   (SELECT count(*)::int FROM store_path_reference r
                      JOIN path_closure_completeness rc ON rc.hash = r.referenced AND rc.is_missing
                     WHERE r.referrer = c.hash) AS missing_references,
                   (EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = c.hash)
                    OR EXISTS (SELECT 1 FROM derivation_output ho
                               JOIN cache_upstream cu ON cu.id = ho.verified_by_upstream
                               WHERE ho.hash = c.hash AND ho.external_url IS NOT NULL
                                 AND cu.never_copy_to_cache AND cu.active)) AS stored,
                   EXISTS (SELECT 1 FROM derivation_output po WHERE po.hash = c.hash) AS produced
              FROM path_closure_completeness c WHERE c.hash = ANY(wave)
        ), settled AS (
            SELECT x.*, (x.stored OR x.produced) AND NOT (x.stored AND x.missing_references = 0) AS is_missing
              FROM computed x
        ), moved AS (
            UPDATE path_closure_completeness c
               SET missing_references = s.missing_references, is_missing = s.is_missing
              FROM settled s
             WHERE c.hash = s.hash
               AND (c.missing_references <> s.missing_references OR c.is_missing <> s.is_missing)
            RETURNING c.hash, s.was_missing <> s.is_missing AS flipped,
                      (s.was_missing_references > 0) <> (s.missing_references > 0) AS crossed
        )
        SELECT coalesce(array_agg(m.hash ORDER BY m.hash) FILTER (WHERE m.flipped), '{}'),
               coalesce(array_agg(m.hash ORDER BY m.hash) FILTER (WHERE m.crossed), '{}')
          INTO flipped, crossed FROM moved m;
        IF cardinality(crossed) > 0 THEN
            PERFORM 1 FROM derivation_build b
             WHERE b.derivation IN (SELECT o.derivation FROM derivation_output o WHERE o.hash = ANY(crossed))
             ORDER BY b.derivation FOR NO KEY UPDATE;
            RETURN QUERY
            WITH counted AS (
                SELECT b.derivation,
                       (SELECT count(*)::int FROM derivation_output o
                          JOIN path_closure_completeness pc ON pc.hash = o.hash AND pc.missing_references > 0
                         WHERE o.derivation = b.derivation AND o.name <> ALL(b.unneeded_outputs)) AS n
                  FROM derivation_build b
                 WHERE b.derivation IN (SELECT o.derivation FROM derivation_output o WHERE o.hash = ANY(crossed))
            ), recounted AS (
                UPDATE derivation_build db SET missing_runtime_deps = c.n
                  FROM counted c
                 WHERE db.derivation = c.derivation AND db.missing_runtime_deps <> c.n
                RETURNING db.derivation, (old.missing_runtime_deps = 0) <> (db.missing_runtime_deps = 0) AS changed,
                          db.missing_runtime_deps = 0 AS counter_clear,
                          (EXISTS (SELECT 1 FROM derivation_output o2 WHERE o2.derivation = db.derivation) AND NOT EXISTS (SELECT 1 FROM derivation_output o WHERE o.derivation = db.derivation AND o.name <> ALL(db.unneeded_outputs) AND (NOT EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = o.hash) AND NOT EXISTS (SELECT 1 FROM cache_upstream cu WHERE cu.id = o.verified_by_upstream AND o.external_url IS NOT NULL AND cu.never_copy_to_cache AND cu.active)))) AS present
            )
            SELECT r.derivation, r.counter_clear FROM recounted r WHERE r.changed AND r.present;
        END IF;
        IF cardinality(flipped) > 0 THEN
            RETURN QUERY
            SELECT o.derivation, NULL::boolean FROM store_path_reference r
              JOIN derivation_output o ON o.hash = r.referrer
             WHERE r.referenced = ANY(flipped)
            UNION
            SELECT o.derivation, NULL::boolean FROM derivation_output o
              JOIN derivation_build b ON b.derivation = o.derivation
             WHERE o.hash = ANY(flipped) AND b.wanted
               AND EXISTS (SELECT 1 FROM store_path_reference r WHERE r.referenced = o.hash);
        END IF;
        wave := ARRAY(SELECT DISTINCT r.referrer FROM store_path_reference r
                       WHERE r.referenced = ANY(flipped) ORDER BY r.referrer);
    END LOOP;
END $$;"#;

const QUEUE_REFERRER_DERIVATIONS_SQL: &str = r#"CREATE OR REPLACE FUNCTION public.queue_referrer_derivations_for_missing_runtime_deps_recheck() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    INSERT INTO public.derivation_build_pending_missing_runtime_deps_recheck (derivation)
    SELECT DISTINCT o.derivation FROM (SELECT DISTINCT referrer FROM inserted_or_deleted_rows) r
     CROSS JOIN LATERAL (SELECT p.derivation FROM public.derivation_output p
                          WHERE p.hash = r.referrer OFFSET 0) o;
    RETURN NULL;
END $$;"#;

const DOWN_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "DROP TRIGGER IF EXISTS store_path_reference_after_insert_add_runtime_dependency_pairs \
     ON public.store_path_reference",
    "DROP TRIGGER IF EXISTS remove_unsupported_derivations_after_delete \
     ON public.store_path_reference",
    "DROP TRIGGER IF EXISTS derivation_output_add_runtime_dependency ON public.derivation_output",
    "DROP TRIGGER IF EXISTS move_derivation_runtime_dependency_after_output_hash_update \
     ON public.derivation_output",
    "DROP FUNCTION IF EXISTS public.store_path_reference_insert_derivation_pairs()",
    "DROP FUNCTION IF EXISTS public.remove_unsupported_derivations()",
    "DROP FUNCTION IF EXISTS public.insert_derivation_runtime_dependencies()",
    "DROP FUNCTION IF EXISTS public.update_derivation_output_references()",
    "DROP TABLE IF EXISTS public.derivation_runtime_dependency",
    "DROP TABLE IF EXISTS public.store_path_pending_runtime_dependency_recheck",
    "DROP TRIGGER IF EXISTS queue_referrer_builds_missing_runtime_deps_recheck_after_ins \
     ON public.store_path_reference",
    "DROP TRIGGER IF EXISTS queue_referrer_builds_missing_runtime_deps_recheck_after_del \
     ON public.store_path_reference",
    "DROP FUNCTION IF EXISTS public.queue_referrer_derivations_for_missing_runtime_deps_recheck()",
    "DROP FUNCTION IF EXISTS public.recompute_missing_runtime_deps(text[])",
    "ALTER TABLE public.derivation_dependency \
     ADD COLUMN IF NOT EXISTS kind smallint DEFAULT 0 NOT NULL",
    "CREATE INDEX IF NOT EXISTS \"idx-derivation_dependency-runtime\" \
     ON public.derivation_dependency USING btree (dependency) INCLUDE (derivation) \
     WHERE (kind = ANY (ARRAY[1, 2]))",
    r#"INSERT INTO public.derivation_dependency (derivation, dependency, kind)
SELECT DISTINCT ro.derivation, po.derivation, 1
FROM public.store_path_reference r
JOIN public.derivation_output ro ON ro.hash = r.referrer
JOIN public.derivation_output po ON po.hash = r.referenced
WHERE ro.derivation <> po.derivation
ON CONFLICT (derivation, dependency) DO UPDATE SET kind = 2
WHERE public.derivation_dependency.kind = 0"#,
    "CREATE INDEX IF NOT EXISTS \"idx-cached_path-references\" ON public.cached_path \
     USING gin (string_to_array(\"references\", ' '::text)) WITH (fastupdate=off)",
    "CREATE INDEX IF NOT EXISTS \"idx-derivation_output-references_list\" ON public.derivation_output \
     USING gin (string_to_array(references_list, ' '::text)) WITH (fastupdate=off)",
    "DROP TABLE IF EXISTS public.path_closure_completeness",
    "DROP TABLE IF EXISTS public.store_path_reference",
];

const DOWN_TRIGGERS: &[&str] = &[
    "queue_changed_builds_for_missing_runtime_deps_recheck_after_del",
    "queue_changed_builds_for_missing_runtime_deps_recheck_after_ins",
    "queue_changed_builds_for_missing_runtime_deps_recheck_after_upd",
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
        let ripple = crate::m20270123_000000_add_never_copy_to_cache_and_upstream_narinfo::RIPPLE_MISSING_RUNTIME_DEPS_SQL;
        let triggers: Vec<String> = DOWN_TRIGGERS
            .iter()
            .map(|name| {
                let marker = format!("CREATE TRIGGER {name} ");
                let on_dependency = crate::BASELINE_MIGRATION_SQL
                    .match_indices(marker.as_str())
                    .map(|(start, _)| &crate::BASELINE_MIGRATION_SQL[start..])
                    .find(|statement| {
                        statement[..statement.find(';').expect("the trigger end")]
                            .contains("ON public.derivation_dependency ")
                    })
                    .expect("the derivation_dependency trigger in the baseline");
                on_dependency[..=on_dependency.find(';').expect("the trigger end")].to_owned()
            })
            .collect();
        let mut statements = vec![
            ripple,
            crate::m20270302_000000_rename_derivation_input_names::ADJUST_UNRECORDED_INPUT_COUNTS_SQL,
        ];
        statements.extend(triggers.iter().map(String::as_str));
        run_all(manager, &statements).await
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
