/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;

use anyhow::{Context, Result};
use chrono::NaiveDateTime;
use futures::StreamExt;
use gradient_db::DbContext;
use gradient_db::graph::runtime_can_start::{StoreContentToRetire, retire_outputs};
use gradient_db::graph::walks::{ClosureDirection, live_store_path_closure_cte_body};
use gradient_entity::build::BuildStatus;
use gradient_types::ids::{BuildAttemptId, CachedPathId, CommitId, DerivationId, EvaluationId};
use gradient_types::*;
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, TransactionTrait, Value};
use tracing::{info, warn};
use uuid::Uuid;

use crate::messages::{GcReport, GcRequest};

const MAX_CONCURRENT_NAR_OBJECT_DELETES: usize = 16;

const MAX_DEPENDENT_DERIVATION_UPWARD_WALK_STEPS: usize = 5_000;

const MAX_GC_EVALUATIONS_PER_TRANSACTION: usize = 16;

const MAX_GC_ORPHAN_DERIVATIONS_PER_PART: usize = 1024;

pub const MAX_GC_BATCH_SIZE: usize = 64;

const DELETE_DERIVATIONS_SQL: &str = "WITH RECURSIVE candidate AS MATERIALIZED ( \
         SELECT DISTINCT c.id FROM unnest($1::uuid[]) AS c(id)), \
     candidate_references AS MATERIALIZED ( \
         SELECT e.derivation, e.dependency FROM derivation_dependency e \
         JOIN candidate c ON c.id = e.dependency \
         UNION ALL \
         SELECT ro.derivation, po.derivation FROM candidate c \
         JOIN derivation_output po ON po.derivation = c.id \
         JOIN store_path_reference r ON r.referenced = po.hash \
         JOIN derivation_output ro ON ro.hash = r.referrer \
         WHERE ro.derivation <> po.derivation), \
     kept(derivation) AS ( \
         SELECT c.id FROM candidate c \
         WHERE EXISTS (SELECT 1 FROM build_job bj WHERE bj.derivation = c.id) \
            OR EXISTS (SELECT 1 FROM entry_point ep WHERE ep.derivation = c.id) \
         UNION \
         SELECT i.dependency FROM candidate_references i \
         WHERE NOT EXISTS (SELECT 1 FROM candidate o WHERE o.id = i.derivation) \
         UNION \
         SELECT i.dependency FROM kept k JOIN candidate_references i ON i.derivation = k.derivation) \
     DELETE FROM derivation d WHERE d.id = ANY($1::uuid[]) \
       AND NOT EXISTS (SELECT 1 FROM kept k WHERE k.derivation = d.id) \
     RETURNING d.id";

fn candidate_store_path_hashes_still_safe_to_delete_query() -> String {
    format!(
        "WITH not_a_derivation_file_or_input_source AS MATERIALIZED ( \
             SELECT u.h AS hash FROM unnest($1::text[]) AS u(h) \
             WHERE NOT EXISTS (SELECT 1 FROM derivation d WHERE d.hash = u.h) \
               AND NOT EXISTS (SELECT 1 FROM derivation_input_source s WHERE s.hash = u.h)) \
         SELECT candidate.hash FROM not_a_derivation_file_or_input_source candidate \
         WHERE NOT EXISTS ( \
             WITH RECURSIVE {above} \
             SELECT 1 FROM ( \
                 SELECT a.derivation, row_number() OVER () AS n FROM above a LIMIT {limit_plus_one}) a \
             WHERE a.n > {limit} OR EXISTS ( \
                 SELECT 1 FROM build_job bj WHERE bj.derivation = a.derivation \
                 UNION ALL SELECT 1 FROM entry_point ep WHERE ep.derivation = a.derivation \
                 UNION ALL SELECT 1 FROM derivation d \
                     WHERE d.id = a.derivation AND d.created_at >= $2 \
                 UNION ALL SELECT 1 FROM derivation_output o \
                     WHERE o.derivation = a.derivation AND o.created_at >= $2))",
        above = live_store_path_closure_cte_body(
            "above",
            "SELECT o.derivation FROM derivation_output o WHERE o.hash = candidate.hash",
            ClosureDirection::WantedBy,
        ),
        limit = MAX_DEPENDENT_DERIVATION_UPWARD_WALK_STEPS,
        limit_plus_one = MAX_DEPENDENT_DERIVATION_UPWARD_WALK_STEPS + 1,
    )
}

