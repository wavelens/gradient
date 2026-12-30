/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result};
use chrono::{Duration as ChronoDuration, NaiveDateTime};
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use std::collections::{HashMap, HashSet, VecDeque};
use tracing::info;
use uuid::Uuid;

use crate::evaluations::sbom::not_sbom;
use crate::graph::walks::{
    build_gc_root_reachability_cte_bodies, derivation_is_garbage_collection_root_predicate,
};
use crate::{DbContext, WorkerDb};
use gradient_types::*;

// Both scans start at their own candidates, not at every root. The scans follow each non-root candidate upward and stop at a root. They then walk down inside that upward set, starting at the derivations directly under the root. The proof that these steps find exactly the candidates that roots can reach is in docs/src/contributors/scheduler/cache-closure.md.
fn gc_orphan_candidates_sql() -> String {
    format!(
        "WITH RECURSIVE derivations_created_before_cutoff_without_root_reference AS MATERIALIZED (
             SELECT d.id AS derivation FROM derivation d
             WHERE d.created_at < $1 AND NOT {root}),
         {reachability}
         SELECT o.derivation AS id FROM derivations_created_before_cutoff_without_root_reference o
         WHERE NOT EXISTS (SELECT 1 FROM reachable_non_root_derivations r
                           WHERE r.derivation = o.derivation)",
        root = derivation_is_garbage_collection_root_predicate("d.id"),
        reachability = build_gc_root_reachability_cte_bodies(
            "reachable_non_root_derivations",
            "SELECT derivation FROM derivations_created_before_cutoff_without_root_reference"
        ),
    )
}

crate::sql_fn! {
    GC_ORPHAN_CANDIDATES = gc_orphan_candidates_sql,
        params = [Now],
        tier = Sweep,
        flags = [Walk];
}

crate::sql! {
    ORPHAN_DERIVATION_EDGES_QUERY = "WITH candidate AS MATERIALIZED ( \
             SELECT DISTINCT c.id FROM unnest($1::uuid[]) AS c(id)) \
         SELECT e.derivation, e.dependency FROM derivation_dependency e \
         JOIN candidate d ON d.id = e.dependency \
         JOIN candidate r ON r.id = e.derivation \
         UNION \
         SELECT ro.derivation, po.derivation AS dependency FROM candidate c \
         JOIN derivation_output po ON po.derivation = c.id \
         JOIN store_path_reference sr ON sr.referenced = po.hash \
         JOIN derivation_output ro ON ro.hash = sr.referrer \
         JOIN candidate r ON r.id = ro.derivation \
         WHERE ro.derivation <> po.derivation",
        params = [DerivationIds(64)],
        tier = Sweep;
}

fn order_referrers_first(
    candidates: Vec<DerivationId>,
    orphan_derivation_edges: &[(DerivationId, DerivationId)],
) -> Vec<DerivationId> {
    let mut pending_referrer_counts: HashMap<DerivationId, usize> =
        candidates.iter().map(|id| (*id, 0)).collect();
    let mut dependencies_by_derivation: HashMap<DerivationId, Vec<DerivationId>> = HashMap::new();
    for &(referrer, dependency) in orphan_derivation_edges {
        *pending_referrer_counts.entry(dependency).or_default() += 1;
        dependencies_by_derivation
            .entry(referrer)
            .or_default()
            .push(dependency);
    }

    let mut ready_derivations: VecDeque<DerivationId> = candidates
        .iter()
        .copied()
        .filter(|id| pending_referrer_counts[id] == 0)
        .collect();
    let mut ordered = Vec::with_capacity(candidates.len());
    while let Some(id) = ready_derivations.pop_front() {
        ordered.push(id);
        for dependency in dependencies_by_derivation.remove(&id).unwrap_or_default() {
            let count = pending_referrer_counts.entry(dependency).or_default();
            *count -= 1;
            if *count == 0 {
                ready_derivations.push_back(dependency);
            }
        }
    }
    ordered.extend(
        candidates
            .into_iter()
            .filter(|id| pending_referrer_counts[id] > 0),
    );
    ordered
}

pub fn cached_path_delete_condition(unused_since: &str, deletable_before: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM cached_path_signature s WHERE s.cached_path = cp.id)
         AND (cp.created_at < {unused_since}
              OR (cp.storage_limit_user IS NOT NULL AND cp.created_at < {deletable_before}
                  AND NOT EXISTS (SELECT 1 FROM store_path_content_producer p
                                  WHERE p.cached_path = cp.id AND p.cache IS NULL)))"
    )
}

pub fn unused_claim(claim: &str, unused_since: &str) -> String {
    format!(
        "({claim}.pinned_at IS NULL AND coalesce({claim}.last_fetched_at, {claim}.created_at) < {unused_since})"
    )
}

pub fn keep_claim_cte_bodies(checked_claims: &str, unused_since: &str) -> String {
    format!(
        "unused_claims_and_claims_above(id, cache, hash, unused) AS (
             SELECT s.id, s.cache, s.store_path_hash, true FROM cached_path_signature s
             WHERE {checked_claims} AND {unused}
             UNION
             SELECT s.id, s.cache, s.store_path_hash, {unused} FROM unused_claims_and_claims_above below
             JOIN store_path_reference r ON r.referenced = below.hash
             JOIN cached_path_signature s ON s.cache = below.cache AND s.store_path_hash = r.referrer
             WHERE below.unused),
         referenced_cache_claims(id, cache, hash) AS (
             SELECT id, cache, hash FROM unused_claims_and_claims_above WHERE NOT unused
             UNION
             SELECT below.id, below.cache, below.hash FROM referenced_cache_claims above
             JOIN store_path_reference r ON r.referrer = above.hash
             JOIN unused_claims_and_claims_above below ON below.cache = above.cache AND below.hash = r.referenced)",
        unused = unused_claim("s", unused_since),
    )
}

pub fn evaluations_used_by_releases() -> &'static str {
    "EXISTS (SELECT 1 FROM product_release r \
             WHERE r.evaluation = e.id OR r.sbom_evaluation = e.id OR r.next_release_build = e.id)"
}

fn newer_sbom_evaluation_condition() -> String {
    format!(
        "EXISTS (SELECT 1 FROM evaluation newer \
                 WHERE newer.previous = e.previous AND newer.kind = {sbom} \
                   AND (newer.created_at, newer.id) > (e.created_at, e.id))",
        sbom = i32::from(EvaluationKind::Sbom),
    )
}

pub fn release_needed_hash_condition(hash: &str) -> String {
    format!(
        "(EXISTS (WITH RECURSIVE path_and_folders_with_symlink_to_it(hash) AS ( \
                      SELECT {hash} \
                      UNION \
                      SELECT folder.hash FROM path_and_folders_with_symlink_to_it named \
                      JOIN sbom_symlink_target_paths target ON target.hash = named.hash \
                      JOIN cached_path folder ON folder.id = target.cached_path) \
                  SELECT 1 FROM path_and_folders_with_symlink_to_it named \
                  JOIN package_read_paths p ON p.hash = named.hash \
                  WHERE p.project = ANY(ARRAY( \
                      SELECT DISTINCT t.project FROM product_release r \
                      JOIN product pr ON pr.id = r.product \
                      JOIN task t ON t.id = pr.task))) \
          OR EXISTS (SELECT 1 FROM evaluation e \
                     WHERE substr(e.flake_source, length('/nix/store/') + 1, 32) = {hash} AND {used}))",
        used = evaluations_used_by_releases(),
    )
}

