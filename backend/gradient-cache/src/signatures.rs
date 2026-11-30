/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::WorkerDb;
use gradient_db::graph::reachability::sql_condition_for_output_that_must_not_be_signed;
use gradient_db::lookup::by_ids;
use gradient_db::store_path_content_variant_trust::{
    build_sql_for_content_variants_needing_signature_from_store_hash_project_seeds,
    cache_can_sign_content_variant_sql_condition,
    signature_row_content_has_producer_or_signature_that_cache_signing_needs_sql_condition,
};
use gradient_graph::Graph;
use gradient_sources::CacheSigner;
use gradient_types::*;
use gradient_util::nix_hash::normalize_nar_hash;
use gradient_util::shutdown::Shutdown;
use gradient_util::supervision::{Pass, PassError};
use gradient_util::sync::Mutex;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, TransactionTrait};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::{debug, warn};

const SIGN_SWEEP_BATCH: u64 = 1000;

const MAX_CACHED_PATH_ROWS_SCANNED_PER_ORPHAN_CLAIM_REPAIR_STATEMENT: u64 = 10_000;

const SIGN_SWEEP_MAXIMUM_WAIT_BETWEEN_RUNS: Duration = Duration::from_secs(300);

const DEPENDENCY_OUTPUT_PUBLISH_ROUND_DEADLINE: Duration = Duration::from_secs(150);

const ORPHAN_CLAIM_REPAIR_STEP_TIME_BUDGET_PER_SWEEP_RUN: Duration = Duration::from_secs(1);

const SIGN_SWEEP_WOKEN_PUBLISH_AND_SIGNING_MINIMUM_TIME_BETWEEN_STARTS: Duration =
    Duration::from_secs(2);

/// A wake can start a run. That run can begin the publish and signing steps at most once per SIGN_SWEEP_WOKEN_PUBLISH_AND_SIGNING_MINIMUM_TIME_BETWEEN_STARTS. An early wake can schedule one notification for the end of that interval. The server shutdown can track this as a task. Those wakes arrive late. They never get lost. A server shutdown can happen first. That's the exception. The task can end right away without a notification.
pub(crate) struct SignSweepPublishAndSigningGapWithDelayedWake {
    last_publish_and_signing_started_at: Mutex<Option<tokio::time::Instant>>,
    signature_sweep_delayed_wake_scheduled: Arc<AtomicBool>,
    server_shutdown: Shutdown,
}

impl SignSweepPublishAndSigningGapWithDelayedWake {
    pub(crate) fn new(server_shutdown: Shutdown) -> Self {
        Self {
            last_publish_and_signing_started_at: Mutex::new(None),
            signature_sweep_delayed_wake_scheduled: Arc::default(),
            server_shutdown,
        }
    }

    fn try_start_publish_and_signing_or_schedule_next_wake(
        &self,
        woken: bool,
        wake: &Arc<Notify>,
    ) -> bool {
        let now = tokio::time::Instant::now();
        let mut last_publish_and_signing_started_at =
            self.last_publish_and_signing_started_at.lock();
        let next_publish_and_signing_allowed_at = last_publish_and_signing_started_at
            .map(|started| {
                started + SIGN_SWEEP_WOKEN_PUBLISH_AND_SIGNING_MINIMUM_TIME_BETWEEN_STARTS
            })
            .filter(|allowed_at| woken && now < *allowed_at);
        let Some(next_publish_and_signing_allowed_at) = next_publish_and_signing_allowed_at else {
            *last_publish_and_signing_started_at = Some(now);
            return true;
        };
        if !self
            .signature_sweep_delayed_wake_scheduled
            .swap(true, Ordering::AcqRel)
        {
            let scheduled = Arc::clone(&self.signature_sweep_delayed_wake_scheduled);
            let wake = Arc::clone(wake);
            let shutdown_token = self.server_shutdown.token();
            self.server_shutdown.spawn(async move {
                tokio::select! {
                    biased;
                    _ = shutdown_token.cancelled() => {}
                    _ = tokio::time::sleep_until(next_publish_and_signing_allowed_at) => {
                        scheduled.store(false, Ordering::Release);
                        wake.notify_one();
                    }
                }
            });
        }
        false
    }
}

gradient_db::sql_fn! {
    /// A NAR that was committed without a resolvable owning job got no cache claim. The signing pass
    /// can only fill existing rows and cannot repair those paths, so they always return 404 from
    /// the narinfo endpoint. One statement checks a limited range of cached_path rows in id order.
    /// A sweep run repeats it for a short time budget and the next run continues the unfinished
    /// scan after the last range. A full scan starts again one period after the previous full scan
    /// started. A path that no cache can claim cannot hide a claimable path after that path.
    REPAIR_ORPHAN_CLAIMS = || format!(
        r#"
WITH cached_path_rows_examined_this_repair_run AS MATERIALIZED (
    SELECT cp.id, cp.hash FROM cached_path cp WHERE cp.id > $1 ORDER BY cp.id LIMIT $2
),
orphan AS MATERIALIZED (
    SELECT examined.id, examined.hash
    FROM cached_path_rows_examined_this_repair_run examined
    WHERE NOT EXISTS (SELECT 1 FROM cached_path_signature s WHERE s.cached_path = examined.id)
    ORDER BY examined.id LIMIT $3
),
inserted AS (
    INSERT INTO cached_path_signature (id, cached_path, cache, fetch_count, created_at)
    SELECT uuidv7(), claimable.cached_path, claimable.cache, 0, (now() AT TIME ZONE 'UTC')
    FROM ({claimable}) claimable
    ON CONFLICT DO NOTHING
    RETURNING 1
)
SELECT CASE
           WHEN (SELECT count(*) FROM orphan) = $3
               THEN (SELECT id FROM orphan ORDER BY id DESC LIMIT 1)
           WHEN (SELECT count(*) FROM cached_path_rows_examined_this_repair_run) = $2
               THEN (SELECT id FROM cached_path_rows_examined_this_repair_run
                     ORDER BY id DESC LIMIT 1)
       END AS next_repair_continue_after_cached_path_id,
       (SELECT count(*) FROM inserted) AS inserted_cached_path_signature_row_count
"#,
        claimable = build_sql_for_content_variants_needing_signature_from_store_hash_project_seeds(
            "SELECT DISTINCT orphan.hash, t.project \
             FROM orphan \
             JOIN derivation_output dout ON dout.hash = orphan.hash \
             JOIN build_job bj           ON bj.derivation = dout.derivation \
             JOIN evaluation e           ON e.id = bj.evaluation \
             JOIN task t                 ON t.id = e.task"
        ),
    ),
        params = [CachedPathId, Int(10_000), Int(1000)],
        tier = Sweep;

    /// Use OFFSET 0 to keep the check for outputs that get no signature inside a subquery. Such subqueries run once per candidate row, so batch cost is proportional to batch size.
    PENDING_SIGNATURES_THE_CACHE_MAY_SIGN = || format!(
        "SELECT s.* FROM cached_path_signature s \
         WHERE s.signature IS NULL AND {producer_or_signature_present} AND {accepted} \
           AND EXISTS (SELECT 1 FROM cache keyed_cache \
                       WHERE keyed_cache.id = s.cache AND keyed_cache.private_key <> '') \
           AND NOT EXISTS (SELECT 1 FROM cached_path pending_path \
                           JOIN derivation_output pending_output ON pending_output.hash = pending_path.hash \
                           WHERE pending_path.id = s.cached_path AND {must_not_be_signed} \
                           OFFSET 0) \
         ORDER BY s.id \
         LIMIT $1",
        producer_or_signature_present =
            signature_row_content_has_producer_or_signature_that_cache_signing_needs_sql_condition("s"),
        accepted = cache_can_sign_content_variant_sql_condition("s.cached_path", "s.cache"),
        must_not_be_signed = sql_condition_for_output_that_must_not_be_signed("pending_output"),
    ),
        params = [Int(1000)],
        tier = Sweep;
}

async fn insert_missing_cached_path_signatures_after_id<C: ConnectionTrait>(
    db: &C,
    continue_after: Option<CachedPathId>,
    max_cached_path_rows_examined: u64,
    max_orphans_claimed: u64,
) -> Result<(Option<CachedPathId>, u64), sea_orm::DbErr> {
    let row = db
        .query_one_raw(REPAIR_ORPHAN_CLAIMS.bind([
            sea_orm::Value::from(
                continue_after.map_or(uuid::Uuid::nil(), CachedPathId::into_inner),
            ),
            sea_orm::Value::BigInt(Some(max_cached_path_rows_examined as i64)),
            sea_orm::Value::BigInt(Some(max_orphans_claimed as i64)),
        ]))
        .await?
        .ok_or_else(|| sea_orm::DbErr::RecordNotFound("orphan claim repair result".into()))?;
    let next_continue_after: Option<uuid::Uuid> =
        row.try_get("", "next_repair_continue_after_cached_path_id")?;
    let inserted: i64 = row.try_get("", "inserted_cached_path_signature_row_count")?;

    Ok((next_continue_after.map(CachedPathId::new), inserted as u64))
}

pub(crate) struct OrphanClaimRepairScan {
    cached_path_rows_per_statement: u64,
    time_budget_per_sweep_run: Duration,
    progress: Mutex<OrphanClaimRepairScanProgress>,
}

#[derive(Default)]
struct OrphanClaimRepairScanProgress {
    continue_after_cached_path_id: Option<CachedPathId>,
    unfinished_scan_started_at: Option<Instant>,
    next_step_not_before: Option<Instant>,
}

impl Default for OrphanClaimRepairScan {
    fn default() -> Self {
        Self::with_rows_per_statement_and_time_budget(
            MAX_CACHED_PATH_ROWS_SCANNED_PER_ORPHAN_CLAIM_REPAIR_STATEMENT,
            ORPHAN_CLAIM_REPAIR_STEP_TIME_BUDGET_PER_SWEEP_RUN,
        )
    }
}

impl OrphanClaimRepairScan {
    fn with_rows_per_statement_and_time_budget(
        cached_path_rows_per_statement: u64,
        time_budget_per_sweep_run: Duration,
    ) -> Self {
        Self {
            cached_path_rows_per_statement,
            time_budget_per_sweep_run,
            progress: Mutex::default(),
        }
    }
}

