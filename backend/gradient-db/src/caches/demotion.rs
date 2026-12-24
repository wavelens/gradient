/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build::BuildStatus;
use gradient_entity::cached_path::Model as MCachedPath;
use gradient_types::ids::{CachedPathId, DerivationBuildId, DerivationId};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};

pub use crate::graph::runtime_can_start::StoreContentToRetire;

#[derive(Debug)]
pub struct MissingInputDiagnosis {
    pub content_variant: CachedPathId,
    pub nar_object_storage_key: String,
    pub outputs_total: usize,
    pub producer_build_statuses: Vec<gradient_entity::build::BuildStatus>,
}

pub async fn diagnose_missing_input<C: ConnectionTrait>(
    db: &C,
    content_variant: &MCachedPath,
) -> Result<MissingInputDiagnosis, sea_orm::DbErr> {
    use gradient_entity::derivation_build::{Column as CDB, Entity as EDB};
    use gradient_entity::derivation_output::{Column as CDO, Entity as EDO};

    let outputs = EDO::find()
        .filter(CDO::Hash.eq(&content_variant.hash))
        .all(db)
        .await?;
    let producer_drvs: Vec<DerivationId> = outputs.iter().map(|o| o.derivation).collect();

    let producer_build_statuses = if producer_drvs.is_empty() {
        Vec::new()
    } else {
        EDB::find()
            .filter(CDB::Derivation.is_in(producer_drvs))
            .all(db)
            .await?
            .into_iter()
            .map(|b| b.status)
            .collect()
    };

    Ok(MissingInputDiagnosis {
        content_variant: content_variant.id,
        nar_object_storage_key: content_variant.nar_object_storage_key.clone(),
        outputs_total: outputs.len(),
        producer_build_statuses,
    })
}

fn demoted_output(
    o: gradient_entity::derivation_output::Model,
) -> gradient_entity::derivation_output::ActiveModel {
    use sea_orm::{ActiveValue::Set, IntoActiveModel};

    let mut active = o.into_active_model();
    active.external_url = Set(None);
    active.verified_by_upstream = Set(None);
    active.nar_hash = Set(None);
    active.file_hash = Set(None);
    active.file_size = Set(None);
    active.references = Set(None);
    active.deriver = Set(None);
    active
}

/// `ObjectMissing` demotes a reported path only after a storage probe found the object gone.
/// `Always` is for an invalidation, which wants the object gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemoteWhen {
    ObjectMissing,
    Always,
}

fn probe_before_demoting(when: DemoteWhen, has_producer: bool) -> bool {
    when == DemoteWhen::ObjectMissing || !has_producer
}

crate::sql! {
    CLEAR_CACHE_AVAILABLE_TRUST = "UPDATE derivation_build SET cache_available = false \
             WHERE derivation = ANY($1) AND cache_available",
        params = [DerivationIds(64)];
}

pub const OBJECT_EXISTS_RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub async fn object_exists_in_storage_or_error(
    ctx: &crate::DbContext,
    content_variant: &MCachedPath,
) -> bool {
    let probe = ctx
        .storage
        .nar_storage
        .exists(&content_variant.nar_object_storage_key);
    match tokio::time::timeout(OBJECT_EXISTS_RESPONSE_TIMEOUT, probe).await {
        Ok(found) => found.unwrap_or(true),
        Err(_) => true,
    }
}

/// Acquire the [`crate::graph::runtime_can_start::lock_cached_paths`] first. Clear `cache_available` under that lock before a concurrent retire can read that value. All writers follow the class order `cached_path`, then `derivation`, then `derivation_build`. A concurrent retire can deadlock with this path on any other order.
#[derive(Debug, Default)]
pub struct DemotedDerivationsAndUnreferencedObjectKeys {
    pub producers: Vec<DerivationId>,
    pub unreferenced_cached_path_object_storage_keys: Vec<String>,
}

pub async fn find_cached_path_for_store_hash_with_cache_signature<C: ConnectionTrait>(
    db: &C,
    cache: gradient_types::CacheId,
    hash: &str,
) -> Result<Option<gradient_entity::cached_path::Model>, sea_orm::DbErr> {
    use gradient_entity::cached_path::{Column as CCP, Entity as ECP};
    use gradient_entity::cached_path_signature::{Column as CSig, Entity as ESig};
    use sea_orm::QuerySelect;
    use sea_orm::sea_query::Query;

    ECP::find()
        .filter(CCP::Hash.eq(hash))
        .filter(
            CCP::Id.in_subquery(
                Query::select()
                    .column(CSig::CachedPath)
                    .from(ESig)
                    .and_where(CSig::Cache.eq(cache))
                    .to_owned(),
            ),
        )
        .limit(1)
        .one(db)
        .await
}

pub async fn demote_cached_output(
    ctx: &crate::DbContext,
    content: &StoreContentToRetire,
    when: DemoteWhen,
    object_present: bool,
) -> Result<DemotedDerivationsAndUnreferencedObjectKeys, sea_orm::DbErr> {
    use gradient_entity::derivation_output::{Column as CDO, Entity as EDO};
    use sea_orm::{ActiveModelTrait, TransactionTrait};

    let db = &ctx.worker_db;
    let hashes = content.store_hashes_of_touched_cached_paths(db).await?;
    let graph_hashes = content
        .store_hashes_without_cached_path_after_retire(db)
        .await?;
    let outputs = EDO::find()
        .filter(CDO::Hash.is_in(hashes.iter().cloned()))
        .all(db)
        .await?;
    let has_producer = !outputs.is_empty();

    // Nothing is deleted on uncertainty. A present object stays, a probe error keeps it and a
    // producerless input has nothing to rebuild it.
    if hashes.is_empty() || probe_before_demoting(when, has_producer) && object_present {
        return Ok(DemotedDerivationsAndUnreferencedObjectKeys::default());
    }

    let demoted: Vec<_> = outputs
        .into_iter()
        .filter(|o| {
            o.hash
                .as_ref()
                .is_some_and(|hash| graph_hashes.contains(hash))
        })
        .collect();
    let producers: Vec<DerivationId> = demoted.iter().map(|o| o.derivation).collect();

    let txn = db.begin().await?;
    clear_producer_cache_available(&txn, &hashes, &graph_hashes, &producers).await?;
    let retire = crate::graph::runtime_can_start::read_output_completeness(&txn, content).await?;
    for o in demoted {
        demoted_output(o).update(&txn).await?;
    }
    crate::caches::upstream_narinfo::forget_upstream_narinfo_answers_for_store_hashes(
        &txn,
        &graph_hashes,
    )
    .await?;
    let mut retired = retire_outputs_and_unqueue_producers(&txn, retire, &producers).await?;
    txn.commit().await?;

    let settled = crate::graph::can_start::update_and_settle_need(db, &producers).await?;
    retired.transitions.extend(settled.changes);
    crate::status::emit_transition_effects(ctx, &retired.transitions).await?;

    Ok(DemotedDerivationsAndUnreferencedObjectKeys {
        producers,
        unreferenced_cached_path_object_storage_keys: retired
            .unreferenced_cached_path_object_storage_keys,
    })
}

async fn clear_producer_cache_available(
    txn: &sea_orm::DatabaseTransaction,
    hashes: &[String],
    graph_hashes: &[String],
    producers: &[DerivationId],
) -> Result<(), sea_orm::DbErr> {
    crate::graph::runtime_can_start::lock_cached_paths(txn, hashes).await?;
    crate::graph::walk_completeness::clear_inputs_recorded_for_store_path_hashes(txn, graph_hashes)
        .await?;
    let _shared_builds = crate::graph::can_start::lock_shared_builds(txn, producers).await?;
    if !producers.is_empty() {
        let ids: Vec<uuid::Uuid> = producers.iter().map(|d| d.into_inner()).collect();
        txn.execute_raw(CLEAR_CACHE_AVAILABLE_TRUST.bind([ids.into()]))
            .await?;
    }

    Ok(())
}

async fn retire_outputs_and_unqueue_producers(
    txn: &sea_orm::DatabaseTransaction,
    retire: Option<crate::graph::runtime_can_start::RetireOutputs>,
    producers: &[DerivationId],
) -> Result<crate::graph::runtime_can_start::Retired, sea_orm::DbErr> {
    let mut retired = match retire {
        Some(retire) => retire.retire_outputs(txn).await?,
        None => crate::graph::runtime_can_start::Retired::default(),
    };
    retired
        .transitions
        .extend(crate::graph::needed_outputs::forget_unneeded_outputs(txn, producers).await?);
    retired
        .transitions
        .extend(crate::graph::can_start::unpromote_ungated(txn, producers).await?);

    Ok(retired)
}

crate::sql! {
    UPSTREAM_VERIFIED_OUTPUTS = "SELECT DISTINCT o.hash, o.derivation, \
             EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = o.hash) AS stored \
         FROM derivation_output o \
         WHERE o.verified_by_upstream = $1 AND o.external_url IS NOT NULL AND o.hash IS NOT NULL",
        params = [NewUuid];

    UPSTREAM_VERIFIED_OUTPUTS_BY_STORE_HASH = "SELECT DISTINCT o.hash, o.derivation, \
             EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = o.hash) AS stored \
         FROM derivation_output o \
         WHERE o.verified_by_upstream = $1 AND o.external_url IS NOT NULL \
           AND o.hash = ANY($2::text[])",
        params = [NewUuid, CachedPathHashes(64)];

    UPSTREAM_DERIVATION_OUTPUT_STORE_HASHES_SQL = "SELECT o.hash FROM derivation_output o \
         WHERE o.verified_by_upstream = $1 AND o.external_url IS NOT NULL AND o.hash IS NOT NULL \
         LIMIT $2",
        params = [NewUuid, Int(1_000)];

    END_UPSTREAM_HOLD_SQL = "UPDATE derivation_output SET external_url = NULL, verified_by_upstream = NULL \
         WHERE verified_by_upstream = $1 AND hash = ANY($2::text[])",
        params = [NewUuid, CachedPathHashes(64)];
}

struct UpstreamOutput {
    hash: String,
    derivation: DerivationId,
    stored: bool,
}

