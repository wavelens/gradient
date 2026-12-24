/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, mpsc};

use crate::pool::{WebDb, WorkerDb};
use crate::scheduling::dependency_graph::DependencyGraph;
use crate::scheduling::startable_set::StartableSet;
use gradient_entity::ids::{CacheId, ProjectId, ServerInstanceId};
use gradient_entity::{MappingError, StorePathMapper, StorePathMapping};
use gradient_storage::StorageCtx;
use gradient_types::{DerivationId, EvaluationId, RuntimeConfig};
use gradient_util::shutdown::Shutdown;

/// Probing is HTTP and must stay out of the graph writer's transaction.
/// A channel is keeping the network round trip off the one writer to the graph.
#[derive(Clone, Debug)]
pub struct ProbeRequests {
    sender: mpsc::UnboundedSender<Vec<DerivationId>>,
    inbox: Arc<Mutex<Option<mpsc::UnboundedReceiver<Vec<DerivationId>>>>>,
    staged: Option<Arc<Mutex<Vec<DerivationId>>>>,
    wake: Arc<Notify>,
}

impl Default for ProbeRequests {
    fn default() -> Self {
        let (sender, inbox) = mpsc::unbounded_channel();
        Self {
            sender,
            inbox: Arc::new(Mutex::new(Some(inbox))),
            staged: None,
            wake: Arc::default(),
        }
    }
}

impl ProbeRequests {
    /// The probe loop is not optional.
    /// Need is stopping at shared builds the probe has not answered.
    /// Nothing below an entry point is promoted without the loop.
    pub fn send(&self, derivations: Vec<DerivationId>) {
        if derivations.is_empty() {
            return;
        }

        match &self.staged {
            Some(staged) => lock(staged).extend(derivations),
            None => self.deliver(derivations),
        }
    }

    pub fn staged(&self) -> Self {
        Self {
            staged: Some(self.staged.clone().unwrap_or_default()),
            ..self.clone()
        }
    }

    pub fn unstaged(&self) -> Self {
        Self {
            staged: None,
            ..self.clone()
        }
    }

    pub fn staged_derivation_count(&self) -> usize {
        self.staged.as_ref().map_or(0, |staged| lock(staged).len())
    }

    pub fn truncate_staged_derivations(&self, count: usize) {
        if let Some(staged) = &self.staged {
            lock(staged).truncate(count);
        }
    }

    pub fn publish(&self) {
        if let Some(staged) = &self.staged {
            let derivations = std::mem::take(&mut *lock(staged));
            if !derivations.is_empty() {
                self.deliver(derivations);
            }
        }
    }

    pub fn wake(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    pub fn take_inbox(&self) -> Option<mpsc::UnboundedReceiver<Vec<DerivationId>>> {
        self.inbox.lock().ok()?.take()
    }

    fn deliver(&self, derivations: Vec<DerivationId>) {
        let _ = self.sender.send(derivations);
        self.wake.notify_one();
    }
}

#[derive(Debug, Default)]
pub struct WriterTransactionCount {
    active_transaction_count: AtomicUsize,
    finished_transaction_count: AtomicU64,
}

pub struct WriterTransactionGuard {
    writer_transaction_counts: Arc<WriterTransactionCount>,
    other_writer_counts_at_start: Option<(Arc<WriterTransactionCount>, u64)>,
}

impl WriterTransactionGuard {
    fn other_writer_overlapped(&self) -> bool {
        self.other_writer_counts_at_start
            .as_ref()
            .is_some_and(|(other, finished_at_start)| {
                other.active_transaction_count.load(Ordering::SeqCst) > 0
                    || other.finished_transaction_count.load(Ordering::SeqCst) != *finished_at_start
            })
    }
}

impl Drop for WriterTransactionGuard {
    fn drop(&mut self) {
        let counts = &self.writer_transaction_counts;
        counts
            .finished_transaction_count
            .fetch_add(1, Ordering::SeqCst);
        counts
            .active_transaction_count
            .fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug, Default)]
pub struct TransactionSkippedBuilds {
    staged: Option<Arc<Mutex<Vec<DerivationId>>>>,
    committed: Arc<Mutex<Vec<DerivationId>>>,
    writer_transaction_counts: Arc<WriterTransactionCount>,
    other_writer_transactions: Option<Arc<WriterTransactionCount>>,
}

impl TransactionSkippedBuilds {
    pub fn new_skipped_build_pair() -> (Self, Self) {
        let (first, second) = (
            Arc::<WriterTransactionCount>::default(),
            Arc::<WriterTransactionCount>::default(),
        );
        (
            Self {
                writer_transaction_counts: Arc::clone(&first),
                other_writer_transactions: Some(Arc::clone(&second)),
                ..Self::default()
            },
            Self {
                writer_transaction_counts: second,
                other_writer_transactions: Some(first),
                ..Self::default()
            },
        )
    }

