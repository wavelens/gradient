/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::graph::predicates::{builds_with_unneeded_output_predicate, fetchable_predicate};
use crate::graph::promotion::{returned_derivations, returned_transitions};
use crate::sql::StatusWrite;
use crate::status::TransitionChange;

use super::lock::{SeedLock, SharedBuildLock, ids, lock_shared_builds};
use super::need::{settle_need, update_need};
use super::queue::promote;
use gradient_entity::build::BuildStatus;
use gradient_types::DerivationId;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, QueryResult, TransactionTrait};
use std::sync::LazyLock;

/// Left joins count a dependency without a shared build row as blocking.
/// Inner joins fail open and start a dispatch against a missing input.
/// Runtime-only edges are no build inputs and belong to `missing_runtime_deps`.
pub(super) fn blocking_dependency_count(alias: &str) -> String {
    format!(
        "(SELECT count(*) FROM derivation_dependency e \
         LEFT JOIN derivation_build dep ON dep.derivation = e.dependency \
         WHERE e.derivation = {alias}.derivation AND e.kind IN (0, 2) \
           AND (dep.derivation IS NULL OR NOT dep.fetchable OR {unneeded} \
                OR (dep.last_unblocked_parent_id IS NOT NULL \
                    AND e.derivation > dep.last_unblocked_parent_id)))",
        unneeded = builds_with_unneeded_output_predicate("e", "dep"),
    )
}

pub(super) static SEED_BLOCKING_DEPS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE derivation_build db SET blocking_deps = {count} \
         WHERE db.derivation = ANY($1::uuid[]) AND db.blocking_deps <> {count}",
        count = blocking_dependency_count("db"),
    )
});

crate::sql_lazy! {
    SEED_BLOCKING_DEPS_QUERY = || SEED_BLOCKING_DEPS.as_str(),
        params = [DerivationIds(64)],
        tier = Bulk;
}

static MARK_FETCHABLE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE derivation_build db SET fetchable = true \
         WHERE db.derivation = ANY($1::uuid[]) AND NOT db.fetchable AND {pred} \
         RETURNING db.derivation",
        pred = fetchable_predicate("db"),
    )
});

crate::sql_lazy! {
    MARK_FETCHABLE_QUERY = || MARK_FETCHABLE.as_str(),
        params = [DerivationIds(64)];
}

static MARK_UNFETCHABLE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE derivation_build db SET fetchable = false, last_unblocked_parent_id = NULL \
         WHERE db.derivation = ANY($1::uuid[]) AND db.fetchable AND NOT {pred} \
         RETURNING db.derivation",
        pred = fetchable_predicate("db"),
    )
});

crate::sql_lazy! {
    MARK_UNFETCHABLE_QUERY = || MARK_UNFETCHABLE.as_str(),
        params = [DerivationIds(64)];
}

const NO_UNBLOCKED_PARENT_ID: &str = "00000000-0000-0000-0000-000000000000";

fn build_blocking_deps_subtraction_sql(ctes_that_define_taken: &str) -> String {
    format!(
        "WITH {ctes_that_define_taken}, \
         moved AS (UPDATE derivation_build d SET blocking_deps = d.blocking_deps - c.n \
                   FROM (SELECT derivation, count(*) AS n FROM taken WHERE blocks \
                         GROUP BY derivation) c \
                   WHERE d.derivation = c.derivation \
                   RETURNING d.derivation, d.blocking_deps = 0 AS startable) \
         SELECT m.derivation, m.startable, NULL::bigint AS taken_edges, \
                NULL::uuid AS last_dependency, NULL::uuid AS last_parent FROM moved m \
         UNION ALL \
         SELECT NULL, NULL, s.n, l.dependency, l.derivation \
         FROM (SELECT count(*) AS n FROM taken) s \
         LEFT JOIN (SELECT dependency, derivation FROM taken \
                    ORDER BY dependency DESC, derivation DESC LIMIT 1) l ON true"
    )
}

fn unblock_parents_sql() -> String {
    build_blocking_deps_subtraction_sql(&format!(
        "taken AS MATERIALIZED (\
           SELECT e.dependency, e.derivation, e.kind IN (0, 2) AND NOT {unneeded} AS blocks \
           FROM derivation_dependency e JOIN derivation_build dep ON dep.derivation = e.dependency \
           WHERE e.dependency = ANY($1::uuid[]) \
           ORDER BY e.dependency, e.derivation LIMIT $2)",
        unneeded = builds_with_unneeded_output_predicate("e", "dep"),
    ))
}

crate::sql_fn! {
    UNBLOCK_PARENTS = unblock_parents_sql,
        params = [DerivationIds(64), Int(250)],
        tier = Bulk;
}

fn set_parents_unblocked_up_to_at_edge_limit_sql() -> String {
    format!(
        "UPDATE derivation_build d SET last_unblocked_parent_id = \
           CASE WHEN d.derivation = $2::uuid THEN $3::uuid \
                ELSE '{NO_UNBLOCKED_PARENT_ID}'::uuid END \
         WHERE d.derivation = ANY($1::uuid[]) AND d.derivation >= $2::uuid"
    )
}

crate::sql_fn! {
    SET_PARENTS_UNBLOCKED_UP_TO_AT_EDGE_LIMIT = set_parents_unblocked_up_to_at_edge_limit_sql,
        params = [DerivationIds(64), DerivationId, DerivationId];
}

fn subtract_dependencies_from_parent_counters_sql() -> String {
    build_blocking_deps_subtraction_sql(&format!(
        "dep AS MATERIALIZED (\
           SELECT derivation, last_unblocked_parent_id, unneeded_outputs FROM derivation_build \
           WHERE derivation = ANY($1::uuid[]) AND last_unblocked_parent_id IS NOT NULL \
             AND fetchable \
           ORDER BY derivation), \
         taken AS MATERIALIZED (\
           SELECT e.dependency, e.derivation, e.kind IN (0, 2) AND NOT {unneeded} AS blocks \
           FROM dep CROSS JOIN LATERAL (\
             SELECT x.dependency, x.derivation, x.kind, x.dependency_outputs \
             FROM derivation_dependency x \
             WHERE x.dependency = dep.derivation AND x.derivation > dep.last_unblocked_parent_id \
             ORDER BY x.derivation LIMIT $2) e \
           ORDER BY e.dependency, e.derivation LIMIT $2)",
        unneeded = builds_with_unneeded_output_predicate("e", "dep"),
    ))
}

crate::sql_fn! {
    SUBTRACT_DEPENDENCIES_FROM_PARENT_COUNTERS = subtract_dependencies_from_parent_counters_sql,
        params = [DerivationIds(64), Int(250)],
        tier = Bulk;
}

crate::sql! {
    UPDATE_LAST_UNBLOCKED_PARENT_ID =
        "UPDATE derivation_build d SET last_unblocked_parent_id = \
           CASE WHEN d.derivation = $2::uuid THEN $3::uuid END \
         WHERE d.derivation = ANY($1::uuid[]) AND d.last_unblocked_parent_id IS NOT NULL \
           AND d.fetchable AND ($2::uuid IS NULL OR d.derivation <= $2::uuid)",
        params = [DerivationIds(64), DerivationId, DerivationId];
}

crate::sql! {
    FETCHABLE_DEPENDENCIES_WITH_BLOCKED_PARENTS =
        "SELECT dep.derivation FROM (\
           SELECT derivation, last_unblocked_parent_id FROM derivation_build \
           WHERE last_unblocked_parent_id IS NOT NULL AND fetchable \
           ORDER BY derivation LIMIT $1) dep \
         LEFT JOIN LATERAL (\
           SELECT 1 FROM derivation_dependency e \
           WHERE e.dependency = dep.derivation AND e.derivation > dep.last_unblocked_parent_id \
           ORDER BY e.derivation LIMIT $1) e ON true \
         ORDER BY dep.derivation LIMIT $1",
        params = [Int(250)];
}

