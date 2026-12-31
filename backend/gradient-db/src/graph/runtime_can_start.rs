/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The seed can't read presence changes from rows of the same write. The commit that made outputs present wrote `cached_path` in the previous statement. Callers record that change as `freshly_present`. The seed can read `freshly_present` under the shared build key from before the write. Newly present builds count as incomplete before the seed. Don't count an already stored path as new on another push.

use std::collections::BTreeSet;

use gradient_entity::build::BuildStatus;
use gradient_types::{CachedPathId, DerivationId, EvaluationId};
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, QueryResult, TransactionTrait};

use crate::graph::can_start::{SeedLock, ids, lock_shared_builds};
use crate::graph::predicates::{
    content_variant_trusted_by_all_projects_with_live_job_on_shared_build,
    shared_build_complete_predicate,
};
use crate::graph::store_path_references::fetch_derivation_output_hashes;
use crate::sql::StatusWrite;
use crate::store_path_content_variant_trust::project_trusts_content_variant_exists_sql;

fn needed_outputs_with_missing_references(build: &str) -> String {
    format!(
        "(SELECT count(*)::int FROM derivation_output o \
          JOIN path_closure_completeness pc ON pc.hash = o.hash AND pc.missing_references > 0 \
          WHERE o.derivation = {build}.derivation AND o.name <> ALL({build}.unneeded_outputs))"
    )
}

fn cached_path_exists(hash: &str) -> String {
    format!("EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = {hash})")
}

fn verified_external_output_sql(hash: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM derivation_output ho \
                 JOIN cache_upstream cu ON cu.id = ho.verified_by_upstream \
                 WHERE ho.hash = {hash} AND ho.external_url IS NOT NULL \
                   AND cu.never_copy_to_cache AND cu.active)"
    )
}

fn stored_path(hash: &str) -> String {
    format!(
        "({} OR {})",
        cached_path_exists(hash),
        verified_external_output_sql(hash)
    )
}

fn recount_for_derivation_ids_sql() -> String {
    format!(
        "UPDATE derivation_build db SET missing_runtime_deps = x.n \
         FROM (SELECT b.id, {n} AS n FROM derivation_build b \
               WHERE b.derivation = ANY($1::uuid[])) x \
         WHERE db.id = x.id AND db.missing_runtime_deps <> x.n",
        n = needed_outputs_with_missing_references("b"),
    )
}

fn complete_among_sql() -> String {
    format!(
        "SELECT db.derivation FROM derivation_build db \
         WHERE db.derivation = ANY($1::uuid[]) AND {complete} \
         ORDER BY db.derivation FOR NO KEY UPDATE",
        complete = shared_build_complete_predicate("db"),
    )
}

fn recount_sql() -> String {
    format!(
        "WITH RECURSIVE missing(hash) AS (\
             SELECT o.hash FROM derivation_output o \
             WHERE o.hash IS NOT NULL AND NOT {cached} AND NOT {external} \
             UNION \
             SELECT s.referrer FROM missing m, \
             LATERAL (SELECT r.referrer FROM store_path_reference r \
                      WHERE r.referenced = m.hash OFFSET 0) s \
             WHERE {stored}), \
         counts AS (\
             SELECT r.referrer AS hash, count(*)::int AS n \
             FROM store_path_reference r JOIN missing m ON m.hash = r.referenced \
             GROUP BY r.referrer), \
         computed AS MATERIALIZED (\
             SELECT coalesce(c.hash, m.hash) AS hash, coalesce(c.n, 0) AS n, m.hash IS NOT NULL AS is_missing \
             FROM counts c FULL JOIN missing m ON m.hash = c.hash), \
         paths AS (\
             INSERT INTO path_closure_completeness AS pc (hash, missing_references, is_missing) \
             SELECT hash, n, is_missing FROM (\
                 SELECT c.hash, c.n, c.is_missing FROM computed c \
                 LEFT JOIN path_closure_completeness old ON old.hash = c.hash \
                 WHERE (old.missing_references, old.is_missing) IS DISTINCT FROM (c.n, c.is_missing) \
                 UNION ALL \
                 SELECT old.hash, 0, false FROM path_closure_completeness old \
                 WHERE (old.missing_references <> 0 OR old.is_missing) \
                   AND NOT EXISTS (SELECT 1 FROM computed c WHERE c.hash = old.hash)) changed \
             ORDER BY hash \
             ON CONFLICT (hash) DO UPDATE \
                SET missing_references = excluded.missing_references, is_missing = excluded.is_missing \
              WHERE (pc.missing_references, pc.is_missing) \
                    IS DISTINCT FROM (excluded.missing_references, excluded.is_missing) \
             RETURNING 1), \
         needed AS MATERIALIZED (\
             SELECT b.id, count(*)::int AS n FROM computed c \
             JOIN derivation_output o ON o.hash = c.hash \
             JOIN derivation_build b ON b.derivation = o.derivation AND o.name <> ALL(b.unneeded_outputs) \
             WHERE c.n > 0 GROUP BY b.id), \
         builds AS (\
             UPDATE derivation_build db SET missing_runtime_deps = x.n \
             FROM (SELECT id, n FROM needed \
                   UNION ALL \
                   SELECT b.id, 0 FROM derivation_build b \
                   WHERE b.missing_runtime_deps <> 0 \
                     AND NOT EXISTS (SELECT 1 FROM needed nd WHERE nd.id = b.id)) x \
             WHERE db.id = x.id AND db.missing_runtime_deps <> x.n \
             RETURNING 1) \
         SELECT 1 FROM paths UNION ALL SELECT 1 FROM builds",
        cached = cached_path_exists("o.hash"),
        external = verified_external_output_sql("o.hash"),
        stored = stored_path("s.referrer"),
    )
}

