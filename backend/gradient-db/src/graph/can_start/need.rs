/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::graph::predicates::{
    aborted_dependency_without_failure_spread_predicate, builds_once_wanted_predicate,
    open_predicate,
};
use crate::graph::promotion::{returned_derivations, returned_transitions};
use crate::graph::store_path_references::{
    select_referencing_derivations, select_runtime_needed_derivations,
};
use crate::sql::StatusWrite;
use crate::status::TransitionChange;

use super::lock::{ids, lock_shared_builds};
use super::queue::{promote, unpromote_ungated};
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::DerivationId;
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, QueryResult, TransactionTrait};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

tokio::task_local! {
    static LOST_NEED_DERIVATIONS: RefCell<BTreeSet<DerivationId>>;
}

pub fn run_and_track_lost_need<F: Future>(
    work: F,
) -> impl Future<Output = (F::Output, BTreeSet<DerivationId>)> {
    let work = Box::pin(work);
    LOST_NEED_DERIVATIONS.scope(RefCell::default(), async {
        let output = work.await;
        (output, LOST_NEED_DERIVATIONS.with(RefCell::take))
    })
}

fn add_lost_need_ids(derivations: impl IntoIterator<Item = DerivationId>) {
    let _ = LOST_NEED_DERIVATIONS.try_with(|lost| lost.borrow_mut().extend(derivations));
}

const IN_CANDIDATES: &str = "db.derivation = ANY($1::uuid[]) AND ";

fn skip_unwanted_sql(scope: &str) -> String {
    format!(
        "UPDATE derivation_build db SET status = {to}, updated_at = (now() AT TIME ZONE 'UTC') \
         WHERE {scope}db.status = {from} AND NOT db.wanted \
           AND NOT EXISTS (SELECT 1 FROM entry_point ep WHERE ep.derivation = db.derivation) \
         RETURNING db.derivation, {from} AS from_status, {to} AS to_status",
        from = crate::sql::status::from(BuildStatus::SKIP_UNWANTED),
        to = crate::sql::status::to(BuildStatus::SKIP_UNWANTED),
    )
}

fn thaw_wanted_sql(scope: &str) -> String {
    format!(
        "UPDATE derivation_build db SET status = {to}, attempt = 0, updated_at = (now() AT TIME ZONE 'UTC') \
         WHERE {scope}db.status IN ({from}) AND db.wanted \
         RETURNING db.derivation, old.status AS from_status, {to} AS to_status",
        from = crate::sql::status::from(BuildStatus::THAW_WANTED),
        to = crate::sql::status::to(BuildStatus::THAW_WANTED),
    )
}

fn forget_misses_from_before_its_first_evaluation_sql() -> String {
    format!(
        "UPDATE derivation_build db SET probed = false, probed_at = NULL, \
         updated_at = (now() AT TIME ZONE 'UTC') \
         WHERE db.derivation = ANY($1::uuid[]) AND db.probed AND NOT db.cache_available \
           AND db.status IN ({idle}) \
           AND db.probed_at < (SELECT min(ev.created_at) FROM build_job bj \
                               JOIN evaluation ev ON ev.id = bj.evaluation \
                               WHERE bj.derivation = db.derivation) \
         RETURNING db.derivation",
        idle = crate::sql::status::build_in(&[BuildStatus::Created, BuildStatus::Skipped]),
    )
}

crate::sql_fn! {
    FORGET_MISSES_FROM_BEFORE_ITS_FIRST_EVALUATION = forget_misses_from_before_its_first_evaluation_sql,
        params = [DerivationIds(64)];

    SKIP_UNWANTED = || skip_unwanted_sql(IN_CANDIDATES),
        params = [DerivationIds(64)],
        status_write = StatusWrite::build(BuildStatus::SKIP_UNWANTED);

    THAW_WANTED = || thaw_wanted_sql(IN_CANDIDATES),
        params = [DerivationIds(64)],
        status_write = StatusWrite::build(BuildStatus::THAW_WANTED);

    SKIP_UNWANTED_ALL = || skip_unwanted_sql(""),
        params = [],
        tier = Sweep,
        status_write = StatusWrite::build(BuildStatus::SKIP_UNWANTED);

    THAW_WANTED_ALL = || thaw_wanted_sql(""),
        params = [],
        tier = Sweep,
        status_write = StatusWrite::build(BuildStatus::THAW_WANTED);
}

async fn skip_unwanted<C: ConnectionTrait>(
    db: &C,
    candidates: &[DerivationId],
) -> Result<Vec<TransitionChange>, DbErr> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let skipped = returned_transitions(
        db.query_all_raw(SKIP_UNWANTED.bind([ids(candidates)]))
            .await?,
    );
    add_lost_need_ids(skipped.iter().map(|change| change.derivation));

    Ok(skipped)
}

async fn thaw_wanted<C: ConnectionTrait>(
    db: &C,
    candidates: &[DerivationId],
) -> Result<Vec<TransitionChange>, DbErr> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    Ok(returned_transitions(
        db.query_all_raw(THAW_WANTED.bind([ids(candidates)]))
            .await?,
    ))
}