fn scan_deletable_path_hashes_sql() -> String {
    format!(
        "WITH RECURSIVE
         cached_paths_with_unused_cache_claims_and_hash_not_derivation_file_or_input_source
         AS MATERIALIZED (
             SELECT * FROM (
                 SELECT cp.id, cp.hash, ({unclaimed}) AS unclaimed FROM cached_path cp
                 WHERE NOT EXISTS (SELECT 1 FROM derivation d WHERE d.hash = cp.hash)
                   AND NOT EXISTS (SELECT 1 FROM derivation_input_source s WHERE s.hash = cp.hash)) cp
             WHERE cp.unclaimed OR EXISTS (SELECT 1 FROM cached_path_signature s
                                           WHERE s.cached_path = cp.id AND {unused})),
         cache_paths_for_deletion_scan AS MATERIALIZED (
             SELECT c.id, c.hash, c.unclaimed, o.derivation, {output_root} AS is_gc_root
             FROM cached_paths_with_unused_cache_claims_and_hash_not_derivation_file_or_input_source c
             LEFT JOIN derivation_output o ON o.hash = c.hash),
         non_root_derivations_producing_cached_path_hash AS MATERIALIZED (
             SELECT DISTINCT derivation FROM cache_paths_for_deletion_scan
             WHERE derivation IS NOT NULL AND NOT is_gc_root),
         {reachability},
         unreachable_cached_paths AS MATERIALIZED (
             SELECT c.id, c.hash, c.unclaimed FROM cache_paths_for_deletion_scan c
             LEFT JOIN reachable_non_root_derivations r ON r.derivation = c.derivation
             GROUP BY c.id, c.hash, c.unclaimed
             HAVING NOT bool_or(c.is_gc_root OR r.derivation IS NOT NULL)),
         deletable_cached_paths AS MATERIALIZED (
             SELECT c.id, c.hash, c.unclaimed FROM unreachable_cached_paths c
             WHERE NOT {needed_by_release}),
         {keep_claims}
         SELECT c.hash FROM deletable_cached_paths c
         WHERE c.unclaimed OR c.id IN (
             SELECT s.cached_path FROM cached_path_signature s
             WHERE s.cached_path IN (SELECT id FROM deletable_cached_paths) AND {unused}
               AND s.id NOT IN (SELECT id FROM referenced_cache_claims))",
        unclaimed = cached_path_delete_condition("$1", "$2"),
        unused = unused_claim("s", "$1"),
        output_root = derivation_is_garbage_collection_root_predicate("o.derivation"),
        needed_by_release = release_needed_hash_condition("c.hash"),
        reachability = build_gc_root_reachability_cte_bodies(
            "reachable_non_root_derivations",
            "SELECT derivation FROM non_root_derivations_producing_cached_path_hash"
        ),
        keep_claims = keep_claim_cte_bodies(
            "s.cached_path IN (SELECT id FROM deletable_cached_paths)",
            "$1"
        ),
    )
}

crate::sql_fn! {
    SCAN_DELETABLE_PATH_HASHES = scan_deletable_path_hashes_sql,
        params = [Now, Now],
        tier = Sweep,
        flags = [Walk];
}

pub async fn scan_deletable_path_hashes<C>(
    db: &C,
    unused_since: NaiveDateTime,
    deletable_before: NaiveDateTime,
) -> Result<Vec<String>, sea_orm::DbErr>
where
    C: ConnectionTrait
        + sea_orm::TransactionTrait<Transaction = sea_orm::DatabaseTransaction>
        + crate::HasOpenTransaction
        + Sync,
{
    let walk = crate::graph::walks::begin_walk(db, &SCAN_DELETABLE_PATH_HASHES).await?;
    let rows = walk
        .query_all_raw(
            SCAN_DELETABLE_PATH_HASHES.bind(
                [unused_since, deletable_before]
                    .map(|cutoff| sea_orm::Value::ChronoDateTime(Some(cutoff))),
            ),
        )
        .await?;
    walk.commit().await?;

    Ok(rows
        .iter()
        .filter_map(|r| r.try_get::<String>("", "hash").ok())
        .collect())
}

crate::sql_fn! {
    TASKS_WITH_EVALUATIONS_TO_DELETE = || format!(
        "SELECT t.id, t.keep_evaluations FROM task t \
         WHERE (t.keep_evaluations > 0 \
                AND EXISTS (SELECT 1 FROM evaluation e \
                            WHERE e.task = t.id AND {counted} AND NOT {used} \
                            OFFSET t.keep_evaluations LIMIT 1)) \
            OR EXISTS (SELECT 1 FROM evaluation e \
                       WHERE e.task = t.id AND e.kind = {sbom} \
                         AND (e.previous IS NULL OR {replaced}) \
                         AND e.status IN ({terminal}) AND NOT {used})",
        counted = crate::exclude_sbom_evaluations!("e"),
        sbom = i32::from(EvaluationKind::Sbom),
        terminal = crate::sql::status::eval_in(&EvaluationStatus::TERMINAL),
        used = evaluations_used_by_releases(),
        replaced = newer_sbom_evaluation_condition(),
    ),
        params = [],
        tier = Sweep;

    FINISHED_SBOM_EVALUATIONS_TO_DELETE = || format!(
        "SELECT e.id FROM evaluation e \
         WHERE e.task = $1 AND e.kind = {sbom} AND e.status IN ({terminal}) \
           AND (e.previous IS NULL OR e.previous = ANY($2::uuid[]) OR {replaced}) \
           AND NOT {used} \
         ORDER BY e.created_at DESC",
        sbom = i32::from(EvaluationKind::Sbom),
        terminal = crate::sql::status::eval_in(&EvaluationStatus::TERMINAL),
        used = evaluations_used_by_releases(),
        replaced = newer_sbom_evaluation_condition(),
    ),
        params = [TaskId, EvaluationIds(64)],
        tier = Sweep;

    EVALUATIONS_USED_BY_RELEASES = || format!(
        "SELECT e.id FROM evaluation e WHERE e.id = ANY($1::uuid[]) AND {}",
        evaluations_used_by_releases(),
    ),
        params = [EvaluationIds(64)],
        tier = Sweep;
}

pub async fn tasks_with_evaluations_to_delete<C: ConnectionTrait>(
    db: &C,
) -> Result<Vec<(TaskId, usize)>> {
    db.query_all_raw(TASKS_WITH_EVALUATIONS_TO_DELETE.stmt())
        .await
        .context("GC: query the tasks with more evaluations than they keep")?
        .iter()
        .map(|row| {
            let task = TaskId::new(row.try_get::<Uuid>("", "id")?);
            let keep = row.try_get::<i32>("", "keep_evaluations")?;
            Ok((task, usize::try_from(keep).unwrap_or_default()))
        })
        .collect()
}

