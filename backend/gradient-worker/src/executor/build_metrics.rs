/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use gradient_util::sync::Mutex;
use gradient_wire::messages::{BuildMetrics, BuildUsageSample, ResourceUsageSegment};
use harmonia_protocol::daemon_wire::types2::{BuildResult, Microseconds};

const BYTES_PER_MB: u64 = 1_048_576;
const RESOURCE_SAMPLE_BUCKET: Duration = Duration::from_secs(10);
const MIN_PHASED_BUILD_MS: u64 = 60_000;
const MAX_RAW_RESOURCE_SAMPLES: usize = 512;
const MAX_RESOURCE_USAGE_SEGMENTS: usize = 6;
const SEGMENT_MERGE_DIFF_THRESHOLD: f64 = 0.20;

/// The daemon is reading these from the build's cgroup. A daemon without cgroups or without the
/// `build-resource-usage` feature is leaving all but the CPU times empty.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct ResourceUsage {
    cpu_usec: Option<u64>,
    memory_peak: Option<u64>,
    io_read_bytes: Option<u64>,
    io_write_bytes: Option<u64>,
    oom_kills: Option<u64>,
}

impl From<&BuildResult> for ResourceUsage {
    fn from(result: &BuildResult) -> Self {
        Self {
            cpu_usec: cpu_usec(result.cpu_user, result.cpu_system),
            memory_peak: result.memory_peak,
            io_read_bytes: result.io_read_bytes,
            io_write_bytes: result.io_write_bytes,
            oom_kills: result.oom_kills,
        }
    }
}