gradient_db::sql! {
    GC_DELETE_DERIVATIONS = DELETE_DERIVATIONS_SQL,
        params = [OrphanDerivationIds(64)],
        tier = Walk,
        budget = gradient_db::sql::Budget::walk().unfenced()
            .because("Garbage collection scans combine two materialized sets, candidates and the edges that point to them. \
                      The recursive step of the scan can use a hash join. A nested loop with an array filter in the \
                      generic plan took 80 seconds for 30,000 candidates. The hash join took 2-3 seconds.");
}

gradient_db::sql_fn! {
    CANDIDATE_STORE_PATH_HASHES_STILL_SAFE_TO_DELETE_QUERY = candidate_store_path_hashes_still_safe_to_delete_query,
        params = [CachedPathHashes(64), Now],
        tier = Sweep;

    SELECT_CACHED_PATH_IDS_WITHOUT_CACHE_SIGNATURE_BEFORE_CUTOFF = select_uncached_file_ids_sql,
        params = [CachedPathHashes(64), Now, Now],
        tier = Sweep;
}

fn select_uncached_file_ids_sql() -> String {
    format!(
        "SELECT cp.id FROM cached_path cp WHERE cp.hash = ANY($1::text[]) AND {}",
        gradient_db::maintenance::gc::cached_path_delete_condition("$2", "$3"),
    )
}

gradient_db::sql! {
    GC_DELETE_STALE_CLAIMS = "DELETE FROM cached_path_signature s USING cached_path cp \
             WHERE s.cached_path = cp.id AND cp.hash = ANY($1::text[]) \
               AND s.pinned_at IS NULL \
               AND coalesce(s.last_fetched_at, s.created_at) < $2",
        params = [CachedPathHashes(64), Now],
        tier = Sweep;

    SELECT_OBJECT_STORAGE_KEYS_WITHOUT_CACHED_PATH_OR_ACTIVE_BUILD_OR_DERIVATION_REFERENCES = r#"
    SELECT h.key AS key
    FROM unnest($1::text[]) AS h(key)
    WHERE NOT EXISTS (
        SELECT 1 FROM cached_path cp
        WHERE cp.nar_object_storage_key = h.key)
    AND NOT EXISTS (
        SELECT 1 FROM derivation_output dout
        JOIN derivation_build b ON b.derivation = dout.derivation
        WHERE dout.hash = split_part(h.key, '-', 1) AND b.status NOT IN ($2, $3, $4, $5))
    AND NOT EXISTS (
        SELECT 1 FROM derivation_input_source s
        JOIN derivation_build b ON b.derivation = s.derivation
        WHERE s.hash = split_part(h.key, '-', 1))
    AND NOT EXISTS (
        SELECT 1 FROM derivation d
        JOIN derivation_build b ON b.derivation = d.id
        WHERE d.hash = split_part(h.key, '-', 1))
"#,
        params = [CachedPathHashes(5000), Int(4), Int(5), Int(6), Int(9)],
        tier = Sweep;

    GC_CANDIDATE_ATTEMPTS = "SELECT b.derivation AS derivation, a.id AS attempt \
             FROM build_attempt a JOIN derivation_build b ON b.id = a.derivation_build \
             WHERE b.derivation = ANY($1)",
        params = [DerivationIds(64)],
        tier = Sweep;

    GC_SHARED_BUILDS_LOSING_AN_EVALUATION = "WITH named AS MATERIALIZED ( \
                 SELECT DISTINCT derivation FROM build_job WHERE evaluation = ANY($1::uuid[])) \
             SELECT derivation FROM named \
             UNION SELECT derivation FROM entry_point WHERE evaluation = ANY($1::uuid[]) \
             UNION SELECT e.dependency AS derivation FROM derivation_dependency e \
             JOIN named n ON n.derivation = e.derivation",
        params = [EvaluationIds(64)],
        tier = Sweep;
}