pub async fn evaluation_gc_plan<C: ConnectionTrait>(
    db: &C,
    task_id: TaskId,
    keep: usize,
) -> Result<Vec<EvaluationId>> {
    if keep == 0 {
        return evaluations_to_delete(db, task_id, Vec::new()).await;
    }

    let newest_first: Vec<(EvaluationId, EvaluationStatus)> = EEvaluation::find()
        .select_only()
        .column(CEvaluation::Id)
        .column(CEvaluation::Status)
        .filter(CEvaluation::Task.eq(task_id))
        .filter(not_sbom())
        .order_by_desc(CEvaluation::CreatedAt)
        .into_tuple::<(EvaluationId, EvaluationStatus)>()
        .all(db)
        .await
        .context("GC: query evaluations")?;
    let ids = newest_first.iter().map(|(id, _)| *id).collect();
    let used = evaluations_with_a_release(db, ids).await?;
    let (ids, statuses): (Vec<EvaluationId>, Vec<EvaluationStatus>) = newest_first
        .into_iter()
        .filter(|(id, _)| !used.contains(id))
        .unzip();

    let chosen = evaluations_to_gc(&statuses, keep)
        .into_iter()
        .map(|i| ids[i])
        .collect();
    evaluations_to_delete(db, task_id, chosen).await
}

async fn evaluations_to_delete<C: ConnectionTrait>(
    db: &C,
    task_id: TaskId,
    mut deleted: Vec<EvaluationId>,
) -> Result<Vec<EvaluationId>> {
    deleted.extend(finished_sbom_evaluations_to_delete(db, task_id, &deleted).await?);
    Ok(deleted)
}

async fn evaluations_with_a_release<C: ConnectionTrait>(
    db: &C,
    evaluations: Vec<EvaluationId>,
) -> Result<HashSet<EvaluationId>> {
    let raw: Vec<Uuid> = evaluations.iter().map(|id| id.into_inner()).collect();
    db.query_all_raw(EVALUATIONS_USED_BY_RELEASES.bind([raw.into()]))
        .await
        .context("GC: query which evaluations the releases use")?
        .iter()
        .map(|row| Ok(EvaluationId::new(row.try_get::<Uuid>("", "id")?)))
        .collect()
}

async fn finished_sbom_evaluations_to_delete<C: ConnectionTrait>(
    db: &C,
    task_id: TaskId,
    deleted: &[EvaluationId],
) -> Result<Vec<EvaluationId>> {
    let deleted: Vec<Uuid> = deleted.iter().map(|id| id.into_inner()).collect();
    db.query_all_raw(
        FINISHED_SBOM_EVALUATIONS_TO_DELETE.bind([task_id.into_inner().into(), deleted.into()]),
    )
    .await
    .context("GC: query the SBOM evaluations of deleted evaluations")?
    .iter()
    .map(|row| Ok(EvaluationId::new(row.try_get::<Uuid>("", "id")?)))
    .collect()
}

pub async fn finished_evaluations_of_task_created_before<C: ConnectionTrait>(
    db: &C,
    task_id: TaskId,
    before: NaiveDateTime,
) -> Result<Vec<EvaluationId>> {
    let finished = EEvaluation::find()
        .filter(CEvaluation::Task.eq(task_id))
        .filter(not_sbom())
        .filter(CEvaluation::Status.is_in(EvaluationStatus::TERMINAL))
        .order_by_desc(CEvaluation::CreatedAt)
        .all(db)
        .await
        .context("query finished evaluations of task")?;

    let used = evaluations_with_a_release(db, finished.iter().map(|e| e.id).collect()).await?;
    let newest_first: Vec<EvaluationStatus> = finished.iter().map(|e| e.status).collect();
    let chosen = finished
        .into_iter()
        .enumerate()
        .filter(|(index, evaluation)| {
            evaluation.created_at < before
                && !must_keep_evaluation(&newest_first, *index)
                && !used.contains(&evaluation.id)
        })
        .map(|(_, evaluation)| evaluation.id)
        .collect();
    evaluations_to_delete(db, task_id, chosen).await
}

pub const KEPT_TARBALL_UPDATES_PER_TASK: usize = 20;

pub async fn list_channel_update_tarballs_beyond_newest_20<C: ConnectionTrait>(
    db: &C,
) -> Result<Vec<(ChannelUpdateId, String)>> {
    let updates = EChannelUpdate::find()
        .filter(CChannelUpdate::Tarball.is_not_null())
        .order_by_asc(CChannelUpdate::Task)
        .order_by_desc(CChannelUpdate::AdvancedAt)
        .order_by_desc(CChannelUpdate::Id)
        .all(db)
        .await
        .context("query the channel updates that still have a tarball")?;
    Ok(updates
        .chunk_by(|a, b| a.task == b.task)
        .flat_map(|of_task| of_task.iter().skip(KEPT_TARBALL_UPDATES_PER_TASK))
        .filter_map(|update| Some((update.id, update.tarball.clone()?)))
        .collect())
}

pub async fn clear_tarballs<C: ConnectionTrait>(db: &C, updates: &[ChannelUpdateId]) -> Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    EChannelUpdate::update_many()
        .col_expr(
            CChannelUpdate::Tarball,
            sea_orm::sea_query::Expr::value(Option::<String>::None),
        )
        .filter(CChannelUpdate::Id.is_in(updates.iter().copied()))
        .exec(db)
        .await
        .context("clear the tarball of old channel updates")?;
    Ok(())
}

crate::sql! {
    DELETE_UNREFERENCED_FILE_TEXT_SQL =
        "WITH unreferenced AS ( \
           SELECT sha256 FROM sbom_file_text text \
           WHERE NOT EXISTS (SELECT 1 FROM sbom_file file WHERE file.sha256 = text.sha256) \
           ORDER BY sha256 FOR UPDATE) \
         DELETE FROM sbom_file_text stored USING unreferenced \
         WHERE stored.sha256 = unreferenced.sha256",
        params = [],
        tier = Sweep;
}

pub async fn delete_unreferenced_file_text(db: &WorkerDb) -> Result<u64> {
    let deleted = db
        .execute_raw(DELETE_UNREFERENCED_FILE_TEXT_SQL.stmt())
        .await
        .context("GC: delete the texts of lock and license files that no output has")?;
    Ok(deleted.rows_affected())
}

pub async fn cleanup_old_channel_tarballs(ctx: &DbContext) -> Result<()> {
    let beyond = list_channel_update_tarballs_beyond_newest_20(&ctx.worker_db).await?;
    for (_, key) in &beyond {
        ctx.storage.nar_storage.delete_channel_tarball(key).await?;
    }
    let updates: Vec<ChannelUpdateId> = beyond.into_iter().map(|(id, _)| id).collect();
    clear_tarballs(&ctx.worker_db, &updates).await
}

