/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::m20270303_000000_store_path_closure::RECOMPUTE_MISSING_RUNTIME_DEPS_SQL as PREVIOUS_RECOMPUTE_MISSING_RUNTIME_DEPS_SQL;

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

macro_rules! write_computed_paths_sql {
    () => {
        r#", settled AS (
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
"#
    };
}

pub const RECOMPUTE_MISSING_RUNTIME_DEPS_SQL: &str = concat!(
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
    compute_together boolean := false;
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
        INSERT INTO path_closure_completeness (hash) SELECT unnest(wave) ON CONFLICT (hash) DO NOTHING;
        PERFORM 1 FROM path_closure_completeness WHERE hash = ANY(wave) ORDER BY hash FOR NO KEY UPDATE;
        IF compute_together THEN
            WITH RECURSIVE member AS MATERIALIZED (
                SELECT c.hash, c.missing_references AS was_missing_references, c.is_missing AS was_missing,
                       "#,
    stored_path_sql!("c.hash"),
    r#" AS stored,
                       EXISTS (SELECT 1 FROM derivation_output po WHERE po.hash = c.hash) AS produced
                  FROM path_closure_completeness c WHERE c.hash = ANY(wave)
            ), member_reference AS MATERIALIZED (
                SELECT r.referrer, r.referenced, rm.hash IS NOT NULL AS is_member, coalesce(rc.is_missing, false) AS is_missing
                  FROM member m
                  JOIN store_path_reference r ON r.referrer = m.hash
                  LEFT JOIN member rm ON rm.hash = r.referenced
                  LEFT JOIN path_closure_completeness rc ON rc.hash = r.referenced
            ), missing(hash) AS (
                SELECT m.hash FROM member m
                 WHERE (m.produced AND NOT m.stored)
                    OR (m.stored AND EXISTS (SELECT 1 FROM member_reference mr
                                              WHERE mr.referrer = m.hash AND NOT mr.is_member AND mr.is_missing))
                UNION
                SELECT mr.referrer FROM missing x
                  JOIN member_reference mr ON mr.referenced = x.hash
                  JOIN member m ON m.hash = mr.referrer AND m.stored
            ), computed AS MATERIALIZED (
                SELECT m.hash, m.was_missing_references, m.was_missing, coalesce(n.missing_references, 0) AS missing_references,
                       m.stored, m.produced
                  FROM member m
                  LEFT JOIN (SELECT mr.referrer, count(*)::int AS missing_references
                               FROM member_reference mr LEFT JOIN missing x ON x.hash = mr.referenced
                              WHERE CASE WHEN mr.is_member THEN x.hash IS NOT NULL ELSE mr.is_missing END
                              GROUP BY mr.referrer) n ON n.referrer = m.hash
            )"#,
    write_computed_paths_sql!(),
    r#"        ELSE
            WITH computed AS MATERIALIZED (
                SELECT c.hash, c.missing_references AS was_missing_references, c.is_missing AS was_missing,
                       (SELECT count(*)::int FROM store_path_reference r
                          JOIN path_closure_completeness rc ON rc.hash = r.referenced AND rc.is_missing
                         WHERE r.referrer = c.hash) AS missing_references,
                       "#,
    stored_path_sql!("c.hash"),
    r#" AS stored,
                       EXISTS (SELECT 1 FROM derivation_output po WHERE po.hash = c.hash) AS produced
                  FROM path_closure_completeness c WHERE c.hash = ANY(wave)
            )"#,
    write_computed_paths_sql!(),
    r#"        END IF;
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
        EXIT WHEN compute_together;
        recomputed := recomputed || wave;
        all_flips := all_flips || flipped;
        IF EXISTS (SELECT 1 FROM unnest(all_flips) AS f(hash) GROUP BY f.hash HAVING count(*) > 2) THEN
            compute_together := true;
            wave := ARRAY(SELECT DISTINCT unnest(all_flips));
            CONTINUE;
        END IF;
        wave := ARRAY(SELECT DISTINCT r.referrer FROM store_path_reference r
                       WHERE r.referenced = ANY(flipped) ORDER BY r.referrer);
        CONTINUE WHEN cardinality(wave) > 0;
        WITH RECURSIVE waiting(hash) AS (
            SELECT c.hash FROM path_closure_completeness c
             WHERE c.hash = ANY(recomputed) AND c.is_missing AND "#,
    stored_path_sql!("c.hash"),
    r#"
               AND NOT EXISTS (SELECT 1 FROM store_path_reference r
                                 JOIN path_closure_completeness rc ON rc.hash = r.referenced AND rc.is_missing
                                WHERE r.referrer = c.hash AND NOT "#,
    stored_path_sql!("r.referenced"),
    r#")
            UNION
            SELECT r.referenced FROM waiting w
              JOIN store_path_reference r ON r.referrer = w.hash
              JOIN path_closure_completeness rc ON rc.hash = r.referenced AND rc.is_missing
             WHERE "#,
    stored_path_sql!("w.hash"),
    r#"
        ), waiting_reference AS MATERIALIZED (
            SELECT r.referrer, r.referenced FROM waiting w
              JOIN store_path_reference r ON r.referrer = w.hash
              JOIN waiting rw ON rw.hash = r.referenced
        ), missing(hash) AS (
            SELECT w.hash FROM waiting w WHERE NOT "#,
    stored_path_sql!("w.hash"),
    r#"
            UNION
            SELECT wr.referrer FROM missing x JOIN waiting_reference wr ON wr.referenced = x.hash
        )
        SELECT coalesce(array_agg(w.hash), '{}') INTO wave FROM waiting w
         WHERE NOT EXISTS (SELECT 1 FROM missing x WHERE x.hash = w.hash);
        compute_together := true;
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