pub async fn end_cache_hold(
    txn: &sea_orm::DatabaseTransaction,
    upstream: gradient_types::CacheUpstreamId,
    store_hashes: Option<&[String]>,
) -> Result<Vec<crate::status::TransitionChange>, sea_orm::DbErr> {
    let statement = match store_hashes {
        Some(hashes) => UPSTREAM_VERIFIED_OUTPUTS_BY_STORE_HASH
            .bind([upstream.into_inner().into(), hashes.to_vec().into()]),
        None => UPSTREAM_VERIFIED_OUTPUTS.bind([upstream.into_inner().into()]),
    };
    let held = txn
        .query_all_raw(statement)
        .await?
        .iter()
        .map(|row| {
            Ok(UpstreamOutput {
                hash: row.try_get("", "hash")?,
                derivation: row.try_get("", "derivation")?,
                stored: row.try_get("", "stored")?,
            })
        })
        .collect::<Result<Vec<_>, sea_orm::DbErr>>()?;

    match store_hashes {
        Some(hashes) => {
            crate::caches::upstream_narinfo::forget_narinfo_answers_for_upstream_and_store_hashes(
                txn, upstream, hashes,
            )
            .await?
        }
        None => {
            crate::caches::upstream_narinfo::forget_upstream_narinfo_answers(txn, upstream).await?
        }
    }
    if held.is_empty() {
        return Ok(Vec::new());
    }

    let mut hashes: Vec<String> = held.iter().map(|o| o.hash.clone()).collect();
    hashes.sort_unstable();
    hashes.dedup();
    let mut graph_hashes: Vec<String> = held
        .iter()
        .filter(|o| !o.stored)
        .map(|o| o.hash.clone())
        .collect();
    graph_hashes.sort_unstable();
    graph_hashes.dedup();
    let mut producers: Vec<DerivationId> = held.iter().map(|o| o.derivation).collect();
    producers.sort_unstable();
    producers.dedup();

    clear_producer_cache_available(txn, &hashes, &graph_hashes, &producers).await?;
    let retire = crate::graph::runtime_can_start::read_output_completeness_without_cached_paths(
        txn,
        &graph_hashes,
    )
    .await?;
    txn.execute_raw(END_UPSTREAM_HOLD_SQL.bind([upstream.into_inner().into(), hashes.into()]))
        .await?;
    let mut transitions = retire_outputs_and_unqueue_producers(txn, Some(retire), &producers)
        .await?
        .transitions;
    transitions.extend(
        crate::graph::can_start::update_and_settle_need(txn, &producers)
            .await?
            .changes,
    );

    Ok(transitions)
}

const UPSTREAM_HOLD_WRITE_ATTEMPTS: u32 = 3;
const UPSTREAM_HOLD_WRITE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(200);

pub(crate) async fn begin_upstream_hold_transaction(
    ctx: &crate::DbContext,
) -> Result<sea_orm::DatabaseTransaction, sea_orm::DbErr> {
    use sea_orm::{ConnectionTrait as _, TransactionTrait};

    let txn = ctx.worker_db.begin().await?;
    txn.execute_unprepared("SET LOCAL lock_timeout = '5s'; SET LOCAL statement_timeout = '15s'")
        .await?;

    Ok(txn)
}

pub(crate) async fn retry_upstream_hold_write_after_lock_conflict<T, F, Fut>(
    write: F,
) -> Result<T, sea_orm::DbErr>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T, sea_orm::DbErr>>,
{
    let mut attempt = 1;
    loop {
        match write().await {
            Err(error)
                if attempt < UPSTREAM_HOLD_WRITE_ATTEMPTS
                    && crate::error::is_lock_conflict(&error) =>
            {
                tracing::debug!(%error, attempt, "retry the write of never-copy upstream outputs");
                tokio::time::sleep(UPSTREAM_HOLD_WRITE_RETRY_DELAY * attempt).await;
                attempt += 1;
            }
            outcome => return outcome,
        }
    }
}

pub async fn end_upstream_hold(
    ctx: &crate::DbContext,
    upstream: gradient_types::CacheUpstreamId,
    store_hashes: Option<&[String]>,
) -> Result<(), sea_orm::DbErr> {
    let transitions = retry_upstream_hold_write_after_lock_conflict(|| async {
        let txn = begin_upstream_hold_transaction(ctx).await?;
        let transitions = end_cache_hold(&txn, upstream, store_hashes).await?;
        txn.commit().await?;
        Ok(transitions)
    })
    .await?;
    crate::status::emit_transition_effects(ctx, &transitions).await
}

pub const MAX_HELD_STORE_PATH_HASHES_RELEASED_PER_TRANSACTION: i64 = 1_000;

pub async fn end_all_upstream_holds(
    ctx: &crate::DbContext,
    upstream: gradient_types::CacheUpstreamId,
) -> Result<(), sea_orm::DbErr> {
    loop {
        let mut hashes: Vec<String> = ctx
            .worker_db
            .query_all_raw(UPSTREAM_DERIVATION_OUTPUT_STORE_HASHES_SQL.bind([
                upstream.into_inner().into(),
                MAX_HELD_STORE_PATH_HASHES_RELEASED_PER_TRANSACTION.into(),
            ]))
            .await?
            .iter()
            .map(|row| row.try_get("", "hash"))
            .collect::<Result<_, _>>()?;
        if hashes.is_empty() {
            return Ok(());
        }
        hashes.sort_unstable();
        hashes.dedup();
        end_upstream_hold(ctx, upstream, Some(&hashes)).await?;
    }
}

crate::sql! {
    LOCK_CACHE_UPLOADED_FILES = "SELECT 1 FROM cached_path cp \
         WHERE cp.storage_limit_user IS NOT NULL \
           AND cp.id IN (SELECT held.cached_path FROM cached_path_signature held WHERE held.cache = $1) \
         ORDER BY cp.hash, cp.id FOR NO KEY UPDATE",
        params = [CacheId],
        tier = Sweep;
}

pub async fn delete_cache_releasing_upstream_holds(
    ctx: &crate::DbContext,
    cache: gradient_entity::cache::Model,
) -> Result<(), sea_orm::DbErr> {
    use crate::caches::upstream;
    use sea_orm::TransactionTrait;

    let upstreams: Vec<_> = upstream::of_cache(&ctx.worker_db, cache.id)
        .await?
        .into_iter()
        .filter(|row| upstream::row_change_ends_holds(row, None, false))
        .collect();
    for row in &upstreams {
        end_all_upstream_holds(ctx, row.id).await?;
    }

    let txn = ctx.worker_db.begin().await?;
    txn.execute_raw(LOCK_CACHE_UPLOADED_FILES.bind([cache.id.into()]))
        .await?;
    let mut transitions = Vec::new();
    for row in &upstreams {
        transitions.extend(end_cache_hold(&txn, row.id, None).await?);
    }
    crate::rows::delete::<gradient_entity::cache::Entity, _>(&txn, cache).await?;
    txn.commit().await?;
    crate::status::emit_transition_effects(ctx, &transitions).await
}

/// The parents keep their cached outputs. Their next walk names the orphan producer below
/// them again.
pub async fn clear_inputs_recorded_of_parents(
    ctx: &crate::DbContext,
    missing_hash: &str,
) -> Result<Vec<DerivationId>, sea_orm::DbErr> {
    let parents = parents_of_hash(&ctx.worker_db, missing_hash).await?;
    let changes =
        crate::graph::can_start::clear_inputs_recorded_of_derivations(ctx, &parents).await?;
    crate::status::emit_transition_effects(ctx, &changes).await?;

    Ok(parents)
}

pub(crate) fn unbacked_trusted_outputs_select() -> String {
    format!(
        r#"
    SELECT DISTINCT o.hash
    FROM derivation_output o
    JOIN derivation_build db ON db.derivation = o.derivation
    WHERE db.status IN ({terminal_success})
      AND o.name <> ALL(db.unneeded_outputs)
      AND {unavailable}
"#,
        terminal_success = crate::sql::status::build_in(&BuildStatus::TERMINAL_SUCCESS),
        unavailable =
            crate::graph::predicates::sql_condition_for_output_without_cache_or_upstream_hold("o"),
    )
}

pub async fn find_needed_output_paths_missing_from_store<C: ConnectionTrait>(
    db: &C,
    derivation_build: DerivationBuildId,
) -> Result<Vec<String>, sea_orm::DbErr> {
    Ok(
        crate::status::find_needed_output_paths_missing_from_store_by_build(
            db,
            &[derivation_build],
        )
        .await?
        .remove(&derivation_build)
        .unwrap_or_default(),
    )
}

pub const MAX_OUTPUT_STORE_PATH_HASHES_DEMOTED_PER_CONSISTENCY_PASS: u64 = 64;

pub const MAX_PUBLISHED_PARENT_BUILDS_PER_SIGNING_PASS: usize = 500;

pub const DEMOTION_MIN_TIME_SINCE_LAST_SUCCESSFUL_BUILD: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);

fn successful_build_attempt_outcome_numbers_sql_list() -> String {
    use gradient_entity::build_attempt::AttemptOutcome;

    format!(
        "{}, {}",
        i32::from(AttemptOutcome::Built),
        i32::from(AttemptOutcome::Substituted)
    )
}