pub async fn settle_skipped<C: ConnectionTrait>(db: &C) -> Result<Vec<TransitionChange>, DbErr> {
    let mut changes = returned_transitions(db.query_all_raw(THAW_WANTED_ALL.stmt()).await?);
    let skipped = returned_transitions(db.query_all_raw(SKIP_UNWANTED_ALL.stmt()).await?);
    add_lost_need_ids(skipped.iter().map(|change| change.derivation));
    changes.extend(skipped);

    Ok(changes)
}

pub(crate) static RECOUNT_WANTED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH RECURSIVE {cte}, \
         reached AS MATERIALIZED (SELECT DISTINCT derivation FROM wanted), \
         flips AS (\
             SELECT s.id, false AS wanted FROM derivation_build s \
             WHERE s.wanted AND ({open} OR s.fetchable) \
               AND NOT EXISTS (SELECT 1 FROM reached r WHERE r.derivation = s.derivation) \
             UNION ALL \
             SELECT s.id, true FROM reached r JOIN derivation_build s ON s.derivation = r.derivation \
             WHERE NOT s.wanted AND ({open} OR s.fetchable)) \
         UPDATE derivation_build db \
         SET wanted = f.wanted, updated_at = (now() AT TIME ZONE 'UTC') \
         FROM flips f WHERE db.id = f.id \
         RETURNING db.derivation, db.wanted",
        cte = crate::graph::walks::need_walk_dependency_recursive_cte_body_until_after_index_lookup(
            "wanted",
            &open_entry_points(),
            None,
            "",
            &|step| aborted_dependency_without_failure_spread_predicate(step, step, None),
        ),
        open = open_predicate("s"),
    )
});

/// An aborted evaluation and an aborted entry point want nothing. Aborted shared builds are
/// open, and such entry points kept them wanted and thawed. Completed and failed evaluations
/// still want a retired output built again.
pub(crate) fn wanted_by_its_evaluation(entry_point: &str) -> String {
    format!(
        "JOIN evaluation ev ON ev.id = {entry_point}.evaluation AND ev.status <> {aborted} \
         AND (NOT ev.only_evaluate OR EXISTS (SELECT 1 FROM derivation entry_point_derivation \
              WHERE entry_point_derivation.id = {entry_point}.derivation \
                AND entry_point_derivation.ifd)) \
         AND NOT EXISTS (SELECT 1 FROM build_job bj WHERE bj.evaluation = {entry_point}.evaluation \
                         AND bj.derivation = {entry_point}.derivation AND bj.aborted)",
        aborted = crate::sql::status::eval(EvaluationStatus::Aborted),
    )
}

fn open_entry_points() -> String {
    format!(
        "SELECT NULL::uuid, db.derivation, ({builder}) FROM entry_point ep {live} \
         JOIN derivation_build db ON db.derivation = ep.derivation \
         JOIN derivation w ON w.id = db.derivation WHERE {open}",
        live = wanted_by_its_evaluation("ep"),
        builder = builds_once_wanted_predicate("db", "w"),
        open = open_predicate("db"),
    )
}

crate::sql_lazy! {
    RECOUNT_WANTED = || RECOUNT_WANTED_SQL.as_str(),
        params = [],
        tier = Sweep,
        flags = [Walk];
}

pub async fn recount_wanted<C>(db: &C) -> Result<u64, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction> + crate::HasOpenTransaction,
{
    let walk = crate::graph::walks::begin_walk(db, &RECOUNT_WANTED).await?;
    let rows = walk.query_all_raw(RECOUNT_WANTED.stmt()).await?;
    walk.commit().await?;
    add_lost_need_ids(partition_need_rows(&rows).lost);

    Ok(rows.len() as u64)
}

#[derive(Debug, Default)]
pub struct NeedMoved {
    pub gained: Vec<DerivationId>,
    pub lost: Vec<DerivationId>,
}

impl NeedMoved {
    fn add_gain_after(self, gain: NeedMoved) -> NeedMoved {
        let lost: HashSet<DerivationId> = self.lost.iter().copied().collect();
        let lost_then_gained: HashSet<DerivationId> = gain
            .gained
            .iter()
            .filter(|d| lost.contains(d))
            .copied()
            .collect();
        let without_unchanged = |first: Vec<DerivationId>, second: Vec<DerivationId>| {
            first
                .into_iter()
                .chain(second)
                .filter(|d| !lost_then_gained.contains(d))
                .collect()
        };

        NeedMoved {
            gained: without_unchanged(self.gained, gain.gained),
            lost: without_unchanged(self.lost, gain.lost),
        }
    }
}

static UPDATE_NEED_SQL: LazyLock<String> = LazyLock::new(need_sql);

static GAIN_NEED_SQL: LazyLock<String> = LazyLock::new(gain_need_sql);

fn walk_may_enter_dependency_sql() -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM derivation_build db \
                     WHERE db.derivation = k.dependency AND {aborted_without_spread})",
        aborted_without_spread =
            aborted_dependency_without_failure_spread_predicate("k", "db", Some("pb")),
    )
}