fn cpu_usec(user: Option<Microseconds>, system: Option<Microseconds>) -> Option<u64> {
    let us = |m: Microseconds| m.0.max(0) as u64;
    match (user, system) {
        (None, None) => None,
        (u, s) => Some(u.map(us).unwrap_or(0) + s.map(us).unwrap_or(0)),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BuildHost {
    pub build_cores: Option<NonZeroU32>,
    pub cpu_core_score: u32,
}

pub(super) static RUNNING_BUILDS: RunningBuilds = RunningBuilds::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResourceSample {
    duration_ms: u64,
    avg_millicores: u32,
    peak_ram_mb: u64,
}

struct RunningBuildPeakUnreclaimableRam {
    job_id: String,
    max_unreclaimable_memory_mb: Option<u64>,
    current_unreclaimable_memory_mb: Option<u64>,
    last_cpu_usage_usec: Option<u64>,
    last_cpu_sample_at: Option<Instant>,
    recent_cpu_millicores: Option<u32>,
    bucket_started_at: Option<Instant>,
    bucket_cpu_usage_usec_start: Option<u64>,
    bucket_peak_ram_mb: u64,
    samples: Vec<ResourceSample>,
}

impl RunningBuildPeakUnreclaimableRam {
    fn new(job_id: String) -> Self {
        Self {
            job_id,
            max_unreclaimable_memory_mb: None,
            current_unreclaimable_memory_mb: None,
            last_cpu_usage_usec: None,
            last_cpu_sample_at: None,
            recent_cpu_millicores: None,
            bucket_started_at: None,
            bucket_cpu_usage_usec_start: None,
            bucket_peak_ram_mb: 0,
            samples: Vec::new(),
        }
    }

    fn record_sample(&mut self, ram_mb: Option<u64>, cpu_usage_usec: Option<u64>, now: Instant) {
        if let Some(mb) = ram_mb {
            self.current_unreclaimable_memory_mb = Some(mb);
            self.max_unreclaimable_memory_mb = Some(
                self.max_unreclaimable_memory_mb
                    .map_or(mb, |peak| peak.max(mb)),
            );
            self.bucket_peak_ram_mb = self.bucket_peak_ram_mb.max(mb);
        }

        if let Some(cpu_usec) = cpu_usage_usec {
            if let (Some(prev_usec), Some(prev_at)) =
                (self.last_cpu_usage_usec, self.last_cpu_sample_at)
            {
                let wall_usec = u64::try_from(now.saturating_duration_since(prev_at).as_micros())
                    .unwrap_or(u64::MAX);
                if wall_usec > 0 {
                    let delta_usec = cpu_usec.saturating_sub(prev_usec);
                    let instant_millicores =
                        u32::try_from((u128::from(delta_usec) * 1000) / u128::from(wall_usec))
                            .unwrap_or(u32::MAX);
                    self.recent_cpu_millicores = Some(match self.recent_cpu_millicores {
                        Some(prev) => u32::try_from(
                            (u64::from(prev) * 3 + u64::from(instant_millicores) * 2) / 5,
                        )
                        .unwrap_or(u32::MAX),
                        None => instant_millicores,
                    });
                }
            }
            self.last_cpu_usage_usec = Some(cpu_usec);
            self.last_cpu_sample_at = Some(now);
        }

        let Some(started) = self.bucket_started_at else {
            self.bucket_started_at = Some(now);
            self.bucket_cpu_usage_usec_start = cpu_usage_usec;
            return;
        };

        let elapsed = now.saturating_duration_since(started);
        if elapsed >= RESOURCE_SAMPLE_BUCKET {
            self.flush_bucket(elapsed, cpu_usage_usec);
            self.bucket_started_at = Some(now);
            self.bucket_cpu_usage_usec_start = cpu_usage_usec;
            self.bucket_peak_ram_mb = ram_mb.unwrap_or(0);
        }
    }

    fn flush_bucket(&mut self, elapsed: Duration, cpu_usage_usec: Option<u64>) {
        let duration_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        if duration_ms == 0 {
            return;
        }
        let avg_millicores = match (self.bucket_cpu_usage_usec_start, cpu_usage_usec) {
            (Some(start), Some(end)) => {
                let delta_usec = end.saturating_sub(start);
                let wall_usec = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
                if wall_usec > 0 {
                    u32::try_from((u128::from(delta_usec) * 1000) / u128::from(wall_usec))
                        .unwrap_or(u32::MAX)
                } else {
                    self.recent_cpu_millicores.unwrap_or(0)
                }
            }
            _ => self.recent_cpu_millicores.unwrap_or(0),
        };
        self.samples.push(ResourceSample {
            duration_ms,
            avg_millicores,
            peak_ram_mb: self.bucket_peak_ram_mb,
        });
        if self.samples.len() > MAX_RAW_RESOURCE_SAMPLES {
            let mut compacted = Vec::with_capacity(self.samples.len().div_ceil(2));
            for pair in self.samples.chunks(2) {
                match pair {
                    [a, b] => compacted.push(merge_resource_samples(*a, *b)),
                    [only] => compacted.push(*only),
                    _ => {}
                }
            }
            self.samples = compacted;
        }
    }

    fn finalize_usage_phases(&mut self, build_time_ms: u64) -> Vec<ResourceUsageSegment> {
        if let (Some(started), Some(last_at)) = (self.bucket_started_at, self.last_cpu_sample_at) {
            let elapsed = last_at.saturating_duration_since(started);
            if elapsed >= Duration::from_secs(1) {
                self.flush_bucket(elapsed, self.last_cpu_usage_usec);
            }
        }
        compress_resource_samples(&self.samples, build_time_ms)
    }

    fn live_sample(&self) -> Option<BuildUsageSample> {
        let peak_ram_mb = self.max_unreclaimable_memory_mb?;
        Some(BuildUsageSample {
            job_id: self.job_id.clone(),
            current_ram_mb: self.current_unreclaimable_memory_mb.unwrap_or(peak_ram_mb),
            peak_ram_mb,
            recent_cpu_millicores: self.recent_cpu_millicores.unwrap_or(0),
        })
    }
}

pub(super) struct RunningBuilds {
    count: AtomicU32,
    job_id_and_sampled_peak_ram_by_derivation_hash:
        Mutex<BTreeMap<String, RunningBuildPeakUnreclaimableRam>>,
}

impl RunningBuilds {
    const fn new() -> Self {
        Self {
            count: AtomicU32::new(0),
            job_id_and_sampled_peak_ram_by_derivation_hash: Mutex::new(BTreeMap::new()),
        }
    }

    pub(super) fn start(&self, job_id: &str, drv_path: &str) -> RunningBuild<'_> {
        let drv_hash = drv_hash(drv_path).to_owned();
        self.job_id_and_sampled_peak_ram_by_derivation_hash
            .lock()
            .insert(
                drv_hash.clone(),
                RunningBuildPeakUnreclaimableRam::new(job_id.to_owned()),
            );
        RunningBuild {
            others: self.count.fetch_add(1, Ordering::Relaxed),
            drv_hash,
            builds: self,
        }
    }

    /// The daemon names the cgroup of a build `nix-build@<derivation hash>-<build user>`.
    fn raise_max_unreclaimable_ram_from_nix_build_child_cgroups(&self, daemon_cgroup: &Path) {
        self.sample_nix_build_child_cgroups_at(daemon_cgroup, Instant::now());
    }

    fn sample_nix_build_child_cgroups_at(&self, daemon_cgroup: &Path, now: Instant) {
        let Ok(cgroups) = std::fs::read_dir(daemon_cgroup) else {
            return;
        };
        let mut sampled_by_derivation_hash: HashMap<String, (Option<u64>, Option<u64>)> =
            HashMap::new();
        for cgroup in cgroups.flatten() {
            let name = cgroup.file_name();
            let Some(hash) = name
                .to_str()
                .and_then(|name| name.strip_prefix("nix-build@"))
                .map(drv_hash)
                .filter(|hash| {
                    self.job_id_and_sampled_peak_ram_by_derivation_hash
                        .lock()
                        .contains_key(*hash)
                })
            else {
                continue;
            };
            let ram_mb = std::fs::read_to_string(cgroup.path().join("memory.stat"))
                .ok()
                .map(|stat| parse_cgroup_memory_stat_unreclaimable_bytes(&stat))
                .filter(|bytes| *bytes > 0)
                .map(|bytes| bytes.div_ceil(BYTES_PER_MB));
            let cpu_usec = std::fs::read_to_string(cgroup.path().join("cpu.stat"))
                .ok()
                .and_then(|stat| parse_cgroup_cpu_stat_usage_usec(&stat));
            if ram_mb.is_some() || cpu_usec.is_some() {
                let entry = sampled_by_derivation_hash
                    .entry(hash.to_owned())
                    .or_insert((None, None));
                if let Some(mb) = ram_mb {
                    entry.0 = Some(entry.0.map_or(mb, |prev| prev.max(mb)));
                }
                if let Some(usec) = cpu_usec {
                    entry.1 = Some(entry.1.map_or(usec, |prev| prev.saturating_add(usec)));
                }
            }
        }

        let mut builds = self.job_id_and_sampled_peak_ram_by_derivation_hash.lock();
        for (hash, (ram_mb, cpu_usec)) in sampled_by_derivation_hash {
            if let Some(build) = builds.get_mut(&hash) {
                build.record_sample(ram_mb, cpu_usec, now);
            }
        }
    }

    fn peak_ram_mb(&self) -> Vec<(String, u64)> {
        self.job_id_and_sampled_peak_ram_by_derivation_hash
            .lock()
            .values()
            .filter_map(|build| Some((build.job_id.clone(), build.max_unreclaimable_memory_mb?)))
            .collect()
    }

    fn live_samples(&self) -> Vec<BuildUsageSample> {
        self.job_id_and_sampled_peak_ram_by_derivation_hash
            .lock()
            .values()
            .filter_map(RunningBuildPeakUnreclaimableRam::live_sample)
            .collect()
    }
}

fn drv_hash(drv_path: &str) -> &str {
    let base = drv_path.strip_prefix("/nix/store/").unwrap_or(drv_path);
    base.split('-').next().unwrap_or(base)
}

fn parse_cgroup_memory_stat_unreclaimable_bytes(memory_stat: &str) -> u64 {
    let memory_stat_bytes_by_key: HashMap<&str, u64> = memory_stat
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(' ')?;
            Some((key, value.trim().parse().ok()?))
        })
        .collect();
    let memory_stat_key_byte_or_zero =
        |key: &str| memory_stat_bytes_by_key.get(key).copied().unwrap_or(0);
    if memory_stat_bytes_by_key.contains_key("kernel") {
        (memory_stat_key_byte_or_zero("anon")
            + memory_stat_key_byte_or_zero("shmem")
            + memory_stat_key_byte_or_zero("kernel")
            + memory_stat_key_byte_or_zero("sock"))
        .saturating_sub(memory_stat_key_byte_or_zero("slab_reclaimable"))
    } else {
        [
            "anon",
            "shmem",
            "slab_unreclaimable",
            "kernel_stack",
            "pagetables",
            "percpu",
            "sock",
        ]
        .into_iter()
        .map(memory_stat_key_byte_or_zero)
        .sum()
    }
}