/// The stored outputs of a finished build and the outputs it needs make up the query result. Their
/// reference closure can include the outputs themselves and store paths with no stored copy and no
/// pending build. That closure can also contain paths that no build produced, such as source paths
/// and upstream paths. A rebuild can upload such a path from the worker store again. A failed
/// worker prefetch can point at it. A single recursive walk can cover all starting closures and
/// expand each shared path once. A second walk can follow reference edges back to the starting
/// outputs, but only for paths with no stored copy and no pending build.
///
/// Outputs from an active never-copy upstream count as stored during a hold. Those references
/// belong to the upstream. Traversal can stop at such outputs and treat them as leaves. Calls to
/// `end_cache_hold` end a hold and reset the build at once. The sweep can skip demotion for that
/// build.
///
/// A store path with several stored copies counts as incomplete in two cases. Every copy points
/// directly to a missing path, or all copies share a reference to an incomplete path. One bad upload
/// can't delete the other copies.
fn store_path_hashes_of_needed_outputs_without_stored_copy_oldest_first_limit_sql() -> String {
    use gradient_entity::evaluation::EvaluationStatus;

    format!(
        r#"
    WITH RECURSIVE derivation_outputs_still_needed AS (
    SELECT o.derivation, o.name, o.hash
    FROM entry_point ep
    JOIN evaluation ev ON ev.id = ep.evaluation AND ev.status NOT IN ({terminal_evaluation})
    JOIN derivation_output o ON o.derivation = ep.derivation
    WHERE NOT EXISTS (SELECT 1 FROM build_job bj
                      WHERE bj.evaluation = ep.evaluation
                        AND bj.derivation = ep.derivation AND bj.aborted)
    UNION
    SELECT o.derivation, o.name, o.hash
    FROM derivation_build p
    JOIN derivation pw ON pw.id = p.derivation
    JOIN derivation_dependency e ON e.derivation = p.derivation
    JOIN derivation_output o ON o.derivation = e.dependency
     AND (e.dependency_outputs IS NULL OR o.name = ANY(e.dependency_outputs))
    WHERE p.wanted AND {open} AND ({builder}) AND {live}
    ),
    closure_start_needed_output_hashes_with_oldest_build_time AS MATERIALIZED (
    SELECT needed.hash, min(db.updated_at) AS oldest_completed_build_updated_at
    FROM derivation_outputs_still_needed needed
    JOIN derivation_build db ON db.derivation = needed.derivation
    WHERE db.status IN ({terminal_success})
      AND needed.hash IS NOT NULL
      AND needed.name <> ALL(db.unneeded_outputs)
      AND NOT EXISTS (SELECT 1 FROM build_attempt a
                      WHERE a.derivation_build = db.id AND a.outcome IN ({successful})
                      GROUP BY a.derivation_build
                      HAVING count(*) > 1
                         AND max(COALESCE(a.build_finished_at, a.created_at))
                             > (now() AT TIME ZONE 'UTC') - interval '{window_seconds} seconds')
    GROUP BY needed.hash
    ),
    all_reachable_store_paths(hash) AS (
        SELECT hash FROM closure_start_needed_output_hashes_with_oldest_build_time
        UNION
        SELECT {token_hash}
        FROM (SELECT unnest(string_to_array(stored_copy."references", ' ')) AS token
              FROM all_reachable_store_paths reached
              JOIN cached_path stored_copy ON stored_copy.hash = reached.hash) r
        WHERE r.token <> ''
    ),
    store_path_hashes_without_stored_copy_or_pending_build AS MATERIALIZED (
        SELECT reached.hash FROM all_reachable_store_paths reached
        WHERE NOT EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = reached.hash)
          AND NOT EXISTS (SELECT 1 FROM derivation_output held
                          WHERE held.hash = reached.hash AND NOT {without_cache_or_hold})
          AND NOT EXISTS (SELECT 1 FROM derivation_output producer_output
                          JOIN derivation_build producer ON producer.derivation = producer_output.derivation
                          WHERE producer_output.hash = reached.hash AND {pending})
    ),
    reached_copy_references AS MATERIALIZED (
        SELECT DISTINCT r.copy, r.referencing_hash, {token_hash} AS referenced_hash
        FROM (SELECT stored_copy.id AS copy, stored_copy.hash AS referencing_hash,
                     unnest(string_to_array(stored_copy."references", ' ')) AS token
              FROM all_reachable_store_paths reached
              JOIN cached_path stored_copy ON stored_copy.hash = reached.hash
              WHERE EXISTS (SELECT 1 FROM store_path_hashes_without_stored_copy_or_pending_build)) r
        WHERE r.token <> ''
    ),
    references_of_every_copy AS MATERIALIZED (
        SELECT r.referencing_hash, r.referenced_hash
        FROM reached_copy_references r
        GROUP BY r.referencing_hash, r.referenced_hash
        HAVING count(*) = (SELECT count(*) FROM cached_path cp WHERE cp.hash = r.referencing_hash)
    ),
    store_path_hashes_referencing_missing_paths(hash) AS (
        SELECT hash FROM store_path_hashes_without_stored_copy_or_pending_build
        UNION
        SELECT r.referencing_hash
        FROM reached_copy_references r
        JOIN store_path_hashes_without_stored_copy_or_pending_build missing ON missing.hash = r.referenced_hash
        GROUP BY r.referencing_hash
        HAVING count(DISTINCT r.copy) = (SELECT count(*) FROM cached_path cp WHERE cp.hash = r.referencing_hash)
        UNION
        SELECT edge.referencing_hash
        FROM store_path_hashes_referencing_missing_paths referenced
        JOIN references_of_every_copy edge ON edge.referenced_hash = referenced.hash
    )
    SELECT start.hash
    FROM closure_start_needed_output_hashes_with_oldest_build_time start
    JOIN store_path_hashes_referencing_missing_paths USING (hash)
    ORDER BY start.oldest_completed_build_updated_at, start.hash
    LIMIT $1
"#,
        terminal_success = crate::sql::status::build_in(&BuildStatus::TERMINAL_SUCCESS),
        successful = successful_build_attempt_outcome_numbers_sql_list(),
        window_seconds = DEMOTION_MIN_TIME_SINCE_LAST_SUCCESSFUL_BUILD.as_secs(),
        terminal_evaluation = crate::sql::status::eval_in(&EvaluationStatus::TERMINAL),
        token_hash =
            crate::store_path_content_variant_trust::STORE_PATH_HASH_FROM_REFERENCE_TOKEN_SQL_EXPRESSION,
        pending = crate::graph::predicates::blocks_evaluation_predicate("producer"),
        without_cache_or_hold =
            crate::graph::predicates::sql_condition_for_output_without_cache_or_upstream_hold("held"),
        open = crate::graph::predicates::open_predicate("p"),
        builder = crate::graph::predicates::builder_predicate("p", "pw"),
        live = crate::graph::predicates::derivation_build_has_build_job_not_aborted_and_evaluation_not_finished_sql_predicate("p"),
    )
}

crate::sql_fn! {
    STORE_PATH_HASHES_OF_NEEDED_OUTPUTS_WITHOUT_STORED_COPY_OLDEST_FIRST_LIMIT =
        store_path_hashes_of_needed_outputs_without_stored_copy_oldest_first_limit_sql,
        params = [Int(64)],
        tier = Sweep;
}

fn completed_derivation_builds_with_more_than_one_successful_attempt_and_last_successful_attempt_worker_id_for_output_store_path_hashes_sql()
-> String {
    format!(
        r#"
    SELECT DISTINCT db.id AS derivation_build, o.hash,
           (SELECT dj.worker_id FROM build_attempt a
            LEFT JOIN dispatched_job dj ON dj.id = a.dispatched_job
            WHERE a.derivation_build = db.id AND a.outcome IN ({successful})
            ORDER BY COALESCE(a.build_finished_at, a.created_at) DESC
            LIMIT 1) AS worker_id
    FROM derivation_output o
    JOIN derivation_build db ON db.derivation = o.derivation
    WHERE o.hash = ANY($1::text[])
      AND db.status IN ({terminal_success})
      AND (SELECT count(*) FROM build_attempt a
           WHERE a.derivation_build = db.id AND a.outcome IN ({successful})) > 1
"#,
        successful = successful_build_attempt_outcome_numbers_sql_list(),
        terminal_success = crate::sql::status::build_in(&BuildStatus::TERMINAL_SUCCESS),
    )
}

crate::sql_fn! {
    COMPLETED_DERIVATION_BUILDS_WITH_MORE_THAN_ONE_SUCCESSFUL_ATTEMPT_AND_LAST_SUCCESSFUL_ATTEMPT_WORKER_ID_FOR_OUTPUT_STORE_PATH_HASHES =
        completed_derivation_builds_with_more_than_one_successful_attempt_and_last_successful_attempt_worker_id_for_output_store_path_hashes_sql,
        params = [CachedPathHashes(64)],
        tier = Sweep;
}

pub async fn demote_completed_builds_missing_needed_stored_output_copies(
    ctx: &crate::DbContext,
    bound: u64,
) -> Result<Vec<DerivationId>, sea_orm::DbErr> {
    let hashes: Vec<String> = ctx
        .worker_db
        .query_all_raw(
            STORE_PATH_HASHES_OF_NEEDED_OUTPUTS_WITHOUT_STORED_COPY_OLDEST_FIRST_LIMIT
                .bind([(bound as i64).into()]),
        )
        .await?
        .iter()
        .filter_map(|r| r.try_get::<String>("", "hash").ok())
        .collect();
    if hashes.is_empty() {
        return Ok(Vec::new());
    }

    let completed_build_rows_with_multiple_successful_attempts_to_demote_again = ctx
        .worker_db
        .query_all_raw(
            COMPLETED_DERIVATION_BUILDS_WITH_MORE_THAN_ONE_SUCCESSFUL_ATTEMPT_AND_LAST_SUCCESSFUL_ATTEMPT_WORKER_ID_FOR_OUTPUT_STORE_PATH_HASHES
                .bind([hashes.clone().into()]),
        )
        .await?;
    let producers = demote_cached_output(
        ctx,
        &StoreContentToRetire::StoreHashesWithGraphOutput(hashes),
        DemoteWhen::Always,
        false,
    )
    .await?
    .producers;

    for row in completed_build_rows_with_multiple_successful_attempts_to_demote_again {
        let derivation_build = row.try_get::<uuid::Uuid>("", "derivation_build").ok();
        let store_path_hash = row.try_get::<String>("", "hash").ok();
        let last_successful_attempt_worker_id = row
            .try_get::<Option<String>>("", "worker_id")
            .ok()
            .flatten();
        tracing::warn!(
            ?derivation_build,
            ?store_path_hash,
            ?last_successful_attempt_worker_id,
            "The periodic integrity check resubmitted a completed build for a second time. The build ran again, but the output never reached the store. Check the worker from the last successful attempt."
        );
    }

    Ok(producers)
}

crate::sql! {
    OUTPUT_PARENTS_SELECT = "SELECT DISTINCT ro.derivation AS parent \
     FROM store_path_reference r JOIN derivation_output ro ON ro.hash = r.referrer \
     WHERE r.referenced = $1 \
       AND ro.derivation NOT IN (SELECT p.derivation FROM derivation_output p WHERE p.hash = $1)",
        params = [CachedPathHash];
}

