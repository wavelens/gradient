/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! A shared build fetched from a cache may leave out outputs no cache holds, as long as no wanted
//! parent needs them. A parent needing one later turns the shared build into a real build.

use std::collections::{BTreeSet, HashSet};

use gradient_types::DerivationId;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, QueryResult, TransactionTrait};

use crate::WorkerDb;
use crate::graph::can_start::{
    ids, lock_seed_shared_builds, lock_shared_builds, lost_fetchability, promote,
    seed_blocking_deps, unpromote_ungated, update_and_settle_need,
};
use crate::graph::predicates::{
    open_predicate, output_needed_predicate,
    sql_condition_for_output_without_cache_or_upstream_hold,
};
use crate::graph::runtime_can_start::{
    complete_among, lost_completeness, reset_uncached_producers,
};
use crate::graph::store_path_references::select_runtime_needed_derivations;
use crate::scheduling::assignment_record::{build_job_key_sql, no_open_assignment_predicate};
use crate::status::TransitionChange;

fn needed_outputs_sql() -> String {
    format!(
        "SELECT o.derivation, o.name FROM derivation_output o \
         WHERE o.derivation = ANY($1::uuid[]) AND {needed}",
        needed = output_needed_predicate("o"),
    )
}

fn unneeded_outputs_now_needed_sql() -> String {
    format!(
        "SELECT db.derivation FROM derivation_build db \
         WHERE db.unneeded_outputs <> '{{}}' AND db.status <> {building} AND {idle} \
           AND db.derivation IN (SELECT ep.derivation FROM entry_point ep \
                                 UNION ALL \
                                 SELECT e.dependency FROM derivation_build p \
                                 JOIN derivation_dependency e ON e.derivation = p.derivation \
                                 WHERE p.wanted AND {open} \
                                 UNION ALL \
                                 SELECT runtime_needed.dependency FROM derivation_build p \
                                 CROSS JOIN LATERAL ({runtime_needed}) runtime_needed \
                                 WHERE p.wanted AND {open} AND p.missing_runtime_deps > 0) \
           AND EXISTS (SELECT 1 FROM derivation_output o \
                       WHERE o.derivation = db.derivation AND o.name = ANY(db.unneeded_outputs) \
                         AND {needed}) \
         ORDER BY db.derivation",
        building = crate::sql::status::build(gradient_entity::build::BuildStatus::Building),
        idle = no_open_assignment_predicate(&build_job_key_sql("db.id")),
        open = open_predicate("p"),
        needed = output_needed_predicate("o"),
        runtime_needed = select_runtime_needed_derivations("p.derivation"),
    )
}

fn unneeded_outputs_cte_sql(shared_builds: &str) -> String {
    format!(
        "WITH RECURSIVE unusable(derivation, name, hash) AS ( \
             SELECT o.derivation, o.name, o.hash FROM derivation_build db \
             JOIN derivation_output o ON o.derivation = db.derivation AND o.name = ANY(db.unneeded_outputs) \
             WHERE db.unneeded_outputs <> '{{}}' AND {shared_builds} AND {missing} \
             UNION \
             SELECT s.derivation, s.name, s.hash FROM unusable u \
             JOIN store_path_reference r ON r.referenced = u.hash \
             JOIN derivation_output s ON s.hash = r.referrer AND s.derivation = u.derivation) ",
        missing = sql_condition_for_output_without_cache_or_upstream_hold("o"),
    )
}

fn shared_build_derivations_referencing_unneeded_outputs_sql() -> String {
    format!(
        "{unusable} \
         SELECT DISTINCT u.derivation FROM unusable u \
         JOIN derivation_build db ON db.derivation = u.derivation \
         WHERE u.name <> ALL(db.unneeded_outputs) \
           AND NOT EXISTS (SELECT 1 FROM unusable n JOIN derivation_output o \
                             ON o.derivation = n.derivation AND o.name = n.name \
                           WHERE n.derivation = u.derivation AND {needed}) \
         ORDER BY u.derivation",
        unusable = unneeded_outputs_cte_sql("db.missing_runtime_deps > 0"),
        needed = output_needed_predicate("o"),
    )
}