fn parent_build_blocking_dep_count_recount_subquery(alias: &str) -> String {
    format!(
        "(SELECT p.derivation, {count} AS n FROM derivation_build p \
         WHERE p.derivation IN (SELECT e.derivation FROM derivation_dependency e \
                                WHERE e.dependency = ANY($1::uuid[]) AND e.kind IN (0, 2))) {alias}",
        count = blocking_dependency_count("p"),
    )
}

crate::sql! {
    LOCK_PARENT_BUILDS_OF_UNFETCHABLE_DEPENDENCIES_IN_DERIVATION_ID_ORDER =
        "SELECT 1 FROM derivation_build p \
         WHERE p.derivation IN (SELECT e.derivation FROM derivation_dependency e \
                                WHERE e.dependency = ANY($1::uuid[]) AND e.kind IN (0, 2)) \
         ORDER BY p.derivation FOR NO KEY UPDATE",
        params = [DerivationIds(64)],
        tier = Bulk;
}

// Fetchability losses remove the stored output row for the trust check. The code can lose the
// earlier edge state, so parents receive only a recount, not an incremental adjustment. All locks
// acquire the parent row first. Second fetchability changes for another dependency of the same
// parent need to wait for this commit and then recount with the first change visible.
static BLOCK_PARENTS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE derivation_build d \
         SET blocking_deps = c.n, \
             status = CASE WHEN {unqueue} THEN {created} ELSE d.status END, \
             updated_at = CASE WHEN {unqueue} \
                               THEN (now() AT TIME ZONE 'UTC') ELSE d.updated_at END \
         FROM {counted} \
         WHERE d.derivation = c.derivation AND d.blocking_deps <> c.n \
         RETURNING d.derivation, old.status AS from_status, d.status AS to_status",
        counted = parent_build_blocking_dep_count_recount_subquery("c"),
        unqueue = format!(
            "c.n > 0 AND d.status = {queued} AND {not_in_flight}",
            queued = crate::sql::status::from(BuildStatus::UNQUEUE),
            not_in_flight = crate::scheduling::assignment_record::no_open_assignment_predicate(
                &crate::scheduling::assignment_record::build_job_key_sql("d.id")
            ),
        ),
        created = crate::sql::status::to(BuildStatus::UNQUEUE),
    )
});

crate::sql_lazy! {
    BLOCK_PARENTS_QUERY = || BLOCK_PARENTS.as_str(),
        params = [DerivationIds(64)],
        tier = Bulk,
        status_write = StatusWrite::build(BuildStatus::UNQUEUE);
}

#[tracing::instrument(level = "debug", skip_all)]
pub async fn seed_blocking_deps(lock: &SeedLock<'_>) -> Result<u64, DbErr> {
    if lock.derivations.is_empty() {
        return Ok(0);
    }

    Ok(lock
        .txn
        .execute_raw(SEED_BLOCKING_DEPS_QUERY.bind([ids(&lock.derivations)]))
        .await?
        .rows_affected())
}

async fn mark(lock: &SharedBuildLock<'_>, to: bool) -> Result<Vec<DerivationId>, DbErr> {
    if lock.derivations.is_empty() {
        return Ok(Vec::new());
    }

    let query = if to {
        &MARK_FETCHABLE_QUERY
    } else {
        &MARK_UNFETCHABLE_QUERY
    };

    Ok(returned_derivations(
        lock.txn
            .query_all_raw(query.bind([ids(&lock.derivations)]))
            .await?,
    ))
}

pub const MAX_PARENT_EDGES_PER_UNBLOCK: i64 = 250;

#[derive(Debug, Default)]
pub(crate) struct MarkedFetchable {
    pub(crate) marked: Vec<DerivationId>,
    pub(crate) startable: Vec<DerivationId>,
    pub(crate) parents_still_blocked: bool,
}

pub(super) async fn mark_fetchable(lock: &SharedBuildLock<'_>) -> Result<MarkedFetchable, DbErr> {
    mark_fetchable_with_edge_limit(lock, MAX_PARENT_EDGES_PER_UNBLOCK).await
}

pub(super) async fn mark_fetchable_with_edge_limit(
    lock: &SharedBuildLock<'_>,
    limit: i64,
) -> Result<MarkedFetchable, DbErr> {
    let marked = mark(lock, true).await?;
    if marked.is_empty() {
        return Ok(MarkedFetchable::default());
    }

    let batch = read_parent_unblock_rows(
        lock.txn
            .query_all_raw(UNBLOCK_PARENTS.bind([ids(&marked), limit.into()]))
            .await?,
    )?;
    let parents_still_blocked = batch.taken_edges == limit;
    if let Some((dependency, parent)) = batch.last_taken.filter(|_| parents_still_blocked) {
        lock.txn
            .execute_raw(SET_PARENTS_UNBLOCKED_UP_TO_AT_EDGE_LIMIT.bind([
                ids(&marked),
                dependency.into_inner().into(),
                parent.into_inner().into(),
            ]))
            .await?;
    }

    Ok(MarkedFetchable {
        marked,
        startable: batch.startable,
        parents_still_blocked,
    })
}

#[derive(Debug, Default)]
struct ParentUnblockBatch {
    startable: Vec<DerivationId>,
    taken_edges: i64,
    last_taken: Option<(DerivationId, DerivationId)>,
}

fn read_parent_unblock_rows(rows: Vec<QueryResult>) -> Result<ParentUnblockBatch, DbErr> {
    let mut batch = ParentUnblockBatch::default();
    for row in rows {
        let Some(parent) = row.try_get::<Option<uuid::Uuid>>("", "derivation")? else {
            batch.taken_edges = row.try_get("", "taken_edges")?;
            let last_dependency = row.try_get::<Option<uuid::Uuid>>("", "last_dependency")?;
            let last_parent = row.try_get::<Option<uuid::Uuid>>("", "last_parent")?;
            batch.last_taken = last_dependency
                .zip(last_parent)
                .map(|(d, p)| (DerivationId::new(d), DerivationId::new(p)));
            continue;
        };
        if row.try_get::<bool>("", "startable")? {
            batch.startable.push(DerivationId::new(parent));
        }
    }
    Ok(batch)
}

#[derive(Debug, Default)]
pub(super) struct MarkedUnfetchable {
    pub(super) marked: Vec<DerivationId>,
    pub(super) unqueued: Vec<TransitionChange>,
}

pub(super) async fn mark_unfetchable(
    lock: &SharedBuildLock<'_>,
) -> Result<MarkedUnfetchable, DbErr> {
    let marked = mark(lock, false).await?;
    if marked.is_empty() {
        return Ok(MarkedUnfetchable::default());
    }

    lock.txn
        .execute_raw(
            LOCK_PARENT_BUILDS_OF_UNFETCHABLE_DEPENDENCIES_IN_DERIVATION_ID_ORDER
                .bind([ids(&marked)]),
        )
        .await?;
    let rows = lock
        .txn
        .query_all_raw(BLOCK_PARENTS_QUERY.bind([ids(&marked)]))
        .await?;
    let unqueued = returned_transitions(rows)
        .into_iter()
        .filter(|c| c.from != c.to)
        .collect();

    Ok(MarkedUnfetchable { marked, unqueued })
}

#[derive(Debug, Default)]
pub struct FetchableStatusChangesAndNewlyMarkedDerivations {
    pub changes: Vec<TransitionChange>,
    pub marked: Vec<DerivationId>,
    pub parents_still_blocked: bool,
}