    pub fn copy_with_empty_skips(&self) -> Self {
        Self {
            committed: Arc::default(),
            ..self.clone()
        }
    }

    pub fn start_transaction(&self) -> WriterTransactionGuard {
        self.writer_transaction_counts
            .active_transaction_count
            .fetch_add(1, Ordering::SeqCst);
        WriterTransactionGuard {
            writer_transaction_counts: Arc::clone(&self.writer_transaction_counts),
            other_writer_counts_at_start: self.other_writer_transactions.as_ref().map(|other| {
                let finished = other.finished_transaction_count.load(Ordering::SeqCst);
                (Arc::clone(other), finished)
            }),
        }
    }

    pub fn add(&self, derivations: impl IntoIterator<Item = DerivationId>) {
        if let Some(staged) = &self.staged {
            lock(staged).extend(derivations);
        }
    }

    pub fn staged(&self) -> Self {
        Self {
            staged: Some(self.staged.clone().unwrap_or_default()),
            ..self.clone()
        }
    }

    pub fn unstaged(&self) -> Self {
        Self {
            staged: None,
            ..self.clone()
        }
    }

    fn staged_count(&self) -> usize {
        self.staged.as_ref().map_or(0, |staged| lock(staged).len())
    }

    fn truncate_staged(&self, count: usize) {
        if let Some(staged) = &self.staged {
            lock(staged).truncate(count);
        }
    }

    pub fn publish(&self, transaction: &WriterTransactionGuard) {
        if let Some(staged) = &self.staged {
            let skipped = std::mem::take(&mut *lock(staged));
            if transaction.other_writer_overlapped() {
                lock(&self.committed).extend(skipped);
            }
        }
    }

    pub fn take_committed(&self) -> Vec<DerivationId> {
        std::mem::take(&mut *lock(&self.committed))
    }
}

#[derive(Clone, Debug, Default)]
pub struct TransactionBlockedParents {
    staged: Option<Arc<AtomicBool>>,
    unblock_needed: Arc<Notify>,
}

impl TransactionBlockedParents {
    pub fn mark_unblock_needed(&self) {
        match &self.staged {
            Some(staged) => staged.store(true, Ordering::SeqCst),
            None => self.unblock_needed.notify_one(),
        }
    }

    pub async fn wait_for_unblock_needed(&self) {
        self.unblock_needed.notified().await;
    }

    pub fn staged(&self) -> Self {
        Self {
            staged: Some(self.staged.clone().unwrap_or_default()),
            ..self.clone()
        }
    }

    pub fn unstaged(&self) -> Self {
        Self {
            staged: None,
            ..self.clone()
        }
    }

    fn staged_flag(&self) -> bool {
        self.staged
            .as_ref()
            .is_some_and(|staged| staged.load(Ordering::SeqCst))
    }

    fn restore_staged_flag(&self, flag: bool) {
        if let Some(staged) = &self.staged {
            staged.store(flag, Ordering::SeqCst);
        }
    }

