/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::debug_index::DebugIndex;
use crate::eval_cache::EvalCacheSweep;
use crate::nar::staged_import::StagedNarImportLoop;
use crate::pushed_store_path_signature_placeholder_insert::PushedStorePathSignaturePlaceholderInsertPass;
use crate::signature_backfill_pass::StartedSigningSubscriptionSignatureBackfillPass;
use crate::signatures::{SignSweep, SignSweepPublishAndSigningGapWithDelayedWake};
use crate::staging_file_sweep::StagingFileSweep;
use crate::units::Step;
use crate::{blobs, deep_gc, evaluations, nar, storage_migrations};
use gradient_core::ServerState;
use gradient_db::DbContext;
use gradient_db::fleet_pass::{FleetPass, OncePerPeriodPass};
use gradient_graph::Graph;
use gradient_types::{GcArgs, NarStoreKind};
use gradient_util::supervision::{ChildSpec, Pass, PassError};
use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;
use tracing::error;

fn once_per_period<P: Pass>(state: &ServerState, fleet_pass: FleetPass, pass: P) -> ChildSpec {
    ChildSpec::pass(OncePerPeriodPass::new(fleet_pass, state.db(), pass))
}

pub(crate) fn child_specs(state: &ServerState) -> Vec<ChildSpec> {
    let config = &state.config;
    let secs = |s: std::num::NonZeroU64| Duration::from_secs(s.get());
    let storage_maintenance_wake = Arc::clone(&state.wake.run_storage_maintenance_now);
    storage_maintenance_wake.notify_one();
    let mut specs = vec![
        once_per_period(
            state,
            FleetPass::CacheMaintenance,
            CacheMaintenance {
                db: state.db(),
                graph: Arc::clone(&state.graph),
                period: secs(config.gc.interval_secs),
            },
        ),
        once_per_period(
            state,
            FleetPass::StorageMaintenance,
            StorageMaintenance {
                db: state.db(),
                graph: Arc::clone(&state.graph),
                period: idle_maintenance_check_interval(&config.gc),
                pace: Duration::from_millis(config.gc.deep_pace_ms),
                wake: storage_maintenance_wake,
            },
        ),
        ChildSpec::pass(SignSweep {
            db: state.worker_db.clone(),
            graph: Arc::clone(&state.graph),
            config: Arc::clone(config),
            store_path_mapping: Arc::clone(&state.extensions.store_path_mapping),
            period: secs(config.cache.sign_sweep_interval_secs),
            last_signing_pass_handled_parent_build_derivation_id: Default::default(),
            orphan_claim_repair_scan: Default::default(),
            last_handled_row_id: Default::default(),
            last_complete_sweep_finished_at: Default::default(),
            last_full_parent_builds_publish_round_start: Default::default(),
            dependency_output_publish_requests: state
                .memory
                .db
                .dependency_output_publish_requests
                .clone(),
            publish_and_signing_gap_with_delayed_wake:
                SignSweepPublishAndSigningGapWithDelayedWake::new(state.shutdown.clone()),
            wake: Arc::clone(&state.wake.run_signature_sweep_now),
        }),
        once_per_period(
            state,
            FleetPass::SignatureBackfill,
            StartedSigningSubscriptionSignatureBackfillPass {
                db: state.worker_db.clone(),
                period: secs(config.cache.sign_sweep_interval_secs),
                wake: Arc::clone(&state.wake.run_signature_backfill_now),
                signature_sweep_publish_round_database_context: state.db(),
            },
        ),
        ChildSpec::pass(PushedStorePathSignaturePlaceholderInsertPass {
            db: state.cache_db.clone(),
            queued: state
                .memory
                .db
                .store_path_hashes_awaiting_unsigned_signature_placeholder
                .clone(),
            period: secs(config.cache.sign_sweep_interval_secs),
            wake: Arc::clone(&state.wake.run_signature_placeholder_insert_now),
        }),
        once_per_period(
            state,
            FleetPass::DebugIndex,
            DebugIndex {
                db: state.worker_db.clone(),
                nar_storage: state.nar_storage.clone(),
                period: secs(config.cache.debug_index_interval_secs),
                last_tried_path: Default::default(),
            },
        ),
        once_per_period(
            state,
            FleetPass::EvalCacheSweep,
            EvalCacheSweep {
                db: state.worker_db.clone(),
                config: Arc::clone(config),
                nar_storage: state.nar_storage.clone(),
                period: secs(config.eval.cache_sweep_interval_secs),
            },
        ),
        ChildSpec::pass(StagingFileSweep {
            config: Arc::clone(config),
            period: secs(config.gc.interval_secs),
        }),
    ];
    if state.nar_storage.kind() == NarStoreKind::NixStore {
        specs.push(ChildSpec::pass(StagedNarImportLoop::new(
            state.db(),
            Arc::clone(&state.graph),
        )));
    }
    specs
}