impl GcRequest {
    pub(crate) fn split_into_bounded_requests(self) -> Vec<GcRequest> {
        fn parts<T: Clone>(
            items: Vec<T>,
            size: usize,
            request: impl Fn(Vec<T>) -> GcRequest,
        ) -> Vec<GcRequest> {
            items
                .chunks(size)
                .map(|part| request(part.to_vec()))
                .collect()
        }

        match self {
            GcRequest::Derivations { candidates } => parts(
                candidates,
                MAX_GC_ORPHAN_DERIVATIONS_PER_PART,
                |candidates| GcRequest::Derivations { candidates },
            ),
            GcRequest::UnusedCacheClaims {
                hashes,
                unused_since,
                deletable_before,
                scanned_at,
            } => parts(hashes, MAX_GC_BATCH_SIZE, |hashes| {
                GcRequest::UnusedCacheClaims {
                    hashes,
                    unused_since,
                    deletable_before,
                    scanned_at,
                }
            }),
            GcRequest::RetireCachedPathsWithMissingNarFiles { ids } => {
                parts(ids, MAX_GC_BATCH_SIZE, |ids| {
                    GcRequest::RetireCachedPathsWithMissingNarFiles { ids }
                })
            }
            GcRequest::Evaluations { ids } => {
                parts(ids, MAX_GC_EVALUATIONS_PER_TRANSACTION, |ids| {
                    GcRequest::Evaluations { ids }
                })
            }
            GcRequest::OrphanObjects {
                object_storage_keys,
            } => parts(
                object_storage_keys,
                MAX_GC_BATCH_SIZE,
                |object_storage_keys| GcRequest::OrphanObjects {
                    object_storage_keys,
                },
            ),
        }
    }
}

pub(crate) async fn delete_removed_row_files(ctx: &DbContext, report: &GcReport) {
    for attempt in &report.attempt_logs {
        if let Err(e) = ctx.storage.log_storage.delete(*attempt).await {
            warn!(error = %e, %attempt, "GC: failed to remove orphan build log");
        }
    }
    for job in &report.deleted_exec_jobs {
        if let Err(e) = ctx
            .storage
            .nar_storage
            .delete_exec_outputs(job.into_inner())
            .await
        {
            warn!(error = %e, %job, "Evaluation GC failed to delete exec outputs");
        }
    }
    if let Err(e) = gradient_db::maintenance::gc::delete_unreferenced_commits(
        ctx,
        &report.deleted_evaluation_commit_ids,
    )
    .await
    {
        warn!(error = %e, "GC: failed to delete orphaned commits");
    }
}

pub(crate) async fn apply(ctx: &DbContext, req: GcRequest) -> Result<GcReport> {
    match req {
        GcRequest::Derivations { candidates } => delete_derivations(ctx, &candidates).await,
        GcRequest::UnusedCacheClaims {
            hashes,
            unused_since,
            deletable_before,
            scanned_at,
        } => delete_unused_claims(ctx, &hashes, unused_since, deletable_before, scanned_at).await,
        GcRequest::RetireCachedPathsWithMissingNarFiles { ids } => {
            retire_outputs_in_savepoint_and_report_unreferenced_object_storage_keys(
                ctx,
                StoreContentToRetire::OnlyTheseCachedPathIds(ids),
            )
            .await
        }
        GcRequest::Evaluations { ids } => delete_evaluations(ctx, &ids).await,
        GcRequest::OrphanObjects {
            object_storage_keys,
        } => {
            Ok(GcReport {
                unreferenced_orphan_object_storage_keys:
                    orphan_object_storage_keys_without_references(ctx, object_storage_keys).await?,
                ..Default::default()
            })
        }
    }
}

