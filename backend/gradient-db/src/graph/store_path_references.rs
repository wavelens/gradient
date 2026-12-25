/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build::BuildStatus;
use gradient_types::DerivationId;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, TransactionTrait};

use crate::graph::can_start::ids;

pub fn hash_of_token(token: &str) -> Option<String> {
    let path = gradient_types::StorePath::parse_stored(token).ok()?;
    gradient_util::nix_hash::is_nix32_hash(path.hash()).then(|| path.hash().to_owned())
}

pub fn pick_derivation_for_output_hash(hash: &str) -> String {
    format!(
        "SELECT picked_output.derivation FROM derivation_output picked_output \
         JOIN derivation picked_derivation ON picked_derivation.id = picked_output.derivation \
         LEFT JOIN derivation_build picked_build ON picked_build.derivation = picked_output.derivation \
         WHERE picked_output.hash = {hash} \
         ORDER BY coalesce(picked_build.fetchable AND {held}, false) DESC, \
                  coalesce(picked_build.cache_available AND {held}, false) DESC, \
                  (picked_derivation.inputs_recorded AND coalesce(picked_build.status NOT IN ({failed}), true)) DESC, \
                  coalesce({held}, true) DESC, picked_output.derivation \
         LIMIT 1",
        failed = crate::sql::status::build_in(&BuildStatus::TERMINAL_FAILURE),
        held = "picked_output.name <> ALL(picked_build.unneeded_outputs)",
    )
}

pub fn select_runtime_needed_derivations(referrer: &str) -> String {
    format!(
        "SELECT picked.derivation AS dependency FROM derivation_output needing_output \
         JOIN derivation_build needing_build ON needing_build.derivation = needing_output.derivation \
           AND needing_build.missing_runtime_deps > 0 \
         JOIN store_path_reference needing_reference ON needing_reference.referrer = needing_output.hash \
         JOIN path_closure_completeness needed_path ON needed_path.hash = needing_reference.referenced AND needed_path.is_missing \
         CROSS JOIN LATERAL ({pick}) picked \
         WHERE needing_output.derivation = {referrer} AND needing_output.name <> ALL(needing_build.unneeded_outputs) \
           AND picked.derivation <> {referrer}",
        pick = pick_derivation_for_output_hash("needing_reference.referenced"),
    )
}

pub fn exact_derivation_references() -> &'static str {
    "SELECT ro.derivation AS derivation, po.derivation AS dependency FROM derivation_output ro \
     JOIN store_path_reference r ON r.referrer = ro.hash \
     JOIN derivation_output po ON po.hash = r.referenced \
     WHERE po.derivation <> ro.derivation"
}

pub fn derivation_references() -> &'static str {
    "SELECT derivation, dependency FROM derivation_runtime_dependency"
}

pub fn select_referencing_derivations(dependency: &str) -> String {
    format!(
        "SELECT referencing.derivation FROM derivation_runtime_dependency referencing \
         WHERE referencing.dependency = {dependency}"
    )
}

