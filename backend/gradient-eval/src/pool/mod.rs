/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod dependencies;
mod derivation_folder;
pub mod download;
mod driver;
pub mod fan_out;
mod live_thunks;
pub mod memory;
mod transport;
mod workers;

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::warn;

use crate::ipc::{AttrError, DiscoveryShard, FlakeEvalTarget, ResolvedItem};
use crate::nix_eval::EvalMode;

use self::fan_out::{
    DiscoveryCall, MAX_CRASH_ATTEMPTS, MedianListCallDurations, choose_evaluator_count,
    crashed_listing, discovery_calls, entry_point_of, pooled_fan_out,
};
use self::transport::{EvalErrorResponse, Listing, SpawnConfig};
use self::workers::{EvalWorkerPool, PooledEvalWorker};

pub use self::dependencies::{EvalDependencies, RefuseDependencies};
pub use self::derivation_folder::{
    FolderGcRootHolder, PendingDerivationFolder, remove_unused_folders,
};
pub use self::download::{DownloadSink, forward_nix_log};
pub use self::driver::run_eval_driver;
pub use self::fan_out::{CallStats, Discovery, FoundItems};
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
    cache_dir: String,
}

impl EvalPool {
    pub fn new(config: EvalPoolConfig) -> Arc<Self> {
        let thunks = Arc::new(LiveThunks::default());
        let workers = Arc::new(EvalWorkerPool::new(
            config.workers,
            config.max_rss,
            config.memory,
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
            thunks,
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
            cache_dir: config.cache_dir,
        })
    }

    pub fn workers(&self) -> usize {
        self.workers.max()
    }

    pub fn cache_dir(&self) -> &str {
        &self.cache_dir
    }

    pub fn live_thunks(&self) -> Arc<LiveThunks> {
        self.workers.live_thunks()
    }

    pub async fn release(&self) {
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
                false,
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
        let calls = discovery_calls(shards, &excludes, self.workers.max());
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
                false,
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
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut worker = self.workers.acquire_with_retries().await?;
            match worker
                .plan(eval_target.clone(), wildcards.clone(), dependencies)
                .await
            {
                Ok(planned) => return Ok(planned),
                Err(e) => {
                    worker.mark_dead();
                    if attempt >= MAX_CRASH_ATTEMPTS || !e.is::<EvalWorkerCrash>() {
                        return Err(e);
                    }
                    warn!(
                        error = %format!("{e:#}"),
                        "The evaluator crashed while it planned the evaluation. Trying again with a new process."
                    );
                }
            }
        }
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
        let calls = discovery_calls(shards, &excludes_of(wildcards), self.workers.max());
        self.run_calls(
            eval_target,
            calls,
            wildcards,
            run_overrides,
            dependencies,
            found,
            true,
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
        return_deferred: bool,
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
            let limit = self.workers.max();
            let idle_evaluators = self.workers.idle_count();
            let evaluator_count = |waiting: usize| {
                let durations = MedianListCallDurations::of(&lock(calls_seen));
                choose_evaluator_count(idle_evaluators, waiting, durations)
            };
            pooled_fan_out(limit, calls, evaluator_count, |call| async move {
                let (listing, call_stats) = self
                    .list_shard(eval_target, call, patterns, run_overrides, dependencies)
                    .await?;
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
                let crashed = call_stats.is_none();
                if let Some(call_stats) = call_stats {
                    lock(calls_seen).push(call_stats);
                }
                if return_deferred && !crashed {
                    lock(deferred).extend(listing.deferred);
                    return Ok(Vec::new());
                }

                Ok(discovery_calls(
                    listing.deferred,
                    excludes,
                    self.workers.max(),
                ))
            })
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
        eval_target: &FlakeEvalTarget,
        call: DiscoveryCall,
        patterns: &[String],
        run_overrides: Option<&str>,
        dependencies: &dyn EvalDependencies,
    ) -> Result<(Listing, Option<CallStats>)> {
        let mut attempt = 0;
        loop {
            let worker = self.workers.acquire_with_retries().await?;
            match self
                .list_once(
                    worker,
                    eval_target,
                    call.clone(),
                    patterns,
                    run_overrides,
                    dependencies,
                )
                .await
            {
                Ok((listing, stats)) => return Ok((listing, Some(stats))),
                Err(flake_error) if flake_error.is::<EvalErrorResponse>() => {
                    attempt += 1;
                    if attempt >= MAX_CRASH_ATTEMPTS {
                        return Err(flake_error);
                    }
                    warn!(
                        error = %format!("{flake_error:#}"),
                        "The evaluator failed to load the flake. Retry with a new process."
                    );
                }
                Err(crash) => {
                    attempt += 1;
                    if let Some(listing) = crashed_listing(&call, attempt, &crash) {
                        return Ok((listing, None));
                    }
                    if attempt >= MAX_CRASH_ATTEMPTS {
                        return Err(crash);
                    }
                }
            }
        }
    }

