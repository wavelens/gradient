/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod disk_speed;

use std::path::Path;
use std::sync::{LazyLock, OnceLock};
use std::time::Instant;

use crate::count::clamp_to_u32;
use gradient_storage::{DiskSpace, disk_space_of_dir};
use gradient_wire::types::WorkerDiskSpace;
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};
use tracing::warn;

pub use disk_speed::read_disk_speed;

const BYTES_PER_MB: u64 = 1024 * 1024;

pub struct HostStatic {
    pub cpu_count: u32,
    pub ram_total_mb: u64,
}

fn read_host(refreshes: RefreshKind) -> Option<System> {
    System::new_with_specifics(refreshes)
        .inspect_err(|error| warn!(%error, "Can't read CPU and memory of the host"))
        .ok()
}

static HOST_STATIC: LazyLock<HostStatic> = LazyLock::new(|| {
    let sys = read_host(
        RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::nothing())
            .with_memory(MemoryRefreshKind::nothing().with_ram()),
    );
    let (cpus, total_memory) = sys.map_or((0, 0), |sys| (sys.cpus().len(), sys.total_memory()));
    HostStatic {
        cpu_count: clamp_to_u32(cpus.max(1)),
        ram_total_mb: (total_memory / BYTES_PER_MB).max(1),
    }
});

pub fn host_static() -> &'static HostStatic {
    &HOST_STATIC
}

pub struct HostDynamic {
    pub ram_free_mb: u64,
    pub cpu_usage_pct: f32,
}

/// CPU usage needs two samples spaced by at least [`sysinfo::MINIMUM_CPU_UPDATE_INTERVAL`].
/// This function is blocking for one short sleep to return a meaningful percentage.
pub fn host_dynamic() -> Option<HostDynamic> {
    let mut sys = read_host(
        RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::nothing().with_usage())
            .with_memory(MemoryRefreshKind::nothing().with_ram()),
    )?;
    sys.refresh_cpu_all();
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
    sys.refresh_cpu_all();
    sys.refresh_memory();
    Some(HostDynamic {
        ram_free_mb: sys.available_memory() / BYTES_PER_MB,
        cpu_usage_pct: sys.global_cpu_usage(),
    })
}

const MIN_FREE_DISK_BYTES: u64 = 2 * 1024 * 1024 * 1024;

fn is_free_space_below_minimum(disk: &DiskSpace) -> bool {
    disk.free_bytes < MIN_FREE_DISK_BYTES.min(disk.total_bytes / 20)
}

pub fn read_worker_disk_space(nix_store: &Path, base_dir: &Path) -> Option<WorkerDiskSpace> {
    let read = |dir: &Path| {
        disk_space_of_dir(dir)
            .inspect_err(
                |error| warn!(%error, dir = %dir.display(), "Can't read the free disk space"),
            )
            .ok()
    };
    let (nix_store, base_dir) = (read(nix_store)?, read(base_dir)?);
    Some(WorkerDiskSpace {
        nix_store_free_mb: nix_store.free_bytes / BYTES_PER_MB,
        base_dir_free_mb: base_dir.free_bytes / BYTES_PER_MB,
        nearly_full: is_free_space_below_minimum(&nix_store)
            || is_free_space_below_minimum(&base_dir),
    })
}

const BENCH_ITERATIONS: u64 = 5_000_000;
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const SCORE_MIN: u32 = 1;
const SCORE_MAX: u32 = 100_000;

pub fn cpu_core_score() -> u32 {
    static SCORE: OnceLock<u32> = OnceLock::new();
    *SCORE.get_or_init(benchmark_cpu_core_score)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "clamped to the score range"
)]
fn benchmark_cpu_core_score() -> u32 {
    let start = Instant::now();
    let mut hash: u64 = FNV_OFFSET;
    for i in 0..BENCH_ITERATIONS {
        hash ^= i;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    let elapsed = start.elapsed();
    std::hint::black_box(hash);

    let elapsed_ms = elapsed.as_secs_f64() * 1_000.0;
    if elapsed_ms <= 0.0 {
        return SCORE_MAX;
    }
    let ops_per_ms = BENCH_ITERATIONS as f64 / elapsed_ms;
    (ops_per_ms / 100.0)
        .round()
        .clamp(f64::from(SCORE_MIN), f64::from(SCORE_MAX)) as u32
}