crate::sql! {
    /// A reference can close a cycle when derivations that produce the referenced path have a direct build edge to the producer of the referrer.
    /// Real Nix references never form such a cycle. The insert does not write such a reference.
    INSERT_REFERENCES_FROM_ARRAYS = "WITH inserted AS (INSERT INTO store_path_reference (referrer, referenced) \
         SELECT DISTINCT r.referrer, r.referenced \
         FROM unnest($1::text[], $2::text[]) AS r(referrer, referenced) \
         WHERE r.referrer <> r.referenced \
           AND NOT EXISTS (SELECT 1 FROM derivation_output referenced_producer \
                           JOIN derivation_dependency back ON back.derivation = referenced_producer.derivation \
                           JOIN derivation_output referrer_producer \
                             ON referrer_producer.derivation = back.dependency AND referrer_producer.hash = r.referrer \
                           WHERE referenced_producer.hash = r.referenced) \
         ORDER BY 1, 2 \
         ON CONFLICT DO NOTHING \
         RETURNING referenced), \
         inserted_reference_path_hashes AS MATERIALIZED (SELECT DISTINCT referenced AS hash FROM inserted), \
         created AS (INSERT INTO path_closure_completeness (hash) \
                     SELECT hash FROM inserted_reference_path_hashes ORDER BY hash ON CONFLICT (hash) DO NOTHING) \
         SELECT hash FROM inserted_reference_path_hashes ORDER BY hash",
        params = [CachedPathHashes(64), CachedPathHashes(64)];

    /// Two transactions can deadlock on these share locks. One transaction can insert a reference to path B, then settle path C.
    /// The other can insert a reference to path C, then settle path B. The deadlock causes Postgres to abort one of them with 40P01.
    /// The graph writer and never-copy upstream output writes retry that.
    LOCK_PATH_CLOSURE_COMPLETENESS_ROWS = "SELECT hash FROM path_closure_completeness \
         WHERE hash = ANY($1::text[]) ORDER BY hash FOR SHARE",
        params = [CachedPathHashes(64)];

    SELECT_DERIVATIONS_REFERENCING_HASHES = "WITH requested_hash_references AS MATERIALIZED ( \
             SELECT referrer, referenced FROM store_path_reference WHERE referenced = ANY($1::text[])), \
         referrer_derivation_outputs AS MATERIALIZED ( \
             SELECT derivation, hash FROM derivation_output \
             WHERE hash = ANY(ARRAY(SELECT referrer FROM requested_hash_references))), \
         requested_derivation_outputs AS MATERIALIZED ( \
             SELECT derivation, hash FROM derivation_output WHERE hash = ANY($1::text[])) \
         SELECT DISTINCT ro.derivation FROM requested_hash_references r \
         JOIN referrer_derivation_outputs ro ON ro.hash = r.referrer \
         WHERE NOT EXISTS (SELECT 1 FROM requested_derivation_outputs self \
                           WHERE self.derivation = ro.derivation AND self.hash = r.referenced) \
         ORDER BY ro.derivation",
        params = [CachedPathHashes(64)];

    DELETE_UNOWNED_REFERRER_REFERENCES = "DELETE FROM store_path_reference r \
         WHERE r.referrer IN (SELECT h.hash FROM unnest($1::text[]) h(hash) \
           WHERE NOT EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = h.hash) \
             AND NOT EXISTS (SELECT 1 FROM derivation_output o WHERE o.hash = h.hash)) \
         RETURNING r.referenced",
        params = [CachedPathHashes(64)];

    DELETE_UNREFERENCED_CLOSURE_COMPLETENESS = "DELETE FROM path_closure_completeness pc \
         WHERE pc.hash = ANY($1::text[]) \
           AND NOT EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = pc.hash) \
           AND NOT EXISTS (SELECT 1 FROM derivation_output o WHERE o.hash = pc.hash) \
           AND NOT EXISTS (SELECT 1 FROM store_path_reference r WHERE r.referenced = pc.hash)",
        params = [CachedPathHashes(64)];

    REPAIR_REFERENCE_PAIRS = "WITH queued AS ( \
             DELETE FROM store_path_pending_runtime_dependency_recheck WHERE id IN ( \
                 SELECT id FROM store_path_pending_runtime_dependency_recheck ORDER BY id LIMIT $1) \
             RETURNING hash), \
         producer AS MATERIALIZED ( \
             SELECT DISTINCT o.derivation FROM queued q JOIN derivation_output o ON o.hash = q.hash), \
         supported AS MATERIALIZED ( \
             SELECT ro.derivation, po.derivation AS dependency FROM producer p \
             JOIN derivation_output ro ON ro.derivation = p.derivation \
             JOIN store_path_reference r ON r.referrer = ro.hash \
             JOIN derivation_output po ON po.hash = r.referenced \
             WHERE ro.derivation <> po.derivation \
             UNION \
             SELECT ro.derivation, po.derivation FROM producer p \
             JOIN derivation_output po ON po.derivation = p.derivation \
             JOIN store_path_reference r ON r.referenced = po.hash \
             JOIN derivation_output ro ON ro.hash = r.referrer \
             WHERE ro.derivation <> po.derivation), \
         added AS (INSERT INTO derivation_runtime_dependency (derivation, dependency) \
             SELECT derivation, dependency FROM supported \
             ORDER BY 1, 2 ON CONFLICT DO NOTHING RETURNING 1), \
         existing_runtime_dependencies AS ( \
             SELECT e.derivation, e.dependency FROM producer p \
             JOIN derivation_runtime_dependency e ON e.derivation = p.derivation \
             UNION \
             SELECT e.derivation, e.dependency FROM producer p \
             JOIN derivation_runtime_dependency e ON e.dependency = p.derivation), \
         unreferenced_pairs AS MATERIALIZED ( \
             SELECT derivation, dependency FROM existing_runtime_dependencies \
             EXCEPT SELECT derivation, dependency FROM supported), \
         removed AS (DELETE FROM derivation_runtime_dependency e USING unreferenced_pairs u \
             WHERE e.derivation = u.derivation AND e.dependency = u.dependency \
             RETURNING 1) \
         SELECT true AS changed FROM added UNION ALL SELECT true FROM removed \
         UNION ALL SELECT false FROM queued",
        params = [Int(MAX_PENDING_STORE_PATHS_PER_TRANSACTION as i64)],
        tier = Sweep;

    SELECT_DISTINCT_OUTPUT_STORE_PATH_HASHES = "SELECT DISTINCT o.hash FROM derivation_output o \
         WHERE o.derivation = ANY($1::uuid[]) AND o.hash IS NOT NULL ORDER BY o.hash",
        params = [DerivationIds(64)];
}