pub(crate) struct SignSweep {
    pub(crate) db: WorkerDb,
    pub(crate) graph: Arc<Graph>,
    pub(crate) config: Arc<RuntimeConfig>,
    pub(crate) store_path_mapping: Arc<dyn StorePathMapping>,
    pub(crate) period: Duration,
    pub(crate) wake: Arc<Notify>,
    pub(crate) last_signing_pass_handled_parent_build_derivation_id: Mutex<Option<DerivationId>>,
    pub(crate) orphan_claim_repair_scan: OrphanClaimRepairScan,
    pub(crate) last_signing_batch_was_full: AtomicBool,
    pub(crate) last_signing_started_at: Mutex<Option<Instant>>,
    pub(crate) last_complete_sweep_finished_at: Mutex<Option<Instant>>,
    pub(crate) last_full_parent_builds_publish_round_start: Mutex<Option<Instant>>,
    pub(crate) dependency_output_publish_requests: gradient_db::DependencyOutputPublishRequests,
    pub(crate) publish_and_signing_gap_with_delayed_wake:
        SignSweepPublishAndSigningGapWithDelayedWake,
}

impl Pass for SignSweep {
    const NAME: &'static str = "sign-sweep";
    const BUDGET: Duration = Duration::from_secs(300);

    fn period(&self) -> Duration {
        self.period.min(SIGN_SWEEP_MAXIMUM_WAIT_BETWEEN_RUNS)
    }

    fn wake(&self) -> Option<Arc<Notify>> {
        Some(Arc::clone(&self.wake))
    }

    async fn run(&self) -> Result<(), PassError> {
        // Supervisor runs finish with a sleep of one full period. Runs that start inside that period
        // are wakes. A wake signs once the shared publish and signing gap allows it and the gap
        // schedules a later wake otherwise. Runs after a full signing batch, or after the orphan
        // claim repair added rows, sign right away. Timer runs sign only at the end of the signing
        // interval.
        let woken = self
            .last_complete_sweep_finished_at
            .lock()
            .is_some_and(|finished| finished.elapsed() < self.period());
        let publish_and_signing_started = self
            .publish_and_signing_gap_with_delayed_wake
            .try_start_publish_and_signing_or_schedule_next_wake(woken, &self.wake);
        let publish = if publish_and_signing_started {
            self.publish_pending_requests().await
        } else {
            Ok(())
        };
        let previous_signing_batch_was_full = self
            .last_signing_batch_was_full
            .swap(false, Ordering::AcqRel);
        let orphan_claims_added = self.repair_orphan_claims_if_due().await;
        let signing_due = (woken && publish_and_signing_started)
            || previous_signing_batch_was_full
            || orphan_claims_added
            || self
                .last_signing_started_at
                .lock()
                .is_none_or(|started| started.elapsed() >= self.period);
        let sign = if signing_due {
            *self.last_signing_started_at.lock() = Some(Instant::now());
            self.sign().await
        } else {
            Ok(())
        };
        *self.last_complete_sweep_finished_at.lock() = Some(Instant::now());
        if let (Err(_), Err(sign_error)) = (&publish, &sign) {
            warn!(
                error = %sign_error,
                "sign sweep: signing failed after publish of dependency outputs failed too"
            );
        }
        publish.and(sign).map_err(Into::into)
    }
}

impl SignSweep {
    async fn publish_pending_requests(&self) -> anyhow::Result<()> {
        let request = self
            .dependency_output_publish_requests
            .drain_pending_requests();
        let full_round_due = request.full_parent_build_check_requested
            || self
                .last_full_parent_builds_publish_round_start
                .lock()
                .is_none_or(|started| started.elapsed() >= self.period());
        if full_round_due {
            *self.last_full_parent_builds_publish_round_start.lock() = Some(Instant::now());
            let full_round = self.publish_dependency_outputs_and_save_cursor().await;
            if full_round.is_err() {
                self.dependency_output_publish_requests
                    .put_back_unfinished_requests_without_waking_sweep(
                        gradient_db::DependencyOutputSigningRequest {
                            full_parent_build_check_requested: false,
                            ..request
                        },
                    );
            }
            return full_round;
        }
        if request.is_empty() {
            return Ok(());
        }
        match self
            .graph
            .sign_and_publish_dependency_outputs_for_requested_parent_builds_and_parent_builds_of_requested_dependencies_until_read_failure(
                request,
                gradient_db::caches::demotion::MAX_PUBLISHED_PARENT_BUILDS_PER_SIGNING_PASS,
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(failed) => {
                self.dependency_output_publish_requests
                    .put_back_unfinished_requests_without_waking_sweep(failed.unfinished);
                Err(failed.error)
            }
        }
    }

    async fn publish_dependency_outputs_and_save_cursor(&self) -> anyhow::Result<()> {
        let start = *self
            .last_signing_pass_handled_parent_build_derivation_id
            .lock();
        let round = self
            .graph
            .run_publish_round_for_signed_dependency_outputs_of_parent_builds_in_recent_evaluations_until_deadline(
                start,
                gradient_db::caches::demotion::MAX_PUBLISHED_PARENT_BUILDS_PER_SIGNING_PASS,
                Instant::now() + DEPENDENCY_OUTPUT_PUBLISH_ROUND_DEADLINE,
            )
            .await;
        *self
            .last_signing_pass_handled_parent_build_derivation_id
            .lock() = round.last_handled_parent_build_id;
        round.failure.map_or(Ok(()), Err)
    }

    async fn repair_orphan_claims_if_due(&self) -> bool {
        let scan = &self.orphan_claim_repair_scan;
        let step_started_at = Instant::now();
        let (mut continue_after, scan_started_at) = {
            let mut progress = scan.progress.lock();
            if progress
                .next_step_not_before
                .is_some_and(|not_before| step_started_at < not_before)
            {
                return false;
            }
            (
                progress.continue_after_cached_path_id,
                *progress
                    .unfinished_scan_started_at
                    .get_or_insert(step_started_at),
            )
        };
        let step_deadline = step_started_at + scan.time_budget_per_sweep_run;
        let mut inserted_total = 0;
        let failure = loop {
            match insert_missing_cached_path_signatures_after_id(
                &self.db,
                continue_after,
                scan.cached_path_rows_per_statement,
                SIGN_SWEEP_BATCH,
            )
            .await
            {
                Err(error) => break Some(error),
                Ok((next_continue_after, inserted)) => {
                    continue_after = next_continue_after;
                    inserted_total += inserted;
                    if continue_after.is_none() || Instant::now() >= step_deadline {
                        break None;
                    }
                }
            }
        };
        {
            let mut progress = scan.progress.lock();
            progress.continue_after_cached_path_id = continue_after;
            progress.next_step_not_before = if failure.is_some() {
                Some(Instant::now() + self.period())
            } else if continue_after.is_none() {
                progress.unfinished_scan_started_at = None;
                Some(scan_started_at + self.period())
            } else {
                None
            };
        }
        if inserted_total > 0 {
            tracing::info!(
                count = inserted_total,
                "sign sweep: re-created cache claims for paths that had none"
            );
        }
        if let Some(error) = failure {
            warn!(error = %error, "sign sweep: orphan claim repair failed");
        }
        inserted_total > 0
    }

    async fn sign(&self) -> anyhow::Result<()> {
        self.sign_pending_signature_batch(SIGN_SWEEP_BATCH).await
    }

    async fn sign_pending_signature_batch(&self, batch_size: u64) -> anyhow::Result<()> {
        let pending = ECachedPathSignature::find()
            .from_raw_sql(
                PENDING_SIGNATURES_THE_CACHE_MAY_SIGN
                    .bind([sea_orm::Value::BigInt(Some(batch_size as i64))]),
            )
            .all(&self.db)
            .await?;

        if pending.is_empty() {
            return Ok(());
        }
        let batch_was_full = pending.len() as u64 == batch_size;

        let signed = self
            .sign_pending_signature_rows_without_lock(pending)
            .await?;
        let stored = match self.store_signatures_if_signing_key_unchanged(signed).await {
            Ok(stored) => stored,
            Err(e) => {
                warn!(error = %e, "sign sweep: failed to persist signature");
                0
            }
        };
        if stored > 0 {
            tracing::info!(count = stored, "sign sweep: signatures filled");
            if batch_was_full {
                self.last_signing_batch_was_full
                    .store(true, Ordering::Release);
                self.wake.notify_one();
            }
        }

        Ok(())
    }

    async fn sign_pending_signature_rows_without_lock(
        &self,
        pending: Vec<MCachedPathSignature>,
    ) -> anyhow::Result<Vec<SignedPathSignatureRowWithCachePrivateKey>> {
        let cache_ids: Vec<CacheId> = pending
            .iter()
            .map(|r| r.cache)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let cached_path_ids: Vec<CachedPathId> = pending
            .iter()
            .map(|r| r.cached_path)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        let caches: HashMap<CacheId, MCache> = by_ids::<ECache, _>(&self.db, &cache_ids).await?;

        let cached_paths: HashMap<CachedPathId, MCachedPath> =
            by_ids::<ECachedPath, _>(&self.db, &cached_path_ids).await?;

        let mut signers: HashMap<CacheId, Option<CacheSigner>> = HashMap::new();
        for (cache_id, cache) in &caches {
            if cache.private_key.is_empty() {
                signers.insert(*cache_id, None);
                continue;
            }
            let signer = match CacheSigner::from_cache(
                &self.config.secrets.crypt_file,
                cache,
                &self.config.server.serve_url,
            ) {
                Ok(s) => Some(s),
                Err(e) => {
                    warn!(cache_name = %cache.name, error = %e, "sign sweep: failed to prepare signer");
                    None
                }
            };
            signers.insert(*cache_id, signer);
        }

        let mut signed = Vec::new();

        for row in pending {
            let Some(cache) = caches.get(&row.cache) else {
                continue;
            };
            let Some(Some(signer)) = signers.get(&row.cache) else {
                continue;
            };

            let Some(cp) = cached_paths.get(&row.cached_path) else {
                continue;
            };
            let store_path = cp.store_path();

            let refs: Vec<String> = cp
                .references
                .as_deref()
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_owned)
                .collect();

            let nar_hash_nix32 = normalize_nar_hash(&cp.nar_hash);

            let mapper = StorePathMapper::for_cache(Arc::clone(&self.store_path_mapping), cache.id);
            let sig_bytes = signer.sign_stored_narinfo(
                &mapper,
                &store_path,
                &nar_hash_nix32,
                cp.nar_size as u64,
                &refs,
            );

            debug!(cache_name = %cache.name, store_path = %store_path, "sign sweep: signed");
            signed.push(SignedPathSignatureRowWithCachePrivateKey {
                row,
                signature: sig_bytes,
                private_signing_key: cache.private_key.clone(),
            });
        }