#[tracing::instrument(level = "debug", skip_all)]
pub async fn became_fetchable(
    lock: &SharedBuildLock<'_>,
) -> Result<FetchableStatusChangesAndNewlyMarkedDerivations, DbErr> {
    let marked = mark_fetchable(lock).await?;
    let mut changes = promote(lock.txn, &marked.startable).await?;
    if !marked.marked.is_empty() {
        let moved = update_need(lock.txn, &marked.marked).await?;
        changes.extend(settle_need(lock.txn, &moved).await?);
    }

    Ok(FetchableStatusChangesAndNewlyMarkedDerivations {
        changes,
        marked: marked.marked,
        parents_still_blocked: marked.parents_still_blocked,
    })
}

pub async fn advance_fetchable<C>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<FetchableStatusChangesAndNewlyMarkedDerivations, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    if derivations.is_empty() {
        return Ok(FetchableStatusChangesAndNewlyMarkedDerivations::default());
    }

    let txn = crate::graph::walks::reuse_or_begin_transaction(db).await?;
    let lock = lock_shared_builds(&txn, derivations).await?;
    let fetchable = became_fetchable(&lock).await?;
    txn.commit().await?;

    Ok(fetchable)
}

pub async fn unblock_parent_builds<C>(
    db: &C,
    dependencies: &[DerivationId],
) -> Result<FetchableStatusChangesAndNewlyMarkedDerivations, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    unblock_parent_builds_with_edge_limit(db, dependencies, MAX_PARENT_EDGES_PER_UNBLOCK).await
}

async fn unblock_parent_builds_with_edge_limit<C>(
    db: &C,
    dependencies: &[DerivationId],
    limit: i64,
) -> Result<FetchableStatusChangesAndNewlyMarkedDerivations, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let txn = crate::graph::walks::reuse_or_begin_transaction(db).await?;
    let lock = lock_shared_builds(&txn, dependencies).await?;
    let batch = read_parent_unblock_rows(
        lock.txn
            .query_all_raw(
                SUBTRACT_DEPENDENCIES_FROM_PARENT_COUNTERS.bind([ids(dependencies), limit.into()]),
            )
            .await?,
    )?;
    let parents_still_blocked = batch.taken_edges == limit;
    let (dependency, parent) = batch
        .last_taken
        .filter(|_| parents_still_blocked)
        .map(|(d, p)| (d.into_inner(), p.into_inner()))
        .unzip();
    lock.txn
        .execute_raw(UPDATE_LAST_UNBLOCKED_PARENT_ID.bind([
            ids(dependencies),
            dependency.into(),
            parent.into(),
        ]))
        .await?;
    let changes = promote(lock.txn, &batch.startable).await?;
    txn.commit().await?;

    Ok(FetchableStatusChangesAndNewlyMarkedDerivations {
        changes,
        marked: Vec::new(),
        parents_still_blocked,
    })
}

pub async fn find_unblock_dependency_ids<C: ConnectionTrait>(
    db: &C,
) -> Result<Vec<DerivationId>, DbErr> {
    find_unblock_dependency_ids_with_edge_limit(db, MAX_PARENT_EDGES_PER_UNBLOCK).await
}

async fn find_unblock_dependency_ids_with_edge_limit<C: ConnectionTrait>(
    db: &C,
    limit: i64,
) -> Result<Vec<DerivationId>, DbErr> {
    let mut dependencies = returned_derivations(
        db.query_all_raw(FETCHABLE_DEPENDENCIES_WITH_BLOCKED_PARENTS.bind([limit.into()]))
            .await?,
    );
    dependencies.dedup();
    Ok(dependencies)
}

static QUEUE_BUILDS_FOR_STORED_SOURCES: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT DISTINCT db.derivation FROM derivation_input_source s \
         JOIN derivation_build db ON db.derivation = s.derivation \
         WHERE s.hash = ANY($1::text[]) AND db.status = {created}",
        created = crate::sql::status::from(BuildStatus::QUEUE),
    )
});

crate::sql_lazy! {
    QUEUE_BUILDS_FOR_STORED_SOURCES_QUERY = || QUEUE_BUILDS_FOR_STORED_SOURCES.as_str(),
        params = [CachedPathHashes(64)];
}

pub async fn queue_builds_for_stored_sources(
    ctx: &crate::DbContext,
    landed_hashes: &[String],
) -> Result<Vec<TransitionChange>, DbErr> {
    if landed_hashes.is_empty() {
        return Ok(Vec::new());
    }

    let txn = crate::graph::walks::reuse_or_begin_transaction(&ctx.worker_db).await?;
    let rows = txn
        .query_all_raw(QUEUE_BUILDS_FOR_STORED_SOURCES_QUERY.bind([landed_hashes.to_vec().into()]))
        .await?;
    let lock = lock_shared_builds(&txn, &returned_derivations(rows)).await?;
    let changes = promote(lock.txn, &lock.derivations).await?;
    txn.commit().await?;

    Ok(changes)
}