pub async fn insert_path_references<C: ConnectionTrait>(
    db: &C,
    references_by_referrer: &[(String, Vec<String>)],
) -> Result<Vec<String>, DbErr> {
    let pairs: Vec<(String, String)> = references_by_referrer
        .iter()
        .flat_map(|(referrer, tokens)| {
            tokens
                .iter()
                .filter_map(|t| hash_of_token(t))
                .filter(|referenced| referenced != referrer)
                .map(|referenced| (referrer.clone(), referenced))
                .collect::<Vec<_>>()
        })
        .collect();
    let mut touched: Vec<String> = references_by_referrer
        .iter()
        .map(|(referrer, _)| referrer.clone())
        .collect();
    touched.sort_unstable();
    touched.dedup();
    if pairs.is_empty() {
        return Ok(touched);
    }

    let (referrers, referenced): (Vec<String>, Vec<String>) = pairs.into_iter().unzip();
    let inserted_reference_path_hashes: Vec<String> = db
        .query_all_raw(INSERT_REFERENCES_FROM_ARRAYS.bind([referrers.into(), referenced.into()]))
        .await?
        .iter()
        .filter_map(|r| r.try_get::<String>("", "hash").ok())
        .collect();
    if !inserted_reference_path_hashes.is_empty() {
        db.execute_raw(
            LOCK_PATH_CLOSURE_COMPLETENESS_ROWS.bind([inserted_reference_path_hashes.into()]),
        )
        .await?;
    }

    Ok(touched)
}

pub async fn fetch_derivation_output_hashes<C: ConnectionTrait>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<Vec<String>, DbErr> {
    if derivations.is_empty() {
        return Ok(Vec::new());
    }

    Ok(db
        .query_all_raw(SELECT_DISTINCT_OUTPUT_STORE_PATH_HASHES.bind([ids(derivations)]))
        .await?
        .iter()
        .filter_map(|r| r.try_get::<String>("", "hash").ok())
        .collect())
}

pub async fn select_derivations_referencing_hashes<C: ConnectionTrait>(
    db: &C,
    hashes: &[String],
) -> Result<Vec<DerivationId>, DbErr> {
    if hashes.is_empty() {
        return Ok(Vec::new());
    }

    Ok(db
        .query_all_raw(SELECT_DERIVATIONS_REFERENCING_HASHES.bind([hashes.to_vec().into()]))
        .await?
        .iter()
        .filter_map(|r| r.try_get::<uuid::Uuid>("", "derivation").ok())
        .map(DerivationId::new)
        .collect())
}

pub const MAX_PENDING_STORE_PATHS_PER_TRANSACTION: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReferenceRepairBatch {
    pub derivation_pair_count: u64,
    pub batch_was_full: bool,
}

pub async fn repair_derivation_reference_edges<C>(db: &C) -> Result<ReferenceRepairBatch, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction> + crate::HasOpenTransaction,
{
    let walk = crate::graph::walks::begin_walk(db, &REPAIR_REFERENCE_PAIRS).await?;
    let changed: Vec<bool> = walk
        .query_all_raw(
            REPAIR_REFERENCE_PAIRS.bind([(MAX_PENDING_STORE_PATHS_PER_TRANSACTION as i64).into()]),
        )
        .await?
        .iter()
        .map(|row| row.try_get::<bool>("", "changed").unwrap_or(false))
        .collect();
    walk.commit().await?;

    let derivation_pair_count = changed.iter().filter(|c| **c).count() as u64;
    Ok(ReferenceRepairBatch {
        derivation_pair_count,
        batch_was_full: changed.len() as u64 - derivation_pair_count
            >= MAX_PENDING_STORE_PATHS_PER_TRANSACTION as u64,
    })
}

pub async fn delete_unowned_referrer_references<C: ConnectionTrait>(
    db: &C,
    hashes: &[String],
) -> Result<Vec<String>, DbErr> {
    if hashes.is_empty() {
        return Ok(Vec::new());
    }

    Ok(db
        .query_all_raw(DELETE_UNOWNED_REFERRER_REFERENCES.bind([hashes.to_vec().into()]))
        .await?
        .iter()
        .filter_map(|r| r.try_get::<String>("", "referenced").ok())
        .collect())
}

