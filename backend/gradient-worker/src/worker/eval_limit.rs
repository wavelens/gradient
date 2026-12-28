/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::time::{Duration, Instant};

use gradient_eval::pool::{
    AvailableMemoryReader, EvalPoolConfig, INITIAL_EVALUATOR_COUNT, MemoryGuard,
    own_cgroup_cpu_time_micros,
};
use gradient_util::sync::Mutex;
use sysinfo::{CpuRefreshKind, RefreshKind, System};
use tokio::time::MissedTickBehavior;
use tracing::warn;

use super::slots::{HasMemoryForOneMore, JobSlotCounts};

const HOST_USAGE_TICK_INTERVAL: Duration = Duration::from_secs(2);

pub(crate) async fn update_eval_limit_from_host_usage(
    slot_counts: Arc<JobSlotCounts>,
    pool: EvalPoolConfig,
    has_memory_for_one_more: HasMemoryForOneMore,
) {
    let mut idle_cpu = match IdleCpuSampler::new() {
        Ok(idle_cpu) => idle_cpu,
        Err(error) => {
            warn_about_unreadable_host_usage(&error);
            return;
        }
    };
    let mut interval = tokio::time::interval(HOST_USAGE_TICK_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let idle_cores = idle_cpu.idle_cores_since_last_call();
        slot_counts.set_max_from_running(|running| {
            concurrent_evaluation_limit(
                running,
                pool.workers,
                idle_cores,
                &*has_memory_for_one_more,
            )
        });
    }
}

pub(crate) fn extra_eval_memory_check(pool: EvalPoolConfig) -> HasMemoryForOneMore {
    match AvailableMemoryReader::new() {
        Ok(memory) => {
            let memory = Mutex::new(memory);
            Arc::new(move |running| {
                let available = memory.lock().read_available_bytes();
                has_memory_for_extra_evaluation(running, &pool, available)
            })
        }
        Err(error) => {
            warn_about_unreadable_host_usage(&error);
            Arc::new(|_| false)
        }
    }
}

fn warn_about_unreadable_host_usage(error: &sysinfo::Error) {
    warn!(%error, "The worker can't read host free RAM and CPU usage. From now on this worker can run only one evaluation at a time.");
}

struct IdleCpuSampler {
    system: System,
    allowed_cores: f32,
    last_cpu_time: Option<(Instant, u64)>,
}

impl IdleCpuSampler {
    fn new() -> Result<Self, sysinfo::Error> {
        Ok(Self {
            system: System::new_with_specifics(
                RefreshKind::nothing().with_cpu(CpuRefreshKind::nothing().with_usage()),
            )?,
            allowed_cores: std::thread::available_parallelism()
                .map_or(f32::INFINITY, |cores| cores.get() as f32),
            last_cpu_time: None,
        })
    }

    fn idle_cores_since_last_call(&mut self) -> f32 {
        self.system.refresh_cpu_usage();
        let host_idle_cores: f32 = self
            .system
            .cpus()
            .iter()
            .map(|cpu| 1.0 - cpu.usage() / 100.0)
            .sum();
        let cpu_time = own_cgroup_cpu_time_micros().map(|micros| (Instant::now(), micros));
        let used_cores = match (self.last_cpu_time, cpu_time) {
            (Some((then, before)), Some((now, after))) => {
                Duration::from_micros(after.saturating_sub(before))
                    .div_duration_f32(now.duration_since(then))
            }
            _ => 0.0,
        };
        self.last_cpu_time = cpu_time;
        host_idle_cores.min(self.allowed_cores - used_cores)
    }
}

fn concurrent_evaluation_limit(
    running: u32,
    evaluators: usize,
    idle_cores: f32,
    has_memory_for_one_more: &dyn Fn(u32) -> bool,
) -> u32 {
    let next = running.saturating_add(1);
    let has_place = running == 0
        || next as usize * INITIAL_EVALUATOR_COUNT <= evaluators
            && idle_cores >= INITIAL_EVALUATOR_COUNT as f32
            && has_memory_for_one_more(running);
    if has_place { next } else { running }
}

/// Evaluations need free RAM for one full subprocess pool each. Limited-access evaluations start
/// their own pool and can grow past `max_rss` in a single call.
fn has_memory_for_extra_evaluation(
    running: u32,
    pool: &EvalPoolConfig,
    available_ram_bytes: u64,
) -> bool {
    let ram_needed = u64::from(running.saturating_add(1))
        .saturating_mul(u64::try_from(pool.workers).unwrap_or(u64::MAX))
        .saturating_mul(pool.max_rss);
    ram_needed <= evaluator_ram_limit(pool.memory, available_ram_bytes)
}

