/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result};
use futures::stream::{FuturesUnordered, StreamExt};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, trace, warn};

use super::derivation_folder::{PendingDerivationFolder, new_folder_directories};
use super::live_thunks::LiveThunks;
use super::lock;
use super::memory::{MemoryGuard, REAP_COOLDOWN, REAPER_INTERVAL, pressured, rss_of_pid, victim};
use super::transport::{EvalWorker, EvalWorkerCrash, SpawnConfig};
use crate::ipc::FlakeEvalTarget;

const PRESSURE_BACKOFF: Duration = Duration::from_millis(200);

const START_RETRY_PAUSES: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(5)];

const IDLE_WORKER_LIFETIME: Duration = Duration::from_secs(5 * 60);

#[derive(Debug)]
pub(super) struct EvalWorkerPool {
    idle: Arc<Mutex<Vec<EvalWorker>>>,
    semaphore: Arc<Semaphore>,
    max: usize,
    max_rss: u64,
    guard: MemoryGuard,
    spawn: SpawnConfig,
    shutting_down: Arc<AtomicBool>,
    live: Arc<Mutex<HashSet<u32>>>,
    under_pressure: Arc<AtomicBool>,
    in_use: Arc<AtomicUsize>,
    thunks: Arc<LiveThunks>,
    new_evaluator_folder: Option<Mutex<Weak<PendingDerivationFolder>>>,
}

impl EvalWorkerPool {
    pub(super) fn new(
        workers: usize,
        max_rss: u64,
        guard: MemoryGuard,
        spawn: SpawnConfig,
        thunks: Arc<LiveThunks>,
        drv_in_ram: bool,
    ) -> Self {
        let max = workers.max(1);
        Self {
            idle: Arc::new(Mutex::new(Vec::new())),
            semaphore: Arc::new(Semaphore::new(max)),
            max,
            max_rss,
            guard,
            spawn,
            shutting_down: Arc::new(AtomicBool::new(false)),
            live: Arc::new(Mutex::new(HashSet::new())),
            under_pressure: Arc::new(AtomicBool::new(false)),
            in_use: Arc::new(AtomicUsize::new(0)),
            thunks,
            new_evaluator_folder: drv_in_ram.then(Mutex::default),
        }
    }

    pub(super) fn max(&self) -> usize {
        self.max
    }

    pub(super) fn live_thunks(&self) -> Arc<LiveThunks> {
        Arc::clone(&self.thunks)
    }

    pub(super) fn live_pids(&self) -> Vec<u32> {
        lock(&self.live).iter().copied().collect()
    }

    pub(super) fn note_pressure(&self, pressured: bool) {
        self.under_pressure.store(pressured, Ordering::Relaxed);
    }

    pub(super) async fn acquire_with_retries(
        &self,
        pattern: Option<(&FlakeEvalTarget, &str)>,
    ) -> Result<PooledEvalWorker> {
        for pause in START_RETRY_PAUSES {
            match self.acquire(pattern).await {
                Err(error) if error.is::<EvalWorkerCrash>() => {
                    warn!(
                        error = %format!("{error:#}"),
                        "A new evaluator failed to start. Trying again after a pause."
                    );
                    tokio::time::sleep(pause).await;
                }
                acquired => return acquired,
            }
        }
        self.acquire(pattern).await
    }