fn needed_by_wanted_parent(
    derivation: &str,
    outside_walked_set: &dyn Fn(&str) -> String,
) -> String {
    let wanted_open_parent = |parent: &str| {
        format!(
            "CROSS JOIN LATERAL (SELECT 1 FROM derivation_build p \
             WHERE p.derivation = {parent} AND p.wanted AND {open} OFFSET 0) wanted_open_parent",
            open = open_predicate("p"),
        )
    };
    format!(
        "SELECT 1 FROM \
          (SELECT e.derivation AS parent FROM derivation_dependency e {build_parent_open} \
           WHERE e.dependency = {derivation} AND {build_parent_outside} \
           UNION ALL \
           SELECT rr.derivation FROM ({referencing}) rr {referrer_open} \
           WHERE {referrer_outside} \
           OFFSET 0) wanted_open_outside_parent_derivations \
          CROSS JOIN LATERAL (SELECT 1 \
                              FROM (SELECT wanted_open_outside_parent_derivations.parent \
                                           AS derivation, {derivation} AS dependency) k \
                              JOIN derivation_build pb ON pb.derivation = k.derivation \
                              JOIN derivation pw ON pw.id = pb.derivation \
                              WHERE ((({builder}) AND EXISTS (SELECT 1 FROM derivation_dependency b \
                                       WHERE (b.derivation, b.dependency) = (k.derivation, k.dependency))) \
                                     OR EXISTS (SELECT 1 FROM ({runtime_needed}) rt \
                                                WHERE rt.dependency = k.dependency)) \
                                AND {walk_may_enter_dependency_sql} OFFSET 0) outside_parent_wanted_derivation_edge \
          LIMIT 1",
        build_parent_open = wanted_open_parent("e.derivation"),
        build_parent_outside = outside_walked_set("e.derivation"),
        referencing = select_referencing_derivations(derivation),
        referrer_open = wanted_open_parent("rr.derivation"),
        referrer_outside = outside_walked_set("rr.derivation"),
        builder = builds_once_wanted_predicate("pb", "pw"),
        runtime_needed = select_runtime_needed_derivations("k.derivation"),
        walk_may_enter_dependency_sql = walk_may_enter_dependency_sql(),
    )
}

fn seed_and_walk_sql(candidates: &str, outside_walked_set: &dyn Fn(&str) -> String) -> String {
    format!(
        "entered(derivation) AS (SELECT r.derivation \
         FROM (SELECT DISTINCT derivation FROM {candidates}) r \
         CROSS JOIN LATERAL ({needed}) wanting), \
         seeds(derivation) AS MATERIALIZED (SELECT r.derivation \
         FROM (SELECT DISTINCT derivation FROM {candidates}) r \
         WHERE EXISTS (SELECT 1 FROM entry_point ep {live} WHERE ep.derivation = r.derivation) \
         UNION SELECT derivation FROM entered)",
        needed = needed_by_wanted_parent("r.derivation", outside_walked_set),
        live = wanted_by_its_evaluation("ep"),
    )
}

fn wanted_walk_seed_sql() -> String {
    format!(
        "SELECT NULL::uuid, s.derivation, b.builder FROM seeds s, \
         LATERAL (SELECT ({builder}) AS builder FROM derivation_build rb \
                  JOIN derivation w ON w.id = rb.derivation \
                  WHERE rb.derivation = s.derivation AND {open} OFFSET 0) b",
        builder = builds_once_wanted_predicate("rb", "w"),
        open = open_predicate("rb"),
    )
}

fn need_sql() -> String {
    let region = crate::graph::walks::need_closure_cte_body(
        "region",
        "SELECT NULL::uuid AS evaluation, unnest($1::uuid[]) AS derivation, true AS builder",
    );
    let seeds = seed_and_walk_sql("region", &|parent| {
        format!(
            "{parent} NOT IN (SELECT unnest(region_derivation_ids) FROM region_derivation_id_array)"
        )
    });
    let wanted =
        crate::graph::walks::need_walk_dependency_recursive_cte_body_until_after_index_lookup(
            "wanted",
            &wanted_walk_seed_sql(),
            Some("region"),
            "",
            &|step| aborted_dependency_without_failure_spread_predicate(step, step, None),
        );

    format!(
        "WITH RECURSIVE {region}, \
         region_derivation_id_array(region_derivation_ids) AS MATERIALIZED \
         (SELECT array_agg(DISTINCT derivation) FROM region), {seeds}, {wanted} \
         SELECT DISTINCT r.derivation, (d.derivation IS NOT NULL) AS wanted \
         FROM region r LEFT JOIN (SELECT DISTINCT derivation FROM wanted) d \
           ON d.derivation = r.derivation ORDER BY r.derivation",
    )
}

