/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::m20270404_000000_graph_end_missing_runtime_deps_recount_on_reference_cycles::RECOMPUTE_MISSING_RUNTIME_DEPS_SQL as PREVIOUS_RECOMPUTE_MISSING_RUNTIME_DEPS_SQL;

macro_rules! stored_path_sql {
    ($hash:literal) => {
        concat!(
            "(EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = ",
            $hash,
            ") OR EXISTS (SELECT 1 FROM derivation_output ho \
               JOIN cache_upstream cu ON cu.id = ho.verified_by_upstream \
               WHERE ho.hash = ",
            $hash,
            " AND ho.external_url IS NOT NULL AND cu.never_copy_to_cache AND cu.active))"
        )
    };
}

macro_rules! walk_missing_paths_sql {
    ($to_referrers:literal) => {
        concat!(
            "WITH RECURSIVE reached(hash) AS (
                    SELECT unnest(start_paths)
                    UNION
                    SELECT n.hash FROM reached p
                     CROSS JOIN LATERAL (SELECT c.hash FROM (
                                             SELECT r.referrer AS hash FROM store_path_reference r
                                              WHERE ",
            $to_referrers,
            " AND r.referenced = p.hash
                                             UNION ALL
                                             SELECT r.referenced FROM store_path_reference r
                                              WHERE NOT ",
            $to_referrers,
            " AND r.referrer = p.hash) r
                                           JOIN path_closure_completeness c ON c.hash = r.hash AND c.is_missing
                                         OFFSET 0) n
                     WHERE ",
            stored_path_sql!("p.hash")
        )
    };
}

// New connections and ANALYZE runs force PostgreSQL to replan these statements. Planning can cost
// more time than execution for a small number of paths. So the function can skip each statement
// with no work.
//
// The lookups `(x IN (SELECT unnest(array))) IS TRUE` and the `OFFSET 0` subqueries stop PostgreSQL
// from rewriting them as joins. Such a join depends on a guess of the array size and took several
// seconds for 2,000 paths.
const RECOMPUTE_MISSING_RUNTIME_DEPS_SQL: &str = concat!(
    r#"CREATE OR REPLACE FUNCTION public.recompute_missing_runtime_deps(frontier text[]) RETURNS TABLE(derivation uuid, complete boolean)
    LANGUAGE plpgsql
    AS $$
#variable_conflict use_column
DECLARE
    wave text[] := ARRAY(SELECT DISTINCT h FROM unnest(frontier) AS h WHERE h IS NOT NULL ORDER BY h);
    recomputed text[] := '{}';
    all_flips text[] := '{}';
    flipped text[];
    crossed text[];
    referenced_flipped_paths text[];
    paths_referencing_changed_missing text[];
    stored_path_is_missing boolean := false;
    compute_together boolean := false;
    cycle_search_done boolean := false;
    start_paths text[];
    walk_path_limit integer;
    walk_to_referrers boolean;
    missing_and_reached_paths text[];
    cycle_path_hashes text[];
    unused_locked_row_count bigint;
BEGIN
    WHILE cardinality(wave) > 0 LOOP
        IF compute_together THEN
            wave := ARRAY(
                WITH RECURSIVE referring(hash) AS (
                    SELECT unnest(wave)
                    UNION
                    SELECT r.referrer FROM referring f JOIN store_path_reference r ON r.referenced = f.hash)
                SELECT hash FROM referring ORDER BY hash);
        END IF;
        PERFORM pg_advisory_xact_lock(643, k)
           FROM (SELECT DISTINCT hashtext(o.derivation::text) AS k FROM derivation_output o
                  WHERE o.hash = ANY(wave) ORDER BY k) keys;
        WITH locked_completeness_rows AS (
            INSERT INTO path_closure_completeness AS c (hash) SELECT unnest(wave)
            ON CONFLICT (hash) DO SELECT FOR NO KEY UPDATE RETURNING 1)
        SELECT count(*) INTO unused_locked_row_count FROM locked_completeness_rows;
        WITH RECURSIVE wave_path_counter_sources AS MATERIALIZED (
            SELECT c.hash, c.missing_references AS was_missing_references, c.is_missing AS was_missing,
                   s.stored, s.stored OR EXISTS (SELECT 1 FROM derivation_output po WHERE po.hash = c.hash) AS known
              FROM path_closure_completeness c
             CROSS JOIN LATERAL (SELECT
                   EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = c.hash)
                   OR EXISTS (SELECT 1 FROM derivation_output ho
                               JOIN cache_upstream cu ON cu.id = ho.verified_by_upstream
                              WHERE ho.hash = c.hash AND ho.external_url IS NOT NULL
                                AND cu.never_copy_to_cache AND cu.active) AS stored OFFSET 0) s
             WHERE c.hash = ANY(wave)
        ), array_references AS MATERIALIZED (
            SELECT m.hash AS referrer, m.stored, r.referenced, r.is_member
              FROM wave_path_counter_sources m
             CROSS JOIN LATERAL (SELECT sr.referenced, rc.is_missing,
                                        (sr.referenced IN (SELECT unnest(wave))) IS TRUE AS is_member
                                   FROM store_path_reference sr
                                   JOIN path_closure_completeness rc ON rc.hash = sr.referenced
                                  WHERE sr.referrer = m.hash OFFSET 0) r
             WHERE r.is_member OR r.is_missing
        ), missing(hash) AS (
            SELECT m.hash FROM wave_path_counter_sources m
             WHERE CASE WHEN m.stored THEN m.hash IN (SELECT mr.referrer FROM array_references mr WHERE NOT mr.is_member)
                        ELSE m.known END
            UNION
            SELECT mr.referrer FROM missing x
              JOIN array_references mr ON mr.referenced = x.hash AND mr.is_member AND mr.stored
        ), settled AS (
            SELECT m.hash, m.stored, m.was_missing_references, m.was_missing,
                   coalesce(n.missing_references, 0) AS missing_references, x.hash IS NOT NULL AS is_missing
              FROM wave_path_counter_sources m
              LEFT JOIN missing x ON x.hash = m.hash
              LEFT JOIN (SELECT mr.referrer, count(*)::int AS missing_references
                           FROM array_references mr LEFT JOIN missing mx ON mx.hash = mr.referenced
                          WHERE NOT mr.is_member OR mx.hash IS NOT NULL
                          GROUP BY mr.referrer) n ON n.referrer = m.hash
        ), moved AS (
            UPDATE path_closure_completeness c
               SET missing_references = s.missing_references, is_missing = s.is_missing
              FROM settled s
             WHERE c.hash = s.hash
               AND (c.missing_references <> s.missing_references OR c.is_missing <> s.is_missing)
            RETURNING c.hash, s.was_missing <> s.is_missing AS flipped,
                      (s.was_missing_references > 0) <> (s.missing_references > 0) AS crossed
        ), missing_flag_changed_paths AS MATERIALIZED (
            SELECT r.referrer, r.referenced FROM moved m
              JOIN store_path_reference r ON r.referenced = m.hash WHERE m.flipped
        )
        SELECT ARRAY(SELECT m.hash FROM moved m WHERE m.flipped),
               ARRAY(SELECT m.hash FROM moved m WHERE m.crossed),
               ARRAY(SELECT DISTINCT f.referenced FROM missing_flag_changed_paths f),
               ARRAY(SELECT DISTINCT f.referrer FROM missing_flag_changed_paths f ORDER BY f.referrer),
               stored_path_is_missing OR EXISTS (SELECT 1 FROM settled s WHERE s.stored AND s.is_missing)
          INTO flipped, crossed, referenced_flipped_paths, paths_referencing_changed_missing, stored_path_is_missing;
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
        IF cardinality(paths_referencing_changed_missing) > 0 THEN
            RETURN QUERY
            SELECT o.derivation, NULL::boolean FROM derivation_output o WHERE o.hash = ANY(paths_referencing_changed_missing)
            UNION
            SELECT o.derivation, NULL::boolean FROM derivation_output o
              JOIN derivation_build b ON b.derivation = o.derivation
             WHERE o.hash = ANY(referenced_flipped_paths) AND b.wanted;
        END IF;
        EXIT WHEN cycle_search_done;
        recomputed := recomputed || wave;
        IF cardinality(paths_referencing_changed_missing) > 0 THEN
            all_flips := all_flips || flipped;
            wave := ARRAY(SELECT unnest(paths_referencing_changed_missing) EXCEPT SELECT unnest(wave) ORDER BY 1);
            IF cardinality(wave) > 0 THEN
                IF EXISTS (SELECT 1 FROM unnest(all_flips) AS f(hash) GROUP BY f.hash HAVING count(*) > 2) THEN
                    compute_together := true;
                    wave := ARRAY(SELECT DISTINCT unnest(all_flips));
                END IF;
                CONTINUE;
            END IF;
        END IF;
        EXIT WHEN NOT stored_path_is_missing;
        start_paths := ARRAY(
            SELECT DISTINCT p.hash FROM unnest(recomputed) AS p(hash)
             WHERE (SELECT c.is_missing FROM path_closure_completeness c WHERE c.hash = p.hash)
               AND "#,
    stored_path_sql!("p.hash"),
    r#"
               AND EXISTS (SELECT 1 FROM (SELECT r.referrer FROM store_path_reference r
                                           WHERE r.referenced = p.hash OFFSET 0) r
                             JOIN path_closure_completeness c ON c.hash = r.referrer AND c.is_missing
                            WHERE "#,
    stored_path_sql!("r.referrer"),
    r#")
               AND NOT EXISTS (SELECT 1 FROM (SELECT r.referenced FROM store_path_reference r
                                               WHERE r.referrer = p.hash OFFSET 0) r
                                 JOIN path_closure_completeness c ON c.hash = r.referenced AND c.is_missing
                                WHERE NOT "#,
    stored_path_sql!("r.referenced"),
    r#"));
        EXIT WHEN cardinality(start_paths) = 0;
        walk_path_limit := 64 + 2 * cardinality(start_paths);
        FOREACH walk_to_referrers IN ARRAY ARRAY[true, false] LOOP
            missing_and_reached_paths := ARRAY(
                "#,
    walk_missing_paths_sql!("walk_to_referrers"),
    r#")
                SELECT hash FROM reached LIMIT CASE WHEN walk_to_referrers THEN walk_path_limit END);
            EXIT WHEN cardinality(missing_and_reached_paths) < walk_path_limit;
        END LOOP;
        cycle_path_hashes := ARRAY(
            "#,
    walk_missing_paths_sql!("(NOT walk_to_referrers)"),
    r#" AND (n.hash IN (SELECT unnest(missing_and_reached_paths))) IS TRUE)
            SELECT hash FROM reached);
        EXIT WHEN cardinality(cycle_path_hashes) < 2;
        wave := ARRAY(
            WITH RECURSIVE missing(hash) AS (
                SELECT p.hash FROM unnest(cycle_path_hashes) AS p(hash)
                 WHERE NOT "#,
    stored_path_sql!("p.hash"),
    r#" OR EXISTS (
                       SELECT 1 FROM (SELECT r.referenced FROM store_path_reference r
                                       WHERE r.referrer = p.hash OFFSET 0) r
                         JOIN path_closure_completeness c ON c.hash = r.referenced AND c.is_missing
                        WHERE (r.referenced IN (SELECT unnest(cycle_path_hashes))) IS NOT TRUE)
                UNION
                SELECT n.referrer FROM missing x
                 CROSS JOIN LATERAL (SELECT r.referrer FROM store_path_reference r
                                      WHERE r.referenced = x.hash OFFSET 0) n
                 WHERE (n.referrer IN (SELECT unnest(cycle_path_hashes))) IS TRUE)
            SELECT unnest(cycle_path_hashes) EXCEPT SELECT hash FROM missing);
        compute_together := true;
        cycle_search_done := true;
    END LOOP;
END $$;"#
);

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(RECOMPUTE_MISSING_RUNTIME_DEPS_SQL)
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(PREVIOUS_RECOMPUTE_MISSING_RUNTIME_DEPS_SQL)
            .await?;
        Ok(())
    }
}
