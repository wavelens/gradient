/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result, bail};
use futures::stream::{FuturesUnordered, StreamExt};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tracing::{debug, trace, warn};

use super::available_resources::AvailableMemoryReader;
use super::derivation_folder::{PendingDerivationFolder, new_folder_directories};
use super::live_thunks::LiveThunks;
use super::lock;
use super::memory::{
    MemoryGuard, REAP_COOLDOWN, REAPER_INTERVAL, count_evaluators_that_fit, pressured, rss_of_pid,
    victim,
};
use super::subprocess_admission::{EvaluatorInUseGuard, EvaluatorStartOrder};
use super::transport::{EvalWorker, EvalWorkerCrash, SpawnConfig};
use crate::ipc::FlakeEvalTarget;

const PRESSURE_BACKOFF: Duration = Duration::from_millis(200);

const START_RETRY_PAUSES: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(5)];

const IDLE_WORKER_LIFETIME: Duration = Duration::from_secs(5 * 60);

const PEAK_MEMORY_CALL_WINDOW: usize = 8;

#[derive(Debug)]
struct EvaluatorProcessMemory {
    pid: u32,
    peak_resident_bytes: u64,
    finished_calls_since_own_call: usize,
}

#[derive(Debug)]
pub(super) struct EvalWorkerPool {
    idle: Arc<Mutex<Vec<EvalWorker>>>,
    max: usize,
    max_rss: u64,
    spawn: SpawnConfig,
    shutting_down: Arc<AtomicBool>,
    live: Arc<Mutex<HashSet<u32>>>,
    allowed_by_memory: AtomicUsize,
    measured_evaluators: Mutex<Vec<EvaluatorProcessMemory>>,
    memory_wait_warning_logged: AtomicBool,
    start_order: Arc<EvaluatorStartOrder>,
    new_evaluator_folder: Option<Mutex<Weak<PendingDerivationFolder>>>,
}

impl EvalWorkerPool {
    pub(super) fn new(workers: usize, max_rss: u64, spawn: SpawnConfig, drv_in_ram: bool) -> Self {
        let max = workers.max(1);
        Self {
            idle: Arc::new(Mutex::new(Vec::new())),
            max,
            max_rss,
            spawn,
            shutting_down: Arc::new(AtomicBool::new(false)),
            live: Arc::new(Mutex::new(HashSet::new())),
            allowed_by_memory: AtomicUsize::new(usize::MAX),
            measured_evaluators: Mutex::default(),
            memory_wait_warning_logged: AtomicBool::new(false),
            start_order: Arc::default(),
            new_evaluator_folder: drv_in_ram.then(Mutex::default),
        }
    }

    pub(super) fn max(&self) -> usize {
        self.max
    }

    pub(super) fn live_pids(&self) -> Vec<u32> {
        lock(&self.live).iter().copied().collect()
    }

    pub(super) fn set_allowed_by_memory(&self, evaluators: usize) {
        self.allowed_by_memory.store(evaluators, Ordering::Relaxed);
        if evaluators >= self.max {
            self.memory_wait_warning_logged
                .store(false, Ordering::Relaxed);
        }
    }

    pub(super) fn remember_evaluator_process(&self, pid: u32, peak_resident_bytes: u64) {
        if peak_resident_bytes == 0 {
            return;
        }
        let mut measured = lock(&self.measured_evaluators);
        measured.retain(|evaluator| evaluator.pid != pid);
        for evaluator in measured.iter_mut() {
            evaluator.finished_calls_since_own_call += 1;
        }
        measured.push(EvaluatorProcessMemory {
            pid,
            peak_resident_bytes,
            finished_calls_since_own_call: 0,
        });
    }

    fn typical_process_bytes(&self, evaluators: &[(u32, u64)]) -> u64 {
        let calls_run_or_wait = self.start_order.has_in_use_or_waiting();
        let mut sizes: HashMap<u32, u64> = evaluators.iter().copied().collect();
        let mut measured = lock(&self.measured_evaluators);
        let is_recent = |evaluator: &EvaluatorProcessMemory| {
            calls_run_or_wait && evaluator.finished_calls_since_own_call < PEAK_MEMORY_CALL_WINDOW
        };
        measured.retain(|evaluator| is_recent(evaluator) || sizes.contains_key(&evaluator.pid));
        for evaluator in measured.iter().filter(|evaluator| is_recent(evaluator)) {
            let size = sizes.entry(evaluator.pid).or_default();
            *size = evaluator.peak_resident_bytes.max(*size);
        }
        let mut sizes: Vec<u64> = sizes.into_values().collect();
        sizes.sort_unstable_by(|a, b| b.cmp(a));
        let largest = sizes.first().copied().unwrap_or_default();
        let second = sizes.get(1).copied().unwrap_or_default();
        match measured.len() {
            0 => self.max_rss.max(second),
            1 => largest.min(self.max_rss.max(second)),
            _ => largest.min(2 * second),
        }
    }

    pub(super) fn in_use_count(&self) -> usize {
        self.start_order.in_use_count()
    }

    pub(super) async fn acquire_with_retries(
        &self,
        thunks: &Arc<LiveThunks>,
        pattern: Option<(&FlakeEvalTarget, Option<&str>)>,
    ) -> Result<PooledEvalWorker> {
        let mut acquired = self.acquire(thunks, pattern).await;
        for pause in START_RETRY_PAUSES {
            match &acquired {
                Err(error) if error.is::<EvalWorkerCrash>() => {
                    warn!(
                        error = %format!("{error:#}"),
                        "A new evaluator failed to start. Trying again after a pause."
                    );
                    tokio::time::sleep(pause).await;
                    acquired = self.acquire(thunks, pattern).await;
                }
                Ok(_) | Err(_) => break,
            }
        }
        acquired
    }

    async fn acquire(
        &self,
        thunks: &Arc<LiveThunks>,
        pattern: Option<(&FlakeEvalTarget, Option<&str>)>,
    ) -> Result<PooledEvalWorker> {
        let in_use = self.wait_for_start(thunks).await?;
        let mut worker = loop {
            let (evaluators_to_shutdown, candidate) = {
                let mut idle = lock(&self.idle);
                let evaluators_to_shutdown: Vec<EvalWorker> = idle
                    .extract_if(.., |worker| !self.can_use_worker_for_eval(worker, thunks))
                    .collect();
                let candidate = pick_loaded_idle_evaluator_by_memory(&idle, pattern)
                    .map(|at| idle.swap_remove(at));
                (evaluators_to_shutdown, candidate)
            };
            for worker in evaluators_to_shutdown {
                tokio::runtime::Handle::current().spawn(worker.shutdown());
            }
            match candidate {
                Some(mut w) => {
                    let pid = w.pid();
                    if w.is_alive() {
                        break w;
                    }
                    debug!(?pid, "discarding dead idle eval worker on checkout");
                    drop(w);
                }
                None => {
                    break EvalWorker::spawn(
                        &self.spawn,
                        Arc::clone(&self.live),
                        self.pending_evaluator_folder(),
                    )
                    .await
                    .context(EvalWorkerCrash("spawn fresh eval worker".into()))?;
                }
            }
        };

        worker.thunks = Arc::clone(thunks);
        Ok(PooledEvalWorker {
            worker: Some(worker),
            idle: Arc::clone(&self.idle),
            healthy: true,
            max_rss: self.max_rss,
            shutting_down: Arc::clone(&self.shutting_down),
            _in_use: in_use,
        })
    }

    pub(super) fn pending_evaluator_folder(&self) -> Option<Arc<PendingDerivationFolder>> {
        let mut current = lock(self.new_evaluator_folder.as_ref()?);
        if let Some(folder) = current
            .upgrade()
            .filter(|folder| !folder.needs_replacement())
        {
            return Some(folder);
        }
        let folder = Arc::new(PendingDerivationFolder::create_locked(
            &new_folder_directories(),
        )?);
        *current = Arc::downgrade(&folder);
        Some(folder)
    }

    async fn wait_for_start(&self, thunks: &Arc<LiveThunks>) -> Result<EvaluatorInUseGuard> {
        let waiting = self.start_order.wait_for_start(thunks);
        let mut next_memory_check = tokio::time::Instant::now();
        loop {
            let evaluator_place_freed = self.start_order.evaluator_place_freed();
            if self.shutting_down.load(Ordering::SeqCst) {
                bail!("The evaluator pool has shut down.");
            }
            let allowed = self.allowed_by_memory.load(Ordering::Relaxed);
            if let Some(in_use) = waiting.try_start_evaluator(allowed.min(self.max)) {
                return Ok(in_use);
            }
            if tokio::time::Instant::now() >= next_memory_check {
                if allowed < self.max && self.in_use_count() >= allowed {
                    if !lock(&self.measured_evaluators).is_empty()
                        && !self
                            .memory_wait_warning_logged
                            .swap(true, Ordering::Relaxed)
                    {
                        warn!(
                            "Not enough memory for all evaluators. New calls wait until a running evaluator finishes."
                        );
                    }
                    self.release_idle().await;
                }
                next_memory_check = tokio::time::Instant::now() + PRESSURE_BACKOFF;
            }
            let _ = tokio::time::timeout_at(next_memory_check, evaluator_place_freed).await;
        }
    }