/// Callers pass every derivation with a changed input or state as a root. Derivations under a wanted
/// derivation already carry the mark, so only wanted roots can add it. Queries like this one walk
/// down only from wanted roots and never read dependencies of non-wanted roots.
fn gain_need_sql() -> String {
    let seeds = seed_and_walk_sql("roots", &|parent| {
        format!("{parent} NOT IN (SELECT derivation FROM roots)")
    });
    let wanted =
        crate::graph::walks::need_walk_dependency_recursive_cte_body_until_after_index_lookup(
            "wanted",
            &wanted_walk_seed_sql(),
            None,
            "dep.wanted AND dep.derivation NOT IN (SELECT derivation FROM roots)",
            &|step| aborted_dependency_without_failure_spread_predicate(step, step, None),
        );

    format!(
        "WITH RECURSIVE roots(derivation) AS MATERIALIZED (SELECT DISTINCT unnest($1::uuid[])), \
         {seeds}, {wanted} \
         SELECT derivation, bool_or(wanted) AS wanted \
         FROM (SELECT derivation, false AS wanted FROM roots \
               UNION ALL SELECT derivation, true FROM wanted) marked \
         GROUP BY derivation ORDER BY derivation",
    )
}

crate::sql_lazy! {
    UPDATE_NEED = || UPDATE_NEED_SQL.as_str(),
        params = [DerivationIds(64)],
        tier = Walk,
        flags = [Walk, DefaultWorkMem];

    GAIN_NEED = || GAIN_NEED_SQL.as_str(),
        params = [DerivationIds(64)],
        tier = Walk,
        flags = [Walk, DefaultWorkMem];
}

fn roots_with_open_dependency_sql() -> String {
    format!(
        "SELECT root.derivation, {root_open} AS root_build_is_open, \
         EXISTS (SELECT 1 FROM derivation_dependency e \
                 JOIN derivation_build dep ON dep.derivation = e.dependency \
                 WHERE e.derivation = root.derivation AND {dependency_open}) \
         OR EXISTS (SELECT 1 FROM ({runtime_needed}) needed \
                    JOIN derivation_build dep ON dep.derivation = needed.dependency \
                    WHERE {dependency_open}) AS has_open_dependency \
         FROM derivation_build root WHERE root.derivation = ANY($1::uuid[])",
        root_open = open_predicate("root"),
        dependency_open = open_predicate("dep"),
        runtime_needed = crate::graph::store_path_references::select_runtime_needed_derivations(
            "root.derivation"
        ),
    )
}

crate::sql_fn! {
    ROOTS_WITH_OPEN_DEPENDENCY = roots_with_open_dependency_sql,
        params = [DerivationIds(64)],
        budget = crate::sql::Budget::hot().buffers(3_000).because(
            "Root builds go through in batches of 64 per call. Builds use about 30 buffers each for index lookups on direct dependencies and runtime dependencies, so full batches go past the hot default of 2000."
        );
}

crate::sql! {
    /// The region is applied as bound arrays, not as a membership test.
    /// A recursive CTE is carrying no usable row estimate.
    /// The planner would answer a membership test with a scan of every shared build.
    /// A bound array is estimating small and is driving a nested loop over the unique index.
    WRITE_NEED = r#"
UPDATE derivation_build db
SET wanted = x.wanted, updated_at = (now() AT TIME ZONE 'UTC')
FROM unnest($1::uuid[], $2::bool[]) AS x(derivation, wanted)
WHERE db.derivation = x.derivation AND db.wanted <> x.wanted
RETURNING db.derivation, db.wanted
"#,
        params = [DerivationIds(64), Bools(false, 64)];
}

#[tracing::instrument(level = "debug", skip_all, fields(rows = region.len() + unwalked_roots.len()))]
async fn write_need(
    txn: &DatabaseTransaction,
    region: &[QueryResult],
    unwalked_roots: &[DerivationId],
) -> Result<Vec<QueryResult>, DbErr> {
    let mut derivations: Vec<uuid::Uuid> = Vec::with_capacity(region.len() + unwalked_roots.len());
    let mut wanted: Vec<bool> = Vec::with_capacity(region.len() + unwalked_roots.len());
    for row in region {
        let (Ok(derivation), Ok(want)) = (
            row.try_get::<uuid::Uuid>("", "derivation"),
            row.try_get::<bool>("", "wanted"),
        ) else {
            continue;
        };

        derivations.push(derivation);
        wanted.push(want);
    }
    for root in unwalked_roots {
        derivations.push(root.into_inner());
        wanted.push(false);
    }

    if derivations.is_empty() {
        return Ok(Vec::new());
    }

    txn.query_all_raw(WRITE_NEED.bind([derivations.into(), wanted.into()]))
        .await
}

struct RootWithOpenDependency {
    derivation: DerivationId,
    root_build_is_open: bool,
    has_open_dependency: bool,
}