fn recheck_missing_runtime_deps_counter_drift_sql() -> String {
    format!(
        "WITH queued AS (\
             DELETE FROM derivation_build_pending_missing_runtime_deps_recheck RETURNING derivation), \
         rechecked_builds AS MATERIALIZED (SELECT DISTINCT derivation FROM queued), \
         own_paths AS MATERIALIZED (\
             SELECT DISTINCT o.hash FROM rechecked_builds q \
             JOIN derivation_output o ON o.derivation = q.derivation WHERE o.hash IS NOT NULL), \
         rechecked_paths AS MATERIALIZED (\
             SELECT hash FROM own_paths \
             UNION SELECT r.referrer FROM own_paths p \
             JOIN store_path_reference r ON r.referenced = p.hash), \
         computed AS MATERIALIZED (\
             SELECT p.hash, \
                    (SELECT count(*)::int FROM store_path_reference r \
                     JOIN path_closure_completeness rc ON rc.hash = r.referenced AND rc.is_missing \
                     WHERE r.referrer = p.hash) AS n, \
                    {stored} AS stored, \
                    EXISTS (SELECT 1 FROM derivation_output po WHERE po.hash = p.hash) AS produced \
             FROM rechecked_paths p) \
         SELECT 1 FROM computed c \
         LEFT JOIN path_closure_completeness pc ON pc.hash = c.hash \
         WHERE coalesce(pc.missing_references, 0) <> c.n \
            OR coalesce(pc.is_missing, false) \
               <> ((c.stored OR c.produced) AND NOT (c.stored AND c.n = 0)) \
         UNION ALL \
         SELECT 1 FROM (SELECT derivation FROM rechecked_builds \
                        UNION SELECT o.derivation FROM rechecked_paths p \
                        JOIN derivation_output o ON o.hash = p.hash) x \
         JOIN derivation_build b ON b.derivation = x.derivation \
         WHERE b.missing_runtime_deps <> {n} \
         LIMIT 1",
        stored = stored_path("p.hash"),
        n = needed_outputs_with_missing_references("b"),
    )
}

crate::sql_fn! {
    RECOUNT_MISSING_RUNTIME_DEPS_FOR_DERIVATION_IDS = recount_for_derivation_ids_sql,
        params = [DerivationIds(64)],
        tier = Bulk;

    CLOSURE_COMPLETE_AMONG = complete_among_sql,
        params = [DerivationIds(64)];

    RECHECK_MISSING_RUNTIME_DEPS_COUNTER_DRIFT = recheck_missing_runtime_deps_counter_drift_sql,
        params = [],
        tier = Sweep,
        flags = [Walk];

    RECOUNT_MISSING_RUNTIME_DEPS = recount_sql,
        params = [],
        tier = Sweep,
        flags = [Walk];
}

fn complete_output_hashes_sql() -> String {
    format!(
        "SELECT DISTINCT cp.hash FROM cached_path cp \
         WHERE cp.hash = ANY($1) \
           AND {recording_project_trusts} \
           AND NOT EXISTS (SELECT 1 FROM derivation_output o \
                           JOIN derivation_build db ON db.derivation = o.derivation \
                           WHERE o.hash = cp.hash AND NOT ({complete} AND {live_projects_trust}))",
        recording_project_trusts = project_trusts_content_variant_exists_sql(
            "cp.id",
            "(SELECT recording_task.project FROM evaluation recording_evaluation \
              JOIN task recording_task ON recording_task.id = recording_evaluation.task \
              WHERE recording_evaluation.id = $2)",
        ),
        complete = shared_build_complete_predicate("db"),
        live_projects_trust =
            content_variant_trusted_by_all_projects_with_live_job_on_shared_build("cp.id", "db"),
    )
}

crate::sql_fn! {
    COMPLETE_OUTPUT_HASHES = complete_output_hashes_sql,
        params = [CachedPathHashes(64), EvaluationId],
        tier = Bulk;
}

pub async fn complete_output_hashes<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    hashes: &[String],
) -> Result<Vec<String>, DbErr> {
    if hashes.is_empty() {
        return Ok(Vec::new());
    }

    Ok(db
        .query_all_raw(COMPLETE_OUTPUT_HASHES.bind([
            hashes.to_vec().into(),
            sea_orm::Value::Uuid(Some(evaluation.into_inner())),
        ]))
        .await?
        .iter()
        .filter_map(|r| r.try_get::<String>("", "hash").ok())
        .collect())
}

fn lock_cached_paths_sql() -> String {
    let (with, filter) = crate::graph::shared_build_guard::producer_filter("$1");
    format!(
        "WITH {with} SELECT 1 FROM cached_path \
         WHERE hash = ANY($1) AND {filter} ORDER BY hash FOR NO KEY UPDATE"
    )
}

fn reset_uncached_producers_sql() -> String {
    format!(
        "UPDATE derivation_build db \
         SET status = {created}, substituted = false, attempt = 0, \
             updated_at = (now() AT TIME ZONE 'UTC') \
         WHERE db.derivation = ANY($1::uuid[]) \
           AND db.status IN ({terminal_success}) AND NOT db.fetchable \
         RETURNING db.derivation, old.status AS from_status, db.status AS to_status",
        created = crate::sql::status::to(BuildStatus::RESET_UNCACHED),
        terminal_success = crate::sql::status::from(BuildStatus::RESET_UNCACHED),
    )
}

crate::sql_fn! {
    RESET_UNCACHED_PRODUCERS = reset_uncached_producers_sql,
        params = [DerivationIds(64)],
        status_write = StatusWrite::build(BuildStatus::RESET_UNCACHED);
}

crate::sql_fn! {
    LOCK_CACHED_PATHS = lock_cached_paths_sql,
        params = [CachedPathHashes(64)];
}