fn evaluator_ram_limit(guard: MemoryGuard, available_ram_bytes: u64) -> u64 {
    match guard {
        MemoryGuard::None => available_ram_bytes,
        MemoryGuard::MinFreeRam(reserved) => available_ram_bytes.saturating_sub(reserved),
        MemoryGuard::MaxTotal(max) => available_ram_bytes.min(max),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_wire::messages::JobKind;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn pool(workers: usize, memory: MemoryGuard) -> EvalPoolConfig {
        EvalPoolConfig {
            workers,
            max_rss: 2 * GIB,
            memory,
            cache_dir: String::new(),
            trace_dir: None,
            metrics: false,
            fetch_through_parent: false,
            request_timeout: None,
            daemon_socket_path: None,
            drv_in_ram: false,
        }
    }

    #[test]
    fn an_idle_worker_takes_one_evaluation() {
        assert_eq!(concurrent_evaluation_limit(0, 16, 0.0, &|_| false), 1);
    }

    #[test]
    fn a_running_evaluation_leaves_a_place_only_with_idle_cores_and_free_memory() {
        assert_eq!(concurrent_evaluation_limit(1, 16, 4.0, &|_| true), 2);
        assert_eq!(concurrent_evaluation_limit(1, 16, 3.9, &|_| true), 1);
        assert_eq!(concurrent_evaluation_limit(1, 16, 4.0, &|_| false), 1);
        assert_eq!(concurrent_evaluation_limit(3, 16, 0.0, &|_| false), 3);
    }

    #[test]
    fn every_evaluation_keeps_its_initial_evaluators() {
        let limit =
            |evaluators, running| concurrent_evaluation_limit(running, evaluators, 64.0, &|_| true);

        assert_eq!(limit(1, 1), 1);
        assert_eq!(limit(7, 1), 1);
        assert_eq!(limit(8, 1), 2);
        assert_eq!(limit(16, 3), 4);
        assert_eq!(limit(16, 4), 4);
    }

    #[test]
    fn every_evaluation_needs_free_memory_for_a_full_subprocess_pool() {
        let has_memory = |running, ram_gib: u64| {
            has_memory_for_extra_evaluation(running, &pool(16, MemoryGuard::None), ram_gib * GIB)
        };

        assert!(has_memory(1, 64));
        assert!(!has_memory(1, 63));
        assert!(has_memory(2, 96));
        assert!(!has_memory(2, 95));
    }

    #[test]
    fn the_memory_limits_of_the_admin_bound_the_ram_budget() {
        let has_memory = |memory, ram_gib: u64| {
            has_memory_for_extra_evaluation(1, &pool(16, memory), ram_gib * GIB)
        };

        assert!(has_memory(MemoryGuard::MaxTotal(64 * GIB), 256));
        assert!(!has_memory(MemoryGuard::MaxTotal(63 * GIB), 256));
        assert!(!has_memory(MemoryGuard::MaxTotal(64 * GIB), 63));
        assert!(has_memory(MemoryGuard::MinFreeRam(192 * GIB), 256));
        assert!(!has_memory(MemoryGuard::MinFreeRam(193 * GIB), 256));
        assert!(!has_memory(MemoryGuard::MinFreeRam(300 * GIB), 256));
    }

    #[test]
    fn idle_cores_never_exceed_the_cores_this_process_may_use() {
        let mut idle_cpu = IdleCpuSampler::new().unwrap();
        idle_cpu.allowed_cores = 0.5;

        assert!(idle_cpu.idle_cores_since_last_call() <= 0.5);
        assert!(idle_cpu.idle_cores_since_last_call() <= 0.5);
    }

    #[tokio::test]
    async fn the_limit_returns_to_one_after_the_last_evaluation() {
        let has_memory = extra_eval_memory_check(pool(16, MemoryGuard::None));
        let counts = JobSlotCounts::new_without_evaluation_limit(8, 0, Arc::clone(&has_memory));
        let mut session = counts.register_session();
        session.mark_connected();
        counts.set_max_from_running(|_| 3);
        session.changed().await;

        tokio::select! {
            () = update_eval_limit_from_host_usage(
                Arc::clone(&counts),
                pool(16, MemoryGuard::None),
                has_memory,
            ) => {}
            () = session.changed() => {}
        }

        assert_eq!(session.job_limit_for_kind(&JobKind::Flake), 1);
    }
}