    async fn acquire(&self, pattern: Option<(&FlakeEvalTarget, &str)>) -> Result<PooledEvalWorker> {
        let permit = Arc::clone(&self.semaphore)
            .acquire_owned()
            .await
            .map_err(|_| anyhow::anyhow!("EvalWorkerPool semaphore closed"))?;

        let in_use = self.wait_for_start().await;
        let worker = loop {
            let (evaluators_to_shutdown, candidate) = {
                let mut idle = lock(&self.idle);
                let evaluators_to_shutdown: Vec<EvalWorker> = idle
                    .extract_if(.., |worker| worker.needs_shutdown(self.max_rss))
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
                        Arc::clone(&self.thunks),
                        self.pending_evaluator_folder(),
                    )
                    .await
                    .context(EvalWorkerCrash("spawn fresh eval worker".into()))?;
                }
            }
        };

        Ok(PooledEvalWorker {
            worker: Some(worker),
            idle: Arc::clone(&self.idle),
            healthy: true,
            max_rss: self.max_rss,
            shutting_down: Arc::clone(&self.shutting_down),
            _in_use: in_use,
            _permit: permit,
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

    async fn wait_for_start(&self) -> EvaluatorInUseGuard {
        let mut warned = false;
        loop {
            let low_memory = self.guard.is_active() && self.under_pressure.load(Ordering::Relaxed);
            if let Some(in_use) = EvaluatorInUseGuard::claim(&self.in_use, low_memory) {
                return in_use;
            }
            if !warned {
                warned = true;
                warn!(
                    "Insufficient memory. New evaluations wait for the current evaluation to complete."
                );
            }
            self.release_idle().await;
            tokio::time::sleep(PRESSURE_BACKOFF).await;
        }
    }

    pub(super) async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.semaphore.close();
        self.release_idle().await;
    }

    pub(super) async fn release_idle(&self) {
        self.shutdown_idle_evaluators(Duration::ZERO).await;
    }

    async fn shutdown_idle_evaluators(&self, min_idle: Duration) {
        let drained: Vec<EvalWorker> = lock(&self.idle)
            .extract_if(.., |worker| worker.idle_since.elapsed() >= min_idle)
            .collect();
        if drained.is_empty() {
            return;
        }
        debug!(count = drained.len(), "releasing idle eval workers");
        let mut tasks: FuturesUnordered<_> = drained.into_iter().map(|w| w.shutdown()).collect();
        while tasks.next().await.is_some() {}
    }

    fn take_idle_evaluator(&self, pid: u32) -> Option<EvalWorker> {
        let mut idle = lock(&self.idle);
        let at = idle.iter().position(|worker| worker.spawned_pid() == pid)?;
        Some(idle.swap_remove(at))
    }

    pub(super) fn idle_count(&self) -> usize {
        self.count_usable_idle_workers_matching(|_| true)
    }

    pub(super) fn has_idle_worker_with_flake(&self, eval_target: &FlakeEvalTarget) -> bool {
        self.count_usable_idle_workers_matching(|worker| worker.is_flake_loaded(eval_target)) > 0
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

    fn count_usable_idle_workers_matching(&self, matches: impl Fn(&EvalWorker) -> bool) -> usize {
        lock(&self.idle)
            .iter()
            .filter(|worker| matches(worker) && !worker.needs_shutdown(self.max_rss))
            .count()
    }

    #[cfg(test)]
    pub(super) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(super) fn push_for_test(&self, worker: EvalWorker) {
        lock(&self.idle).push(worker);
    }
}

fn pick_loaded_idle_evaluator_by_memory(
    idle: &[EvalWorker],
    pattern: Option<(&FlakeEvalTarget, &str)>,
) -> Option<usize> {
    idle.iter()
        .enumerate()
        .min_by_key(|(_, worker)| {
            let loaded = pattern.is_some_and(|(eval_target, pattern)| {
                worker
                    .loaded_wildcard_patterns(eval_target)
                    .is_some_and(|patterns| patterns.contains(pattern))
            });
            (!loaded, worker.rss_bytes())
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
    _permit: OwnedSemaphorePermit,
}

struct EvaluatorInUseGuard(Arc<AtomicUsize>);

impl EvaluatorInUseGuard {
    fn claim(in_use: &Arc<AtomicUsize>, only_if_unused: bool) -> Option<Self> {
        in_use
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                (count == 0 || !only_if_unused).then_some(count + 1)
            })
            .ok()
            .map(|_| Self(Arc::clone(in_use)))
    }
}

impl Drop for EvaluatorInUseGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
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
        pool.shutdown_idle_evaluators(IDLE_WORKER_LIFETIME).await;
    }
}