crate::sql! {
    DELETE_CACHED_PATHS_BY_ID_RETURNING_UNREFERENCED_OBJECT_KEYS = "WITH deleted AS ( \
             DELETE FROM cached_path cp WHERE cp.id = ANY($1::uuid[]) \
             RETURNING cp.nar_object_storage_key) \
         SELECT DISTINCT d.nar_object_storage_key FROM deleted d \
         WHERE NOT EXISTS (SELECT 1 FROM cached_path kept \
                           WHERE kept.nar_object_storage_key = d.nar_object_storage_key \
                             AND kept.id <> ALL($1::uuid[]))",
        params = [CachedPathIds(64)];

    SQL_SELECT_STORE_HASHES_WITH_NO_CACHED_PATH_OUTSIDE_ROW_IDS = "SELECT h.hash \
         FROM unnest($1::text[]) AS h(hash) \
         WHERE NOT EXISTS (SELECT 1 FROM cached_path cp \
                           WHERE cp.hash = h.hash AND cp.id <> ALL($2::uuid[]))",
        params = [CachedPathHashes(64), CachedPathIds(64)];

    SELECT_DISTINCT_STORE_HASHES_OF_CACHED_PATH_ROW_IDS_SQL = "SELECT DISTINCT cp.hash \
         FROM cached_path cp WHERE cp.id = ANY($1::uuid[]) ORDER BY cp.hash",
        params = [CachedPathIds(64)];


    RECOMPUTE_MISSING_RUNTIME_DEPS_SQL = "SELECT derivation, complete FROM recompute_missing_runtime_deps($1::text[])",
        params = [CachedPathHashes(64)],
        tier = Bulk,
        flags = [Walk, DefaultWorkMem];

    DELETE_ALL_ROWS_FROM_DERIVATION_BUILD_PENDING_MISSING_RUNTIME_DEPS_RECHECK = "DELETE FROM derivation_build_pending_missing_runtime_deps_recheck",
        params = [],
        tier = Sweep;
}

pub async fn delete_all_pending_missing_runtime_deps_recheck_rows<C: ConnectionTrait>(
    db: &C,
) -> Result<u64, DbErr> {
    Ok(db
        .execute_raw(
            DELETE_ALL_ROWS_FROM_DERIVATION_BUILD_PENDING_MISSING_RUNTIME_DEPS_RECHECK.stmt(),
        )
        .await?
        .rows_affected())
}

#[derive(Debug, Default)]
pub struct Seeded {
    pub complete: Vec<DerivationId>,
    pub incomplete: Vec<DerivationId>,
    pub build_status_transitions: Vec<crate::status::TransitionChange>,
}

fn derivation_ids(rows: &[QueryResult]) -> Vec<DerivationId> {
    rows.iter()
        .filter_map(|r| r.try_get::<uuid::Uuid>("", "derivation").ok())
        .map(DerivationId::new)
        .collect()
}

pub async fn seed_runtime_deps(
    lock: &SeedLock<'_>,
    freshly_present: &[DerivationId],
    touched_store_path_hashes: &[String],
) -> Result<Seeded, DbErr> {
    let txn = lock.txn;
    let mut seeded: Vec<DerivationId> = lock
        .derivations
        .iter()
        .chain(freshly_present)
        .copied()
        .collect();
    seeded.sort_unstable();
    seeded.dedup();
    let fresh: BTreeSet<DerivationId> = freshly_present.iter().copied().collect();
    let was_complete: BTreeSet<DerivationId> = complete_among(txn, &seeded)
        .await?
        .into_iter()
        .filter(|d| !fresh.contains(d))
        .collect();

    recompute_completeness_changes(txn, &seeded, &was_complete, touched_store_path_hashes).await
}

async fn recompute_completeness_changes(
    txn: &DatabaseTransaction,
    derivations: &[DerivationId],
    was_complete: &BTreeSet<DerivationId>,
    touched_store_path_hashes: &[String],
) -> Result<Seeded, DbErr> {
    let mut hashes = fetch_derivation_output_hashes(txn, derivations).await?;
    hashes.extend_from_slice(touched_store_path_hashes);
    hashes.sort_unstable();
    hashes.dedup();

    let own: BTreeSet<DerivationId> = derivations.iter().copied().collect();
    let mut moved = settle_store_paths(txn, &hashes).await?;
    moved.complete.retain(|d| !own.contains(d));
    moved.incomplete.retain(|d| !own.contains(d));
    if own.is_empty() {
        return Ok(moved);
    }

    txn.execute_raw(RECOUNT_MISSING_RUNTIME_DEPS_FOR_DERIVATION_IDS.bind([ids(derivations)]))
        .await?;
    let now: BTreeSet<DerivationId> = complete_among(txn, derivations)
        .await?
        .into_iter()
        .collect();
    for derivation in own {
        match (
            was_complete.contains(&derivation),
            now.contains(&derivation),
        ) {
            (false, true) => moved.complete.push(derivation),
            (true, false) => moved.incomplete.push(derivation),
            _ => {}
        }
    }

    Ok(moved)
}