    pub(super) async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.release_idle().await;
    }

    pub(super) async fn release_idle(&self) {
        self.shutdown_idle_evaluators(|_| true).await;
    }

    pub(super) async fn release_idle_for_evaluation(&self, thunks: &Arc<LiveThunks>) {
        self.shutdown_idle_evaluators(|worker| Arc::ptr_eq(&worker.thunks, thunks))
            .await;
    }

    async fn shutdown_idle_evaluators(&self, ends: impl Fn(&EvalWorker) -> bool) {
        let drained = self.take_idle_evaluators(ends);
        if drained.is_empty() {
            return;
        }
        debug!(count = drained.len(), "releasing idle eval workers");
        let mut tasks: FuturesUnordered<_> = drained.into_iter().map(|w| w.shutdown()).collect();
        while tasks.next().await.is_some() {}
    }

    pub(super) fn take_idle_evaluators(
        &self,
        ends: impl Fn(&EvalWorker) -> bool,
    ) -> Vec<EvalWorker> {
        lock(&self.idle)
            .extract_if(.., |worker| ends(worker))
            .collect()
    }

    fn take_idle_evaluator(&self, pid: u32) -> Option<EvalWorker> {
        let mut idle = lock(&self.idle);
        let at = idle.iter().position(|worker| worker.spawned_pid() == pid)?;
        Some(idle.swap_remove(at))
    }

    pub(super) fn idle_count(&self) -> usize {
        self.count_idle_workers_matching(|worker| !worker.needs_shutdown(self.max_rss))
    }

    pub(super) fn idle_count_for_eval(&self, evaluation: &Arc<LiveThunks>) -> usize {
        self.count_idle_workers_matching(|worker| self.can_use_worker_for_eval(worker, evaluation))
    }

    pub(super) fn has_idle_worker_with_flake(
        &self,
        evaluation: &Arc<LiveThunks>,
        eval_target: &FlakeEvalTarget,
    ) -> bool {
        self.count_idle_workers_matching(|worker| {
            worker.is_flake_loaded(eval_target) && self.can_use_worker_for_eval(worker, evaluation)
        }) > 0
    }

    pub(super) fn idle_loaded_pattern_attrs(
        &self,
        eval_target: &FlakeEvalTarget,
    ) -> HashSet<String> {
        lock(&self.idle)
            .iter()
            .filter_map(|worker| worker.loaded_wildcard_patterns(eval_target))
            .flatten()
            .cloned()
            .collect()
    }

    fn count_idle_workers_matching(&self, matches: impl Fn(&EvalWorker) -> bool) -> usize {
        lock(&self.idle)
            .iter()
            .filter(|worker| matches(worker))
            .count()
    }

    fn can_use_worker_for_eval(&self, worker: &EvalWorker, evaluation: &Arc<LiveThunks>) -> bool {
        !worker.needs_shutdown(self.max_rss)
            && (Arc::ptr_eq(&worker.thunks, evaluation)
                || !worker.needs_derivation_folder_replacement())
    }

    #[cfg(test)]
    pub(super) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    #[cfg(any(test, feature = "test-functions"))]
    pub(super) fn push_for_test(&self, worker: EvalWorker) {
        lock(&self.idle).push(worker);
    }
}

fn pick_loaded_idle_evaluator_by_memory(
    idle: &[EvalWorker],
    pattern: Option<(&FlakeEvalTarget, Option<&str>)>,
) -> Option<usize> {
    idle.iter()
        .enumerate()
        .min_by_key(|(_, worker)| {
            let loaded_patterns = pattern.and_then(|(eval_target, pattern)| {
                let patterns = worker.loaded_wildcard_patterns(eval_target)?;
                Some(pattern.is_some_and(|pattern| patterns.contains(pattern)))
            });
            (Reverse(loaded_patterns), worker.rss_bytes())
        })
        .map(|(at, _)| at)
}

#[derive(Debug, PartialEq, Eq)]
enum Disposition {
    GracefulShutdown,
    ReturnToIdle,
    Kill,
}

fn dispose(ends: bool, healthy: bool) -> Disposition {
    match (ends, healthy) {
        (true, true) => Disposition::GracefulShutdown,
        (false, true) => Disposition::ReturnToIdle,
        (_, false) => Disposition::Kill,
    }
}

pub(super) struct PooledEvalWorker {
    worker: Option<EvalWorker>,
    idle: Arc<Mutex<Vec<EvalWorker>>>,
    healthy: bool,
    max_rss: u64,
    shutting_down: Arc<AtomicBool>,
    _in_use: EvaluatorInUseGuard,
}

impl PooledEvalWorker {
    pub(super) fn mark_dead(&mut self) {
        self.healthy = false;
    }
}

impl Deref for PooledEvalWorker {
    type Target = EvalWorker;
    fn deref(&self) -> &Self::Target {
        self.worker
            .as_ref()
            .expect("the worker is taken only by Drop")
    }
}

impl DerefMut for PooledEvalWorker {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.worker
            .as_mut()
            .expect("the worker is taken only by Drop")
    }
}

impl Drop for PooledEvalWorker {
    fn drop(&mut self) {
        let Some(mut worker) = self.worker.take() else {
            return;
        };

        let healthy = self.healthy && !worker.in_flight();
        let ends = self.shutting_down.load(Ordering::SeqCst) || worker.needs_shutdown(self.max_rss);
        match dispose(ends, healthy) {
            Disposition::GracefulShutdown => {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    trace!("gracefully terminating eval worker");
                    handle.spawn(worker.shutdown());
                } else {
                    trace!("no tokio runtime - killing eval worker via Drop");
                    drop(worker);
                }
            }
            Disposition::ReturnToIdle => {
                worker.idle_since = Instant::now();
                lock(&self.idle).push(worker);
            }
            Disposition::Kill => {
                debug!("discarding eval worker (unhealthy)");
                drop(worker);
            }
        }
    }
}

pub(super) async fn stop_idle_evaluators(pool: Weak<EvalWorkerPool>) {
    let mut interval = tokio::time::interval(IDLE_WORKER_LIFETIME / 5);
    loop {
        interval.tick().await;
        let Some(pool) = pool.upgrade() else {
            return;
        };
        pool.shutdown_idle_evaluators(|worker| worker.idle_since.elapsed() >= IDLE_WORKER_LIFETIME)
            .await;
    }
}

/// A cooldown between reaps, keeping a host under pressure out of a restart storm.
pub(super) async fn reap_loop(pool: Weak<EvalWorkerPool>, guard: MemoryGuard) {
    if !guard.is_active() {
        return;
    }
    let mut memory = match AvailableMemoryReader::new() {
        Ok(memory) => memory,
        Err(error) => {
            warn!(%error, "Memory guard can't start because host memory reads fail.");
            return;
        }
    };
    let mut interval = tokio::time::interval(REAPER_INTERVAL);
    let mut last_reap: Option<Instant> = None;
    let mut idle_stop_requested_at: Option<Instant> = None;
    let mut reported_no_victim = false;
    loop {
        interval.tick().await;
        let Some(pool) = pool.upgrade() else {
            return;
        };

        let available = memory.read_available_bytes();
        let candidates: Vec<(u32, u64)> = pool
            .live_pids()
            .into_iter()
            .filter_map(|pid| rss_of_pid(pid).map(|rss| (pid, rss)))
            .collect();
        let over_guard = pressured(&guard, &candidates, available);
        pool.set_allowed_by_memory(count_evaluators_that_fit(
            &guard,
            &candidates,
            available,
            pool.typical_process_bytes(&candidates),
        ));
        if !over_guard {
            reported_no_victim = false;
            idle_stop_requested_at = None;
            continue;
        }
        if pool.idle_count() > 0 {
            let pool = Arc::clone(&pool);
            tokio::runtime::Handle::current().spawn(async move { pool.release_idle().await });
            idle_stop_requested_at.get_or_insert_with(Instant::now);
        }
        if [last_reap, idle_stop_requested_at]
            .into_iter()
            .flatten()
            .any(|at| at.elapsed() < REAP_COOLDOWN)
        {
            continue;
        }

        let Some((pid, rss)) = victim(&guard, &candidates, available) else {
            if !reported_no_victim {
                reported_no_victim = true;
                debug!(
                    available_mb = available / (1024 * 1024),
                    candidates = candidates.len(),
                    "memory over the guard, but no eval subprocess is holding enough to recover \
                     it; not reaping"
                );
            }
            continue;
        };

        warn!(
            pid,
            rss_mb = rss / (1024 * 1024),
            available_mb = available / (1024 * 1024),
            "reaping the eval subprocess that can recover the memory guard"
        );
        lock(&pool.live).remove(&pid);
        if let Err(err) = kill(Pid::from_raw(pid as i32), Signal::SIGKILL) {
            debug!(pid, %err, "eval subprocess already gone before the reap");
        }
        drop(pool.take_idle_evaluator(pid));
        last_reap = Some(Instant::now());
        reported_no_victim = false;
    }
}

/// Cap the pool at 16 workers, each subprocess with up to `max_rss` resident.
pub fn default_workers() -> NonZeroUsize {
    let cores = std::thread::available_parallelism().map_or(4, NonZeroUsize::get);
    NonZeroUsize::new(cores.min(16)).unwrap_or(NonZeroUsize::MIN)
}