fn propagate_unneeded_outputs_sql() -> String {
    format!(
        "{unusable} \
         UPDATE derivation_build db \
         SET unneeded_outputs = ARRAY(SELECT DISTINCT n FROM unnest(db.unneeded_outputs::text[] || x.names) n ORDER BY n), \
                updated_at = (now() AT TIME ZONE 'UTC') \
         FROM (SELECT derivation, array_agg(DISTINCT name)::text[] AS names \
               FROM unusable GROUP BY derivation) x \
         WHERE db.derivation = x.derivation AND NOT x.names <@ db.unneeded_outputs::text[] \
         RETURNING db.derivation",
        unusable = unneeded_outputs_cte_sql("db.derivation = ANY($1::uuid[])"),
    )
}

crate::sql_fn! {
    SHARED_BUILD_DERIVATIONS_REFERENCING_UNNEEDED_OUTPUTS =
        shared_build_derivations_referencing_unneeded_outputs_sql,
        params = [],
        tier = Sweep;

    PROPAGATE_UNNEEDED_OUTPUTS = propagate_unneeded_outputs_sql,
        params = [DerivationIds(64)];

    NEEDED_OUTPUTS = needed_outputs_sql,
        params = [DerivationIds(64)],
        tier = Bulk;

    UNNEEDED_OUTPUTS_NOW_NEEDED = unneeded_outputs_now_needed_sql,
        params = [],
        tier = Sweep;

    FORGET_PROBE_ANSWERS = forget_probe_answers_sql,
        params = [DerivationIds(64)];
}

fn forget_probe_answers_sql() -> String {
    format!(
        "UPDATE derivation_build SET probed = false, probed_at = NULL, \
         updated_at = (now() AT TIME ZONE 'UTC') \
         WHERE derivation = ANY($1::uuid[]) AND probed AND NOT cache_available \
           AND status IN ({created}) RETURNING derivation",
        created = crate::sql::status::build_in(&[gradient_entity::build::BuildStatus::Created]),
    )
}

crate::sql! {
    FORGET_UNNEEDED_OUTPUTS = "UPDATE derivation_build SET cache_available = false, unneeded_outputs = '{}', \
         updated_at = (now() AT TIME ZONE 'UTC') \
         WHERE derivation = ANY($1::uuid[]) AND unneeded_outputs <> '{}' RETURNING derivation",
        params = [DerivationIds(64)];

    BUILD_PARENTS = "SELECT DISTINCT e.derivation FROM derivation_dependency e \
         WHERE e.dependency = ANY($1::uuid[]) ORDER BY e.derivation",
        params = [DerivationIds(64)];
}

fn derivation_ids(rows: &[QueryResult]) -> Vec<DerivationId> {
    rows.iter()
        .filter_map(|r| r.try_get::<uuid::Uuid>("", "derivation").ok())
        .map(DerivationId::new)
        .collect()
}

pub async fn needed_outputs<C: ConnectionTrait>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<HashSet<(DerivationId, String)>, DbErr> {
    if derivations.is_empty() {
        return Ok(HashSet::new());
    }

    Ok(db
        .query_all_raw(NEEDED_OUTPUTS.bind([ids(derivations)]))
        .await?
        .iter()
        .filter_map(|r| {
            let derivation = r.try_get::<uuid::Uuid>("", "derivation").ok()?;
            let name = r.try_get::<String>("", "name").ok()?;
            Some((DerivationId::new(derivation), name))
        })
        .collect())
}

pub async fn unneeded_outputs_now_needed<C: ConnectionTrait>(
    db: &C,
) -> Result<Vec<DerivationId>, DbErr> {
    Ok(derivation_ids(
        &db.query_all_raw(UNNEEDED_OUTPUTS_NOW_NEEDED.stmt()).await?,
    ))
}