pub async fn settle_store_paths(
    txn: &DatabaseTransaction,
    hashes: &[String],
) -> Result<Seeded, DbErr> {
    if hashes.is_empty() {
        return Ok(Seeded::default());
    }

    txn.execute_unprepared(crate::graph::walks::work_mem(
        &RECOMPUTE_MISSING_RUNTIME_DEPS_SQL,
    ))
    .await?;
    let mut first_and_last: std::collections::BTreeMap<DerivationId, (bool, bool)> =
        std::collections::BTreeMap::new();
    let mut need_roots: BTreeSet<DerivationId> = BTreeSet::new();
    for row in txn
        .query_all_raw(RECOMPUTE_MISSING_RUNTIME_DEPS_SQL.bind([hashes.to_vec().into()]))
        .await?
    {
        let derivation = DerivationId::new(row.try_get::<uuid::Uuid>("", "derivation")?);
        let Some(complete) = row.try_get::<Option<bool>>("", "complete")? else {
            need_roots.insert(derivation);
            continue;
        };
        first_and_last
            .entry(derivation)
            .and_modify(|(_, last)| *last = complete)
            .or_insert((complete, complete));
    }

    let mut settled = Seeded::default();
    for (derivation, (first, last)) in first_and_last {
        match (!first, last) {
            (false, true) => settled.complete.push(derivation),
            (true, false) => settled.incomplete.push(derivation),
            _ => {}
        }
    }
    if !need_roots.is_empty() {
        let need_roots: Vec<DerivationId> = need_roots.into_iter().collect();
        settled.build_status_transitions =
            crate::graph::can_start::update_and_settle_need(txn, &need_roots)
                .await?
                .changes;
    }

    Ok(settled)
}

/// A transaction writing `derivation_build` before a retire must take these locks first.
/// Every other writer is following the class order `cached_path`, then `derivation_build`.
pub async fn lock_cached_paths(txn: &DatabaseTransaction, hashes: &[String]) -> Result<(), DbErr> {
    if hashes.is_empty() {
        return Ok(());
    }

    txn.execute_raw(LOCK_CACHED_PATHS.bind([hashes.to_vec().into()]))
        .await?;

    Ok(())
}

pub async fn complete_among(
    txn: &DatabaseTransaction,
    derivations: &[DerivationId],
) -> Result<Vec<DerivationId>, DbErr> {
    if derivations.is_empty() {
        return Ok(Vec::new());
    }

    Ok(derivation_ids(
        &txn.query_all_raw(CLOSURE_COMPLETE_AMONG.bind([ids(derivations)]))
            .await?,
    ))
}

pub async fn complete_locked_builds(lock: &SeedLock<'_>) -> Result<Vec<DerivationId>, DbErr> {
    complete_among(lock.txn, &lock.derivations).await
}

#[derive(Debug, Default)]
pub struct Retired {
    pub unreferenced_cached_path_object_storage_keys: Vec<String>,
    pub incomplete: Vec<DerivationId>,
    pub transitions: Vec<crate::status::TransitionChange>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreContentToRetire {
    StoreHashesWithGraphOutput(Vec<String>),
    OnlyTheseCachedPathIds(Vec<CachedPathId>),
}

fn cached_path_ids_value(ids: &[CachedPathId]) -> sea_orm::Value {
    ids.iter()
        .map(|id| id.into_inner())
        .collect::<Vec<uuid::Uuid>>()
        .into()
}

fn hashes_of(rows: &[QueryResult]) -> Vec<String> {
    rows.iter()
        .filter_map(|r| r.try_get::<String>("", "hash").ok())
        .collect()
}

impl StoreContentToRetire {
    pub async fn store_hashes_of_touched_cached_paths<C: ConnectionTrait>(
        &self,
        db: &C,
    ) -> Result<Vec<String>, DbErr> {
        match self {
            Self::StoreHashesWithGraphOutput(hashes) => Ok(hashes.clone()),
            Self::OnlyTheseCachedPathIds(ids) if ids.is_empty() => Ok(Vec::new()),
            Self::OnlyTheseCachedPathIds(ids) => Ok(hashes_of(
                &db.query_all_raw(
                    SELECT_DISTINCT_STORE_HASHES_OF_CACHED_PATH_ROW_IDS_SQL
                        .bind([cached_path_ids_value(ids)]),
                )
                .await?,
            )),
        }
    }

    pub async fn store_hashes_without_cached_path_after_retire<C: ConnectionTrait>(
        &self,
        db: &C,
    ) -> Result<Vec<String>, DbErr> {
        let Self::OnlyTheseCachedPathIds(ids) = self else {
            return self.store_hashes_of_touched_cached_paths(db).await;
        };
        let touched = self.store_hashes_of_touched_cached_paths(db).await?;
        if touched.is_empty() {
            return Ok(Vec::new());
        }

        Ok(hashes_of(
            &db.query_all_raw(
                SQL_SELECT_STORE_HASHES_WITH_NO_CACHED_PATH_OUTSIDE_ROW_IDS
                    .bind([touched.into(), cached_path_ids_value(ids)]),
            )
            .await?,
        ))
    }

    async fn cached_path_ids<C: ConnectionTrait>(
        &self,
        db: &C,
    ) -> Result<Vec<CachedPathId>, DbErr> {
        use gradient_entity::cached_path::{Column, Entity};
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};

        match self {
            Self::OnlyTheseCachedPathIds(ids) => Ok(ids.clone()),
            Self::StoreHashesWithGraphOutput(hashes) => {
                Entity::find()
                    .select_only()
                    .column(Column::Id)
                    .filter(Column::Hash.is_in(hashes.iter().cloned()))
                    .into_tuple()
                    .all(db)
                    .await
            }
        }
    }
}

pub async fn retire_outputs(
    txn: &DatabaseTransaction,
    content: &StoreContentToRetire,
) -> Result<Retired, DbErr> {
    match read_output_completeness(txn, content).await? {
        Some(retire) => retire.retire_outputs(txn).await,
        None => Ok(Retired::default()),
    }
}

pub struct RetireOutputs {
    cached_path_ids: Vec<CachedPathId>,
    removed_path_hashes: Vec<String>,
    owners: Vec<DerivationId>,
    gone: Vec<DerivationId>,
    was_complete: BTreeSet<DerivationId>,
}