async fn orphan_object_storage_keys_without_references(
    ctx: &DbContext,
    object_storage_keys: Vec<String>,
) -> Result<Vec<String>> {
    if object_storage_keys.is_empty() {
        return Ok(Vec::new());
    }

    ctx.worker_db
        .query_all_raw(
            SELECT_OBJECT_STORAGE_KEYS_WITHOUT_CACHED_PATH_OR_ACTIVE_BUILD_OR_DERIVATION_REFERENCES
                .bind([
                    object_storage_keys.into(),
                    Value::Int(Some(BuildStatus::FailedPermanent as i32)),
                    Value::Int(Some(BuildStatus::Aborted as i32)),
                    Value::Int(Some(BuildStatus::DependencyFailed as i32)),
                    Value::Int(Some(BuildStatus::FailedTimeout as i32)),
                ]),
        )
        .await
        .context("GC: probe orphan object keys for references")?
        .iter()
        .map(|row| row.try_get::<String>("", "key").map_err(Into::into))
        .collect()
}

pub(crate) async fn delete_gc_removed_and_orphan_nar_objects(ctx: &DbContext, report: &GcReport) {
    let nar_storage = &ctx.storage.nar_storage;
    futures::stream::iter(
        report
            .unreferenced_cached_path_object_storage_keys
            .iter()
            .chain(&report.unreferenced_orphan_object_storage_keys),
    )
    .for_each_concurrent(MAX_CONCURRENT_NAR_OBJECT_DELETES, |key| async move {
        if let Err(e) = nar_storage.delete(key).await {
            warn!(%key, error = %e, "GC: failed to delete NAR object from storage");
        }
    })
    .await;
}

fn ids(derivations: &[DerivationId]) -> Value {
    derivations
        .iter()
        .map(|d| d.into_inner())
        .collect::<Vec<Uuid>>()
        .into()
}

async fn delete_derivations(ctx: &DbContext, candidates: &[DerivationId]) -> Result<GcReport> {
    let db = &ctx.worker_db;
    if candidates.is_empty() {
        return Ok(GcReport::default());
    }

    let attempts = pairs(db, GC_CANDIDATE_ATTEMPTS.bind([ids(candidates)]), "attempt")
        .await
        .context("GC: snapshot the candidates' build attempts")?;

    let output_hashes =
        gradient_db::graph::store_path_references::fetch_derivation_output_hashes(db, candidates)
            .await
            .context("GC: snapshot the candidates' output hashes")?;

    let deleted: HashSet<DerivationId> = db
        .query_all_raw(GC_DELETE_DERIVATIONS.bind([ids(candidates)]))
        .await
        .context("GC: delete the orphan derivations")?
        .iter()
        .filter_map(|r| r.try_get::<Uuid>("", "id").ok())
        .map(DerivationId::new)
        .collect();

    if deleted.is_empty() {
        return Ok(GcReport::default());
    }

    remove_unowned_output_paths(ctx, output_hashes)
        .await
        .context("GC: settle the paths left without an owner")?;
    info!(deleted = deleted.len(), "Orphan derivation GC done");

    let deleted_derivations: Vec<DerivationId> = deleted.iter().copied().collect();
    ctx.memory
        .derivation_dependencies
        .remove_deleted_derivations(&deleted_derivations);
    Ok(GcReport {
        attempt_logs: attempts
            .into_iter()
            .filter(|(derivation, _)| deleted.contains(derivation))
            .map(|(_, attempt)| BuildAttemptId::new(attempt))
            .collect(),
        deleted_derivations,
        ..Default::default()
    })
}