#[cfg(test)]
pub(super) mod tests {
    #![allow(
        clippy::disallowed_methods,
        reason = "tests stand in for peers by hand"
    )]

    use super::super::derivation_folder::EvaluatorDerivationFolder;
    use super::super::derivation_folder::tests::{RecordingGcRoots, wait_until_folder_gone};
    use super::super::transport::{EvalWorkerState, MAX_WORKER_AGE};
    use super::super::{EvalPool, EvalPoolConfig, RefuseDependencies};
    use super::*;
    use crate::ipc::{EvalResponse, placeholder_repo_eval_target};
    use std::path::PathBuf;
    use tokio::process::Command;

    pub(in crate::pool) fn fake_worker() -> EvalWorker {
        EvalWorker::from_command(Command::new("cat")).expect("spawn cat")
    }

    async fn dead_worker() -> EvalWorker {
        let mut w = fake_worker();
        w.child_mut().start_kill().expect("kill cat");
        w.child_mut().wait().await.expect("reap cat");
        w
    }

    pub(in crate::pool) fn crashing_worker() -> EvalWorker {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("head -c 1 >/dev/null; kill -9 $$");
        EvalWorker::from_command(cmd).expect("spawn sh")
    }

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;

    fn pool(workers: usize) -> EvalWorkerPool {
        EvalWorkerPool::new(
            workers,
            2 * GIB,
            SpawnConfig {
                cache_dir: String::new(),
                trace_dir: None,
                metrics: true,
                fetch_through_parent: false,
                daemon_socket_path: None,
                eval_mode: crate::nix_eval::EvalMode::PureEvalOn,
                remove_worker_credentials: false,
                request_timeout: None,
            },
            true,
        )
    }

    fn expired_folder() -> Arc<PendingDerivationFolder> {
        let mut folder = PendingDerivationFolder::create_locked(&new_folder_directories()).unwrap();
        folder.created_at = Instant::now()
            .checked_sub(Duration::from_secs(10 * 60))
            .unwrap();
        Arc::new(folder)
    }

    #[tokio::test]
    async fn processes_started_within_ten_minutes_share_folder() {
        let pool = pool(2);
        let first = pool.pending_evaluator_folder().unwrap();
        let second = pool.pending_evaluator_folder().unwrap();
        assert!(Arc::ptr_eq(&first, &second));

        let path = first.path().to_owned();
        drop((first, second));
        wait_until_folder_gone(&path).await;
        assert!(pool.pending_evaluator_folder().unwrap().path().exists());
    }

    #[tokio::test]
    async fn expired_folder_worker_not_reused() {
        let pool = pool(1);
        let expired = expired_folder();
        *lock(pool.new_evaluator_folder.as_ref().unwrap()) = Arc::downgrade(&expired);
        pool.push_for_test(fake_worker());
        let mut old = pool.acquire(&Arc::default(), None).await.expect("acquire");
        old.derivation_folder = Some(EvaluatorDerivationFolder(Arc::clone(&expired)));

        let next = pool.pending_evaluator_folder().unwrap();
        assert!(!Arc::ptr_eq(&next, &expired));
        let mut new = fake_worker();
        new.derivation_folder = Some(EvaluatorDerivationFolder(next));

        let new_pid = new.spawned_pid();
        drop(old);
        pool.push_for_test(new);
        let worker = pool.acquire(&Arc::default(), None).await.expect("acquire");
        assert_eq!(worker.spawned_pid(), new_pid);
        assert_eq!(pool.idle_count(), 0);
    }

    #[tokio::test]
    async fn keeps_evaluator_process_when_shared_folder_is_old() {
        let pool = pool(2);
        let target = placeholder_repo_eval_target();
        let evaluation: Arc<LiveThunks> = Arc::default();
        pool.push_for_test(silent_worker_with_flake());
        let mut worker = pool.acquire(&evaluation, None).await.expect("acquire");
        worker.derivation_folder = Some(EvaluatorDerivationFolder(expired_folder()));
        let pid = worker.spawned_pid();
        drop(worker);

        let worker = pool.acquire(&evaluation, None).await.expect("acquire");
        assert_eq!(worker.spawned_pid(), pid);
        drop(worker);
        assert_eq!(pool.idle_count_for_eval(&evaluation), 1);
        assert!(pool.has_idle_worker_with_flake(&evaluation, &target));

        let next_evaluation = Arc::default();
        assert_eq!(pool.idle_count_for_eval(&next_evaluation), 0);
        assert!(!pool.has_idle_worker_with_flake(&next_evaluation, &target));
        pool.push_for_test(fake_worker());
        let worker = pool.acquire(&next_evaluation, None).await.expect("acquire");
        assert_ne!(worker.spawned_pid(), pid);
        assert_eq!(pool.idle_count(), 0);
    }

    #[tokio::test]
    async fn failed_evaluation_retry_uses_new_folder_and_removes_old_idle_evaluator() {
        let pool = pool(1);
        let push_evaluator = |folder: &Arc<PendingDerivationFolder>| {
            let mut worker = fake_worker();
            worker.derivation_folder = Some(EvaluatorDerivationFolder(Arc::clone(folder)));
            pool.push_for_test(worker);
        };
        let failed = pool.pending_evaluator_folder().unwrap();
        push_evaluator(&failed);
        push_evaluator(&failed);
        failed.close_to_new_evaluations();
        let new = pool.pending_evaluator_folder().unwrap();
        push_evaluator(&new);

        let retry = pool.acquire(&Arc::default(), None).await.expect("acquire");

        let folder = &retry.derivation_folder.as_ref().unwrap().0;
        assert!(Arc::ptr_eq(folder, &new), "the retry got the closed folder");
        assert_eq!(pool.idle_count(), 0);
        let failed_path = failed.path().to_owned();
        drop(failed);
        wait_until_folder_gone(&failed_path).await;
    }

    #[tokio::test]
    async fn every_kill_of_an_evaluator_creates_gc_roots() {
        let pool = pool(1);
        let (created, gc_roots) = std::sync::mpsc::channel();
        let evaluator = |mut worker: EvalWorker| {
            let folder = PendingDerivationFolder::create_locked(&new_folder_directories()).unwrap();
            folder.set_gc_roots_source(Arc::new(RecordingGcRoots(created.clone())));
            let path = folder.path().to_owned();
            worker.derivation_folder = Some(EvaluatorDerivationFolder(Arc::new(folder)));
            pool.push_for_test(worker);
            path
        };

        pool.push_for_test(fake_worker());
        let dead_while_idle = evaluator(dead_worker().await);
        drop(pool.acquire(&Arc::default(), None).await.expect("acquire"));
        wait_until_folder_gone(&dead_while_idle).await;
        assert_eq!(gc_roots.try_recv(), Ok(dead_while_idle));
        pool.release_idle().await;

        let failed = evaluator(fake_worker());
        let mut worker = pool.acquire(&Arc::default(), None).await.expect("acquire");
        worker.mark_dead();
        drop(worker);
        wait_until_folder_gone(&failed).await;
        assert_eq!(gc_roots.try_recv(), Ok(failed));

        let idle = evaluator(fake_worker());
        let pid = lock(&pool.idle)[0].spawned_pid();
        assert!(pool.take_idle_evaluator(pid + 1).is_none());
        drop(pool.take_idle_evaluator(pid).expect("the idle evaluator"));
        wait_until_folder_gone(&idle).await;
        assert_eq!(gc_roots.try_recv(), Ok(idle));
    }

    #[test]
    fn disposition_for_every_state_pair() {
        assert_eq!(dispose(true, true), Disposition::GracefulShutdown);
        assert_eq!(dispose(false, true), Disposition::ReturnToIdle);
        assert_eq!(dispose(true, false), Disposition::Kill);
        assert_eq!(dispose(false, false), Disposition::Kill);
    }

    pub(in crate::pool) fn silent_worker() -> EvalWorker {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("cat >/dev/null");
        EvalWorker::from_command(cmd).expect("spawn sh")
    }

    pub(in crate::pool) fn replying_worker(resp: &EvalResponse, tag: &str) -> EvalWorker {
        replying_worker_times(resp, tag, 1)
    }

    pub(in crate::pool) fn sort_evaluator(resp: &EvalResponse, tag: &str) -> EvalWorker {
        let path = response_file(std::slice::from_ref(resp), tag);
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("cat '{}'; exec sort", path.display()));
        EvalWorker::from_command(cmd).expect("spawn sh")
    }

    pub(in crate::pool) fn replying_worker_times(
        resp: &EvalResponse,
        tag: &str,
        times: usize,
    ) -> EvalWorker {
        replying_worker_sequence(&vec![resp.clone(); times], tag)
    }

    pub(in crate::pool) fn replying_worker_sequence(
        resps: &[EvalResponse],
        tag: &str,
    ) -> EvalWorker {
        let path = response_file(resps, tag);
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("cat '{}'; cat >/dev/null", path.display()));
        EvalWorker::from_command(cmd).expect("spawn sh")
    }

    fn response_file(resps: &[EvalResponse], tag: &str) -> PathBuf {
        let mut frame = Vec::new();
        for resp in resps {
            let payload = crate::ipc::encode_response(resp).expect("encode response");
            frame.extend_from_slice(
                &u32::try_from(payload.len())
                    .expect("frame fits")
                    .to_le_bytes(),
            );
            frame.extend_from_slice(&payload);
        }
        let path = std::env::temp_dir().join(format!(
            "gradient-pool-test-{}-{tag}.frame",
            std::process::id()
        ));
        std::fs::write(&path, &frame).expect("write response frame");
        path
    }

    #[tokio::test]
    async fn a_call_prefers_the_idle_evaluator_that_loaded_its_set() {
        let pool = pool(3);
        let target = placeholder_repo_eval_target();
        let other_target = FlakeEvalTarget {
            repository: "other".into(),
            ..target.clone()
        };
        let mut loaded_pids = Vec::new();
        for (flake, pattern) in [(&target, "a.*"), (&target, "b.*"), (&other_target, "c.*")] {
            let mut worker = fake_worker();
            worker.record_loaded_patterns(flake, [pattern.to_owned()]);
            loaded_pids.push(worker.spawned_pid());
            pool.push_for_test(worker);
        }

        for _ in 0..2 {
            for (at, pattern) in [(1, "b.*"), (0, "a.*")] {
                let worker = pool
                    .acquire(&Arc::default(), Some((&target, Some(pattern))))
                    .await;
                assert_eq!(worker.expect("acquire").spawned_pid(), loaded_pids[at]);
            }
        }
        assert_eq!(
            pool.idle_loaded_pattern_attrs(&target),
            HashSet::from(["a.*".to_owned(), "b.*".to_owned()])
        );
    }

    #[tokio::test]
    async fn mid_call_cancelled_worker_is_discarded_not_pooled() {
        let pool = pool(1);
        pool.push_for_test(silent_worker());

        let mut worker = pool.acquire(&Arc::default(), None).await.expect("acquire");
        let call = worker.plan(
            placeholder_repo_eval_target(),
            vec![],
            &RefuseDependencies("a test"),
        );
        tokio::time::timeout(Duration::from_millis(200), call)
            .await
            .expect_err("a silent child must keep the call pending");
        drop(worker);

        assert_eq!(
            pool.idle_count(),
            0,
            "a worker dropped with a request in flight has an unread response \
             on the wire and must not be returned to the pool"
        );
    }

    #[tokio::test]
    async fn a_worker_past_its_maximum_age_is_not_reused() {
        let pool = pool(1);
        pool.push_for_test(fake_worker());

        let mut old = pool.acquire(&Arc::default(), None).await.expect("acquire");
        old.started_at = Instant::now().checked_sub(MAX_WORKER_AGE).unwrap();
        drop(old);

        assert_eq!(pool.idle_count(), 0);
    }

    #[tokio::test]
    async fn a_worker_with_a_failed_import_or_fetch_is_not_reused() {
        let pool = pool(1);
        pool.push_for_test(fake_worker());

        let mut failed = pool.acquire(&Arc::default(), None).await.expect("acquire");
        failed.has_failed_import_or_fetch = true;
        drop(failed);

        assert_eq!(pool.idle_count(), 0);
    }

    #[tokio::test]
    async fn only_workers_idle_for_long_are_stopped() {
        let pool = pool(2);
        let mut unused = fake_worker();
        unused.idle_since = Instant::now().checked_sub(IDLE_WORKER_LIFETIME).unwrap();
        pool.push_for_test(unused);
        pool.push_for_test(fake_worker());

        pool.shutdown_idle_evaluators(|worker| worker.idle_since.elapsed() >= IDLE_WORKER_LIFETIME)
            .await;

        assert_eq!(pool.idle_count(), 1);
    }

    #[tokio::test]
    async fn completed_call_worker_returns_to_idle() {
        let pool = pool(1);
        pool.push_for_test(replying_worker(
            &EvalResponse::PlanOk {
                shards: vec![],
                errors: vec![],
            },
            "planok",
        ));

        let mut worker = pool.acquire(&Arc::default(), None).await.expect("acquire");
        let (shards, errors) = worker
            .plan(
                placeholder_repo_eval_target(),
                vec![],
                &RefuseDependencies("a test"),
            )
            .await
            .expect("plan");
        assert!(shards.is_empty() && errors.is_empty());
        drop(worker);

        assert_eq!(
            pool.idle_count(),
            1,
            "a worker whose call completed in lockstep is reusable"
        );
    }

    #[tokio::test]
    async fn acquire_skips_dead_idle_worker() {
        let pool = pool(4);
        let live = fake_worker();
        let live_pid = live.pid();
        assert!(live_pid.is_some());

        pool.push_for_test(live);
        pool.push_for_test(dead_worker().await);

        let worker = pool
            .acquire(&Arc::default(), None)
            .await
            .expect("acquire a live worker");
        assert_eq!(
            worker.pid(),
            live_pid,
            "acquire must skip the dead idle corpse and return the live worker"
        );
    }

    #[test]
    fn pid_guard_deregisters_pid_on_drop() {
        use super::super::transport::PidGuard;

        let live = Arc::new(Mutex::new(HashSet::new()));
        lock(&live).insert(4242u32);
        {
            let _guard = PidGuard {
                live: Some(Arc::clone(&live)),
                pid: Some(4242),
                process_group: None,
            };
            assert!(lock(&live).contains(&4242));
        }
        assert!(
            !lock(&live).contains(&4242),
            "PidGuard must remove its pid from the live registry on drop"
        );
    }

    #[tokio::test]
    async fn release_idle_drains_but_keeps_pool_usable() {
        let pool = pool(2);
        pool.push_for_test(fake_worker());
        pool.push_for_test(fake_worker());
        assert_eq!(pool.idle_count(), 2);

        tokio::time::timeout(Duration::from_secs(6), pool.release_idle())
            .await
            .expect("release completes within the per-worker grace budget");
        assert_eq!(pool.idle_count(), 0, "release drains the idle workers");
        assert!(
            !pool.is_shutting_down(),
            "release must leave the pool usable"
        );

        pool.push_for_test(fake_worker());
        let w = pool
            .acquire(&Arc::default(), None)
            .await
            .expect("acquire after release");
        assert!(w.pid().is_some());
    }

    #[tokio::test]
    async fn shutdown_with_no_idle_workers_returns_immediately() {
        let pool = pool(2);
        tokio::time::timeout(Duration::from_secs(1), pool.shutdown())
            .await
            .expect("shutdown should not hang on empty pool");
        assert!(pool.is_shutting_down());
        assert_eq!(pool.idle_count(), 0);
    }

    #[tokio::test]
    async fn shutdown_drains_idle_workers_gracefully() {
        let pool = pool(2);
        pool.push_for_test(fake_worker());
        pool.push_for_test(fake_worker());
        assert_eq!(pool.idle_count(), 2);

        tokio::time::timeout(Duration::from_secs(6), pool.shutdown())
            .await
            .expect("shutdown should complete within the per-worker grace budget");

        assert!(pool.is_shutting_down());
        assert_eq!(pool.idle_count(), 0, "idle vec must be drained");
    }

    #[tokio::test]
    async fn acquire_after_shutdown_errors() {
        let pool = pool(2);
        pool.shutdown().await;
        match pool.acquire(&Arc::default(), None).await {
            Ok(_) => panic!("acquire after shutdown must fail"),
            Err(e) => assert!(
                e.to_string().contains("has shut down"),
                "unexpected error: {e}"
            ),
        }
    }

    #[tokio::test]
    async fn shutdown_refuses_waiting_calls() {
        for (places, allowed_by_memory) in [(1, usize::MAX), (2, 1)] {
            let pool = Arc::new(pool(places));
            pool.push_for_test(fake_worker());
            let _running = pool.acquire(&Arc::default(), None).await.expect("acquire");
            pool.set_allowed_by_memory(allowed_by_memory);
            let waiting = tokio::spawn({
                let pool = Arc::clone(&pool);
                async move { pool.acquire(&Arc::default(), None).await.map(drop) }
            });
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!waiting.is_finished());

            pool.shutdown().await;

            tokio::time::timeout(Duration::from_secs(1), waiting)
                .await
                .expect("a shutdown ends the wait")
                .unwrap()
                .expect_err("a shutdown refuses the call");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn evaluators_in_use_stay_within_pool_size_under_cancellation_and_death() {
        let pool = Arc::new(pool(2));
        (0..12).for_each(|_| pool.push_for_test(fake_worker()));
        let evaluations: [Arc<LiveThunks>; 2] = Default::default();
        let running = Arc::new(());
        let most_running = Arc::new(AtomicUsize::new(0));
        let calls: Vec<_> = (0..12)
            .map(|call| {
                let (pool, thunks) = (Arc::clone(&pool), Arc::clone(&evaluations[call % 2]));
                let (running, most) = (Arc::clone(&running), Arc::clone(&most_running));
                tokio::spawn(async move {
                    let mut worker = pool.acquire(&thunks, None).await.expect("acquire");
                    let running = Arc::downgrade(&running);
                    most.fetch_max(running.weak_count(), Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if call % 3 == 0 {
                        worker.mark_dead();
                    }
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(100)).await;
        calls.iter().step_by(4).for_each(|call| call.abort());

        for (number, call) in calls.into_iter().enumerate() {
            let ended = tokio::time::timeout(Duration::from_secs(60), call).await;
            let aborted = ended.expect("every call ends").is_err();
            assert_eq!(aborted, number % 4 == 0, "call {number}");
        }
        assert_eq!(most_running.load(Ordering::Relaxed), 2);
        assert!(!pool.start_order.has_in_use_or_waiting());
    }

    #[tokio::test]
    async fn inflight_worker_shuts_down_gracefully_on_pool_shutdown() {
        let pool = Arc::new(pool(1));
        pool.push_for_test(fake_worker());

        let pooled = pool.acquire(&Arc::default(), None).await.expect("acquire");
        assert_eq!(pool.idle_count(), 0);

        let pool2 = Arc::clone(&pool);
        let shutdown = tokio::spawn(async move { pool2.shutdown().await });

        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(pooled);

        tokio::time::timeout(Duration::from_secs(6), shutdown)
            .await
            .expect("shutdown timed out")
            .expect("shutdown task panicked");

        assert!(pool.is_shutting_down());
        assert_eq!(
            pool.idle_count(),
            0,
            "in-flight worker must not be returned to idle once pool is shutting down"
        );
    }

    #[tokio::test]
    async fn acquire_waits_only_while_memory_allows_no_more_evaluators() {
        let pool = pool(2);
        pool.push_for_test(fake_worker());
        pool.push_for_test(fake_worker());
        let _held = pool
            .acquire(&Arc::default(), None)
            .await
            .expect("first permit");
        pool.remember_evaluator_process(0, GIB);
        pool.set_allowed_by_memory(1);

        let blocked = tokio::time::timeout(
            Duration::from_millis(200),
            pool.acquire(&Arc::default(), None),
        )
        .await;
        assert!(blocked.is_err(), "a checkout must wait for memory");
        assert!(pool.memory_wait_warning_logged.load(Ordering::Relaxed));

        pool.set_allowed_by_memory(usize::MAX);
        let next =
            tokio::time::timeout(Duration::from_secs(1), pool.wait_for_start(&Arc::default()))
                .await;
        assert!(next.is_ok(), "free memory lets the pool go on");
        assert!(!pool.memory_wait_warning_logged.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn checkouts_waiting_under_pressure_go_on_one_after_the_other() {
        let pool = Arc::new(pool(3));
        let held = {
            pool.push_for_test(fake_worker());
            pool.acquire(&Arc::default(), None)
                .await
                .expect("first permit")
        };
        pool.set_allowed_by_memory(1);
        let waiters: Vec<_> = (0..2)
            .map(|_| {
                let pool = Arc::clone(&pool);
                tokio::spawn(async move { pool.wait_for_start(&Arc::default()).await })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(waiters.iter().all(|waiter| !waiter.is_finished()));

        drop(held);

        for waiter in waiters {
            let in_use = tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .expect("a waiter goes on once no evaluator is in use")
                .expect("waiter panicked");
            assert_eq!(pool.in_use_count(), 1);
            drop(in_use);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn freed_evaluator_places_are_taken_without_waiting_for_the_poll() {
        let pool = pool(2);
        let [a, b]: [Arc<LiveThunks>; 2] = Default::default();
        let running = [
            pool.wait_for_start(&a).await.unwrap(),
            pool.wait_for_start(&a).await.unwrap(),
        ];
        let start = |evaluation| {
            let pool = &pool;
            async move {
                let in_use = pool.wait_for_start(evaluation).await.unwrap();
                (in_use, tokio::time::Instant::now())
            }
        };
        let finish_calls = async {
            tokio::time::sleep(PRESSURE_BACKOFF / 4).await;
            drop(running);
            tokio::time::Instant::now()
        };

        let ((_b, b_started_at), (_a, a_started_at), freed_at) =
            tokio::join!(start(&b), start(&a), finish_calls);

        for started_at in [a_started_at, b_started_at] {
            let waited = started_at - freed_at;
            assert!(waited < PRESSURE_BACKOFF / 10, "{waited:?}");
        }
    }

    async fn run_two_evaluation_calls(allowed: usize, call_seconds: [u64; 2]) -> Vec<(u64, usize)> {
        let pool = pool(8);
        (0..allowed).for_each(|_| pool.push_for_test(fake_worker()));
        pool.set_allowed_by_memory(allowed);
        let begin = tokio::time::Instant::now();
        let starts = Mutex::new(Vec::new());
        let thunks: [Arc<LiveThunks>; 2] = Default::default();
        let calls = (0..pool.max()).flat_map(|_| [0, 1]).map(|evaluation| {
            let (pool, starts, thunks) = (&pool, &starts, &thunks[evaluation]);
            async move {
                loop {
                    let _worker = pool.acquire(thunks, None).await.expect("acquire");
                    lock(starts).push((begin.elapsed().as_secs(), evaluation));
                    tokio::time::sleep(Duration::from_secs(call_seconds[evaluation])).await;
                }
            }
        });
        let _ =
            tokio::time::timeout(Duration::from_secs(300), futures::future::join_all(calls)).await;
        starts.into_inner().unwrap()
    }

    fn longest_without_evaluator_seconds(
        starts: &[(u64, usize)],
        evaluation: usize,
        seconds: u64,
    ) -> u64 {
        let mut free_from = 0;
        let mut longest = 0;
        for (start, _) in starts.iter().filter(|start| start.1 == evaluation) {
            longest = longest.max(start.saturating_sub(free_from));
            free_from = free_from.max(start + seconds);
        }
        longest.max(300_u64.saturating_sub(free_from))
    }

    #[tokio::test(start_paused = true)]
    async fn both_evaluations_always_have_an_evaluator_with_two_or_three_slots() {
        for allowed in [2, 3] {
            for call_seconds in [[30, 2], [12, 2], [2, 2]] {
                let starts = run_two_evaluation_calls(allowed, call_seconds).await;
                for evaluation in [0, 1] {
                    let seconds = call_seconds[evaluation];
                    let gap = longest_without_evaluator_seconds(&starts, evaluation, seconds);
                    assert!(gap <= 1, "{allowed} {call_seconds:?}: {gap} s, {starts:?}");
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn evaluations_take_turns_of_several_calls_with_one_slot() {
        for call_seconds in [[30, 2], [12, 12], [1, 1]] {
            let starts = run_two_evaluation_calls(1, call_seconds).await;
            for evaluation in [0, 1] {
                let longest_turn_of_other = 11 + 2 * call_seconds[1 - evaluation];
                let gap = longest_without_evaluator_seconds(
                    &starts,
                    evaluation,
                    call_seconds[evaluation],
                );
                assert!(gap <= longest_turn_of_other, "{gap} s, {starts:?}");
            }
            let turns: Vec<_> = starts.chunk_by(|a, b| a.1 == b.1).collect();
            assert!(
                turns[..turns.len() - 1].iter().all(|turn| turn.len() > 1),
                "{starts:?}"
            );
            let busy: u64 = starts.iter().map(|start| call_seconds[start.1]).sum();
            assert!(busy > 285, "{busy} s, {starts:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn waiting_calls_leave_the_other_evaluation_its_loaded_evaluator() {
        let pool = Arc::new(pool(16));
        let target = placeholder_repo_eval_target();
        let (a, b): (Arc<LiveThunks>, Arc<LiveThunks>) = Default::default();
        let mut loaded = fake_worker();
        loaded.record_loaded_patterns(&target, ["b.*".to_owned()]);
        let loaded_pid = loaded.spawned_pid();
        pool.push_for_test(loaded);
        let running_b = pool
            .acquire(&b, Some((&target, Some("b.*"))))
            .await
            .unwrap();
        pool.push_for_test(fake_worker());
        let _running_a = pool.acquire(&a, None).await.unwrap();
        pool.set_allowed_by_memory(2);

        let mut waiting_a = Vec::new();
        for _ in 0..8 {
            let (pool, a) = (Arc::clone(&pool), Arc::clone(&a));
            waiting_a.push(tokio::spawn(async move {
                let _worker = pool.acquire(&a, None).await;
                std::future::pending::<()>().await;
            }));
            tokio::time::sleep(Duration::from_millis(17)).await;
        }
        let next_b = tokio::spawn({
            let (pool, target) = (Arc::clone(&pool), target.clone());
            async move {
                let worker = pool.acquire(&b, Some((&target, Some("b.*")))).await?;
                anyhow::Ok(worker.spawned_pid())
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(running_b);

        let next_b = tokio::time::timeout(Duration::from_secs(5), next_b)
            .await
            .expect("the freed evaluator goes to its own evaluation")
            .unwrap();
        assert_eq!(next_b.expect("acquire"), loaded_pid);
        waiting_a.iter().for_each(|call| call.abort());
    }

    #[tokio::test]
    async fn a_call_takes_the_idle_evaluator_with_its_flake_loaded_even_if_another_uses_less_memory()
     {
        let pool = pool(2);
        let target = placeholder_repo_eval_target();
        let mut own = EvalWorker::from_command(Command::new("sort")).expect("spawn sort");
        own.record_loaded_patterns(&target, ["a.*".to_owned()]);
        let own_pid = own.spawned_pid();
        let mut other = fake_worker();
        other.record_loaded_patterns(
            &FlakeEvalTarget {
                repository: "other".into(),
                ..target.clone()
            },
            ["a.*".to_owned()],
        );
        while own.rss_bytes() <= other.rss_bytes() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        pool.push_for_test(other);
        pool.push_for_test(own);

        let worker = pool
            .acquire(&Arc::default(), Some((&target, Some("b.*"))))
            .await
            .expect("acquire");

        assert_eq!(worker.spawned_pid(), own_pid);
    }

    fn evaluators_allowed_by_memory_limit(
        pool: &EvalWorkerPool,
        guard: MemoryGuard,
        available: u64,
        evaluators: &[(u32, u64)],
    ) -> usize {
        let typical = pool.typical_process_bytes(evaluators);
        count_evaluators_that_fit(&guard, evaluators, available, typical)
    }

    #[test]
    fn evaluators_allowed_in_every_memory_case() {
        const LOADING: u64 = 27 * MIB;
        let all = |pids: std::ops::Range<u32>, rss| pids.map(|pid| (pid, rss)).collect::<Vec<_>>();
        let small = |pids| all(pids, GIB / 4);
        let with = |first: &[(u32, u64)], others: Vec<(u32, u64)>| [first, &others].concat();
        let limit = |mib: u64| MemoryGuard::MaxTotal(mib * MIB);
        let hosts = vec![
            (0, 358 * MIB),
            (1, 195 * MIB),
            (2, 192 * MIB),
            (3, 190 * MIB),
        ];
        let large = |pid| (pid, 5000 * MIB);

        let cases = [
            (
                "no size known",
                limit(14500),
                vec![],
                all(0..4, LOADING),
                7..=7,
            ),
            (
                "all small",
                limit(8000),
                small(0..16),
                small(0..16),
                16..=99,
            ),
            (
                "one large runs among small ones",
                limit(8192),
                small(0..5),
                with(&[(0, 6656 * MIB)], small(1..5)),
                4..=4,
            ),
            (
                "one large has ended among small ones",
                limit(8192),
                with(&[(0, 6656 * MIB)], small(1..5)),
                small(1..5),
                16..=99,
            ),
            (
                "several large run among small ones",
                limit(14500),
                small(2..8),
                with(&[large(0), large(1)], small(2..8)),
                2..=2,
            ),
            (
                "several large have ended among small ones",
                limit(14500),
                with(&[large(0), large(1)], small(2..8)),
                small(2..8),
                2..=2,
            ),
            (
                "all large, the first has ended",
                limit(14500),
                vec![large(0)],
                vec![large(1), (2, 4500 * MIB), (3, LOADING)],
                2..=3,
            ),
            (
                "all large, only new ones run",
                limit(14500),
                vec![large(0), large(1), large(2)],
                all(3..5, LOADING),
                2..=2,
            ),
            (
                "unmeasured ones grow together",
                limit(14500),
                vec![],
                all(0..4, 3500 * MIB),
                4..=4,
            ),
            (
                "an ending one has given back its memory",
                limit(4000),
                vec![(0, 1730 * MIB), (1, 1554 * MIB)],
                vec![(0, 0), (1, 1554 * MIB), (2, LOADING), (3, LOADING)],
                2..=2,
            ),
            (
                "waiting for imports before the first attribute",
                limit(14500),
                vec![],
                all(0..16, LOADING),
                7..=7,
            ),
            (
                "waiting for imports after small attributes",
                limit(14500),
                small(0..4),
                with(&small(0..4), all(4..16, LOADING)),
                16..=99,
            ),
            (
                "hosts beside packages",
                limit(4000),
                hosts.clone(),
                hosts,
                11..=11,
            ),
            (
                "limit below one evaluator",
                limit(1000),
                vec![large(0)],
                vec![large(0)],
                1..=1,
            ),
            (
                "default guard, all large",
                MemoryGuard::MinFreeRam(GIB),
                vec![large(0), large(1)],
                all(2..4, LOADING),
                3..=3,
            ),
            (
                "default guard, all small",
                MemoryGuard::MinFreeRam(GIB),
                small(0..8),
                small(0..8),
                16..=99,
            ),
        ];
        let failed: Vec<_> = cases
            .into_iter()
            .filter_map(|(case, guard, finished, running, expected)| {
                let pool = pool(16);
                let _call = pool.start_order.wait_for_start(&Arc::default());
                for (pid, rss) in finished {
                    pool.remember_evaluator_process(pid, rss);
                }
                let allowed =
                    evaluators_allowed_by_memory_limit(&pool, guard, 16000 * MIB, &running);
                (!expected.contains(&allowed)).then(|| format!("{case}: {allowed}"))
            })
            .collect();
        assert!(failed.is_empty(), "{failed:#?}");
    }

    #[test]
    fn ended_large_evaluators_are_forgotten_after_a_few_calls_of_a_single_one() {
        let pool = pool(16);
        let _call = pool.start_order.wait_for_start(&Arc::default());
        let guard = MemoryGuard::MaxTotal(8 * GIB);
        for pid in 0..2 {
            pool.remember_evaluator_process(pid, 13 * GIB / 2);
        }
        let allowed_after_each_call: Vec<_> = (0..8)
            .map(|_| {
                pool.remember_evaluator_process(2, GIB / 4);
                evaluators_allowed_by_memory_limit(&pool, guard, 0, &[(2, GIB / 4)])
            })
            .collect();
        assert_eq!(allowed_after_each_call[..6], [1; 6]);
        assert!(allowed_after_each_call[7] >= 16);
    }

    #[test]
    fn ended_evaluators_count_only_while_calls_run_or_wait() {
        let pool = pool(16);
        let call = pool.start_order.wait_for_start(&Arc::default());
        for pid in 0..3 {
            pool.remember_evaluator_process(pid, 5 * GIB);
        }
        assert_eq!(pool.typical_process_bytes(&[]), 5 * GIB);
        drop(call);
        assert_eq!(pool.typical_process_bytes(&[]), 2 * GIB);
    }

    #[test]
    fn a_living_evaluator_counts_with_its_present_size_after_the_calls_of_others() {
        let pool = pool(16);
        let _call = pool.start_order.wait_for_start(&Arc::default());
        let living: Vec<_> = (0..3).map(|pid| (pid, GIB / 4)).collect();
        for pid in 0..2 {
            pool.remember_evaluator_process(pid, 5 * GIB);
        }
        assert_eq!(pool.typical_process_bytes(&living), 5 * GIB);
        for _ in 0..8 {
            pool.remember_evaluator_process(2, GIB / 4);
        }
        assert_eq!(pool.typical_process_bytes(&living), GIB / 4);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_call_is_remembered_with_memory_it_gave_back_before_its_end() {
        let pool = eval_pool(1, MemoryGuard::None);
        let answer = EvalResponse::ListOk {
            items: vec![crate::ipc::ResolvedItem {
                attr: "checks.large".into(),
                drv_path: None,
                licenses: vec![],
                error: None,
                cost: None,
                exec: None,
            }],
            deferred: vec![],
            warnings: vec![],
            errors: vec![],
            stats: None,
        };
        let answer = response_file(&[answer], "memory-given-back");
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!(
            "x=$(head -c 64000000 /dev/zero | tr '\\0' a); x=; cat '{}'; cat >/dev/null",
            answer.display()
        ));
        let worker = EvalWorker::from_command(cmd).unwrap();
        pool.workers.push_for_test(worker);

        pool.list_attrs(
            &placeholder_repo_eval_target(),
            vec!["checks.large".into()],
            &RefuseDependencies("the test"),
            &|_| {},
        )
        .await
        .unwrap();

        let remembered = lock(&pool.workers.measured_evaluators);
        assert_eq!(remembered.len(), 1);
        assert!(
            remembered[0].peak_resident_bytes > 60 * MIB,
            "{remembered:?}"
        );
    }

    #[test]
    fn sizes_that_cannot_be_read_do_not_count_as_measured() {
        let pool = pool(16);
        let _call = pool.start_order.wait_for_start(&Arc::default());
        for pid in 0..2 {
            pool.remember_evaluator_process(pid, 0);
        }
        assert_eq!(pool.typical_process_bytes(&[]), 2 * GIB);
    }

    #[test]
    fn a_single_measured_evaluator_counts_up_to_the_maximum_size() {
        let pool = pool(16);
        pool.remember_evaluator_process(0, GIB / 4);
        assert_eq!(pool.typical_process_bytes(&[(0, GIB / 4), (1, 1)]), GIB / 4);
        assert_eq!(pool.typical_process_bytes(&[(0, 3 * GIB), (1, 1)]), 2 * GIB);
    }

    #[tokio::test]
    async fn the_guard_goes_on_while_idle_evaluators_end() {
        let pool = Arc::new(pool(2));
        let mut ignores_shutdown = Command::new("sleep");
        ignores_shutdown.arg("30");
        let mut idle = EvalWorker::from_command(ignores_shutdown).unwrap();
        lock(&pool.live).insert(idle.spawned_pid());
        idle.pid_guard.live = Some(Arc::clone(&pool.live));
        pool.push_for_test(idle);
        tokio::time::sleep(Duration::from_millis(100)).await;

        let reaper = tokio::spawn(reap_loop(Arc::downgrade(&pool), MemoryGuard::MaxTotal(1)));
        while pool.idle_count() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        pool.set_allowed_by_memory(99);
        tokio::time::sleep(REAPER_INTERVAL * 3).await;
        reaper.abort();

        assert_eq!(pool.allowed_by_memory.load(Ordering::Relaxed), 1);
        assert_eq!(pool.live_pids().len(), 1, "it gets time to end by itself");
    }

    #[tokio::test]
    async fn evaluators_that_become_idle_do_not_delay_the_kill_again() {
        let pool = Arc::new(pool(2));
        let mut worker = silent_worker();
        let pid = worker.spawned_pid();
        lock(&pool.live).insert(pid);
        worker.pid_guard.live = Some(Arc::clone(&pool.live));
        pool.push_for_test(worker);
        let _running = pool.acquire(&Arc::default(), None).await.unwrap();

        let reaper = tokio::spawn(reap_loop(Arc::downgrade(&pool), MemoryGuard::MaxTotal(1)));
        let killed = tokio::time::timeout(Duration::from_secs(30), async {
            while pool.live_pids().contains(&pid) {
                pool.push_for_test(fake_worker());
                tokio::time::sleep(REAPER_INTERVAL).await;
            }
        })
        .await;
        reaper.abort();

        assert!(killed.is_ok());
    }

    #[tokio::test]
    async fn idle_evaluators_end_before_a_running_one_is_killed() {
        let pool = Arc::new(pool(2));
        let live_worker = |mut worker: EvalWorker| {
            lock(&pool.live).insert(worker.spawned_pid());
            worker.pid_guard.live = Some(Arc::clone(&pool.live));
            pool.push_for_test(worker);
        };
        live_worker(silent_worker());
        let running = pool
            .acquire(&Arc::default(), None)
            .await
            .expect("a running evaluator");
        live_worker(fake_worker());
        tokio::time::sleep(Duration::from_millis(100)).await;
        let sizes = pool.live_pids().into_iter().filter_map(rss_of_pid);
        let guard = MemoryGuard::MaxTotal(sizes.sum::<u64>() - 1);

        let reaper = tokio::spawn(reap_loop(Arc::downgrade(&pool), guard));
        tokio::time::sleep(REAPER_INTERVAL * 3).await;
        while pool.live_pids().len() > 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        reaper.abort();

        assert_eq!(pool.live_pids(), [running.spawned_pid()]);
        assert_eq!(pool.idle_count(), 0);
    }

    #[tokio::test]
    async fn no_warning_while_the_size_of_an_evaluator_is_unknown() {
        let pool = pool(2);
        pool.push_for_test(fake_worker());
        let _held = pool
            .acquire(&Arc::default(), None)
            .await
            .expect("first permit");
        pool.set_allowed_by_memory(1);
        for known in [false, true] {
            if known {
                pool.remember_evaluator_process(0, GIB);
            }
            let blocked = tokio::time::timeout(
                Duration::from_millis(50),
                pool.acquire(&Arc::default(), None),
            )
            .await;
            assert!(blocked.is_err());
            let logged = pool.memory_wait_warning_logged.load(Ordering::Relaxed);
            assert_eq!(logged, known);
        }
    }

    fn worker_killed_by_memory_guard(attr: &str) -> EvalWorker {
        let mut worker = crashing_worker();
        worker.pid_guard.live = Some(Arc::default());
        worker.record_loaded_patterns(&placeholder_repo_eval_target(), [attr.to_owned()]);
        worker
    }

    struct ImportsBuiltTogether {
        pool: Arc<EvalPool>,
        waiting: tokio::sync::Barrier,
    }

    #[async_trait::async_trait]
    impl crate::pool::EvalDependencies for ImportsBuiltTogether {
        async fn build_imports(&self, _: Vec<String>, _: Vec<String>) -> Result<(), String> {
            self.pool.workers.push_for_test(worker_importing_a_build());
            self.waiting.wait().await;
            Ok(())
        }

        async fn fetch_input(&self, _request: String) -> Result<String, String> {
            Err("no inputs".into())
        }

        fn share_folder(&self, _folder: &Arc<PendingDerivationFolder>) {}
    }

    fn worker_importing_a_build() -> EvalWorker {
        static CREATED: AtomicUsize = AtomicUsize::new(0);
        let answers = [
            EvalResponse::NeedsBuild {
                derived_paths: vec!["/nix/store/aaaa-a.drv^out".into()],
                attribute_path: vec![],
            },
            EvalResponse::ListOk {
                items: vec![],
                deferred: vec![],
                warnings: vec![],
                errors: vec![],
                stats: None,
            },
        ];
        let tag = CREATED.fetch_add(1, Ordering::Relaxed);
        let mut worker = replying_worker_sequence(&answers, &format!("import-{tag}"));
        worker.state = Some(started_state());
        worker
    }

    #[tokio::test]
    async fn attributes_that_wait_for_imports_are_evaluated_beside_each_other() {
        let pool = eval_pool(16, MemoryGuard::None);
        for _ in 0..4 {
            pool.workers.push_for_test(worker_importing_a_build());
        }
        let dependencies = ImportsBuiltTogether {
            pool: Arc::clone(&pool),
            waiting: tokio::sync::Barrier::new(8),
        };
        let eval_target = placeholder_repo_eval_target();
        let wildcards = ["checks.*".to_owned()];
        let listed = pool.list_given(
            &eval_target,
            (0..8)
                .map(|i| crate::ipc::DiscoveryShard {
                    pattern: format!("checks.a{i}"),
                    only: None,
                })
                .collect(),
            &wildcards,
            None,
            &dependencies,
            &|_| {},
        );
        let listed = tokio::time::timeout(Duration::from_secs(20), listed).await;
        listed.expect("8 imports at the same time").expect("list");
    }

    fn eval_pool_without_killer(workers: usize, memory_guard: MemoryGuard) -> Arc<EvalPool> {
        Arc::new(EvalPool {
            workers: Arc::new(pool(workers)),
            memory_guard,
            cache_dir: String::new(),
            thunks: Arc::default(),
        })
    }

    fn fake_list_ok_response(
        attrs: &[&str],
        deferred: Vec<crate::ipc::DiscoveryShard>,
    ) -> EvalResponse {
        EvalResponse::ListOk {
            items: attrs
                .iter()
                .map(|attr| crate::ipc::ResolvedItem {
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

    #[tokio::test(start_paused = true)]
    async fn an_attribute_killed_again_and_again_by_the_memory_guard_fails() {
        for (others, guard, evaluators) in [
            (1, MemoryGuard::MaxTotal(1), 7),
            (0, MemoryGuard::MaxTotal(1), 2),
            (0, MemoryGuard::MinFreeRam(1), 7),
            (1, MemoryGuard::MinFreeRam(1), 12),
        ] {
            let pool = eval_pool_without_killer(4, guard);
            let mut running = Vec::new();
            for _ in 0..others {
                running.push(pool.workers.wait_for_start(&Arc::default()).await);
            }
            for _ in 0..20 {
                pool.workers
                    .push_for_test(worker_killed_by_memory_guard("hydraJobs.a"));
            }

            let discovery = pool
                .list_attrs(
                    &placeholder_repo_eval_target(),
                    vec!["hydraJobs.a".into()],
                    &RefuseDependencies("the test"),
                    &|_| {},
                )
                .await
                .expect("list");

            assert_eq!(discovery.errors.len(), 1);
            assert_eq!(discovery.errors[0].attr, "hydraJobs.a");
            assert_eq!(pool.workers.idle_count(), 20 - evaluators);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn memory_used_by_others_fails_no_attribute() {
        for (others, guard, kills, failed) in [
            (1, MemoryGuard::MaxTotal(1), 3, 0),
            (0, MemoryGuard::MaxTotal(1), 3, 1),
            (0, MemoryGuard::MinFreeRam(1), 3, 0),
            (1, MemoryGuard::MinFreeRam(1), 9, 0),
        ] {
            let pool = eval_pool_without_killer(4, guard);
            let mut running = Vec::new();
            for _ in 0..others {
                running.push(pool.workers.wait_for_start(&Arc::default()).await);
            }
            for _ in 0..kills {
                pool.workers
                    .push_for_test(worker_killed_by_memory_guard("hydraJobs.a"));
            }
            pool.workers.push_for_test(replying_worker(
                &fake_list_ok_response(&["hydraJobs.a"], vec![]),
                &format!("killed-{others}-{kills}-{failed}"),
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

            assert_eq!(discovery.errors.len(), failed, "{:?}", discovery.errors);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_evaluation_between_kills_uses_up_no_pause() {
        let dir = tempfile::tempdir().unwrap();
        let [used, waited] = ["used", "waited"].map(|name| dir.path().join(name));
        let answer = fake_list_ok_response(&["hydraJobs.a"], vec![]);
        let answer = response_file(&[answer], "after-long-evaluation");
        let pool = eval_pool_without_killer(1, MemoryGuard::MinFreeRam(1));
        for _ in 0..4 {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(format!(
                "head -c 1 >/dev/null; echo >>'{0}'; n=$(wc -l <'{0}'); [ $n -ne 2 ] || until [ -e '{1}' ]; do sleep 0.01; done; [ $n -gt 3 ] || kill -9 $$; cat '{2}'; cat >/dev/null",
                used.display(),
                waited.display(),
                answer.display()
            ));
            let mut worker = EvalWorker::from_command(cmd).expect("spawn sh");
            worker.pid_guard.live = Some(Arc::default());
            pool.workers.push_for_test(worker);
        }
        let second_try_lasts_long = async {
            while std::fs::read(&used).map_or(0, |lines| lines.len()) < 2 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            tokio::time::sleep(Duration::from_secs(360)).await;
            std::fs::write(&waited, "").unwrap();
        };

        let (target, refuse) = (
            placeholder_repo_eval_target(),
            RefuseDependencies("the test"),
        );
        let (discovery, ()) = tokio::join!(
            pool.list_attrs(&target, vec!["hydraJobs.a".into()], &refuse, &|_| {}),
            second_try_lasts_long
        );

        let errors = discovery.expect("list").errors;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(pool.workers.idle_count(), 1, "answered by the fourth one");
    }

    #[tokio::test(start_paused = true)]
    async fn planning_goes_on_after_memory_used_by_others() {
        for (guard, kills, evaluators, planned) in [
            (MemoryGuard::MinFreeRam(1), 3, 4, true),
            (MemoryGuard::MinFreeRam(1), 20, 7, false),
            (MemoryGuard::MaxTotal(1), 3, 2, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let used = dir.path().join("used");
            let answer = EvalResponse::PlanOk {
                shards: vec![],
                errors: vec![],
            };
            let answer = response_file(&[answer], &format!("planned-{evaluators}"));
            let pool = eval_pool_without_killer(1, guard);
            for _ in 0..=kills {
                let mut cmd = Command::new("sh");
                cmd.arg("-c").arg(format!(
                    "head -c 1 >/dev/null; echo >>'{0}'; [ $(wc -l <'{0}') -gt {kills} ] || kill -9 $$; cat '{1}'; cat >/dev/null",
                    used.display(),
                    answer.display()
                ));
                let mut worker = EvalWorker::from_command(cmd).expect("spawn sh");
                worker.pid_guard.live = Some(Arc::default());
                pool.workers.push_for_test(worker);
            }

            let result = pool
                .plan(
                    &placeholder_repo_eval_target(),
                    vec!["hydraJobs.*".into()],
                    &RefuseDependencies("the test"),
                )
                .await;

            assert_eq!(result.is_ok(), planned, "{result:?}");
            let used = std::fs::read_to_string(used).unwrap();
            assert_eq!(used.lines().count(), evaluators);
        }
    }

    fn small_reply_else_killed_worker(small: &std::path::Path) -> EvalWorker {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!(
            "head -c 4 >/dev/null; dd bs=65536 count=1 2>/dev/null | grep -aq small || kill -9 $$; cat '{}'; cat >/dev/null",
            small.display()
        ));
        let mut worker = EvalWorker::from_command(cmd).expect("spawn sh");
        worker.pid_guard.live = Some(Arc::default());
        worker
    }

    #[tokio::test]
    async fn paused_attributes_hold_up_no_other_attribute() {
        let small_found = |limit: usize, large: usize| async move {
            let pool = eval_pool_without_killer(limit, MemoryGuard::MinFreeRam(1));
            let small = fake_list_ok_response(&["hydraJobs.small"], vec![]);
            let small = response_file(&[small], &format!("small-{limit}"));
            let attrs = (0..large)
                .map(|i| format!("hydraJobs.large{i}"))
                .chain(["hydraJobs.small".to_owned()])
                .collect();
            let found = tokio::sync::Notify::new();
            let (target, refuse) = (
                placeholder_repo_eval_target(),
                RefuseDependencies("the test"),
            );
            let notify = |_| found.notify_one();
            let new_evaluators = async {
                loop {
                    if pool.workers.idle_count() < limit {
                        pool.workers
                            .push_for_test(small_reply_else_killed_worker(&small));
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::select! {
                () = found.notified() => true,
                () = tokio::time::sleep(Duration::from_secs(8)) => false,
                () = new_evaluators => false,
                _ = pool.list_attrs(&target, attrs, &refuse, &notify) => false,
            }
        };
        assert_eq!(
            tokio::join!(small_found(1, 1), small_found(4, 4)),
            (true, true)
        );
    }

    #[tokio::test]
    async fn a_paused_attribute_holds_up_no_returned_name() {
        let pool = eval_pool_without_killer(4, MemoryGuard::MinFreeRam(1));
        let target = placeholder_repo_eval_target();
        let first_request = crate::ipc::EvalRequest::List {
            eval_target: target.clone(),
            wildcards: vec!["hydraJobs.*".into()],
            only: None,
            run_overrides: None,
        };
        let request_bytes = crate::ipc::encode_request(&first_request).unwrap().len() + 4;
        let returned = crate::ipc::DiscoveryShard {
            pattern: "hydraJobs.*".into(),
            only: Some(vec!["a".into(), "b".into()]),
        };
        let first_answer = fake_list_ok_response(&["hydraJobs.x"], vec![returned]);
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!(
            "sleep 1; cat '{}'; head -c {request_bytes} >/dev/null; head -c 1 >/dev/null; kill -9 $$",
            response_file(&[first_answer], "returned").display()
        ));
        let mut killed_later = EvalWorker::from_command(cmd).expect("spawn sh");
        killed_later.pid_guard.live = Some(Arc::default());
        killed_later.record_loaded_patterns(&target, ["hydraJobs.*".to_owned()]);
        pool.workers.push_for_test(killed_later);

        let names = tokio::sync::Semaphore::new(0);
        let found = |items: Vec<crate::ipc::ResolvedItem>| {
            if items.iter().any(|item| item.attr == "hydraJobs.x") {
                pool.workers.push_for_test(replying_worker(
                    &fake_list_ok_response(&["hydraJobs.b"], vec![]),
                    "returned-b",
                ));
            }
            names.add_permits(items.len());
        };
        let refuse = RefuseDependencies("the test");
        let both_found = tokio::select! {
            _ = names.acquire_many(2) => true,
            () = tokio::time::sleep(Duration::from_secs(8)) => false,
            _ = pool.list_attrs(&target, vec!["hydraJobs.*".into()], &refuse, &found) => false,
        };
        assert!(both_found);
    }

    #[tokio::test]
    async fn an_abort_ends_a_pause_at_once() {
        let pool = eval_pool_without_killer(1, MemoryGuard::MinFreeRam(1));
        for _ in 0..3 {
            pool.workers
                .push_for_test(worker_killed_by_memory_guard("hydraJobs.a"));
        }
        let (target, refuse) = (
            placeholder_repo_eval_target(),
            RefuseDependencies("the test"),
        );
        let paused = async {
            while pool.workers.idle_count() == 3 || pool.workers.in_use_count() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            _ = pool.list_attrs(&target, vec!["hydraJobs.a".into()], &refuse, &|_| {}) => {
                panic!("the pause lasts longer")
            }
            () = paused => {}
        }
        assert_eq!(pool.workers.idle_count(), 2);
        assert!(!pool.workers.start_order.has_in_use_or_waiting());
    }

    #[tokio::test]
    async fn many_attributes_load_the_flake_with_the_names_of_their_set() {
        let dir = tempfile::tempdir().unwrap();
        let requests = dir.path().join("requests");
        let pool = eval_pool(16, MemoryGuard::None);
        for _ in 0..4 {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(format!("cat >>'{}'", requests.display()));
            let worker = EvalWorker::from_command(cmd).expect("spawn sh");
            pool.workers.push_for_test(worker);
        }
        let attributes = (0..40).map(|i| format!("hydraJobs.a{i}")).collect();
        let target = placeholder_repo_eval_target();
        let dependencies = RefuseDependencies("the test");
        let requested = async {
            while !std::fs::read(&requests)
                .is_ok_and(|sent| String::from_utf8_lossy(&sent).contains("hydraJobs.*"))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            _ = pool.list_attrs(&target, attributes, &dependencies, &|_| {}) => {
                panic!("the evaluators never answer")
            }
            () = requested => {}
        }
    }

    #[tokio::test]
    async fn expired_idle_workers_are_not_counted() {
        let pool = pool(16);
        let mut expired = silent_worker();
        expired.started_at = Instant::now().checked_sub(MAX_WORKER_AGE).unwrap();
        pool.push_for_test(expired);
        pool.push_for_test(silent_worker_with_flake());

        assert_eq!(pool.idle_count(), 1);
    }

    pub(in crate::pool) fn eval_pool(workers: usize, memory: MemoryGuard) -> Arc<EvalPool> {
        EvalPool::new(EvalPoolConfig {
            workers,
            max_rss: u64::MAX,
            memory,
            cache_dir: String::new(),
            trace_dir: None,
            metrics: false,
            fetch_through_parent: false,
            request_timeout: None,
            daemon_socket_path: None,
            drv_in_ram: false,
        })
    }

    fn started_state() -> EvalWorkerState {
        EvalWorkerState {
            eval_target: placeholder_repo_eval_target(),
            patterns: HashSet::new(),
            evaluated_attribute: true,
        }
    }

    fn silent_worker_with_flake() -> EvalWorker {
        let mut worker = silent_worker();
        worker.state = Some(started_state());
        worker
    }

    #[tokio::test]
    async fn process_switching_flake_counts_as_not_loaded() {
        let pool = pool(1);
        let evaluation = Arc::default();
        pool.push_for_test(silent_worker_with_flake());
        let loaded = placeholder_repo_eval_target();
        let other = FlakeEvalTarget {
            repository: "other".into(),
            ..loaded.clone()
        };

        assert!(pool.has_idle_worker_with_flake(&evaluation, &loaded));
        assert!(!pool.has_idle_worker_with_flake(&evaluation, &other));
    }
}