pub async fn delete_unreferenced_commits(ctx: &DbContext, commit_ids: &[CommitId]) -> Result<()> {
    if commit_ids.is_empty() {
        return Ok(());
    }

    let still_referenced: std::collections::HashSet<CommitId> = EEvaluation::find()
        .select_only()
        .column(CEvaluation::Commit)
        .distinct()
        .filter(CEvaluation::Commit.is_in(commit_ids.to_vec()))
        .into_tuple::<CommitId>()
        .all(&ctx.worker_db)
        .await
        .context("GC: check commit references")?
        .into_iter()
        .collect();

    let orphaned: Vec<CommitId> = commit_ids
        .iter()
        .copied()
        .filter(|c| !still_referenced.contains(c))
        .collect();
    if orphaned.is_empty() {
        return Ok(());
    }

    ECommit::delete_many()
        .filter(CCommit::Id.is_in(orphaned))
        .exec(&ctx.worker_db)
        .await
        .context("GC: delete orphaned commits")?;
    Ok(())
}

pub async fn settle_after_delete(
    ctx: &DbContext,
    lost: &[DerivationId],
) -> Result<(usize, Vec<crate::status::TransitionChange>)> {
    let db = &ctx.worker_db;
    let adopted = if crate::graph::reachability::pending_orphans_among(db, lost)
        .await
        .context("GC: look for pending shared builds the deletion left unnamed")?
    {
        crate::graph::reachability::adopt_pending_closures(db)
            .await
            .context("GC: hand the deleted evaluations' names to the live ones")?
    } else {
        crate::graph::reachability::Adopted::default()
    };

    let mut changes = Vec::new();
    for chunk in lost
        .iter()
        .chain(adopted.derivations().iter())
        .copied()
        .collect::<Vec<_>>()
        .chunks(crate::IN_CHUNK_SIZE)
    {
        changes.extend(
            crate::graph::can_start::update_and_settle_need(db, chunk)
                .await
                .context("GC: settle need after deleting evaluations")?
                .changes,
        );
    }

    for chunk in lost.chunks(crate::IN_CHUNK_SIZE) {
        changes.extend(
            crate::graph::can_start::unpromote_ungated(db, chunk)
                .await
                .context("GC: settle the queue after deleting evaluations")?,
        );
    }

    for chunk in adopted.derivations().chunks(crate::IN_CHUNK_SIZE) {
        changes.extend(
            crate::graph::can_start::promote(db, chunk)
                .await
                .context("GC: queue what the live evaluations adopted")?,
        );
    }

    crate::task_board::dep_counts::bump_graph_version(db, &adopted.evaluations())
        .await
        .context("GC: bump the graph version of the adopting evaluations")?;

    Ok((adopted.pairs.len(), changes))
}

fn must_keep_evaluation(newest_first: &[EvaluationStatus], index: usize) -> bool {
    let newest_completed = newest_first
        .iter()
        .position(|status| *status == EvaluationStatus::Completed);
    index == 0 || Some(index) == newest_completed
}

fn evaluations_to_gc(newest_first: &[EvaluationStatus], keep: usize) -> Vec<usize> {
    let terminal: Vec<usize> = (0..newest_first.len())
        .filter(|&i| newest_first[i].is_terminal())
        .collect();
    let excess = terminal.len().saturating_sub(keep);
    if keep == 0 || excess == 0 {
        return Vec::new();
    }

    let (aborted, rest): (Vec<usize>, Vec<usize>) = terminal
        .into_iter()
        .rev()
        .partition(|&i| newest_first[i] == EvaluationStatus::Aborted);
    let mut delete: Vec<usize> = aborted
        .into_iter()
        .chain(rest)
        .filter(|&i| !must_keep_evaluation(newest_first, i))
        .take(excess)
        .collect();

    delete.sort_unstable();
    delete
}

pub async fn orphan_derivation_candidates<C>(
    db: &C,
    grace_hours: i64,
) -> Result<Vec<DerivationId>, sea_orm::DbErr>
where
    C: ConnectionTrait
        + sea_orm::TransactionTrait<Transaction = sea_orm::DatabaseTransaction>
        + crate::HasOpenTransaction
        + Sync,
{
    let cutoff = gradient_types::now() - ChronoDuration::hours(grace_hours.max(0));

    let walk = crate::graph::walks::begin_walk(db, &GC_ORPHAN_CANDIDATES).await?;
    let rows = walk
        .query_all_raw(GC_ORPHAN_CANDIDATES.bind([sea_orm::Value::ChronoDateTime(Some(cutoff))]))
        .await?;
    walk.commit().await?;

    let candidates: Vec<DerivationId> = rows
        .iter()
        .filter_map(|r| r.try_get::<Uuid>("", "id").ok().map(DerivationId::new))
        .collect();
    if candidates.is_empty() {
        return Ok(candidates);
    }
    info!(count = candidates.len(), "Running orphan derivation GC");

    let candidate_ids: Vec<Uuid> = candidates.iter().map(|id| id.into_inner()).collect();
    let orphan_derivation_edges: Vec<(DerivationId, DerivationId)> = db
        .query_all_raw(ORPHAN_DERIVATION_EDGES_QUERY.bind([candidate_ids.into()]))
        .await?
        .iter()
        .filter_map(|r| {
            let referrer = r.try_get::<Uuid>("", "derivation").ok()?;
            let dependency = r.try_get::<Uuid>("", "dependency").ok()?;
            Some((DerivationId::new(referrer), DerivationId::new(dependency)))
        })
        .collect();
    Ok(order_referrers_first(candidates, &orphan_derivation_edges))
}

#[cfg(test)]
mod tests {
    use super::*;
    use EvaluationStatus::*;
    use gradient_fixtures::mock::{mock_db, statements};

    use super::evaluations_to_gc as gc;

    #[test]
    fn orphan_derivations_come_before_their_dependencies() {
        let [a, b, c, d] = std::array::from_fn(|_| DerivationId::now_v7());
        let ordered = order_referrers_first(vec![c, b, d, a], &[(a, b), (b, c), (d, c)]);
        let position = |id| ordered.iter().position(|x| *x == id).expect("ordered");
        assert_eq!(ordered.len(), 4);
        assert!(position(a) < position(b));
        assert!(position(b) < position(c));
        assert!(position(d) < position(c));
    }

    #[test]
    fn orphan_derivations_in_a_reference_cycle_keep_their_place_in_the_order() {
        let [a, b, c] = std::array::from_fn(|_| DerivationId::now_v7());
        let ordered = order_referrers_first(vec![a, b, c], &[(a, b), (b, a)]);
        assert_eq!(ordered, vec![c, a, b]);
    }

    #[tokio::test]
    async fn only_tasks_with_more_evaluations_than_they_keep_exceed_the_limit() {
        let (first, second) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let db = gradient_fixtures::shape::shape()
            .evaluation(first)
            .evaluation_status(EvaluationStatus::Completed)
            .evaluation(second)
            .same_task_as(first)
            .evaluation_status(EvaluationStatus::Completed)
            .into_database()
            .await;
        let task = db
            .find::<EEvaluation>(first)
            .await
            .expect("the evaluation is present")
            .task
            .expect("the evaluation belongs to a task");

        db.execute(&format!(
            "UPDATE task SET keep_evaluations = 2 WHERE id = '{task}'"
        ))
        .await;
        assert!(
            tasks_with_evaluations_to_delete(&db.connection())
                .await
                .expect("the query runs")
                .is_empty()
        );

        db.execute(&format!(
            "UPDATE task SET keep_evaluations = 1 WHERE id = '{task}'"
        ))
        .await;
        assert_eq!(
            tasks_with_evaluations_to_delete(&db.connection())
                .await
                .expect("the query runs"),
            vec![(task, 1)]
        );
        db.finish().await;
    }

