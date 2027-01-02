/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod available_resources;
pub mod dependencies;
mod derivation_folder;
pub mod download;
mod driver;
pub mod fan_out;
mod live_thunks;
pub mod memory;
mod subprocess_admission;
mod transport;
mod workers;

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::warn;

use crate::ipc::{
    AttrError, DependencyDescriptionQuery, DerivationMetaReport, DiscoveryShard, FlakeEvalTarget,
    ResolvedItem,
};
use crate::nix_eval::EvalMode;
use crate::wildcard_walk::{parse_pattern, segments_to_pattern};

use self::fan_out::{
    CallRetryState, DiscoveryCall, EvalDependencyWaits, EvaluationCallDurations,
    MAX_CRASH_ATTEMPTS, PausedDuration, RunningListCall, choose_next_call,
    count_attributes_at_first_wildcard, crashed_listing, discovery_calls, entry_point_of,
    pooled_fan_out,
};
use self::transport::{EvalErrorResponse, Listing, MemoryGuardKillError, SpawnConfig};
use self::workers::{EvalWorkerPool, PooledEvalWorker};

pub use self::available_resources::{AvailableMemoryReader, own_cgroup_cpu_time_micros};
pub use self::dependencies::{EvalDependencies, RefuseDependencies};
pub use self::derivation_folder::{
    FolderGcRootHolder, PendingDerivationFolder, remove_unused_folders,
};
pub use self::download::{DownloadSink, forward_nix_log};
pub use self::driver::run_eval_driver;
pub use self::fan_out::{CallStats, Discovery, FoundItems, INITIAL_EVALUATOR_COUNT};
pub use self::live_thunks::LiveThunks;
pub use self::memory::{MemoryGuard, memory_guard_bytes, min_free_ram_guard, total_memory_bytes};
pub use self::transport::{EvalWorker, EvalWorkerCrash};
pub use self::workers::default_workers;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone)]
pub struct EvalPoolConfig {
    pub workers: usize,
    pub max_rss: u64,
    pub memory: MemoryGuard,
    pub cache_dir: String,
    pub trace_dir: Option<String>,
    pub metrics: bool,
    pub fetch_through_parent: bool,
    pub request_timeout: Option<Duration>,
    pub daemon_socket_path: Option<String>,
    pub drv_in_ram: bool,
}

#[derive(Debug)]
pub struct EvalPool {
    workers: Arc<EvalWorkerPool>,
    memory_guard: MemoryGuard,
    cache_dir: String,
    thunks: Arc<LiveThunks>,
}

impl Drop for EvalPool {
    fn drop(&mut self) {
        let idle = self
            .workers
            .take_idle_evaluators(|worker| Arc::ptr_eq(&worker.thunks, &self.thunks));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            for worker in idle {
                runtime.spawn(worker.shutdown());
            }
        }
    }
}