        Ok(signed)
    }

    async fn store_signatures_if_signing_key_unchanged(
        &self,
        signed: Vec<SignedPathSignatureRowWithCachePrivateKey>,
    ) -> anyhow::Result<usize> {
        let cache_ids: HashSet<CacheId> = signed.iter().map(|signed| signed.row.cache).collect();

        let transaction = self.db.begin().await?;
        let current_private_keys: HashMap<CacheId, String> =
            gradient_db::caches::share_lock_caches_in_ascending_id_order_skipping_rows_locked_by_key_rotation_settings_edit_or_delete(
                &transaction,
                cache_ids.iter().copied().collect(),
            )
            .await?
            .into_iter()
            .map(|cache| (cache.id, cache.private_key))
            .collect();
        if current_private_keys.len() < cache_ids.len() {
            debug!(
                caches = cache_ids.len() - current_private_keys.len(),
                "sign sweep: key rotation took the lock on the cache row, so pending signatures for that cache wait for the next sweep"
            );
        }

        let mut stored = 0usize;
        for SignedPathSignatureRowWithCachePrivateKey {
            row,
            signature,
            private_signing_key,
        } in signed
        {
            if current_private_keys.get(&row.cache) != Some(&private_signing_key) {
                continue;
            }
            ECachedPathSignature::update_many()
                .col_expr(CCachedPathSignature::Signature, Expr::value(signature))
                .filter(CCachedPathSignature::Id.eq(row.id))
                .exec(&transaction)
                .await?;
            stored += 1;
        }
        transaction.commit().await?;
        Ok(stored)
    }
}

struct SignedPathSignatureRowWithCachePrivateKey {
    row: MCachedPathSignature,
    signature: Vec<u8>,
    private_signing_key: String,
}

#[cfg(test)]
mod sign_sweep_pending_signature_query_tests {
    use super::PENDING_SIGNATURES_THE_CACHE_MAY_SIGN;
    use gradient_fixtures::shape::shape;
    use gradient_types::*;
    use sea_orm::EntityTrait;