async fn remove_unowned_output_paths(ctx: &DbContext, mut hashes: Vec<String>) -> Result<()> {
    use gradient_db::graph::store_path_references as references;

    let txn = ctx
        .worker_db
        .as_transaction()
        .context("the GC must run inside the graph writer transaction")?;
    let released = references::delete_unowned_referrer_references(txn, &hashes).await?;
    let lock = gradient_db::graph::can_start::lock_seed_shared_builds(txn, &[]).await?;
    let seeded =
        gradient_db::graph::runtime_can_start::seed_runtime_deps(&lock, &[], &hashes).await?;
    gradient_db::status::emit_transition_effects(ctx, &seeded.build_status_transitions).await?;
    crate::nar::advance_shared_builds(ctx, txn, &seeded.complete, &[]).await?;
    if !seeded.incomplete.is_empty() {
        crate::nar::retract_shared_builds(ctx, txn, &seeded.incomplete).await?;
    }
    hashes.extend(released);
    hashes.sort_unstable();
    hashes.dedup();
    references::delete_unreferenced_closure_completeness(txn, &hashes).await?;

    Ok(())
}

async fn delete_unused_claims(
    ctx: &DbContext,
    hashes: &[String],
    unused_since: NaiveDateTime,
    deletable_before: NaiveDateTime,
    scanned_at: NaiveDateTime,
) -> Result<GcReport> {
    let db = &ctx.worker_db;
    let still_stale = recheck_path_hashes(ctx, hashes, scanned_at).await?;
    if still_stale.is_empty() {
        return Ok(GcReport::default());
    }

    let unused_since = Value::ChronoDateTime(Some(unused_since));
    let deletable_before = Value::ChronoDateTime(Some(deletable_before));
    let deleted_claim_row_count = db
        .execute_raw(
            GC_DELETE_STALE_CLAIMS.bind([still_stale.clone().into(), unused_since.clone()]),
        )
        .await
        .context("GC: delete the cache claims unused since the cutoff")?
        .rows_affected();

    let unclaimed: Vec<CachedPathId> = db
        .query_all_raw(
            SELECT_CACHED_PATH_IDS_WITHOUT_CACHE_SIGNATURE_BEFORE_CUTOFF.bind([
                still_stale.into(),
                unused_since,
                deletable_before,
            ]),
        )
        .await
        .context("GC: select the paths left without a cache claim")?
        .iter()
        .filter_map(|r| r.try_get::<Uuid>("", "id").ok())
        .map(CachedPathId::new)
        .collect();

    Ok(GcReport {
        deleted_claim_row_count,
        ..retire_outputs_in_savepoint_and_report_unreferenced_object_storage_keys(
            ctx,
            StoreContentToRetire::OnlyTheseCachedPathIds(unclaimed),
        )
        .await?
    })
}

async fn recheck_path_hashes(
    ctx: &DbContext,
    hashes: &[String],
    scanned_at: NaiveDateTime,
) -> Result<Vec<String>> {
    if hashes.is_empty() {
        return Ok(Vec::new());
    }

    Ok(ctx
        .worker_db
        .query_all_raw(
            CANDIDATE_STORE_PATH_HASHES_STILL_SAFE_TO_DELETE_QUERY.bind([
                hashes.to_vec().into(),
                Value::ChronoDateTime(Some(scanned_at)),
            ]),
        )
        .await
        .context("GC: re-check what became live since the scan")?
        .iter()
        .filter_map(|r| r.try_get::<String>("", "hash").ok())
        .collect())
}