async fn load_roots_with_open_dependency(
    txn: &DatabaseTransaction,
    roots: &[DerivationId],
) -> Result<Vec<RootWithOpenDependency>, DbErr> {
    let rows = txn
        .query_all_raw(ROOTS_WITH_OPEN_DEPENDENCY.bind([ids(roots)]))
        .await?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            Some(RootWithOpenDependency {
                derivation: DerivationId::new(row.try_get("", "derivation").ok()?),
                root_build_is_open: row.try_get("", "root_build_is_open").ok()?,
                has_open_dependency: row.try_get("", "has_open_dependency").ok()?,
            })
        })
        .collect())
}

pub(crate) async fn update_need<C>(db: &C, roots: &[DerivationId]) -> Result<NeedMoved, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    walk_need(db, &UPDATE_NEED, roots).await
}

pub(crate) async fn gain_need<C>(db: &C, roots: &[DerivationId]) -> Result<NeedMoved, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    walk_need(db, &GAIN_NEED, roots).await
}

#[tracing::instrument(level = "debug", skip_all, fields(walk = walk.name, roots = roots.len()))]
async fn walk_need<C>(
    db: &C,
    walk: &crate::sql::Query,
    roots: &[DerivationId],
) -> Result<NeedMoved, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    if roots.is_empty() {
        return Ok(NeedMoved::default());
    }

    let txn = crate::graph::walks::reuse_or_begin_transaction(db).await?;
    let _lock = lock_shared_builds(&txn, roots).await?;
    let (walked, unwalked): (Vec<_>, Vec<_>) = load_roots_with_open_dependency(&txn, roots)
        .await?
        .into_iter()
        .partition(|root| root.root_build_is_open || root.has_open_dependency);
    let walked: Vec<DerivationId> = walked.iter().map(|root| root.derivation).collect();
    let unwalked: Vec<DerivationId> = unwalked.iter().map(|root| root.derivation).collect();
    let moved = walk_need_and_mark_wanted(&txn, walk, &walked, &unwalked).await?;
    txn.commit().await?;

    Ok(moved)
}

fn partition_need_rows(rows: &[QueryResult]) -> NeedMoved {
    let mut moved = NeedMoved::default();
    for row in rows {
        let (Ok(derivation), Ok(wanted)) = (
            row.try_get::<uuid::Uuid>("", "derivation"),
            row.try_get::<bool>("", "wanted"),
        ) else {
            continue;
        };

        if wanted {
            moved.gained.push(DerivationId::new(derivation));
        } else {
            moved.lost.push(DerivationId::new(derivation));
        }
    }

    moved
}

async fn walk_need_and_mark_wanted(
    txn: &DatabaseTransaction,
    walk: &crate::sql::Query,
    walked: &[DerivationId],
    unwalked: &[DerivationId],
) -> Result<NeedMoved, DbErr> {
    let region = if walked.is_empty() {
        Vec::new()
    } else {
        txn.execute_unprepared(crate::graph::walks::work_mem(walk))
            .await?;
        txn.query_all_raw(walk.bind([ids(walked)])).await?
    };
    let moved = partition_need_rows(&write_need(txn, &region, unwalked).await?);
    let unwalked: HashSet<&DerivationId> = unwalked.iter().collect();
    add_lost_need_ids(
        moved
            .lost
            .iter()
            .filter(|derivation| !unwalked.contains(derivation))
            .copied(),
    );

    Ok(moved)
}

pub(crate) async fn settle_need<C>(
    db: &C,
    moved: &NeedMoved,
) -> Result<Vec<TransitionChange>, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    Ok(settle_need_with_limit(db, moved, usize::MAX).await?.changes)
}

/// Order is load-bearing on both sides.
/// The thaw and the adoption of jobs must precede the promote, which needs a builder and a job.
/// The skip must follow the un-promote, or it would try to settle a row still `Queued`.
#[tracing::instrument(level = "debug", skip_all, fields(gained = moved.gained.len(), lost = moved.lost.len()))]
async fn settle_need_with_limit<C>(
    db: &C,
    moved: &NeedMoved,
    derivation_revisit_limit: usize,
) -> Result<BudgetedNeedUpdate, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let mut changes = Vec::new();
    for gained in moved.gained.chunks(crate::IN_CHUNK_SIZE) {
        changes.extend(thaw_wanted(db, gained).await?);
        let adopted = crate::graph::reachability::adopt_unnamed_below(db, gained).await?;
        crate::task_board::dep_counts::bump_graph_version(db, &adopted.evaluations()).await?;
    }
    let mut forgotten = forget_misses_recorded_before_first_evaluation(db, &moved.gained).await?;
    let deferred_rewalk_derivations =
        forgotten.split_off(derivation_revisit_limit.min(forgotten.len()));
    let asked_again = update_need(db, &forgotten).await?;
    let wanted_derivation_ids_to_promote_after_deferred_rewalks =
        if deferred_rewalk_derivations.is_empty() {
            for gained in moved.gained.chunks(crate::IN_CHUNK_SIZE) {
                changes.extend(promote(db, gained).await?);
            }
            Vec::new()
        } else {
            moved.gained.clone()
        };
    changes.extend(settle_lost(db, &moved.lost).await?);
    changes.extend(settle_lost(db, &asked_again.lost).await?);

    Ok(BudgetedNeedUpdate {
        changes,
        deferred_rewalk_derivations,
        wanted_derivation_ids_to_promote_after_deferred_rewalks,
    })
}