pub async fn delete_unreferenced_closure_completeness<C: ConnectionTrait>(
    db: &C,
    hashes: &[String],
) -> Result<(), DbErr> {
    if hashes.is_empty() {
        return Ok(());
    }

    db.execute_raw(DELETE_UNREFERENCED_CLOSURE_COMPLETENESS.bind([hashes.to_vec().into()]))
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::database::TestDatabase;
    use gradient_types::EvaluationId;

    fn path(c: &str) -> String {
        format!("/nix/store/{}-pair.drv", c.repeat(32))
    }

    async fn pairs(db: &TestDatabase) -> Vec<String> {
        db.texts(
            "SELECT derivation::text || '>' || dependency::text FROM derivation_runtime_dependency ORDER BY 1",
        )
        .await
    }

    async fn pairs_by_path_join(db: &TestDatabase) -> Vec<String> {
        db.texts(
            "SELECT DISTINCT ro.derivation::text || '>' || po.derivation::text FROM store_path_reference r \
             JOIN derivation_output ro ON ro.hash = r.referrer \
             JOIN derivation_output po ON po.hash = r.referenced \
             WHERE ro.derivation <> po.derivation ORDER BY 1",
        )
        .await
    }

    #[tokio::test]
    async fn the_pair_repair_takes_a_bounded_batch_and_reports_a_full_one() {
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&path("a"))
            .output(&"a".repeat(32))
            .into_database()
            .await;
        db.execute(&format!(
            "DELETE FROM store_path_pending_runtime_dependency_recheck; \
             INSERT INTO store_path_pending_runtime_dependency_recheck (hash) \
             SELECT md5(i::text) FROM generate_series(1, {}) i",
            MAX_PENDING_STORE_PATHS_PER_TRANSACTION + 1
        ))
        .await;
        let first = repair_derivation_reference_edges(&db.connection())
            .await
            .unwrap();
        let second = repair_derivation_reference_edges(&db.connection())
            .await
            .unwrap();
        let still_queued = db
            .texts("SELECT hash FROM store_path_pending_runtime_dependency_recheck")
            .await;
        db.finish().await;

        assert_eq!(
            (first.batch_was_full, second.batch_was_full, still_queued),
            (true, false, Vec::<String>::new())
        );
    }

    #[tokio::test]
    async fn derivation_pairs_follow_reference_and_output_writes_and_the_repair_restores_them() {
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&path("b"))
            .output(&"b".repeat(32))
            .derivation(&path("a"))
            .output(&"a".repeat(32))
            .runtime_depends_on(&path("b"))
            .derivation(&path("c"))
            .output(&"c".repeat(32))
            .into_database()
            .await;
        let [a, b, c] = [
            db.id_of(&path("a")).await,
            db.id_of(&path("b")).await,
            db.id_of(&path("c")).await,
        ];
        let pair = |x: DerivationId, y: DerivationId| format!("{x}>{y}");
        let x = "x".repeat(32);
        let y = "y".repeat(32);

        db.execute(&format!(
            "INSERT INTO store_path_reference (referrer, referenced) VALUES ('{}', '{}'), ('{x}', '{}')",
            "c".repeat(32),
            "a".repeat(32),
            "b".repeat(32),
        ))
        .await;
        db.execute(&format!(
            "INSERT INTO derivation_output (id, derivation, name, hash, package, created_at) \
             VALUES (uuidv7(), '{c}', 'dev', '{x}', 'c-dev', now())"
        ))
        .await;
        let mut after_inserts = vec![pair(a, b), pair(c, a), pair(c, b)];
        after_inserts.sort();
        let inserted = (pairs(&db).await, pairs_by_path_join(&db).await);

        db.execute(&format!(
            "UPDATE derivation_output SET hash = '{y}' WHERE hash = '{x}'"
        ))
        .await;
        db.execute(&format!(
            "DELETE FROM store_path_reference WHERE referrer = '{}'",
            "c".repeat(32)
        ))
        .await;
        let after_removals = (pairs(&db).await, pairs_by_path_join(&db).await);

        db.execute(&format!(
            "DELETE FROM derivation_runtime_dependency; \
             INSERT INTO derivation_runtime_dependency (derivation, dependency) VALUES ('{b}', '{c}'), ('{c}', '{b}'); \
             DELETE FROM store_path_pending_runtime_dependency_recheck; \
             INSERT INTO store_path_pending_runtime_dependency_recheck (hash) VALUES ('{}')",
            "b".repeat(32)
        ))
        .await;
        let changed = repair_derivation_reference_edges(&db.connection())
            .await
            .unwrap();
        let repaired = pairs(&db).await;
        let still_queued = db
            .texts("SELECT hash FROM store_path_pending_runtime_dependency_recheck")
            .await;
        db.finish().await;

        assert_eq!(inserted, (after_inserts.clone(), after_inserts));
        assert_eq!(after_removals, (vec![pair(a, b)], vec![pair(a, b)]));
        assert_eq!(
            (changed, repaired, still_queued),
            (
                ReferenceRepairBatch {
                    derivation_pair_count: 3,
                    batch_was_full: false
                },
                vec![pair(a, b)],
                Vec::<String>::new()
            )
        );
    }
}