pub async fn lost_fetchability(lock: &SharedBuildLock<'_>) -> Result<Vec<TransitionChange>, DbErr> {
    let MarkedUnfetchable {
        marked,
        mut unqueued,
    } = mark_unfetchable(lock).await?;
    if marked.is_empty() {
        return Ok(unqueued);
    }

    let moved = update_need(lock.txn, &marked).await?;
    unqueued.extend(settle_need(lock.txn, &moved).await?);

    Ok(unqueued)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::graph::can_start::lock::lock_seed_shared_builds;
    use crate::graph::can_start::queue::unpromote_ungated;
    use crate::graph::can_start::test_rows::{drv, exec, transition_row};
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::mock::{empty_db, mock_db, statements};
    use gradient_types::EvaluationId;
    use sea_orm::{DatabaseConnection, Value};
    use std::collections::BTreeMap;

    fn ripple_row(id: DerivationId, startable: bool) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("derivation".to_owned(), Value::from(id.into_inner())),
            ("startable".to_owned(), Value::from(startable)),
        ])
    }

    fn parent_unblock_summary_row(
        taken_edges: i64,
        last: (DerivationId, DerivationId),
    ) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("derivation".to_owned(), Value::Uuid(None)),
            ("startable".to_owned(), Value::Bool(None)),
            ("taken_edges".to_owned(), Value::from(taken_edges)),
            (
                "last_dependency".to_owned(),
                Value::from(last.0.into_inner()),
            ),
            ("last_parent".to_owned(), Value::from(last.1.into_inner())),
        ])
    }

    pub(crate) async fn db_with_unfetchable_cached_derivation<const N: usize>(
        keys: [&str; N],
    ) -> (TestDatabase, [DerivationId; N]) {
        let shape = gradient_fixtures::shape::shape().evaluation(EvaluationId::now_v7());
        let db = keys
            .iter()
            .fold(shape, |shape, key| {
                shape
                    .derivation(&gate_path(key))
                    .output(&key.repeat(32))
                    .build_status(BuildStatus::Completed)
                    .cached_path(&key.repeat(32), key)
            })
            .into_database()
            .await;
        db.execute(
            "UPDATE derivation_build SET fetchable = false, missing_runtime_deps = 0, blocking_deps = 0",
        )
        .await;
        let mut ids = [DerivationId::nil(); N];
        for (id, key) in ids.iter_mut().zip(keys) {
            *id = db.id_of(&gate_path(key)).await;
        }
        ids.sort();
        (db, ids)
    }

    pub(crate) async fn insert_dependent_parent_builds(
        db: &TestDatabase,
        dependency: DerivationId,
        prefix: &str,
        [first, last, step]: [usize; 3],
        kind: i16,
    ) -> Vec<DerivationId> {
        let blocking_deps = i32::from(kind != 1);
        db.execute(&format!(
            "WITH p AS (SELECT ('{prefix}-0000-0000-0000-' || lpad(to_hex(g), 12, '0'))::uuid AS id \
                        FROM generate_series({first}, {last}, {step}) g), \
             d AS (INSERT INTO derivation (id, created_at, hash, name) \
                   SELECT id, now(), replace(id::text, '-', ''), 'parent' FROM p), \
             b AS (INSERT INTO derivation_build (id, derivation, created_at, updated_at, blocking_deps) \
                   SELECT gen_random_uuid(), id, now(), now(), {blocking_deps} FROM p) \
             INSERT INTO derivation_dependency (derivation, dependency, kind) \
             SELECT id, '{dependency}', {kind} FROM p"
        ))
        .await;
        (first..=last)
            .step_by(step)
            .map(|g| {
                DerivationId::new(format!("{prefix}-0000-0000-0000-{g:012x}").parse().unwrap())
            })
            .collect()
    }

    pub(crate) async fn parent_blocking_deps(
        db: &TestDatabase,
        dependency: DerivationId,
    ) -> Vec<i32> {
        db.texts(&format!(
            "SELECT b.blocking_deps::text FROM derivation_dependency e \
             JOIN derivation_build b ON b.derivation = e.derivation \
             WHERE e.dependency = '{dependency}' ORDER BY e.derivation"
        ))
        .await
        .iter()
        .map(|n| n.parse().unwrap())
        .collect()
    }

    async fn dependency_last_unblocked_parent_id(
        db: &TestDatabase,
        dependency: DerivationId,
    ) -> Option<DerivationId> {
        db.texts(&format!(
            "SELECT last_unblocked_parent_id::text FROM derivation_build \
             WHERE derivation = '{dependency}' AND last_unblocked_parent_id IS NOT NULL"
        ))
        .await
        .pop()
        .map(|id| DerivationId::new(id.parse().unwrap()))
    }

    pub(crate) async fn mark_dependency_fetchable_once(
        connection: &DatabaseConnection,
        dependencies: &[DerivationId],
        limit: i64,
    ) -> MarkedFetchable {
        let txn = connection.begin().await.unwrap();
        let lock = lock_shared_builds(&txn, dependencies).await.unwrap();
        let mut marked = mark_fetchable_with_edge_limit(&lock, limit).await.unwrap();
        txn.commit().await.unwrap();
        marked.startable.sort();
        marked
    }

    async fn unblock_dependency(
        connection: &DatabaseConnection,
        dependency: DerivationId,
        limit: i64,
    ) -> FetchableStatusChangesAndNewlyMarkedDerivations {
        unblock_parent_builds_with_edge_limit(connection, &[dependency], limit)
            .await
            .unwrap()
    }

    async fn count_unblock_step_rows_read(
        connection: &DatabaseConnection,
        dependency: DerivationId,
        limit: i64,
    ) -> i64 {
        let rows_read = "SELECT (sum(coalesce(idx_tup_fetch, 0) + coalesce(seq_tup_read, 0)))::bigint \
                         FROM pg_stat_xact_user_tables";
        let txn = connection.begin().await.unwrap();
        let before = crate::test_ctx::count(&txn, rows_read).await;
        unblock_parent_builds_with_edge_limit(&txn, &[dependency], limit)
            .await
            .unwrap();
        let after = crate::test_ctx::count(&txn, rows_read).await;
        txn.commit().await.unwrap();
        after - before
    }

    #[tokio::test]
    async fn a_dependency_with_more_parents_than_the_limit_unblocks_them_in_parent_id_order() {
        let (db, [dependency]) = db_with_unfetchable_cached_derivation(["1"]).await;
        let parents =
            insert_dependent_parent_builds(&db, dependency, "a0000000", [1, 7, 1], 0).await;
        let connection = db.connection();

        let first = mark_dependency_fetchable_once(&connection, &[dependency], 3).await;
        let mut seen = vec![(
            parent_blocking_deps(&db, dependency).await,
            dependency_last_unblocked_parent_id(&db, dependency).await,
            first.parents_still_blocked,
        )];
        for _ in 0..2 {
            let step = unblock_dependency(&connection, dependency, 3).await;
            seen.push((
                parent_blocking_deps(&db, dependency).await,
                dependency_last_unblocked_parent_id(&db, dependency).await,
                step.parents_still_blocked,
            ));
        }
        db.finish().await;

        assert_eq!(first.startable, parents[..3]);
        assert_eq!(
            seen,
            [
                (vec![0, 0, 0, 1, 1, 1, 1], Some(parents[2]), true),
                (vec![0, 0, 0, 0, 0, 0, 1], Some(parents[5]), true),
                (vec![0; 7], None, false),
            ]
        );
    }

    #[tokio::test]
    async fn a_dependency_below_the_limit_writes_no_position() {
        let (db, [dependency]) = db_with_unfetchable_cached_derivation(["1"]).await;
        let parents =
            insert_dependent_parent_builds(&db, dependency, "a0000000", [1, 2, 1], 0).await;
        let connection = db.connection();
        let marked = mark_dependency_fetchable_once(&connection, &[dependency], 3).await;
        let after = (
            parent_blocking_deps(&db, dependency).await,
            dependency_last_unblocked_parent_id(&db, dependency).await,
            marked.parents_still_blocked,
        );
        db.finish().await;

        let mut position_written = Vec::new();
        for taken_edges in [2, 3] {
            let mock = mock_db()
                .append_exec_results([exec(1), exec(1)])
                .append_query_results([vec![drv(dependency)]])
                .append_query_results([vec![
                    ripple_row(parents[0], true),
                    ripple_row(parents[1], true),
                    parent_unblock_summary_row(taken_edges, (dependency, parents[1])),
                ]])
                .into_connection();
            let txn = mock.begin().await.unwrap();
            let lock = lock_shared_builds(&txn, &[dependency]).await.unwrap();
            mark_fetchable_with_edge_limit(&lock, 3).await.unwrap();
            txn.commit().await.unwrap();
            position_written.push(
                statements(mock.into_transaction_log())
                    .iter()
                    .any(|s| s.contains("SET last_unblocked_parent_id")),
            );
        }

        assert_eq!(marked.startable, parents);
        assert_eq!(after, (vec![0, 0], None, false));
        assert_eq!(position_written, [false, true]);
    }

    #[tokio::test]
    async fn a_dependency_with_exactly_the_limit_finishes_with_an_empty_step() {
        let (db, [dependency]) = db_with_unfetchable_cached_derivation(["1"]).await;
        let parents =
            insert_dependent_parent_builds(&db, dependency, "a0000000", [1, 3, 1], 0).await;
        let connection = db.connection();
        let marked = mark_dependency_fetchable_once(&connection, &[dependency], 3).await;
        let after_mark = (
            parent_blocking_deps(&db, dependency).await,
            dependency_last_unblocked_parent_id(&db, dependency).await,
            marked.parents_still_blocked,
        );
        let step = unblock_dependency(&connection, dependency, 3).await;
        let after_step = (
            parent_blocking_deps(&db, dependency).await,
            dependency_last_unblocked_parent_id(&db, dependency).await,
            step.parents_still_blocked,
            step.changes.len(),
        );
        db.finish().await;

        assert_eq!(after_mark, (vec![0, 0, 0], Some(parents[2]), true));
        assert_eq!(after_step, (vec![0, 0, 0], None, false, 0));
    }

    #[tokio::test]
    async fn dependencies_of_one_call_share_the_limit() {
        let (db, [d1, d2, d3]) = db_with_unfetchable_cached_derivation(["1", "2", "3"]).await;
        insert_dependent_parent_builds(&db, d1, "a1000000", [1, 2, 1], 0).await;
        let d2_parents = insert_dependent_parent_builds(&db, d2, "a2000000", [1, 5, 1], 0).await;
        insert_dependent_parent_builds(&db, d3, "a3000000", [1, 2, 1], 0).await;
        let shared = d2_parents[4];
        db.execute(&format!(
            "INSERT INTO derivation_dependency (derivation, dependency) VALUES ('{shared}', '{d3}'); \
             UPDATE derivation_build SET blocking_deps = 2 WHERE derivation = '{shared}'"
        ))
        .await;
        let connection = db.connection();
        let shared_count = async || {
            db.texts(&format!(
                "SELECT blocking_deps::text FROM derivation_build WHERE derivation = '{shared}'"
            ))
            .await[0]
                .parse::<i32>()
                .unwrap()
        };

        mark_dependency_fetchable_once(&connection, &[d3, d1, d2], 4).await;
        let mut positions = Vec::new();
        for d in [d1, d2, d3] {
            positions.push(dependency_last_unblocked_parent_id(&db, d).await);
        }
        let mut shared_counts = vec![shared_count().await];
        for d in [d2, d3] {
            unblock_dependency(&connection, d, 4).await;
            shared_counts.push(shared_count().await);
        }
        let mut counts = Vec::new();
        for d in [d1, d2, d3] {
            counts.extend(parent_blocking_deps(&db, d).await);
        }
        db.finish().await;

        assert_eq!(
            positions,
            [None, Some(d2_parents[1]), Some(DerivationId::nil())]
        );
        assert_eq!(shared_counts, [2, 1, 0]);
        assert_eq!(counts, vec![0; 10]);
    }

    #[tokio::test]
    async fn a_parent_seeded_between_two_steps_counts_the_dependency_only_above_the_position() {
        let (db, [dependency]) = db_with_unfetchable_cached_derivation(["1"]).await;
        insert_dependent_parent_builds(&db, dependency, "a0000000", [16, 112, 16], 0).await;
        let connection = db.connection();
        mark_dependency_fetchable_once(&connection, &[dependency], 3).await;
        let [below] = insert_dependent_parent_builds(&db, dependency, "a0000000", [40, 40, 1], 0)
            .await
            .try_into()
            .unwrap();
        let [above] = insert_dependent_parent_builds(&db, dependency, "a0000000", [200, 200, 1], 0)
            .await
            .try_into()
            .unwrap();

        let txn = connection.begin().await.unwrap();
        let lock = lock_seed_shared_builds(&txn, &[below, above])
            .await
            .unwrap();
        seed_blocking_deps(&lock).await.unwrap();
        drop(lock);
        txn.commit().await.unwrap();
        let mut seeded = Vec::new();
        for parent in [below, above] {
            seeded.extend(
                db.texts(&format!(
                    "SELECT blocking_deps::text FROM derivation_build WHERE derivation = '{parent}'"
                ))
                .await,
            );
        }
        while unblock_dependency(&connection, dependency, 3)
            .await
            .parents_still_blocked
        {}
        let counts = parent_blocking_deps(&db, dependency).await;
        db.finish().await;

        assert_eq!(seeded, ["0", "1"]);
        assert_eq!(counts, vec![0; 9]);
    }

    #[tokio::test]
    async fn a_recount_between_two_steps_changes_no_row() {
        let (db, [dependency]) = db_with_unfetchable_cached_derivation(["1"]).await;
        let parents =
            insert_dependent_parent_builds(&db, dependency, "a0000000", [1, 7, 1], 0).await;
        let connection = db.connection();
        mark_dependency_fetchable_once(&connection, &[dependency], 3).await;
        let recounted = crate::graph::can_start::recount_blocking_deps_for_derivation_ids(
            &connection,
            &parents,
        )
        .await
        .unwrap();
        db.finish().await;

        assert_eq!(recounted, 0);
    }

    #[tokio::test]
    async fn a_dependency_that_loses_fetchability_between_two_steps_blocks_every_parent_once() {
        let (db, [dependency]) = db_with_unfetchable_cached_derivation(["1"]).await;
        insert_dependent_parent_builds(&db, dependency, "a0000000", [1, 7, 1], 0).await;
        let connection = db.connection();
        mark_dependency_fetchable_once(&connection, &[dependency], 3).await;

        db.execute("UPDATE cached_path SET hash = hash || 'x'")
            .await;
        let txn = connection.begin().await.unwrap();
        lost_fetchability(&lock_shared_builds(&txn, &[dependency]).await.unwrap())
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let blocked = (
            parent_blocking_deps(&db, dependency).await,
            dependency_last_unblocked_parent_id(&db, dependency).await,
        );

        db.execute("UPDATE cached_path SET hash = left(hash, 32)")
            .await;
        let mut still_blocked = mark_dependency_fetchable_once(&connection, &[dependency], 3)
            .await
            .parents_still_blocked;
        while still_blocked {
            still_blocked = unblock_dependency(&connection, dependency, 3)
                .await
                .parents_still_blocked;
        }
        let counts = parent_blocking_deps(&db, dependency).await;
        db.finish().await;

        assert_eq!(blocked, (vec![1; 7], None));
        assert_eq!(counts, vec![0; 7]);
    }

    #[tokio::test]
    async fn a_step_for_a_finished_dependency_moves_no_count() {
        let (db, [finished, unfetchable]) = db_with_unfetchable_cached_derivation(["1", "2"]).await;
        insert_dependent_parent_builds(&db, finished, "a1000000", [1, 2, 1], 0).await;
        insert_dependent_parent_builds(&db, unfetchable, "a2000000", [1, 2, 1], 0).await;
        let connection = db.connection();
        mark_dependency_fetchable_once(&connection, &[finished], 3).await;
        let row_versions =
            "SELECT string_agg(xmin::text, ',' ORDER BY derivation) FROM derivation_build";
        let before = db.texts(row_versions).await;
        let mut steps = Vec::new();
        for d in [finished, unfetchable] {
            let step = unblock_dependency(&connection, d, 3).await;
            steps.push((step.changes.len(), step.parents_still_blocked));
        }
        let after = db.texts(row_versions).await;
        db.finish().await;

        assert_eq!(steps, [(0, false), (0, false)]);
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn a_later_step_reads_no_more_rows_than_the_first() {
        let (db, [dependency]) = db_with_unfetchable_cached_derivation(["1"]).await;
        insert_dependent_parent_builds(&db, dependency, "a0000000", [1, 10_000, 1], 0).await;
        db.execute("ANALYZE derivation_dependency, derivation_build")
            .await;
        let connection = db.connection();
        mark_dependency_fetchable_once(&connection, &[dependency], 250).await;
        let first = count_unblock_step_rows_read(&connection, dependency, 250).await;
        for _ in 2..30 {
            unblock_dependency(&connection, dependency, 250).await;
        }
        let thirtieth = count_unblock_step_rows_read(&connection, dependency, 250).await;
        db.finish().await;

        assert!(
            thirtieth * 2 <= first * 3,
            "step 1 read {first} rows, step 30 read {thirtieth}"
        );
    }

    #[tokio::test]
    async fn a_step_stops_at_the_limit_over_edges_that_do_not_count() {
        let (db, [dependency]) = db_with_unfetchable_cached_derivation(["1"]).await;
        insert_dependent_parent_builds(&db, dependency, "a0000000", [1, 1000, 1], 1).await;
        let build_time =
            insert_dependent_parent_builds(&db, dependency, "b0000000", [1, 10, 1], 0).await;
        let connection = db.connection();
        let mut positions = vec![Some(DerivationId::nil())];
        let mut still_blocked = mark_dependency_fetchable_once(&connection, &[dependency], 250)
            .await
            .parents_still_blocked;
        positions.push(dependency_last_unblocked_parent_id(&db, dependency).await);
        while still_blocked {
            still_blocked = unblock_dependency(&connection, dependency, 250)
                .await
                .parents_still_blocked;
            positions.push(dependency_last_unblocked_parent_id(&db, dependency).await);
        }
        let mut edges_per_transaction = Vec::new();
        for pair in positions.windows(2) {
            let below = pair[1].map_or(String::new(), |to| format!("AND derivation <= '{to}'"));
            edges_per_transaction.push(
                crate::test_ctx::count(&connection, &format!(
                    "SELECT count(*) FROM derivation_dependency WHERE dependency = '{dependency}' \
                     AND derivation > '{}' {below}",
                    pair[0].expect("a step starts after a position"),
                ))
                .await,
            );
        }
        let counts = parent_blocking_deps(&db, dependency).await;
        db.finish().await;

        assert_eq!(edges_per_transaction, [250, 250, 250, 250, 10]);
        assert_eq!(counts[1000..], vec![0; build_time.len()]);
        assert!(counts[..1000].iter().all(|n| *n == 0));
    }

    #[tokio::test]
    async fn small_dependencies_flipped_together_share_each_step_up_to_the_limit() {
        let keys = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
        let (db, dependencies) = db_with_unfetchable_cached_derivation(keys).await;
        for (index, dependency) in dependencies.iter().enumerate() {
            insert_dependent_parent_builds(
                &db,
                *dependency,
                &format!("a{index}000000"),
                [1, 3, 1],
                0,
            )
            .await;
        }
        let connection = db.connection();
        let mut transactions = 1;
        mark_dependency_fetchable_once(&connection, &dependencies, 4).await;
        loop {
            let next = find_unblock_dependency_ids_with_edge_limit(&connection, 4)
                .await
                .unwrap();
            if next.is_empty() {
                break;
            }
            transactions += 1;
            unblock_parent_builds_with_edge_limit(&connection, &next, 4)
                .await
                .unwrap();
        }
        let mut counts = Vec::new();
        for dependency in dependencies {
            counts.extend(parent_blocking_deps(&db, dependency).await);
        }
        let positions_left = crate::test_ctx::count(
            &connection,
            "SELECT count(*) FROM derivation_build WHERE last_unblocked_parent_id IS NOT NULL",
        )
        .await;
        db.finish().await;

        assert_eq!(transactions, 30_usize.div_ceil(4));
        assert_eq!(counts, vec![0; 30]);
        assert_eq!(positions_left, 0);
    }

    #[tokio::test]
    async fn parent_and_dependent_unblocked_together_move_counters_and_markers_once() {
        let (db, [d1, d2]) = db_with_unfetchable_cached_derivation(["1", "2"]).await;
        let d1_parents = insert_dependent_parent_builds(&db, d1, "a1000000", [1, 2, 1], 0).await;
        let d2_parents = insert_dependent_parent_builds(&db, d2, "a2000000", [1, 3, 1], 0).await;
        db.execute(&format!(
            "INSERT INTO derivation_dependency (derivation, dependency, kind) VALUES ('{d2}', '{d1}', 0); \
             UPDATE derivation_build SET blocking_deps = 1 WHERE derivation = '{d2}'; \
             UPDATE derivation_build SET fetchable = true, last_unblocked_parent_id = '{}' \
             WHERE derivation IN ('{d1}', '{d2}')",
            DerivationId::nil()
        ))
        .await;
        let connection = db.connection();
        let counters = async || {
            let mut counts = parent_blocking_deps(&db, d1).await;
            counts.extend(parent_blocking_deps(&db, d2).await);
            counts
        };

        unblock_parent_builds_with_edge_limit(&connection, &[d1, d2], 4)
            .await
            .unwrap();
        let d2_after_first_step = (
            dependency_last_unblocked_parent_id(&db, d2).await,
            db.texts(&format!(
                "SELECT blocking_deps::text FROM derivation_build WHERE derivation = '{d2}'"
            ))
            .await,
        );
        let mut lowest = counters().await.into_iter().min().unwrap();
        let mut steps = 1;
        while steps < 10 {
            let next = find_unblock_dependency_ids_with_edge_limit(&connection, 4)
                .await
                .unwrap();
            if next.is_empty() {
                break;
            }
            steps += 1;
            unblock_parent_builds_with_edge_limit(&connection, &next, 4)
                .await
                .unwrap();
            lowest = lowest.min(counters().await.into_iter().min().unwrap());
        }
        let counts = counters().await;
        let every_parent = [vec![d2], d1_parents, d2_parents.clone()].concat();
        let recounted = crate::graph::can_start::recount_blocking_deps_for_derivation_ids(
            &connection,
            &every_parent,
        )
        .await
        .unwrap();
        let positions_left = crate::test_ctx::count(
            &connection,
            "SELECT count(*) FROM derivation_build WHERE last_unblocked_parent_id IS NOT NULL",
        )
        .await;
        db.finish().await;

        assert_eq!(
            d2_after_first_step,
            (Some(d2_parents[0]), vec!["0".to_owned()])
        );
        assert_eq!(steps, 2);
        assert_eq!(lowest, 0);
        assert_eq!(counts, vec![0; 6]);
        assert_eq!((recounted, positions_left), (0, 0));
    }

    #[tokio::test]
    async fn a_position_left_on_an_unfetchable_dependency_is_never_selected() {
        let (db, [dependency]) = db_with_unfetchable_cached_derivation(["1"]).await;
        insert_dependent_parent_builds(&db, dependency, "a0000000", [1, 7, 1], 0).await;
        let connection = db.connection();
        mark_dependency_fetchable_once(&connection, &[dependency], 3).await;
        let selected_while_fetchable = find_unblock_dependency_ids_with_edge_limit(&connection, 3)
            .await
            .unwrap();
        db.execute(&format!(
            "UPDATE derivation_build SET fetchable = false WHERE derivation = '{dependency}'"
        ))
        .await;
        let selected_after = find_unblock_dependency_ids_with_edge_limit(&connection, 3)
            .await
            .unwrap();
        db.finish().await;

        assert_eq!(selected_while_fetchable, [dependency]);
        assert!(selected_after.is_empty(), "{selected_after:?}");
    }

    fn gate_path(key: &str) -> String {
        format!("/nix/store/{}-gate.drv", key.repeat(32))
    }

    async fn reset_gate_counters(db: &gradient_fixtures::database::TestDatabase) {
        db.execute(
            "UPDATE derivation_build SET fetchable = false, missing_runtime_deps = 0, blocking_deps = 7",
        )
        .await;
    }

    #[tokio::test]
    async fn blocking_dependency_counter_counts_build_and_both_edges_not_runtime_only() {
        let [build, runtime, both, parent] = ["1", "2", "3", "4"];
        let completed = |shape: gradient_fixtures::shape::Shape, key: &str| {
            shape
                .derivation(&gate_path(key))
                .output(&key.repeat(32))
                .build_status(BuildStatus::Completed)
                .cached_path(&key.repeat(32), key)
        };
        let shape = gradient_fixtures::shape::shape().evaluation(EvaluationId::now_v7());
        let shape = [build, runtime, both].into_iter().fold(shape, completed);
        let db = shape
            .derivation(&gate_path(parent))
            .depends_on(&gate_path(build))
            .runtime_depends_on(&gate_path(runtime))
            .both_depends_on(&gate_path(both))
            .into_database()
            .await;
        reset_gate_counters(&db).await;
        let connection = db.connection();
        let parent_id = db.id_of(&gate_path(parent)).await;
        let mut counted = Vec::new();

        let txn = connection.begin().await.unwrap();
        let lock = lock_seed_shared_builds(&txn, &[parent_id]).await.unwrap();
        seed_blocking_deps(&lock).await.unwrap();
        drop(lock);
        txn.commit().await.unwrap();
        counted.push(db.shared_build(&gate_path(parent)).await.blocking_deps);

        db.execute("UPDATE derivation_build SET blocking_deps = 7")
            .await;
        crate::graph::can_start::recount_blocking_deps_for_derivation_ids(
            &connection,
            &[parent_id],
        )
        .await
        .unwrap();
        counted.push(db.shared_build(&gate_path(parent)).await.blocking_deps);

        let mut dependencies = Vec::new();
        for key in [build, runtime, both] {
            dependencies.push(db.id_of(&gate_path(key)).await);
        }
        advance_fetchable(&connection, &dependencies).await.unwrap();
        counted.push(db.shared_build(&gate_path(parent)).await.blocking_deps);

        for (key, hash) in [(runtime, runtime), (build, build)] {
            let txn = connection.begin().await.unwrap();
            txn.execute_unprepared(&format!(
                "DELETE FROM cached_path WHERE hash = '{}'",
                hash.repeat(32)
            ))
            .await
            .unwrap();
            let id = db.id_of(&gate_path(key)).await;
            lost_fetchability(&lock_shared_builds(&txn, &[id]).await.unwrap())
                .await
                .unwrap();
            txn.commit().await.unwrap();
            counted.push(db.shared_build(&gate_path(parent)).await.blocking_deps);
        }
        db.finish().await;

        assert_eq!(counted, [2, 2, 0, 0, 1]);
    }

    #[tokio::test]
    async fn fetchable_dependency_does_not_decrement_parent_counter_for_edge_read_as_blocked_through_unneeded_output()
     {
        let [dependency, parent] = ["1", "2"];
        let dev_hash = "3".repeat(32);
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&gate_path(dependency))
            .output(&dependency.repeat(32))
            .unneeded_output(&dev_hash, "dev")
            .build_status(BuildStatus::Completed)
            .cached_path(&dependency.repeat(32), "dependency")
            .derivation(&gate_path(parent))
            .depends_on_outputs(&gate_path(dependency), &["dev"])
            .into_database()
            .await;
        reset_gate_counters(&db).await;
        let connection = db.connection();
        let (dependency_id, parent_id) = (
            db.id_of(&gate_path(dependency)).await,
            db.id_of(&gate_path(parent)).await,
        );

        let txn = connection.begin().await.unwrap();
        let lock = lock_seed_shared_builds(&txn, &[parent_id]).await.unwrap();
        seed_blocking_deps(&lock).await.unwrap();
        drop(lock);
        txn.commit().await.unwrap();
        let seeded = db.shared_build(&gate_path(parent)).await.blocking_deps;
        advance_fetchable(&connection, &[dependency_id])
            .await
            .unwrap();
        let moved = db.shared_build(&gate_path(dependency)).await.fetchable;
        let after = db.shared_build(&gate_path(parent)).await.blocking_deps;
        db.finish().await;

        assert_eq!((seeded, moved, after), (1, true, 1));
    }

    #[tokio::test]
    async fn seed_rewrites_a_changed_counter_and_leaves_an_unchanged_row_unwritten() {
        let [dependency, parent] = ["1", "2"];
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&gate_path(dependency))
            .derivation(&gate_path(parent))
            .depends_on(&gate_path(dependency))
            .into_database()
            .await;
        reset_gate_counters(&db).await;
        let connection = db.connection();
        let parent_id = db.id_of(&gate_path(parent)).await;
        let row_version = format!(
            "SELECT xmin::text || ctid::text FROM derivation_build WHERE derivation = '{parent_id}'"
        );
        let mut seeded = Vec::new();
        let mut versions = Vec::new();
        for _ in 0..2 {
            let txn = connection.begin().await.unwrap();
            let lock = lock_seed_shared_builds(&txn, &[parent_id]).await.unwrap();
            let changed = seed_blocking_deps(&lock).await.unwrap();
            drop(lock);
            txn.commit().await.unwrap();
            seeded.push((
                changed,
                db.shared_build(&gate_path(parent)).await.blocking_deps,
            ));
            versions.extend(db.texts(&row_version).await);
        }
        db.finish().await;

        assert_eq!(seeded, [(1, 1), (0, 1)]);
        assert_eq!(versions[0], versions[1]);
    }

    #[tokio::test]
    async fn an_empty_batch_touches_the_database_not_at_all() {
        let db = empty_db();
        let txn = db.begin().await.unwrap();
        let lock = lock_seed_shared_builds(&txn, &[]).await.unwrap();

        assert_eq!(seed_blocking_deps(&lock).await.unwrap(), 0);
        assert!(became_fetchable(&lock).await.unwrap().changes.is_empty());
        assert!(lost_fetchability(&lock).await.unwrap().is_empty());
        txn.commit().await.unwrap();

        assert!(promote(&db, &[]).await.unwrap().is_empty());
        assert!(unpromote_ungated(&db, &[]).await.unwrap().is_empty());
        assert!(statements(db.into_transaction_log()).is_empty());
    }

    #[tokio::test]
    async fn became_fetchable_ripples_the_marks_returning_and_promotes_only_zeroes() {
        let flipped = DerivationId::now_v7();
        let untouched = DerivationId::now_v7();
        let d1 = DerivationId::now_v7();
        let d2 = DerivationId::now_v7();
        let db = mock_db()
            .append_exec_results([exec(2), exec(0), exec(1)])
            .append_query_results([vec![drv(flipped)]])
            .append_query_results([vec![ripple_row(d1, true), ripple_row(d2, false)]])
            .append_query_results([vec![drv(d1)]])
            .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
            .into_connection();

        let txn = db.begin().await.unwrap();
        let lock = lock_shared_builds(&txn, &[flipped, untouched])
            .await
            .unwrap();
        let FetchableStatusChangesAndNewlyMarkedDerivations {
            changes, marked, ..
        } = became_fetchable(&lock).await.unwrap();
        txn.commit().await.unwrap();

        assert_eq!(marked, vec![flipped]);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].derivation, d1);
        assert_eq!(
            (changes[0].from, changes[0].to),
            (BuildStatus::Created, BuildStatus::Queued)
        );
    }

    #[tokio::test]
    async fn a_shared_build_already_fetchable_moves_nobody() {
        let x = DerivationId::now_v7();
        let db = mock_db()
            .append_exec_results([exec(1)])
            .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
            .into_connection();

        let txn = db.begin().await.unwrap();
        let lock = lock_shared_builds(&txn, &[x]).await.unwrap();
        let changes = became_fetchable(&lock).await.unwrap().changes;
        txn.commit().await.unwrap();

        assert!(changes.is_empty());
    }

    #[tokio::test]
    async fn lost_fetchability_unpromotes_queued_parents_and_reopens_the_walk_below() {
        let x = DerivationId::now_v7();
        let d1 = DerivationId::now_v7();
        let d2 = DerivationId::now_v7();
        let db = mock_db()
            .append_exec_results([exec(1), exec(2), exec(0), exec(0)])
            .append_query_results([vec![drv(x)]])
            .append_query_results([vec![transition_row(d1, 1, 0), transition_row(d2, 0, 0)]])
            .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
            .into_connection();

        let txn = db.begin().await.unwrap();
        let lock = lock_shared_builds(&txn, &[x]).await.unwrap();
        let changes = lost_fetchability(&lock).await.unwrap();
        txn.commit().await.unwrap();

        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].derivation, d1);
        assert_eq!(
            (changes[0].from, changes[0].to),
            (BuildStatus::Queued, BuildStatus::Created)
        );
    }

    #[tokio::test]
    async fn blocking_dependency_counter_seed_statement_has_no_recursive_sql_or_recursive_union_plan_without_keyed_cache()
     {
        let fixture = crate::store_path_content_variant_trust::tests::setup_stored_dependency_variant_with_live_parent_build_job_and_read_write_signing_cache(
            false,
            |shape, _| shape,
        )
        .await;
        let parent = fixture.parent;
        let blocking_dependency_seed_explain_analyze_output = fixture
            .db
            .texts(&format!(
                "EXPLAIN (ANALYZE) {}",
                SEED_BLOCKING_DEPS.replace("$1::uuid[]", &format!("ARRAY['{parent}']::uuid[]"))
            ))
            .await
            .join("\n");
        fixture.db.finish().await;
        assert_eq!(
            (
                SEED_BLOCKING_DEPS.contains("RECURSIVE"),
                blocking_dependency_seed_explain_analyze_output
                    .contains("Update on derivation_build"),
                blocking_dependency_seed_explain_analyze_output.contains("Recursive Union")
            ),
            (false, true, false),
            "Never follow input closures to determine Readiness. There is no RECURSIVE in the seed statement for the blocking dependency counter. That query plan can update derivation_build without a Recursive Union. {blocking_dependency_seed_explain_analyze_output}"
        );
    }

    #[tokio::test]
    async fn two_concurrent_transactions_mark_different_parent_dependencies_not_fetchable_and_parent_blocking_dependency_count_is_two()
     {
        let [x, y, parent] =
            ["4", "5", "6"].map(|c| format!("/nix/store/{}-race.drv", c.repeat(32)));
        let [x_output, y_output] = ["7", "8"].map(|c| c.repeat(32));
        let db = gradient_fixtures::shape::shape()
            .evaluation(gradient_entity::ids::EvaluationId::now_v7())
            .derivation(&x)
            .output(&x_output)
            .build_status(BuildStatus::Completed)
            .cached_path(&x_output, "x")
            .derivation(&y)
            .output(&y_output)
            .build_status(BuildStatus::Completed)
            .cached_path(&y_output, "y")
            .derivation(&parent)
            .depends_on(&x)
            .depends_on(&y)
            .into_database()
            .await;
        db.execute(
            "UPDATE derivation_build SET fetchable = (status = 3), missing_runtime_deps = 0, \
             blocking_deps = 0",
        )
        .await;
        let (x_id, y_id) = (db.id_of(&x).await, db.id_of(&y).await);
        let connection = db.connection();

        let first = connection.begin().await.unwrap();
        first
            .execute_unprepared(&format!(
                "DELETE FROM cached_path WHERE hash = '{x_output}'"
            ))
            .await
            .unwrap();
        lost_fetchability(&lock_shared_builds(&first, &[x_id]).await.unwrap())
            .await
            .unwrap();

        let postgres_lock_waiting_sessions_of_test_database_query = format!(
            "SELECT wait_event_type FROM pg_stat_activity WHERE datname = '{}' AND wait_event_type = 'Lock'",
            db.name()
        );
        let wait_until_second_transaction_blocks_on_row_lock_then_commit_first_transaction = async {
            let mut polls = 0;
            while db
                .texts(&postgres_lock_waiting_sessions_of_test_database_query)
                .await
                .is_empty()
            {
                polls += 1;
                assert!(
                    polls < 200,
                    "The second transaction didn't wait on the parent row that the first uncommitted transaction locked."
                );
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            first.commit().await.unwrap();
        };
        let second = async {
            let second = connection.begin().await.unwrap();
            second
                .execute_unprepared(&format!(
                    "DELETE FROM cached_path WHERE hash = '{y_output}'"
                ))
                .await
                .unwrap();
            lost_fetchability(&lock_shared_builds(&second, &[y_id]).await.unwrap())
                .await
                .unwrap();
            second.commit().await.unwrap();
        };
        tokio::join!(
            second,
            wait_until_second_transaction_blocks_on_row_lock_then_commit_first_transaction
        );

        let blocking_deps = db.shared_build(&parent).await.blocking_deps;
        db.finish().await;
        assert_eq!(
            blocking_deps, 2,
            "Both parent dependencies are no longer fetchable. The parent must wait for two dependencies. A count of 1 can let the parent start with unavailable inputs."
        );
    }

    #[tokio::test]
    async fn parent_with_dependency_without_shared_build_row_counts_dependency_as_blocking() {
        let [present, missing, parent] = ["1", "2", "3"];
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&gate_path(present))
            .output(&present.repeat(32))
            .build_status(BuildStatus::Completed)
            .cached_path(&present.repeat(32), "present")
            .derivation(&gate_path(missing))
            .output(&missing.repeat(32))
            .build_status(BuildStatus::Completed)
            .cached_path(&missing.repeat(32), "missing")
            .derivation(&gate_path(parent))
            .depends_on(&gate_path(present))
            .depends_on(&gate_path(missing))
            .into_database()
            .await;
        db.execute("UPDATE derivation_build SET fetchable = true, blocking_deps = 7")
            .await;
        let (missing_id, parent_id) = (
            db.id_of(&gate_path(missing)).await,
            db.id_of(&gate_path(parent)).await,
        );
        db.execute(&format!(
            "DELETE FROM derivation_build WHERE derivation = '{missing_id}'"
        ))
        .await;
        let connection = db.connection();

        let txn = connection.begin().await.unwrap();
        let lock = lock_seed_shared_builds(&txn, &[parent_id]).await.unwrap();
        seed_blocking_deps(&lock).await.unwrap();
        drop(lock);
        txn.commit().await.unwrap();
        let blocking_deps = db.shared_build(&gate_path(parent)).await.blocking_deps;
        db.finish().await;

        assert_eq!(blocking_deps, 1);
    }

    #[tokio::test]
    async fn queued_parent_with_open_assignment_keeps_status_while_without_assignment_returns_to_created_when_dependency_loses_fetchability()
     {
        let [dependency, busy, idle] = ["1", "2", "3"];
        let db = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&gate_path(dependency))
            .output(&dependency.repeat(32))
            .build_status(BuildStatus::Completed)
            .cached_path(&dependency.repeat(32), "dependency")
            .derivation(&gate_path(busy))
            .depends_on(&gate_path(dependency))
            .build_status(BuildStatus::Queued)
            .job()
            .open_assignment()
            .derivation(&gate_path(idle))
            .depends_on(&gate_path(dependency))
            .build_status(BuildStatus::Queued)
            .job()
            .into_database()
            .await;
        db.execute(
            "UPDATE derivation_build SET fetchable = (status = 3), missing_runtime_deps = 0, \
             blocking_deps = 0",
        )
        .await;
        let dependency_id = db.id_of(&gate_path(dependency)).await;
        let connection = db.connection();

        let txn = connection.begin().await.unwrap();
        txn.execute_unprepared(&format!(
            "DELETE FROM cached_path WHERE hash = '{}'",
            dependency.repeat(32)
        ))
        .await
        .unwrap();
        lost_fetchability(&lock_shared_builds(&txn, &[dependency_id]).await.unwrap())
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let (busy_row, idle_row) = (
            db.shared_build(&gate_path(busy)).await,
            db.shared_build(&gate_path(idle)).await,
        );
        db.finish().await;

        assert_eq!(
            (busy_row.status, busy_row.blocking_deps),
            (BuildStatus::Queued, 1)
        );
        assert_eq!(
            (idle_row.status, idle_row.blocking_deps),
            (BuildStatus::Created, 1)
        );
    }
}