fn parse_cgroup_cpu_stat_usage_usec(cpu_stat: &str) -> Option<u64> {
    cpu_stat.lines().find_map(|line| {
        let (key, value) = line.split_once(' ')?;
        (key == "usage_usec").then(|| value.trim().parse().ok())?
    })
}

fn merge_resource_samples(a: ResourceSample, b: ResourceSample) -> ResourceSample {
    let duration_ms = a.duration_ms.saturating_add(b.duration_ms);
    let weighted_cpu = (u128::from(a.avg_millicores) * u128::from(a.duration_ms))
        .saturating_add(u128::from(b.avg_millicores) * u128::from(b.duration_ms));
    let avg_millicores = if duration_ms > 0 {
        u32::try_from(weighted_cpu / u128::from(duration_ms)).unwrap_or(u32::MAX)
    } else {
        a.avg_millicores.max(b.avg_millicores)
    };
    ResourceSample {
        duration_ms,
        avg_millicores,
        peak_ram_mb: a.peak_ram_mb.max(b.peak_ram_mb),
    }
}

fn compress_resource_samples(
    samples: &[ResourceSample],
    build_time_ms: u64,
) -> Vec<ResourceUsageSegment> {
    if build_time_ms < MIN_PHASED_BUILD_MS || samples.len() < 2 {
        return Vec::new();
    }
    let cpu_scale = samples
        .iter()
        .map(|s| s.avg_millicores)
        .max()
        .unwrap_or(0)
        .max(1_000) as f64;
    let ram_scale = samples
        .iter()
        .map(|s| s.peak_ram_mb)
        .max()
        .unwrap_or(0)
        .max(256) as f64;

    let mut segments: Vec<ResourceSample> = samples.to_vec();
    let pair_diff = |a: ResourceSample, b: ResourceSample| {
        let cpu = (f64::from(a.avg_millicores) - f64::from(b.avg_millicores)).abs() / cpu_scale;
        let ram = (a.peak_ram_mb as f64 - b.peak_ram_mb as f64).abs() / ram_scale;
        cpu + ram
    };

    while segments.len() > 1 {
        let best_similar = (0..segments.len() - 1)
            .map(|i| (i, pair_diff(segments[i], segments[i + 1])))
            .min_by(|a, b| a.1.total_cmp(&b.1));
        let Some((idx, diff)) = best_similar else {
            break;
        };
        if diff >= SEGMENT_MERGE_DIFF_THRESHOLD {
            break;
        }
        let merged = merge_resource_samples(segments[idx], segments[idx + 1]);
        segments[idx] = merged;
        segments.remove(idx + 1);
    }

    while segments.len() > MAX_RESOURCE_USAGE_SEGMENTS {
        let best = (0..segments.len() - 1)
            .map(|i| {
                let diff = pair_diff(segments[i], segments[i + 1]);
                let cost = diff * segments[i].duration_ms.min(segments[i + 1].duration_ms) as f64;
                (i, cost)
            })
            .min_by(|a, b| a.1.total_cmp(&b.1));
        let Some((idx, _)) = best else {
            break;
        };
        let merged = merge_resource_samples(segments[idx], segments[idx + 1]);
        segments[idx] = merged;
        segments.remove(idx + 1);
    }

    if segments.len() <= 1 {
        return Vec::new();
    }

    segments
        .into_iter()
        .map(|s| ResourceUsageSegment {
            duration_ms: s.duration_ms,
            avg_millicores: s.avg_millicores,
            peak_ram_mb: s.peak_ram_mb,
        })
        .collect()
}