    #[tokio::test]
    async fn sign_sweep_resigns_previous_key_signed_cache_backfill_row_after_key_rotation_even_with_only_read_only_project_subscriber()
     {
        let cache = CacheId::now_v7();
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path("backfilledhash", "backfilled")
            .into_cache(cache)
            .keyed("key")
            .with_legacy_cached_path_before_producer_tracking()
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE project_cache SET mode = 1, sign_outputs = false; \
             UPDATE cached_path_signature \
                 SET signature = NULL, previous_signing_key_signature = decode('01', 'hex') \
             WHERE cache = '{cache}';"
        ))
        .await;

        let pending = ECachedPathSignature::find()
            .from_raw_sql(
                PENDING_SIGNATURES_THE_CACHE_MAY_SIGN.bind([sea_orm::Value::BigInt(Some(10))]),
            )
            .all(&db.connection())
            .await
            .expect("pending signatures are readable");

        assert_eq!(
            pending.iter().map(|row| row.cache).collect::<Vec<_>>(),
            vec![cache],
            "Sweeps select backfilled content as the target for signing with the new key."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn queued_build_without_blocking_dependency_stays_queued_after_sign_sweep_signs_pending_signature()
     {
        use gradient_entity::build::BuildStatus;
        use gradient_entity::evaluation::EvaluationStatus;
        use gradient_storage::NarStore;
        use std::io::Write as _;

        const WAITING_BUILD_DERIVATION_STORE_PATH: &str = "cccccccccccccccccccccccccccccccc-c.drv";
        let mut secret = tempfile::NamedTempFile::new().expect("temp secret");
        secret
            .write_all(b"test-secret-key-32-bytes-padding!")
            .expect("write secret");
        let secret_path = secret.path().to_string_lossy().to_string();
        let private_key = gradient_sources::generate_signing_key(&secret_path)
            .expect("signing key")
            .0;
        let cache = CacheId::now_v7();
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .evaluation_status(EvaluationStatus::Building)
            .cached_path("backfilledhash", "backfilled")
            .derivation(WAITING_BUILD_DERIVATION_STORE_PATH)
            .walked()
            .probed()
            .drv_cached()
            .entry_point("c")
            .job()
            .output("c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2")
            .build_status(BuildStatus::Queued)
            .into_cache(cache)
            .keyed(private_key)
            .with_legacy_cached_path_before_producer_tracking()
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE project_cache SET mode = 1, sign_outputs = false; \
             UPDATE cached_path_signature \
                 SET signature = NULL, previous_signing_key_signature = decode('01', 'hex') \
             WHERE cache = '{cache}';"
        ))
        .await;
        let status_and_blocking_count = async || {
            let build = db.shared_build(WAITING_BUILD_DERIVATION_STORE_PATH).await;
            (build.status, build.blocking_deps)
        };
        assert_eq!(status_and_blocking_count().await, (BuildStatus::Queued, 0));
        let nar_dir = tempfile::tempdir().expect("tempdir");
        let state = crate::test_support::build_test_server_state_with_running_graph_writer(
            NarStore::local(nar_dir.path()).expect("store"),
            db.connection(),
            move |config| config.secrets.crypt_file = secret_path,
        )
        .await;
        let sweep =
            build_sign_sweep_from_test_server_state(&state, std::time::Duration::from_secs(60));

        sweep.sign().await.expect("the sign sweep runs");

        assert!(
            ECachedPathSignature::find()
                .all(&db.connection())
                .await
                .expect("signature read")
                .iter()
                .all(|row| row.signature.is_some())
        );
        assert_eq!(status_and_blocking_count().await, (BuildStatus::Queued, 0));
        db.finish().await;
    }

    #[tokio::test]
    async fn key_rotation_between_signing_and_storing_leaves_no_signature_of_retired_key() {
        use gradient_storage::NarStore;

        let (_secret, secret_path, private_key) =
            write_new_cache_signing_key_to_temporary_secret_file();
        let cache = CacheId::now_v7();
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path("backfilledhash", "backfilled")
            .into_cache(cache)
            .keyed(private_key)
            .with_legacy_cached_path_before_producer_tracking()
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE project_cache SET mode = 1, sign_outputs = false; \
             UPDATE cached_path_signature \
                 SET signature = NULL, previous_signing_key_signature = decode('01', 'hex') \
             WHERE cache = '{cache}';"
        ))
        .await;
        let nar_dir = tempfile::tempdir().expect("tempdir");
        let state = crate::test_support::build_test_server_state_with_running_graph_writer(
            NarStore::local(nar_dir.path()).expect("store"),
            db.connection(),
            move |config| config.secrets.crypt_file = secret_path,
        )
        .await;
        let sweep =
            build_sign_sweep_from_test_server_state(&state, std::time::Duration::from_secs(60));
        let conn = db.connection();
        let pending = ECachedPathSignature::find()
            .from_raw_sql(
                PENDING_SIGNATURES_THE_CACHE_MAY_SIGN.bind([sea_orm::Value::BigInt(Some(10))]),
            )
            .all(&conn)
            .await
            .expect("pending signatures are readable");
        let signed = sweep
            .sign_pending_signature_rows_without_lock(pending)
            .await
            .expect("pending rows signed");
        assert!(
            !signed.is_empty(),
            "The sign sweep signs the pending row of cache C before the key rotation."
        );
        let cache_row = ECache::find_by_id(cache)
            .one(&conn)
            .await
            .expect("Read the cache.")
            .expect("Read the cache.");
        gradient_db::caches::insert_old_cache_key_row_replace_key_pair_and_move_signatures_to_previous_column(
            &conn,
            cache_row,
            "retired-public-key".to_owned(),
            ("new-private-key".to_owned(), "new-public-key".to_owned()),
        )
        .await
        .expect("Rotate the cache signing key.");

        sweep
            .store_signatures_if_signing_key_unchanged(signed)
            .await
            .expect("save transaction to commit");

        let signatures: Vec<Option<Vec<u8>>> = ECachedPathSignature::find()
            .all(&conn)
            .await
            .expect("signature read")
            .into_iter()
            .filter(|row| row.cache == cache)
            .map(|row| row.signature)
            .collect();
        assert!(
            signatures.iter().all(Option::is_none),
            "A key rotation of cache C committed after the signature sweep signed a batch and before the sweep saved that batch. No signatures of the retired key remain in cache C: {signatures:?}"
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn sign_sweep_store_step_does_not_wait_on_open_key_rotation_and_next_sweep_signs_with_new_key()
     {
        use gradient_storage::NarStore;
        use sea_orm::TransactionTrait;

        let (_secret, secret_path, private_key) =
            write_new_cache_signing_key_to_temporary_secret_file();
        let (new_private_key, new_public_key) =
            gradient_sources::generate_signing_key(&secret_path).expect("new signing key");
        let cache = CacheId::now_v7();
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path("backfilledhash", "backfilled")
            .into_cache(cache)
            .keyed(private_key)
            .with_legacy_cached_path_before_producer_tracking()
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE project_cache SET mode = 1, sign_outputs = false; \
             UPDATE cached_path_signature \
                 SET signature = NULL, previous_signing_key_signature = decode('01', 'hex') \
             WHERE cache = '{cache}';"
        ))
        .await;
        let nar_dir = tempfile::tempdir().expect("tempdir");
        let state = crate::test_support::build_test_server_state_with_running_graph_writer(
            NarStore::local(nar_dir.path()).expect("store"),
            db.connection(),
            move |config| config.secrets.crypt_file = secret_path,
        )
        .await;
        let sweep =
            build_sign_sweep_from_test_server_state(&state, std::time::Duration::from_secs(60));
        let conn = db.connection();
        let signatures_in_cache = || async {
            ECachedPathSignature::find()
                .all(&conn)
                .await
                .expect("signature read")
                .into_iter()
                .filter(|row| row.cache == cache)
                .map(|row| row.signature)
                .collect::<Vec<Option<Vec<u8>>>>()
        };
        let pending = ECachedPathSignature::find()
            .from_raw_sql(
                PENDING_SIGNATURES_THE_CACHE_MAY_SIGN.bind([sea_orm::Value::BigInt(Some(10))]),
            )
            .all(&conn)
            .await
            .expect("pending signatures are readable");
        let signed = sweep
            .sign_pending_signature_rows_without_lock(pending)
            .await
            .expect("pending rows signed");
        let rotation = conn.begin().await.expect("begin");
        gradient_db::caches::insert_old_cache_key_row_replace_key_pair_and_move_signatures_to_previous_column(
            &rotation,
            ECache::find_by_id(cache)
                .one(&conn)
                .await
                .expect("Read the cache.")
                .expect("Read the cache."),
            "retired-public-key".to_owned(),
            (new_private_key, new_public_key),
        )
        .await
        .expect("rotation to update cache row in open transaction");

        let stored = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            sweep.store_signatures_if_signing_key_unchanged(signed),
        )
        .await;
        assert!(
            matches!(stored, Ok(Ok(0))),
            "The sign sweep stores nothing and returns without waiting while a key rotation of cache C is open: {stored:?}"
        );
        assert!(
            signatures_in_cache().await.iter().all(Option::is_none),
            "Signature rows of cache C stay unsigned while the key rotation is open."
        );
        rotation.commit().await.expect("commit rotation");

        sweep.sign().await.expect("next sweep run");
        let rotated_cache = ECache::find_by_id(cache)
            .one(&conn)
            .await
            .expect("Read the cache.")
            .expect("Read the cache.");
        let serve_url = state.config.server.serve_url.clone();
        let new_public_key = gradient_sources::format_cache_public_key(
            &state.config.secrets.crypt_file,
            MCache {
                public_key: String::new(),
                ..rotated_cache.clone()
            },
            serve_url.clone(),
        )
        .expect("public key derived from the new private signing key of cache C");
        let cached_path = ECachedPath::find()
            .one(&conn)
            .await
            .expect("Read the cached path.")
            .expect("Read the cached path.");
        let signatures = signatures_in_cache().await;
        let verifies_with_new_key = |signature: &Vec<u8>| {
            gradient_sources::verify_narinfo_signature(
                &new_public_key,
                &NixPathInfo {
                    store_path: cached_path.store_path(),
                    url: String::new(),
                    compression: String::new(),
                    file_hash: None,
                    file_size: None,
                    nar_hash: gradient_util::nix_hash::normalize_nar_hash(&cached_path.nar_hash),
                    nar_size: cached_path.nar_size as u64,
                    references: cached_path
                        .references
                        .as_deref()
                        .unwrap_or_default()
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect(),
                    signature_lines: vec![gradient_sources::full_signature_token(
                        signature,
                        &serve_url,
                        &rotated_cache.name,
                    )],
                    deriver: None,
                    ca: None,
                },
            )
        };
        assert!(
            !signatures.is_empty()
                && signatures
                    .iter()
                    .all(|signature| signature.as_ref().is_some_and(verifies_with_new_key)),
            "The single next sweep run after the commit of the key rotation must sign the row of cache C with a signature that the new public key of cache C can verify: {signatures:?}"
        );
        db.finish().await;
    }

    fn build_sign_sweep_from_test_server_state(
        state: &std::sync::Arc<gradient_core::ServerState>,
        period: std::time::Duration,
    ) -> super::SignSweep {
        use std::sync::Arc;

        super::SignSweep {
            db: state.worker_db.clone(),
            graph: Arc::clone(&state.graph),
            config: Arc::clone(&state.config),
            store_path_mapping: Arc::clone(&state.extensions.store_path_mapping),
            period,
            wake: Arc::new(tokio::sync::Notify::new()),
            last_signing_pass_handled_parent_build_derivation_id: Default::default(),
            orphan_claim_repair_scan: Default::default(),
            last_signing_batch_was_full: Default::default(),
            last_signing_started_at: Default::default(),
            last_complete_sweep_finished_at: Default::default(),
            last_full_parent_builds_publish_round_start: Default::default(),
            dependency_output_publish_requests: state
                .memory
                .db
                .dependency_output_publish_requests
                .clone(),
            publish_and_signing_gap_with_delayed_wake:
                super::SignSweepPublishAndSigningGapWithDelayedWake::new(state.shutdown.clone()),
        }
    }

    const PARENT_BUILD_DERIVATION_STORE_PATH: &str = "11111111111111111111111111111111-parent.drv";
    const PARENT_BUILD_OUTPUT_STORE_PATH_HASH: &str = "33333333333333333333333333333333";
    const DEPENDENCY_BUILD_DERIVATION_STORE_PATH: &str =
        "22222222222222222222222222222222-dependency.drv";
    const DEPENDENCY_OUTPUT_STORE_PATH_HASH: &str = "44444444444444444444444444444444";
    const OTHER_CACHE_UNSIGNED_PLACEHOLDER_STORE_PATH_HASH: &str =
        "66666666666666666666666666666666";

    fn write_new_cache_signing_key_to_temporary_secret_file()
    -> (tempfile::NamedTempFile, String, String) {
        use std::io::Write as _;

        let mut secret = tempfile::NamedTempFile::new().expect("temp secret");
        secret
            .write_all(b"test-secret-key-32-bytes-padding!")
            .expect("write secret");
        let secret_path = secret.path().to_string_lossy().to_string();
        let private_key = gradient_sources::generate_signing_key(&secret_path)
            .expect("signing key")
            .0;
        (secret, secret_path, private_key)
    }

    const FORBIDDEN_OUTPUT_DERIVATION_STORE_PATH: &str =
        "56565656565656565656565656565656-forbidden.drv";
    const FORBIDDEN_OUTPUT_STORE_PATH_HASH: &str = "77777777777777777777777777777777";
    const UNKEYED_CACHE_STORE_PATH_HASH: &str = "88888888888888888888888888888888";
    const SIGNABLE_STORE_PATH_HASHES: [&str; 2] = [
        "99999999999999999999999999999999",
        "12121212121212121212121212121212",
    ];

    async fn database_with_forbidden_unkeyed_and_signable_pending_signatures(
        signable_rows: usize,
    ) -> (
        gradient_fixtures::database::TestDatabase,
        super::SignSweep,
        impl Sized,
    ) {
        use gradient_entity::build::BuildStatus;
        use gradient_storage::NarStore;

        let (secret, secret_path, private_key) =
            write_new_cache_signing_key_to_temporary_secret_file();
        let (keyed_cache, unkeyed_cache) = (CacheId::now_v7(), CacheId::now_v7());
        let mut seed = shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path(FORBIDDEN_OUTPUT_STORE_PATH_HASH, "forbidden")
            .into_cache(keyed_cache)
            .keyed(private_key.clone())
            .with_legacy_cached_path_before_producer_tracking()
            .derivation(FORBIDDEN_OUTPUT_DERIVATION_STORE_PATH)
            .walked()
            .probed()
            .drv_cached()
            .entry_point("forbidden")
            .job()
            .output(FORBIDDEN_OUTPUT_STORE_PATH_HASH)
            .build_status(BuildStatus::Completed)
            .evaluation(EvaluationId::now_v7())
            .cached_path(UNKEYED_CACHE_STORE_PATH_HASH, "unkeyed")
            .into_cache(unkeyed_cache)
            .with_legacy_cached_path_before_producer_tracking();
        for hash in &SIGNABLE_STORE_PATH_HASHES[..signable_rows] {
            seed = seed
                .evaluation(EvaluationId::now_v7())
                .cached_path(hash, "signable")
                .into_cache(keyed_cache)
                .keyed(private_key.clone())
                .with_legacy_cached_path_before_producer_tracking();
        }
        let db = seed.into_database().await;
        db.execute(
            "UPDATE project_cache SET mode = 1, sign_outputs = false; \
             UPDATE cached_path_signature \
                 SET signature = NULL, previous_signing_key_signature = decode('01', 'hex');",
        )
        .await;
        let nar_dir = tempfile::tempdir().expect("tempdir");
        let state = crate::test_support::build_test_server_state_with_running_graph_writer(
            NarStore::local(nar_dir.path()).expect("store"),
            db.connection(),
            move |config| config.secrets.crypt_file = secret_path,
        )
        .await;
        let sweep =
            build_sign_sweep_from_test_server_state(&state, std::time::Duration::from_secs(60));
        (db, sweep, (secret, nar_dir, state))
    }

    fn sweep_wake_has_stored_notification(sweep: &super::SignSweep) -> bool {
        tokio_test::task::spawn(sweep.wake.notified())
            .poll()
            .is_ready()
    }

    #[tokio::test]
    async fn signature_sweep_batch_with_no_rows_it_can_sign_does_not_wake_again() {
        let (db, sweep, _guards) =
            database_with_forbidden_unkeyed_and_signable_pending_signatures(0).await;

        sweep
            .sign_pending_signature_batch(2)
            .await
            .expect("the sign sweep runs");

        assert!(
            !sweep_wake_has_stored_notification(&sweep),
            "A batch with only rows the sweep cannot sign can end its run without a new sweep run."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn sweep_signs_pending_signable_row_after_unsignable_rows_without_external_wake() {
        let (db, sweep, _guards) =
            database_with_forbidden_unkeyed_and_signable_pending_signatures(1).await;

        sweep
            .sign_pending_signature_batch(2)
            .await
            .expect("the sign sweep runs");
        let mut runs_after_own_wake = 0;
        while runs_after_own_wake < 3 && sweep_wake_has_stored_notification(&sweep) {
            sweep
                .sign_pending_signature_batch(2)
                .await
                .expect("the sign sweep runs");
            runs_after_own_wake += 1;
        }

        let signatures = db.signatures(SIGNABLE_STORE_PATH_HASHES[0]).await;
        assert!(
            !signatures.is_empty() && signatures.iter().all(|row| row.signature.is_some()),
            "A sweep can sign signable rows after rows that can't be signed. No wake can come from outside the sweep."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn full_batch_of_pending_signature_rows_stores_signatures_and_wakes_sweep_immediately() {
        let (db, sweep, _guards) =
            database_with_forbidden_unkeyed_and_signable_pending_signatures(2).await;

        sweep
            .sign_pending_signature_batch(1)
            .await
            .expect("the sign sweep runs");

        let mut signed_rows = 0;
        for hash in SIGNABLE_STORE_PATH_HASHES {
            signed_rows += db
                .signatures(hash)
                .await
                .iter()
                .filter(|row| row.signature.is_some())
                .count();
        }
        assert_eq!(
            (signed_rows, sweep_wake_has_stored_notification(&sweep)),
            (1, true),
            "Full batches of signable rows save the signatures and make the sweep rerun right away."
        );
        db.finish().await;
    }

    const PREVIOUS_PENDING_SIGNATURE_SQL_TEMPLATE_WITHOUT_OFFSET: &str = "SELECT s.* FROM cached_path_signature s \
         WHERE s.signature IS NULL AND {accepted} \
           AND EXISTS (SELECT 1 FROM cache keyed_cache \
                       WHERE keyed_cache.id = s.cache AND keyed_cache.private_key <> '') \
           AND NOT EXISTS (SELECT 1 FROM cached_path pending_path \
                           JOIN derivation_output pending_output ON pending_output.hash = pending_path.hash \
                           WHERE pending_path.id = s.cached_path AND {must_not_be_signed}) \
         ORDER BY s.id \
         LIMIT $1";

    async fn run_pending_signature_query_with_limit_and_get_cached_path_signature_ids(
        db: &gradient_fixtures::database::TestDatabase,
        sql: String,
        limit: i64,
    ) -> Vec<CachedPathSignatureId> {
        ECachedPathSignature::find()
            .from_raw_sql(
                PENDING_SIGNATURES_THE_CACHE_MAY_SIGN
                    .bind_built(sql, [sea_orm::Value::BigInt(Some(limit))]),
            )
            .all(&db.connection())
            .await
            .expect("pending signatures are readable")
            .into_iter()
            .map(|row| row.id)
            .collect()
    }

    fn previous_pending_signature_sql_text() -> String {
        PREVIOUS_PENDING_SIGNATURE_SQL_TEMPLATE_WITHOUT_OFFSET
            .replace(
                "{accepted}",
                &super::cache_can_sign_content_variant_sql_condition("s.cached_path", "s.cache"),
            )
            .replace(
                "{must_not_be_signed}",
                &super::sql_condition_for_output_that_must_not_be_signed("pending_output"),
            )
    }

    async fn current_and_previous_pending_signature_ids(
        db: &gradient_fixtures::database::TestDatabase,
    ) -> (Vec<CachedPathSignatureId>, Vec<CachedPathSignatureId>) {
        (
            run_pending_signature_query_with_limit_and_get_cached_path_signature_ids(
                db,
                PENDING_SIGNATURES_THE_CACHE_MAY_SIGN.text().into_owned(),
                1000,
            )
            .await,
            run_pending_signature_query_with_limit_and_get_cached_path_signature_ids(
                db,
                previous_pending_signature_sql_text(),
                1000,
            )
            .await,
        )
    }

    async fn pending_signature_ids_of_store_path(
        db: &gradient_fixtures::database::TestDatabase,
        hash: &str,
    ) -> Vec<CachedPathSignatureId> {
        db.signatures(hash).await.iter().map(|row| row.id).collect()
    }

    #[tokio::test]
    async fn pending_signature_query_with_producer_or_signature_precondition_returns_same_rows_as_previous_query_while_rows_become_signable()
     {
        let (db, _sweep, _guards) =
            database_with_forbidden_unkeyed_and_signable_pending_signatures(2).await;
        db.execute("UPDATE cached_path_signature SET previous_signing_key_signature = NULL")
            .await;
        assert_eq!(
            current_and_previous_pending_signature_ids(&db).await,
            (Vec::new(), Vec::new()),
            "Rows without a signature, an uploader or a signature in another cache are pending for neither query."
        );

        db.execute(&format!(
            "INSERT INTO store_path_content_producer (id, cached_path, kind, cache, upload_channel, created_at) \
             SELECT uuidv7(), s.cached_path, {uploaded_by_user_or_api_key}, s.cache, {rest_http_api_upload}, now() \
             FROM cached_path_signature s JOIN cached_path cp ON cp.id = s.cached_path \
             WHERE cp.hash = '{hash}'",
            uploaded_by_user_or_api_key =
                gradient_entity::store_path_content_producer::StoredContentVariantProducerKind::UploadedByUserOrApiKey as i32,
            rest_http_api_upload =
                gradient_entity::store_path_content_producer::CacheUploadChannel::RestHttpApiUpload as i32,
            hash = SIGNABLE_STORE_PATH_HASHES[0],
        ))
        .await;
        let uploaded =
            pending_signature_ids_of_store_path(&db, SIGNABLE_STORE_PATH_HASHES[0]).await;
        assert_eq!(
            current_and_previous_pending_signature_ids(&db).await,
            (uploaded.clone(), uploaded.clone()),
            "A row that was rejected becomes pending for both queries once an upload into its cache is recorded."
        );

        db.execute(&format!(
            "UPDATE cached_path_signature SET previous_signing_key_signature = decode('01', 'hex') \
             WHERE cached_path IN (SELECT id FROM cached_path WHERE hash = '{}')",
            SIGNABLE_STORE_PATH_HASHES[1]
        ))
        .await;
        let mut both = uploaded;
        both.extend(pending_signature_ids_of_store_path(&db, SIGNABLE_STORE_PATH_HASHES[1]).await);
        both.sort();
        assert_eq!(
            current_and_previous_pending_signature_ids(&db).await,
            (both.clone(), both),
            "A row with a signature of the previous key is pending for both queries again."
        );
        db.finish().await;
    }

    const WORKER_BUILT_STORE_PATH_HASH: &str = "13131313131313131313131313131313";
    const MEMBER_UPLOADED_STORE_PATH_HASH: &str = "14141414141414141414141414141414";
    const BACKFILLED_STORE_PATH_HASH: &str = "15151515151515151515151515151515";

    #[tokio::test]
    async fn pending_signature_query_returns_same_rows_as_previous_query_for_worker_member_upload_and_backfill_signed_in_other_cache()
     {
        use gradient_entity::project_cache::CacheSubscriptionMode;
        use gradient_entity::store_path_content_producer::StoredContentVariantProducerKind;
        use sea_orm::ActiveEnum;

        let signing_cache = CacheId::now_v7();
        let cache_the_project_reads = CacheId::now_v7();
        let cache_the_project_does_not_read = CacheId::now_v7();
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path(WORKER_BUILT_STORE_PATH_HASH, "worker-built")
            .cached_path(MEMBER_UPLOADED_STORE_PATH_HASH, "member-uploaded")
            .cached_path(BACKFILLED_STORE_PATH_HASH, "backfilled")
            .into_cache(signing_cache)
            .keyed("key")
            .into_cache(cache_the_project_reads)
            .evaluation(EvaluationId::now_v7())
            .into_cache(cache_the_project_does_not_read)
            .into_database()
            .await;
        db.execute(&format!(
            "UPDATE project_cache SET mode = {read_write}, sign_outputs = true; \
             UPDATE store_path_content_producer \
                 SET kind = {member_upload}, worker_registration = NULL, team_worker = NULL, \
                     uploading_member_project_id = (SELECT project FROM project_cache WHERE cache = '{signing_cache}') \
                 WHERE cached_path = (SELECT id FROM cached_path WHERE hash = '{MEMBER_UPLOADED_STORE_PATH_HASH}'); \
             UPDATE store_path_content_producer \
                 SET kind = {backfill}, worker_registration = NULL, team_worker = NULL \
                 WHERE cached_path = (SELECT id FROM cached_path WHERE hash = '{BACKFILLED_STORE_PATH_HASH}'); \
             INSERT INTO cached_path_signature (id, cached_path, cache, fetch_count, created_at) \
                 SELECT uuidv7(), id, '{signing_cache}', 0, now() FROM cached_path \
                 WHERE hash IN ('{WORKER_BUILT_STORE_PATH_HASH}', '{MEMBER_UPLOADED_STORE_PATH_HASH}', '{BACKFILLED_STORE_PATH_HASH}');",
            read_write = CacheSubscriptionMode::ReadWrite.to_value(),
            member_upload = StoredContentVariantProducerKind::UploadedByProjectMember.to_value(),
            backfill = StoredContentVariantProducerKind::SignedCacheBackfill.to_value(),
        ))
        .await;
        let signing_cache_row_ids = async |hashes: &[&str]| {
            let mut ids = Vec::new();
            for hash in hashes {
                ids.extend(
                    db.signatures(hash)
                        .await
                        .iter()
                        .filter(|row| row.cache == signing_cache)
                        .map(|row| row.id),
                );
            }
            ids.sort();
            ids
        };
        let sign_backfilled_path_in_cache = |cache: CacheId| {
            format!(
                "INSERT INTO cached_path_signature (id, cached_path, cache, signature, fetch_count, created_at) \
                 SELECT uuidv7(), id, '{cache}', decode('01', 'hex'), 0, now() FROM cached_path \
                 WHERE hash = '{BACKFILLED_STORE_PATH_HASH}'"
            )
        };

        let worker_and_member = signing_cache_row_ids(&[
            WORKER_BUILT_STORE_PATH_HASH,
            MEMBER_UPLOADED_STORE_PATH_HASH,
        ])
        .await;
        assert_eq!(worker_and_member.len(), 2);
        assert_eq!(
            current_and_previous_pending_signature_ids(&db).await,
            (worker_and_member.clone(), worker_and_member.clone()),
            "Rows of a trusted worker build or a member upload are pending for both queries. A backfilled row without any signature is pending for neither."
        );

        db.execute(&sign_backfilled_path_in_cache(
            cache_the_project_does_not_read,
        ))
        .await;
        assert_eq!(
            current_and_previous_pending_signature_ids(&db).await,
            (worker_and_member.clone(), worker_and_member),
            "A backfilled row signed only in a cache the project does not read stays rejected by both queries."
        );

        db.execute(&sign_backfilled_path_in_cache(cache_the_project_reads))
            .await;
        let all_three = signing_cache_row_ids(&[
            WORKER_BUILT_STORE_PATH_HASH,
            MEMBER_UPLOADED_STORE_PATH_HASH,
            BACKFILLED_STORE_PATH_HASH,
        ])
        .await;
        assert_eq!(
            current_and_previous_pending_signature_ids(&db).await,
            (all_three.clone(), all_three),
            "A backfilled row signed in another cache the project reads is pending for both queries."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn woken_run_inside_publish_and_signing_gap_skips_signing_but_run_after_full_batch_signs_without_waiting()
     {
        use gradient_util::supervision::Pass;

        let (db, sweep, _guards) =
            database_with_forbidden_unkeyed_and_signable_pending_signatures(2).await;
        sweep.run().await.expect("the first sign sweep runs");
        let signed_rows = async || {
            let mut signed = 0;
            for hash in SIGNABLE_STORE_PATH_HASHES {
                signed += db
                    .signatures(hash)
                    .await
                    .iter()
                    .filter(|row| row.signature.is_some())
                    .count();
            }
            signed
        };
        assert_eq!(signed_rows().await, 2);

        db.execute("UPDATE cached_path_signature SET signature = NULL")
            .await;
        let close_publish_and_signing_gap = || {
            *sweep
                .publish_and_signing_gap_with_delayed_wake
                .last_publish_and_signing_started_at
                .lock() = Some(tokio::time::Instant::now());
        };
        close_publish_and_signing_gap();
        sweep.run().await.expect("the woken sign sweep runs");
        assert_eq!(
            signed_rows().await,
            0,
            "A woken run inside the gap leaves signing to the wake scheduled for the end of the gap."
        );

        sweep
            .sign_pending_signature_batch(1)
            .await
            .expect("the full batch is signed");
        close_publish_and_signing_gap();
        sweep.run().await.expect("the continuation sign sweep runs");
        assert_eq!(
            signed_rows().await,
            2,
            "A run after a full batch signs the remaining rows inside the gap."
        );
        db.finish().await;
    }

    async fn database_with_two_orphan_cached_paths_and_sign_sweep_with_longest_period(
        orphan_claim_repair_scan: super::OrphanClaimRepairScan,
    ) -> (
        gradient_fixtures::database::TestDatabase,
        super::SignSweep,
        Vec<CachedPathId>,
        impl Sized,
    ) {
        use gradient_entity::evaluation::EvaluationStatus;
        use gradient_storage::NarStore;

        let second_derivation = format!("{}-b.drv", "b".repeat(32));
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .evaluation_status(EvaluationStatus::Building)
            .derivation("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a.drv")
            .walked()
            .probed()
            .entry_point("a")
            .job()
            .output("a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0")
            .cached_output("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a.drv")
            .derivation(&second_derivation)
            .walked()
            .probed()
            .job()
            .output("b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0")
            .cached_output(&second_derivation)
            .into_cache(CacheId::now_v7())
            .into_database()
            .await;
        db.execute("DELETE FROM cached_path_signature").await;
        let mut cached_path_ids_in_scan_order: Vec<_> = ECachedPath::find()
            .all(&db.connection())
            .await
            .expect("cached paths read")
            .into_iter()
            .map(|path| path.id)
            .collect();
        cached_path_ids_in_scan_order.sort();
        let nar_dir = tempfile::tempdir().expect("tempdir");
        let state = crate::test_support::build_test_server_state_with_running_graph_writer(
            NarStore::local(nar_dir.path()).expect("store"),
            db.connection(),
            |_| {},
        )
        .await;
        let mut sweep = build_sign_sweep_from_test_server_state(
            &state,
            super::SIGN_SWEEP_MAXIMUM_WAIT_BETWEEN_RUNS,
        );
        sweep.orphan_claim_repair_scan = orphan_claim_repair_scan;
        (db, sweep, cached_path_ids_in_scan_order, (nar_dir, state))
    }

    async fn claimed_cached_path_ids(
        db: &gradient_fixtures::database::TestDatabase,
    ) -> Vec<CachedPathId> {
        let mut claimed: Vec<_> = ECachedPathSignature::find()
            .all(&db.connection())
            .await
            .expect("claims read")
            .into_iter()
            .map(|claim| claim.cached_path)
            .collect();
        claimed.sort();
        claimed
    }

    fn make_next_orphan_claim_repair_step_due(sweep: &super::SignSweep) {
        sweep
            .orphan_claim_repair_scan
            .progress
            .lock()
            .next_step_not_before = Some(std::time::Instant::now());
    }

    #[tokio::test]
    async fn orphan_claim_repair_runs_once_per_period_even_when_every_run_is_woken() {
        use gradient_util::supervision::Pass;

        let (db, sweep, cached_path_ids, _guards) =
            database_with_two_orphan_cached_paths_and_sign_sweep_with_longest_period(
                super::OrphanClaimRepairScan::default(),
            )
            .await;

        sweep.run().await.expect("the first sign sweep runs");
        assert_eq!(
            claimed_cached_path_ids(&db).await,
            cached_path_ids,
            "The first run repairs the orphan claims."
        );

        db.execute("DELETE FROM cached_path_signature").await;
        sweep.run().await.expect("the woken sign sweep runs");
        assert_eq!(
            claimed_cached_path_ids(&db).await,
            Vec::new(),
            "A woken run inside the repair period leaves the orphans for the next repair."
        );

        make_next_orphan_claim_repair_step_due(&sweep);
        sweep.run().await.expect("the woken sign sweep runs");
        assert_eq!(
            claimed_cached_path_ids(&db).await,
            cached_path_ids,
            "A woken run after one repair period repairs the orphan claims again."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn unfinished_orphan_claim_repair_scan_continues_on_next_run_and_next_scan_waits_for_the_period()
     {
        use gradient_util::supervision::Pass;

        let (db, sweep, cached_path_ids, _guards) =
            database_with_two_orphan_cached_paths_and_sign_sweep_with_longest_period(
                super::OrphanClaimRepairScan::with_rows_per_statement_and_time_budget(
                    1,
                    std::time::Duration::ZERO,
                ),
            )
            .await;

        sweep.run().await.expect("the first sign sweep runs");
        assert_eq!(
            claimed_cached_path_ids(&db).await,
            cached_path_ids[..1],
            "A run with no time left after one statement claims only the first path."
        );

        sweep.run().await.expect("the woken sign sweep runs");
        assert_eq!(
            claimed_cached_path_ids(&db).await,
            cached_path_ids,
            "The next run continues the unfinished scan inside the repair period."
        );

        sweep.run().await.expect("the woken sign sweep runs");
        let scan_restart_waits_for_period = {
            let progress = sweep.orphan_claim_repair_scan.progress.lock();
            progress.unfinished_scan_started_at.is_none()
                && progress
                    .next_step_not_before
                    .is_some_and(|not_before| not_before > std::time::Instant::now())
        };
        assert!(
            scan_restart_waits_for_period,
            "A run that reaches the end of cached_path finishes the scan and waits for the period."
        );

        db.execute("DELETE FROM cached_path_signature").await;
        sweep.run().await.expect("the woken sign sweep runs");
        assert_eq!(
            claimed_cached_path_ids(&db).await,
            Vec::new(),
            "A finished scan does not start again inside the repair period."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn orphan_claim_repair_forces_signing_when_it_inserted_rows_even_if_a_later_statement_fails()
     {
        use gradient_util::supervision::Pass;

        let (db, sweep, cached_path_ids, _guards) =
            database_with_two_orphan_cached_paths_and_sign_sweep_with_longest_period(
                super::OrphanClaimRepairScan::with_rows_per_statement_and_time_budget(
                    1,
                    std::time::Duration::from_secs(3600),
                ),
            )
            .await;
        db.execute(&format!(
            "CREATE FUNCTION reject_cache_claim_for_test() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'cache claim rejected by test'; END $$; \
             CREATE TRIGGER reject_cache_claim_of_second_path BEFORE INSERT ON cached_path_signature \
             FOR EACH ROW WHEN (NEW.cached_path = '{}') EXECUTE FUNCTION reject_cache_claim_for_test();",
            cached_path_ids[1]
        ))
        .await;
        let run_without_wake_or_due_timer_signing = async || {
            let signing_started_before_run = std::time::Instant::now();
            *sweep.last_complete_sweep_finished_at.lock() = None;
            *sweep.last_signing_started_at.lock() = Some(signing_started_before_run);
            sweep.run().await.expect("the sign sweep runs");
            *sweep.last_signing_started_at.lock() != Some(signing_started_before_run)
        };

        let signing_started = run_without_wake_or_due_timer_signing().await;
        let continue_after = sweep
            .orphan_claim_repair_scan
            .progress
            .lock()
            .continue_after_cached_path_id;
        assert_eq!(
            (
                claimed_cached_path_ids(&db).await,
                signing_started,
                continue_after
            ),
            (
                cached_path_ids[..1].to_vec(),
                true,
                Some(cached_path_ids[0])
            ),
            "A repair that inserted a row before a failing statement still starts signing and keeps its position."
        );

        db.execute("DROP TRIGGER reject_cache_claim_of_second_path ON cached_path_signature")
            .await;
        let signing_started = run_without_wake_or_due_timer_signing().await;
        assert_eq!(
            (claimed_cached_path_ids(&db).await, signing_started),
            (cached_path_ids[..1].to_vec(), false),
            "After a failed repair the next run waits one period and does not start signing."
        );

        make_next_orphan_claim_repair_step_due(&sweep);
        let signing_started = run_without_wake_or_due_timer_signing().await;
        assert_eq!(
            (claimed_cached_path_ids(&db).await, signing_started),
            (cached_path_ids.clone(), true),
            "The repair after the wait continues after the last claimed path and starts signing."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn pending_signature_query_without_offset_returns_same_rows_in_same_order_as_with_offset()
    {
        let previous_text = previous_pending_signature_sql_text();
        let states = [
            (
                "Private output and cache without key, no signable row",
                0,
                false,
            ),
            (
                "Two signable rows after the private output and the keyless cache",
                2,
                false,
            ),
            (
                "One signable row already signed. Another row still pending.",
                2,
                true,
            ),
        ];
        for (state, signable_rows, first_signable_row_signed) in states {
            let (db, _sweep, _guards) =
                database_with_forbidden_unkeyed_and_signable_pending_signatures(signable_rows)
                    .await;
            if first_signable_row_signed {
                db.execute(&format!(
                    "UPDATE cached_path_signature SET signature = decode('02', 'hex') \
                     WHERE cached_path IN (SELECT id FROM cached_path WHERE hash = '{}');",
                    SIGNABLE_STORE_PATH_HASHES[0]
                ))
                .await;
            }
            for limit in [1, 2, 3, 10] {
                let current =
                    run_pending_signature_query_with_limit_and_get_cached_path_signature_ids(
                        &db,
                        PENDING_SIGNATURES_THE_CACHE_MAY_SIGN.text().into_owned(),
                        limit,
                    )
                    .await;
                assert_eq!(
                    run_pending_signature_query_with_limit_and_get_cached_path_signature_ids(
                        &db,
                        previous_text.clone(),
                        limit,
                    )
                    .await,
                    current,
                    "The previous and current queries for pending signatures return the same rows in the same order. Both use state {state} and limit {limit}."
                );
                if signable_rows > 0 && limit == 1 {
                    assert_eq!(
                        current.len(),
                        1,
                        "The current query for pending signatures with LIMIT 1 can return a signable row after non-signable rows."
                    );
                }
            }
            db.finish().await;
        }
    }

    fn add_queued_project_p_build_waiting_on_project_q_stored_output(
        seed: gradient_fixtures::shape::Shape,
        signing_cache: CacheId,
        private_key: &str,
    ) -> gradient_fixtures::shape::Shape {
        use gradient_entity::build::BuildStatus;
        use gradient_entity::evaluation::EvaluationStatus;

        seed.evaluation(EvaluationId::now_v7())
            .cached_path(DEPENDENCY_OUTPUT_STORE_PATH_HASH, "dependency")
            .evaluation(EvaluationId::now_v7())
            .evaluation_status(EvaluationStatus::Building)
            .into_cache(signing_cache)
            .keyed(private_key)
            .derivation(PARENT_BUILD_DERIVATION_STORE_PATH)
            .walked()
            .probed()
            .drv_cached()
            .entry_point("parent")
            .job()
            .output(PARENT_BUILD_OUTPUT_STORE_PATH_HASH)
            .depends_on(DEPENDENCY_BUILD_DERIVATION_STORE_PATH)
            .build_status(BuildStatus::Queued)
            .derivation(DEPENDENCY_BUILD_DERIVATION_STORE_PATH)
            .walked()
            .probed()
            .drv_cached()
            .job()
            .output(DEPENDENCY_OUTPUT_STORE_PATH_HASH)
            .build_status(BuildStatus::Completed)
    }

    #[tokio::test]
    async fn sign_sweep_signs_dependency_output_with_consistency_check_off() {
        use gradient_storage::NarStore;
        use gradient_util::supervision::Pass;
        use std::time::Duration;

        let (_secret, secret_path, private_key) =
            write_new_cache_signing_key_to_temporary_secret_file();
        let signing_cache = CacheId::now_v7();
        let db = add_queued_project_p_build_waiting_on_project_q_stored_output(
            shape(),
            signing_cache,
            &private_key,
        )
        .into_database()
        .await;
        let nar_dir = tempfile::tempdir().expect("tempdir");
        let state = crate::test_support::build_test_server_state_with_running_graph_writer(
            NarStore::local(nar_dir.path()).expect("store"),
            db.connection(),
            move |config| {
                config.secrets.crypt_file = secret_path;
                config.metrics_args.graph_consistency_interval_secs = 0;
            },
        )
        .await;
        state
            .graph
            .run_consistency_checks()
            .await
            .expect("the seed settles");
        let sweep = build_sign_sweep_from_test_server_state(&state, Duration::from_secs(3600));
        assert_eq!(sweep.period(), Duration::from_secs(300));

        sweep.run().await.expect("the sign sweep runs");

        assert!(
            db.signatures(DEPENDENCY_OUTPUT_STORE_PATH_HASH)
                .await
                .iter()
                .any(|row| row.cache == signing_cache && row.signature.is_some()),
            "One sign sweep run publishes the signed dependency output of project Q into cache S of project P."
        );
        db.finish().await;
    }

    async fn seed_queued_parent_build_waiting_on_dependency_output_and_build_sign_sweep_with_empty_request_queue(
        last_full_round_start: Option<std::time::Instant>,
    ) -> (
        gradient_fixtures::database::TestDatabase,
        std::sync::Arc<gradient_core::ServerState>,
        super::SignSweep,
        CacheId,
        (tempfile::NamedTempFile, tempfile::TempDir),
    ) {
        use gradient_storage::NarStore;

        let (secret, secret_path, private_key) =
            write_new_cache_signing_key_to_temporary_secret_file();
        let signing_cache = CacheId::now_v7();
        let db = add_queued_project_p_build_waiting_on_project_q_stored_output(
            shape(),
            signing_cache,
            &private_key,
        )
        .into_database()
        .await;
        let nar_dir = tempfile::tempdir().expect("tempdir");
        let state = crate::test_support::build_test_server_state_with_running_graph_writer(
            NarStore::local(nar_dir.path()).expect("store"),
            db.connection(),
            move |config| {
                config.secrets.crypt_file = secret_path;
                config.metrics_args.graph_consistency_interval_secs = 0;
            },
        )
        .await;
        state
            .graph
            .run_consistency_checks()
            .await
            .expect("the seed settles");
        let sweep =
            build_sign_sweep_from_test_server_state(&state, std::time::Duration::from_secs(3600));
        *sweep.last_full_parent_builds_publish_round_start.lock() = last_full_round_start;
        sweep
            .dependency_output_publish_requests
            .drain_pending_requests();
        (db, state, sweep, signing_cache, (secret, nar_dir))
    }

    async fn dependency_output_has_signed_row_in_cache(
        db: &gradient_fixtures::database::TestDatabase,
        cache: CacheId,
    ) -> bool {
        db.signatures(DEPENDENCY_OUTPUT_STORE_PATH_HASH)
            .await
            .iter()
            .any(|row| row.cache == cache && row.signature.is_some())
    }

    #[tokio::test]
    async fn publish_step_signs_requested_dependency_output_into_parent_project_cache_without_full_round_when_last_full_round_is_recent()
     {
        let (db, state, sweep, signing_cache, _files) =
            seed_queued_parent_build_waiting_on_dependency_output_and_build_sign_sweep_with_empty_request_queue(Some(
                std::time::Instant::now(),
            ))
            .await;

        sweep
            .publish_pending_requests()
            .await
            .expect("The publish step can run.");
        let signed_without_request =
            dependency_output_has_signed_row_in_cache(&db, signing_cache).await;
        state
            .db()
            .request_parent_build_checks_for_dependency_derivations_with_fetchable_outputs([db
                .id_of(DEPENDENCY_BUILD_DERIVATION_STORE_PATH)
                .await]);
        sweep
            .publish_pending_requests()
            .await
            .expect("The publish step can run.");

        assert_eq!(
            (
                signed_without_request,
                dependency_output_has_signed_row_in_cache(&db, signing_cache).await,
                sweep
                    .dependency_output_publish_requests
                    .drain_pending_requests()
                    .is_empty(),
            ),
            (false, true, true),
            "Publish steps without requests sign no output with the latest full round still new. The next publish step can sign the output of Q and store it in cache S of project P after a request for dependency Q. No requests remain in the queue."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn pending_request_lost_is_recovered_by_full_publish_round_over_all_parent_builds_after_300_second_timer()
     {
        let (db, _state, sweep, signing_cache, _files) =
            seed_queued_parent_build_waiting_on_dependency_output_and_build_sign_sweep_with_empty_request_queue(
                std::time::Instant::now().checked_sub(super::SIGN_SWEEP_MAXIMUM_WAIT_BETWEEN_RUNS),
            )
            .await;

        sweep
            .publish_pending_requests()
            .await
            .expect("The publish step can run.");

        assert!(
            dependency_output_has_signed_row_in_cache(&db, signing_cache).await,
            "A lost request doesn't leave the output unsigned. A full round across all parent builds can sign the output of Q and store it in cache S of project P after a 300-second timer."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn publishing_failure_for_one_parent_build_sets_it_aside_and_signs_placeholder_in_other_cache()
     {
        use gradient_storage::NarStore;
        use gradient_util::supervision::Pass;

        let (_secret, secret_path, private_key) =
            write_new_cache_signing_key_to_temporary_secret_file();
        let (signing_cache, placeholder_cache) = (CacheId::now_v7(), CacheId::now_v7());
        let seed = shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path(
                OTHER_CACHE_UNSIGNED_PLACEHOLDER_STORE_PATH_HASH,
                "placeholder",
            )
            .into_cache(placeholder_cache)
            .keyed(private_key.clone())
            .with_legacy_cached_path_before_producer_tracking();
        let db = add_queued_project_p_build_waiting_on_project_q_stored_output(
            seed,
            signing_cache,
            &private_key,
        )
        .into_database()
        .await;
        db.execute(&format!(
            "UPDATE project_cache SET mode = 1, sign_outputs = false \
             WHERE cache = '{placeholder_cache}'; \
             UPDATE cached_path_signature \
                 SET signature = NULL, previous_signing_key_signature = decode('01', 'hex') \
             WHERE cache = '{placeholder_cache}'; \
             CREATE FUNCTION reject_signing_cache_signature_insert() \
             RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
               RAISE EXCEPTION 'injected'; \
             END $$; \
             CREATE TRIGGER reject_signing_cache_signature_insert \
               BEFORE INSERT ON cached_path_signature FOR EACH ROW \
               WHEN (NEW.cache = '{signing_cache}') \
               EXECUTE FUNCTION reject_signing_cache_signature_insert();"
        ))
        .await;
        let nar_dir = tempfile::tempdir().expect("tempdir");
        let state = crate::test_support::build_test_server_state_with_running_graph_writer(
            NarStore::local(nar_dir.path()).expect("store"),
            db.connection(),
            move |config| config.secrets.crypt_file = secret_path,
        )
        .await;
        state
            .graph
            .run_consistency_checks()
            .await
            .expect("the seed settles");
        let sweep =
            build_sign_sweep_from_test_server_state(&state, std::time::Duration::from_secs(60));
        let publish_cursor_before_sign_sweep = Some(DerivationId::nil());
        *sweep
            .last_signing_pass_handled_parent_build_derivation_id
            .lock() = publish_cursor_before_sign_sweep;

        let run = sweep.run().await;

        let cursor_after_run = *sweep
            .last_signing_pass_handled_parent_build_derivation_id
            .lock();
        assert_eq!(
            (
                run.is_ok(),
                cursor_after_run
                    .is_some_and(|cursor| publish_cursor_before_sign_sweep != Some(cursor))
            ),
            (true, true),
            "Failures to publish to cache S set aside that single parent build, move the cursor past it and don't count as an error for that run."
        );
        assert!(
            db.signatures(OTHER_CACHE_UNSIGNED_PLACEHOLDER_STORE_PATH_HASH)
                .await
                .iter()
                .any(|row| row.cache == placeholder_cache && row.signature.is_some()),
            "The run signed the placeholder in the other cache after publish failed."
        );
        db.finish().await;
    }

    const OTHER_PROJECT_WORKER_BUILT_STORE_PATH_HASH: &str = "55555555555555555555555555555555";

    async fn build_database_with_worker_path_and_read_write_signing_subscriptions_to_two_keyed_caches()
    -> (gradient_fixtures::database::TestDatabase, CacheId, CacheId) {
        let cache_id_for_server_signed_row_with_rotated_key = CacheId::now_v7();
        let signed_variant_second_cache_id = CacheId::now_v7();
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path(OTHER_PROJECT_WORKER_BUILT_STORE_PATH_HASH, "built")
            .mark_cached_path_built_by_team_worker()
            .evaluation(EvaluationId::now_v7())
            .into_cache(cache_id_for_server_signed_row_with_rotated_key)
            .keyed("key")
            .into_cache(signed_variant_second_cache_id)
            .keyed("key")
            .into_database()
            .await;
        (
            db,
            cache_id_for_server_signed_row_with_rotated_key,
            signed_variant_second_cache_id,
        )
    }

    #[tokio::test]
    async fn sign_sweep_after_key_rotation_selects_other_project_worker_variant_server_signed_row_only_for_read_write_cache_signing_subscriber_and_not_for_read_only_write_only_inactive_or_placeholder_only()
     {
        use gradient_entity::project_cache::CacheSubscriptionMode;
        use sea_orm::ActiveEnum;

        let (db, cache_id_for_server_signed_row_with_rotated_key, signed_variant_second_cache_id) =
            build_database_with_worker_path_and_read_write_signing_subscriptions_to_two_keyed_caches()
                .await;
        db.execute(&format!(
            "INSERT INTO cached_path_signature (id, cached_path, cache, signature, fetch_count, created_at) \
             SELECT uuidv7(), id, '{cache_id_for_server_signed_row_with_rotated_key}', decode('01', 'hex'), 0, now() \
             FROM cached_path WHERE hash = '{OTHER_PROJECT_WORKER_BUILT_STORE_PATH_HASH}'"
        ))
        .await;
        let conn = db.connection();
        let cache = ECache::find_by_id(cache_id_for_server_signed_row_with_rotated_key)
            .one(&conn)
            .await
            .expect("Read the cache.")
            .expect("Read the cache.");
        gradient_db::caches::insert_old_cache_key_row_replace_key_pair_and_move_signatures_to_previous_column(
            &conn,
            cache,
            "retired-public-key".to_owned(),
            ("new-private-key".to_owned(), "new-public-key".to_owned()),
        )
        .await
        .expect("Rotate the cache signing key.");
        let cache_ids_sign_sweep_would_sign_now = async || {
            ECachedPathSignature::find()
                .from_raw_sql(
                    PENDING_SIGNATURES_THE_CACHE_MAY_SIGN.bind([sea_orm::Value::BigInt(Some(10))]),
                )
                .all(&conn)
                .await
                .expect("pending signatures are readable")
                .into_iter()
                .map(|row| row.cache)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            cache_ids_sign_sweep_would_sign_now().await,
            vec![cache_id_for_server_signed_row_with_rotated_key],
            "Key rotations make the sweep sign the rows that the server signed again."
        );

        let condition_remove_and_restore_sql_statement_pairs = [
            (
                format!(
                    "UPDATE project_cache SET mode = {}, sign_outputs = false",
                    CacheSubscriptionMode::ReadOnly.to_value()
                ),
                format!(
                    "UPDATE project_cache SET mode = {}, sign_outputs = true",
                    CacheSubscriptionMode::ReadWrite.to_value()
                ),
            ),
            (
                format!(
                    "UPDATE project_cache SET mode = {}",
                    CacheSubscriptionMode::WriteOnly.to_value()
                ),
                format!(
                    "UPDATE project_cache SET mode = {}",
                    CacheSubscriptionMode::ReadWrite.to_value()
                ),
            ),
            (
                format!(
                    "UPDATE cache SET active = false WHERE id = '{cache_id_for_server_signed_row_with_rotated_key}'"
                ),
                format!(
                    "UPDATE cache SET active = true WHERE id = '{cache_id_for_server_signed_row_with_rotated_key}'"
                ),
            ),
            (
                format!(
                    "UPDATE cached_path_signature SET previous_signing_key_signature = NULL; \
                     INSERT INTO cached_path_signature (id, cached_path, cache, signature, fetch_count, created_at) \
                     SELECT uuidv7(), id, '{signed_variant_second_cache_id}', decode('01', 'hex'), 0, now() \
                     FROM cached_path WHERE hash = '{OTHER_PROJECT_WORKER_BUILT_STORE_PATH_HASH}'"
                ),
                String::new(),
            ),
        ];
        let mut selected_after_removal = Vec::new();
        for (
            trust_condition_removal_statement,
            sql_statement_that_restores_removed_trust_condition,
        ) in condition_remove_and_restore_sql_statement_pairs
        {
            db.execute(&trust_condition_removal_statement).await;
            selected_after_removal.push(cache_ids_sign_sweep_would_sign_now().await);
            if !sql_statement_that_restores_removed_trust_condition.is_empty() {
                db.execute(&sql_statement_that_restores_removed_trust_condition)
                    .await;
            }
        }
        assert_eq!(
            selected_after_removal,
            vec![Vec::<CacheId>::new(); 4],
            "The sweep can skip rows for ReadOnly, WriteOnly, or inactive subscriptions. The sweep can also skip a row when another cache alone can store the signature for that variant."
        );
        db.finish().await;
    }
}

#[cfg(test)]
mod orphan_claim_tests {
    use super::insert_missing_cached_path_signatures_after_id;
    use gradient_entity::evaluation::EvaluationStatus;
    use gradient_entity::ids::{CacheId, EvaluationId};
    use gradient_entity::{cached_path, cached_path_signature};
    use gradient_fixtures::shape::shape;
    use sea_orm::EntityTrait;

    const FIRST_DERIVATION: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a.drv";
    const SECOND_DERIVATION: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b.drv";

    #[tokio::test]
    async fn orphan_cache_claim_repair_inserts_at_most_limit_missing_signature_rows_and_skips_subscriptions_with_sign_outputs_disabled()
     {
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .evaluation_status(EvaluationStatus::Building)
            .derivation(FIRST_DERIVATION)
            .walked()
            .probed()
            .entry_point("a")
            .job()
            .output("a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0")
            .cached_output(FIRST_DERIVATION)
            .derivation(SECOND_DERIVATION)
            .walked()
            .probed()
            .job()
            .output("b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0")
            .cached_output(SECOND_DERIVATION)
            .into_cache(CacheId::now_v7())
            .into_database()
            .await;
        let connection = db.connection();
        let repair = async |limit: u64| {
            insert_missing_cached_path_signatures_after_id(&connection, None, 10, limit)
                .await
                .expect("the repair runs")
                .1
        };
        db.execute("DELETE FROM cached_path_signature").await;

        assert_eq!(repair(1).await, 1);
        let claims = async || {
            cached_path_signature::Entity::find()
                .all(&connection)
                .await
                .expect("claims read")
                .len()
        };
        assert_eq!(claims().await, 1);
        assert_eq!(repair(10).await, 1);
        assert_eq!(claims().await, 2);

        db.execute(
            "DELETE FROM cached_path_signature; UPDATE project_cache SET sign_outputs = false",
        )
        .await;
        assert_eq!(repair(10).await, 0);
        assert_eq!(claims().await, 0);
        db.finish().await;
    }

    #[tokio::test]
    async fn repair_run_on_one_cached_path_row_returns_its_id_then_next_run_claims_second_path() {
        let db = shape()
            .evaluation(EvaluationId::now_v7())
            .evaluation_status(EvaluationStatus::Building)
            .derivation(FIRST_DERIVATION)
            .walked()
            .probed()
            .entry_point("a")
            .job()
            .output("a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0")
            .cached_output(FIRST_DERIVATION)
            .derivation(SECOND_DERIVATION)
            .walked()
            .probed()
            .job()
            .output("b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0")
            .cached_output(SECOND_DERIVATION)
            .into_cache(CacheId::now_v7())
            .into_database()
            .await;
        let connection = db.connection();
        db.execute(
            "DELETE FROM cached_path_signature; UPDATE project_cache SET sign_outputs = false",
        )
        .await;
        let cached_path_ids_in_scan_order = {
            let mut ids: Vec<_> = cached_path::Entity::find()
                .all(&connection)
                .await
                .expect("cached paths read")
                .into_iter()
                .map(|path| path.id)
                .collect();
            ids.sort();
            ids
        };

        let (after_first_row, unclaimable) =
            insert_missing_cached_path_signatures_after_id(&connection, None, 1, 10)
                .await
                .expect("the repair runs");
        assert_eq!(
            (after_first_row, unclaimable),
            (Some(cached_path_ids_in_scan_order[0]), 0)
        );

        db.execute("UPDATE project_cache SET sign_outputs = true")
            .await;
        let (after_second_row, claimed) =
            insert_missing_cached_path_signatures_after_id(&connection, after_first_row, 1, 10)
                .await
                .expect("the repair runs");
        let claimed_cached_paths: Vec<_> = cached_path_signature::Entity::find()
            .all(&connection)
            .await
            .expect("claims read")
            .into_iter()
            .map(|claim| claim.cached_path)
            .collect();
        assert_eq!(
            (after_second_row, claimed, claimed_cached_paths),
            (
                Some(cached_path_ids_in_scan_order[1]),
                1,
                vec![cached_path_ids_in_scan_order[1]]
            )
        );

        let (after_last_row, _) =
            insert_missing_cached_path_signatures_after_id(&connection, after_second_row, 1, 10)
                .await
                .expect("the repair runs");
        assert_eq!(after_last_row, None);
        db.finish().await;
    }
}

#[cfg(test)]
mod sign_sweep_publish_and_signing_gap_tests {
    use super::{
        SIGN_SWEEP_WOKEN_PUBLISH_AND_SIGNING_MINIMUM_TIME_BETWEEN_STARTS,
        SignSweepPublishAndSigningGapWithDelayedWake,
    };
    use gradient_util::shutdown::Shutdown;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn second_wake_within_two_second_publish_and_signing_gap_adds_exactly_one_start() {
        let gate = SignSweepPublishAndSigningGapWithDelayedWake::new(Shutdown::new());
        let wake = Arc::new(Notify::new());
        let first_publish_and_signing_started_at = Instant::now();
        let mut publish_and_signing_starts = vec![first_publish_and_signing_started_at];
        assert!(gate.try_start_publish_and_signing_or_schedule_next_wake(true, &wake));
        tokio::time::advance(Duration::from_millis(500)).await;
        assert!(!gate.try_start_publish_and_signing_or_schedule_next_wake(true, &wake));
        assert!(!gate.try_start_publish_and_signing_or_schedule_next_wake(true, &wake));

        while tokio::time::timeout(Duration::from_secs(30), wake.notified())
            .await
            .is_ok()
        {
            if gate.try_start_publish_and_signing_or_schedule_next_wake(true, &wake) {
                publish_and_signing_starts.push(Instant::now());
            }
        }

        assert_eq!(
            (
                publish_and_signing_starts.len(),
                publish_and_signing_starts.last().is_some_and(|started| {
                    *started - first_publish_and_signing_started_at
                        >= SIGN_SWEEP_WOKEN_PUBLISH_AND_SIGNING_MINIMUM_TIME_BETWEEN_STARTS
                })
            ),
            (2, true),
            "Two wake events within 2 seconds cause two publish and signing starts. The first and second start right away and after 2 seconds pass."
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_with_tiny_drain_budget_cancels_delayed_wake_armed_by_two_wakes_inside_publish_and_signing_gap_and_nothing_starts_after_gap()
     {
        let server_shutdown = Shutdown::new();
        let gate = SignSweepPublishAndSigningGapWithDelayedWake::new(server_shutdown.clone());
        let wake = Arc::new(Notify::new());
        assert!(gate.try_start_publish_and_signing_or_schedule_next_wake(true, &wake));
        tokio::time::advance(Duration::from_millis(500)).await;
        assert!(!gate.try_start_publish_and_signing_or_schedule_next_wake(true, &wake));
        assert!(!gate.try_start_publish_and_signing_or_schedule_next_wake(true, &wake));

        let drain_started_at = Instant::now();
        let drained = server_shutdown
            .cancel_and_drain(Duration::from_millis(10))
            .await;
        let cancel_and_drain_elapsed_on_paused_clock = drain_started_at.elapsed();

        tokio::time::advance(SIGN_SWEEP_WOKEN_PUBLISH_AND_SIGNING_MINIMUM_TIME_BETWEEN_STARTS * 2)
            .await;
        let mut publish_and_signing_starts_after_shutdown = 0;
        while tokio::time::timeout(Duration::from_secs(30), wake.notified())
            .await
            .is_ok()
        {
            if gate.try_start_publish_and_signing_or_schedule_next_wake(true, &wake) {
                publish_and_signing_starts_after_shutdown += 1;
            }
        }

        assert_eq!(
            (
                drained,
                cancel_and_drain_elapsed_on_paused_clock
                    < SIGN_SWEEP_WOKEN_PUBLISH_AND_SIGNING_MINIMUM_TIME_BETWEEN_STARTS,
                publish_and_signing_starts_after_shutdown
            ),
            (true, true, 0),
            "Server shutdowns drain immediately with a delayed wake scheduled, before the end of the 2 second gap. No publish and signing can start after shutdown."
        );
    }
}