    pub fn publish(&self) {
        if self
            .staged
            .as_ref()
            .is_some_and(|staged| staged.swap(false, Ordering::SeqCst))
        {
            self.unblock_needed.notify_one();
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct StagedEvaluations {
    staged: Option<Arc<Mutex<std::collections::BTreeSet<EvaluationId>>>>,
}

impl StagedEvaluations {
    pub fn add(&self, evaluations: &[EvaluationId]) -> bool {
        let Some(staged) = &self.staged else {
            return false;
        };
        lock(staged).extend(evaluations.iter().copied());
        true
    }

    pub fn staged(&self) -> Self {
        Self {
            staged: Some(self.staged.clone().unwrap_or_default()),
        }
    }

    pub fn unstaged(&self) -> Self {
        Self { staged: None }
    }

    fn copy(&self) -> std::collections::BTreeSet<EvaluationId> {
        self.staged
            .as_ref()
            .map_or_else(Default::default, |staged| lock(staged).clone())
    }

    fn restore(&self, copy: std::collections::BTreeSet<EvaluationId>) {
        if let Some(staged) = &self.staged {
            *lock(staged) = copy;
        }
    }

    pub fn take(&self) -> Vec<EvaluationId> {
        self.staged.as_ref().map_or_else(Vec::new, |staged| {
            std::mem::take(&mut *lock(staged)).into_iter().collect()
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DependencyOutputSigningRequest {
    pub parent_build_derivation_ids_to_check_for_dependency_outputs_to_sign: HashSet<DerivationId>,
    pub dependency_derivation_ids_with_new_outputs: HashSet<DerivationId>,
    pub full_parent_build_check_requested: bool,
}

impl DependencyOutputSigningRequest {
    pub fn is_empty(&self) -> bool {
        !self.full_parent_build_check_requested
            && self
                .parent_build_derivation_ids_to_check_for_dependency_outputs_to_sign
                .is_empty()
            && self.dependency_derivation_ids_with_new_outputs.is_empty()
    }

    fn merge(&mut self, other: Self) {
        self.parent_build_derivation_ids_to_check_for_dependency_outputs_to_sign
            .extend(other.parent_build_derivation_ids_to_check_for_dependency_outputs_to_sign);
        self.dependency_derivation_ids_with_new_outputs
            .extend(other.dependency_derivation_ids_with_new_outputs);
        self.full_parent_build_check_requested |= other.full_parent_build_check_requested;
    }
}

#[derive(Clone, Debug, Default)]
pub struct DependencyOutputPublishRequests {
    pending: Arc<Mutex<DependencyOutputSigningRequest>>,
    staged: Option<Arc<Mutex<DependencyOutputSigningRequest>>>,
}

impl DependencyOutputPublishRequests {
    pub fn request(&self, sweep: &Notify, request: DependencyOutputSigningRequest) {
        if request.is_empty() {
            return;
        }

        match &self.staged {
            Some(staged) => lock(staged).merge(request),
            None => {
                lock(&self.pending).merge(request);
                sweep.notify_one();
            }
        }
    }

    pub fn staged(&self) -> Self {
        Self {
            staged: Some(self.staged.clone().unwrap_or_default()),
            ..self.clone()
        }
    }

    pub fn unstaged(&self) -> Self {
        Self {
            staged: None,
            ..self.clone()
        }
    }

    pub fn clone_staged_signing_request(&self) -> DependencyOutputSigningRequest {
        self.staged
            .as_ref()
            .map(|staged| lock(staged).clone())
            .unwrap_or_default()
    }

    pub fn restore_signing_request(&self, request: DependencyOutputSigningRequest) {
        if let Some(staged) = &self.staged {
            *lock(staged) = request;
        }
    }

    pub fn publish(&self, sweep: &Notify) {
        if let Some(staged) = &self.staged {
            let request = std::mem::take(&mut *lock(staged));
            if !request.is_empty() {
                lock(&self.pending).merge(request);
                sweep.notify_one();
            }
        }
    }

    pub fn drain_pending_requests(&self) -> DependencyOutputSigningRequest {
        std::mem::take(&mut *lock(&self.pending))
    }

    pub fn put_back_unfinished_requests_without_waking_sweep(
        &self,
        unfinished: DependencyOutputSigningRequest,
    ) {
        lock(&self.pending).merge(unfinished);
    }
}

const MAX_QUEUED_STORE_HASH_WRITE_TRIES: u32 = 5;

#[derive(Clone, Debug, Default)]
pub struct AlreadyStoredPushCacheQueryStorePathHashesByProject(
    Arc<Mutex<HashMap<ProjectId, HashMap<String, u32>>>>,
);

impl AlreadyStoredPushCacheQueryStorePathHashesByProject {
    pub fn enqueue_store_path_hashes_for_project(
        &self,
        wake: &Notify,
        project: ProjectId,
        hashes: impl IntoIterator<Item = String>,
    ) {
        let mut hashes = hashes.into_iter().peekable();
        if hashes.peek().is_none() {
            return;
        }
        let mut queued = lock(&self.0);
        let tries_by_hash = queued.entry(project).or_default();
        for hash in hashes {
            tries_by_hash.entry(hash).or_insert(0);
        }
        drop(queued);
        wake.notify_one();
    }

    pub fn list_projects_with_queued_store_path_hashes(&self) -> Vec<ProjectId> {
        lock(&self.0).keys().copied().collect()
    }

    pub fn take_queued_store_path_hashes(&self, project: ProjectId) -> TakenPushHashesGuard {
        TakenPushHashesGuard {
            queue: self.clone(),
            project,
            tries_by_hash: lock(&self.0).remove(&project).unwrap_or_default(),
        }
    }
}

#[must_use]
#[derive(Debug)]
pub struct TakenPushHashesGuard {
    queue: AlreadyStoredPushCacheQueryStorePathHashesByProject,
    project: ProjectId,
    tries_by_hash: HashMap<String, u32>,
}

impl TakenPushHashesGuard {
    pub fn hashes(&self) -> HashSet<String> {
        self.tries_by_hash.keys().cloned().collect()
    }

    pub(crate) fn remove_written_hashes(&mut self, written: &[String]) {
        for hash in written {
            self.tries_by_hash.remove(hash);
        }
    }
}

impl Drop for TakenPushHashesGuard {
    fn drop(&mut self) {
        let (retried, dropped): (Vec<_>, Vec<_>) = std::mem::take(&mut self.tries_by_hash)
            .into_iter()
            .map(|(hash, tries)| (hash, tries + 1))
            .partition(|(_, tries)| *tries < MAX_QUEUED_STORE_HASH_WRITE_TRIES);
        if !dropped.is_empty() {
            tracing::warn!(
                project = %self.project,
                count = dropped.len(),
                "Dropped pushed store paths after repeated errors. A later push of these paths can add them to the cache again."
            );
        }
        if !retried.is_empty() {
            lock(&self.queue.0)
                .entry(self.project)
                .or_default()
                .extend(retried);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

const HOLD_ROW_DELETE_ATTEMPTS: u32 = 6;

#[derive(Clone, Debug, Default)]
pub struct HeldEvaluations {
    counts: Arc<Mutex<HashMap<EvaluationId, usize>>>,
    write_lock: Arc<tokio::sync::Mutex<()>>,
}

#[must_use]
#[derive(Debug)]
pub struct Hold {
    held: HeldEvaluations,
    evaluation: EvaluationId,
    db: WorkerDb,
    server_instance: ServerInstanceId,
    shutdown: Shutdown,
}

impl Drop for Hold {
    fn drop(&mut self) {
        if !self.held.release(self.evaluation) {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let (held, evaluation, db, server_instance) = (
            self.held.clone(),
            self.evaluation,
            self.db.clone(),
            self.server_instance,
        );
        let shutdown = self.shutdown.clone();
        self.shutdown.spawn(async move {
            let mut retry_delay = std::time::Duration::from_millis(500);
            for attempt in 1..=HOLD_ROW_DELETE_ATTEMPTS {
                {
                    let _write = held.write_lock.lock().await;
                    if held.is_held_in_memory(evaluation) {
                        return;
                    }
                    match crate::evaluation_hold_queries::delete_evaluation_hold(
                        &db,
                        evaluation,
                        server_instance,
                    )
                    .await
                    {
                        Ok(()) => return,
                        Err(e) if attempt == HOLD_ROW_DELETE_ATTEMPTS => {
                            tracing::warn!(error = %e, %evaluation, "All attempts to remove the evaluation hold failed. Other server instances leave the evaluation open until the shutdown of this instance.");
                            return;
                        }
                        Err(e) => {
                            tracing::debug!(error = %e, %evaluation, attempt, "retrying the evaluation hold delete");
                        }
                    }
                }
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = tokio::time::sleep(retry_delay) => {}
                }
                retry_delay *= 2;
            }
        });
    }
}

impl HeldEvaluations {
    pub fn is_held_in_memory(&self, evaluation: EvaluationId) -> bool {
        self.held().contains_key(&evaluation)
    }

    fn release(&self, evaluation: EvaluationId) -> bool {
        if let Entry::Occupied(mut count) = self.held().entry(evaluation) {
            *count.get_mut() -= 1;
            if *count.get() == 0 {
                count.remove();
                return true;
            }
        }
        false
    }

    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<EvaluationId, usize>> {
        self.counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Wakeups {
    pub postgres_notify: crate::notifications::Listener,
    pub eval_assign: Arc<Notify>,
    pub run_cache_maintenance_now: Arc<Notify>,
    pub last_early_cleanup_start: Arc<Mutex<Option<Instant>>>,
    pub run_storage_maintenance_now: Arc<Notify>,
    pub run_signature_sweep_now: Arc<Notify>,
    pub run_signature_backfill_now: Arc<Notify>,
    pub run_signature_placeholder_insert_now: Arc<Notify>,
    pub create_untracked_repository_tasks: Arc<Notify>,
}

const MIN_CLEANUP_INTERVAL: Duration = Duration::from_secs(600);

impl Wakeups {
    pub fn start_cleanup_if_storage_low(&self, free_bytes: i64, limit_gb: u32) {
        if free_bytes >= crate::caches::capacity::min_free_bytes(limit_gb) {
            return;
        }
        let mut last_start = self
            .last_early_cleanup_start
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last_start.is_none_or(|at| at.elapsed() >= MIN_CLEANUP_INTERVAL) {
            *last_start = Some(Instant::now());
            self.run_cache_maintenance_now.notify_one();
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct DbMemory {
    pub probe_requests: ProbeRequests,
    pub startable_set: StartableSet,
    pub derivation_dependencies: DependencyGraph,
    pub held_evaluations: HeldEvaluations,
    pub dependency_output_publish_requests: DependencyOutputPublishRequests,
    pub session_lock_task: crate::fleet_pass::SessionLockTask,
    pub build_log_write_states: crate::status::build_log_upload::AttemptLogWriteStates,
    pub store_path_hashes_awaiting_unsigned_signature_placeholder:
        AlreadyStoredPushCacheQueryStorePathHashesByProject,
    pub skipped_builds: TransactionSkippedBuilds,
    pub parents_still_blocked: TransactionBlockedParents,
    pub changed_graph_evaluations: StagedEvaluations,
    pub commit_order_lock: Arc<tokio::sync::Mutex<()>>,
}

impl DbMemory {
    pub fn staged(&self) -> Self {
        Self {
            startable_set: self.startable_set.staged(),
            derivation_dependencies: self.derivation_dependencies.staged(),
            probe_requests: self.probe_requests.staged(),
            dependency_output_publish_requests: self.dependency_output_publish_requests.staged(),
            skipped_builds: self.skipped_builds.staged(),
            parents_still_blocked: self.parents_still_blocked.staged(),
            changed_graph_evaluations: self.changed_graph_evaluations.staged(),
            ..self.clone()
        }
    }

    pub fn unstaged(&self) -> Self {
        Self {
            startable_set: self.startable_set.unstaged(),
            derivation_dependencies: self.derivation_dependencies.unstaged(),
            probe_requests: self.probe_requests.unstaged(),
            dependency_output_publish_requests: self.dependency_output_publish_requests.unstaged(),
            skipped_builds: self.skipped_builds.unstaged(),
            parents_still_blocked: self.parents_still_blocked.unstaged(),
            changed_graph_evaluations: self.changed_graph_evaluations.unstaged(),
            ..self.clone()
        }
    }

    pub fn staged_memory_copy(&self) -> SavepointStagedMemory {
        SavepointStagedMemory {
            staged_startable_moves: self.startable_set.staged_moves(),
            probe_derivation_count: self.probe_requests.staged_derivation_count(),
            dependency_change_count: self.derivation_dependencies.staged_change_count(),
            dependency_output_signing_request: self
                .dependency_output_publish_requests
                .clone_staged_signing_request(),
            skipped_build_count: self.skipped_builds.staged_count(),
            parents_still_blocked: self.parents_still_blocked.staged_flag(),
            changed_graph_evaluations: self.changed_graph_evaluations.copy(),
        }
    }

    pub fn restore_staged_memory(&self, copy: SavepointStagedMemory) {
        self.startable_set
            .restore_staged_moves(copy.staged_startable_moves);
        self.probe_requests
            .truncate_staged_derivations(copy.probe_derivation_count);
        self.derivation_dependencies
            .truncate_staged_changes(copy.dependency_change_count);
        self.dependency_output_publish_requests
            .restore_signing_request(copy.dependency_output_signing_request);
        self.skipped_builds
            .truncate_staged(copy.skipped_build_count);
        self.parents_still_blocked
            .restore_staged_flag(copy.parents_still_blocked);
        self.changed_graph_evaluations
            .restore(copy.changed_graph_evaluations);
    }
}

#[derive(Debug)]
pub struct SavepointStagedMemory {
    staged_startable_moves: crate::scheduling::startable_set::StartableMoves,
    probe_derivation_count: usize,
    dependency_change_count: usize,
    dependency_output_signing_request: DependencyOutputSigningRequest,
    skipped_build_count: usize,
    parents_still_blocked: bool,
    changed_graph_evaluations: std::collections::BTreeSet<EvaluationId>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StepIsolation {
    OnTransaction,
    #[default]
    PerStepSavepoint,
}

#[derive(Clone, Debug)]
pub struct DbContext {
    pub worker_db: WorkerDb,
    pub web_db: WebDb,
    pub config: Arc<RuntimeConfig>,
    pub storage: StorageCtx,
    pub shutdown: Shutdown,
    pub server_instance_id: ServerInstanceId,
    pub events: gradient_types::EventBus,
    pub wake: Wakeups,
    pub memory: DbMemory,
    pub store_path_mapping: Arc<dyn StorePathMapping>,
    pub user_supplied_url_http_client: gradient_util::http::HttpClientForUserSuppliedUrls,
    pub step_isolation: StepIsolation,
}

impl DbContext {
    pub fn cache_mapper(&self, cache: CacheId) -> StorePathMapper {
        StorePathMapper::for_cache(Arc::clone(&self.store_path_mapping), cache)
    }

    pub async fn project_mapper(
        &self,
        project: ProjectId,
    ) -> Result<StorePathMapper, MappingError> {
        StorePathMapper::for_project(Arc::clone(&self.store_path_mapping), project).await
    }

    pub fn in_transaction(&self, tx: Arc<sea_orm::DatabaseTransaction>) -> DbContext {
        DbContext {
            worker_db: self.worker_db.in_transaction(tx),
            memory: self.memory.staged(),
            ..self.clone()
        }
    }

    pub fn detached(&self) -> DbContext {
        DbContext {
            worker_db: self.worker_db.detached(),
            memory: self.memory.unstaged(),
            step_isolation: StepIsolation::PerStepSavepoint,
            ..self.clone()
        }
    }

    pub async fn hold_evaluation(&self, evaluation: EvaluationId) -> Result<Hold, sea_orm::DbErr> {
        let held = &self.memory.held_evaluations;
        let _write = held.write_lock.lock().await;
        *held.held().entry(evaluation).or_default() += 1;
        let hold = Hold {
            held: held.clone(),
            evaluation,
            db: self.worker_db.detached(),
            server_instance: self.server_instance_id,
            shutdown: self.shutdown.clone(),
        };
        crate::evaluation_hold_queries::insert_evaluation_hold_ignore_existing(
            &hold.db,
            evaluation,
            self.server_instance_id,
        )
        .await?;
        Ok(hold)
    }

    pub async fn is_evaluation_held(
        &self,
        evaluation: EvaluationId,
    ) -> Result<bool, sea_orm::DbErr> {
        if self.memory.held_evaluations.is_held_in_memory(evaluation) {
            return Ok(true);
        }
        crate::evaluation_hold_queries::other_instance_holds_evaluation(
            &self.worker_db,
            evaluation,
            self.server_instance_id,
        )
        .await
    }

    pub async fn record(&self, event: impl Into<gradient_types::Event>) {
        let event = event.into();
        let name = event.name();
        if let Err(e) =
            crate::deliveries::events::record(&self.worker_db, &self.events, event).await
        {
            tracing::error!(error = %e, event = %name, "failed to record an event");
        }
    }

    pub async fn record_swept_if_removed(
        &self,
        pass: gradient_types::events::gc::Pass,
        removed: u64,
    ) {
        if removed > 0 {
            tracing::info!(?pass, removed, "Background GC pass removed items");
            self.record(gradient_types::events::gc::Swept { pass, removed })
                .await;
        }
    }

    pub fn request_signature_sweep_to_check_parent_build_derivations(
        &self,
        parent_builds: impl IntoIterator<Item = DerivationId>,
    ) {
        self.memory.dependency_output_publish_requests.request(
            &self.wake.run_signature_sweep_now,
            DependencyOutputSigningRequest {
                parent_build_derivation_ids_to_check_for_dependency_outputs_to_sign: parent_builds
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        );
    }

    pub fn request_parent_build_checks_for_dependency_derivations_with_fetchable_outputs(
        &self,
        dependencies: impl IntoIterator<Item = DerivationId>,
        parents_still_blocked: bool,
    ) {
        if parents_still_blocked {
            self.memory.parents_still_blocked.mark_unblock_needed();
        }
        self.memory.dependency_output_publish_requests.request(
            &self.wake.run_signature_sweep_now,
            DependencyOutputSigningRequest {
                dependency_derivation_ids_with_new_outputs: dependencies.into_iter().collect(),
                ..Default::default()
            },
        );
    }

    pub fn queue_request_signature_sweep_to_check_all_parent_builds(&self) {
        self.memory.dependency_output_publish_requests.request(
            &self.wake.run_signature_sweep_now,
            DependencyOutputSigningRequest {
                full_parent_build_check_requested: true,
                ..Default::default()
            },
        );
    }

    pub fn queue_store_path_hashes_for_unsigned_signature_placeholder_insertion(
        &self,
        project: ProjectId,
        hashes: impl IntoIterator<Item = String>,
    ) {
        self.memory
            .store_path_hashes_awaiting_unsigned_signature_placeholder
            .enqueue_store_path_hashes_for_project(
                &self.wake.run_signature_placeholder_insert_now,
                project,
                hashes,
            );
    }

    pub async fn record_evaluation_created(&self, eval: &gradient_types::MEvaluation) {
        self.wake.eval_assign.notify_one();
        if let Some(event) = crate::deliveries::events::evaluation_created(eval) {
            self.record(event).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn low_storage_starts_the_cleanup_once_per_interval() {
        use futures::FutureExt as _;
        const GB: i64 = 1024 * 1024 * 1024;
        let wake = Wakeups::default();
        let started = || {
            wake.run_cache_maintenance_now
                .notified()
                .now_or_never()
                .is_some()
        };

        wake.start_cleanup_if_storage_low(11 * GB, 100);
        wake.start_cleanup_if_storage_low(-GB, 0);
        assert!(!started(), "enough free storage or no limit");

        wake.start_cleanup_if_storage_low(9 * GB, 100);
        assert!(started(), "less than a tenth is free");

        wake.clone().start_cleanup_if_storage_low(GB, 100);
        assert!(!started(), "a clone waits for the interval");
    }

    fn publish_skipped_build(
        writer: &TransactionSkippedBuilds,
        transaction: &WriterTransactionGuard,
    ) {
        let staged = writer.staged();
        staged.add([DerivationId::now_v7()]);
        staged.publish(transaction);
    }

    #[test]
    fn a_skip_is_handed_over_only_when_a_transaction_of_the_other_writer_overlapped() {
        let (graph, record) = TransactionSkippedBuilds::new_skipped_build_pair();

        let alone = graph.start_transaction();
        publish_skipped_build(&graph, &alone);
        drop(alone);
        let earlier = record.start_transaction();
        drop(earlier);
        let after_other_finished = graph.start_transaction();
        publish_skipped_build(&graph, &after_other_finished);
        drop(after_other_finished);
        assert!(graph.take_committed().is_empty());

        let other_open = record.start_transaction();
        let while_other_open = graph.start_transaction();
        publish_skipped_build(&graph, &while_other_open);
        drop(while_other_open);
        assert_eq!(graph.take_committed().len(), 1);

        let other_finishes_during = graph.start_transaction();
        drop(other_open);
        publish_skipped_build(&graph, &other_finishes_during);
        drop(other_finishes_during);
        assert_eq!(graph.take_committed().len(), 1);

        let unpaired = TransactionSkippedBuilds::default();
        let transaction = unpaired.start_transaction();
        publish_skipped_build(&unpaired, &transaction);
        assert!(unpaired.take_committed().is_empty());
    }

    #[tokio::test]
    async fn an_evaluation_stays_held_for_other_instances_until_its_last_hold_drops() {
        let db = gradient_fixtures::shape::shape().into_database().await;
        let (holder, _) = crate::test_ctx::ctx(db.connection()).await;
        let (other, _) = crate::test_ctx::ctx(db.connection()).await;
        let evaluation = EvaluationId::now_v7();

        let first = holder.hold_evaluation(evaluation).await.expect("held");
        let second = holder.hold_evaluation(evaluation).await.expect("held");
        drop(first);
        let held_after_first_drop = other.is_evaluation_held(evaluation).await.expect("read");
        drop(second);
        holder
            .shutdown
            .cancel_and_drain(std::time::Duration::from_secs(5))
            .await;
        let held_after_last_drop = other.is_evaluation_held(evaluation).await.expect("read");
        drop((holder, other));
        db.finish().await;

        assert!(held_after_first_drop);
        assert!(!held_after_last_drop);
    }

    #[tokio::test]
    async fn a_leftover_hold_row_of_the_own_instance_holds_only_for_the_others() {
        let db = gradient_fixtures::shape::shape().into_database().await;
        let (holder, _) = crate::test_ctx::ctx(db.connection()).await;
        let (other, _) = crate::test_ctx::ctx(db.connection()).await;
        let evaluation = EvaluationId::now_v7();

        crate::evaluation_hold_queries::insert_evaluation_hold_ignore_existing(
            &holder.worker_db,
            evaluation,
            holder.server_instance_id,
        )
        .await
        .expect("the hold is written");
        let held_for_holder = holder.is_evaluation_held(evaluation).await.expect("read");
        let held_for_other = other.is_evaluation_held(evaluation).await.expect("read");
        drop((holder, other));
        db.finish().await;

        assert!(!held_for_holder);
        assert!(held_for_other);
    }

    #[tokio::test]
    async fn a_probe_request_inside_a_transaction_waits_for_the_commit() {
        let requests = ProbeRequests::default();
        let mut inbox = requests.take_inbox().expect("a fresh channel has one");
        let wake = requests.wake();
        let derivation = DerivationId::now_v7();

        let transaction = requests.staged();
        transaction.send(vec![derivation]);
        assert!(
            inbox.try_recv().is_err(),
            "the probe must not read uncommitted rows"
        );

        transaction.publish();
        assert_eq!(inbox.try_recv().expect("published"), vec![derivation]);
        tokio::time::timeout(std::time::Duration::from_secs(1), wake.notified())
            .await
            .expect("the commit wakes the probe");
    }

    #[test]
    fn a_rolled_back_transaction_asks_the_probe_nothing() {
        let requests = ProbeRequests::default();
        let mut inbox = requests.take_inbox().expect("a fresh channel has one");

        requests.staged().send(vec![DerivationId::now_v7()]);
        requests.staged().publish();

        assert!(inbox.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_already_stored_push_cache_query_store_path_hashes_by_project_deduplicates_enqueues_notifies_wake_and_removes_project()
     {
        let queued = AlreadyStoredPushCacheQueryStorePathHashesByProject::default();
        let wake = Notify::new();
        let (project, other_project) = (ProjectId::now_v7(), ProjectId::now_v7());

        queued.enqueue_store_path_hashes_for_project(&wake, project, Vec::new());
        let empty_push_listed = queued.list_projects_with_queued_store_path_hashes();
        queued.enqueue_store_path_hashes_for_project(&wake, project, ["a".to_owned()]);
        queued.enqueue_store_path_hashes_for_project(
            &wake,
            project,
            ["a".to_owned(), "b".to_owned()],
        );
        queued.enqueue_store_path_hashes_for_project(&wake, other_project, ["c".to_owned()]);
        tokio::time::timeout(std::time::Duration::from_secs(1), wake.notified())
            .await
            .expect("a push wakes the placeholder pass");

        let taken = queued.take_queued_store_path_hashes(project);
        assert_eq!(
            (
                empty_push_listed,
                taken.hashes(),
                queued.list_projects_with_queued_store_path_hashes()
            ),
            (
                Vec::new(),
                HashSet::from(["a".to_owned(), "b".to_owned()]),
                vec![other_project]
            )
        );
    }

    #[tokio::test]
    async fn a_dependency_output_signing_request_waits_for_the_commit_and_a_rollback_drops_it() {
        let requests = DependencyOutputPublishRequests::default();
        let sweep = Notify::new();
        let parent_build = DerivationId::now_v7();
        let request = DependencyOutputSigningRequest {
            parent_build_derivation_ids_to_check_for_dependency_outputs_to_sign: HashSet::from([
                parent_build,
            ]),
            ..Default::default()
        };

        requests.staged().request(&sweep, request.clone());
        requests.staged().publish(&sweep);
        let rolled_back = requests.drain_pending_requests();

        let transaction = requests.staged();
        transaction.request(&sweep, request.clone());
        let before_commit = requests.drain_pending_requests();
        transaction.publish(&sweep);
        tokio::time::timeout(std::time::Duration::from_secs(1), sweep.notified())
            .await
            .expect("the commit wakes the signature sweep");

        assert_eq!(
            (
                rolled_back,
                before_commit,
                requests.drain_pending_requests()
            ),
            (
                DependencyOutputSigningRequest::default(),
                DependencyOutputSigningRequest::default(),
                request
            )
        );
    }
}