/// Callers read this before they clear anything that can make outputs present, such as an
/// upstream hold. That clear can remove completeness and runtime dependents then become
/// incomplete.
pub async fn read_output_completeness(
    txn: &DatabaseTransaction,
    content: &StoreContentToRetire,
) -> Result<Option<RetireOutputs>, DbErr> {
    let hashes = content.store_hashes_of_touched_cached_paths(txn).await?;
    if hashes.is_empty() {
        return Ok(None);
    }

    txn.execute_raw(LOCK_CACHED_PATHS.bind([hashes.clone().into()]))
        .await?;
    let cached_path_ids = content.cached_path_ids(txn).await?;
    let graph_hashes = content
        .store_hashes_without_cached_path_after_retire(txn)
        .await?;

    Ok(Some(RetireOutputs {
        cached_path_ids,
        removed_path_hashes: hashes,
        ..read_output_completeness_without_cached_paths(txn, &graph_hashes).await?
    }))
}

pub async fn read_output_completeness_without_cached_paths(
    txn: &DatabaseTransaction,
    graph_hashes: &[String],
) -> Result<RetireOutputs, DbErr> {
    let owners = crate::graph::walk_completeness::clear_inputs_recorded_for_store_path_hashes(
        txn,
        graph_hashes,
    )
    .await?;
    let gone = crate::graph::reachability::producers_of_hashes(txn, graph_hashes).await?;
    let was_complete: BTreeSet<DerivationId> =
        complete_among(txn, &gone).await?.into_iter().collect();

    Ok(RetireOutputs {
        cached_path_ids: Vec::new(),
        removed_path_hashes: Vec::new(),
        owners,
        gone,
        was_complete,
    })
}

impl RetireOutputs {
    pub async fn retire_outputs(self, txn: &DatabaseTransaction) -> Result<Retired, DbErr> {
        let unreferenced_cached_path_object_storage_keys: Vec<String> =
            if self.cached_path_ids.is_empty() {
                Vec::new()
            } else {
                txn.query_all_raw(
                    DELETE_CACHED_PATHS_BY_ID_RETURNING_UNREFERENCED_OBJECT_KEYS
                        .bind([cached_path_ids_value(&self.cached_path_ids)]),
                )
                .await?
                .iter()
                .filter_map(|r| r.try_get::<String>("", "nar_object_storage_key").ok())
                .collect()
            };
        let mut released = crate::graph::store_path_references::delete_unowned_referrer_references(
            txn,
            &self.removed_path_hashes,
        )
        .await?;

        let lost = recompute_completeness_changes(
            txn,
            &self.gone,
            &self.was_complete,
            &self.removed_path_hashes,
        )
        .await?;
        released.extend(self.removed_path_hashes);
        released.sort_unstable();
        released.dedup();
        crate::graph::store_path_references::delete_unreferenced_closure_completeness(
            txn, &released,
        )
        .await?;
        let mut transitions =
            retire_shared_builds(txn, &self.gone, &lost.incomplete, &self.owners).await?;
        transitions.extend(lost.build_status_transitions);

        Ok(Retired {
            unreferenced_cached_path_object_storage_keys,
            incomplete: lost.incomplete,
            transitions,
        })
    }
}

pub(crate) async fn lost_completeness(
    txn: &DatabaseTransaction,
    changed_shared_build_derivation_ids: &[DerivationId],
    was_complete: &BTreeSet<DerivationId>,
) -> Result<Seeded, DbErr> {
    recompute_completeness_changes(txn, changed_shared_build_derivation_ids, was_complete, &[])
        .await
}

async fn retire_shared_builds(
    txn: &DatabaseTransaction,
    gone: &[DerivationId],
    incomplete: &[DerivationId],
    owners: &[DerivationId],
) -> Result<Vec<crate::status::TransitionChange>, DbErr> {
    let mut scope = gone.to_vec();
    scope.extend_from_slice(incomplete);
    scope.extend_from_slice(owners);
    scope.sort_unstable();
    scope.dedup();

    let lock = lock_shared_builds(txn, &scope).await?;
    let mut transitions = crate::graph::can_start::lost_fetchability(&lock).await?;

    transitions.extend(reset_uncached_producers(txn, gone).await?);
    transitions.extend(crate::graph::can_start::unpromote_ungated(txn, owners).await?);

    Ok(transitions)
}

pub(crate) async fn reset_uncached_producers(
    txn: &DatabaseTransaction,
    producers: &[DerivationId],
) -> Result<Vec<crate::status::TransitionChange>, DbErr> {
    if producers.is_empty() {
        return Ok(Vec::new());
    }

    let mut reset = crate::graph::promotion::returned_transitions(
        txn.query_all_raw(RESET_UNCACHED_PRODUCERS.bind([ids(producers)]))
            .await?,
    );
    let thawed: Vec<DerivationId> = reset.iter().map(|c| c.derivation).collect();
    if !thawed.is_empty() {
        let thawed_lock = crate::graph::can_start::lock_seed_shared_builds(txn, &thawed).await?;
        crate::graph::can_start::seed_blocking_deps(&thawed_lock).await?;
        reset.extend(crate::graph::can_start::settle_created(txn, &thawed).await?);
    }

    Ok(reset)
}

pub async fn reset_builds_without_output_paths<C>(
    db: &C,
    producers: &[DerivationId],
) -> Result<Vec<crate::status::TransitionChange>, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    if producers.is_empty() {
        return Ok(Vec::new());
    }

    let txn = db.begin().await?;
    let _lock = lock_shared_builds(&txn, producers).await?;
    let reset = reset_uncached_producers(&txn, producers).await?;
    txn.commit().await?;

    Ok(reset)
}