/// A cooldown between reaps, keeping a host under pressure out of a restart storm.
pub(super) async fn reap_loop(pool: Weak<EvalWorkerPool>, guard: MemoryGuard) {
    use sysinfo::{MemoryRefreshKind, RefreshKind, System};
    if !guard.is_active() {
        return;
    }
    let mut sys = match System::new_with_specifics(
        RefreshKind::nothing().with_memory(MemoryRefreshKind::nothing().with_ram()),
    ) {
        Ok(sys) => sys,
        Err(error) => {
            warn!(%error, "Memory guard can't start because host memory reads fail.");
            return;
        }
    };
    let mut interval = tokio::time::interval(REAPER_INTERVAL);
    let mut last_reap: Option<Instant> = None;
    let mut reported_no_victim = false;
    loop {
        interval.tick().await;
        let Some(pool) = pool.upgrade() else {
            return;
        };

        sys.refresh_memory();
        let available = sys.available_memory();
        let candidates: Vec<(u32, u64)> = pool
            .live_pids()
            .into_iter()
            .filter_map(|pid| rss_of_pid(pid).map(|rss| (pid, rss)))
            .collect();
        let over_guard = pressured(&guard, &candidates, available);
        pool.note_pressure(over_guard);
        if !over_guard {
            reported_no_victim = false;
            continue;
        }
        if last_reap.is_some_and(|at| at.elapsed() < REAP_COOLDOWN) {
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
    use super::super::fan_out::DOUBLE_EVALUATORS_AFTER;
    use super::super::transport::{EvalWorkerState, MAX_WORKER_AGE};
    use super::super::{EvalPool, EvalPoolConfig, RefuseDependencies};
    use super::*;
    use crate::ipc::{EvalResponse, placeholder_repo_eval_target};
    use std::path::PathBuf;
    use tokio::process::Command;

    fn fake_worker() -> EvalWorker {
        EvalWorker::from_command(Command::new("cat"), Arc::default()).expect("spawn cat")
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
        EvalWorker::from_command(cmd, Arc::default()).expect("spawn sh")
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    fn pool(workers: usize, guard: MemoryGuard) -> EvalWorkerPool {
        EvalWorkerPool::new(
            workers,
            2 * GIB,
            guard,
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
            Arc::default(),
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
        let pool = pool(2, MemoryGuard::None);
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
        let pool = pool(1, MemoryGuard::None);
        let expired = expired_folder();
        *lock(pool.new_evaluator_folder.as_ref().unwrap()) = Arc::downgrade(&expired);
        pool.push_for_test(fake_worker());
        let mut old = pool.acquire(None).await.expect("acquire");
        old.derivation_folder = Some(EvaluatorDerivationFolder(Arc::clone(&expired)));

        let next = pool.pending_evaluator_folder().unwrap();
        assert!(!Arc::ptr_eq(&next, &expired));
        let mut new = fake_worker();
        new.derivation_folder = Some(EvaluatorDerivationFolder(next));

        drop(old);
        assert_eq!(pool.idle_count(), 0);

        pool.push_for_test(new);
        drop(pool.acquire(None).await.expect("acquire"));
        assert_eq!(pool.idle_count(), 1);
    }

    #[tokio::test]
    async fn failed_evaluation_retry_uses_new_folder_and_removes_old_idle_evaluator() {
        let pool = pool(1, MemoryGuard::None);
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

        let retry = pool.acquire(None).await.expect("acquire");

        let folder = &retry.derivation_folder.as_ref().unwrap().0;
        assert!(Arc::ptr_eq(folder, &new), "the retry got the closed folder");
        assert_eq!(pool.idle_count(), 0);
        let failed_path = failed.path().to_owned();
        drop(failed);
        wait_until_folder_gone(&failed_path).await;
    }

    #[tokio::test]
    async fn every_kill_of_an_evaluator_creates_gc_roots() {
        let pool = pool(1, MemoryGuard::None);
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
        drop(pool.acquire(None).await.expect("acquire"));
        wait_until_folder_gone(&dead_while_idle).await;
        assert_eq!(gc_roots.try_recv(), Ok(dead_while_idle));
        pool.release_idle().await;

        let failed = evaluator(fake_worker());
        let mut worker = pool.acquire(None).await.expect("acquire");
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
        EvalWorker::from_command(cmd, Arc::default()).expect("spawn sh")
    }

    pub(in crate::pool) fn replying_worker(resp: &EvalResponse, tag: &str) -> EvalWorker {
        replying_worker_times(resp, tag, 1)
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
        EvalWorker::from_command(cmd, Arc::default()).expect("spawn sh")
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
        let pool = pool(3, MemoryGuard::None);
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
                let worker = pool.acquire(Some((&target, pattern))).await;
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
        let pool = pool(1, MemoryGuard::None);
        pool.push_for_test(silent_worker());

        let mut worker = pool.acquire(None).await.expect("acquire");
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
        let pool = pool(1, MemoryGuard::None);
        pool.push_for_test(fake_worker());

        let mut old = pool.acquire(None).await.expect("acquire");
        old.started_at = Instant::now().checked_sub(MAX_WORKER_AGE).unwrap();
        drop(old);

        assert_eq!(pool.idle_count(), 0);
    }

    #[tokio::test]
    async fn a_worker_with_a_failed_import_or_fetch_is_not_reused() {
        let pool = pool(1, MemoryGuard::None);
        pool.push_for_test(fake_worker());

        let mut failed = pool.acquire(None).await.expect("acquire");
        failed.has_failed_import_or_fetch = true;
        drop(failed);

        assert_eq!(pool.idle_count(), 0);
    }

    #[tokio::test]
    async fn only_workers_idle_for_long_are_stopped() {
        let pool = pool(2, MemoryGuard::None);
        let mut unused = fake_worker();
        unused.idle_since = Instant::now().checked_sub(IDLE_WORKER_LIFETIME).unwrap();
        pool.push_for_test(unused);
        pool.push_for_test(fake_worker());

        pool.shutdown_idle_evaluators(IDLE_WORKER_LIFETIME).await;

        assert_eq!(pool.idle_count(), 1);
    }

    #[tokio::test]
    async fn completed_call_worker_returns_to_idle() {
        let pool = pool(1, MemoryGuard::None);
        pool.push_for_test(replying_worker(
            &EvalResponse::PlanOk {
                shards: vec![],
                errors: vec![],
            },
            "planok",
        ));

        let mut worker = pool.acquire(None).await.expect("acquire");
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
        let pool = pool(4, MemoryGuard::None);
        let live = fake_worker();
        let live_pid = live.pid();
        assert!(live_pid.is_some());

        pool.push_for_test(live);
        pool.push_for_test(dead_worker().await);

        let worker = pool.acquire(None).await.expect("acquire a live worker");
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
        let pool = pool(2, MemoryGuard::None);
        pool.push_for_test(fake_worker());
        pool.push_for_test(fake_worker());
        assert_eq!(pool.idle_count(), 2);

        tokio::time::timeout(Duration::from_secs(6), pool.release_idle())
            .await
            .expect("release completes within the per-worker grace budget");
        assert_eq!(pool.idle_count(), 0, "release drains the idle workers");
        assert!(
            !pool.is_shutting_down(),
            "release must leave the pool usable (semaphore open)"
        );

        pool.push_for_test(fake_worker());
        let w = pool.acquire(None).await.expect("acquire after release");
        assert!(w.pid().is_some());
    }

    #[tokio::test]
    async fn shutdown_with_no_idle_workers_returns_immediately() {
        let pool = pool(2, MemoryGuard::None);
        tokio::time::timeout(Duration::from_secs(1), pool.shutdown())
            .await
            .expect("shutdown should not hang on empty pool");
        assert!(pool.is_shutting_down());
        assert_eq!(pool.idle_count(), 0);
    }

    #[tokio::test]
    async fn shutdown_drains_idle_workers_gracefully() {
        let pool = pool(2, MemoryGuard::None);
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
        let pool = pool(2, MemoryGuard::None);
        pool.shutdown().await;
        match pool.acquire(None).await {
            Ok(_) => panic!("acquire after shutdown must fail"),
            Err(e) => assert!(
                e.to_string().contains("semaphore closed"),
                "unexpected error: {e}"
            ),
        }
    }

    #[tokio::test]
    async fn inflight_worker_shuts_down_gracefully_on_pool_shutdown() {
        let pool = Arc::new(pool(1, MemoryGuard::None));
        pool.push_for_test(fake_worker());

        let pooled = pool.acquire(None).await.expect("acquire");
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
    async fn acquire_waits_only_while_a_guard_reports_pressure() {
        let pool = pool(2, MemoryGuard::MinFreeRam(1024));
        pool.push_for_test(fake_worker());
        pool.push_for_test(fake_worker());
        let _held = pool.acquire(None).await.expect("first permit");
        pool.note_pressure(true);

        let blocked = tokio::time::timeout(Duration::from_millis(200), pool.acquire(None)).await;
        assert!(
            blocked.is_err(),
            "a checkout under an active guard must back off"
        );

        pool.note_pressure(false);
        let next = tokio::time::timeout(Duration::from_secs(1), pool.acquire(None)).await;
        assert!(next.is_ok(), "clearing the pressure lets the pool go on");
    }

    #[tokio::test]
    async fn checkouts_waiting_under_pressure_go_on_one_after_the_other() {
        let pool = Arc::new(pool(3, MemoryGuard::MinFreeRam(1024)));
        let held = {
            pool.push_for_test(fake_worker());
            pool.acquire(None).await.expect("first permit")
        };
        pool.note_pressure(true);
        let waiters: Vec<_> = (0..2)
            .map(|_| {
                let pool = Arc::clone(&pool);
                tokio::spawn(async move { pool.wait_for_start().await })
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
            assert_eq!(pool.in_use.load(Ordering::SeqCst), 1);
            drop(in_use);
        }
    }

    #[tokio::test]
    async fn an_unguarded_pool_ignores_pressure() {
        let pool = pool(2, MemoryGuard::None);
        pool.push_for_test(fake_worker());
        pool.push_for_test(fake_worker());
        let _held = pool.acquire(None).await.expect("first permit");
        pool.note_pressure(true);

        let next = tokio::time::timeout(Duration::from_millis(500), pool.acquire(None)).await;
        assert!(next.is_ok(), "no guard means no backoff");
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

    fn forty_attributes() -> Vec<String> {
        (0..40).map(|i| format!("hydraJobs.a{i}")).collect()
    }

    async fn slots_taken_after_waits(pool: &EvalPool, waits: [Duration; 3]) -> [usize; 3] {
        let target = placeholder_repo_eval_target();
        let dependencies = RefuseDependencies("the test");
        let listed = pool.list_attrs(&target, forty_attributes(), &dependencies, &|_| {});
        let sampled = async {
            for _ in 0..12 {
                pool.workers.push_for_test(silent_worker_with_flake());
            }
            let mut slots = [0; 3];
            for (slot, wait) in slots.iter_mut().zip(waits) {
                tokio::time::sleep(wait).await;
                *slot = 16 - pool.workers.semaphore.available_permits();
            }
            slots
        };
        tokio::select! {
            biased;
            _ = listed => panic!("the evaluators never answer"),
            slots = sampled => slots,
        }
    }

    async fn slots_around_two_doublings(pool: &EvalPool) -> [usize; 3] {
        let doubling = DOUBLE_EVALUATORS_AFTER;
        slots_taken_after_waits(pool, [doubling / 2, doubling, doubling]).await
    }

    #[tokio::test]
    async fn slow_attributes_raise_process_count() {
        let pool = eval_pool(16, MemoryGuard::None);
        for _ in 0..4 {
            pool.workers.push_for_test(silent_worker_with_flake());
        }

        assert_eq!(slots_around_two_doublings(&pool).await, [4, 8, 16]);
    }

    #[tokio::test]
    async fn flake_load_does_not_increase_process_count() {
        let dir = tempfile::tempdir().unwrap();
        let requests = dir.path().join("requests");
        let pool = eval_pool(16, MemoryGuard::None);
        for _ in 0..4 {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(format!("cat >>'{}'", requests.display()));
            let worker = EvalWorker::from_command(cmd, Arc::default()).expect("spawn sh");
            pool.workers.push_for_test(worker);
        }

        assert_eq!(slots_around_two_doublings(&pool).await, [4, 4, 4]);
        let requests = std::fs::read(requests).unwrap();
        assert!(String::from_utf8_lossy(&requests).contains("hydraJobs.*"));
    }

    #[tokio::test]
    async fn wait_for_memory_does_not_increase_process_count() {
        let pool = eval_pool(16, MemoryGuard::MinFreeRam(u64::MAX));
        pool.workers.note_pressure(true);
        pool.workers.in_use.fetch_add(1, Ordering::SeqCst);

        assert_eq!(slots_around_two_doublings(&pool).await, [4, 4, 4]);
    }

    #[tokio::test]
    async fn expired_idle_workers_not_counted_at_start() {
        let pool = eval_pool(16, MemoryGuard::None);
        for _ in 0..12 {
            let mut expired = silent_worker();
            expired.started_at = Instant::now().checked_sub(MAX_WORKER_AGE).unwrap();
            pool.workers.push_for_test(expired);
        }
        for _ in 0..4 {
            pool.workers.push_for_test(silent_worker_with_flake());
        }

        let slots = slots_taken_after_waits(&pool, [Duration::ZERO; 3]).await;

        assert_eq!(slots[0], 4);
    }

    #[tokio::test]
    async fn process_switching_flake_counts_as_not_loaded() {
        let pool = pool(1, MemoryGuard::None);
        pool.push_for_test(silent_worker_with_flake());
        let loaded = placeholder_repo_eval_target();
        let other = FlakeEvalTarget {
            repository: "other".into(),
            ..loaded.clone()
        };

        assert!(pool.has_idle_worker_with_flake(&loaded));
        assert!(!pool.has_idle_worker_with_flake(&other));
    }

    #[tokio::test]
    async fn simultaneous_finish_counts_once() {
        let dir = tempfile::tempdir().unwrap();
        let pool = eval_pool(16, MemoryGuard::None);
        let answer = EvalResponse::ListOk {
            items: vec![],
            deferred: vec![],
            warnings: vec![],
            errors: vec![],
            stats: None,
        };
        let answer = response_file(&[answer], "together");
        for i in 0..4 {
            let mut cmd = Command::new("sh");
            cmd.current_dir(dir.path()).arg("-c").arg(format!(
                "until [ -e gate ]; do sleep 0.01; done; cat '{}'; touch done{i}; cat >/dev/null",
                answer.display()
            ));
            let mut worker = EvalWorker::from_command(cmd, Arc::default()).expect("spawn sh");
            worker.state = Some(started_state());
            pool.workers.push_for_test(worker);
        }

        let most = AtomicUsize::new(0);
        let target = placeholder_repo_eval_target();
        let dependencies = RefuseDependencies("the test");
        let listed = pool.list_attrs(&target, forty_attributes(), &dependencies, &|_| {});
        let record_most = std::future::poll_fn(|_| {
            most.fetch_max(pool.workers.in_use.load(Ordering::SeqCst), Ordering::SeqCst);
            std::task::Poll::<()>::Pending
        });
        let answer_together = async {
            std::fs::write(dir.path().join("gate"), "").unwrap();
            while !(0..4).all(|i| dir.path().join(format!("done{i}")).exists()) {
                std::thread::sleep(Duration::from_millis(5));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        tokio::select! {
            biased;
            _ = listed => panic!("36 calls stay unanswered"),
            () = record_most => {}
            () = answer_together => {}
        }

        assert_eq!(most.load(Ordering::SeqCst), 4);
    }
}