async fn forget_misses_recorded_before_first_evaluation<C: ConnectionTrait>(
    db: &C,
    gained: &[DerivationId],
) -> Result<Vec<DerivationId>, DbErr> {
    let mut forgotten = Vec::new();
    for chunk in gained.chunks(crate::IN_CHUNK_SIZE) {
        forgotten.extend(returned_derivations(
            db.query_all_raw(FORGET_MISSES_FROM_BEFORE_ITS_FIRST_EVALUATION.bind([ids(chunk)]))
                .await?,
        ));
    }

    Ok(forgotten)
}

async fn ask_again_about_earlier_misses<C>(
    db: &C,
    gained: &[DerivationId],
) -> Result<NeedMoved, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let forgotten = forget_misses_recorded_before_first_evaluation(db, gained).await?;
    update_need(db, &forgotten).await
}

async fn settle_lost<C: ConnectionTrait>(
    db: &C,
    lost: &[DerivationId],
) -> Result<Vec<TransitionChange>, DbErr> {
    let mut changes = Vec::new();
    for lost in lost.chunks(crate::IN_CHUNK_SIZE) {
        changes.extend(unpromote_ungated(db, lost).await?);
        changes.extend(skip_unwanted(db, lost).await?);
    }

    Ok(changes)
}

pub(crate) async fn settle_batch_need<C>(
    db: &C,
    roots: &[DerivationId],
    inserted_derivations: &[DerivationId],
    moved: &NeedMoved,
) -> Result<Vec<TransitionChange>, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let mut changes = thaw_wanted(db, &moved.gained).await?;
    let mut below = roots.to_vec();
    below.extend_from_slice(inserted_derivations);
    below.extend_from_slice(&moved.gained);
    below.sort_unstable();
    below.dedup();
    let adopted = crate::graph::reachability::adopt_unnamed_below(db, &below).await?;
    crate::task_board::dep_counts::bump_graph_version(db, &adopted.evaluations()).await?;
    let asked_again = ask_again_about_earlier_misses(db, &moved.gained).await?;
    changes.extend(promote(db, &moved.gained).await?);
    changes.extend(settle_lost(db, &moved.lost).await?);
    changes.extend(settle_lost(db, &asked_again.lost).await?);

    Ok(changes)
}

#[tracing::instrument(level = "debug", skip_all, fields(candidates = derivations.len()))]
pub async fn settle_created<C: ConnectionTrait>(
    db: &C,
    derivations: &[DerivationId],
) -> Result<Vec<TransitionChange>, DbErr> {
    let mut changes = Vec::new();
    for chunk in derivations.chunks(crate::IN_CHUNK_SIZE) {
        changes.extend(skip_unwanted(db, chunk).await?);
        changes.extend(promote(db, chunk).await?);
    }

    Ok(changes)
}

#[derive(Debug, Default)]
pub struct SettledNeed {
    pub moved: NeedMoved,
    pub changes: Vec<TransitionChange>,
}

pub async fn update_and_settle_need<C>(db: &C, roots: &[DerivationId]) -> Result<SettledNeed, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let moved = update_need(db, roots).await?;
    let changes = settle_need(db, &moved).await?;

    Ok(SettledNeed { moved, changes })
}

pub async fn update_adopt_unchanged_and_settle_need<C>(
    db: &C,
    roots: &[DerivationId],
) -> Result<SettledNeed, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let moved = update_need(db, roots).await?;
    insert_missing_builds_below(db, roots, &moved).await?;
    let changes = settle_need(db, &moved).await?;

    Ok(SettledNeed { moved, changes })
}

async fn insert_missing_builds_below<C>(
    db: &C,
    builds: &[DerivationId],
    moved: &NeedMoved,
) -> Result<(), DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let gained: HashSet<DerivationId> = moved.gained.iter().copied().collect();
    let without_gain: Vec<DerivationId> = builds
        .iter()
        .filter(|d| !gained.contains(d))
        .copied()
        .collect();
    for builds in without_gain.chunks(crate::IN_CHUNK_SIZE) {
        let adopted = crate::graph::reachability::adopt_below_named_only(db, builds).await?;
        crate::task_board::dep_counts::bump_graph_version(db, &adopted.evaluations()).await?;
    }

    Ok(())
}

pub async fn settle_need_with_open_dependency(
    txn: &DatabaseTransaction,
    roots: &[DerivationId],
) -> Result<SettledNeed, DbErr> {
    if roots.is_empty() {
        return Ok(SettledNeed::default());
    }
    let _lock = lock_shared_builds(txn, roots).await?;
    let with_open_dependency: Vec<DerivationId> = load_roots_with_open_dependency(txn, roots)
        .await?
        .into_iter()
        .filter(|root| root.has_open_dependency)
        .map(|root| root.derivation)
        .collect();
    if with_open_dependency.is_empty() {
        return Ok(SettledNeed::default());
    }
    let moved = walk_need_and_mark_wanted(txn, &UPDATE_NEED, &with_open_dependency, &[]).await?;
    insert_missing_builds_below(txn, &with_open_dependency, &moved).await?;
    let changes = settle_need(txn, &moved).await?;

    Ok(SettledNeed { moved, changes })
}