pub async fn recount_missing_runtime_deps<C>(db: &C) -> Result<u64, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction> + crate::HasOpenTransaction,
{
    crate::graph::walks::recount_if_drifted(
        db,
        &RECHECK_MISSING_RUNTIME_DEPS_COUNTER_DRIFT,
        &RECOUNT_MISSING_RUNTIME_DEPS,
    )
    .await
}

pub async fn recount_all_missing_runtime_deps<C>(db: &C) -> Result<u64, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction> + crate::HasOpenTransaction,
{
    let walk = crate::graph::walks::begin_walk(db, &RECOUNT_MISSING_RUNTIME_DEPS).await?;
    let changed = walk
        .execute_raw(RECOUNT_MISSING_RUNTIME_DEPS.stmt())
        .await?
        .rows_affected();
    walk.commit().await?;

    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn complete_output_hashes_drop_hash_also_produced_by_incomplete_build_of_other_derivation()
     {
        let evaluation = EvaluationId::now_v7();
        let shared_hash = "5".repeat(32);
        let first = format!("/nix/store/{}-first.drv", "a".repeat(32));
        let second = format!("/nix/store/{}-second.drv", "b".repeat(32));
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation)
            .derivation(&first)
            .inputs_recorded()
            .output(&shared_hash)
            .job()
            .cached_output(&first)
            .mark_cached_path_built_by_team_worker()
            .derivation(&second)
            .inputs_recorded()
            .output(&shared_hash)
            .job()
            .into_database()
            .await;
        let requested = [shared_hash.clone(), "8".repeat(32)];
        let reported_while_both_builds_complete =
            complete_output_hashes(&db.connection(), evaluation, &requested)
                .await
                .expect("The selection ran.");
        let second_id = db.id_of(&second).await;
        db.execute(&format!(
            "UPDATE derivation_build SET missing_runtime_deps = 1 WHERE derivation = '{second_id}'"
        ))
        .await;
        let reported_while_second_build_incomplete =
            complete_output_hashes(&db.connection(), evaluation, &requested)
                .await
                .expect("The selection ran.");
        db.finish().await;
        assert_eq!(
            (
                reported_while_both_builds_complete,
                reported_while_second_build_incomplete
            ),
            (vec![shared_hash], Vec::<String>::new()),
            "A stored output hash is complete only while every build that produces it is complete."
        );
    }

    #[tokio::test]
    async fn seed_leaves_an_unchanged_recounted_row_unwritten_and_still_reports_a_fresh_one() {
        let [dependency, parent, landed] =
            ["c", "d", "f"].map(|c| format!("/nix/store/{}-runtime-seed.drv", c.repeat(32)));
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&dependency)
            .inputs_recorded()
            .output(&"7".repeat(32))
            .derivation(&parent)
            .inputs_recorded()
            .output(&"8".repeat(32))
            .runtime_depends_on(&dependency)
            .derivation(&landed)
            .inputs_recorded()
            .output(&"6".repeat(32))
            .job()
            .cached_output(&landed)
            .mark_cached_path_built_by_team_worker()
            .into_database()
            .await;
        let parent_id = db.id_of(&parent).await;
        let landed_id = db.id_of(&landed).await;
        db.execute(&format!(
            "UPDATE derivation_build SET missing_runtime_deps = 5 WHERE derivation = '{parent_id}'"
        ))
        .await;
        let row_version = format!(
            "SELECT xmin::text || ctid::text FROM derivation_build WHERE derivation = '{parent_id}'"
        );
        let connection = db.connection();
        let mut counts = Vec::new();
        let mut versions = Vec::new();
        for _ in 0..2 {
            let txn = connection.begin().await.unwrap();
            let lock = crate::graph::can_start::lock_seed_shared_builds(&txn, &[parent_id])
                .await
                .unwrap();
            seed_runtime_deps(&lock, &[], &[]).await.unwrap();
            txn.commit().await.unwrap();
            counts.push(db.shared_build(&parent).await.missing_runtime_deps);
            versions.extend(db.texts(&row_version).await);
        }
        let txn = connection.begin().await.unwrap();
        let lock = crate::graph::can_start::lock_seed_shared_builds(&txn, &[landed_id])
            .await
            .unwrap();
        let fresh = seed_runtime_deps(&lock, &[landed_id], &[]).await.unwrap();
        txn.commit().await.unwrap();
        db.finish().await;

        assert_eq!(counts, [1, 1]);
        assert_eq!(versions[0], versions[1]);
        assert_eq!(fresh.complete, vec![landed_id]);
    }

    const NOT_PRESENT: &str = "1";
    const BUILD_ONLY_NOT_PRESENT: &str = "2";
    const WAITING_PARENT: &str = "3";
    const GRANDPARENT: &str = "4";

    async fn runtime_chain_over_a_missing_dependency() -> gradient_fixtures::database::TestDatabase
    {
        let path = |c: &str| format!("/nix/store/{}-chain.drv", c.repeat(32));
        let hash = |c: &str| c.repeat(32);
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&path(NOT_PRESENT))
            .output(&hash(NOT_PRESENT))
            .derivation(&path(BUILD_ONLY_NOT_PRESENT))
            .output(&hash(BUILD_ONLY_NOT_PRESENT))
            .derivation(&path(WAITING_PARENT))
            .output(&hash(WAITING_PARENT))
            .cached_path(&hash(WAITING_PARENT), "parent")
            .runtime_depends_on(&path(NOT_PRESENT))
            .depends_on(&path(BUILD_ONLY_NOT_PRESENT))
            .derivation(&path(GRANDPARENT))
            .output(&hash(GRANDPARENT))
            .cached_path(&hash(GRANDPARENT), "grandparent")
            .runtime_depends_on(&path(WAITING_PARENT))
            .into_database()
            .await;
        db.execute("UPDATE derivation_build SET missing_runtime_deps = 5")
            .await;

        db
    }

    async fn counters(db: &gradient_fixtures::database::TestDatabase) -> [i32; 4] {
        let mut counters = [0; 4];
        for (counter, c) in counters.iter_mut().zip([
            NOT_PRESENT,
            BUILD_ONLY_NOT_PRESENT,
            WAITING_PARENT,
            GRANDPARENT,
        ]) {
            let path = format!("/nix/store/{}-chain.drv", c.repeat(32));
            *counter = db.shared_build(&path).await.missing_runtime_deps;
        }

        counters
    }

    #[tokio::test]
    async fn recount_repairs_corrupted_missing_runtime_deps_by_counting_runtime_edges_from_not_present_dependencies_upward_through_incomplete_dependents()
     {
        let db = runtime_chain_over_a_missing_dependency().await;

        let rewritten = recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        let repaired = counters(&db).await;
        let rewritten_again = recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        db.finish().await;

        assert_eq!((rewritten, repaired), (4, [0, 0, 1, 1]));
        assert_eq!(rewritten_again, 0);
    }

    #[tokio::test]
    async fn mutual_missing_paths_keep_waiting_after_drift_recount_and_clear_on_unconditional_recount()
     {
        let (first, second) = ("5".repeat(32), "6".repeat(32));
        let path = |c: &str| format!("/nix/store/{}-chain.drv", c.repeat(32));
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&path("5"))
            .output(&first)
            .cached_path(&first, "first")
            .derivation(&path("6"))
            .output(&second)
            .cached_path(&second, "second")
            .into_database()
            .await;
        db.execute(&format!(
            "INSERT INTO store_path_reference (referrer, referenced) \
             VALUES ('{first}', '{second}'), ('{second}', '{first}'); \
             INSERT INTO path_closure_completeness (hash, missing_references, is_missing) \
             VALUES ('{first}', 1, true), ('{second}', 1, true) \
             ON CONFLICT (hash) DO UPDATE SET missing_references = 1, is_missing = true; \
             UPDATE derivation_build SET missing_runtime_deps = 1"
        ))
        .await;
        let waiting = "SELECT missing_runtime_deps::text FROM derivation_build";

        recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        let after_drift_check = db.texts(waiting).await;
        recount_all_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        let after_full_recount = db.texts(waiting).await;
        db.finish().await;

        assert_eq!(after_drift_check, ["1", "1"]);
        assert_eq!(after_full_recount, ["0", "0"]);
    }

    #[tokio::test]
    async fn drift_check_detects_zero_counter_with_incomplete_runtime_dependency_and_finds_nothing_on_consistent_database()
     {
        let db = runtime_chain_over_a_missing_dependency().await;
        recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        let grandparent = format!("/nix/store/{}-chain.drv", GRANDPARENT.repeat(32));
        let consistent = recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();

        db.execute(
            "UPDATE derivation_build SET missing_runtime_deps = 0 WHERE missing_runtime_deps = 1",
        )
        .await;
        let rewritten = recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        let repaired = db.shared_build(&grandparent).await.missing_runtime_deps;
        db.finish().await;

        assert_eq!((consistent, rewritten, repaired), (0, 2, 1));
    }

    #[tokio::test]
    async fn drift_check_ignores_unqueued_counter_corruption_then_triggered_runtime_dependency_output_rename_makes_check_recount_dependent_shared_build_and_repair_drift()
     {
        let db = runtime_chain_over_a_missing_dependency().await;
        recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        let grandparent = format!("/nix/store/{}-chain.drv", GRANDPARENT.repeat(32));

        db.execute(
            "UPDATE derivation_build SET missing_runtime_deps = 0 WHERE missing_runtime_deps = 1",
        )
        .await;
        db.execute("DELETE FROM derivation_build_pending_missing_runtime_deps_recheck")
            .await;
        let unqueued = recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();

        db.execute(&format!(
            "UPDATE derivation_output SET name = name || '-renamed' WHERE hash = '{}'",
            NOT_PRESENT.repeat(32)
        ))
        .await;
        let rewritten = recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        let repaired = db.shared_build(&grandparent).await.missing_runtime_deps;
        let rewritten_again = recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        db.finish().await;

        assert_eq!(
            (unqueued, rewritten, repaired, rewritten_again),
            (0, 2, 1, 0)
        );
    }

    #[tokio::test]
    async fn drift_check_with_consistent_counters_and_empty_recheck_queue_repairs_corrupted_counter_for_runtime_dependents_when_dependency_cached_path_deleted_then_queues_dependent_after_new_store_path_reference_and_recounts_the_referrer_path()
     {
        let db = runtime_chain_over_a_missing_dependency().await;
        recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        let grandparent = format!("/nix/store/{}-chain.drv", GRANDPARENT.repeat(32));

        db.execute(
            "UPDATE derivation_build SET missing_runtime_deps = 0 WHERE missing_runtime_deps = 1",
        )
        .await;
        db.execute("DELETE FROM derivation_build_pending_missing_runtime_deps_recheck")
            .await;
        db.execute(&format!(
            "DELETE FROM cached_path WHERE hash = '{}'",
            WAITING_PARENT.repeat(32)
        ))
        .await;
        let rewritten_after_cached_path_delete = recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        let repaired_after_cached_path_delete =
            db.shared_build(&grandparent).await.missing_runtime_deps;

        db.execute("DELETE FROM derivation_build_pending_missing_runtime_deps_recheck")
            .await;
        db.execute(&format!(
            "INSERT INTO store_path_reference (referrer, referenced) VALUES ('{}', '{}')",
            GRANDPARENT.repeat(32),
            NOT_PRESENT.repeat(32)
        ))
        .await;
        let rewritten_after_edge_insert = recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        let repaired_after_edge_insert = db.shared_build(&grandparent).await.missing_runtime_deps;
        db.finish().await;

        assert_eq!(
            (
                rewritten_after_cached_path_delete,
                repaired_after_cached_path_delete,
                rewritten_after_edge_insert,
                repaired_after_edge_insert
            ),
            (2, 1, 1, 1)
        );
    }

    async fn settled_reference_cycle(
        start_missing: &[bool],
        references_absent_path: bool,
    ) -> (Vec<String>, Vec<String>, Seeded) {
        let digits = ["5", "6", "7"];
        let path = |c: &str| format!("/nix/store/{}-chain.drv", c.repeat(32));
        let mut shape = gradient_fixtures::shape::shape().evaluation(EvaluationId::now_v7());
        for digit in &digits[..start_missing.len()] {
            shape = shape
                .derivation(&path(digit))
                .output(&digit.repeat(32))
                .cached_path(&digit.repeat(32), "cycle");
        }
        let db = shape
            .derivation(&path("8"))
            .output(&"8".repeat(32))
            .into_database()
            .await;
        for (index, missing) in start_missing.iter().enumerate() {
            let next = (index + 1) % start_missing.len();
            db.execute(&format!(
                "INSERT INTO store_path_reference (referrer, referenced) VALUES ('{referrer}', '{referenced}'); \
                 INSERT INTO path_closure_completeness (hash, missing_references, is_missing) \
                 VALUES ('{referrer}', {next_missing}, {missing}) \
                 ON CONFLICT (hash) DO UPDATE SET missing_references = excluded.missing_references, is_missing = excluded.is_missing",
                referrer = digits[index].repeat(32),
                referenced = digits[next].repeat(32),
                next_missing = i32::from(start_missing[next]),
            ))
            .await;
        }
        if references_absent_path {
            db.execute(&format!(
                "INSERT INTO store_path_reference (referrer, referenced) VALUES ('{}', '{}')",
                "5".repeat(32),
                "8".repeat(32)
            ))
            .await;
        }
        db.execute(
            "UPDATE path_closure_completeness SET is_missing = true WHERE hash = repeat('8', 32); \
             UPDATE derivation_build b SET missing_runtime_deps = 1 \
             FROM derivation_output o JOIN path_closure_completeness pc ON pc.hash = o.hash \
             WHERE o.derivation = b.derivation AND pc.missing_references > 0",
        )
        .await;

        let connection = db.connection();
        let txn = connection.begin().await.unwrap();
        txn.execute_unprepared("SET LOCAL statement_timeout = '10s'")
            .await
            .unwrap();
        let hashes: Vec<String> = digits.iter().map(|digit| digit.repeat(32)).collect();
        let settled = settle_store_paths(&txn, &hashes[..start_missing.len()])
            .await
            .expect("The recount ends on a reference cycle.");
        txn.commit().await.unwrap();
        let paths = db
            .texts(
                "SELECT left(hash, 1) || ' ' || missing_references || ' ' || is_missing \
                 FROM path_closure_completeness WHERE hash < repeat('8', 32) ORDER BY hash",
            )
            .await;
        let builds = db
            .texts(
                "SELECT b.missing_runtime_deps::text FROM derivation_build b \
                 JOIN derivation_output o ON o.derivation = b.derivation \
                 WHERE o.hash < repeat('8', 32) ORDER BY o.hash",
            )
            .await;
        db.finish().await;

        (paths, builds, settled)
    }

    #[tokio::test]
    async fn settle_clears_two_stored_paths_that_reference_each_other_from_every_start_state() {
        for start in [[true, true], [true, false], [false, true], [false, false]] {
            let (paths, builds, settled) = settled_reference_cycle(&start, false).await;

            assert_eq!(paths, ["5 0 false", "6 0 false"], "{start:?}");
            assert_eq!(builds, ["0", "0"], "{start:?}");
            assert_eq!(
                (settled.complete.len(), settled.incomplete.len()),
                (start.iter().filter(|missing| **missing).count(), 0),
                "{start:?}"
            );
        }
    }

    #[tokio::test]
    async fn settle_clears_a_cycle_of_three_stored_paths_from_every_start_state() {
        for bits in 0..8 {
            let start = [bits & 1 != 0, bits & 2 != 0, bits & 4 != 0];
            let (paths, builds, _) = settled_reference_cycle(&start, false).await;

            assert_eq!(paths, ["5 0 false", "6 0 false", "7 0 false"], "{start:?}");
            assert_eq!(builds, ["0", "0", "0"], "{start:?}");
        }
    }

    #[tokio::test]
    async fn settle_keeps_a_reference_cycle_waiting_for_an_absent_path() {
        for bits in 0..8 {
            let start = [bits & 1 != 0, bits & 2 != 0, bits & 4 != 0];
            let (paths, builds, settled) = settled_reference_cycle(&start, true).await;

            assert_eq!(paths, ["5 2 true", "6 1 true", "7 1 true"], "{start:?}");
            assert_eq!(builds, ["1", "1", "1"], "{start:?}");
            assert!(settled.complete.is_empty(), "{start:?}");
        }
    }

    #[tokio::test]
    async fn settle_store_paths_limits_work_mem_to_4mb() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        let txn = connection.begin().await.unwrap();
        txn.execute_unprepared(crate::graph::walks::WALK_WORK_MEM)
            .await
            .unwrap();

        settle_store_paths(&txn, &["5".repeat(32)]).await.unwrap();

        txn.execute_unprepared("DO $$ BEGIN ASSERT current_setting('work_mem') = '4MB'; END $$")
            .await
            .unwrap();
        txn.rollback().await.unwrap();
        db.finish().await;
    }
}