async fn parents_of_hash<C: ConnectionTrait>(
    db: &C,
    hash: &str,
) -> Result<Vec<DerivationId>, sea_orm::DbErr> {
    use sea_orm::FromQueryResult;

    #[derive(sea_orm::FromQueryResult)]
    struct ParentRow {
        parent: uuid::Uuid,
    }

    Ok(
        ParentRow::find_by_statement(OUTPUT_PARENTS_SELECT.bind([hash.into()]))
            .all(db)
            .await?
            .into_iter()
            .map(|r| DerivationId::new(r.parent))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::{mock_db, statements};

    fn present_nar(hash: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("nars").join(&hash[..2]);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("{}.nar.zst", &hash[2..]));
        std::fs::write(&file, b"x").unwrap();
        (tmp, file)
    }

    #[tokio::test]
    async fn demote_preserves_a_present_producerless_object() {
        let hash = "bn1sgl0pn88d9dkc10jp0i1a77iadh8w";
        let (tmp, file) = present_nar(hash);

        let db = mock_db()
            .append_query_results([Vec::<gradient_entity::derivation_output::Model>::new()])
            .into_connection();
        let (ctx, _pool) = crate::test_ctx::ctx_at(db, tmp.path()).await;

        let stored = MCachedPath {
            hash: hash.into(),
            nar_object_storage_key: hash.into(),
            ..Default::default()
        };
        let object_present = object_exists_in_storage_or_error(&ctx, &stored).await;
        let producers = demote_cached_output(
            &ctx,
            &StoreContentToRetire::StoreHashesWithGraphOutput(vec![hash.to_owned()]),
            DemoteWhen::ObjectMissing,
            object_present,
        )
        .await
        .unwrap()
        .producers;

        assert!(producers.is_empty(), "a producerless input has no producer");
        assert!(
            file.exists(),
            "a present producerless object must be preserved"
        );
    }

    #[tokio::test]
    async fn demote_output_resets_producers_and_returns_storage_keys() {
        use gradient_entity::build::BuildStatus;
        use gradient_fixtures::shape::shape;
        use gradient_types::ids::EvaluationId;

        let [with_row, without_row, untouched] = ["1", "2", "3"].map(|c| c.repeat(32));
        let drv = |name: &str| format!("{}-{name}.drv", name.repeat(32));
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&drv("a"))
            .output(&with_row)
            .build_status(BuildStatus::Completed)
            .cached_path(&with_row, "a")
            .derivation(&drv("b"))
            .output(&without_row)
            .build_status(BuildStatus::Completed)
            .derivation(&drv("c"))
            .output(&untouched)
            .build_status(BuildStatus::Completed)
            .cached_path(&untouched, "c")
            .into_database()
            .await;
        let key = db
            .cached_path(&with_row)
            .await
            .unwrap()
            .nar_object_storage_key;
        let (a, b) = (db.id_of(&drv("a")).await, db.id_of(&drv("b")).await);
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _pool) = crate::test_ctx::ctx_at(db.connection(), tmp.path()).await;

        let demoted = demote_cached_output(
            &ctx,
            &StoreContentToRetire::StoreHashesWithGraphOutput(vec![
                with_row.clone(),
                without_row.clone(),
            ]),
            DemoteWhen::Always,
            true,
        )
        .await
        .unwrap();

        drop(ctx);
        let mut producers = demoted.producers.clone();
        producers.sort();
        let mut expected = vec![a, b];
        expected.sort();
        assert_eq!(producers, expected);
        assert_eq!(demoted.unreferenced_cached_path_object_storage_keys, [key]);
        assert!(db.cached_path(&with_row).await.is_none());
        assert!(db.cached_path(&untouched).await.is_some());
        assert_ne!(
            db.shared_build(&drv("a")).await.status,
            BuildStatus::Completed
        );
        assert_ne!(
            db.shared_build(&drv("b")).await.status,
            BuildStatus::Completed
        );
        assert_eq!(
            db.shared_build(&drv("c")).await.status,
            BuildStatus::Completed
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn a_reported_missing_output_stays_while_its_object_is_present() {
        use gradient_types::ids::{DerivationId, DerivationOutputId};

        let hash = "bn1sgl0pn88d9dkc10jp0i1a77iadh8w";
        let (tmp, file) = present_nar(hash);
        let output = gradient_entity::derivation_output::Model {
            id: DerivationOutputId::now_v7(),
            derivation: DerivationId::now_v7(),
            hash: Some(hash.to_string()),
            ..Default::default()
        };
        let db = mock_db()
            .append_query_results([vec![output]])
            .into_connection();
        let (ctx, pool) = crate::test_ctx::ctx_at(db, tmp.path()).await;

        let stored = MCachedPath {
            hash: hash.into(),
            nar_object_storage_key: hash.into(),
            ..Default::default()
        };
        let object_present = object_exists_in_storage_or_error(&ctx, &stored).await;
        let producers = demote_cached_output(
            &ctx,
            &StoreContentToRetire::StoreHashesWithGraphOutput(vec![hash.to_owned()]),
            DemoteWhen::ObjectMissing,
            object_present,
        )
        .await
        .unwrap()
        .producers;

        assert!(
            producers.is_empty(),
            "nothing was demoted, so nothing is requeued"
        );
        assert!(
            file.exists(),
            "a worker's outdated view of the cache deletes no object"
        );
        drop(ctx);
        let log = statements(pool.into_transaction_log());
        assert_eq!(
            log.len(),
            1,
            "the outputs are read and the probe ends it, before any output is touched: {log:?}"
        );
    }

    #[test]
    fn demote_clears_upstream_availability() {
        use sea_orm::ActiveValue::Set;

        let o = gradient_entity::derivation_output::Model {
            external_url: Some("https://cache.example/x.narinfo".to_string()),
            nar_hash: Some("sha256:aaa".to_string()),
            file_hash: Some("sha256:bbb".to_string()),
            file_size: Some(42),
            ..Default::default()
        };

        let am = demoted_output(o);
        assert_eq!(
            am.external_url,
            Set(None),
            "external_url must be cleared so no upstream offer survives the demote"
        );
        assert_eq!(am.nar_hash, Set(None));
        assert_eq!(am.file_hash, Set(None));
        assert_eq!(am.file_size, Set(None));
    }

    #[test]
    fn a_reported_missing_path_is_probed_and_an_invalidation_probes_only_producerless_paths() {
        assert!(probe_before_demoting(DemoteWhen::ObjectMissing, true));
        assert!(probe_before_demoting(DemoteWhen::ObjectMissing, false));
        assert!(
            !probe_before_demoting(DemoteWhen::Always, true),
            "an invalidated output is demoted so its producer rebuilds it"
        );
        assert!(
            probe_before_demoting(DemoteWhen::Always, false),
            "a producerless input has nothing to rebuild it, so a present copy is kept"
        );
    }

    #[tokio::test]
    async fn output_parents_are_the_runtime_dependents_of_the_missing_output() {
        use gradient_fixtures::shape::shape;
        use gradient_types::ids::EvaluationId;

        let dependency = format!("{}-dependency.drv", "d".repeat(32));
        let runtime = format!("{}-runtime.drv", "a".repeat(32));
        let buildtime = format!("{}-buildtime.drv", "b".repeat(32));
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&dependency)
            .output(DEPENDENCY_BUILD_OUTPUT_STORE_PATH_HASH)
            .derivation(&runtime)
            .output(&"9".repeat(32))
            .runtime_depends_on(&dependency)
            .derivation(&buildtime)
            .depends_on(&dependency)
            .into_database()
            .await;

        let parents =
            parents_of_hash(&db.connection(), DEPENDENCY_BUILD_OUTPUT_STORE_PATH_HASH).await;
        let unknown = parents_of_hash(&db.connection(), &"z".repeat(32)).await;
        let runtime_id = db.id_of(&runtime).await;
        db.finish().await;

        assert_eq!(parents.unwrap(), vec![runtime_id]);
        assert!(unknown.unwrap().is_empty());
    }

    #[tokio::test]
    async fn diagnosis_names_the_content_variant_whose_object_is_missing() {
        use crate::store_path_content_variant_reader_choice::list_all_content_variant_rows_for_store_path_hashes;
        use gradient_fixtures::store_path_content_variants::{
            FIRST_KEY, SECOND_KEY, SHARED, two_variants_of_one_hash_and_one_untrusted_hash,
        };

        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _pool) = crate::test_ctx::ctx_at(readers.db.connection(), tmp.path()).await;
        ctx.storage
            .nar_storage
            .put(SECOND_KEY, b"x".to_vec())
            .await
            .unwrap();
        let variants =
            list_all_content_variant_rows_for_store_path_hashes(&ctx.worker_db, &[SHARED.into()])
                .await
                .unwrap();

        let mut probed = Vec::new();
        for variant in &variants {
            let diagnosis = diagnose_missing_input(&ctx.worker_db, variant)
                .await
                .unwrap();
            assert_eq!(diagnosis.content_variant, variant.id);
            let object_present = object_exists_in_storage_or_error(&ctx, variant).await;
            probed.push((diagnosis.nar_object_storage_key, object_present));
        }
        probed.sort();

        assert_eq!(
            probed,
            vec![(FIRST_KEY.to_owned(), false), (SECOND_KEY.to_owned(), true)]
        );
        drop(ctx);
        readers.db.finish().await;
    }

    const DEPENDENCY_BUILD_OUTPUT_STORE_PATH_HASH: &str = "88888888888888888888888888888888";
    const NIX_STORE_PATH_HASH_OF_STORE_PATH_R_REFERENCED_BY_STORED_INPUT_X: &str =
        "99999999999999999999999999999999";

    async fn seed_parent_job_depending_on_output_referencing_store_path_without_copy_and_optional_producer_and_return_selected_store_path_hashes(
        build_status_of_build_producing_referenced_store_path: Option<BuildStatus>,
        has_stored_copy: bool,
    ) -> Vec<String> {
        use gradient_fixtures::shape::shape;
        use gradient_types::ids::EvaluationId;

        let x = DEPENDENCY_BUILD_OUTPUT_STORE_PATH_HASH;
        let r = NIX_STORE_PATH_HASH_OF_STORE_PATH_R_REFERENCED_BY_STORED_INPUT_X;
        let mut seed = shape().evaluation(EvaluationId::now_v7());
        if let Some(status) = build_status_of_build_producing_referenced_store_path {
            seed = seed
                .derivation(&format!("{}-reference.drv", "r".repeat(32)))
                .output(r)
                .build_status(status)
                .shared_build_option(|b| b.wanted = true);
        }
        if has_stored_copy {
            seed = seed.cached_path(r, "reference");
        }
        seed = seed
            .derivation(&format!("{}-dependency.drv", "x".repeat(32)))
            .output(x)
            .build_status(BuildStatus::Completed)
            .cached_path(x, "dependency")
            .references(&[(r, "reference")]);
        if build_status_of_build_producing_referenced_store_path.is_some() {
            seed = seed
                .runtime_depends_on(&format!("{}-reference.drv", "r".repeat(32)))
                .shared_build_option(|b| b.missing_runtime_deps = i32::from(!has_stored_copy));
        }
        let db = seed
            .derivation(&format!("{}-parent.drv", "p".repeat(32)))
            .depends_on(&format!("{}-dependency.drv", "x".repeat(32)))
            .inputs_recorded()
            .probed()
            .shared_build_option(|b| b.wanted = true)
            .job()
            .into_database()
            .await;
        let hashes = db
            .connection()
            .query_all_raw(
                STORE_PATH_HASHES_OF_NEEDED_OUTPUTS_WITHOUT_STORED_COPY_OLDEST_FIRST_LIMIT.bind([
                    (MAX_OUTPUT_STORE_PATH_HASHES_DEMOTED_PER_CONSISTENCY_PASS as i64).into(),
                ]),
            )
            .await
            .unwrap()
            .iter()
            .filter_map(|row| row.try_get::<String>("", "hash").ok())
            .collect();
        db.finish().await;
        hashes
    }

    #[tokio::test]
    async fn demotion_candidate_query_returns_producer_output_hash_for_unstored_referenced_path_and_not_after_it_is_stored()
     {
        assert_eq!(
            seed_parent_job_depending_on_output_referencing_store_path_without_copy_and_optional_producer_and_return_selected_store_path_hashes(Some(BuildStatus::Completed), false).await,
            vec![DEPENDENCY_BUILD_OUTPUT_STORE_PATH_HASH.to_owned()],
            "The query can select the build output for stored input X. X can reference R with no stored copy. Another build can produce R."
        );
        assert_eq!(
            seed_parent_job_depending_on_output_referencing_store_path_without_copy_and_optional_producer_and_return_selected_store_path_hashes(Some(BuildStatus::Completed), true).await,
            Vec::<String>::new(),
            "The query selected nothing when a stored copy of R, a referenced store path, was present."
        );
    }

    #[tokio::test]
    async fn demotion_candidate_query_returns_output_when_input_store_path_has_no_stored_copy_and_no_build_produces_it()
     {
        assert_eq!(
            seed_parent_job_depending_on_output_referencing_store_path_without_copy_and_optional_producer_and_return_selected_store_path_hashes(None, false).await,
            vec![DEPENDENCY_BUILD_OUTPUT_STORE_PATH_HASH.to_owned()],
            "The query picked a stored output X even though the store path R it points to has no stored copy and no build ever produced R."
        );
    }

    #[tokio::test]
    async fn a_complete_copy_keeps_a_store_path_out_of_the_demotion_candidates() {
        use gradient_fixtures::shape::shape;
        use gradient_types::ids::EvaluationId;

        let (x, y, missing) = ("8".repeat(32), "7".repeat(32), "9".repeat(32));
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path(&y, "middle")
            .references(&[(&missing, "missing")])
            .derivation(&format!("{}-dependency.drv", "x".repeat(32)))
            .output(&x)
            .build_status(BuildStatus::Completed)
            .cached_path(&x, "dependency")
            .references(&[(&y, "middle")])
            .derivation(&format!("{}-parent.drv", "p".repeat(32)))
            .depends_on(&format!("{}-dependency.drv", "x".repeat(32)))
            .inputs_recorded()
            .probed()
            .shared_build_option(|b| b.wanted = true)
            .job()
            .into_database()
            .await;
        let connection = db.connection();
        let candidates = async || -> Vec<String> {
            connection
                .query_all_raw(
                    STORE_PATH_HASHES_OF_NEEDED_OUTPUTS_WITHOUT_STORED_COPY_OLDEST_FIRST_LIMIT
                        .bind([64_i64.into()]),
                )
                .await
                .unwrap()
                .iter()
                .map(|row| row.try_get("", "hash").unwrap())
                .collect()
        };

        let one_incomplete_copy = candidates().await;
        db.execute(&format!(
            "INSERT INTO cached_path (id, hash, nar_object_storage_key, package, nar_hash, nar_size, created_at) \
             VALUES (gen_random_uuid(), '{y}', 'second', 'middle', 'sha256:second', 1, now())"
        ))
        .await;
        let with_complete_copy = candidates().await;
        db.execute(&format!(
            "UPDATE cached_path SET \"references\" = '{}-other' WHERE nar_object_storage_key = 'second'",
            "6".repeat(32)
        ))
        .await;
        let each_copy_misses_another_path = candidates().await;
        db.finish().await;

        assert_eq!(
            (
                one_incomplete_copy,
                with_complete_copy,
                each_copy_misses_another_path
            ),
            (vec![x.clone()], Vec::new(), vec![x])
        );
    }

    #[tokio::test]
    async fn demotion_candidate_query_returns_nothing_when_referenced_store_path_is_pending_build_without_stored_copy()
     {
        assert_eq!(
            seed_parent_job_depending_on_output_referencing_store_path_without_copy_and_optional_producer_and_return_selected_store_path_hashes(Some(BuildStatus::Building), false).await,
            Vec::<String>::new(),
            "The query selected nothing. A build for R still had to run. That build remained pending. R is a referenced store path with no stored copy."
        );
    }

    const NIX_STORE_PATH_HASH_OF_STORE_PATH_Y_REFERENCED_BY_STORED_COPY_OF_BUILD_OUTPUT_X_AND_REFERENCING_R_WITHOUT_STORED_COPY: &str =
        "77777777777777777777777777777777";

    #[tokio::test]
    async fn demotion_candidate_query_returns_output_when_reference_two_levels_down_has_no_stored_copy_and_no_build_produces_it()
     {
        use gradient_fixtures::shape::shape;
        use gradient_types::ids::EvaluationId;

        let x = DEPENDENCY_BUILD_OUTPUT_STORE_PATH_HASH;
        let y = NIX_STORE_PATH_HASH_OF_STORE_PATH_Y_REFERENCED_BY_STORED_COPY_OF_BUILD_OUTPUT_X_AND_REFERENCING_R_WITHOUT_STORED_COPY;
        let r = NIX_STORE_PATH_HASH_OF_STORE_PATH_R_REFERENCED_BY_STORED_INPUT_X;
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path(y, "middle")
            .references(&[(r, "reference")])
            .derivation(&format!("{}-dependency.drv", "x".repeat(32)))
            .output(x)
            .build_status(BuildStatus::Completed)
            .cached_path(x, "dependency")
            .references(&[(y, "middle")])
            .derivation(&format!("{}-parent.drv", "p".repeat(32)))
            .depends_on(&format!("{}-dependency.drv", "x".repeat(32)))
            .inputs_recorded()
            .probed()
            .shared_build_option(|b| b.wanted = true)
            .job()
            .into_database()
            .await;
        let hashes: Vec<String> = db
            .connection()
            .query_all_raw(
                STORE_PATH_HASHES_OF_NEEDED_OUTPUTS_WITHOUT_STORED_COPY_OLDEST_FIRST_LIMIT.bind([
                    (MAX_OUTPUT_STORE_PATH_HASHES_DEMOTED_PER_CONSISTENCY_PASS as i64).into(),
                ]),
            )
            .await
            .unwrap()
            .iter()
            .filter_map(|row| row.try_get::<String>("", "hash").ok())
            .collect();
        db.finish().await;
        assert_eq!(
            hashes,
            vec![x.to_owned()],
            "The query returned stored output X. X referenced Y and Y referenced R. R had no stored copy and no build produced it."
        );
    }

    fn store_path_hash_of_input_without_stored_reference_at_index(
        seeded_input_position_and_age_order: usize,
    ) -> String {
        format!("{seeded_input_position_and_age_order:0>32}")
    }

    async fn seed_open_wanted_parent_build_with_live_job_depending_on_older_stored_inputs_with_complete_reference_closure_and_newer_stored_inputs_referencing_store_paths_without_stored_copy_or_producing_build_run_demotion_candidate_query_with_row_limit_and_return_selected_store_path_hashes(
        older_input_count_with_all_references_stored: usize,
        newer_stored_inputs_referencing_store_path_without_copy_or_producing_build_count: usize,
        candidate_row_limit: i64,
    ) -> Vec<String> {
        use gradient_fixtures::shape::shape;
        use gradient_fixtures::test_date;
        use gradient_types::ids::EvaluationId;

        let store_path_hash_with_no_stored_copy_or_producing_build =
            NIX_STORE_PATH_HASH_OF_STORE_PATH_R_REFERENCED_BY_STORED_INPUT_X;
        let mut seed = shape().evaluation(EvaluationId::now_v7());
        let mut parent_build_seeded_input_derivation_paths = Vec::new();
        for seeded_input_position_and_age_order in 0..older_input_count_with_all_references_stored
            + newer_stored_inputs_referencing_store_path_without_copy_or_producing_build_count
        {
            let seeded_input_derivation_path = format!(
                "{seeded_input_position_and_age_order:a>32}-input-{seeded_input_position_and_age_order}.drv"
            );
            let output_store_path_hash_for_seeded_input = if seeded_input_position_and_age_order
                < older_input_count_with_all_references_stored
            {
                format!("{seeded_input_position_and_age_order:b>32}")
            } else {
                store_path_hash_of_input_without_stored_reference_at_index(
                    seeded_input_position_and_age_order,
                )
            };
            seed = seed
                .derivation(&seeded_input_derivation_path)
                .output(&output_store_path_hash_for_seeded_input)
                .build_status(BuildStatus::Completed)
                .shared_build_option(|b| {
                    b.updated_at = test_date()
                        + chrono::Duration::minutes(seeded_input_position_and_age_order as i64)
                })
                .cached_path(&output_store_path_hash_for_seeded_input, "input");
            if seeded_input_position_and_age_order >= older_input_count_with_all_references_stored {
                seed = seed.references(&[(
                    store_path_hash_with_no_stored_copy_or_producing_build,
                    "reference",
                )]);
            }
            parent_build_seeded_input_derivation_paths.push(seeded_input_derivation_path);
        }
        seed = seed.derivation(&format!("{}-parent.drv", "p".repeat(32)));
        for seeded_input_derivation_path in &parent_build_seeded_input_derivation_paths {
            seed = seed.depends_on(seeded_input_derivation_path);
        }
        let db = seed
            .inputs_recorded()
            .probed()
            .shared_build_option(|b| b.wanted = true)
            .job()
            .into_database()
            .await;
        let hashes = db
            .connection()
            .query_all_raw(
                STORE_PATH_HASHES_OF_NEEDED_OUTPUTS_WITHOUT_STORED_COPY_OLDEST_FIRST_LIMIT
                    .bind([candidate_row_limit.into()]),
            )
            .await
            .unwrap()
            .iter()
            .filter_map(|row| row.try_get::<String>("", "hash").ok())
            .collect();
        db.finish().await;
        hashes
    }

    #[tokio::test]
    async fn demotion_candidate_query_returns_oldest_input_with_missing_reference_copy_and_no_producing_build_beyond_row_limit()
     {
        assert_eq!(
            seed_open_wanted_parent_build_with_live_job_depending_on_older_stored_inputs_with_complete_reference_closure_and_newer_stored_inputs_referencing_store_paths_without_stored_copy_or_producing_build_run_demotion_candidate_query_with_row_limit_and_return_selected_store_path_hashes(3, 1, 2).await,
            vec![store_path_hash_of_input_without_stored_reference_at_index(3)],
            "The query returned a stored input with no stored copy in the reference and no origin build. Older inputs with full reference closure were more numerous and exceeded the row limit."
        );
        assert_eq!(
            seed_open_wanted_parent_build_with_live_job_depending_on_older_stored_inputs_with_complete_reference_closure_and_newer_stored_inputs_referencing_store_paths_without_stored_copy_or_producing_build_run_demotion_candidate_query_with_row_limit_and_return_selected_store_path_hashes(3, 2, 1).await,
            vec![store_path_hash_of_input_without_stored_reference_at_index(3)],
            "The query returned the older one with two such inputs and a line limit of 1."
        );
    }

    #[tokio::test]
    async fn select_returns_store_path_for_needed_output_without_stored_copy_and_skips_stored_and_unneeded_outputs()
     {
        use gradient_fixtures::shape::shape;
        use gradient_types::ids::EvaluationId;

        let stored = "11111111111111111111111111111111";
        let missing = "22222222222222222222222222222222";
        let unneeded = "33333333333333333333333333333333";
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&format!("{}-outputs.drv", "a".repeat(32)))
            .output(stored)
            .cached_path(stored, "outputs")
            .named_output(missing, "dev")
            .unneeded_output(unneeded, "doc")
            .build_status(BuildStatus::Building)
            .into_database()
            .await;
        let connection = db.connection();
        let derivation_build = gradient_entity::derivation_build::Entity::find()
            .one(&connection)
            .await
            .unwrap()
            .unwrap()
            .id;

        let paths = find_needed_output_paths_missing_from_store(&connection, derivation_build)
            .await
            .unwrap();

        assert!(
            paths.len() == 1 && paths[0].starts_with(&format!("/nix/store/{missing}-")),
            "The query returned only the needed outputs that have no stored copy. The query skipped stored outputs and unneeded outputs. {paths:?}"
        );
        db.finish().await;
    }

    const PREVIOUS_ALL_COMPLETED_OUTPUTS_DEMOTION_CANDIDATE_QUERY_SQL: &str = r#"
    WITH RECURSIVE closure_start_needed_output_hashes_with_oldest_build_time AS MATERIALIZED (
    SELECT o.hash, min(db.updated_at) AS oldest_completed_build_updated_at
    FROM derivation_output o
    JOIN derivation_build db ON db.derivation = o.derivation
    WHERE db.status IN (3, 7)
      AND o.hash IS NOT NULL
      AND o.name <> ALL(db.unneeded_outputs)
      AND NOT EXISTS (SELECT 1 FROM build_attempt a
                      WHERE a.derivation_build = db.id AND a.outcome IN (1, 2)
                      GROUP BY a.derivation_build
                      HAVING count(*) > 1
                         AND max(COALESCE(a.build_finished_at, a.created_at))
                             > (now() AT TIME ZONE 'UTC') - interval '86400 seconds')
      AND (EXISTS (SELECT 1 FROM entry_point ep
                   JOIN evaluation ev ON ev.id = ep.evaluation AND ev.status NOT IN (5, 6, 7)
                   WHERE ep.derivation = o.derivation
                     AND NOT EXISTS (SELECT 1 FROM build_job bj
                                     WHERE bj.evaluation = ep.evaluation
                                       AND bj.derivation = ep.derivation AND bj.aborted))
           OR EXISTS (SELECT 1 FROM derivation_dependency e
                      JOIN derivation_build p ON p.derivation = e.derivation
                      JOIN derivation pw ON pw.id = p.derivation
                      WHERE e.dependency = o.derivation
                        AND p.wanted AND (NOT p.fetchable AND p.status NOT IN (4, 6, 9)) AND (pw.inputs_recorded AND p.probed AND NOT p.cache_available AND p.status IN (0, 1, 2, 8)) AND EXISTS (SELECT 1 FROM build_job live_job JOIN evaluation live_evaluation ON live_evaluation.id = live_job.evaluation JOIN task live_task ON live_task.id = live_evaluation.task WHERE live_job.derivation_build = p.id AND NOT live_job.aborted AND live_evaluation.status NOT IN (5, 6, 7))
                        AND (e.dependency_outputs IS NULL OR o.name = ANY(e.dependency_outputs))))
    GROUP BY o.hash
    ),
    all_reachable_store_paths(hash) AS (
        SELECT hash FROM closure_start_needed_output_hashes_with_oldest_build_time
        UNION
        SELECT split_part(regexp_replace(r.token, '^/nix/store/', ''), '-', 1)
        FROM (SELECT unnest(string_to_array(stored_copy."references", ' ')) AS token
              FROM all_reachable_store_paths reached
              JOIN cached_path stored_copy ON stored_copy.hash = reached.hash) r
        WHERE r.token <> ''
    ),
    store_path_hashes_without_stored_copy_or_pending_build AS MATERIALIZED (
        SELECT reached.hash FROM all_reachable_store_paths reached
        WHERE NOT EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = reached.hash)
          AND NOT EXISTS (SELECT 1 FROM derivation_output producer_output
                          JOIN derivation_build producer ON producer.derivation = producer_output.derivation
                          WHERE producer_output.hash = reached.hash AND (producer.status IN (0, 1, 2, 8, 10) AND (producer.wanted OR producer.status IN (1, 2))))
    ),
    reached_store_path_references AS MATERIALIZED (
        SELECT r.referencing_hash, split_part(regexp_replace(r.token, '^/nix/store/', ''), '-', 1) AS referenced_hash
        FROM (SELECT stored_copy.hash AS referencing_hash,
                     unnest(string_to_array(stored_copy."references", ' ')) AS token
              FROM all_reachable_store_paths reached
              JOIN cached_path stored_copy ON stored_copy.hash = reached.hash
              WHERE EXISTS (SELECT 1 FROM store_path_hashes_without_stored_copy_or_pending_build)) r
        WHERE r.token <> ''
    ),
    store_path_hashes_referencing_missing_paths(hash) AS (
        SELECT hash FROM store_path_hashes_without_stored_copy_or_pending_build
        UNION
        SELECT edge.referencing_hash
        FROM store_path_hashes_referencing_missing_paths referenced
        JOIN reached_store_path_references edge ON edge.referenced_hash = referenced.hash
    )
    SELECT start.hash
    FROM closure_start_needed_output_hashes_with_oldest_build_time start
    JOIN store_path_hashes_referencing_missing_paths USING (hash)
    ORDER BY start.oldest_completed_build_updated_at, start.hash
    LIMIT $1
