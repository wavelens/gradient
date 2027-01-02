/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use gradient_core::upstream::UpstreamQueryLimits;
use gradient_core::{EvalMemberThunks, ServerState, WorkerJobPolicy};
use gradient_db::metrics::cache_traffic::CacheTraffic;
use gradient_db::{CacheDb, DbContext, WebDb};
use gradient_graph::Graph;
use gradient_graph::read_derivation_from_trusted_nar::VerifiedDerivationCache;
use gradient_storage::admission::UploadAdmission;
use gradient_types::{BuildProgress, DerivationBuildId, EvaluationId, EvaluationProgress};
use gradient_util::latest::Latest;
use tokio::sync::Semaphore;

#[derive(Clone)]
pub struct SessionHandles {
    pub db: DbContext,
    pub cache_db: CacheDb,
    pub visitor_db: WebDb,
    pub graph: Arc<Graph>,
    pub nar_downloads: Arc<Semaphore>,
    pub cache_nar_downloads: Arc<Semaphore>,
    pub nar_batch_permits: Arc<Semaphore>,
    pub cache_query_tasks: Arc<Semaphore>,
    pub cache_client_query_permits: Arc<Semaphore>,
    pub upstream_query: Arc<UpstreamQueryLimits>,
    pub upload_admission: Arc<UploadAdmission>,
    pub cache_traffic: Arc<CacheTraffic>,
    pub build_progress: Arc<Latest<DerivationBuildId, BuildProgress>>,
    pub eval_progress: Arc<Latest<EvaluationId, EvaluationProgress>>,
    pub eval_member_thunks: Arc<EvalMemberThunks>,
    pub worker_job_policy: Arc<dyn WorkerJobPolicy>,
    pub verified_drv_cache: Arc<VerifiedDerivationCache>,
}

impl SessionHandles {
    pub fn from_state(state: &ServerState) -> Self {
        Self {
            db: state.db(),
            cache_db: state.cache_db.clone(),
            visitor_db: state.visitor_db.clone(),
            graph: Arc::clone(&state.graph),
            nar_downloads: Arc::clone(&state.memory.nar_downloads),
            cache_nar_downloads: Arc::clone(&state.memory.cache_nar_downloads),
            nar_batch_permits: Arc::clone(&state.memory.nar_batch_permits),
            cache_query_tasks: Arc::clone(&state.memory.cache_query_tasks),
            cache_client_query_permits: Arc::clone(&state.memory.cache_client_query_permits),
            upstream_query: Arc::clone(&state.memory.upstream_query),
            upload_admission: Arc::clone(&state.memory.upload_admission),
            cache_traffic: Arc::clone(&state.memory.cache_traffic),
            build_progress: Arc::clone(&state.memory.build_progress),
            eval_progress: Arc::clone(&state.memory.eval_progress),
            eval_member_thunks: Arc::clone(&state.memory.eval_member_thunks),
            worker_job_policy: Arc::clone(&state.extensions.worker_job_policy),
            verified_drv_cache: Arc::clone(&state.memory.verified_drv_cache),
        }
    }
}