    #[test]
    fn active_evaluations_are_never_deleted() {
        assert!(gc(&[Queued, Building, Waiting, Fetching], 1).is_empty());
        assert!(gc(&[EvaluatingFlake, EvaluatingDerivation], 1).is_empty());
    }

    #[test]
    fn an_active_evaluation_neither_blocks_gc_nor_counts_toward_keep() {
        assert_eq!(gc(&[Building, Completed, Failed, Completed], 2), vec![3]);
        assert_eq!(gc(&[Completed, Building, Completed, Completed], 2), vec![3]);
    }

    #[test]
    fn aborted_evaluations_are_deleted_before_completed_or_failed_ones_over_keep_evaluations() {
        assert_eq!(
            gc(&[Completed, Failed, Aborted, Completed, Completed], 3),
            vec![2, 4]
        );
        assert_eq!(gc(&[Building, Aborted, Completed], 1), vec![1]);
    }

    #[test]
    fn oldest_finished_evaluations_are_deleted_first() {
        assert_eq!(gc(&[Completed, Failed, Completed, Failed], 2), vec![2, 3]);
        assert_eq!(
            gc(&[Failed, Aborted, Completed, Failed, Failed], 3),
            vec![1, 4]
        );
    }

    #[test]
    fn newest_successful_evaluation_is_kept_even_when_outside_the_keep_limit() {
        assert!(gc(&[Failed, Completed], 1).is_empty());
        assert_eq!(gc(&[Failed, Failed, Completed, Completed], 2), vec![1, 3]);
        assert_eq!(gc(&[Failed, Aborted, Failed], 1), vec![1, 2]);
    }

    #[test]
    fn newest_aborted_evaluation_is_kept_even_when_outside_the_keep_limit() {
        assert_eq!(gc(&[Aborted, Failed, Failed], 1), vec![1, 2]);
        assert_eq!(gc(&[Aborted, Aborted, Completed], 1), vec![1]);
    }

    #[test]
    fn a_task_with_steady_input_updates_shrinks_to_keep() {
        let mut task = vec![Building, Failed];
        task.extend([Failed; 30]);
        task.extend([Completed; 5]);
        task.push(Aborted);

        let survivors: Vec<EvaluationStatus> = (0..task.len())
            .filter(|i| !gc(&task, 3).contains(i))
            .map(|i| task[i])
            .collect();

        assert_eq!(survivors, vec![Building, Failed, Failed, Completed]);
    }

    #[test]
    fn evaluations_within_keep_stay() {
        assert!(gc(&[Aborted], 1).is_empty());
        assert!(gc(&[Completed, Failed, Aborted], 3).is_empty());
    }

    #[test]
    fn keep_zero_deletes_nothing() {
        assert!(gc(&[Completed, Aborted], 0).is_empty());
    }