impl EvalPool {
    pub fn new(config: EvalPoolConfig) -> Arc<Self> {
        let workers = Arc::new(EvalWorkerPool::new(
            config.workers,
            config.max_rss,
            SpawnConfig {
                cache_dir: config.cache_dir.clone(),
                trace_dir: config.trace_dir,
                metrics: config.metrics,
                fetch_through_parent: config.fetch_through_parent,
                daemon_socket_path: config.daemon_socket_path,
                eval_mode: EvalMode::PureEvalOn,
                remove_worker_credentials: false,
                request_timeout: config.request_timeout,
            },
            config.drv_in_ram,
        ));
        if tokio::runtime::Handle::try_current().is_ok() {
            let guard = config.memory;
            let weak = Arc::downgrade(&workers);
            #[expect(
                clippy::disallowed_methods,
                reason = "a Weak on the pool, ending with it"
            )]
            tokio::spawn(workers::reap_loop(weak, guard));
            #[expect(
                clippy::disallowed_methods,
                reason = "a Weak on the pool, ending with it"
            )]
            tokio::spawn(workers::stop_idle_evaluators(Arc::downgrade(&workers)));
        }
        Arc::new(Self {
            workers,
            memory_guard: config.memory,
            cache_dir: config.cache_dir,
            thunks: Arc::default(),
        })
    }

    pub fn new_handle_with_own_thunk_count(&self) -> Arc<Self> {
        Arc::new(Self {
            workers: Arc::clone(&self.workers),
            memory_guard: self.memory_guard,
            cache_dir: self.cache_dir.clone(),
            thunks: Arc::default(),
        })
    }

    #[cfg(any(test, feature = "test-functions"))]
    pub fn start_idle_for_test(&self, command: tokio::process::Command) -> Result<()> {
        self.workers
            .push_for_test(transport::EvalWorker::from_command(command)?);
        Ok(())
    }

    pub fn workers(&self) -> usize {
        self.workers.max()
    }

    pub fn cache_dir(&self) -> &str {
        &self.cache_dir
    }

    pub fn live_thunks(&self) -> Arc<LiveThunks> {
        Arc::clone(&self.thunks)
    }

    pub async fn release(&self) {
        self.workers.release_idle_for_evaluation(&self.thunks).await;
    }

    pub async fn release_all_idle_evaluators(&self) {
        self.workers.release_idle().await;
    }

    pub async fn shutdown(&self) {
        self.workers.shutdown().await;
    }

    /// A `List` per attribute. Used when every pattern is concrete, where a discovery walk of the
    /// siblings costs orders of magnitude more than the evaluation itself.
    pub async fn list_attrs(
        &self,
        eval_target: &FlakeEvalTarget,
        attrs: Vec<String>,
        dependencies: &dyn EvalDependencies,
        found: FoundItems<'_>,
    ) -> Result<Discovery> {
        let requested = attrs.clone();
        let listed = Mutex::new(HashSet::<String>::new());
        let recording = |items: Vec<ResolvedItem>| {
            lock(&listed).extend(items.iter().map(|item| item.attr.clone()));
            found(items);
        };
        let calls: Vec<DiscoveryCall> = attrs
            .into_iter()
            .map(|attr| DiscoveryCall {
                wildcards: vec![attr],
                only: None,
                names_reused: false,
                retry_state: CallRetryState::default(),
            })
            .collect();
        let mut discovery = self
            .run_calls(
                eval_target,
                calls,
                &requested,
                None,
                dependencies,
                &recording,
                usize::MAX,
            )
            .await?;

        let listed = listed.into_inner().unwrap_or_default();
        for attr in requested {
            let reported = discovery.errors.iter().any(|error| error.attr == attr);
            if !listed.contains(&attr) && !reported {
                discovery.errors.push(AttrError {
                    message: format!("target '{attr}' matched no derivations in the flake"),
                    attr,
                });
            }
        }
        discovery.errors.sort_unstable();
        Ok(discovery)
    }

    /// Plan, then list every shard over the pool, splitting crashed batches.
    pub async fn list_shards(
        &self,
        eval_target: &FlakeEvalTarget,
        wildcards: Vec<String>,
        run_overrides: Option<&str>,
        dependencies: &dyn EvalDependencies,
        found: FoundItems<'_>,
    ) -> Result<Discovery> {
        let (shards, plan_errors) = self
            .plan(eval_target, wildcards.clone(), dependencies)
            .await?;
        let excludes = excludes_of(&wildcards);
        let calls = discovery_calls(shards, &excludes, self.workers.max(), 1);
        tracing::info!(
            calls = calls.len(),
            pool = self.workers.max(),
            "discovery split into shard batches"
        );

        let mut discovery = self
            .run_calls(
                eval_target,
                calls,
                &wildcards,
                run_overrides,
                dependencies,
                found,
                usize::MAX,
            )
            .await?;
        discovery.errors.extend(plan_errors);
        discovery.errors.sort_unstable();
        discovery.errors.dedup();
        Ok(discovery)
    }

    pub async fn plan(
        &self,
        eval_target: &FlakeEvalTarget,
        wildcards: Vec<String>,
        dependencies: &dyn EvalDependencies,
    ) -> Result<(Vec<DiscoveryShard>, Vec<AttrError>)> {
        let wildcards = &wildcards;
        self.run_request(eval_target, &wildcards.join(" "), |mut worker| async move {
            worker
                .plan(eval_target.clone(), wildcards.clone(), dependencies)
                .await
                .inspect_err(|_| worker.mark_dead())
        })
        .await
    }

    pub async fn dependency_descriptions(
        &self,
        eval_target: &FlakeEvalTarget,
        query: DependencyDescriptionQuery,
        dependencies: &dyn EvalDependencies,
    ) -> Result<Vec<DerivationMetaReport>> {
        let query = &query;
        let attribute_paths = query.attribute_paths.join(" ");
        self.run_request(eval_target, &attribute_paths, |mut worker| async move {
            worker
                .dependency_descriptions(eval_target.clone(), query.clone(), dependencies)
                .await
                .inspect_err(|_| worker.mark_dead())
        })
        .await
    }

    async fn run_request<T, F>(
        &self,
        eval_target: &FlakeEvalTarget,
        attribute_paths: &str,
        request: impl Fn(PooledEvalWorker) -> F,
    ) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        let mut retry_state = CallRetryState::default();
        let mut paused_duration = PausedDuration::default();
        loop {
            let worker = self
                .workers
                .acquire_with_retries(&self.thunks, Some((eval_target, None)))
                .await?;
            match request(worker).await {
                Ok(answer) => return Ok(answer),
                Err(e) => {
                    if !e.is::<EvalWorkerCrash>() {
                        return Err(e);
                    }
                    self.record_attempt_failure(
                        attribute_paths,
                        &e,
                        &mut retry_state,
                        &mut paused_duration,
                    );
                    if retry_state.crash_count >= MAX_CRASH_ATTEMPTS {
                        return Err(e);
                    }
                    warn!(
                        error = %format!("{e:#}"),
                        "The evaluator crashed. Trying again with a new process."
                    );
                    if let Some(at) = retry_state.retry_not_before {
                        tokio::time::sleep_until(at).await;
                    }
                }
            }
        }
    }

    fn record_attempt_failure(
        &self,
        attr: &str,
        failure: &anyhow::Error,
        retry_state: &mut CallRetryState,
        paused_duration: &mut PausedDuration,
    ) {
        let retry_pause = failure
            .is::<MemoryGuardKillError>()
            .then(|| {
                retry_state.pause_after_memory_kill(
                    self.memory_guard,
                    self.workers.in_use_count() > 0,
                    paused_duration,
                )
            })
            .flatten();
        match retry_pause {
            None => retry_state.crash_count += 1,
            Some(Duration::ZERO) => {}
            Some(pause) => warn!(
                attr,
                pause_seconds = pause.as_secs(),
                "The memory guard killed the evaluator. Trying again after a pause."
            ),
        }
        retry_state.retry_not_before = retry_pause.map(|pause| tokio::time::Instant::now() + pause);
    }

    pub async fn list_given(
        &self,
        eval_target: &FlakeEvalTarget,
        shards: Vec<DiscoveryShard>,
        wildcards: &[String],
        run_overrides: Option<&str>,
        dependencies: &dyn EvalDependencies,
        found: FoundItems<'_>,
    ) -> Result<Discovery> {
        let local_list_max_names = shards
            .iter()
            .map(|shard| shard.attribute_count().saturating_sub(1))
            .max()
            .unwrap_or_default();
        let calls = discovery_calls(shards, &excludes_of(wildcards), self.workers.max(), 1);
        self.run_calls(
            eval_target,
            calls,
            wildcards,
            run_overrides,
            dependencies,
            found,
            local_list_max_names,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the fan-out is one call with its repository, overrides and sinks"
    )]
    async fn run_calls(
        &self,
        eval_target: &FlakeEvalTarget,
        calls: Vec<DiscoveryCall>,
        wildcards: &[String],
        run_overrides: Option<&str>,
        dependencies: &dyn EvalDependencies,
        found: FoundItems<'_>,
        local_list_max_names: usize,
    ) -> Result<Discovery> {
        let excludes = &excludes_of(wildcards);
        let patterns = &included_attribute_patterns(wildcards);
        let listed_attrs = Mutex::new(HashSet::<String>::new());
        let warnings = Mutex::new(Vec::<String>::new());
        let errors = Mutex::new(Vec::<AttrError>::new());
        let calls_seen = Mutex::new(Vec::<CallStats>::new());
        let deferred = Mutex::new(Vec::<DiscoveryShard>::new());
        {
            let (listed_attrs, warnings, errors, calls_seen, deferred) =
                (&listed_attrs, &warnings, &errors, &calls_seen, &deferred);
            let flake_load_pending = calls.len().min(self.workers.max()) > INITIAL_EVALUATOR_COUNT
                && !self
                    .workers
                    .has_idle_worker_with_flake(&self.thunks, eval_target);
            let inputs = &ListInputs {
                eval_target,
                patterns,
                run_overrides,
                dependencies,
                call_durations: Mutex::new(EvaluationCallDurations::new(
                    self.workers.idle_count_for_eval(&self.thunks),
                    flake_load_pending,
                )),
                paused_duration: Mutex::default(),
            };
            let evaluator_count = |waiting: &VecDeque<DiscoveryCall>| {
                let attributes = waiting
                    .iter()
                    .filter(|call| !call.retry_state.is_paused())
                    .map(DiscoveryCall::attribute_count)
                    .sum();
                lock(&inputs.call_durations).choose_evaluator_count(attributes)
            };
            pooled_fan_out(
                self.workers.max(),
                calls,
                evaluator_count,
                |waiting, running| {
                    let loaded = self.workers.idle_loaded_pattern_attrs(eval_target);
                    let required = lock(&inputs.call_durations).required_evaluator_count;
                    choose_next_call(waiting, &loaded, running < required)
                },
                |call| async move {
                    let (listing, call_stats) = match self.list_shard(inputs, call).await? {
                        CallAttempt::FinishedWithListing(listing, stats) => (listing, stats),
                        CallAttempt::Requeue(call) => return Ok(vec![call]),
                    };
                    let crashed = call_stats.is_none();
                    let (local, returned): (Vec<_>, Vec<_>) =
                        listing.deferred.into_iter().partition(|shard| {
                            crashed || shard.attribute_count() <= local_list_max_names
                        });
                    lock(deferred).extend(returned);
                    let next_calls = local
                        .into_iter()
                        .flat_map(|shard| {
                            let min_names =
                                count_attributes_at_first_wildcard(&listing.items, &shard.pattern);
                            discovery_calls(vec![shard], excludes, self.workers.max(), min_names)
                        })
                        .map(|call| DiscoveryCall {
                            names_reused: !crashed,
                            ..call
                        })
                        .collect();
                    let fresh: Vec<ResolvedItem> = {
                        let mut listed = lock(listed_attrs);
                        listing
                            .items
                            .into_iter()
                            .filter(|item| listed.insert(item.attr.clone()))
                            .collect()
                    };
                    found(fresh);
                    lock(warnings).extend(listing.warnings);
                    lock(errors).extend(listing.errors);
                    if let Some(call_stats) = call_stats {
                        lock(calls_seen).push(*call_stats);
                    }
                    Ok(next_calls)
                },
            )
            .await?;
        }

        let mut warnings = warnings.into_inner().unwrap_or_default();
        warnings.sort_unstable();
        warnings.dedup();
        let mut errors = errors.into_inner().unwrap_or_default();
        errors.sort_unstable();
        errors.dedup();
        Ok(Discovery::new(
            warnings,
            errors,
            calls_seen.into_inner().unwrap_or_default(),
            deferred.into_inner().unwrap_or_default(),
        ))
    }

    async fn list_shard(
        &self,
        inputs: &ListInputs<'_>,
        mut call: DiscoveryCall,
    ) -> Result<CallAttempt> {
        loop {
            let worker = self
                .workers
                .acquire_with_retries(
                    &self.thunks,
                    Some((inputs.eval_target, Some(call.pattern()))),
                )
                .await?;
            let failure = match self.list_once(worker, inputs, call.clone()).await {
                Ok((listing, stats)) => {
                    *lock(&inputs.paused_duration) = PausedDuration::default();
                    return Ok(CallAttempt::FinishedWithListing(
                        listing,
                        Some(Box::new(stats)),
                    ));
                }
                Err(failure) => failure,
            };
            let flake_load_failed = failure.is::<EvalErrorResponse>();
            if call.attribute_count() <= 1 || flake_load_failed {
                self.record_attempt_failure(
                    &call.attribute_path_or_pattern(),
                    &failure,
                    &mut call.retry_state,
                    &mut lock(&inputs.paused_duration),
                );
            }
            if !flake_load_failed
                && let Some(listing) =
                    crashed_listing(&call, call.retry_state.crash_count, &failure)
            {
                return Ok(CallAttempt::FinishedWithListing(listing, None));
            }
            if call.retry_state.crash_count >= MAX_CRASH_ATTEMPTS {
                return Err(failure);
            }
            if !flake_load_failed {
                call.names_reused = false;
                return Ok(CallAttempt::Requeue(call));
            }
            warn!(
                error = %format!("{failure:#}"),
                "The evaluator failed to load the flake. Retry with a new process."
            );
        }
    }

    async fn list_once(
        &self,
        mut worker: PooledEvalWorker,
        inputs: &ListInputs<'_>,
        call: DiscoveryCall,
    ) -> Result<(Listing, CallStats)> {
        let pattern = call.pattern().to_owned();
        let bucket = entry_point_of(&pattern, inputs.patterns);
        let first_call = worker.is_fresh();
        let load_flake_first = lock(&inputs.call_durations).take_flake_load_pending();
        let started = Instant::now();
        let listed = async {
            if load_flake_first {
                let mut siblings = parse_pattern(&pattern).1;
                if let Some(last) = siblings.last_mut() {
                    *last = "*".to_string();
                }
                worker
                    .plan(
                        inputs.eval_target.clone(),
                        vec![segments_to_pattern(&siblings)],
                        inputs.dependencies,
                    )
                    .await?;
            }
            let running = RunningListCall::start_list_call(
                &inputs.call_durations,
                worker.spawned_pid(),
                worker.is_flake_loaded(inputs.eval_target),
                !worker.has_evaluated_attribute(inputs.eval_target),
                &call,
            );
            let dependencies = EvalDependencyWaits {
                dependencies: inputs.dependencies,
                call_durations: &inputs.call_durations,
                pid: worker.spawned_pid(),
            };
            let listing = worker
                .list(
                    inputs.eval_target.clone(),
                    call.wildcards,
                    call.only,
                    inputs.run_overrides.map(str::to_owned),
                    &dependencies,
                )
                .await?;
            running.finish_and_record_duration(&listing);
            Ok(listing)
        }
        .await;
        match listed {
            Ok(mut listing) => {
                let rss = worker.rss_bytes();
                let pid = worker.spawned_pid();
                let peak = memory::reset_peak_rss_of_pid(pid).unwrap_or(rss);
                if !listing.items.is_empty() {
                    self.workers.remember_evaluator_process(pid, peak);
                }
                let stats = listing.stats.take();
                if let Some(delta) = stats {
                    self.thunks.commit(worker.spawned_pid(), delta.nr_thunks);
                }
                let attrs = listing
                    .items
                    .iter()
                    .filter_map(|item| item.cost.map(|cost| (item.attr.clone(), cost)))
                    .collect();
                Ok((
                    listing,
                    CallStats {
                        entry_point: bucket,
                        pattern,
                        first_call,
                        stats,
                        eval_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        attrs,
                        rss,
                    },
                ))
            }
            Err(e) => {
                self.thunks.forget(worker.spawned_pid());
                worker.mark_dead();
                Err(e)
            }
        }
    }

    pub async fn compute_flake_lock(
        &self,
        eval_target: &FlakeEvalTarget,
        updated_inputs: Vec<String>,
        dependencies: &dyn EvalDependencies,
    ) -> Result<String> {
        let mut worker = self
            .workers
            .acquire_with_retries(&self.thunks, None)
            .await?;
        let computed = worker
            .compute_flake_lock(eval_target.clone(), updated_inputs, dependencies)
            .await;
        if computed.is_err() {
            worker.mark_dead();
        }
        computed
    }

    pub async fn fingerprint(&self, eval_target: &FlakeEvalTarget) -> Result<Option<String>> {
        let mut worker = self
            .workers
            .acquire_with_retries(&self.thunks, None)
            .await?;
        match worker.fingerprint(eval_target.clone()).await {
            Ok(v) => Ok(v),
            Err(e) => {
                worker.mark_dead();
                Err(e)
            }
        }
    }
}