pub async fn gain_and_settle_need<C>(
    db: &C,
    roots: &[DerivationId],
    inserted_derivations: &[DerivationId],
    newly_cache_available: &[DerivationId],
) -> Result<SettledNeed, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let updated = update_need(db, newly_cache_available).await?;
    let moved = updated.add_gain_after(gain_need(db, roots).await?);
    let changes = settle_batch_need(db, roots, inserted_derivations, &moved).await?;

    Ok(SettledNeed { moved, changes })
}

pub async fn gain_and_update_and_settle_need<C>(
    db: &C,
    misses: &[DerivationId],
    hits: &[DerivationId],
) -> Result<SettledNeed, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let updated = update_need(db, hits).await?;
    let moved = updated.add_gain_after(gain_need(db, misses).await?);
    insert_missing_builds_below(db, &[misses, hits].concat(), &moved).await?;
    let changes = settle_need(db, &moved).await?;

    Ok(SettledNeed { moved, changes })
}

#[derive(Debug, Default)]
pub struct BudgetedNeedUpdate {
    pub changes: Vec<TransitionChange>,
    pub deferred_rewalk_derivations: Vec<DerivationId>,
    pub wanted_derivation_ids_to_promote_after_deferred_rewalks: Vec<DerivationId>,
}

pub async fn update_and_settle_need_with_advisory_key_limit<C>(
    db: &C,
    roots: &[DerivationId],
    max_advisory_keys: usize,
) -> Result<BudgetedNeedUpdate, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let moved = update_need(db, roots).await?;
    settle_need_with_limit(db, &moved, max_advisory_keys.saturating_sub(roots.len())).await
}