const MAX_MAINTENANCE_RUN_DURATION: Duration = Duration::from_secs(600);

fn idle_maintenance_check_interval(gc: &GcArgs) -> Duration {
    let interval = gc.interval_secs.get();
    Duration::from_secs(match gc.deep_interval_secs {
        0 => interval,
        deep => deep.min(interval),
    })
}

struct StorageMaintenance {
    db: DbContext,
    graph: Arc<Graph>,
    period: Duration,
    pace: Duration,
    wake: Arc<Notify>,
}

impl Pass for StorageMaintenance {
    const NAME: &'static str = "storage-maintenance";
    const BUDGET: Duration = Duration::from_secs(3600);

    fn period(&self) -> Duration {
        self.period
    }

    fn wake(&self) -> Option<Arc<Notify>> {
        Some(Arc::clone(&self.wake))
    }

    async fn run(&self) -> Result<(), PassError> {
        self.maintain().await.map_err(Into::into)
    }
}

impl StorageMaintenance {
    async fn maintain(&self) -> anyhow::Result<()> {
        let stop_at = Instant::now() + MAX_MAINTENANCE_RUN_DURATION;
        loop {
            let step = match storage_migrations::step(&self.db).await? {
                Step::Idle => deep_gc::step(&self.db, &self.graph).await?,
                step => step,
            };
            match step {
                Step::Idle => return Ok(()),
                Step::Paced => tokio::time::sleep(self.pace).await,
                Step::Requested => {}
            }
            if Instant::now() >= stop_at {
                self.wake.notify_one();
                return Ok(());
            }
        }
    }
}

struct CacheMaintenance {
    db: DbContext,
    graph: Arc<Graph>,
    period: Duration,
}

impl Pass for CacheMaintenance {
    const NAME: &'static str = "cache-maintenance";
    const BUDGET: Duration = Duration::from_secs(1800);

    fn period(&self) -> Duration {
        self.period
    }

    fn wake(&self) -> Option<Arc<Notify>> {
        Some(Arc::clone(&self.db.wake.run_cache_maintenance_now))
    }

    async fn run(&self) -> Result<(), PassError> {
        self.maintain().await.map_err(Into::into)
    }
}

impl CacheMaintenance {
    async fn maintain(&self) -> anyhow::Result<()> {
        log_failure(
            "evaluation GC",
            evaluations::cleanup_old_evaluations(&self.db, &self.graph).await,
        );
        log_failure(
            "orphan derivation GC",
            evaluations::collect_orphan_derivations(&self.db, &self.graph).await,
        );
        log_failure(
            "cached-path eviction",
            nar::expiry::evict_expired_cached_paths(&self.db, &self.graph).await,
        );
        log_failure(
            "storage-full unpark",
            gradient_ci::unpark_storage_full_all(
                &self.db.worker_db,
                self.db.config.cache.max_storage_gb,
            )
            .await,
        );
        log_failure(
            "build-request blob GC",
            blobs::cleanup_unused_build_request_blobs(&self.db).await,
        );
        log_failure(
            "upload-session GC",
            blobs::cleanup_expired_upload_sessions(&self.db).await,
        );
        log_failure(
            "channel tarball retention",
            gradient_db::maintenance::gc::cleanup_old_channel_tarballs(&self.db).await,
        );
        log_failure(
            "lock and license file text GC",
            gradient_db::maintenance::gc::delete_unreferenced_file_text(&self.db.worker_db).await,
        );
        Ok(())
    }
}

fn log_failure<T, E: Debug>(step: &str, result: Result<T, E>) {
    if let Err(e) = result {
        error!(error = ?e, step, "cache maintenance step failed");
    }
}