pub(crate) fn sample_running_build_unreclaimable_ram_maxima_from_nix_daemon_cgroup(
    daemon_cgroup: &Path,
) {
    RUNNING_BUILDS.raise_max_unreclaimable_ram_from_nix_build_child_cgroups(daemon_cgroup);
}

pub(crate) fn worker_has_any_running_build() -> bool {
    RUNNING_BUILDS.count.load(Ordering::Relaxed) > 0
}

pub(crate) fn peak_ram_of_running_builds(
    daemon_cgroup: Option<&Path>,
) -> Option<Vec<(String, u64)>> {
    daemon_cgroup.filter(|cgroup| cgroup.is_dir())?;
    Some(RUNNING_BUILDS.peak_ram_mb())
}

pub(crate) fn running_build_samples(daemon_cgroup: Option<&Path>) -> Option<Vec<BuildUsageSample>> {
    daemon_cgroup.filter(|cgroup| cgroup.is_dir())?;
    Some(RUNNING_BUILDS.live_samples())
}

pub(super) struct RunningBuild<'a> {
    others: u32,
    drv_hash: String,
    builds: &'a RunningBuilds,
}

impl RunningBuild<'_> {
    fn largest_sampled_unreclaimable_ram_mb(&self) -> Option<u64> {
        self.builds
            .job_id_and_sampled_peak_ram_by_derivation_hash
            .lock()
            .get(&self.drv_hash)
            .and_then(|build| build.max_unreclaimable_memory_mb)
    }

    fn finalize_usage_phases(&self, build_time_ms: u64) -> Vec<ResourceUsageSegment> {
        self.builds
            .job_id_and_sampled_peak_ram_by_derivation_hash
            .lock()
            .get_mut(&self.drv_hash)
            .map(|build| build.finalize_usage_phases(build_time_ms))
            .unwrap_or_default()
    }
}

