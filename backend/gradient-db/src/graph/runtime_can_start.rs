/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The seed cannot read the transition off the row it is writing.
//! The commit making an output present wrote `cached_path` one statement earlier.
//! `freshly_present` is the caller's record of that transition, read under the shared build key taken before its write.
//! A freshly present dependency still counts as missing for a referrer in the same seed, since its own ripple subtracts it.
//! A re-push of an already backed path must not count as fresh.

use std::collections::{BTreeMap, BTreeSet};

use gradient_entity::build::BuildStatus;
use gradient_types::{CachedPathId, DerivationId, EvaluationId};
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, QueryResult, TransactionTrait};

use crate::graph::can_start::{SeedLock, ids, lock_shared_builds};
use crate::graph::predicates::{
    content_variant_trusted_by_all_projects_with_live_job_on_shared_build,
    incomplete_shared_builds_sql, shared_build_complete_predicate, shared_builds_not_present_sql,
};
use crate::sql::StatusWrite;
use crate::store_path_content_variant_trust::project_trusts_content_variant_exists_sql;

fn seed_sql() -> String {
    format!(
        "WITH s(derivation, fresh) AS (SELECT * FROM unnest($1::uuid[], $2::bool[])) \
         UPDATE derivation_build db SET missing_runtime_deps = x.n \
         FROM (SELECT b.id, ({was_complete} AND NOT s.fresh) AS was_complete, \
                      (SELECT count(*) FROM derivation_dependency e \
                         JOIN derivation_build dep ON dep.derivation = e.dependency \
                         LEFT JOIN s landed ON landed.derivation = e.dependency AND landed.fresh \
                        WHERE e.derivation = b.derivation AND e.kind IN (1, 2) \
                          AND NOT ({dep_complete} AND landed.derivation IS NULL))::int AS n, \
                      s.fresh \
               FROM s JOIN derivation_build b ON b.derivation = s.derivation) x \
         WHERE db.id = x.id AND (db.missing_runtime_deps <> x.n OR x.fresh) \
         RETURNING db.derivation, x.was_complete, {complete} AS complete",
        was_complete = shared_build_complete_predicate("b"),
        dep_complete = shared_build_complete_predicate("dep"),
        complete = shared_build_complete_predicate("db"),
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

fn runtime_dependents_counted(set: &str) -> String {
    format!(
        "counts AS (\
             SELECT s.derivation, count(*)::int AS n FROM {set} u, \
             LATERAL (SELECT e.derivation FROM derivation_dependency e \
                      WHERE e.dependency = u.derivation AND e.kind IN (1, 2) OFFSET 0) s \
             GROUP BY s.derivation)"
    )
}

fn recount_sql() -> String {
    format!(
        "WITH RECURSIVE {incomplete}, {counts} \
         UPDATE derivation_build db SET missing_runtime_deps = coalesce(c.n, 0) \
         FROM derivation_build b LEFT JOIN counts c ON c.derivation = b.derivation \
         WHERE db.id = b.id AND b.missing_runtime_deps <> coalesce(c.n, 0)",
        incomplete = crate::graph::walks::bounded_dependency_closure_cte_body(
            "incomplete",
            &shared_builds_not_present_sql(),
            crate::graph::walks::ClosureDirection::WantedBy,
            "e.kind IN (1, 2)",
            None,
        ),
        counts = runtime_dependents_counted("incomplete"),
    )
}

fn recheck_missing_runtime_deps_counter_drift_sql() -> String {
    format!(
        "WITH queued AS (\
             DELETE FROM derivation_build_pending_missing_runtime_deps_recheck RETURNING derivation), \
         rechecked AS MATERIALIZED (\
             SELECT db.derivation, db.missing_runtime_deps FROM (\
                 SELECT derivation FROM queued \
                 UNION \
                 SELECT s.derivation FROM (SELECT DISTINCT derivation FROM queued) q, \
                 LATERAL (SELECT e.derivation FROM derivation_dependency e \
                          WHERE e.dependency = q.derivation AND e.kind IN (1, 2) OFFSET 0) s) r \
             JOIN derivation_build db ON db.derivation = r.derivation), \
         incomplete AS MATERIALIZED ({incomplete}), \
         {counts} \
         SELECT 1 FROM rechecked r \
         LEFT JOIN counts c ON c.derivation = r.derivation \
         WHERE r.missing_runtime_deps <> coalesce(c.n, 0) \
         LIMIT 1",
        incomplete = incomplete_shared_builds_sql(),
        counts = runtime_dependents_counted("incomplete"),
    )
}

crate::sql_fn! {
    SEED_MISSING_RUNTIME_DEPS = seed_sql,
        params = [DerivationIds(64), Bools(false, 64)],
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

    RIPPLE_MISSING_RUNTIME_DEPS = "SELECT derivation FROM ripple_missing_runtime_deps($1::uuid[], $2::bool) AS r(derivation)",
        params = [DerivationIds(64), Bool(true)],
        tier = Bulk;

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
) -> Result<Seeded, DbErr> {
    let txn = lock.txn;
    let mut seed: BTreeMap<DerivationId, bool> =
        lock.derivations.iter().map(|d| (*d, false)).collect();
    seed.extend(freshly_present.iter().map(|d| (*d, true)));
    if seed.is_empty() {
        return Ok(Seeded::default());
    }

    let sorted: Vec<DerivationId> = seed.keys().copied().collect();
    let fresh: Vec<bool> = seed.values().copied().collect();
    let rows = txn
        .query_all_raw(SEED_MISSING_RUNTIME_DEPS.bind([ids(&sorted), fresh.into()]))
        .await?;

    let mut moved = Seeded::default();
    for row in &rows {
        let (Ok(derivation), Ok(was_complete), Ok(complete)) = (
            row.try_get::<uuid::Uuid>("", "derivation"),
            row.try_get::<bool>("", "was_complete"),
            row.try_get::<bool>("", "complete"),
        ) else {
            continue;
        };

        match (was_complete, complete) {
            (false, true) => moved.complete.push(DerivationId::new(derivation)),
            (true, false) => moved.incomplete.push(DerivationId::new(derivation)),
            _ => {}
        }
    }

    let gained = moved.complete.clone();
    let lost = moved.incomplete.clone();
    moved
        .complete
        .extend(ripple_shared_builds_complete(txn, gained).await?);
    moved
        .incomplete
        .extend(ripple_shared_builds_incomplete(txn, lost).await?);

    Ok(moved)
}

pub async fn ripple_shared_builds_complete(
    txn: &DatabaseTransaction,
    frontier: Vec<DerivationId>,
) -> Result<Vec<DerivationId>, DbErr> {
    ripple(txn, frontier, true).await
}

pub async fn ripple_shared_builds_incomplete(
    txn: &DatabaseTransaction,
    frontier: Vec<DerivationId>,
) -> Result<Vec<DerivationId>, DbErr> {
    ripple(txn, frontier, false).await
}

async fn ripple(
    txn: &DatabaseTransaction,
    mut frontier: Vec<DerivationId>,
    down: bool,
) -> Result<Vec<DerivationId>, DbErr> {
    if frontier.is_empty() {
        return Ok(Vec::new());
    }
    frontier.sort_unstable();
    frontier.dedup();

    Ok(derivation_ids(
        &txn.query_all_raw(RIPPLE_MISSING_RUNTIME_DEPS.bind([ids(&frontier), down.into()]))
            .await?,
    ))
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

        let incomplete = lost_completeness(txn, &self.gone, &self.was_complete).await?;
        let transitions = retire_shared_builds(txn, &self.gone, &incomplete, &self.owners).await?;

        Ok(Retired {
            unreferenced_cached_path_object_storage_keys,
            incomplete,
            transitions,
        })
    }
}

pub(crate) async fn lost_completeness(
    txn: &DatabaseTransaction,
    changed_shared_build_derivation_ids: &[DerivationId],
    was_complete: &BTreeSet<DerivationId>,
) -> Result<Vec<DerivationId>, DbErr> {
    let candidates: Vec<DerivationId> = changed_shared_build_derivation_ids
        .iter()
        .copied()
        .filter(|d| was_complete.contains(d))
        .collect();
    let still: BTreeSet<DerivationId> = complete_among(txn, &candidates)
        .await?
        .into_iter()
        .collect();
    let lost: Vec<DerivationId> = candidates
        .into_iter()
        .filter(|d| !still.contains(d))
        .collect();

    let mut incomplete = lost.clone();
    incomplete.extend(ripple_shared_builds_incomplete(txn, lost).await?);

    Ok(incomplete)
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

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::{mock_db, raw_statements};
    use sea_orm::Value;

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
            .derivation(&parent)
            .inputs_recorded()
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
            seed_runtime_deps(&lock, &[]).await.unwrap();
            txn.commit().await.unwrap();
            counts.push(db.shared_build(&parent).await.missing_runtime_deps);
            versions.extend(db.texts(&row_version).await);
        }
        let txn = connection.begin().await.unwrap();
        let lock = crate::graph::can_start::lock_seed_shared_builds(&txn, &[landed_id])
            .await
            .unwrap();
        let fresh = seed_runtime_deps(&lock, &[landed_id]).await.unwrap();
        txn.commit().await.unwrap();
        db.finish().await;

        assert_eq!(counts, [1, 1]);
        assert_eq!(versions[0], versions[1]);
        assert_eq!(fresh.complete, vec![landed_id]);
    }

    fn seed_row(id: DerivationId, was_complete: bool, complete: bool) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("derivation".to_owned(), Value::from(id.into_inner())),
            ("was_complete".to_owned(), Value::from(was_complete)),
            ("complete".to_owned(), Value::from(complete)),
        ])
    }

    fn flag_row(id: DerivationId, flag: &str, value: bool) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("derivation".to_owned(), Value::from(id.into_inner())),
            (flag.to_owned(), Value::from(value)),
        ])
    }

    fn none() -> Vec<BTreeMap<String, Value>> {
        Vec::new()
    }

    fn ripple_fn() -> &'static str {
        gradient_migration::function_sql("ripple_missing_runtime_deps")
    }

    #[tokio::test]
    async fn only_a_shared_build_the_seed_flipped_ripples() {
        let settled = DerivationId::now_v7();
        let flipped = DerivationId::now_v7();
        let parent = DerivationId::now_v7();
        let db = mock_db()
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .append_query_results([vec![
                seed_row(settled, true, true),
                seed_row(flipped, false, true),
            ]])
            .append_query_results([vec![flag_row(parent, "complete", true)]])
            .into_connection();

        let txn = db.begin().await.unwrap();
        let lock = crate::graph::can_start::lock_seed_shared_builds(&txn, &[settled, flipped])
            .await
            .unwrap();
        let moved = seed_runtime_deps(&lock, &[]).await.unwrap();
        txn.commit().await.unwrap();

        assert_eq!(moved.complete, vec![flipped, parent]);
        assert!(moved.incomplete.is_empty());
        let log = raw_statements(db.into_transaction_log());
        let ripples: Vec<String> = log
            .iter()
            .filter(|s| {
                s.sql
                    .contains("FROM ripple_missing_runtime_deps($1::uuid[], $2::bool)")
            })
            .map(|s| format!("{:?}", s.values))
            .collect();
        assert!(
            ripples[0].contains(&flipped.into_inner().to_string())
                && !ripples[0].contains(&settled.into_inner().to_string())
                && ripples[0].contains("Bool(Some(true))"),
            "the settled row must not ripple, and a seed ripples down: {}",
            ripples[0]
        );
    }

    #[tokio::test]
    async fn a_freshly_present_shared_build_ripples_though_the_row_reads_complete_throughout() {
        let landed = DerivationId::now_v7();
        let db = mock_db()
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .append_query_results([vec![seed_row(landed, false, true)]])
            .append_query_results([none()])
            .into_connection();

        let txn = db.begin().await.unwrap();
        let lock = crate::graph::can_start::lock_seed_shared_builds(&txn, &[landed])
            .await
            .unwrap();
        let moved = seed_runtime_deps(&lock, &[landed]).await.unwrap();
        txn.commit().await.unwrap();

        assert_eq!(moved.complete, vec![landed]);
    }

    #[test]
    fn the_ripple_flips_on_the_module_predicates() {
        assert!(
            ripple_fn().contains(&format!(
                "CASE WHEN down THEN {}",
                shared_build_complete_predicate("db")
            )),
            "{}",
            ripple_fn()
        );
        assert!(
            ripple_fn().contains(&format!(
                "ELSE (db.missing_runtime_deps = c.n AND {})",
                crate::graph::predicates::present_value("db")
            )),
            "{}",
            ripple_fn()
        );
        assert_eq!(
            ripple_fn().matches("derivation_dependency").count(),
            ripple_fn().matches("kind IN (1, 2)").count(),
            "every edge the ripple counts is a runtime dependency: {}",
            ripple_fn()
        );
    }

    #[tokio::test]
    async fn a_retire_ripples_incompleteness_up_from_what_was_complete() {
        let gone = DerivationId::now_v7();
        let parent = DerivationId::now_v7();
        let db = mock_db()
            .append_query_results([vec![flag_row(parent, "was_complete", true)]])
            .into_connection();

        let txn = db.begin().await.unwrap();
        let reached = ripple_shared_builds_incomplete(&txn, vec![gone])
            .await
            .unwrap();
        txn.commit().await.unwrap();

        assert_eq!(reached, vec![parent]);
        let log = raw_statements(db.into_transaction_log());
        let up = log
            .iter()
            .find(|s| s.sql.contains("FROM ripple_missing_runtime_deps("))
            .expect("the retire ripples up");
        let values = format!("{:?}", up.values);
        assert!(
            values.contains(&gone.into_inner().to_string()) && values.contains("Bool(Some(false))"),
            "{values}"
        );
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
    async fn drift_check_with_consistent_counters_and_empty_recheck_queue_repairs_corrupted_counter_for_runtime_dependents_when_dependency_cached_path_deleted_then_queues_dependent_after_new_runtime_dependency_edge_and_repairs_counter_to_two()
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
            "INSERT INTO derivation_dependency (derivation, dependency, kind) \
             SELECT parent.id, dependency.id, 1 FROM derivation parent, derivation dependency \
             WHERE parent.hash = '{}' AND dependency.hash = '{}'",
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
            (2, 1, 1, 2)
        );
    }

    #[tokio::test]
    async fn drift_check_counts_a_runtime_dependency_without_outputs_as_incomplete() {
        let db = runtime_chain_over_a_missing_dependency().await;
        recount_missing_runtime_deps(&db.connection())
            .await
            .unwrap();
        let queue_waiting_parent = format!(
            "DELETE FROM derivation_build_pending_missing_runtime_deps_recheck; \
             INSERT INTO derivation_build_pending_missing_runtime_deps_recheck (derivation) \
             SELECT id FROM derivation WHERE hash = '{}'",
            WAITING_PARENT.repeat(32)
        );
        let drifted = async || {
            db.connection()
                .query_one_raw(RECHECK_MISSING_RUNTIME_DEPS_COUNTER_DRIFT.stmt())
                .await
                .unwrap()
                .is_some()
        };

        db.execute(&format!(
            "DELETE FROM derivation_output WHERE hash = '{}'",
            NOT_PRESENT.repeat(32)
        ))
        .await;
        db.execute(&queue_waiting_parent).await;
        let drifted_with_outputless_dependency = drifted().await;
        db.execute(&format!(
            "UPDATE derivation_build SET missing_runtime_deps = 0 \
             WHERE derivation = (SELECT id FROM derivation WHERE hash = '{}')",
            WAITING_PARENT.repeat(32)
        ))
        .await;
        db.execute(&queue_waiting_parent).await;
        let drifted_after_corruption = drifted().await;
        db.finish().await;

        assert_eq!(
            (drifted_with_outputless_dependency, drifted_after_corruption),
            (false, true)
        );
    }
}