pub async fn recheck_forgotten_need<C>(
    db: &C,
    forgotten: &[DerivationId],
) -> Result<Vec<TransitionChange>, DbErr>
where
    C: ConnectionTrait
        + TransactionTrait<Transaction = DatabaseTransaction>
        + crate::HasOpenTransaction,
{
    let asked_again = update_need(db, forgotten).await?;
    settle_lost(db, &asked_again.lost).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::can_start::test_rows::{drv, exec, transition_row};
    use gradient_entity::build::BuildStatus;
    use gradient_fixtures::mock::mock_db;
    use sea_orm::Value;
    use std::collections::BTreeMap;

    fn need_row(id: DerivationId, wanted: bool) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("derivation".to_owned(), Value::from(id.into_inner())),
            ("wanted".to_owned(), Value::from(wanted)),
        ])
    }

    fn root_row(id: DerivationId, open: bool, open_dependency: bool) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("derivation".to_owned(), Value::from(id.into_inner())),
            ("root_build_is_open".to_owned(), Value::from(open)),
            (
                "has_open_dependency".to_owned(),
                Value::from(open_dependency),
            ),
        ])
    }

    #[tokio::test]
    async fn a_fetchable_root_without_an_open_dependency_is_unwanted_without_a_walk() {
        let root = DerivationId::now_v7();
        let db = mock_db()
            .append_exec_results([exec(1)])
            .append_query_results([vec![root_row(root, false, false)]])
            .append_query_results([vec![need_row(root, false)]])
            .into_connection();

        let moved = update_need(&db, &[root]).await.unwrap();

        assert_eq!(moved.lost, vec![root]);
        assert!(moved.gained.is_empty());
        let statements: Vec<String> = db
            .into_transaction_log()
            .iter()
            .flat_map(|t| t.statements())
            .map(|s| s.sql.clone())
            .collect();
        assert!(
            statements
                .iter()
                .any(|sql| sql.contains("has_open_dependency"))
        );
        assert!(
            statements
                .iter()
                .any(|sql| sql.contains("SET wanted = x.wanted"))
        );
        assert!(
            !statements
                .iter()
                .any(|sql| sql.contains("WITH RECURSIVE region"))
        );
        assert!(
            !statements
                .iter()
                .any(|sql| sql.contains("SET LOCAL work_mem"))
        );
    }

    #[tokio::test]
    async fn a_root_with_an_open_dependency_is_looked_up_once_before_its_walk() {
        let root = DerivationId::now_v7();
        let db = mock_db()
            .append_exec_results([exec(1), exec(0), exec(0)])
            .append_query_results([vec![root_row(root, false, true)]])
            .append_query_results([
                Vec::<BTreeMap<String, Value>>::new(),
                Vec::<BTreeMap<String, Value>>::new(),
            ])
            .into_connection();

        let txn = db.begin().await.unwrap();
        settle_need_with_open_dependency(&txn, &[root])
            .await
            .unwrap();
        txn.commit().await.unwrap();

        let statements: Vec<String> = db
            .into_transaction_log()
            .iter()
            .flat_map(|t| t.statements())
            .map(|s| s.sql.clone())
            .collect();
        let count = |needle: &str| statements.iter().filter(|sql| sql.contains(needle)).count();
        assert_eq!(count("has_open_dependency"), 1);
        assert_eq!(count("WITH RECURSIVE region"), 1);
        assert_eq!(count("INSERT INTO build_job"), 1);
    }

    #[tokio::test]
    async fn a_need_move_thaws_what_gained_it_and_skips_what_lost_it() {
        let root = DerivationId::now_v7();
        let on = DerivationId::now_v7();
        let off = DerivationId::now_v7();
        let empty = Vec::<BTreeMap<String, Value>>::new();
        let db = mock_db()
            .append_exec_results([exec(0), exec(1), exec(0)])
            .append_query_results([vec![root_row(root, true, false)]])
            .append_query_results([vec![need_row(on, true), need_row(off, false)]])
            .append_query_results([vec![need_row(on, true), need_row(off, false)]])
            .append_query_results([
                vec![transition_row(on, 10, 0)],
                empty.clone(),
                empty.clone(),
                vec![drv(on)],
            ])
            .append_query_results([empty, vec![transition_row(off, 0, 10)]])
            .into_connection();

        let settled = update_and_settle_need(&db, &[root]).await.unwrap();

        assert_eq!(settled.moved.gained, vec![on]);
        assert_eq!(settled.moved.lost, vec![off]);
        let moves: Vec<_> = settled
            .changes
            .iter()
            .map(|c| (c.derivation, c.from, c.to))
            .collect();
        assert_eq!(
            moves,
            vec![
                (on, BuildStatus::Skipped, BuildStatus::Created),
                (on, BuildStatus::Created, BuildStatus::Queued),
                (off, BuildStatus::Created, BuildStatus::Skipped),
            ]
        );
    }

    #[tokio::test]
    async fn a_batch_move_names_below_its_roots_and_below_what_gained() {
        let inserted = DerivationId::now_v7();
        let root = DerivationId::now_v7();
        let on = DerivationId::now_v7();
        let off = DerivationId::now_v7();
        let empty = Vec::<BTreeMap<String, Value>>::new();
        let db = mock_db()
            .append_exec_results([exec(0), exec(1), exec(0)])
            .append_query_results([vec![root_row(root, true, false)]])
            .append_query_results([vec![need_row(on, true), need_row(off, false)]])
            .append_query_results([vec![need_row(on, true), need_row(off, false)]])
            .append_query_results([
                vec![transition_row(on, 10, 0)],
                empty.clone(),
                empty.clone(),
                vec![drv(on)],
            ])
            .append_query_results([empty, vec![transition_row(off, 0, 10)]])
            .into_connection();

        let settled = gain_and_settle_need(&db, &[root], &[inserted], &[])
            .await
            .unwrap();

        assert_eq!(settled.moved.gained, vec![on]);
        assert_eq!(settled.moved.lost, vec![off]);
        let log = db.into_transaction_log();
        let adopt = log
            .iter()
            .flat_map(|t| t.statements())
            .find(|s| s.sql.contains("INSERT INTO build_job"))
            .expect("the batch names what it reaches")
            .clone();
        let mut below: Vec<uuid::Uuid> =
            vec![root.into_inner(), inserted.into_inner(), on.into_inner()];
        below.sort_unstable();
        assert_eq!(
            adopt.values.map(|v| v.0),
            Some(vec![Value::from(below)]),
            "the roots, the builds the batch named and the gained shared build seed the naming walk together"
        );
    }

    #[tokio::test]
    async fn recount_wanted_flips_unreached_wanted_rows_off_and_reached_unwanted_rows_on() {
        let path = |c: &str| format!("/nix/store/{}-need.drv", c.repeat(32));
        let db = gradient_fixtures::shape::shape()
            .evaluation(gradient_types::EvaluationId::now_v7())
            .derivation(&path("1"))
            .output(&"a".repeat(32))
            .entry_point("reached")
            .derivation(&path("2"))
            .output(&"b".repeat(32))
            .into_database()
            .await;
        recount_wanted(&db.connection()).await.unwrap();
        db.execute(&format!(
            "UPDATE derivation_build SET wanted = NOT wanted \
             WHERE derivation IN (SELECT id FROM derivation WHERE hash IN ('{}', '{}'))",
            "1".repeat(32),
            "2".repeat(32)
        ))
        .await;
        let corrupted = (
            db.shared_build(&path("1")).await.wanted,
            db.shared_build(&path("2")).await.wanted,
        );

        let rewritten = recount_wanted(&db.connection()).await.unwrap();
        let repaired = (
            db.shared_build(&path("1")).await.wanted,
            db.shared_build(&path("2")).await.wanted,
        );
        let rewritten_again = recount_wanted(&db.connection()).await.unwrap();
        db.finish().await;

        assert_eq!(
            (corrupted, rewritten, repaired, rewritten_again),
            ((false, true), 2, (true, false), 0)
        );
    }
}