"#;

    async fn assert_demotion_candidate_query_matches_previous_sql_at_each_row_limit_and_return_largest_limit_row_count(
        db: &gradient_fixtures::database::TestDatabase,
        row_limits: &[i64],
    ) -> usize {
        let connection = db.connection();
        let mut largest_limit_row_count = 0;
        for &row_limit in row_limits {
            let previous: Vec<String> = connection
                .query_all_raw(
                    STORE_PATH_HASHES_OF_NEEDED_OUTPUTS_WITHOUT_STORED_COPY_OLDEST_FIRST_LIMIT
                        .bind_built(
                            PREVIOUS_ALL_COMPLETED_OUTPUTS_DEMOTION_CANDIDATE_QUERY_SQL,
                            [row_limit.into()],
                        ),
                )
                .await
                .unwrap()
                .iter()
                .filter_map(|row| row.try_get::<String>("", "hash").ok())
                .collect();
            let new: Vec<String> = connection
                .query_all_raw(
                    STORE_PATH_HASHES_OF_NEEDED_OUTPUTS_WITHOUT_STORED_COPY_OLDEST_FIRST_LIMIT
                        .bind([row_limit.into()]),
                )
                .await
                .unwrap()
                .iter()
                .filter_map(|row| row.try_get::<String>("", "hash").ok())
                .collect();
            assert_eq!(
                new, previous,
                "The rewritten query for demotion candidates returned a different store path hash or a different order from the previous SQL text at row limit {row_limit}."
            );
            largest_limit_row_count = previous.len();
        }
        assert!(
            largest_limit_row_count > 0,
            "The previous SQL text returned no rows on this fixture graph, so the comparison can't prove anything."
        );
        largest_limit_row_count
    }

    #[tokio::test]
    async fn demotion_candidate_query_previous_and_new_sql_text_return_same_store_path_hashes_in_same_order()
     {
        use gradient_entity::build_attempt::AttemptOutcome;
        use gradient_entity::evaluation::EvaluationStatus;
        use gradient_fixtures::shape::shape;
        use gradient_fixtures::test_date;
        use gradient_types::ids::EvaluationId;

        let r = NIX_STORE_PATH_HASH_OF_STORE_PATH_R_REFERENCED_BY_STORED_INPUT_X;
        let x = DEPENDENCY_BUILD_OUTPUT_STORE_PATH_HASH;
        let unneeded = "1".repeat(32);
        let idle = "2".repeat(32);
        let null_hash = "3".repeat(32);
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(&format!("{}-dependency.drv", "x".repeat(32)))
            .output(x)
            .build_status(BuildStatus::Completed)
            .cached_path(x, "dependency")
            .references(&[(r, "reference")])
            .unneeded_output(&unneeded, "doc")
            .cached_path(&unneeded, "doc")
            .references(&[(r, "reference")])
            .derivation(&format!("{}-null-hash.drv", "n".repeat(32)))
            .output(&null_hash)
            .build_status(BuildStatus::Completed)
            .cached_path(&null_hash, "null-hash")
            .references(&[(r, "reference")])
            .derivation(&format!("{}-idle-dependency.drv", "z".repeat(32)))
            .output(&idle)
            .build_status(BuildStatus::Completed)
            .cached_path(&idle, "idle")
            .references(&[(r, "reference")])
            .derivation(&format!("{}-idle-parent.drv", "q".repeat(32)))
            .depends_on(&format!("{}-idle-dependency.drv", "z".repeat(32)))
            .inputs_recorded()
            .probed()
            .shared_build_option(|b| b.wanted = true)
            .derivation(&format!("{}-parent.drv", "p".repeat(32)))
            .depends_on(&format!("{}-dependency.drv", "x".repeat(32)))
            .depends_on(&format!("{}-null-hash.drv", "n".repeat(32)))
            .inputs_recorded()
            .probed()
            .shared_build_option(|b| b.wanted = true)
            .job()
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE derivation_output SET hash = NULL WHERE hash = '{null_hash}'"
        ))
        .await;
        let needed_output_without_stored_reference_row_count =
            assert_demotion_candidate_query_matches_previous_sql_at_each_row_limit_and_return_largest_limit_row_count(&db, &[1, 64]).await;
        db.finish().await;

        let closed_evaluation = EvaluationId::now_v7();
        let live_evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(closed_evaluation)
            .evaluation_status(EvaluationStatus::Completed)
            .derivation(&format!("{}-closed-entry.drv", "c".repeat(32)))
            .output(&"4".repeat(32))
            .build_status(BuildStatus::Completed)
            .cached_path(&"4".repeat(32), "closed")
            .references(&[(r, "reference")])
            .entry_point("closed")
            .evaluation(live_evaluation)
            .derivation(&format!("{}-live-entry.drv", "l".repeat(32)))
            .output(&"5".repeat(32))
            .build_status(BuildStatus::Completed)
            .cached_path(&"5".repeat(32), "live")
            .references(&[(r, "reference")])
            .entry_point("live")
            .derivation(&format!("{}-aborted-entry.drv", "k".repeat(32)))
            .output(&"6".repeat(32))
            .build_status(BuildStatus::Completed)
            .cached_path(&"6".repeat(32), "aborted")
            .references(&[(r, "reference")])
            .entry_point("aborted")
            .job()
            .job_option(|j| j.aborted = true)
            .into_database()
            .await;
        let closed_and_live_evaluation_row_count =
            assert_demotion_candidate_query_matches_previous_sql_at_each_row_limit_and_return_largest_limit_row_count(&db, &[1, 64]).await;
        db.finish().await;

        let mut seed = shape().evaluation(EvaluationId::now_v7());
        for input in 0..4usize {
            seed = seed
                .derivation(&format!("{input:a>32}-input-{input}.drv"))
                .output(&format!("{input:b>32}"))
                .build_status(BuildStatus::Completed)
                .shared_build_option(|b| {
                    b.updated_at = test_date() + chrono::Duration::minutes(4 - input as i64)
                })
                .cached_path(&format!("{input:b>32}"), "input")
                .references(&[(r, "reference")]);
            if input == 0 {
                seed = seed.entry_point("input");
            }
            if input == 1 {
                seed = seed
                    .named_output(&format!("{input:d>32}"), "dev")
                    .cached_path(&format!("{input:d>32}"), "dev")
                    .references(&[(r, "reference")]);
            }
        }
        seed = seed
            .derivation(&format!("{}-entry.drv", "m".repeat(32)))
            .output(&"7".repeat(32))
            .build_status(BuildStatus::Completed)
            .shared_build_option(|b| b.updated_at = test_date())
            .cached_path(&"7".repeat(32), "entry")
            .references(&[(r, "reference")])
            .entry_point("entry")
            .derivation(&format!("{}-parent.drv", "p".repeat(32)))
            .depends_on(&format!("{:a>32}-input-0.drv", 0))
            .depends_on_outputs(&format!("{:a>32}-input-1.drv", 1), &["out"])
            .depends_on(&format!("{:a>32}-input-2.drv", 2))
            .depends_on(&format!("{:a>32}-input-3.drv", 3));
        let db = seed
            .inputs_recorded()
            .probed()
            .shared_build_option(|b| b.wanted = true)
            .job()
            .into_database()
            .await;
        let more_candidates_than_row_limit_row_count =
            assert_demotion_candidate_query_matches_previous_sql_at_each_row_limit_and_return_largest_limit_row_count(&db, &[1, 2, 3, 64]).await;
        db.finish().await;

        let aborted_build_evaluation_id = EvaluationId::now_v7();
        let db = shape()
            .evaluation(closed_evaluation)
            .evaluation_status(EvaluationStatus::Completed)
            .derivation(&format!("{}-entry-in-three.drv", "a".repeat(32)))
            .output(&"6".repeat(32))
            .build_status(BuildStatus::Completed)
            .shared_build_option(|b| b.updated_at = test_date() + chrono::Duration::minutes(20))
            .cached_path(&"6".repeat(32), "entry-in-three")
            .references(&[(r, "reference")])
            .entry_point("three")
            .evaluation(aborted_build_evaluation_id)
            .derivation(&format!("{}-entry-in-three.drv", "a".repeat(32)))
            .entry_point("three")
            .job()
            .job_option(|j| j.aborted = true)
            .evaluation(live_evaluation)
            .derivation(&format!("{}-entry-in-three.drv", "a".repeat(32)))
            .entry_point("three")
            .derivation(&format!("{}-cached-parent-input.drv", "b".repeat(32)))
            .output(&"1".repeat(32))
            .build_status(BuildStatus::Completed)
            .shared_build_option(|b| b.updated_at = test_date() + chrono::Duration::minutes(2))
            .cached_path(&"1".repeat(32), "cached-parent-input")
            .references(&[(r, "reference")])
            .derivation(&format!("{}-cached-parent.drv", "c".repeat(32)))
            .depends_on(&format!("{}-cached-parent-input.drv", "b".repeat(32)))
            .inputs_recorded()
            .probed()
            .cache_available()
            .shared_build_option(|b| b.wanted = true)
            .job()
            .derivation(&format!("{}-unwanted-parent-input.drv", "d".repeat(32)))
            .output(&"4".repeat(32))
            .build_status(BuildStatus::Completed)
            .shared_build_option(|b| b.updated_at = test_date() + chrono::Duration::minutes(3))
            .cached_path(&"4".repeat(32), "unwanted-parent-input")
            .references(&[(r, "reference")])
            .derivation(&format!("{}-unwanted-parent.drv", "f".repeat(32)))
            .depends_on(&format!("{}-unwanted-parent-input.drv", "d".repeat(32)))
            .inputs_recorded()
            .probed()
            .job()
            .derivation(&format!("{}-both-input.drv", "g".repeat(32)))
            .output(&"2".repeat(32))
            .build_status(BuildStatus::Completed)
            .shared_build_option(|b| b.updated_at = test_date() + chrono::Duration::minutes(12))
            .cached_path(&"2".repeat(32), "both-input")
            .references(&[(r, "reference")])
            .derivation(&format!("{}-runtime-input.drv", "h".repeat(32)))
            .output(&"3".repeat(32))
            .build_status(BuildStatus::Completed)
            .shared_build_option(|b| b.updated_at = test_date() + chrono::Duration::minutes(4))
            .cached_path(&"3".repeat(32), "runtime-input")
            .references(&[(r, "reference")])
            .derivation(&format!("{}-unneeded-same-output.drv", "i".repeat(32)))
            .output(&"5".repeat(32))
            .build_status(BuildStatus::Completed)
            .shared_build_option(|b| b.updated_at = test_date())
            .cached_path(&"5".repeat(32), "same-output")
            .references(&[(r, "reference")])
            .derivation(&format!("{}-needed-same-output.drv", "j".repeat(32)))
            .output(&"5".repeat(32))
            .build_status(BuildStatus::Completed)
            .shared_build_option(|b| b.updated_at = test_date() + chrono::Duration::minutes(10))
            .derivation(&format!("{}-later-same-output.drv", "k".repeat(32)))
            .output(&"5".repeat(32))
            .build_status(BuildStatus::Completed)
            .shared_build_option(|b| b.updated_at = test_date() + chrono::Duration::minutes(15))
            .derivation(&format!("{}-rebuilt-input.drv", "l".repeat(32)))
            .output(&"7".repeat(32))
            .build_status(BuildStatus::Completed)
            .shared_build_option(|b| b.updated_at = test_date() + chrono::Duration::minutes(1))
            .cached_path(&"7".repeat(32), "rebuilt-input")
            .references(&[(r, "reference")])
            .attempt(AttemptOutcome::Built, None)
            .attempt(AttemptOutcome::Built, None)
            .derivation(&format!("{}-substituted-input.drv", "m".repeat(32)))
            .output(&"8".repeat(32))
            .build_status(BuildStatus::Substituted)
            .shared_build_option(|b| b.updated_at = test_date() + chrono::Duration::minutes(5))
            .cached_path(&"8".repeat(32), "substituted-input")
            .references(&[(r, "reference")])
            .derivation(&format!("{}-builder-parent.drv", "n".repeat(32)))
            .both_depends_on(&format!("{}-both-input.drv", "g".repeat(32)))
            .runtime_depends_on(&format!("{}-runtime-input.drv", "h".repeat(32)))
            .depends_on(&format!("{}-needed-same-output.drv", "j".repeat(32)))
            .depends_on(&format!("{}-later-same-output.drv", "k".repeat(32)))
            .depends_on(&format!("{}-rebuilt-input.drv", "l".repeat(32)))
            .depends_on(&format!("{}-substituted-input.drv", "m".repeat(32)))
            .inputs_recorded()
            .probed()
            .shared_build_option(|b| b.wanted = true)
            .job()
            .into_database()
            .await;
        db.execute("UPDATE build_attempt SET build_finished_at = now() AT TIME ZONE 'UTC'")
            .await;
        let both_sql_texts_row_count_at_largest_row_limit =
            assert_demotion_candidate_query_matches_previous_sql_at_each_row_limit_and_return_largest_limit_row_count(&db, &[1, 2, 3, 4, 64]).await;
        db.finish().await;

        assert_eq!(
            (
                needed_output_without_stored_reference_row_count,
                closed_and_live_evaluation_row_count,
                more_candidates_than_row_limit_row_count,
                both_sql_texts_row_count_at_largest_row_limit,
            ),
            (1, 1, 5, 4)
        );
    }

    const UPSTREAM_ONLY_OUTPUT_STORE_PATH_HASH: &str = "66666666666666666666666666666666";
    const HELD_BUILD_RUNTIME_DEPENDENT_OUTPUT_HASH: &str = "55555555555555555555555555555555";

    fn held_build() -> String {
        format!("{}-held.drv", "h".repeat(32))
    }

    fn runtime_dependent() -> String {
        format!("{}-runtime-dependent.drv", "r".repeat(32))
    }

    fn parent() -> String {
        format!("{}-parent.drv", "p".repeat(32))
    }

    async fn seed_held_output_demotion() -> (
        gradient_fixtures::database::TestDatabase,
        gradient_types::ids::CacheUpstreamId,
    ) {
        use gradient_entity::build_attempt::AttemptOutcome;
        use gradient_entity::cache_upstream::CacheUpstreamKind;
        use gradient_entity::project_cache::CacheSubscriptionMode;
        use gradient_fixtures::shape::shape;
        use gradient_types::ids::{CacheId, CacheUpstreamId, EvaluationId};

        let upstream = CacheUpstreamId::now_v7();
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .into_cache(CacheId::now_v7())
            .upstream(
                upstream,
                "https://never-copy.example",
                "never-copy-1:key",
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadOnly,
                true,
            )
            .never_copy_to_cache()
            .derivation(&held_build())
            .output(UPSTREAM_ONLY_OUTPUT_STORE_PATH_HASH)
            .build_status(BuildStatus::Substituted)
            .cache_available()
            .verified_by(upstream)
            .attempt(AttemptOutcome::Substituted, None)
            .attempt(AttemptOutcome::Substituted, None)
            .derivation(&runtime_dependent())
            .output(HELD_BUILD_RUNTIME_DEPENDENT_OUTPUT_HASH)
            .build_status(BuildStatus::Completed)
            .cached_path(
                HELD_BUILD_RUNTIME_DEPENDENT_OUTPUT_HASH,
                "runtime-dependent",
            )
            .runtime_depends_on(&held_build())
            .derivation(&parent())
            .depends_on(&held_build())
            .inputs_recorded()
            .probed()
            .entry_point("parent")
            .shared_build_option(|b| b.wanted = true)
            .job()
            .into_database()
            .await;
        (db, upstream)
    }

    #[tokio::test]
    async fn the_sweep_leaves_a_never_copy_substituted_build_alone() {
        let (db, _upstream) = seed_held_output_demotion().await;
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _pool) = crate::test_ctx::ctx_at(db.connection(), tmp.path()).await;

        let demoted = demote_completed_builds_missing_needed_stored_output_copies(
            &ctx,
            MAX_OUTPUT_STORE_PATH_HASHES_DEMOTED_PER_CONSISTENCY_PASS,
        )
        .await
        .unwrap();

        drop(ctx);
        let status = db.shared_build(&held_build()).await.status;
        db.finish().await;
        assert_eq!((demoted, status), (Vec::new(), BuildStatus::Substituted));
    }

    #[tokio::test]
    async fn ending_hold_makes_build_and_dependent_unfetchable() {
        let (db, upstream) = seed_held_output_demotion().await;
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _pool) = crate::test_ctx::ctx_at(db.connection(), tmp.path()).await;
        crate::graph::consistency::graph_consistency_report(&ctx)
            .await
            .unwrap();
        let before = (
            db.shared_build(&held_build()).await.fetchable,
            db.shared_build(&runtime_dependent()).await.fetchable,
        );

        end_upstream_hold(&ctx, upstream, None).await.unwrap();

        let held = db.shared_build(&held_build()).await;
        let dependent = db.shared_build(&runtime_dependent()).await;
        let parent_blocking_deps = db.shared_build(&parent()).await.blocking_deps;
        let external_urls = db
            .texts("SELECT hash FROM derivation_output WHERE external_url IS NOT NULL")
            .await;
        let report = crate::graph::consistency::graph_consistency_report(&ctx)
            .await
            .unwrap();
        drop(ctx);
        db.finish().await;
        assert_eq!(before, (true, true));
        assert_eq!(
            (
                held.fetchable,
                dependent.fetchable,
                dependent.missing_runtime_deps
            ),
            (false, false, 1)
        );
        assert!(!BuildStatus::TERMINAL_SUCCESS.contains(&held.status));
        assert!(parent_blocking_deps > 0);
        assert!(external_urls.is_empty());
        assert_eq!(
            (
                report.counter_drift,
                report.runtime_drift,
                report.need_drift
            ),
            (0, 0, 0)
        );
    }

    #[tokio::test]
    async fn upstream_hold_write_runs_again_after_lock_conflicts_only() {
        let db = gradient_fixtures::shape::shape().into_database().await;
        let connection = db.connection();
        let mut attempts_by_sqlstate = Vec::new();
        for sqlstate in ["55P03", "40P01", "57014"] {
            let attempts = std::sync::atomic::AtomicU32::new(0);
            let outcome = retry_upstream_hold_write_after_lock_conflict(|| async {
                if attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 0 {
                    return Ok(());
                }
                connection
                    .execute_unprepared(&format!(
                        "DO $$ BEGIN RAISE EXCEPTION 'conflict' USING ERRCODE = '{sqlstate}'; END $$"
                    ))
                    .await
                    .map(|_| ())
            })
            .await;
            attempts_by_sqlstate.push((outcome.is_ok(), attempts.into_inner()));
        }
        db.finish().await;

        assert_eq!(attempts_by_sqlstate, [(true, 2), (true, 2), (false, 1)]);
    }

    #[tokio::test]
    async fn end_all_upstream_holds_clears_urls_and_success() {
        let (db, upstream) = seed_held_output_demotion().await;
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _pool) = crate::test_ctx::ctx_at(db.connection(), tmp.path()).await;
        crate::graph::consistency::graph_consistency_report(&ctx)
            .await
            .unwrap();

        end_all_upstream_holds(&ctx, upstream).await.unwrap();

        let held = db.shared_build(&held_build()).await;
        let external_urls = db
            .texts("SELECT hash FROM derivation_output WHERE external_url IS NOT NULL")
            .await;
        let report = crate::graph::consistency::graph_consistency_report(&ctx)
            .await
            .unwrap();
        drop(ctx);
        db.finish().await;
        assert!(!BuildStatus::TERMINAL_SUCCESS.contains(&held.status));
        assert!(external_urls.is_empty());
        assert_eq!(
            (
                report.counter_drift,
                report.runtime_drift,
                report.need_drift
            ),
            (0, 0, 0)
        );
    }

    #[tokio::test]
    async fn deleting_a_cache_resets_builds_held_by_its_upstream() {
        let (db, _) = seed_held_output_demotion().await;
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _pool) = crate::test_ctx::ctx_at(db.connection(), tmp.path()).await;
        crate::graph::consistency::graph_consistency_report(&ctx)
            .await
            .unwrap();
        let cache = db
            .rows::<gradient_entity::cache::Entity>()
            .await
            .pop()
            .unwrap();

        delete_cache_releasing_upstream_holds(&ctx, cache)
            .await
            .unwrap();

        let held = db.shared_build(&held_build()).await;
        let caches = db.texts("SELECT name FROM cache").await;
        let report = crate::graph::consistency::graph_consistency_report(&ctx)
            .await
            .unwrap();
        drop(ctx);
        db.finish().await;
        assert!(caches.is_empty());
        assert!(!held.fetchable);
        assert!(!BuildStatus::TERMINAL_SUCCESS.contains(&held.status));
        assert_eq!((report.counter_drift, report.runtime_drift), (0, 0));
    }

    #[tokio::test]
    async fn demotion_reads_completeness_before_clearing_the_hold() {
        let (db, _upstream) = seed_held_output_demotion().await;
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _pool) = crate::test_ctx::ctx_at(db.connection(), tmp.path()).await;
        crate::graph::consistency::graph_consistency_report(&ctx)
            .await
            .unwrap();
        let before = db.shared_build(&runtime_dependent()).await;

        demote_cached_output(
            &ctx,
            &StoreContentToRetire::StoreHashesWithGraphOutput(vec![
                UPSTREAM_ONLY_OUTPUT_STORE_PATH_HASH.to_owned(),
            ]),
            DemoteWhen::Always,
            false,
        )
        .await
        .unwrap();

        drop(ctx);
        let after = db.shared_build(&runtime_dependent()).await;
        db.finish().await;
        assert_eq!(
            (
                before.fetchable,
                after.fetchable,
                after.missing_runtime_deps
            ),
            (true, false, 1)
        );
    }

    #[tokio::test]
    async fn demotion_forgets_stored_answers_of_demoted_hashes() {
        use crate::caches::upstream_narinfo::{
            StoredNarinfoAnswer, store_upstream_narinfo_answers,
        };

        let (db, upstream) = seed_held_output_demotion().await;
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _pool) = crate::test_ctx::ctx_at(db.connection(), tmp.path()).await;
        let other = "4".repeat(32);
        store_upstream_narinfo_answers(
            &db.connection(),
            &[
                StoredNarinfoAnswer {
                    upstream,
                    store_hash: UPSTREAM_ONLY_OUTPUT_STORE_PATH_HASH.to_owned(),
                    narinfo: Some("StorePath: x".to_owned()),
                },
                StoredNarinfoAnswer {
                    upstream,
                    store_hash: other.clone(),
                    narinfo: None,
                },
            ],
        )
        .await
        .unwrap();

        demote_cached_output(
            &ctx,
            &StoreContentToRetire::StoreHashesWithGraphOutput(vec![
                UPSTREAM_ONLY_OUTPUT_STORE_PATH_HASH.to_owned(),
            ]),
            DemoteWhen::Always,
            false,
        )
        .await
        .unwrap();

        drop(ctx);
        let kept = db.texts("SELECT store_hash FROM upstream_narinfo").await;
        db.finish().await;
        assert_eq!(kept, vec![other]);
    }

    #[tokio::test]
    async fn ending_upstream_hold_for_store_hashes_clears_only_their_outputs_and_narinfo_answers() {
        use crate::caches::upstream_narinfo::{
            StoredNarinfoAnswer, store_upstream_narinfo_answers,
        };
        use gradient_entity::derivation_output::{Column as CDO, Entity as EDO};

        let (db, upstream) = seed_held_output_demotion().await;
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _pool) = crate::test_ctx::ctx_at(db.connection(), tmp.path()).await;
        let other_answer = "4".repeat(32);
        db.execute(&format!(
            "UPDATE derivation_output SET external_url = 'https://never-copy.example/nar/x.nar', \
             verified_by_upstream = '{upstream}' WHERE hash = '{HELD_BUILD_RUNTIME_DEPENDENT_OUTPUT_HASH}'"
        ))
        .await;
        store_upstream_narinfo_answers(
            &db.connection(),
            &[
                StoredNarinfoAnswer {
                    upstream,
                    store_hash: UPSTREAM_ONLY_OUTPUT_STORE_PATH_HASH.to_owned(),
                    narinfo: Some("StorePath: x".to_owned()),
                },
                StoredNarinfoAnswer {
                    upstream,
                    store_hash: other_answer.clone(),
                    narinfo: None,
                },
            ],
        )
        .await
        .unwrap();

        end_upstream_hold(
            &ctx,
            upstream,
            Some(&[UPSTREAM_ONLY_OUTPUT_STORE_PATH_HASH.to_owned()]),
        )
        .await
        .unwrap();

        let holds: Vec<(Option<String>, bool, bool)> = EDO::find()
            .filter(CDO::Hash.is_not_null())
            .all(&db.connection())
            .await
            .unwrap()
            .into_iter()
            .map(|o| {
                (
                    o.hash,
                    o.external_url.is_some(),
                    o.verified_by_upstream.is_some(),
                )
            })
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let answers = db.texts("SELECT store_hash FROM upstream_narinfo").await;
        drop(ctx);
        db.finish().await;
        assert_eq!(
            holds,
            vec![
                (
                    Some(HELD_BUILD_RUNTIME_DEPENDENT_OUTPUT_HASH.to_owned()),
                    true,
                    true
                ),
                (
                    Some(UPSTREAM_ONLY_OUTPUT_STORE_PATH_HASH.to_owned()),
                    false,
                    false
                ),
            ]
        );
        assert_eq!(answers, vec![other_answer]);
    }
}