pub async fn extend_unneeded_outputs(db: &WorkerDb) -> Result<i64, DbErr> {
    let candidates = derivation_ids(
        &db.query_all_raw(SHARED_BUILD_DERIVATIONS_REFERENCING_UNNEEDED_OUTPUTS.stmt())
            .await?,
    );
    if candidates.is_empty() {
        return Ok(0);
    }

    let txn = db.begin().await?;
    let _lock = lock_shared_builds(&txn, &candidates).await?;
    let extended = extend_unneeded_outputs_for_builds(&txn, &candidates).await?;
    txn.commit().await?;

    Ok(extended.len() as i64)
}

pub async fn extend_unneeded_outputs_for_builds<C: ConnectionTrait>(
    db: &C,
    shared_builds: &[DerivationId],
) -> Result<Vec<DerivationId>, DbErr> {
    if shared_builds.is_empty() {
        return Ok(Vec::new());
    }
    Ok(derivation_ids(
        &db.query_all_raw(PROPAGATE_UNNEEDED_OUTPUTS.bind([ids(shared_builds)]))
            .await?,
    ))
}

/// The missing outputs were absent when the probe answered, so a parent needing one asks the
/// probe again before the shared build turns into a real build.
pub async fn ask_again_for_missing_outputs<C>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<(Vec<DerivationId>, Vec<TransitionChange>), DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    if derivations.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let unprobed = derivation_ids(
        &db.query_all_raw(FORGET_PROBE_ANSWERS.bind([ids(derivations)]))
            .await?,
    );
    let changes = update_and_settle_need(db, &unprobed).await?.changes;

    Ok((unprobed, changes))
}

pub async fn forget_unneeded_outputs<C>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<Vec<TransitionChange>, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    if derivations.is_empty() {
        return Ok(Vec::new());
    }

    let txn = db.begin().await?;
    let _lock = lock_shared_builds(&txn, derivations).await?;
    let was_complete: BTreeSet<DerivationId> = complete_among(&txn, derivations)
        .await?
        .into_iter()
        .collect();
    let forgotten = derivation_ids(
        &txn.query_all_raw(FORGET_UNNEEDED_OUTPUTS.bind([ids(derivations)]))
            .await?,
    );
    if forgotten.is_empty() {
        txn.commit().await?;
        return Ok(Vec::new());
    }

    let mut changes = settle_forgotten(&txn, &forgotten, &was_complete).await?;
    txn.commit().await?;
    changes.extend(update_and_settle_need(db, &forgotten).await?.changes);

    Ok(changes)
}

async fn settle_forgotten(
    txn: &DatabaseTransaction,
    forgotten: &[DerivationId],
    was_complete: &BTreeSet<DerivationId>,
) -> Result<Vec<TransitionChange>, DbErr> {
    let lost = lost_completeness(txn, forgotten, was_complete).await?;
    let mut scope = forgotten.to_vec();
    scope.extend(lost.incomplete);
    scope.sort_unstable();
    scope.dedup();

    let lock = lock_shared_builds(txn, &scope).await?;
    let mut changes = lost.build_status_transitions;
    changes.extend(lost_fetchability(&lock).await?);
    changes.extend(reset_uncached_producers(txn, forgotten).await?);
    changes.extend(unpromote_ungated(txn, forgotten).await?);
    changes.extend(recount_build_parents(txn, forgotten).await?);

    Ok(changes)
}

/// The ripples move parents only over edges free of unneeded outputs, so the parents of a
/// shared build whose unneeded outputs are forgotten are counted again from scratch.
async fn recount_build_parents(
    txn: &DatabaseTransaction,
    forgotten: &[DerivationId],
) -> Result<Vec<TransitionChange>, DbErr> {
    let parents = derivation_ids(
        &txn.query_all_raw(BUILD_PARENTS.bind([ids(forgotten)]))
            .await?,
    );
    if parents.is_empty() {
        return Ok(Vec::new());
    }

    let lock = lock_seed_shared_builds(txn, &parents).await?;
    seed_blocking_deps(&lock).await?;
    let mut changes = unpromote_ungated(txn, &parents).await?;
    changes.extend(promote(txn, &parents).await?);

    Ok(changes)
}