    async fn list_once(
        &self,
        mut worker: PooledEvalWorker,
        eval_target: &FlakeEvalTarget,
        call: DiscoveryCall,
        patterns: &[String],
        run_overrides: Option<&str>,
        dependencies: &dyn EvalDependencies,
    ) -> Result<(Listing, CallStats)> {
        let pattern = call.wildcards.first().cloned().unwrap_or_default();
        let bucket = entry_point_of(&pattern, patterns);
        let first_call = worker.is_fresh();
        let first_list_call = !worker.answered_list;
        let started = Instant::now();
        match worker
            .list(
                eval_target.clone(),
                call.wildcards,
                call.only,
                run_overrides.map(str::to_owned),
                dependencies,
            )
            .await
        {
            Ok(mut listing) => {
                let rss = worker.rss_bytes();
                let stats = listing.stats.take();
                if let Some(delta) = stats {
                    self.workers
                        .live_thunks()
                        .commit(worker.spawned_pid(), delta.nr_thunks);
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
                        first_list_call,
                        stats,
                        eval_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        attrs,
                        rss,
                    },
                ))
            }
            Err(e) => {
                self.workers.live_thunks().forget(worker.spawned_pid());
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
        let mut worker = self.workers.acquire_with_retries().await?;
        let computed = worker
            .compute_flake_lock(eval_target.clone(), updated_inputs, dependencies)
            .await;
        if computed.is_err() {
            worker.mark_dead();
        }
        computed
    }

    pub async fn fingerprint(&self, eval_target: &FlakeEvalTarget) -> Result<Option<String>> {
        let mut worker = self.workers.acquire_with_retries().await?;
        match worker.fingerprint(eval_target.clone()).await {
            Ok(v) => Ok(v),
            Err(e) => {
                worker.mark_dead();
                Err(e)
            }
        }
    }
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
        crashing_worker, replying_worker, replying_worker_sequence, replying_worker_times,
        silent_worker,
    };

    fn pool(workers: usize) -> Arc<EvalPool> {
        EvalPool::new(EvalPoolConfig {
            workers,
            max_rss: u64::MAX,
            memory: MemoryGuard::None,
            cache_dir: String::new(),
            trace_dir: None,
            metrics: false,
            fetch_through_parent: false,
            request_timeout: None,
            daemon_socket_path: None,
            drv_in_ram: false,
        })
    }

    #[tokio::test]
    async fn no_folder_when_drv_in_ram_false() {
        assert!(pool(1).workers.pending_evaluator_folder().is_none());
    }

    #[tokio::test]
    async fn first_list_call_reported_after_plan() {
        let pool = pool(1);
        pool.workers.push_for_test(replying_worker_sequence(
            &[
                EvalResponse::PlanOk {
                    shards: vec![python_set(), python_set()],
                    errors: vec![],
                },
                listed(&["a"], vec![]),
                listed(&["b"], vec![]),
            ],
            "plan-then-two-lists",
        ));

        let discovery = pool
            .list_shards(
                &placeholder_repo_eval_target(),
                vec![],
                None,
                &RefuseDependencies("the test"),
                &|_| {},
            )
            .await
            .expect("list");

        let first_lists: Vec<bool> = discovery
            .calls
            .iter()
            .map(|call| call.first_list_call)
            .collect();
        assert_eq!(first_lists, vec![true, false]);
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
        for tag in ["load-error-1", "load-error-2"] {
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
                vec!["hydraJobs.a".into()],
                &RefuseDependencies("the test"),
                &|_| {},
            )
            .await;

        let error = failed.err().expect("the whole flake fails");
        assert_eq!(error.to_string(), "eval worker: syntax error");
        assert_eq!(pool.workers.idle_count(), 0);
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