    fn exec(rows_affected: u64) -> sea_orm::MockExecResult {
        sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected,
        }
    }

    #[tokio::test]
    async fn the_live_evaluations_adopt_before_the_lost_names_are_regated() {
        use sea_orm::Value;
        use std::collections::BTreeMap;

        let live = EvaluationId::now_v7();
        let orphan = DerivationId::now_v7();
        let empty = Vec::<BTreeMap<String, Value>>::new();
        let db = mock_db()
            .append_query_results([vec![BTreeMap::from([(
                "?column?".to_owned(),
                Value::Int(Some(1)),
            )])]])
            .append_exec_results([exec(0)])
            .append_query_results([vec![BTreeMap::from([
                ("evaluation".to_owned(), Value::from(live.into_inner())),
                ("derivation".to_owned(), Value::from(orphan.into_inner())),
            ])]])
            .append_exec_results([exec(0), exec(0)])
            .append_query_results([vec![BTreeMap::from([
                ("derivation".to_owned(), Value::from(orphan.into_inner())),
                ("root_build_is_open".to_owned(), Value::from(true)),
                ("has_open_dependency".to_owned(), Value::from(false)),
            ])]])
            .append_query_results([empty.clone(), empty.clone(), empty])
            .append_exec_results([exec(1)])
            .into_connection();

        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        let (adopted, changes) = settle_after_delete(&ctx, &[orphan]).await.unwrap();
        drop(ctx);

        assert_eq!(adopted, 1);
        assert!(changes.is_empty());
        let log = statements(pool.into_transaction_log());
        assert_eq!(log.len(), 10, "{log:?}");
        assert!(
            log[0].contains(
                "NOT EXISTS (SELECT 1 FROM build_job bj WHERE bj.derivation = db.derivation) LIMIT 1"
            ),
            "the GC asks before it walks: {log:?}"
        );
        assert!(
            log[1].contains("SET LOCAL work_mem") && log[2].contains("INSERT INTO build_job"),
            "the walk runs under its own raise: {log:?}"
        );
        assert!(
            log[3].contains("ORDER BY derivation FOR NO KEY UPDATE")
                && log[4].contains("has_open_dependency")
                && log[5].contains("SET LOCAL work_mem")
                && log[6].contains("ON d.derivation = r.derivation ORDER BY r.derivation"),
            "what lost a name and what gained one are updated together, locked and raised: {log:?}"
        );
        assert!(
            log[7].contains("SET status = 0") && log[7].contains("db.derivation = ANY($1::uuid[])"),
            "the lost set is re-gated only after the names moved: {log:?}"
        );
        assert!(
            log[8].contains("SET status = 1"),
            "what was adopted is queued where its gates hold: {log:?}"
        );
        assert!(
            log[9].contains("graph_version = e.graph_version + 1"),
            "{log:?}"
        );
    }

    #[tokio::test]
    async fn a_deletion_that_orphans_nothing_pending_walks_nothing() {
        use sea_orm::Value;
        use std::collections::BTreeMap;

        let d = DerivationId::now_v7();
        let empty = Vec::<BTreeMap<String, Value>>::new();
        let db = mock_db()
            .append_query_results([empty.clone(), empty.clone(), empty])
            .append_exec_results([exec(0), exec(0)])
            .into_connection();

        let (ctx, pool) = crate::test_ctx::ctx(db).await;
        let (adopted, changes) = settle_after_delete(&ctx, &[d]).await.unwrap();
        drop(ctx);

        assert_eq!(adopted, 0);
        assert!(changes.is_empty());
        let log = statements(pool.into_transaction_log());
        assert_eq!(log.len(), 4, "{log:?}");
        assert!(
            log[0].contains("LIMIT 1")
                && !log.iter().any(|s| s.contains("INSERT INTO build_job"))
                && log[2].contains("has_open_dependency")
                && !log.iter().any(|s| s.contains("WITH RECURSIVE region"))
                && !log.iter().any(|s| s.contains("SET wanted ="))
                && log[3].contains("SET status = 0"),
            "{log:?}"
        );
    }

    #[tokio::test]
    async fn a_delete_before_a_date_spares_running_newest_finished_and_newest_completed_evaluations()
     {
        let day = |n: i64| gradient_fixtures::test_date() + ChronoDuration::days(n);
        let [running, oldest, older, newest_completed, newest] =
            std::array::from_fn(|_| EvaluationId::now_v7());
        let db = gradient_fixtures::shape::shape()
            .evaluation(running)
            .evaluation_option(|e| e.created_at = day(0))
            .evaluation(oldest)
            .same_task_as(running)
            .evaluation_status(Failed)
            .evaluation_option(|e| e.created_at = day(1))
            .evaluation(older)
            .same_task_as(running)
            .evaluation_status(Completed)
            .evaluation_option(|e| e.created_at = day(2))
            .evaluation(newest_completed)
            .same_task_as(running)
            .evaluation_status(Completed)
            .evaluation_option(|e| e.created_at = day(3))
            .evaluation(newest)
            .same_task_as(running)
            .evaluation_status(Failed)
            .evaluation_option(|e| e.created_at = day(4))
            .into_database()
            .await;
        let conn = db.connection();
        let task = EEvaluation::find_by_id(running)
            .one(&conn)
            .await
            .expect("the evaluation reads")
            .and_then(|e| e.task)
            .expect("a task");

        let everything = finished_evaluations_of_task_created_before(&conn, task, day(10))
            .await
            .expect("the evaluations read");
        assert_eq!(everything, vec![older, oldest]);
        let before_older = finished_evaluations_of_task_created_before(&conn, task, day(2))
            .await
            .expect("the evaluations read");
        assert_eq!(before_older, vec![oldest]);
        db.finish().await;
    }

    use CachedStorePathClaimState::*;
    use gradient_fixtures::database::{TestDatabase, TestDependencyLink};
    use gradient_fixtures::test_date;
    use proptest::prelude::*;
    use proptest::test_runner::TestRunner;
    use std::collections::HashSet;

    crate::sql! {
        LEGACY_ORPHAN_DERIVATION_SCAN_SQL = "WITH RECURSIVE reachable(derivation) AS ( \
                 SELECT derivation FROM entry_point UNION SELECT derivation FROM build_job \
                 UNION SELECT e.dependency FROM reachable r \
                 JOIN (SELECT derivation, dependency FROM derivation_dependency \
                       UNION ALL SELECT ro.derivation, po.derivation FROM derivation_output ro \
                       JOIN store_path_reference sr ON sr.referrer = ro.hash \
                       JOIN derivation_output po ON po.hash = sr.referenced \
                       WHERE po.derivation <> ro.derivation) e ON e.derivation = r.derivation) \
             SELECT d.id FROM derivation d WHERE d.created_at < $1 \
               AND NOT EXISTS (SELECT 1 FROM reachable rc WHERE rc.derivation = d.id)",
            params = [Now],
            tier = Sweep;

        OLD_DELETABLE_CACHED_PATH_SCAN_SQL = "WITH RECURSIVE reachable(derivation) AS ( \
                 SELECT derivation FROM entry_point UNION SELECT derivation FROM build_job \
                 UNION SELECT e.dependency FROM reachable r \
                 JOIN (SELECT derivation, dependency FROM derivation_dependency \
                       UNION ALL SELECT ro.derivation, po.derivation FROM derivation_output ro \
                       JOIN store_path_reference sr ON sr.referrer = ro.hash \
                       JOIN derivation_output po ON po.hash = sr.referenced \
                       WHERE po.derivation <> ro.derivation) e ON e.derivation = r.derivation), \
             live(hash) AS ( \
                 SELECT o.hash FROM derivation_output o JOIN reachable t ON t.derivation = o.derivation \
                 UNION SELECT d.hash FROM derivation d \
                 UNION SELECT s.hash FROM derivation_input_source s), \
             kept_claim(cache, hash) AS ( \
                 SELECT s.cache, s.store_path_hash FROM cached_path_signature s \
                 WHERE s.pinned_at IS NOT NULL OR coalesce(s.last_fetched_at, s.created_at) >= $1 \
                 UNION SELECT s.cache, s.store_path_hash FROM kept_claim k \
                 JOIN store_path_reference sr ON sr.referrer = k.hash \
                 JOIN cached_path_signature s ON s.cache = k.cache AND s.store_path_hash = sr.referenced) \
             SELECT cp.hash FROM cached_path cp \
             WHERE NOT EXISTS (SELECT 1 FROM live l WHERE l.hash = cp.hash) \
               AND (EXISTS (SELECT 1 FROM cached_path_signature s \
                            WHERE s.cached_path = cp.id \
                              AND NOT EXISTS (SELECT 1 FROM kept_claim k \
                                              WHERE k.cache = s.cache AND k.hash = s.store_path_hash)) \
                    OR (cp.created_at < $1 \
                        AND NOT EXISTS (SELECT 1 FROM cached_path_signature s \
                                        WHERE s.cached_path = cp.id)))",
            params = [Now],
            tier = Sweep;
    }

    #[derive(Clone, Copy, Debug)]
    #[expect(
        clippy::enum_variant_names,
        reason = "Every variant can indicate when a claim can occur relative to a cutoff in garbage collection."
    )]
    enum CachedStorePathClaimState {
        NoClaimCachedPathCreatedBeforeCutoff,
        NoClaimPathCreatedAfterCutoff,
        ClaimUnusedBeforeCutoff,
        ClaimCreatedAfterCutoff,
        PinnedClaimUnusedSinceBeforeCutoff,
        OldUnusedClaimAndNewClaimAfterCutoff,
        CreatedBeforeCutoffFetchedAfterCutoff,
    }

    #[derive(Clone, Debug, Default)]
    struct DerivationGarbageCollectionTestInput {
        referenced_by_build_job: bool,
        entry_point_points_at_this_derivation: bool,
        was_created_before_cutoff: bool,
        output_store_hash_equals_previous_derivation_output: bool,
        cached_output_store_path_claim_state: Option<CachedStorePathClaimState>,
        cached_derivation_file_path_claim_state: Option<CachedStorePathClaimState>,
        input_source_cached_store_path_claim_state: Option<Option<CachedStorePathClaimState>>,
    }

    #[derive(Clone, Debug)]
    struct GarbageCollectionTestDerivationGraph {
        test_derivations_by_index: Vec<DerivationGarbageCollectionTestInput>,
        dependency_edges: Vec<(usize, usize, TestDependencyLink)>,
    }

    fn make_store_hash(kind: char, index: usize) -> String {
        format!("{kind}{index:0>31}")
    }

    fn derivation_path(index: usize) -> String {
        format!("/nix/store/{}-n{index}.drv", make_store_hash('d', index))
    }

    async fn insert_test_graph_into_fresh_database(
        graph: &GarbageCollectionTestDerivationGraph,
    ) -> TestDatabase {
        let derivations = &graph.test_derivations_by_index;
        let mut output_hashes: Vec<String> = Vec::new();
        for (index, derivation) in derivations.iter().enumerate() {
            let hash = match output_hashes.last() {
                Some(previous)
                    if derivation.output_store_hash_equals_previous_derivation_output =>
                {
                    previous.clone()
                }
                _ => make_store_hash('b', index),
            };
            output_hashes.push(hash);
        }

        let (first_cache, second_cache) = (CacheId::now_v7(), CacheId::now_v7());
        let unproduced = make_store_hash('z', 0);
        let mut claim_states = vec![(unproduced.clone(), ClaimUnusedBeforeCutoff)];
        let mut shape = gradient_fixtures::shape::shape()
            .evaluation(EvaluationId::now_v7())
            .into_cache(first_cache)
            .into_cache(second_cache);
        for (index, derivation) in derivations.iter().enumerate() {
            shape = shape
                .derivation(&derivation_path(index))
                .output(&output_hashes[index]);
            if derivation.referenced_by_build_job {
                shape = shape.job();
            }
            if derivation.entry_point_points_at_this_derivation {
                shape = shape.entry_point(&format!("attribute{index}"));
            }
            if let Some(state) = derivation.input_source_cached_store_path_claim_state {
                let hash = make_store_hash('s', index);
                shape = shape.input_source(&format!("/nix/store/{hash}-source{index}"));
                claim_states.extend(state.map(|state| (hash, state)));
            }
            claim_states.extend(
                derivation
                    .cached_output_store_path_claim_state
                    .map(|state| (output_hashes[index].clone(), state)),
            );
            claim_states.extend(
                derivation
                    .cached_derivation_file_path_claim_state
                    .map(|state| (make_store_hash('d', index), state)),
            );
        }
        for &(dependent, dependency, kind) in &graph.dependency_edges {
            let dependency = derivation_path(dependency);
            shape = shape.derivation(&derivation_path(dependent));
            shape = match kind {
                TestDependencyLink::Build => shape.depends_on(&dependency),
                TestDependencyLink::Runtime => shape.runtime_depends_on(&dependency),
                TestDependencyLink::Both => shape.both_depends_on(&dependency),
            };
        }
        let mut seen = HashSet::new();
        claim_states.retain(|(hash, _)| seen.insert(hash.clone()));
        for (hash, _) in &claim_states {
            shape = shape.cached_path(hash, "package");
        }
        let db = shape.into_database().await;

        let (before, after) = (
            test_date() - ChronoDuration::days(10),
            test_date() + ChronoDuration::days(10),
        );
        let mut sql = String::new();
        for (index, derivation) in derivations.iter().enumerate() {
            let created_at = if derivation.was_created_before_cutoff {
                before
            } else {
                after
            };
            sql += &format!(
                "UPDATE derivation SET created_at = '{created_at}' WHERE hash = '{}';",
                make_store_hash('d', index)
            );
        }
        let claim =
            |hash: &str, cache: CacheId, created: NaiveDateTime, fetched: &str, pinned: &str| {
                format!(
                    "INSERT INTO cached_path_signature \
                     (id, cached_path, cache, fetch_count, created_at, last_fetched_at, pinned_at) \
                 SELECT uuidv7(), cp.id, '{cache}', 0, '{created}', {fetched}, {pinned} \
                 FROM cached_path cp WHERE cp.hash = '{hash}';"
                )
            };
        let (fetched_after, pinned_before) = (format!("'{after}'"), format!("'{before}'"));
        for (hash, state) in &claim_states {
            let path_created_at = match state {
                NoClaimPathCreatedAfterCutoff => after,
                _ => before,
            };
            sql += &format!(
                "UPDATE cached_path SET created_at = '{path_created_at}' WHERE hash = '{hash}';"
            );
            sql += &match state {
                NoClaimCachedPathCreatedBeforeCutoff | NoClaimPathCreatedAfterCutoff => {
                    String::new()
                }
                ClaimUnusedBeforeCutoff => claim(hash, first_cache, before, "NULL", "NULL"),
                ClaimCreatedAfterCutoff => claim(hash, first_cache, after, "NULL", "NULL"),
                PinnedClaimUnusedSinceBeforeCutoff => {
                    claim(hash, first_cache, before, "NULL", &pinned_before)
                }
                OldUnusedClaimAndNewClaimAfterCutoff => {
                    claim(hash, first_cache, before, "NULL", "NULL")
                        + &claim(hash, second_cache, after, "NULL", "NULL")
                }
                CreatedBeforeCutoffFetchedAfterCutoff => {
                    claim(hash, first_cache, before, &fetched_after, "NULL")
                }
            };
        }
        sql += &format!(
            "INSERT INTO cached_path (id, hash, nar_object_storage_key, package, file_hash, \
                 file_size, nar_size, nar_hash, debug_info_indexed, \
                 server_computed_hashes_and_sizes, created_at) \
             SELECT uuidv7(), hash, hash || '-duplicate', package, 'sha256:other', file_size, \
                 nar_size, 'sha256:othernar', false, false, created_at \
             FROM cached_path WHERE hash = '{unproduced}'; \
             INSERT INTO cached_path_signature \
                 (id, cached_path, cache, fetch_count, created_at, last_fetched_at, pinned_at) \
             SELECT uuidv7(), cp.id, '{second_cache}', 0, '{before}', NULL, NULL \
             FROM cached_path cp WHERE cp.nar_object_storage_key = '{unproduced}-duplicate';"
        );
        db.execute(&sql).await;

        db
    }

    type SortedScanResults = ((Vec<Uuid>, Vec<String>), (Vec<Uuid>, Vec<String>));

    async fn run_new_orphan_and_cached_path_scans_and_old_reference_queries_returning_sorted_results(
        conn: &sea_orm::DatabaseConnection,
    ) -> SortedScanResults {
        let cutoff = || sea_orm::Value::ChronoDateTime(Some(test_date()));
        let ids = |rows: Vec<sea_orm::QueryResult>| {
            let mut ids: Vec<Uuid> = rows
                .iter()
                .map(|r| r.try_get::<Uuid>("", "id").expect("an id column"))
                .collect();
            ids.sort_unstable();
            ids
        };
        let hashes = |rows: Vec<sea_orm::QueryResult>| {
            let mut hashes: Vec<String> = rows
                .iter()
                .map(|r| r.try_get::<String>("", "hash").expect("a hash column"))
                .collect();
            hashes.sort_unstable();
            hashes
        };

        let new_orphans = ids(conn
            .query_all_raw(GC_ORPHAN_CANDIDATES.bind([cutoff()]))
            .await
            .expect("the orphan scan runs"));
        let mut new_paths = scan_deletable_path_hashes(conn, test_date(), test_date())
            .await
            .expect("the cached path scan runs");
        new_paths.sort_unstable();
        let old_orphans = ids(conn
            .query_all_raw(LEGACY_ORPHAN_DERIVATION_SCAN_SQL.bind([cutoff()]))
            .await
            .expect("the old orphan scan runs"));
        let old_paths = hashes(
            conn.query_all_raw(OLD_DELETABLE_CACHED_PATH_SCAN_SQL.bind([cutoff()]))
                .await
                .expect("the old cached path scan runs"),
        );

        ((new_orphans, new_paths), (old_orphans, old_paths))
    }

    #[tokio::test]
    async fn orphan_derivation_and_deletable_cached_path_scans_match_old_whole_graph_walk_queries()
    {
        let old =
            |output: Option<CachedStorePathClaimState>| DerivationGarbageCollectionTestInput {
                was_created_before_cutoff: true,
                cached_output_store_path_claim_state: output,
                ..Default::default()
            };
        let root = |output| DerivationGarbageCollectionTestInput {
            referenced_by_build_job: true,
            ..old(output)
        };
        let reuse =
            |input: DerivationGarbageCollectionTestInput| DerivationGarbageCollectionTestInput {
                output_store_hash_equals_previous_derivation_output: true,
                ..input
            };
        let graph = GarbageCollectionTestDerivationGraph {
            test_derivations_by_index: vec![
                DerivationGarbageCollectionTestInput {
                    cached_derivation_file_path_claim_state: Some(ClaimUnusedBeforeCutoff),
                    ..old(Some(ClaimUnusedBeforeCutoff))
                },
                old(Some(ClaimUnusedBeforeCutoff)),
                root(Some(ClaimUnusedBeforeCutoff)),
                DerivationGarbageCollectionTestInput {
                    cached_derivation_file_path_claim_state: Some(ClaimUnusedBeforeCutoff),
                    input_source_cached_store_path_claim_state: Some(Some(ClaimUnusedBeforeCutoff)),
                    ..old(Some(PinnedClaimUnusedSinceBeforeCutoff))
                },
                old(Some(OldUnusedClaimAndNewClaimAfterCutoff)),
                DerivationGarbageCollectionTestInput {
                    entry_point_points_at_this_derivation: true,
                    ..old(Some(CreatedBeforeCutoffFetchedAfterCutoff))
                },
                old(Some(NoClaimPathCreatedAfterCutoff)),
                old(Some(NoClaimCachedPathCreatedBeforeCutoff)),
                DerivationGarbageCollectionTestInput {
                    was_created_before_cutoff: false,
                    ..old(Some(ClaimUnusedBeforeCutoff))
                },
                reuse(old(None)),
                old(Some(ClaimUnusedBeforeCutoff)),
                reuse(root(None)),
                DerivationGarbageCollectionTestInput {
                    was_created_before_cutoff: false,
                    ..old(None)
                },
                DerivationGarbageCollectionTestInput {
                    was_created_before_cutoff: false,
                    ..root(None)
                },
                old(Some(ClaimUnusedBeforeCutoff)),
            ],
            dependency_edges: vec![
                (2, 0, TestDependencyLink::Runtime),
                (2, 1, TestDependencyLink::Build),
                (3, 0, TestDependencyLink::Both),
                (4, 3, TestDependencyLink::Build),
                (5, 6, TestDependencyLink::Runtime),
                (6, 7, TestDependencyLink::Build),
                (9, 8, TestDependencyLink::Runtime),
                (11, 0, TestDependencyLink::Runtime),
                (12, 4, TestDependencyLink::Build),
                (13, 14, TestDependencyLink::Build),
            ],
        };
        let db = insert_test_graph_into_fresh_database(&graph).await;
        let (new, reference) =
            run_new_orphan_and_cached_path_scans_and_old_reference_queries_returning_sorted_results(
                &db.connection(),
            )
            .await;
        let mut expected_orphans = Vec::new();
        for index in [3, 4, 9, 10] {
            expected_orphans.push(db.id_of(&derivation_path(index)).await.into_inner());
        }
        expected_orphans.sort_unstable();
        db.finish().await;

        let unproduced = make_store_hash('z', 0);
        let mut expected_paths = vec![
            make_store_hash('b', 4),
            make_store_hash('b', 8),
            unproduced.clone(),
            unproduced,
        ];
        expected_paths.sort_unstable();
        assert_eq!(new, reference);
        assert_eq!(new, (expected_orphans, expected_paths));
    }

    fn random_derivation_graph_strategy()
    -> impl Strategy<Value = GarbageCollectionTestDerivationGraph> {
        let claim_state = proptest::option::of(prop_oneof![
            Just(NoClaimCachedPathCreatedBeforeCutoff),
            Just(NoClaimPathCreatedAfterCutoff),
            Just(ClaimUnusedBeforeCutoff),
            Just(ClaimCreatedAfterCutoff),
            Just(PinnedClaimUnusedSinceBeforeCutoff),
            Just(OldUnusedClaimAndNewClaimAfterCutoff),
            Just(CreatedBeforeCutoffFetchedAfterCutoff),
        ]);
        let derivation = (
            proptest::bool::weighted(0.3),
            proptest::bool::weighted(0.15),
            proptest::bool::weighted(0.7),
            proptest::bool::weighted(0.15),
            claim_state.clone(),
            proptest::option::weighted(0.2, claim_state.clone()),
            proptest::option::weighted(0.2, claim_state),
        )
            .prop_map(
                |(job, entry_point, old, reuse, output, derivation_file, input_source)| {
                    DerivationGarbageCollectionTestInput {
                        referenced_by_build_job: job,
                        entry_point_points_at_this_derivation: entry_point,
                        was_created_before_cutoff: old,
                        output_store_hash_equals_previous_derivation_output: reuse,
                        cached_output_store_path_claim_state: output,
                        cached_derivation_file_path_claim_state: derivation_file.flatten(),
                        input_source_cached_store_path_claim_state: input_source,
                    }
                },
            );
        let dependency_link = prop_oneof![
            Just(TestDependencyLink::Build),
            Just(TestDependencyLink::Runtime),
            Just(TestDependencyLink::Both)
        ];
        (1usize..=9)
            .prop_flat_map(move |count| {
                (
                    proptest::collection::vec(derivation.clone(), count),
                    proptest::collection::vec(
                        (0..count, 0..count, dependency_link.clone()),
                        0..=2 * count,
                    ),
                )
            })
            .prop_map(|(test_derivations_by_index, edges)| {
                let mut seen = HashSet::new();
                GarbageCollectionTestDerivationGraph {
                    test_derivations_by_index,
                    dependency_edges: edges
                        .into_iter()
                        .filter(|(a, b, _)| a != b)
                        .map(|(a, b, kind)| (a.max(b), a.min(b), kind))
                        .filter(|(a, b, _)| seen.insert((*a, *b)))
                        .collect(),
                }
            })
    }

    #[test]
    fn orphan_and_deletable_cached_path_scans_match_old_whole_graph_walk_on_random_graphs() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("The tokio runtime can start.");
        let mut runner = TestRunner::new(ProptestConfig {
            cases: 24,
            max_shrink_iters: 32,
            failure_persistence: None,
            ..ProptestConfig::default()
        });
        if let Err(failure) = runner.run(&random_derivation_graph_strategy(), |graph| {
            let (new, old) = runtime.block_on(async {
                let db = insert_test_graph_into_fresh_database(&graph).await;
                let results =
                    run_new_orphan_and_cached_path_scans_and_old_reference_queries_returning_sorted_results(
                        &db.connection(),
                    )
                    .await;
                db.finish().await;
                results
            });
            prop_assert_eq!(new, old);
            Ok(())
        }) {
            panic!("{failure}");
        }
    }
}