struct ListInputs<'a> {
    eval_target: &'a FlakeEvalTarget,
    patterns: &'a [String],
    run_overrides: Option<&'a str>,
    dependencies: &'a dyn EvalDependencies,
    call_durations: Mutex<EvaluationCallDurations>,
    paused_duration: Mutex<PausedDuration>,
}

enum CallAttempt {
    FinishedWithListing(Listing, Option<Box<CallStats>>),
    Requeue(DiscoveryCall),
}

fn excludes_of(wildcards: &[String]) -> Vec<String> {
    wildcards
        .iter()
        .filter(|w| w.starts_with('!'))
        .cloned()
        .collect()
}

fn included_attribute_patterns(wildcards: &[String]) -> Vec<String> {
    wildcards
        .iter()
        .filter(|w| !w.starts_with('!'))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{EvalResponse, placeholder_repo_eval_target};
    use crate::pool::workers::tests::{
        crashing_worker, eval_pool, fake_worker, replying_worker, replying_worker_sequence,
        replying_worker_times, silent_worker, sort_evaluator,
    };

    fn pool(workers: usize) -> Arc<EvalPool> {
        eval_pool(workers, MemoryGuard::None)
    }

    #[tokio::test]
    async fn no_folder_when_drv_in_ram_false() {
        assert!(pool(1).workers.pending_evaluator_folder().is_none());
    }

    fn listed(attrs: &[&str], deferred: Vec<DiscoveryShard>) -> EvalResponse {
        EvalResponse::ListOk {
            items: attrs
                .iter()
                .map(|attr| ResolvedItem {
                    attr: (*attr).into(),
                    drv_path: Some(format!("/nix/store/aaaa-{attr}.drv")),
                    licenses: vec![],
                    error: None,
                    cost: None,
                    exec: None,
                })
                .collect(),
            deferred,
            warnings: vec![],
            errors: vec![],
            stats: None,
        }
    }

    fn python_set() -> DiscoveryShard {
        DiscoveryShard {
            pattern: "legacyPackages.x86_64-linux.python3Packages.*".into(),
            only: Some(vec!["numpy".into()]),
        }
    }

    #[tokio::test]
    async fn a_plan_takes_the_idle_evaluator_with_its_flake_loaded() {
        let pool = pool(2);
        let target = placeholder_repo_eval_target();
        let planned = |shards| EvalResponse::PlanOk {
            shards,
            errors: vec![],
        };
        let mut own = sort_evaluator(&planned(vec![python_set()]), "plan-own-flake");
        own.record_loaded_patterns(&target, []);
        let other = fake_worker();
        while own.rss_bytes() <= other.rss_bytes() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        pool.workers.push_for_test(other);
        pool.workers.push_for_test(own);

        let dependencies = RefuseDependencies("the test");
        let plan = pool.plan(&target, vec![], &dependencies);
        let (shards, _) = tokio::time::timeout(Duration::from_secs(5), plan)
            .await
            .expect("the evaluator with the flake answers")
            .expect("plan");

        assert_eq!(shards, vec![python_set()]);
    }

    #[tokio::test]
    async fn the_end_of_an_evaluation_keeps_the_idle_evaluators_of_the_other() {
        let ended = pool(2);
        let running = ended.new_handle_with_own_thunk_count();
        let mut calls = Vec::new();
        for evaluation in [&ended, &running] {
            ended.workers.push_for_test(silent_worker());
            let worker = ended
                .workers
                .acquire_with_retries(&evaluation.thunks, None)
                .await
                .expect("acquire");
            calls.push(worker);
        }
        let kept_pid = calls[1].spawned_pid();
        drop(calls);

        ended.release().await;

        assert_eq!(ended.workers.idle_count(), 1);
        let next = running
            .workers
            .acquire_with_retries(&running.thunks, None)
            .await
            .expect("acquire");
        assert_eq!(next.spawned_pid(), kept_pid);
    }

    #[tokio::test]
    async fn a_failed_input_upload_ends_idle_evaluators() {
        let shared = pool(1);
        shared.workers.push_for_test(silent_worker());
        let handle = shared.new_handle_with_own_thunk_count();
        let evaluator_idle = tokio::sync::Notify::new();
        let evaluation = async {
            let handle = handle;
            let worker = handle
                .workers
                .acquire_with_retries(&handle.thunks, None)
                .await?;
            drop(worker);
            assert_eq!(handle.workers.idle_count(), 1);
            evaluator_idle.notify_one();
            std::future::pending::<Result<()>>().await
        };
        let upload = async {
            evaluator_idle.notified().await;
            Err::<(), _>(anyhow::anyhow!("the input upload failed"))
        };

        let failed = tokio::try_join!(evaluation, upload);

        assert!(failed.is_err());
        assert_eq!(shared.workers.idle_count(), 0);
    }

    #[tokio::test]
    async fn a_damaged_cache_file_ends_idle_evaluators_of_all_evaluations() {
        let failed = pool(2);
        let other = failed.new_handle_with_own_thunk_count();
        failed.workers.push_for_test(silent_worker());
        let worker = other
            .workers
            .acquire_with_retries(&other.thunks, None)
            .await
            .expect("acquire");
        drop(worker);
        assert_eq!(failed.workers.idle_count(), 1);

        failed.release_all_idle_evaluators().await;

        assert_eq!(failed.workers.idle_count(), 0);
    }

    #[tokio::test]
    async fn a_crash_while_planning_is_tried_again_but_a_nix_error_is_not() {
        let pool = pool(1);
        let target = placeholder_repo_eval_target();
        let plan = || pool.plan(&target, vec![], &RefuseDependencies("the test"));

        pool.workers.push_for_test(crashing_worker());
        let push_after_first_checkout = async {
            assert_eq!(pool.workers.idle_count(), 0);
            pool.workers.push_for_test(replying_worker(
                &EvalResponse::PlanOk {
                    shards: vec![python_set()],
                    errors: vec![],
                },
                "plan-after-crash",
            ));
        };
        let (planned, ()) = tokio::join!(plan(), push_after_first_checkout);
        assert_eq!(planned.expect("plan").0, vec![python_set()]);

        pool.workers.release_idle().await;
        pool.workers.push_for_test(replying_worker_times(
            &EvalResponse::Err {
                message: "syntax error".into(),
            },
            "plan-nix-error",
            1,
        ));
        let error = plan().await.expect_err("a Nix error ends the plan");
        assert_eq!(error.to_string(), "eval worker: syntax error");
    }

    #[tokio::test]
    async fn an_attribute_over_the_time_limit_fails_without_a_second_try() {
        let pool = pool(1);
        let mut silent = silent_worker();
        silent.request_timeout = Some(Duration::from_millis(100));
        pool.workers.push_for_test(silent);

        let discovery = pool
            .list_attrs(
                &placeholder_repo_eval_target(),
                vec!["hydraJobs.endless".into()],
                &RefuseDependencies("the test"),
                &|_| {},
            )
            .await
            .expect("only the attribute fails");

        assert_eq!(discovery.errors.len(), 1, "{:?}", discovery.errors);
        assert_eq!(discovery.errors[0].attr, "hydraJobs.endless");
        assert!(
            discovery.errors[0].message.contains("eval.request_timeout"),
            "{:?}",
            discovery.errors
        );
    }

    #[tokio::test]
    async fn a_flake_that_does_not_load_is_one_error_after_a_second_try() {
        let pool = pool(1);
        for tag in [
            "load-error-1",
            "load-error-2",
            "load-error-3",
            "load-error-4",
        ] {
            pool.workers.push_for_test(replying_worker(
                &EvalResponse::Err {
                    message: "syntax error".into(),
                },
                tag,
            ));
        }

        let failed = pool
            .list_attrs(
                &placeholder_repo_eval_target(),
                ["a", "b", "c"]
                    .map(|name| format!("hydraJobs.{name}"))
                    .into(),
                &RefuseDependencies("the test"),
                &|_| {},
            )
            .await;

        let error = failed.err().expect("the whole flake fails");
        assert_eq!(error.to_string(), "eval worker: syntax error");
        assert_eq!(pool.workers.idle_count(), 4 - 2, "loaded twice");
    }

    #[tokio::test]
    async fn list_given_returns_deferred_sets_instead_of_listing_them() {
        let pool = pool(1);
        pool.workers.push_for_test(replying_worker(
            &listed(&["legacyPackages.x86_64-linux.hello"], vec![python_set()]),
            "given-deferred",
        ));
        let given = DiscoveryShard {
            pattern: "legacyPackages.x86_64-linux.*".into(),
            only: Some(vec!["python3Packages".into()]),
        };

        let found = Mutex::new(Vec::new());
        let found_ref = &found;
        let discovery = pool
            .list_given(
                &placeholder_repo_eval_target(),
                vec![given],
                &[],
                None,
                &RefuseDependencies("the test"),
                &move |items| lock(found_ref).extend(items),
            )
            .await
            .expect("list");

        assert_eq!(discovery.deferred, vec![python_set()]);
        assert_eq!(lock(&found).len(), 1);
        assert_eq!(discovery.calls.len(), 1);
    }

    #[tokio::test]
    async fn list_given_lists_sets_smaller_than_the_shard_itself() {
        let pool = pool(1);
        pool.workers.push_for_test(replying_worker_sequence(
            &[
                listed(&[], vec![python_set()]),
                listed(&["legacyPackages.x86_64-linux.perlPackages.Moose"], vec![]),
                listed(
                    &["legacyPackages.x86_64-linux.python3Packages.numpy"],
                    vec![],
                ),
            ],
            "given-small-set",
        ));
        let given = DiscoveryShard {
            pattern: "legacyPackages.*.*".into(),
            only: Some(vec!["a".into(), "b".into()]),
        };

        let discovery = pool
            .list_given(
                &placeholder_repo_eval_target(),
                vec![given],
                &[],
                None,
                &RefuseDependencies("the test"),
                &|_| {},
            )
            .await
            .expect("list");

        assert!(discovery.deferred.is_empty(), "{:?}", discovery.deferred);
        assert_eq!(discovery.calls.len(), 3);
    }

    #[tokio::test]
    async fn the_first_evaluated_attribute_ends_the_startup_of_an_evaluator() {
        let pool = pool(1);
        pool.workers.push_for_test(replying_worker_sequence(
            &[
                listed(&[], vec![python_set()]),
                listed(
                    &["legacyPackages.x86_64-linux.python3Packages.numpy"],
                    vec![],
                ),
            ],
            "startup",
        ));

        let target = placeholder_repo_eval_target();
        for evaluated in [false, true] {
            pool.list_given(
                &target,
                vec![python_set()],
                &[],
                None,
                &RefuseDependencies("the test"),
                &|_| {},
            )
            .await
            .expect("list");

            let worker = pool.workers.acquire_with_retries(&pool.thunks, None).await;
            let worker = worker.expect("acquire");
            assert!(worker.is_flake_loaded(&target));
            assert_eq!(worker.has_evaluated_attribute(&target), evaluated);
        }
    }

    #[tokio::test]
    async fn an_evaluator_remembers_loaded_sets_but_no_single_attributes() {
        let pool = pool(1);
        let single = |attr: &str| DiscoveryShard {
            pattern: attr.into(),
            only: None,
        };
        pool.workers.push_for_test(replying_worker_sequence(
            &[listed(
                &["checks.a"],
                vec![python_set(), single("checks.b")],
            )],
            "remembered-sets",
        ));

        let target = placeholder_repo_eval_target();
        pool.list_given(
            &target,
            vec![single("checks.a")],
            &[],
            None,
            &RefuseDependencies("the test"),
            &|_| {},
        )
        .await
        .expect("list");

        assert_eq!(
            pool.workers.idle_loaded_pattern_attrs(&target),
            HashSet::from([python_set().pattern])
        );
    }

    #[tokio::test]
    async fn an_evaluator_finishes_its_loaded_set_before_the_next_one() {
        let set = |name: &str, names: &[&str]| DiscoveryShard {
            pattern: format!("checks.{name}.*"),
            only: Some(names.iter().map(|name| (*name).into()).collect()),
        };
        let pool = pool(1);
        pool.workers.push_for_test(replying_worker_sequence(
            &[
                EvalResponse::PlanOk {
                    shards: vec![
                        set("perl", &["a", "b", "c", "d", "e"]),
                        set("python", &["a"]),
                    ],
                    errors: vec![],
                },
                listed(&["checks.perl.a"], vec![set("perl", &["b"])]),
                listed(&["checks.perl.c"], vec![]),
                listed(&["checks.perl.e"], vec![]),
                listed(&["checks.perl.b"], vec![]),
                listed(&["checks.python.a"], vec![]),
            ],
            "loaded-set-first",
        ));

        let discovery = pool
            .list_shards(
                &placeholder_repo_eval_target(),
                vec!["checks.*.*".into()],
                None,
                &RefuseDependencies("the test"),
                &|_| {},
            )
            .await
            .expect("list");

        let patterns: Vec<&str> = discovery
            .calls
            .iter()
            .map(|call| call.pattern.as_str())
            .collect();
        assert_eq!(
            patterns,
            [
                "checks.perl.*",
                "checks.perl.*",
                "checks.perl.*",
                "checks.perl.*",
                "checks.python.*"
            ]
        );
    }

    #[tokio::test]
    async fn list_given_charges_walk_time_to_the_job_pattern() {
        let pool = pool(1);
        pool.workers.push_for_test(replying_worker(
            &listed(&["hydraJobs.perl.Moose"], vec![]),
            "given-pattern",
        ));
        let given = DiscoveryShard {
            pattern: "hydraJobs.perl.*".into(),
            only: Some(vec!["Moose".into()]),
        };

        let discovery = pool
            .list_given(
                &placeholder_repo_eval_target(),
                vec![given],
                &["hydraJobs.**".into(), "!hydraJobs.perl.broken".into()],
                None,
                &RefuseDependencies("the test"),
                &|_| {},
            )
            .await
            .expect("list");

        let buckets: Vec<&str> = discovery
            .calls
            .iter()
            .map(|call| call.entry_point.as_str())
            .collect();
        assert_eq!(buckets, vec!["hydraJobs.**"]);
    }

    #[tokio::test]
    async fn list_shards_still_lists_deferred_sets_locally() {
        let pool = pool(1);
        pool.workers.push_for_test(replying_worker_sequence(
            &[
                EvalResponse::PlanOk {
                    shards: vec![DiscoveryShard {
                        pattern: "legacyPackages.x86_64-linux.*".into(),
                        only: Some(vec!["python3Packages".into()]),
                    }],
                    errors: vec![],
                },
                listed(&["legacyPackages.x86_64-linux.hello"], vec![python_set()]),
                listed(
                    &["legacyPackages.x86_64-linux.python3Packages.numpy"],
                    vec![],
                ),
            ],
            "shards-deferred",
        ));

        let found = Mutex::new(Vec::new());
        let found_ref = &found;
        let discovery = pool
            .list_shards(
                &placeholder_repo_eval_target(),
                vec!["legacyPackages.x86_64-linux.*".into()],
                None,
                &RefuseDependencies("the test"),
                &move |items| lock(found_ref).extend(items),
            )
            .await
            .expect("list");

        assert!(discovery.deferred.is_empty());
        assert_eq!(lock(&found).len(), 2);
        assert_eq!(discovery.calls.len(), 2);
    }

    #[tokio::test]
    async fn concrete_attributes_are_listed_without_a_plan() {
        let pool = pool(1);
        pool.workers.push_for_test(replying_worker(
            &EvalResponse::ListOk {
                items: vec![ResolvedItem {
                    attr: "packages.x86_64-linux.hello".into(),
                    drv_path: Some("/nix/store/aaaa-hello.drv".into()),
                    licenses: vec![],
                    error: None,
                    cost: None,
                    exec: None,
                }],
                deferred: vec![],
                warnings: vec![],
                errors: vec![],
                stats: None,
            },
            "concrete-list",
        ));

        let found = Mutex::new(Vec::new());
        let found_ref = &found;
        let discovery = pool
            .list_attrs(
                &placeholder_repo_eval_target(),
                vec!["packages.x86_64-linux.hello".into()],
                &RefuseDependencies("the test"),
                &move |items| lock(found_ref).extend(items),
            )
            .await
            .expect("list");

        assert_eq!(lock(&found).len(), 1);
        assert!(discovery.errors.is_empty());
    }

    #[tokio::test]
    async fn each_listed_attribute_reports_its_own_cost() {
        let cost = |thunks| crate::stats::AttrCost {
            stats: crate::stats::StatsDelta {
                nr_thunks: thunks,
                ..Default::default()
            },
            eval_ms: thunks / 10,
        };
        let item = |attr: &str, thunks| ResolvedItem {
            attr: attr.into(),
            drv_path: Some(format!("/nix/store/aaaa-{attr}.drv")),
            licenses: vec![],
            error: None,
            cost: Some(cost(thunks)),
            exec: None,
        };
        let pool = pool(1);
        pool.workers.push_for_test(replying_worker(
            &EvalResponse::ListOk {
                items: vec![item("hydraJobs.a", 600), item("hydraJobs.b", 300)],
                deferred: vec![],
                warnings: vec![],
                errors: vec![],
                stats: Some(cost(1000).stats),
            },
            "costed-list",
        ));

        let discovery = pool
            .list_attrs(
                &placeholder_repo_eval_target(),
                vec!["hydraJobs.a".into()],
                &RefuseDependencies("the test"),
                &|_| {},
            )
            .await
            .expect("list");

        let charged: Vec<(&str, u64, u64)> = discovery
            .calls
            .iter()
            .flat_map(|call| &call.attrs)
            .map(|(attr, cost)| (attr.as_str(), cost.stats.nr_thunks, cost.eval_ms))
            .collect();
        assert_eq!(
            charged,
            vec![("hydraJobs.a", 600, 60), ("hydraJobs.b", 300, 30)]
        );
    }

    #[tokio::test]
    async fn every_pool_handle_counts_only_the_thunks_of_its_own_calls() {
        let listed_with_ticks = |running, finished: Option<u64>| {
            let delta = |nr_thunks| crate::stats::StatsDelta {
                nr_thunks,
                ..Default::default()
            };
            [
                EvalResponse::Stats {
                    delta: delta(running),
                },
                EvalResponse::ListOk {
                    items: vec![],
                    deferred: vec![],
                    warnings: vec![],
                    errors: vec![],
                    stats: finished.map(delta),
                },
            ]
        };
        let first = pool(1);
        let second = first.new_handle_with_own_thunk_count();
        first.workers.push_for_test(replying_worker_sequence(
            &[listed_with_ticks(2, Some(3)), listed_with_ticks(40, None)].concat(),
            "own-thunk-count",
        ));

        for handle in [&first, &second] {
            handle
                .list_attrs(
                    &placeholder_repo_eval_target(),
                    vec!["hydraJobs.a".into()],
                    &RefuseDependencies("the test"),
                    &|_| {},
                )
                .await
                .unwrap();
        }

        assert_eq!(first.live_thunks().total(), 3);
        assert_eq!(second.live_thunks().total(), 40);
    }

    #[tokio::test]
    async fn only_the_first_list_of_a_subprocess_is_a_first_call() {
        let pool = pool(1);
        pool.workers.push_for_test(replying_worker_times(
            &EvalResponse::ListOk {
                items: vec![],
                deferred: vec![],
                warnings: vec![],
                errors: vec![],
                stats: None,
            },
            "first-call",
            2,
        ));

        let discovery = pool
            .list_attrs(
                &placeholder_repo_eval_target(),
                vec!["hydraJobs.a".into(), "hydraJobs.b".into()],
                &RefuseDependencies("the test"),
                &|_| {},
            )
            .await
            .expect("list");

        let first_calls: Vec<bool> = discovery.calls.iter().map(|call| call.first_call).collect();
        assert_eq!(first_calls, vec![true, false]);
    }

    #[tokio::test]
    async fn a_concrete_attribute_that_matches_nothing_is_reported() {
        let pool = pool(1);
        pool.workers.push_for_test(replying_worker(
            &EvalResponse::ListOk {
                items: vec![],
                deferred: vec![],
                warnings: vec![],
                errors: vec![],
                stats: None,
            },
            "empty-list",
        ));

        let discovery = pool
            .list_attrs(
                &placeholder_repo_eval_target(),
                vec!["packages.x86_64-linux.nope".into()],
                &RefuseDependencies("the test"),
                &|_| {},
            )
            .await
            .expect("list");

        assert_eq!(discovery.errors.len(), 1, "{:?}", discovery.errors);
        assert_eq!(discovery.errors[0].attr, "packages.x86_64-linux.nope");
    }
}