async fn retire_outputs_in_savepoint_and_report_unreferenced_object_storage_keys(
    ctx: &DbContext,
    content: StoreContentToRetire,
) -> Result<GcReport> {
    let db = &ctx.worker_db;
    let nothing = match &content {
        StoreContentToRetire::StoreHashesWithGraphOutput(hashes) => hashes.is_empty(),
        StoreContentToRetire::OnlyTheseCachedPathIds(ids) => ids.is_empty(),
    };
    if nothing {
        return Ok(GcReport::default());
    }

    // `retire_outputs` must still hold its opening locks when its DELETE is executing.
    // Inside the graph writer its transaction is a savepoint.
    // Postgres is keeping a subtransaction's locks until the outer commit.
    // The release below can therefore never drop one early.
    let savepoint = db.begin().await.context("GC: open the retire savepoint")?;
    let retired = retire_outputs(&savepoint, &content)
        .await
        .context("GC: retire the stale paths")?;
    savepoint
        .commit()
        .await
        .context("GC: release the retire savepoint")?;
    gradient_db::status::emit_transition_effects(ctx, &retired.transitions).await?;

    Ok(GcReport {
        unreferenced_cached_path_object_storage_keys: retired
            .unreferenced_cached_path_object_storage_keys,
        ..Default::default()
    })
}

async fn delete_evaluations(ctx: &DbContext, chosen: &[EvaluationId]) -> Result<GcReport> {
    let db = &ctx.worker_db;
    if chosen.is_empty() {
        return Ok(GcReport::default());
    }
    let (evaluations, commit_ids): (Vec<EvaluationId>, Vec<CommitId>) = still_finished(db, chosen)
        .await
        .context("GC: recheck the status of the evaluations to delete")?
        .into_iter()
        .unzip();
    let evaluations = &evaluations;
    if evaluations.is_empty() {
        return Ok(GcReport::default());
    }

    let raw: Vec<Uuid> = evaluations.iter().map(|e| e.into_inner()).collect();
    let lost: Vec<DerivationId> = db
        .query_all_raw(GC_SHARED_BUILDS_LOSING_AN_EVALUATION.bind([raw.into()]))
        .await
        .context("GC: collect the derivations of the evaluations to delete")?
        .iter()
        .filter_map(|r| r.try_get::<Uuid>("", "derivation").ok())
        .map(DerivationId::new)
        .collect();
    let deleted_exec_jobs = gradient_db::exec_jobs::outputs::jobs_of_evaluations(db, evaluations)
        .await
        .context("GC: collect the exec jobs of the evaluations to delete")?;

    EEvaluation::delete_many()
        .filter(CEvaluation::Id.is_in(evaluations.to_vec()))
        .exec(db)
        .await
        .context("GC: delete the evaluations")?;

    let (adopted, changes) = gradient_db::maintenance::gc::settle_after_delete(ctx, &lost)
        .await
        .context("GC: settle the queue after deleting evaluations")?;
    gradient_db::status::emit_transition_effects(ctx, &changes).await?;

    info!(
        deleted = evaluations.len(),
        adopted, "Per-task evaluation GC done"
    );

    Ok(GcReport {
        deleted_evaluations: evaluations.to_vec(),
        deleted_exec_jobs,
        deleted_evaluation_commit_ids: commit_ids,
        ..Default::default()
    })
}

async fn still_finished<C: ConnectionTrait>(
    db: &C,
    chosen: &[EvaluationId],
) -> Result<Vec<(EvaluationId, CommitId)>, sea_orm::DbErr> {
    use gradient_entity::evaluation::EvaluationStatus;
    use sea_orm::QuerySelect;

    let terminal: Vec<i32> = EvaluationStatus::TERMINAL.map(i32::from).to_vec();
    EEvaluation::find()
        .select_only()
        .column(CEvaluation::Id)
        .column(CEvaluation::Commit)
        .filter(CEvaluation::Id.is_in(chosen.to_vec()))
        .filter(CEvaluation::Status.is_in(terminal))
        .into_tuple()
        .all(db)
        .await
}

async fn pairs<C: ConnectionTrait>(
    db: &C,
    stmt: sea_orm::Statement,
    value_column: &str,
) -> Result<Vec<(DerivationId, Uuid)>, sea_orm::DbErr> {
    Ok(db
        .query_all_raw(stmt)
        .await?
        .iter()
        .filter_map(|r| {
            Some((
                DerivationId::new(r.try_get::<Uuid>("", "derivation").ok()?),
                r.try_get::<Uuid>("", value_column).ok()?,
            ))
        })
        .collect())
}