impl Drop for RunningBuild<'_> {
    fn drop(&mut self) {
        self.builds.count.fetch_sub(1, Ordering::Relaxed);
        self.builds
            .job_id_and_sampled_peak_ram_by_derivation_hash
            .lock()
            .remove(&self.drv_hash);
    }
}

pub(super) fn build_metrics(
    usage: ResourceUsage,
    build_time_ms: u64,
    host: BuildHost,
    cores: u32,
    running: &RunningBuild<'_>,
) -> BuildMetrics {
    let cpu_count = crate::metrics::host_static().cpu_count;
    let usage_phases = running.finalize_usage_phases(build_time_ms);
    BuildMetrics {
        concurrent_builds: Some(running.others),
        build_cores: Some(cores),
        cpu_core_score: Some(host.cpu_core_score),
        usage_phases,
        ..metrics_from(
            usage,
            build_time_ms,
            cpu_count,
            running.largest_sampled_unreclaimable_ram_mb(),
        )
    }
}

pub(super) fn build_cores_for(spec: Option<u32>, host: Option<NonZeroU32>, cpu_count: u32) -> u32 {
    let host = host.map_or(cpu_count, |cores| cores.get().min(cpu_count));
    spec.map_or(host, |cores| cores.min(host)).max(1)
}

fn metrics_from(
    usage: ResourceUsage,
    build_time_ms: u64,
    cpu_count: u32,
    max_sampled_unreclaimable_ram_mb: Option<u64>,
) -> BuildMetrics {
    let cpu_time_ms = usage.cpu_usec.map(|u| u / 1000);
    let avg_cpu_pct = match cpu_time_ms {
        Some(cpu_ms) if build_time_ms > 0 && cpu_count > 0 => {
            Some(cpu_ms as f32 / (build_time_ms as f32 * cpu_count as f32) * 100.0)
        }
        _ => None,
    };

    BuildMetrics {
        peak_ram_mb: max_sampled_unreclaimable_ram_mb
            .or(usage.memory_peak.map(|bytes| bytes.div_ceil(BYTES_PER_MB))),
        cpu_time_ms,
        avg_cpu_pct,
        disk_read_bytes: usage.io_read_bytes,
        disk_write_bytes: usage.io_write_bytes,
        oom_killed: usage.oom_kills.is_some_and(|kills| kills > 0),
        build_time_ms: Some(build_time_ms),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_usec_sums_present_fields() {
        assert_eq!(cpu_usec(None, None), None);
        assert_eq!(cpu_usec(Some(Microseconds(700)), None), Some(700));
        assert_eq!(
            cpu_usec(Some(Microseconds(700)), Some(Microseconds(300))),
            Some(1000),
        );
        assert_eq!(
            cpu_usec(Some(Microseconds(-1)), Some(Microseconds(5))),
            Some(5)
        );
    }

    #[test]
    fn a_daemon_without_resource_usage_leaves_only_the_build_time() {
        let m = metrics_from(ResourceUsage::default(), 5_000, 4, None);
        assert_eq!(
            m,
            BuildMetrics {
                build_time_ms: Some(5_000),
                ..Default::default()
            }
        );
    }

    #[test]
    fn the_daemon_usage_becomes_the_build_metrics() {
        let usage = ResourceUsage {
            cpu_usec: Some(8_000_000),
            memory_peak: Some(3 * BYTES_PER_MB + 1),
            io_read_bytes: Some(10),
            io_write_bytes: Some(20),
            oom_kills: Some(1),
        };
        assert_eq!(
            metrics_from(usage, 4_000, 4, None),
            BuildMetrics {
                peak_ram_mb: Some(4),
                cpu_time_ms: Some(8_000),
                avg_cpu_pct: Some(50.0),
                disk_read_bytes: Some(10),
                disk_write_bytes: Some(20),
                oom_killed: true,
                build_time_ms: Some(4_000),
                ..Default::default()
            }
        );
    }

    #[test]
    fn no_out_of_memory_kill_is_not_an_out_of_memory_build() {
        let usage = ResourceUsage {
            oom_kills: Some(0),
            ..Default::default()
        };
        assert!(!metrics_from(usage, 1_000, 4, None).oom_killed);
    }

    #[test]
    fn a_build_counts_the_builds_running_beside_it() {
        let builds = RunningBuilds::new();
        let first = builds.start("job-1", "aaaa-first.drv");
        let second = builds.start("job-2", "bbbb-second.drv");
        drop(first);
        let third = builds.start("job-3", "cccc-third.drv");

        assert_eq!((second.others, third.others), (1, 1));
    }

    #[test]
    fn test_parse_cgroup_memory_stat_unreclaimable_bytes_counts_kernel_minus_slab_reclaimable_and_ignores_file()
     {
        let stat = "anon 1000\nfile 900000\nkernel 300\nkernel_stack 40\nslab 120\n\
                    slab_reclaimable 100\nslab_unreclaimable 20\nshmem 50\nsock 3\nfile_dirty 7\n";
        assert_eq!(parse_cgroup_memory_stat_unreclaimable_bytes(stat), 1253);
    }

    #[test]
    fn parse_cgroup_memory_stat_unreclaimable_bytes_without_kernel_key() {
        let stat = "anon 1000\nfile 900000\nkernel_stack 40\npagetables 30\npercpu 5\n\
                    sock 3\nshmem 50\nslab_reclaimable 100\nslab_unreclaimable 20\n";
        assert_eq!(parse_cgroup_memory_stat_unreclaimable_bytes(stat), 1148);
        assert_eq!(
            parse_cgroup_memory_stat_unreclaimable_bytes("anon 7\nfile 9\n"),
            7
        );
        assert_eq!(parse_cgroup_memory_stat_unreclaimable_bytes(""), 0);
    }

    #[test]
    fn running_build_peak_unreclaimable_memory_keeps_highest_sample_after_memory_stat_drop_and_ignores_unknown_derivation_hash_cgroups()
     {
        let daemon = tempfile::TempDir::new().unwrap();
        let cgroup = |name: &str, anon_bytes: u64| {
            let dir = daemon.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let stat = format!("anon {anon_bytes}\nfile {}\n", 50 * BYTES_PER_MB);
            std::fs::write(dir.join("memory.stat"), stat).unwrap();
        };
        cgroup("nix-build@aaaa-nixbld1", 7 * BYTES_PER_MB);
        cgroup("nix-build@bbbb-nixbld2", 9 * BYTES_PER_MB);
        cgroup("nix-daemon", 11 * BYTES_PER_MB);

        let builds = RunningBuilds::new();
        let running = builds.start("job-1", "/nix/store/aaaa-hello-2.12.drv");
        assert_eq!(builds.peak_ram_mb(), vec![]);

        builds.raise_max_unreclaimable_ram_from_nix_build_child_cgroups(daemon.path());
        cgroup("nix-build@aaaa-nixbld1", 3 * BYTES_PER_MB);
        builds.raise_max_unreclaimable_ram_from_nix_build_child_cgroups(daemon.path());
        assert_eq!(builds.peak_ram_mb(), vec![("job-1".to_owned(), 7)]);
        assert_eq!(running.largest_sampled_unreclaimable_ram_mb(), Some(7));

        drop(running);
        assert_eq!(builds.peak_ram_mb(), vec![]);
    }

    #[test]
    fn final_build_metrics_use_unreclaimable_peak_over_daemon_peak_and_keep_daemon_value_without_samples()
     {
        let usage = ResourceUsage {
            memory_peak: Some(40 * BYTES_PER_MB),
            ..Default::default()
        };
        assert_eq!(metrics_from(usage, 1_000, 4, Some(6)).peak_ram_mb, Some(6));
        assert_eq!(metrics_from(usage, 1_000, 4, None).peak_ram_mb, Some(40));
    }

    #[test]
    fn small_peak_memory_recorded_as_one_megabyte() {
        let peak_ram_mb = |memory_peak| {
            let usage = ResourceUsage {
                memory_peak,
                ..Default::default()
            };
            metrics_from(usage, 1_000, 4, None).peak_ram_mb
        };
        assert_eq!(peak_ram_mb(Some(1)), Some(1));
        assert_eq!(peak_ram_mb(Some(BYTES_PER_MB)), Some(1));
        assert_eq!(peak_ram_mb(None), None);
    }

    #[test]
    fn peak_memory_below_one_megabyte_is_one_megabyte_and_missing_is_none() {
        for (stat, expected) in [
            ("anon 4096\nkernel 8192\n", Some(1)),
            ("anon 0\nkernel 0\n", None),
            ("", None),
        ] {
            let daemon = tempfile::TempDir::new().unwrap();
            let cgroup = daemon.path().join("nix-build@aaaa-nixbld1");
            std::fs::create_dir_all(&cgroup).unwrap();
            std::fs::write(cgroup.join("memory.stat"), stat).unwrap();
            let builds = RunningBuilds::new();
            let running = builds.start("job-1", "/nix/store/aaaa-hello-2.12.drv");

            builds.raise_max_unreclaimable_ram_from_nix_build_child_cgroups(daemon.path());

            assert_eq!(
                running.largest_sampled_unreclaimable_ram_mb(),
                expected,
                "{stat:?}"
            );
        }
    }

    #[test]
    fn the_cores_of_the_build_spec_win_over_the_host_but_never_exceed_it() {
        assert_eq!(build_cores_for(Some(20), NonZeroU32::new(32), 64), 20);
        assert_eq!(build_cores_for(Some(48), NonZeroU32::new(32), 64), 32);
        assert_eq!(build_cores_for(None, NonZeroU32::new(64), 16), 16);
        assert_eq!(build_cores_for(None, None, 64), 64);
        assert_eq!(build_cores_for(Some(0), None, 8), 1);
    }

    #[test]
    fn the_cpu_share_needs_a_build_time_and_cores() {
        let usage = ResourceUsage {
            cpu_usec: Some(1_000_000),
            ..Default::default()
        };
        assert_eq!(metrics_from(usage, 0, 4, None).avg_cpu_pct, None);
        assert_eq!(metrics_from(usage, 1_000, 0, None).avg_cpu_pct, None);
    }

    #[test]
    fn parse_cgroup_cpu_stat_reads_usage_usec() {
        let stat = "usage_usec 12345678\nuser_usec 10000000\nsystem_usec 2345678\n";
        assert_eq!(parse_cgroup_cpu_stat_usage_usec(stat), Some(12_345_678));
        assert_eq!(parse_cgroup_cpu_stat_usage_usec("user_usec 5\n"), None);
    }

    #[test]
    fn compress_resource_samples_detects_distinct_cpu_and_ram_phases() {
        let mut raw = Vec::new();
        for _ in 0..6 {
            raw.push(ResourceSample {
                duration_ms: 10_000,
                avg_millicores: 16_000,
                peak_ram_mb: 4_000,
            });
        }
        for _ in 0..12 {
            raw.push(ResourceSample {
                duration_ms: 10_000,
                avg_millicores: 1_000,
                peak_ram_mb: 32_000,
            });
        }
        for _ in 0..4 {
            raw.push(ResourceSample {
                duration_ms: 10_000,
                avg_millicores: 64_000,
                peak_ram_mb: 8_000,
            });
        }
        let phases = compress_resource_samples(&raw, 220_000);
        assert_eq!(phases.len(), 3);
        assert_eq!(phases[0].duration_ms, 60_000);
        assert_eq!(phases[0].avg_millicores, 16_000);
        assert_eq!(phases[0].peak_ram_mb, 4_000);
        assert_eq!(phases[1].duration_ms, 120_000);
        assert_eq!(phases[1].avg_millicores, 1_000);
        assert_eq!(phases[1].peak_ram_mb, 32_000);
        assert_eq!(phases[2].duration_ms, 40_000);
        assert_eq!(phases[2].avg_millicores, 64_000);
        assert_eq!(phases[2].peak_ram_mb, 8_000);
    }

    #[test]
    fn compress_resource_samples_returns_empty_for_short_or_flat_builds() {
        let short = vec![
            ResourceSample {
                duration_ms: 10_000,
                avg_millicores: 1_000,
                peak_ram_mb: 1_000,
            },
            ResourceSample {
                duration_ms: 10_000,
                avg_millicores: 16_000,
                peak_ram_mb: 8_000,
            },
        ];
        assert!(compress_resource_samples(&short, 20_000).is_empty());

        let flat = vec![
            ResourceSample {
                duration_ms: 30_000,
                avg_millicores: 4_000,
                peak_ram_mb: 2_000,
            };
            4
        ];
        assert!(compress_resource_samples(&flat, 120_000).is_empty());
    }

    #[test]
    fn compress_resource_samples_preserves_short_high_cpu_burst_while_merging_similar_long_phases()
    {
        let mut raw = Vec::new();
        for i in 0..8 {
            raw.push(ResourceSample {
                duration_ms: 60_000,
                avg_millicores: 1_000 + (i % 2) * 100,
                peak_ram_mb: 8_000,
            });
        }
        raw.push(ResourceSample {
            duration_ms: 15_000,
            avg_millicores: 64_000,
            peak_ram_mb: 8_000,
        });
        let phases = compress_resource_samples(&raw, 495_000);
        assert_eq!(phases.len(), 2);
        assert_eq!(phases[0].duration_ms, 480_000);
        assert_eq!(phases[1].duration_ms, 15_000);
        assert_eq!(phases[1].avg_millicores, 64_000);
    }

    #[test]
    fn live_samples_track_current_ram_peak_ram_and_recent_cpu() {
        let daemon = tempfile::TempDir::new().unwrap();
        let dir = daemon.path().join("nix-build@aaaa-nixbld1");
        std::fs::create_dir_all(&dir).unwrap();
        let write = |ram_mb: u64, cpu_usec: u64| {
            std::fs::write(
                dir.join("memory.stat"),
                format!("anon {}\n", ram_mb * BYTES_PER_MB),
            )
            .unwrap();
            std::fs::write(dir.join("cpu.stat"), format!("usage_usec {cpu_usec}\n")).unwrap();
        };

        let builds = RunningBuilds::new();
        let _running = builds.start("job-1", "/nix/store/aaaa-hello.drv");
        let t0 = Instant::now();
        write(10, 0);
        builds.sample_nix_build_child_cgroups_at(daemon.path(), t0);
        write(4, 4_000_000);
        builds.sample_nix_build_child_cgroups_at(daemon.path(), t0 + Duration::from_secs(2));

        assert_eq!(
            builds.live_samples(),
            vec![BuildUsageSample {
                job_id: "job-1".to_owned(),
                current_ram_mb: 4,
                peak_ram_mb: 10,
                recent_cpu_millicores: 2_000,
            }]
        );
    }
}
