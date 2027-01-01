/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use gradient_wire::types::{
    BuildMetrics, BuildStage, BuildUsageSample, DeviceRequest, ExecInventory, GradientCapabilities,
    GuestSize, JobKind, JobTotals, ResourceUsageSegment, VmKind, WorkerDiskSpace,
};
use gradient_wire::worker_store_path_bloom_filter::WorkerStorePathBloomFilter;

use crate::job_policy::{AllowedJobs, EveryJobAllowed, WorkerJobPolicy};
use crate::project_access::ProjectAccess;
use crate::resetting_drv_bloom_filter::{ResettingDrvBloomFilter, SENT_DRV_FILTER_CAPACITY};
use crate::score::WorkerMetricsView;
use crate::session_port::{SessionPort, SessionSignal};
use crate::worker_jobs::JobsWithTotals;
use crate::worker_state::{
    Active, AssignedJob, BuildSlotUse, Draining, TypedWorker, WorkerShared,
    stage_reserves_cpu_cores,
};
pub use gradient_api_types::ExecOffer;

pub enum WorkerSlot {
    Active(TypedWorker<Active>),
    Draining(TypedWorker<Draining>),
}

impl WorkerSlot {
    fn shared(&self) -> &crate::worker_state::WorkerShared {
        match self {
            Self::Active(w) => w,
            Self::Draining(w) => w,
        }
    }

    fn shared_mut(&mut self) -> &mut crate::worker_state::WorkerShared {
        match self {
            Self::Active(w) => w,
            Self::Draining(w) => w,
        }
    }

    pub fn is_draining(&self) -> bool {
        matches!(self, Self::Draining(_))
    }
}

impl std::fmt::Debug for WorkerSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Active(w) => f.debug_tuple("Active").field(&w.shared).finish(),
            Self::Draining(w) => f.debug_tuple("Draining").field(&w.shared).finish(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerConnection {
    pub worker_id: String,
    pub proxy_worker_id: Option<String>,
    pub admin_stop_requested: bool,
}

#[derive(Debug, Clone)]
pub struct WorkerSlotFreeSoon {
    pub worker_id: String,
    pub time_until_free: Duration,
    pub metrics: WorkerMetricsView,
    pub job_end_resources: Vec<crate::ExpectedJobRelease>,
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "a CPU percentage fits in single precision"
)]
fn remove_build_from_metrics(metrics: WorkerMetricsView, build: &AssignedJob) -> WorkerMetricsView {
    let freed_millicores = build.live_cpu_millicores();
    let freed_cpu_pct = if metrics.cpu_count == 0 {
        0.0
    } else {
        f64::from(freed_millicores) / (f64::from(metrics.cpu_count) * 10.0)
    };
    WorkerMetricsView {
        cpu_usage_pct: metrics
            .cpu_usage_pct
            .map(|pct| (f64::from(pct) - freed_cpu_pct).max(0.0) as f32),
        ram_free_mb: metrics
            .ram_free_mb
            .map(|free| free.saturating_add(build.live_ram_mb())),
        running_builds: metrics
            .running_builds
            .saturating_sub(u32::from(build.stage == Some(BuildStage::Build))),
        assigned_build_job_count: metrics
            .assigned_build_job_count
            .saturating_sub(u32::from(stage_reserves_cpu_cores(build))),
        running_build_millicores: metrics
            .running_build_millicores
            .saturating_sub(freed_millicores),
        ram_reserved_mb: metrics
            .ram_reserved_mb
            .saturating_sub(build.current_reserved_ram_mb()),
        ram_reserved_unused_mb: metrics
            .ram_reserved_unused_mb
            .map(|unused| unused.saturating_sub(build.unused_reserved_ram_mb())),
        first_assignment_durations: None,
        ..metrics
    }
}

#[derive(Debug)]
pub struct WorkerPool {
    workers: HashMap<String, WorkerSlot>,
    job_policy: Arc<dyn WorkerJobPolicy>,
}

impl Default for WorkerPool {
    fn default() -> Self {
        Self::with_job_policy(Arc::new(EveryJobAllowed))
    }
}

impl WorkerPool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_job_policy(job_policy: Arc<dyn WorkerJobPolicy>) -> Self {
        Self {
            workers: HashMap::new(),
            job_policy,
        }
    }

    pub fn is_connected(&self, id: &str) -> bool {
        self.workers.contains_key(id)
    }

    /// The prior connection's sizing is carried forward because a reconnect may arrive without
    /// fresh `WorkerCapabilities`. The `last_seen` Arc is reused for readers still holding the old
    /// handle.
    pub fn register(
        &mut self,
        id: String,
        capabilities: GradientCapabilities,
        project_access: ProjectAccess,
        session: Arc<dyn SessionPort>,
    ) -> Arc<AtomicI64> {
        let prior = self.workers.get(&id).map(|slot| {
            (
                slot.shared().profile(),
                Arc::clone(&slot.shared().last_seen),
            )
        });
        let mut worker = TypedWorker::<Active>::new(capabilities, project_access, session);
        if let Some((profile, last_seen)) = prior {
            worker.apply_profile(profile);
            last_seen.store(
                gradient_types::now().and_utc().timestamp_millis(),
                Ordering::Relaxed,
            );
            worker.last_seen = last_seen;
        }

        let last_seen = Arc::clone(&worker.last_seen);
        self.workers.insert(id, WorkerSlot::Active(worker));
        last_seen
    }

    pub fn set_reclaims_jobs(&mut self, id: &str, reclaims_jobs: bool) {
        if let Some(slot) = self.workers.get_mut(id) {
            slot.shared_mut().reclaims_jobs = reclaims_jobs;
        }
    }

    pub fn set_worker_protocol_version(&mut self, id: &str, protocol_version: u16) {
        if let Some(slot) = self.workers.get_mut(id) {
            slot.shared_mut().protocol_version = protocol_version;
        }
    }

    pub fn set_worker_session_facts(
        &mut self,
        id: &str,
        proxy_worker_id: Option<String>,
        manages_workers: bool,
    ) {
        if let Some(slot) = self.workers.get_mut(id) {
            let shared = slot.shared_mut();
            shared.proxy_worker_id = proxy_worker_id;
            shared.manages_workers = manages_workers;
        }
    }

    pub fn set_vm_kinds(&mut self, proxy_worker_id: &str, kinds: Vec<VmKind>) {
        if let Some(slot) = self.workers.get_mut(proxy_worker_id) {
            slot.shared_mut().vm_kinds = kinds;
        }
    }

    pub fn worker_protocol_version(&self, id: &str) -> u16 {
        self.workers
            .get(id)
            .map_or(0, |slot| slot.shared().protocol_version)
    }

    pub fn reclaims_jobs(&self, id: &str) -> bool {
        self.workers
            .get(id)
            .is_some_and(|slot| slot.shared().reclaims_jobs)
    }

    pub fn request_reauth(&self, worker_id: &str) {
        for (id, slot) in &self.workers {
            let worker = slot.shared();
            if id == worker_id || worker.proxy_worker_id.as_deref() == Some(worker_id) {
                worker.session.signal(SessionSignal::Reauth);
            }
        }
    }

    pub fn signal(&self, worker_id: &str, signal: SessionSignal) -> bool {
        match self.workers.get(worker_id) {
            Some(slot) => {
                slot.shared().session.signal(signal);
                true
            }
            None => false,
        }
    }

    pub fn session_port(&self, worker_id: &str) -> Option<Arc<dyn SessionPort>> {
        self.workers
            .get(worker_id)
            .map(|slot| Arc::clone(&slot.shared().session))
    }

    pub fn send_abort(&self, worker_id: &str, job_id: String, reason: String) -> bool {
        self.signal(worker_id, SessionSignal::Abort { job_id, reason })
    }

    pub fn replace_worker_authorization(
        &mut self,
        id: &str,
        project_access: ProjectAccess,
        capabilities: GradientCapabilities,
    ) -> bool {
        let Some(slot) = self.workers.get_mut(id) else {
            return false;
        };
        let shared = slot.shared_mut();
        shared.project_access = project_access;
        shared.capabilities = capabilities;
        true
    }

    pub fn project_access_for_worker_id(&self, id: &str) -> Option<&ProjectAccess> {
        self.workers
            .get(id)
            .map(|slot| &slot.shared().project_access)
    }

    pub fn gradient_caps_for(&self, id: &str) -> Option<GradientCapabilities> {
        self.workers
            .get(id)
            .map(|slot| slot.shared().capabilities.clone())
    }

    pub fn worker_caps(&self, id: &str) -> Option<crate::WorkerCaps> {
        let shared = self.workers.get(id)?.shared();
        self.capabilities_without_timelines(id)
            .map(|caps| crate::WorkerCaps {
                running_build_phases: self.running_build_phase_timelines(id, Instant::now()),
                job_end_resources: shared.assigned_jobs.released_ram_and_cores(),
                ..caps
            })
    }

    pub fn worker_caps_without_job(&self, id: &str, job_id: &str) -> Option<crate::WorkerCaps> {
        let metrics = self.metrics_without_job(id, job_id)?;
        Some(crate::WorkerCaps {
            metrics: Some(WorkerMetricsView {
                cpu_usage_pct: None,
                ..metrics
            }),
            running_build_phases: self.running_build_phase_timelines_except_job(
                id,
                Instant::now(),
                Some(job_id),
            ),
            ..self.worker_caps(id)?
        })
    }

    pub fn capabilities_without_timelines(&self, id: &str) -> Option<crate::WorkerCaps> {
        self.workers.get(id).map(|slot| {
            let s = slot.shared();
            crate::WorkerCaps {
                architectures: s.architectures.clone(),
                system_features: s.system_features.clone(),
                capabilities: s.capabilities.clone(),
                metrics: self.metrics_for(id),
                zone: s.zone.clone(),
                endpoint: s.endpoint.clone(),
                exec: s.exec_inventory(),
                allowed_jobs: AllowedJobs::of(id, s.proxy_worker_id.as_deref(), &self.job_policy),
                protocol_version: s.protocol_version,
                proxy_worker_id: s.proxy_worker_id.clone(),
                manages_workers: s.manages_workers,
                running_build_phases: Vec::new(),
                job_end_resources: Vec::new(),
            }
        })
    }

    pub fn worker_local_store_bloom_filter(&self, id: &str) -> Option<&WorkerStorePathBloomFilter> {
        self.workers
            .get(id)
            .and_then(|slot| slot.shared().local_store_bloom_filter.as_ref())
    }

    pub fn replace_worker_local_store_bloom_filter(
        &mut self,
        id: &str,
        filter: WorkerStorePathBloomFilter,
    ) {
        if let Some(slot) = self.workers.get_mut(id) {
            let shared = slot.shared_mut();
            shared.local_store_bloom_filter = Some(filter);
            shared.sent_drv_bloom_filter = None;
        }
    }

    pub fn worker_sent_drv_filter(&self, id: &str) -> Option<&ResettingDrvBloomFilter> {
        self.workers
            .get(id)
            .and_then(|slot| slot.shared().sent_drv_bloom_filter.as_ref())
    }

    pub fn add_drv_probe_words_to_worker_sent_drv_filter(
        &mut self,
        id: &str,
        probe_words: impl IntoIterator<Item = [u64; 2]>,
    ) {
        let mut probe_words = probe_words.into_iter().peekable();
        if probe_words.peek().is_none() {
            return;
        }
        let Some(slot) = self.workers.get_mut(id) else {
            return;
        };
        let filter = slot
            .shared_mut()
            .sent_drv_bloom_filter
            .get_or_insert_with(|| {
                ResettingDrvBloomFilter::with_capacity(SENT_DRV_FILTER_CAPACITY)
            });
        for words in probe_words {
            filter.insert(words);
        }
    }

    pub fn add_store_path_probe_words_to_worker_local_store_bloom_filter(
        &mut self,
        id: &str,
        probe_words: impl IntoIterator<Item = [u64; 2]>,
    ) {
        let Some(filter) = self
            .workers
            .get_mut(id)
            .and_then(|slot| slot.shared_mut().local_store_bloom_filter.as_mut())
        else {
            return;
        };
        for words in probe_words {
            filter.insert_probe_words_into_filter(words);
        }
    }

    pub fn update_capabilities(&mut self, id: &str, profile: crate::WorkerProfile) {
        if let Some(slot) = self.workers.get_mut(id) {
            slot.shared_mut().apply_profile(profile);
        }
    }

    pub fn update_exec_inventory(&mut self, id: &str, exec: Option<ExecInventory>) {
        if let Some(slot) = self.workers.get_mut(id) {
            slot.shared_mut().exec = exec;
        }
    }

    pub fn update_disk_space(&mut self, id: &str, disk_space: Option<WorkerDiskSpace>) {
        if let Some(slot) = self.workers.get_mut(id) {
            slot.shared_mut().disk_space = disk_space;
        }
    }

    pub fn update_metrics(
        &mut self,
        id: &str,
        cpu_usage_pct: f32,
        ram_free_mb: u64,
        disk_speed_mbps: Option<f32>,
        upload_speed_mbps: Option<f32>,
        download_speed_mbps: Option<f32>,
    ) {
        if let Some(slot) = self.workers.get_mut(id) {
            let s = slot.shared_mut();
            s.cpu_usage_pct = Some(cpu_usage_pct);
            s.assigned_cpu_build_jobs_at_report = s.assigned_cpu_build_jobs();
            s.ram_free_mb = Some(ram_free_mb);
            let without_jobs_mb = ram_free_mb.saturating_add(s.assigned_jobs_live_ram_mb());
            s.ram_without_jobs_mb = Some(match s.ram_total_mb {
                0 => without_jobs_mb,
                total_mb => without_jobs_mb.min(total_mb),
            });
            if s.build_jobs() as usize == s.assigned_jobs.len() {
                s.ram_without_jobs_mb_with_only_builds = s.ram_without_jobs_mb;
            }
            s.disk_speed_mbps = disk_speed_mbps;
            s.upload_speed_mbps = upload_speed_mbps;
            s.download_speed_mbps = download_speed_mbps;
        }
    }

    pub fn update_running_build_usage(
        &mut self,
        id: &str,
        samples: Option<Vec<BuildUsageSample>>,
        now: Instant,
    ) {
        let Some(slot) = self.workers.get_mut(id) else {
            return;
        };
        let s = slot.shared_mut();
        let Some(samples) = samples else {
            return;
        };
        s.observes_build_ram = true;
        let ram_total_mb = s.ram_total_mb;
        let max_millicores = s.cpu_count.saturating_mul(1_000);
        for sample in samples {
            s.assigned_jobs.update_job(&sample.job_id, |job| {
                let peak = if ram_total_mb > 0 {
                    sample.peak_ram_mb.min(ram_total_mb)
                } else {
                    sample.peak_ram_mb
                };
                let current = if ram_total_mb > 0 {
                    sample.current_ram_mb.min(ram_total_mb)
                } else {
                    sample.current_ram_mb
                };
                job.observed_ram_mb = job.observed_ram_mb.max(peak);
                job.observed_current_ram_mb = Some(current);
                job.observed_cpu_millicores = Some(if max_millicores > 0 {
                    sample.recent_cpu_millicores.min(max_millicores)
                } else {
                    sample.recent_cpu_millicores
                });
                if !job.usage_phases.is_empty() {
                    let timeline = job.phase_timeline(&sample.job_id, now);
                    let gated = crate::estimate::observed_ram_reservation(&timeline, 0);
                    job.reserved_ram_mb = gated.min(job.initial_reserved_ram_mb);
                }
            });
        }
    }

    pub fn running_build_phase_timelines(
        &self,
        worker_id: &str,
        now: Instant,
    ) -> Vec<crate::estimate::BuildResourceTimeline> {
        self.running_build_phase_timelines_except_job(worker_id, now, None)
    }

    pub fn running_build_phase_timelines_except_job(
        &self,
        worker_id: &str,
        now: Instant,
        excluded_job_id: Option<&str>,
    ) -> Vec<crate::estimate::BuildResourceTimeline> {
        let Some(worker) = self.workers.get(worker_id).map(WorkerSlot::shared) else {
            return Vec::new();
        };
        worker
            .assigned_jobs
            .iter()
            .filter(|(id, job)| {
                excluded_job_id != Some(id.as_str())
                    && job.runs_build
                    && crate::worker_state::stage_reserves_cpu_cores(job)
            })
            .map(|(id, job)| job.phase_timeline(id, now))
            .collect()
    }

    pub fn metrics_without_job(&self, worker_id: &str, job_id: &str) -> Option<WorkerMetricsView> {
        let metrics = self.metrics_for(worker_id)?;
        let Some(job) = self
            .workers
            .get(worker_id)
            .and_then(|slot| slot.shared().assigned_jobs.get(job_id))
        else {
            return Some(metrics);
        };
        let observed_cpu_usage_pct = metrics.cpu_usage_pct;
        Some(WorkerMetricsView {
            cpu_usage_pct: observed_cpu_usage_pct,
            ..remove_build_from_metrics(metrics, job)
        })
    }

    pub fn set_job_predicted_resource_usage(
        &mut self,
        worker_id: &str,
        job_id: &str,
        usage_phases: Vec<ResourceUsageSegment>,
    ) {
        let usage_phases = match self.metrics_for(worker_id) {
            Some(metrics) => metrics.cap_phase_cpu_use(&usage_phases),
            None => usage_phases,
        };
        if let Some(slot) = self.workers.get_mut(worker_id) {
            slot.shared_mut().assigned_jobs.update_job(job_id, |job| {
                if job.runs_build {
                    job.usage_phases = usage_phases;
                }
            });
        }
    }

    pub fn set_job_assigned_at(
        &mut self,
        worker_id: &str,
        job_id: &str,
        assigned_at: chrono::NaiveDateTime,
    ) {
        if let Some(slot) = self.workers.get_mut(worker_id) {
            slot.shared_mut()
                .assigned_jobs
                .update_job(job_id, |job| job.assigned_at = assigned_at);
        }
    }

    pub fn set_job_split_evaluation(&mut self, worker_id: &str, job_id: &str) {
        if let Some(slot) = self.workers.get_mut(worker_id) {
            slot.shared_mut()
                .assigned_jobs
                .update_job(job_id, |job| job.split_member = true);
        }
    }

    pub fn set_job_expected_work(
        &mut self,
        worker_id: &str,
        job_id: &str,
        expected_work: JobTotals,
    ) {
        if let Some(slot) = self.workers.get_mut(worker_id) {
            slot.shared_mut()
                .assigned_jobs
                .update_job(job_id, |job| job.expected_work = expected_work);
        }
    }

    /// `None` is a worker without access to the build cgroups. Builds missing from the list have
    /// not started, and count as using nothing.
    pub fn observe_build_ram(&mut self, id: &str, peak_ram_mb: Option<Vec<(String, u64)>>) {
        let Some(slot) = self.workers.get_mut(id) else {
            return;
        };
        let s = slot.shared_mut();
        s.observes_build_ram = peak_ram_mb.is_some();
        let ram_total_mb = s.ram_total_mb;
        for (job_id, peak) in peak_ram_mb.into_iter().flatten() {
            let known = s.assigned_jobs.update_job(&job_id, |job| {
                job.observed_ram_mb = job.observed_ram_mb.max(peak.min(ram_total_mb));
            });
            if known.is_some() && peak > ram_total_mb {
                tracing::debug!(worker = %id, %job_id, ram_total_mb, "A worker reported a peak RAM above the advertised RAM for a build in progress. The server clamps that value to the advertised RAM.");
            }
        }
    }

    pub fn clamp_reported_build_metrics_to_advertised_worker_capabilities(
        &self,
        id: &str,
        job_id: &str,
        metrics: BuildMetrics,
    ) -> BuildMetrics {
        let (ram_total_mb, cpu_count) = self
            .workers
            .get(id)
            .map(|slot| (slot.shared().ram_total_mb, slot.shared().cpu_count))
            .unwrap_or_default();
        let worker_reported_core_count_above_advertised =
            metrics.build_cores.is_some_and(|cores| cores > cpu_count);
        let clamped = BuildMetrics {
            peak_ram_mb: metrics
                .peak_ram_mb
                .filter(|&peak| ram_total_mb > 0 && peak > 0),
            build_cores: metrics
                .build_cores
                .filter(|&cores| cpu_count > 0 && cores > 0)
                .map(|cores| cores.min(cpu_count)),
            ..metrics.clone()
        };
        if worker_reported_core_count_above_advertised {
            tracing::warn!(worker = %id, %job_id, cpu_count, "A worker reported more cores than it advertised. The server stores the advertised core count for this build.");
        }
        clamped
    }

    pub fn observed_build_ram(&self, id: &str) -> HashMap<String, u64> {
        self.workers
            .get(id)
            .into_iter()
            .flat_map(|slot| slot.shared().observed_build_ram())
            .collect()
    }

    pub fn fleet_observed_build_ram(&self) -> Option<Vec<(String, u64)>> {
        let workers = || self.worker_slots_for_jobs().map(|(_, slot)| slot.shared());
        workers().all(|w| w.observes_build_ram).then(|| {
            workers()
                .flat_map(WorkerShared::observed_build_ram)
                .collect()
        })
    }

    pub fn metrics_for(&self, id: &str) -> Option<crate::score::WorkerMetricsView> {
        self.workers.get(id).map(|slot| {
            let s = slot.shared();
            crate::score::WorkerMetricsView {
                cpu_count: s.cpu_count,
                build_cores: s.build_cores.unwrap_or(0),
                cpu_core_score: s.cpu_core_score,
                ram_total_mb: s.ram_total_mb,
                ram_free_mb: s.ram_free_mb,
                ram_without_jobs_mb: s.ram_without_jobs_mb,
                ram_without_jobs_mb_with_only_builds: s.ram_without_jobs_mb_with_only_builds,
                cpu_usage_pct: s.scaled_cpu_percent(),
                disk_speed_mbps: s.disk_speed_mbps,
                upload_speed_mbps: s.upload_speed_mbps,
                download_speed_mbps: s.download_speed_mbps,
                running_builds: s.jobs_in(BuildStage::Build),
                assigned_build_job_count: s.assigned_cpu_build_jobs(),
                running_build_millicores: s.cpu_reserved_millicores(),
                ram_reserved_mb: s.ram_reserved_mb(),
                ram_reserved_unused_mb: s.ram_reserved_unused_mb(),
                ram_reserved_for_waiting_build_mb: 0,
                waiting_build_resources_free_seconds: None,
                waiting_build_reserved_millicores: 0,
                first_assignment_durations: s.first_assignment_durations(Instant::now()),
            }
        })
    }

    /// The session must be closed too. A dropped slot alone would leave an untracked live socket,
    /// and the evicted worker would never reconnect.
    pub fn unregister(&mut self, id: &str) -> Vec<String> {
        self.workers
            .remove(id)
            .map(|slot| {
                let shared = slot.shared();
                shared.session.signal(SessionSignal::Close {
                    reason: "unregistered by the scheduler".into(),
                });
                shared.assigned_jobs.keys().cloned().collect()
            })
            .unwrap_or_default()
    }

    pub fn aggregate(&self) -> crate::Aggregate {
        crate::aggregate(
            self.worker_slots_for_jobs()
                .filter(|(_, slot)| !slot.is_draining())
                .map(|(_, slot)| slot.shared()),
        )
    }

    pub fn mark_draining(&mut self, id: &str) {
        if let Some(slot) = self.workers.remove(id) {
            let new_slot = match slot {
                WorkerSlot::Active(w) => WorkerSlot::Draining(w.into_draining()),
                already_draining => already_draining,
            };
            self.workers.insert(id.to_owned(), new_slot);
        }
    }

    pub fn mark_draining_by_admin(&mut self, id: &str) {
        self.mark_draining(id);
        if let Some(slot) = self.workers.get_mut(id) {
            slot.shared_mut().admin_stop_requested = true;
        }
    }

    pub fn cancel_draining(&mut self, id: &str) {
        if let Some(mut slot) = self.workers.remove(id) {
            slot.shared_mut().admin_stop_requested = false;
            let new_slot = match slot {
                WorkerSlot::Draining(w) => WorkerSlot::Active(w.into_active()),
                active => active,
            };
            self.workers.insert(id.to_owned(), new_slot);
        }
    }

    pub fn set_job_limit(&mut self, worker_id: &str, kind: &JobKind, limit: u32) -> bool {
        self.workers.get_mut(worker_id).is_some_and(|slot| {
            slot.shared_mut()
                .job_kind_limits
                .insert(kind.clone(), limit)
                .unwrap_or(0)
                != limit
        })
    }

    pub fn record_old_worker_request(
        &mut self,
        worker_id: &str,
        kind: JobKind,
        now: Instant,
    ) -> bool {
        match self.workers.get_mut(worker_id) {
            Some(WorkerSlot::Active(worker)) => {
                worker.job_kind_requested_at.insert(kind, now);
                true
            }
            Some(WorkerSlot::Draining(_)) | None => false,
        }
    }

    pub fn remaining_capacity(&self, worker_id: &str, kind: &JobKind) -> u32 {
        match self.workers.get(worker_id) {
            Some(WorkerSlot::Active(w)) => w.remaining_capacity(kind),
            Some(WorkerSlot::Draining(_)) | None => 0,
        }
    }

    pub fn assigned_job_count(&self, worker_id: &str, kind: &JobKind) -> u32 {
        self.workers
            .get(worker_id)
            .map_or(0, |slot| slot.shared().count_jobs_of_kind(kind))
    }

    pub fn has_capacity(&self, worker_id: &str, kind: &JobKind) -> bool {
        self.remaining_capacity(worker_id, kind) > 0
    }

    pub fn within_build_limit(&self, worker_id: &str) -> bool {
        match self.workers.get(worker_id) {
            Some(WorkerSlot::Active(worker)) if !worker.manages_workers => worker
                .job_kind_limits
                .get(&JobKind::Build)
                .is_some_and(|limit| worker.build_jobs() <= *limit),
            _ => false,
        }
    }

    pub fn has_free_build_slot(&self, worker_id: &str) -> bool {
        match self.workers.get(worker_id) {
            Some(WorkerSlot::Active(worker)) if !worker.manages_workers => {
                if worker.job_kind_limits.contains_key(&JobKind::Build) {
                    worker.remaining_capacity(&JobKind::Build) > 0
                } else {
                    worker.build_jobs() < worker.max_concurrent_builds
                }
            }
            Some(_) | None => false,
        }
    }

    pub fn free_build_slots(&self, worker_id: &str, millicores_per_build: u32) -> u32 {
        let Some(worker) = self.workers.get(worker_id).map(WorkerSlot::shared) else {
            return 0;
        };
        let total_millicores = worker.cpu_count.saturating_mul(1000);
        if total_millicores == 0 {
            return u32::MAX;
        }
        let timelines = self.running_build_phase_timelines(worker_id, Instant::now());
        let reserved_millicores = if timelines.iter().any(|t| !t.usage_phases.is_empty()) {
            let probe =
                crate::estimate::candidate_peak_cpu_ram_builds(&timelines, 1_000, &[], 0, 0);
            u32::try_from(probe.peak_cpu_millicores).unwrap_or(u32::MAX)
        } else {
            worker.cpu_reserved_millicores()
        };
        let unreserved_millicores = total_millicores.saturating_sub(reserved_millicores);
        let builds_fit = unreserved_millicores / millicores_per_build.max(1);
        if worker.assigned_cpu_build_jobs() == 0 {
            builds_fit.max(1)
        } else {
            builds_fit
        }
    }

    pub fn workers_freeing_slot_within(
        &self,
        limit: Duration,
        now: Instant,
    ) -> impl Iterator<Item = WorkerSlotFreeSoon> + '_ {
        self.worker_slots_for_jobs().filter_map(move |(id, slot)| {
            let WorkerSlot::Active(w) = slot else {
                return None;
            };
            let (time_until_free, ending_job_id, ending) = w
                .next_build_to_finish(now)
                .filter(|(time_until_free, ..)| *time_until_free <= limit)?;
            let mut job_end_resources = w.assigned_jobs.released_ram_and_cores();
            job_end_resources.retain(|release| release.job_id != ending_job_id);
            Some(WorkerSlotFreeSoon {
                worker_id: id.clone(),
                time_until_free,
                metrics: remove_build_from_metrics(self.metrics_for(id)?, ending),
                job_end_resources,
            })
        })
    }

    pub fn expected_slot_releases(&self, worker_id: &str) -> Vec<crate::ExpectedJobRelease> {
        self.workers.get(worker_id).map_or_else(Vec::new, |slot| {
            slot.shared().assigned_jobs.expected_slot_releases()
        })
    }

    pub fn has_idle_eval_only_worker(&self, fetch_needs_secrets: bool) -> bool {
        self.worker_slots_for_jobs().any(|(_, slot)| match slot {
            WorkerSlot::Active(w) => {
                let can_fetch =
                    w.capabilities.network && (!fetch_needs_secrets || w.capabilities.secrets);
                w.capabilities.eval && !can_fetch && w.assigned_jobs.is_empty()
            }
            WorkerSlot::Draining(_) => false,
        })
    }

    pub fn assign_job(
        &mut self,
        worker_id: &str,
        job_id: &str,
        kind: JobKind,
        reserved_ram_mb: u64,
        reserved_cpu_millicores: u32,
        expected_end: Option<Instant>,
    ) {
        let runs_build = kind == JobKind::Build;
        self.insert_assigned_job(
            worker_id,
            job_id,
            AssignedJob {
                kind,
                runs_build,
                stage: None,
                reserved_ram_mb,
                initial_reserved_ram_mb: reserved_ram_mb,
                reserved_cpu_millicores,
                expected_end,
                build_started_at: Some(Instant::now()),
                usage_phases: Vec::new(),
                observed_ram_mb: 0,
                observed_current_ram_mb: None,
                observed_cpu_millicores: None,
                devices: Vec::new(),
                guest: GuestSize::default(),
                waiting_for_input: false,
                slot: BuildSlotUse::default(),
                split_member: false,
                assigned_at: gradient_types::now(),
                expected_work: JobTotals::default(),
            },
            true,
        );
    }

    pub fn assign_job_waiting_for_inputs(
        &mut self,
        worker_id: &str,
        job_id: &str,
        slot: BuildSlotUse,
        reserved_ram_mb: u64,
        reserved_cpu_millicores: u32,
    ) {
        self.insert_assigned_job(
            worker_id,
            job_id,
            AssignedJob {
                kind: JobKind::Build,
                runs_build: true,
                stage: None,
                reserved_ram_mb,
                initial_reserved_ram_mb: reserved_ram_mb,
                reserved_cpu_millicores,
                expected_end: None,
                build_started_at: None,
                usage_phases: Vec::new(),
                observed_ram_mb: 0,
                observed_current_ram_mb: None,
                observed_cpu_millicores: None,
                devices: Vec::new(),
                guest: GuestSize::default(),
                waiting_for_input: true,
                slot,
                split_member: false,
                assigned_at: gradient_types::now(),
                expected_work: JobTotals::default(),
            },
            true,
        );
    }

    pub fn assigned_job(&self, worker_id: &str, job_id: &str) -> Option<&AssignedJob> {
        self.assigned_jobs(worker_id)?.get(job_id)
    }

    pub fn assigned_jobs(&self, worker_id: &str) -> Option<&JobsWithTotals> {
        Some(&self.workers.get(worker_id)?.shared().assigned_jobs)
    }

    pub fn start_waiting_job(
        &mut self,
        worker_id: &str,
        job_id: &str,
        slot: BuildSlotUse,
        reserved_ram_mb: u64,
        reserved_cpu_millicores: u32,
        expected_end: Option<Instant>,
    ) -> bool {
        self.workers
            .get_mut(worker_id)
            .and_then(|worker| {
                worker.shared_mut().assigned_jobs.update_job(job_id, |job| {
                    if !job.waiting_for_input {
                        return false;
                    }
                    job.waiting_for_input = false;
                    job.slot = slot;
                    job.assigned_at = gradient_types::now();
                    job.reserved_ram_mb = reserved_ram_mb;
                    job.initial_reserved_ram_mb = reserved_ram_mb;
                    job.reserved_cpu_millicores = reserved_cpu_millicores;
                    job.expected_end = expected_end;
                    job.build_started_at = Some(Instant::now());
                    true
                })
            })
            .unwrap_or(false)
    }

    pub fn assign_non_build_job(
        &mut self,
        worker_id: &str,
        job_id: &str,
        reserved_ram_mb: u64,
        expected_end: Option<Instant>,
    ) {
        self.insert_assigned_job(
            worker_id,
            job_id,
            AssignedJob {
                kind: JobKind::Build,
                runs_build: false,
                stage: None,
                reserved_ram_mb,
                initial_reserved_ram_mb: reserved_ram_mb,
                reserved_cpu_millicores: 0,
                expected_end,
                build_started_at: None,
                usage_phases: Vec::new(),
                observed_ram_mb: 0,
                observed_current_ram_mb: None,
                observed_cpu_millicores: None,
                devices: Vec::new(),
                guest: GuestSize::default(),
                waiting_for_input: false,
                slot: BuildSlotUse::default(),
                split_member: false,
                assigned_at: gradient_types::now(),
                expected_work: JobTotals::default(),
            },
            true,
        );
    }

    pub fn assign_input_fetch_job(&mut self, worker_id: &str, job_id: &str) {
        self.insert_assigned_job(
            worker_id,
            job_id,
            AssignedJob {
                kind: JobKind::Build,
                runs_build: false,
                stage: None,
                reserved_ram_mb: 0,
                initial_reserved_ram_mb: 0,
                reserved_cpu_millicores: 0,
                expected_end: None,
                build_started_at: None,
                usage_phases: Vec::new(),
                observed_ram_mb: 0,
                observed_current_ram_mb: None,
                observed_cpu_millicores: None,
                devices: Vec::new(),
                guest: GuestSize::default(),
                waiting_for_input: false,
                slot: BuildSlotUse::default(),
                split_member: false,
                assigned_at: gradient_types::now(),
                expected_work: JobTotals::default(),
            },
            false,
        );
    }

    fn insert_assigned_job(
        &mut self,
        worker_id: &str,
        job_id: &str,
        job: AssignedJob,
        consume_job_request: bool,
    ) {
        if let Some(slot) = self.workers.get_mut(worker_id) {
            let shared = slot.shared_mut();
            if consume_job_request {
                shared.job_kind_requested_at.remove(&job.kind);
            }
            let jobs = &mut shared.assigned_jobs;
            let (devices, guest) = jobs
                .remove(job_id)
                .map(|held| (held.devices, held.guest))
                .unwrap_or_default();
            shared.assign_job(
                job_id.to_owned(),
                AssignedJob {
                    devices,
                    guest,
                    ..job
                },
            );
        }
    }

    pub fn hold_exec(
        &mut self,
        worker_id: &str,
        job_id: &str,
        devices: Vec<DeviceRequest>,
        guest: GuestSize,
    ) {
        let Some(slot) = self.workers.get_mut(worker_id) else {
            return;
        };
        let shared = slot.shared_mut();
        shared.job_kind_requested_at.remove(&JobKind::Exec);
        if !shared.assigned_jobs.contains_key(job_id) {
            shared.assign_job(
                job_id.to_owned(),
                AssignedJob {
                    kind: JobKind::Exec,
                    runs_build: false,
                    stage: None,
                    reserved_ram_mb: 0,
                    initial_reserved_ram_mb: 0,
                    reserved_cpu_millicores: 0,
                    expected_end: None,
                    build_started_at: None,
                    usage_phases: Vec::new(),
                    observed_ram_mb: 0,
                    observed_current_ram_mb: None,
                    observed_cpu_millicores: None,
                    devices: Vec::new(),
                    guest: GuestSize::default(),
                    waiting_for_input: false,
                    slot: BuildSlotUse::default(),
                    split_member: false,
                    assigned_at: gradient_types::now(),
                    expected_work: JobTotals::default(),
                },
            );
        }
        shared.assigned_jobs.update_job(job_id, |held| {
            held.devices = devices;
            held.guest = guest;
        });
    }

    pub fn set_job_reserved_cpu_millicores(
        &mut self,
        worker_id: &str,
        job_id: &str,
        millicores: u32,
    ) {
        if let Some(slot) = self.workers.get_mut(worker_id) {
            slot.shared_mut().assigned_jobs.update_job(job_id, |job| {
                if job.runs_build {
                    job.reserved_cpu_millicores = millicores;
                }
            });
        }
    }

    pub fn mark_worker_working(&mut self, worker_id: &str) {
        if let Some(slot) = self.workers.get_mut(worker_id) {
            slot.shared_mut().idle_state = None;
        }
    }

    pub fn enter_stage(&mut self, worker_id: &str, job_id: &str, stage: BuildStage) -> bool {
        let entered = self
            .workers
            .get_mut(worker_id)
            .and_then(|slot| {
                slot.shared_mut().assigned_jobs.update_job(job_id, |job| {
                    job.stage = Some(stage);
                    if stage == BuildStage::Build {
                        job.build_started_at = Some(Instant::now());
                    }
                })
            })
            .is_some();
        if entered {
            self.mark_worker_working(worker_id);
        }
        entered
    }

    pub fn fleet_job_ids_in(&self, stage: BuildStage) -> impl Iterator<Item = &str> {
        self.workers.values().flat_map(move |slot| {
            slot.shared()
                .assigned_jobs
                .iter()
                .filter(move |(_, job)| job.stage == Some(stage))
                .map(|(job_id, _)| job_id.as_str())
        })
    }

    pub fn fleet_job_stages(&self) -> impl Iterator<Item = (&str, Option<BuildStage>)> {
        self.workers.values().flat_map(|slot| {
            slot.shared()
                .assigned_jobs
                .iter()
                .map(|(job_id, job)| (job_id.as_str(), job.stage))
        })
    }

    pub fn release_job_resources(&mut self, worker_id: &str, job_id: &str) -> bool {
        self.workers
            .get_mut(worker_id)
            .and_then(|worker| {
                worker.shared_mut().assigned_jobs.update_job(job_id, |job| {
                    job.slot = BuildSlotUse::SentBeforeInputs;
                    job.reserved_ram_mb = 0;
                    job.initial_reserved_ram_mb = 0;
                    job.reserved_cpu_millicores = 0;
                    job.expected_end = None;
                    job.build_started_at = None;
                    job.usage_phases = Vec::new();
                    job.observed_ram_mb = 0;
                    job.observed_current_ram_mb = None;
                    job.observed_cpu_millicores = None;
                    job.expected_work = JobTotals::default();
                })
            })
            .is_some()
    }

    pub fn release_job(&mut self, worker_id: &str, job_id: &str) -> bool {
        match self.workers.get_mut(worker_id) {
            Some(slot) => {
                let shared = slot.shared_mut();
                shared.unassign_job(job_id);
                shared.assigned_jobs.is_empty()
            }
            None => false,
        }
    }

    fn worker_slots_for_jobs(&self) -> impl Iterator<Item = (&String, &WorkerSlot)> {
        self.workers
            .iter()
            .filter(|(_, slot)| !slot.shared().manages_workers)
    }

    pub fn worker_count(&self) -> usize {
        self.worker_slots_for_jobs().count()
    }

    pub fn worker_counts(&self) -> (u32, u32) {
        let total = u32::try_from(self.worker_count()).unwrap_or(u32::MAX);
        let idle = self
            .worker_slots_for_jobs()
            .filter(|(_, slot)| slot.shared().assigned_jobs.is_empty())
            .count()
            .try_into()
            .unwrap_or(u32::MAX);
        (total, idle)
    }

    pub fn mean_cpu_core_score(&self) -> Option<f64> {
        self.mean_of(|s| {
            Some(s.cpu_core_score)
                .filter(|score| *score > 0)
                .map(f64::from)
        })
    }

    fn mean_of(&self, value: impl Fn(&WorkerShared) -> Option<f64>) -> Option<f64> {
        let values: Vec<f64> = self
            .workers
            .values()
            .filter_map(|slot| value(slot.shared()))
            .collect();
        (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
    }

    fn info_for(&self, id: &str, slot: &WorkerSlot) -> WorkerInfo {
        let s = slot.shared();
        WorkerInfo {
            id: id.to_owned(),
            capabilities: s.capabilities.clone(),
            architectures: s.architectures.clone(),
            system_features: s.system_features.clone(),
            max_concurrent_builds: s.max_concurrent_builds,
            assigned_job_count: s.assigned_jobs.len(),
            assigned_build_count: s.build_jobs() as usize,
            draining: slot.is_draining(),
            project_access: s.project_access.clone(),
            cpu_usage_pct: s.cpu_usage_pct,
            ram_free_mb: s.ram_free_mb,
            ram_without_jobs_mb: s.ram_without_jobs_mb,
            ram_without_jobs_mb_with_only_builds: s.ram_without_jobs_mb_with_only_builds,
            disk_space: s.disk_space,
            ram_total_mb: s.ram_total_mb,
            disk_speed_mbps: s.disk_speed_mbps,
            upload_speed_mbps: s.upload_speed_mbps,
            download_speed_mbps: s.download_speed_mbps,
            zone: s.zone.clone(),
            exec: s.exec_inventory(),
            protocol_version: s.protocol_version,
            proxy_worker_id: s.proxy_worker_id.clone(),
            manages_workers: s.manages_workers,
            vm_kinds: s.vm_kinds.clone(),
        }
    }

    pub fn all_workers(&self) -> Vec<WorkerInfo> {
        self.workers
            .iter()
            .map(|(id, slot)| self.info_for(id, slot))
            .collect()
    }

    pub fn connected_worker_connections(&self) -> Vec<WorkerConnection> {
        self.workers
            .iter()
            .map(|(id, slot)| WorkerConnection {
                worker_id: id.clone(),
                proxy_worker_id: slot.shared().proxy_worker_id.clone(),
                admin_stop_requested: slot.shared().admin_stop_requested,
            })
            .collect()
    }

    pub fn connected_workers(&self) -> impl Iterator<Item = (&str, &WorkerShared)> {
        self.workers
            .iter()
            .map(|(id, slot)| (id.as_str(), slot.shared()))
    }

    pub fn connected_proxy_sessions(&self) -> impl Iterator<Item = WorkerInfo> {
        self.workers
            .iter()
            .filter(|(_, slot)| slot.shared().manages_workers)
            .map(|(id, slot)| self.info_for(id, slot))
    }

    pub fn job_policy(&self) -> &Arc<dyn WorkerJobPolicy> {
        &self.job_policy
    }

    pub fn connected_added_worker_ids(&self) -> impl Iterator<Item = &str> {
        self.workers
            .iter()
            .filter(|(_, slot)| slot.shared().proxy_worker_id.is_some())
            .map(|(id, _)| id.as_str())
    }

    pub fn worker_is_draining(&self, worker_id: &str) -> bool {
        self.workers
            .get(worker_id)
            .is_some_and(WorkerSlot::is_draining)
    }

    pub fn non_draining_worker_ids(&self) -> impl Iterator<Item = &str> {
        self.worker_slots_for_jobs()
            .filter(|(_, slot)| !slot.is_draining())
            .map(|(id, _)| id.as_str())
    }

    pub fn stale_worker_ids(&self, now_ms: i64, timeout_ms: i64) -> Vec<String> {
        self.workers
            .iter()
            .filter(|(_, slot)| {
                now_ms - slot.shared().last_seen.load(Ordering::Relaxed) > timeout_ms
            })
            .map(|(id, _)| id.clone())
            .collect()
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WorkerInfo {
    pub id: String,
    pub capabilities: GradientCapabilities,
    pub architectures: Vec<String>,
    pub system_features: Vec<String>,
    pub max_concurrent_builds: u32,
    pub assigned_job_count: usize,
    pub assigned_build_count: usize,
    pub draining: bool,
    pub project_access: ProjectAccess,
    pub cpu_usage_pct: Option<f32>,
    pub ram_free_mb: Option<u64>,
    #[serde(default)]
    pub ram_without_jobs_mb: Option<u64>,
    #[serde(default)]
    pub ram_without_jobs_mb_with_only_builds: Option<u64>,
    pub disk_space: Option<WorkerDiskSpace>,
    pub ram_total_mb: u64,
    pub disk_speed_mbps: Option<f32>,
    pub upload_speed_mbps: Option<f32>,
    pub download_speed_mbps: Option<f32>,
    pub zone: Option<String>,
    pub exec: Option<ExecInventory>,
    pub protocol_version: u16,
    #[serde(default)]
    pub proxy_worker_id: Option<String>,
    #[serde(default)]
    pub manages_workers: bool,
    #[serde(default)]
    pub vm_kinds: Vec<VmKind>,
}

impl From<&WorkerInfo> for gradient_api_types::WorkerInfo {
    fn from(worker: &WorkerInfo) -> Self {
        Self {
            id: worker.id.clone(),
            capabilities: worker.capabilities.clone(),
            architectures: worker.architectures.clone(),
            system_features: worker.system_features.clone(),
            max_concurrent_builds: worker.max_concurrent_builds,
            assigned_job_count: worker.assigned_job_count,
            draining: worker.draining,
            authorized_peers: match &worker.project_access {
                ProjectAccess::AllProjects => None,
                ProjectAccess::OnlyListedProjects(projects) => Some(projects.clone()),
            },
            exec: worker.exec.clone().map(ExecOffer::from),
        }
    }
}

impl From<&WorkerInfo> for gradient_api_types::WorkerLiveInfo {
    fn from(w: &WorkerInfo) -> Self {
        Self {
            capabilities: w.capabilities.clone(),
            architectures: w.architectures.clone(),
            system_features: w.system_features.clone(),
            max_concurrent_builds: w.max_concurrent_builds,
            assigned_job_count: w.assigned_job_count,
            draining: w.draining,
            ram_total_mb: (w.ram_total_mb > 0).then_some(w.ram_total_mb),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_port::{SessionPort, SessionSignal};
    use crate::worker_state::WorkerProfile;
    use gradient_types::ids::ProjectId;
    use gradient_wire::types::DeviceClass;
    use std::collections::HashSet;
    use tokio::sync::mpsc;

    fn caps() -> GradientCapabilities {
        GradientCapabilities::default()
    }

    fn port() -> (Arc<dyn SessionPort>, mpsc::UnboundedReceiver<SessionSignal>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Arc::new(tx), rx)
    }

    fn eval_caps(eval: bool, network: bool) -> GradientCapabilities {
        GradientCapabilities {
            eval,
            network,
            ..GradientCapabilities::default()
        }
    }

    #[test]
    fn working_worker_has_no_first_assignment_durations() {
        let started = Instant::now();
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        let durations = |pool: &WorkerPool| {
            pool.metrics_for("w1")
                .expect("w1 is registered")
                .first_assignment_durations
        };
        let idle = Duration::from_millis(30);
        std::thread::sleep(idle);

        pool.assign_input_fetch_job("w1", "a");
        assert!(durations(&pool).is_some_and(|first| first.idle_before_first >= idle));
        pool.assign_input_fetch_job("w1", "b");
        pool.release_job("w1", "a");
        assert!(durations(&pool).is_some_and(|first| first.idle_before_first >= idle));

        pool.enter_stage("w1", "b", BuildStage::Build);
        assert_eq!(durations(&pool), None);
        pool.assign_input_fetch_job("w1", "c");
        pool.release_job("w1", "b");
        assert_eq!(durations(&pool), None);

        pool.release_job("w1", "c");
        let idle_after_builds = durations(&pool).map(|first| first.idle_before_first);
        assert!(idle_after_builds.is_some_and(|after| after + idle <= started.elapsed()));
    }

    #[test]
    fn returned_job_keeps_the_idle_time() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        let idle = Duration::from_millis(30);
        std::thread::sleep(idle);

        pool.assign_input_fetch_job("w1", "a");
        std::thread::sleep(idle);
        pool.release_job("w1", "a");

        let first = pool
            .metrics_for("w1")
            .and_then(|metrics| metrics.first_assignment_durations)
            .expect("w1 has not started a job");
        assert!(first.idle_before_first >= idle * 2);
        assert_eq!(first.first_assignment_age, Duration::ZERO);
    }

    #[test]
    fn idle_eval_only_worker_detected() {
        let mut pool = WorkerPool::new();
        pool.register(
            "f1".into(),
            eval_caps(true, true),
            ProjectAccess::AllProjects,
            port().0,
        );
        assert!(
            !pool.has_idle_eval_only_worker(false),
            "only a network worker present"
        );
        assert!(
            pool.has_idle_eval_only_worker(true),
            "a network worker without secrets can't fetch a private repository"
        );

        pool.register(
            "e1".into(),
            eval_caps(true, false),
            ProjectAccess::AllProjects,
            port().0,
        );
        assert!(
            pool.has_idle_eval_only_worker(false),
            "idle eval-only worker present"
        );

        pool.assign_job("e1", "j1", JobKind::Flake, 0, 0, None);
        assert!(
            !pool.has_idle_eval_only_worker(false),
            "eval-only worker is busy"
        );
    }

    #[test]
    fn draining_eval_only_worker_does_not_count() {
        let mut pool = WorkerPool::new();
        pool.register(
            "e1".into(),
            eval_caps(true, false),
            ProjectAccess::AllProjects,
            port().0,
        );
        pool.mark_draining("e1");
        assert!(
            !pool.has_idle_eval_only_worker(false),
            "draining worker excluded"
        );
    }

    #[test]
    fn a_session_that_manages_workers_has_no_capacity_and_is_not_counted() {
        let mut pool = WorkerPool::new();
        pool.register(
            "proxy".into(),
            GradientCapabilities {
                build: true,
                exec: true,
                ..eval_caps(true, false)
            },
            ProjectAccess::AllProjects,
            port().0,
        );
        assert!(pool.has_idle_eval_only_worker(false));
        pool.set_worker_session_facts("proxy", None, true);

        for kind in [JobKind::Build, JobKind::Flake, JobKind::Exec] {
            pool.set_job_limit("proxy", &kind, 5);
            let caps = pool.worker_caps("proxy").expect("the session is connected");
            assert!(!caps.takes_jobs_of(&kind), "{kind:?}");
            assert_eq!(pool.remaining_capacity("proxy", &kind), 0, "{kind:?}");
        }
        assert!(!pool.has_free_build_slot("proxy"));
        assert!(!pool.has_idle_eval_only_worker(false));
        assert_eq!(pool.worker_count(), 0);
        assert_eq!(pool.worker_counts(), (0, 0));
        assert_eq!(pool.non_draining_worker_ids().count(), 0);
    }

    #[test]
    fn test_register_and_is_connected() {
        let mut pool = WorkerPool::new();
        assert!(!pool.is_connected("w1"));
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        assert!(pool.is_connected("w1"));
        assert_eq!(pool.worker_count(), 1);
    }

    #[test]
    fn test_unregister_returns_assigned_jobs() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.assign_job("w1", "j1", JobKind::Build, 0, 0, None);
        pool.assign_job("w1", "j2", JobKind::Build, 0, 0, None);

        let mut jobs = pool.unregister("w1");
        jobs.sort();
        assert_eq!(jobs, vec!["j1", "j2"]);
        assert!(!pool.is_connected("w1"));
        assert_eq!(pool.worker_count(), 0);
    }

    #[test]
    fn mean_cpu_core_score_skips_workers_without_one() {
        let mut pool = WorkerPool::new();
        assert_eq!(pool.mean_cpu_core_score(), None);
        for (id, score) in [("w1", 1_000), ("w2", 3_000), ("w3", 0)] {
            pool.register(id.into(), caps(), ProjectAccess::AllProjects, port().0);
            pool.update_capabilities(
                id,
                WorkerProfile {
                    max_concurrent_builds: 1,
                    cpu_count: 1,
                    ram_total_mb: 1,
                    cpu_core_score: score,
                    ..Default::default()
                },
            );
        }
        assert_eq!(pool.mean_cpu_core_score(), Some(2_000.0));
    }

    #[test]
    fn reregister_preserves_reported_capabilities() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            WorkerProfile {
                architectures: vec!["x86_64-linux".into()],
                system_features: vec!["kvm".into()],
                max_concurrent_builds: 4,
                cpu_count: 8,
                ram_total_mb: 16384,
                cpu_core_score: 1200,
                zone: Some("fra1".into()),
                endpoint: Some("10.0.0.7:7000".into()),
                build_cores: Some(6),
                exec: None,
            },
        );

        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);

        let workers = pool.all_workers();
        assert_eq!(workers[0].architectures, vec!["x86_64-linux"]);
        assert_eq!(workers[0].system_features, vec!["kvm"]);
        assert_eq!(workers[0].max_concurrent_builds, 4);
        let shared = pool.workers["w1"].shared();
        assert_eq!(shared.zone.as_deref(), Some("fra1"));
        assert_eq!(shared.endpoint.as_deref(), Some("10.0.0.7:7000"));
        let view = pool.metrics_for("w1").unwrap();
        assert_eq!((view.cpu_count, view.build_cores), (8, 6));
        assert_eq!(view.ram_total_mb, 16384);
    }

    #[test]
    fn an_empty_zone_is_no_zone() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            WorkerProfile {
                zone: Some(String::new()),
                endpoint: Some(String::new()),
                ..Default::default()
            },
        );

        let shared = pool.workers["w1"].shared();
        assert_eq!(shared.zone, None);
        assert_eq!(shared.endpoint, None);
    }

    #[test]
    fn worker_caps_carry_the_zone() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            WorkerProfile {
                zone: Some("fra1".into()),
                ..Default::default()
            },
        );

        assert_eq!(
            pool.worker_caps("w1").unwrap().zone.as_deref(),
            Some("fra1")
        );
    }

    #[test]
    fn test_update_metrics_updates_view() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            WorkerProfile {
                max_concurrent_builds: 1,
                cpu_count: 4,
                ram_total_mb: 8192,
                cpu_core_score: 1000,
                ..Default::default()
            },
        );

        let view = pool.metrics_for("w1").unwrap();
        assert_eq!(view.cpu_usage_pct, None);
        assert_eq!(view.ram_free_mb, None);
        assert_eq!(view.disk_speed_mbps, None);
        assert_eq!(view.upload_speed_mbps, None);
        assert_eq!(view.download_speed_mbps, None);

        pool.update_metrics("w1", 42.5, 3000, Some(550.0), Some(120.0), Some(900.0));
        let view = pool.metrics_for("w1").unwrap();
        assert_eq!(view.cpu_usage_pct, Some(42.5));
        assert_eq!(view.ram_free_mb, Some(3000));
        assert_eq!(view.ram_without_jobs_mb, Some(3000));
        assert_eq!(view.disk_speed_mbps, Some(550.0));
        assert_eq!(view.upload_speed_mbps, Some(120.0));
        assert_eq!(view.download_speed_mbps, Some(900.0));
        assert_eq!(view.cpu_count, 4);
        assert_eq!(view.ram_total_mb, 8192);

        assert!(pool.metrics_for("unknown").is_none());
    }

    #[test]
    fn worker_caps_snapshot_is_coherent() {
        let mut pool = WorkerPool::new();
        pool.register(
            "w1".into(),
            GradientCapabilities {
                network: true,
                secrets: true,
                eval: true,
                ..Default::default()
            },
            ProjectAccess::AllProjects,
            port().0,
        );
        pool.update_capabilities(
            "w1",
            WorkerProfile {
                architectures: vec!["x86_64-linux".into()],
                system_features: vec!["kvm".into()],
                max_concurrent_builds: 4,
                cpu_count: 8,
                ram_total_mb: 16384,
                cpu_core_score: 1200,
                ..Default::default()
            },
        );
        pool.update_metrics("w1", 12.5, 9000, None, None, None);

        let caps = pool.worker_caps("w1").unwrap();
        assert!(caps.capabilities.network);
        assert!(caps.capabilities.eval);
        assert_eq!(caps.architectures, vec!["x86_64-linux"]);
        assert_eq!(caps.system_features, vec!["kvm"]);
        assert_eq!(caps.metrics.unwrap().ram_free_mb, Some(9000));

        assert!(pool.worker_caps("unknown").is_none());
    }

    fn pool_with_build_worker(max_concurrent_builds: u32) -> WorkerPool {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            WorkerProfile {
                max_concurrent_builds,
                ..Default::default()
            },
        );
        pool
    }

    #[test]
    fn a_worker_has_no_capacity_before_its_first_job_limit() {
        let pool = pool_with_build_worker(32);

        assert_eq!(pool.remaining_capacity("w1", &JobKind::Build), 0);
        assert!(!pool.has_capacity("w1", &JobKind::Build));
    }

    #[test]
    fn build_capacity_is_the_smaller_of_limit_and_slots_minus_build_jobs() {
        let mut pool = pool_with_build_worker(32);
        pool.assign_job("w1", "j1", JobKind::Build, 0, 0, None);
        pool.assign_job("w1", "j2", JobKind::Build, 0, 0, None);

        assert!(pool.set_job_limit("w1", &JobKind::Build, 128));
        assert_eq!(pool.remaining_capacity("w1", &JobKind::Build), 30);
        assert!(pool.set_job_limit("w1", &JobKind::Build, 4));
        assert_eq!(pool.remaining_capacity("w1", &JobKind::Build), 2);
        assert!(pool.set_job_limit("w1", &JobKind::Build, 1));
        assert_eq!(pool.remaining_capacity("w1", &JobKind::Build), 0);
        assert!(!pool.has_capacity("w1", &JobKind::Build));
    }

    #[test]
    fn set_job_limit_reports_only_a_changed_value() {
        let mut pool = pool_with_build_worker(32);

        assert!(!pool.set_job_limit("w1", &JobKind::Flake, 0));
        assert!(pool.set_job_limit("w1", &JobKind::Flake, 3));
        assert!(!pool.set_job_limit("w1", &JobKind::Flake, 3));
        assert!(!pool.set_job_limit("unknown", &JobKind::Flake, 3));
    }

    #[test]
    fn flake_and_exec_capacity_is_the_limit_minus_jobs_of_that_kind() {
        let mut pool = pool_with_build_worker(32);
        pool.assign_job("w1", "eval", JobKind::Flake, 0, 0, None);
        for build in 0..5 {
            pool.assign_job("w1", &format!("b{build}"), JobKind::Build, 0, 0, None);
        }

        pool.set_job_limit("w1", &JobKind::Flake, 3);
        assert_eq!(pool.remaining_capacity("w1", &JobKind::Flake), 2);
        pool.set_job_limit("w1", &JobKind::Exec, 2);
        assert_eq!(pool.remaining_capacity("w1", &JobKind::Exec), 0);
    }

    #[test]
    fn a_draining_worker_has_no_capacity() {
        let mut pool = pool_with_build_worker(10);
        pool.set_job_limit("w1", &JobKind::Build, 8);

        pool.mark_draining("w1");
        assert_eq!(pool.remaining_capacity("w1", &JobKind::Build), 0);
        assert!(!pool.has_capacity("w1", &JobKind::Build));

        pool.cancel_draining("w1");
        assert_eq!(pool.remaining_capacity("w1", &JobKind::Build), 8);
    }

    #[test]
    fn test_project_access_for_worker_id_returns_project_set_for_registered_worker_and_none_for_unknown_worker()
     {
        let mut pool = WorkerPool::new();
        let peer_a = ProjectId::now_v7();
        let peer_b = ProjectId::now_v7();

        pool.register(
            "w1".into(),
            caps(),
            ProjectAccess::OnlyListedProjects(HashSet::from([peer_a, peer_b])),
            port().0,
        );
        let access = pool.project_access_for_worker_id("w1").unwrap();
        assert!(access.contains(&peer_a));
        assert!(access.contains(&peer_b));
        assert!(!access.contains(&ProjectId::now_v7()));

        assert!(pool.project_access_for_worker_id("w2").is_none());
    }

    #[test]
    fn test_replace_worker_authorization_updates_projects_and_capabilities_and_returns_false_for_unknown_worker()
     {
        let mut pool = WorkerPool::new();
        let peer_a = ProjectId::now_v7();
        let peer_b = ProjectId::now_v7();
        let with_exec = GradientCapabilities {
            exec: true,
            secrets: true,
            ..GradientCapabilities::default()
        };

        pool.register(
            "w1".into(),
            with_exec,
            ProjectAccess::OnlyListedProjects(HashSet::from([peer_a, peer_b])),
            port().0,
        );

        assert!(pool.replace_worker_authorization(
            "w1",
            ProjectAccess::OnlyListedProjects(HashSet::from([peer_b])),
            caps(),
        ));
        let access = pool.project_access_for_worker_id("w1").unwrap();
        assert!(!access.contains(&peer_a));
        assert!(access.contains(&peer_b));
        let replaced = pool.gradient_caps_for("w1").unwrap();
        assert!(!replaced.exec && !replaced.secrets);

        assert!(!pool.replace_worker_authorization(
            "w2",
            ProjectAccess::no_project_access(),
            caps()
        ));
        assert!(pool.project_access_for_worker_id("w2").is_none());
    }

    #[test]
    fn worker_with_empty_only_projects_set_serves_no_project() {
        let mut pool = WorkerPool::new();
        pool.register(
            "w1".into(),
            caps(),
            ProjectAccess::OnlyListedProjects(HashSet::new()),
            port().0,
        );
        assert!(
            !pool
                .project_access_for_worker_id("w1")
                .unwrap()
                .contains(&ProjectId::now_v7())
        );

        pool.register(
            "w2".into(),
            caps(),
            ProjectAccess::OnlyListedProjects(HashSet::from([ProjectId::now_v7()])),
            port().0,
        );
        pool.replace_worker_authorization(
            "w2",
            ProjectAccess::OnlyListedProjects(HashSet::new()),
            caps(),
        );
        assert!(
            !pool
                .project_access_for_worker_id("w2")
                .unwrap()
                .contains(&ProjectId::now_v7())
        );

        let shown = serde_json::to_value(
            pool.all_workers()
                .iter()
                .map(gradient_api_types::WorkerInfo::from)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        for worker in shown.as_array().unwrap() {
            assert_eq!(worker["authorized_peers"], serde_json::json!([]));
        }
    }

    #[test]
    fn build_capacity_strict_at_limit() {
        let mut pool = pool_with_build_worker(2);
        pool.set_job_limit("w1", &JobKind::Build, 128);

        assert!(pool.has_capacity("w1", &JobKind::Build), "0/2 has capacity");
        pool.assign_job("w1", "j1", JobKind::Build, 0, 0, None);
        assert!(pool.has_capacity("w1", &JobKind::Build), "1/2 has capacity");
        pool.assign_job("w1", "j2", JobKind::Build, 0, 0, None);
        assert!(
            !pool.has_capacity("w1", &JobKind::Build),
            "2/2 is at limit - must reject"
        );
        pool.release_job("w1", "j2");
        assert!(pool.has_capacity("w1", &JobKind::Build), "1/2 again");
    }

    #[test]
    fn the_next_build_to_finish_is_the_soonest_build_not_yet_overdue() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        let now = Instant::now();
        let in_secs = |secs| Some(now + Duration::from_secs(secs));
        let next = |pool: &WorkerPool, at| {
            pool.workers["w1"]
                .shared()
                .next_build_to_finish(at)
                .map(|(until_end, _, job)| (until_end, job.reserved_cpu_millicores))
        };
        assert_eq!(next(&pool, now), None);

        pool.assign_job("w1", "slow", JobKind::Build, 0, 4_000, in_secs(40));
        pool.assign_job("w1", "fast", JobKind::Build, 0, 1_000, in_secs(10));
        pool.assign_job("w1", "unknown", JobKind::Build, 0, 0, None);
        pool.assign_job("w1", "eval", JobKind::Flake, 0, 0, in_secs(1));
        assert_eq!(next(&pool, now), Some((Duration::from_secs(10), 1_000)));
        assert_eq!(
            next(&pool, now + Duration::from_secs(25)),
            Some((Duration::from_secs(15), 4_000))
        );
    }

    #[test]
    fn copy_job_end_listed_not_next_build_end() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        let now = Instant::now();
        let ends_at = Some(now + Duration::from_secs(10));
        pool.assign_non_build_job("w1", "copy", 0, ends_at);
        pool.assign_job("w1", "eval", JobKind::Flake, 0, 0, ends_at);

        let copy = crate::ExpectedJobRelease {
            job_id: "copy".into(),
            ram_mb: 0,
            cpu_millicores: 0,
            expected_end: ends_at,
        };
        assert_eq!(pool.expected_slot_releases("w1"), [copy]);
        assert!(
            pool.workers["w1"]
                .shared()
                .next_build_to_finish(now)
                .is_none()
        );
    }

    #[test]
    fn ram_for_slot_freed_soon_not_listed_again() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        let now = Instant::now();
        let in_secs = |secs| Some(now + Duration::from_secs(secs));
        pool.assign_job("w1", "ending", JobKind::Build, 2_000, 0, in_secs(10));
        pool.assign_job("w1", "slow", JobKind::Build, 3_000, 0, in_secs(40));
        let slow = crate::ExpectedJobRelease {
            job_id: "slow".into(),
            ram_mb: 3_000,
            cpu_millicores: 0,
            expected_end: in_secs(40),
        };

        let soon: Vec<_> = pool
            .workers_freeing_slot_within(Duration::from_secs(30), now)
            .collect();

        assert_eq!(soon[0].job_end_resources, [slow]);
        assert_eq!(pool.worker_caps("w1").unwrap().job_end_resources.len(), 2);
    }

    #[test]
    fn a_cpu_report_counts_only_the_builds_still_assigned_until_the_next_report() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            WorkerProfile {
                cpu_count: 8,
                ram_total_mb: 64_000,
                max_concurrent_builds: 4,
                ..Default::default()
            },
        );
        let cpu = |pool: &WorkerPool| pool.metrics_for("w1").unwrap().cpu_usage_pct;
        pool.update_metrics("w1", 40.0, 20_000, None, None, None);
        pool.assign_job("w1", "a", JobKind::Build, 1_000, 4_000, None);
        pool.assign_job("w1", "b", JobKind::Build, 1_000, 4_000, None);
        assert_eq!(cpu(&pool), Some(40.0));

        pool.update_metrics("w1", 100.0, 20_000, None, None, None);
        pool.release_job("w1", "a");
        assert_eq!(cpu(&pool), Some(50.0));

        pool.assign_job("w1", "c", JobKind::Build, 1_000, 4_000, None);
        pool.assign_job("w1", "d", JobKind::Build, 1_000, 4_000, None);
        assert_eq!(cpu(&pool), Some(100.0));

        pool.update_metrics("w1", 60.0, 20_000, None, None, None);
        pool.release_job("w1", "c");
        assert_eq!(cpu(&pool), Some(40.0));
        pool.assign_job("w1", "e", JobKind::Build, 1_000, 4_000, None);
        pool.assign_job("w1", "f", JobKind::Build, 1_000, 4_000, None);
        assert_eq!(cpu(&pool), Some(80.0));
    }

    #[test]
    fn a_worker_freeing_a_slot_reports_its_load_without_the_ending_build() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            WorkerProfile {
                cpu_count: 8,
                ram_total_mb: 64_000,
                max_concurrent_builds: 2,
                ..Default::default()
            },
        );
        pool.update_metrics("w1", 100.0, 20_000, None, None, None);
        let now = Instant::now();
        pool.assign_job("w1", "fast", JobKind::Build, 48_000, 4_000, Some(now));
        pool.observe_build_ram("w1", Some(vec![("fast".into(), 10_000)]));
        pool.assign_job(
            "w1",
            "slow",
            JobKind::Build,
            2_000,
            4_000,
            Some(now + Duration::from_secs(60)),
        );

        let freeing: Vec<_> = pool
            .workers_freeing_slot_within(Duration::from_secs(30), now)
            .collect();
        assert_eq!(freeing.len(), 1);
        let metrics = &freeing[0].metrics;
        assert_eq!(freeing[0].time_until_free, Duration::ZERO);
        assert_eq!(metrics.assigned_build_job_count, 1);
        assert_eq!(metrics.running_build_millicores, 4_000);
        assert_eq!(metrics.ram_reserved_mb, 2_000);
        assert_eq!(metrics.ram_available_mb(), Some(28_000));
        assert_eq!(metrics.cpu_usage_pct, Some(50.0));
    }

    #[test]
    fn an_eval_job_leaves_build_capacity_alone() {
        let mut pool = pool_with_build_worker(1);
        pool.set_job_limit("w1", &JobKind::Build, 128);

        pool.assign_job("w1", "eval", JobKind::Flake, 0, 0, None);
        assert!(
            pool.has_capacity("w1", &JobKind::Build),
            "an evaluation waiting on its import still lets the import build here"
        );
        pool.assign_job("w1", "import", JobKind::Build, 0, 0, None);
        assert!(!pool.has_capacity("w1", &JobKind::Build));
    }

    #[test]
    fn the_worker_info_counts_build_jobs_apart_from_eval_jobs() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.assign_job("w1", "eval", JobKind::Flake, 0, 0, None);
        pool.assign_job("w1", "build", JobKind::Build, 0, 0, None);

        let info = &pool.all_workers()[0];
        assert_eq!(info.assigned_job_count, 2);
        assert_eq!(info.assigned_build_count, 1);
    }

    #[test]
    fn test_assign_and_release_job() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);

        pool.assign_job("w1", "j1", JobKind::Build, 0, 0, None);
        assert_eq!(pool.all_workers()[0].assigned_job_count, 1);

        pool.assign_job("w1", "j2", JobKind::Build, 0, 0, None);
        assert_eq!(pool.all_workers()[0].assigned_job_count, 2);

        assert!(!pool.release_job("w1", "j1"));
        assert_eq!(pool.all_workers()[0].assigned_job_count, 1);

        assert!(pool.release_job("w1", "j2"));
        assert_eq!(pool.all_workers()[0].assigned_job_count, 0);
    }

    #[test]
    fn a_jobs_stage_counts_for_its_worker_and_the_fleet_until_it_is_released() {
        let mut pool = WorkerPool::new();
        for id in ["w1", "w2"] {
            pool.register(id.into(), caps(), ProjectAccess::AllProjects, port().0);
        }
        pool.assign_job("w1", "a", JobKind::Build, 0, 0, None);
        pool.assign_job("w1", "b", JobKind::Build, 0, 0, None);
        pool.assign_job("w2", "c", JobKind::Build, 0, 0, None);
        pool.enter_stage("w1", "a", BuildStage::Build);
        pool.enter_stage("w1", "b", BuildStage::Prefetch);
        pool.enter_stage("w2", "c", BuildStage::Prefetch);
        pool.enter_stage("w2", "never-assigned", BuildStage::Build);

        assert_eq!(pool.metrics_for("w1").unwrap().running_builds, 1);
        assert_eq!(pool.metrics_for("w2").unwrap().running_builds, 0);
        assert_eq!(pool.fleet_job_ids_in(BuildStage::Prefetch).count(), 2);

        pool.enter_stage("w1", "b", BuildStage::Build);
        pool.release_job("w1", "a");
        assert_eq!(pool.metrics_for("w1").unwrap().running_builds, 1);
        assert_eq!(pool.fleet_job_ids_in(BuildStage::Prefetch).count(), 1);
    }

    #[test]
    fn test_reported_build_peaks_are_none_when_worker_advertises_no_ram_or_cores() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);

        let BuildMetrics {
            peak_ram_mb,
            build_cores,
            ..
        } = pool.clamp_reported_build_metrics_to_advertised_worker_capabilities(
            "w1",
            "job",
            BuildMetrics {
                peak_ram_mb: Some(4_000),
                build_cores: Some(8),
                oom_killed: true,
                ..Default::default()
            },
        );

        assert_eq!(
            (peak_ram_mb, build_cores),
            (None, None),
            "A worker can leave both total RAM and core count unset. The stored peak RAM and build cores for that worker stay absent. Neither field can equal measured 0."
        );
    }

    #[test]
    fn test_zero_reported_build_cores_and_peak_ram_are_stored_as_none() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            WorkerProfile {
                cpu_count: 8,
                ram_total_mb: 16_000,
                ..Default::default()
            },
        );

        let BuildMetrics {
            peak_ram_mb,
            build_cores,
            ..
        } = pool.clamp_reported_build_metrics_to_advertised_worker_capabilities(
            "w1",
            "job",
            BuildMetrics {
                peak_ram_mb: Some(0),
                build_cores: Some(0),
                oom_killed: true,
                ..Default::default()
            },
        );

        assert_eq!(
            (peak_ram_mb, build_cores),
            (None, None),
            "A worker can advertise RAM and cores, yet report 0 for both. That reported 0 is not a measurement, so the saved peak RAM and build cores do not exist."
        );
    }

    #[test]
    fn a_build_outgrowing_its_prediction_reserves_its_observed_peak() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            crate::WorkerProfile {
                ram_total_mb: 128_000,
                ..Default::default()
            },
        );
        pool.assign_job("w1", "young", JobKind::Build, 50_000, 0, None);
        pool.assign_job("w1", "runaway", JobKind::Build, 2_000, 0, None);
        assert_eq!(pool.metrics_for("w1").unwrap().ram_reserved_unused_mb, None);

        pool.observe_build_ram("w1", Some(vec![("runaway".into(), 30_000)]));
        pool.observe_build_ram("w1", Some(vec![("runaway".into(), 20_000)]));

        let metrics = pool.metrics_for("w1").unwrap();
        assert_eq!(metrics.ram_reserved_mb, 80_000);
        assert_eq!(metrics.ram_reserved_unused_mb, Some(50_000));
        assert_eq!(
            pool.observed_build_ram("w1"),
            HashMap::from([("runaway".to_owned(), 30_000)])
        );
    }

    #[test]
    fn the_fleet_reports_observed_build_ram_only_once_every_worker_observes_it() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.register("w2".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            crate::WorkerProfile {
                ram_total_mb: 128_000,
                ..Default::default()
            },
        );
        pool.update_capabilities(
            "w2",
            crate::WorkerProfile {
                ram_total_mb: 128_000,
                ..Default::default()
            },
        );
        pool.assign_job("w1", "a", JobKind::Build, 0, 0, None);
        pool.assign_job("w2", "b", JobKind::Build, 0, 0, None);
        pool.assign_job("w2", "not-started", JobKind::Build, 0, 0, None);

        pool.observe_build_ram("w1", Some(vec![("a".into(), 4_000)]));
        assert_eq!(pool.fleet_observed_build_ram(), None);

        pool.observe_build_ram("w2", Some(vec![("b".into(), 9_000)]));
        let observed: HashMap<String, u64> = pool
            .fleet_observed_build_ram()
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(
            observed,
            HashMap::from([("a".to_owned(), 4_000), ("b".to_owned(), 9_000)])
        );
    }

    #[test]
    fn an_assigned_job_reserves_its_predicted_peak_ram_until_released() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            crate::WorkerProfile {
                ram_total_mb: 128_000,
                ..Default::default()
            },
        );
        pool.update_metrics("w1", 0.0, 118_000, None, None, None);

        pool.assign_job("w1", "clang", JobKind::Build, 54_000, 0, None);
        pool.assign_job("w1", "pinocchio", JobKind::Build, 67_000, 0, None);
        pool.assign_job("w1", "substitution", JobKind::Build, 0, 0, None);
        let view = pool.metrics_for("w1").unwrap();
        assert_eq!(view.ram_reserved_mb, 121_000);
        assert_eq!(view.ram_available_mb(), Some(7_000));

        pool.release_job("w1", "pinocchio");
        let view = pool.metrics_for("w1").unwrap();
        assert_eq!(view.ram_reserved_mb, 54_000);
        assert_eq!(view.ram_available_mb(), Some(74_000));
    }

    #[test]
    fn assign_and_release_track_reserved_millicores() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        let running_build_millicores =
            |pool: &WorkerPool| pool.metrics_for("w1").map(|m| m.running_build_millicores);

        pool.assign_job("w1", "clang", JobKind::Build, 0, 1_500, None);
        pool.assign_job("w1", "hello", JobKind::Build, 0, 300, None);
        pool.assign_job("w1", "eval", JobKind::Flake, 0, 700, None);
        assert_eq!(running_build_millicores(&pool), Some(1_800));

        pool.release_job("w1", "clang");
        assert_eq!(running_build_millicores(&pool), Some(300));

        pool.unregister("w1");
        assert_eq!(running_build_millicores(&pool), None);
    }

    fn pool_with_sixteen_core_worker(max_concurrent_builds: u32) -> WorkerPool {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            WorkerProfile {
                max_concurrent_builds,
                cpu_count: 16,
                ..Default::default()
            },
        );
        pool
    }

    #[test]
    fn jobs_in_prefetch_and_upload_reserve_no_cores() {
        let mut pool = pool_with_sixteen_core_worker(32);
        for build in ["fetching", "uploading", "assigned"] {
            pool.assign_job("w1", build, JobKind::Build, 0, 4_000, None);
        }
        let reserved = |pool: &WorkerPool| {
            pool.metrics_for("w1")
                .map(|m| (m.running_build_millicores, m.assigned_build_job_count))
        };

        pool.enter_stage("w1", "fetching", BuildStage::Prefetch);
        pool.enter_stage("w1", "uploading", BuildStage::Upload);
        assert_eq!(reserved(&pool), Some((4_000, 1)));

        pool.enter_stage("w1", "fetching", BuildStage::Build);
        assert_eq!(reserved(&pool), Some((8_000, 2)));
    }

    #[test]
    fn uploading_build_reserves_only_the_ram_of_its_upload() {
        for (build_ram_mb, reserved_mb) in [(4_096, 150), (100, 100)] {
            let mut pool = pool_with_sixteen_core_worker(32);
            pool.assign_job("w1", "uploading", JobKind::Build, build_ram_mb, 2_000, None);
            pool.enter_stage("w1", "uploading", BuildStage::Build);
            pool.enter_stage("w1", "uploading", BuildStage::Upload);

            let worker = pool.metrics_for("w1").unwrap();
            assert_eq!(
                (worker.running_build_millicores, worker.ram_reserved_mb),
                (0, reserved_mb)
            );
            let without_build = pool.metrics_without_job("w1", "uploading").unwrap();
            assert_eq!(without_build.ram_reserved_mb, 0);
        }
    }

    #[test]
    fn ram_of_a_build_that_uploads_is_counted_only_as_free_ram() {
        for reports_build_ram in [true, false] {
            let mut pool = pool_with_sixteen_core_worker(32);
            let (usable_mb, build_mb) = (60_000, 32_000);
            pool.update_capabilities(
                "w1",
                WorkerProfile {
                    cpu_count: 16,
                    ram_total_mb: 64_000,
                    ..Default::default()
                },
            );
            pool.assign_job("w1", "large", JobKind::Build, build_mb, 2_000, None);
            pool.enter_stage("w1", "large", BuildStage::Build);
            let samples = reports_build_ram.then(|| vec![("large".to_owned(), build_mb)]);
            pool.observe_build_ram("w1", samples);
            pool.update_metrics("w1", 0.0, usable_mb - build_mb, None, None, None);
            let usable = |pool: &WorkerPool| pool.metrics_for("w1").unwrap().ram_without_jobs_mb;
            assert_eq!(usable(&pool), Some(usable_mb));

            pool.enter_stage("w1", "large", BuildStage::Upload);
            pool.observe_build_ram("w1", reports_build_ram.then(Vec::new));
            pool.update_metrics("w1", 0.0, usable_mb, None, None, None);

            assert_eq!(usable(&pool), Some(usable_mb));
            let without_build = pool.metrics_without_job("w1", "large").unwrap();
            assert_eq!(without_build.ram_free_mb, Some(usable_mb));
            let unused = pool.metrics_for("w1").unwrap().ram_reserved_unused_mb;
            assert_eq!(unused, reports_build_ram.then_some(0));
        }
    }

    #[test]
    fn uploading_job_holds_slot_and_reserves_cores_and_ram() {
        let mut pool = pool_with_sixteen_core_worker(32);
        pool.set_job_limit("w1", &JobKind::Build, 128);
        let slots = pool.remaining_capacity("w1", &JobKind::Build);
        let cores = pool.free_build_slots("w1", 1_000);

        let own_slot = || BuildSlotUse::WorkerBuildLimit;
        pool.assign_job_waiting_for_inputs("w1", "a", own_slot(), 2048, 4000);

        let worker = pool.workers.get("w1").unwrap().shared();
        assert_eq!(worker.jobs_waiting_for_input(), 1);
        assert_eq!(
            (worker.ram_reserved_mb(), worker.cpu_reserved_millicores()),
            (2048, 4000)
        );
        assert_eq!(pool.remaining_capacity("w1", &JobKind::Build), slots - 1);
        assert_eq!(pool.free_build_slots("w1", 1_000), cores - 4);
        let without_a = pool.metrics_without_job("w1", "a").unwrap();
        assert_eq!(
            (
                without_a.running_build_millicores,
                without_a.ram_reserved_mb,
                without_a.assigned_build_job_count
            ),
            (0, 0, 0)
        );
        let now = Instant::now();
        assert_eq!(pool.running_build_phase_timelines("w1", now).len(), 1);
        assert!(
            pool.running_build_phase_timelines_except_job("w1", now, Some("a"))
                .is_empty()
        );

        assert!(pool.start_waiting_job("w1", "a", own_slot(), 3072, 6000, None));
        assert!(!pool.start_waiting_job("w1", "a", own_slot(), 3072, 6000, None));
        let worker = pool.workers.get("w1").unwrap().shared();
        assert_eq!(
            (worker.ram_reserved_mb(), worker.cpu_reserved_millicores()),
            (3072, 6000)
        );
        assert_eq!(worker.jobs_waiting_for_input(), 0);
    }

    #[test]
    fn a_failed_early_build_frees_its_slot_and_resources_but_stays_assigned() {
        let mut pool = pool_with_sixteen_core_worker(32);
        pool.set_job_limit("w1", &JobKind::Build, 1);
        let cores = pool.free_build_slots("w1", 1_000);
        pool.assign_job_waiting_for_inputs("w1", "early", BuildSlotUse::SentBeforeInputs, 0, 0);
        assert!(pool.start_waiting_job(
            "w1",
            "early",
            BuildSlotUse::WorkerBuildLimit,
            2048,
            4000,
            None
        ));
        assert_eq!(pool.remaining_capacity("w1", &JobKind::Build), 0);

        assert!(pool.release_job_resources("w1", "early"));

        assert_eq!(pool.remaining_capacity("w1", &JobKind::Build), 1);
        assert_eq!(pool.free_build_slots("w1", 1_000), cores);
        let jobs = pool.assigned_jobs("w1").unwrap();
        assert_eq!(
            (jobs.ram_reserved_mb(), jobs.cpu_reserved_millicores()),
            (0, 0)
        );
        assert!(jobs.get("early").is_some());
        assert!(!pool.release_job_resources("w1", "unknown"));
    }

    #[test]
    fn a_build_in_the_slot_of_an_uploading_job_takes_that_slot_over_at_its_end() {
        let mut pool = pool_with_sixteen_core_worker(32);
        pool.set_job_limit("w1", &JobKind::Build, 1);
        let soon = Instant::now() + Duration::from_secs(60);
        pool.assign_job("w1", "input", JobKind::Build, 2048, 4000, Some(soon));
        let cores = pool.free_build_slots("w1", 1_000);

        pool.assign_job_waiting_for_inputs("w1", "next", BuildSlotUse::SentBeforeInputs, 0, 0);
        assert_eq!(pool.free_build_slots("w1", 1_000), cores);
        let now = Instant::now();
        assert_eq!(pool.running_build_phase_timelines("w1", now).len(), 1);
        assert_eq!(pool.expected_slot_releases("w1").len(), 1);

        pool.enter_stage("w1", "input", BuildStage::Upload);
        let shared_slot = BuildSlotUse::UploadResultSlot("input".to_owned());
        assert!(pool.start_waiting_job("w1", "next", shared_slot, 1024, 6000, None));
        let jobs = pool.assigned_jobs("w1").unwrap();
        assert!(jobs.slot_taken_by_other("input"));
        assert_eq!(jobs.count_of_kind(&JobKind::Build), 1);
        assert_eq!(jobs.cpu_reserved_millicores(), 6000);
        assert_eq!(jobs.ram_reserved_mb(), 1024 + 150);
        assert!(jobs.next_build_to_finish(now).is_none());
        assert!(pool.expected_slot_releases("w1").is_empty());

        pool.release_job("w1", "input");
        let jobs = pool.assigned_jobs("w1").unwrap();
        assert_eq!(jobs.count_of_kind(&JobKind::Build), 1);
        assert_eq!(
            jobs.get("next").unwrap().slot,
            BuildSlotUse::WorkerBuildLimit
        );
        assert_eq!(pool.remaining_capacity("w1", &JobKind::Build), 0);

        pool.release_job("w1", "next");
        assert_eq!(pool.remaining_capacity("w1", &JobKind::Build), 1);
    }

    #[test]
    fn a_128_slot_worker_with_cores_for_two_builds_has_two_free_build_slots() {
        let mut pool = pool_with_sixteen_core_worker(128);
        pool.set_job_limit("w1", &JobKind::Build, 128);
        for (build, millicores) in [("clang", 8_000), ("llvm", 6_000)] {
            pool.assign_job("w1", build, JobKind::Build, 0, millicores, None);
            pool.enter_stage("w1", build, BuildStage::Build);
        }

        assert_eq!(pool.free_build_slots("w1", 1_000), 2);
    }

    #[test]
    fn an_uploading_build_that_finishes_soon_frees_no_cores_of_the_running_builds() {
        let mut pool = pool_with_sixteen_core_worker(32);
        pool.set_job_limit("w1", &JobKind::Build, 128);
        let now = Instant::now();
        pool.assign_job("w1", "clang", JobKind::Build, 0, 4_000, None);
        pool.assign_job("w1", "uploading", JobKind::Build, 0, 6_000, Some(now));
        pool.enter_stage("w1", "uploading", BuildStage::Upload);

        let freeing: Vec<_> = pool
            .workers_freeing_slot_within(Duration::from_secs(30), now)
            .collect();
        assert_eq!(freeing[0].metrics.assigned_build_job_count, 1);
        assert_eq!(freeing[0].metrics.running_build_millicores, 4_000);
    }

    #[test]
    fn free_build_slots_without_metrics_leave_the_count_to_the_job_limit() {
        let mut pool = pool_with_build_worker(128);
        pool.assign_job("w1", "clang", JobKind::Build, 0, 8_000, None);

        assert_eq!(pool.free_build_slots("w1", 1_000), u32::MAX);
    }

    #[test]
    fn free_build_slots_let_a_build_larger_than_the_worker_start_alone() {
        let mut pool = pool_with_sixteen_core_worker(128);
        pool.assign_job("w1", "fetching", JobKind::Build, 0, 16_000, None);
        pool.enter_stage("w1", "fetching", BuildStage::Prefetch);

        assert_eq!(pool.free_build_slots("w1", 32_000), 1);

        pool.enter_stage("w1", "fetching", BuildStage::Build);
        assert_eq!(pool.free_build_slots("w1", 32_000), 0);
    }

    #[test]
    fn a_substitution_holds_a_build_slot_but_is_no_parallel_build() {
        let mut pool = pool_with_build_worker(4);
        pool.set_job_limit("w1", &JobKind::Build, 128);
        let now = Instant::now();

        pool.assign_job("w1", "clang", JobKind::Build, 0, 1_500, None);
        pool.assign_non_build_job("w1", "substitution", 0, Some(now));

        assert_eq!(pool.remaining_capacity("w1", &JobKind::Build), 2);
        assert_eq!(
            pool.metrics_for("w1").map(|m| m.assigned_build_job_count),
            Some(1)
        );
        assert_eq!(
            pool.workers_freeing_slot_within(Duration::from_secs(30), now)
                .count(),
            0
        );
    }

    #[test]
    fn test_all_workers_info() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.register("w2".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            WorkerProfile {
                architectures: vec!["x86_64-linux".into()],
                max_concurrent_builds: 2,
                ..Default::default()
            },
        );
        pool.assign_job("w1", "j1", JobKind::Build, 0, 0, None);
        pool.mark_draining("w2");

        let mut workers = pool.all_workers();
        workers.sort_by(|a, b| a.id.cmp(&b.id));

        assert_eq!(workers[0].id, "w1");
        assert_eq!(workers[0].assigned_job_count, 1);
        assert!(!workers[0].draining);

        assert_eq!(workers[1].id, "w2");
        assert_eq!(workers[1].assigned_job_count, 0);
        assert!(workers[1].draining);
    }

    #[test]
    fn test_all_worker_info_entries_expose_project_access_for_each_worker() {
        let mut pool = WorkerPool::new();
        let project_a = ProjectId::now_v7();
        let project_b = ProjectId::now_v7();

        pool.register(
            "w1".into(),
            caps(),
            ProjectAccess::OnlyListedProjects(HashSet::from([project_a])),
            port().0,
        );
        pool.register("w2".into(), caps(), ProjectAccess::AllProjects, port().0);

        let mut workers = pool.all_workers();
        workers.sort_by(|a, b| a.id.cmp(&b.id));

        assert!(workers[0].project_access.contains(&project_a));
        assert!(!workers[0].project_access.contains(&project_b));
        assert_eq!(workers[1].project_access, ProjectAccess::AllProjects);

        let shown = serde_json::to_value(
            workers
                .iter()
                .map(gradient_api_types::WorkerInfo::from)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert_eq!(shown[0]["authorized_peers"], serde_json::json!([project_a]));
        assert_eq!(shown[1]["authorized_peers"], serde_json::Value::Null);
    }

    #[test]
    fn test_request_reauth_notifies_connected_worker() {
        let mut pool = WorkerPool::new();
        let (session, mut signals) = port();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, session);

        pool.request_reauth("w1");

        assert_eq!(signals.try_recv(), Ok(SessionSignal::Reauth));
    }

    #[test]
    fn a_reauth_of_a_proxy_reaches_its_added_workers_and_no_other_worker() {
        let mut pool = WorkerPool::new();
        let mut signals: Vec<_> = [
            ("proxy", None),
            ("added", Some("proxy")),
            ("added-elsewhere", Some("other-proxy")),
        ]
        .map(|(id, proxy)| {
            let (session, signals) = port();
            pool.register(id.into(), caps(), ProjectAccess::AllProjects, session);
            pool.set_worker_session_facts(id, proxy.map(Into::into), id == "proxy");
            signals
        })
        .into();

        pool.request_reauth("proxy");

        assert_eq!(signals[0].try_recv(), Ok(SessionSignal::Reauth));
        assert_eq!(signals[1].try_recv(), Ok(SessionSignal::Reauth));
        assert!(signals[2].try_recv().is_err());
    }

    #[test]
    fn send_abort_reaches_the_session_and_reports_unknown_workers() {
        let mut pool = WorkerPool::new();
        let (session, mut signals) = port();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, session);

        assert!(pool.send_abort("w1", "j1".into(), "why".into()));
        assert!(!pool.send_abort("nope", "j1".into(), "why".into()));
        assert_eq!(
            signals.try_recv(),
            Ok(SessionSignal::Abort {
                job_id: "j1".into(),
                reason: "why".into()
            })
        );
    }

    #[test]
    fn unregister_closes_the_evicted_session() {
        let mut pool = WorkerPool::new();
        let (session, mut signals) = port();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, session);

        pool.unregister("w1");

        assert_eq!(
            signals.try_recv(),
            Ok(SessionSignal::Close {
                reason: "unregistered by the scheduler".into()
            }),
            "an evicted worker must be told, or it keeps a session the pool no longer knows about"
        );
    }

    #[test]
    fn unregister_of_an_unknown_worker_signals_nothing() {
        let mut pool = WorkerPool::new();
        assert!(pool.unregister("nope").is_empty());
    }

    #[test]
    fn stale_worker_ids_flags_only_silent_workers() {
        let mut pool = WorkerPool::new();
        let handle = pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);

        let now_ms = 1_000_000_000_000i64;
        let timeout_ms = 30_000i64;

        handle.store(now_ms, Ordering::Relaxed);
        assert!(pool.stale_worker_ids(now_ms, timeout_ms).is_empty());

        handle.store(now_ms - timeout_ms, Ordering::Relaxed);
        assert!(pool.stale_worker_ids(now_ms, timeout_ms).is_empty());

        handle.store(now_ms - timeout_ms - 1, Ordering::Relaxed);
        assert_eq!(
            pool.stale_worker_ids(now_ms, timeout_ms),
            vec!["w1".to_string()]
        );

        pool.register("w2".into(), caps(), ProjectAccess::AllProjects, port().0);
        let real_now = gradient_types::now().and_utc().timestamp_millis();
        assert!(
            !pool
                .stale_worker_ids(real_now, timeout_ms)
                .contains(&"w2".to_string())
        );
    }

    #[test]
    fn reregistering_a_worker_keeps_the_liveness_handle_its_reader_holds() {
        let mut pool = WorkerPool::new();
        let first = pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        let second = pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        assert!(
            Arc::ptr_eq(&first, &second),
            "a re-registration must hand back the Arc the prior reader still stamps"
        );

        let now_ms = 1_000_000_000_000i64;
        let timeout_ms = 30_000i64;

        first.store(now_ms - timeout_ms - 1, Ordering::Relaxed);
        assert_eq!(
            pool.stale_worker_ids(now_ms, timeout_ms),
            vec!["w1".to_string()],
            "the pool reads the value stamped through the first handle"
        );

        first.store(now_ms, Ordering::Relaxed);
        assert!(
            pool.stale_worker_ids(now_ms, timeout_ms).is_empty(),
            "a stamp through the first handle keeps the worker live"
        );

        let other = pool.register("w2".into(), caps(), ProjectAccess::AllProjects, port().0);
        assert!(
            !Arc::ptr_eq(&first, &other),
            "a different worker gets its own handle"
        );
    }

    #[test]
    fn a_held_device_is_not_free_before_the_worker_reports_it() {
        use gradient_wire::types::{DeviceClass, DeviceRequest, ExecInventory};
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_exec_inventory(
            "w1",
            Some(ExecInventory {
                devices: vec![DeviceClass {
                    name: "gpu:h100".into(),
                    total: 8,
                    free: 8,
                }],
                ..Default::default()
            }),
        );
        let free = |pool: &WorkerPool| {
            pool.worker_caps("w1")
                .and_then(|caps| caps.exec)
                .map(|exec| exec.devices[0].free)
        };
        pool.hold_exec(
            "w1",
            "exec:1",
            vec![DeviceRequest {
                name: "gpu:h100".into(),
                count: 8,
            }],
            GuestSize::default(),
        );
        assert_eq!(free(&pool), Some(0));
        pool.assign_job("w1", "exec:1", JobKind::Exec, 0, 0, None);
        assert_eq!(free(&pool), Some(0), "the assignment keeps the hold");
        pool.release_job("w1", "exec:1");
        assert_eq!(free(&pool), Some(8));
    }

    #[test]
    fn held_guest_sizes_lower_the_free_budget() {
        use crate::worker_caps::DeviceCount;
        use gradient_wire::types::{
            ExecAllow, ExecInventory, ExecRequirement, GuestCapacity, ResourceAmount,
        };
        let plenty = ResourceAmount {
            total: 1_000_000,
            free: 1_000_000,
        };
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_exec_inventory(
            "w1",
            Some(ExecInventory {
                allow: ExecAllow {
                    nodes: 1,
                    ..ExecAllow::default()
                },
                guest_capacity: GuestCapacity {
                    cpus: plenty,
                    memory_mb: ResourceAmount {
                        total: 1000,
                        free: 1000,
                    },
                    disk_mb: plenty,
                },
                ..Default::default()
            }),
        );
        for job in ["exec:1", "exec:2"] {
            pool.hold_exec("w1", job, Vec::new(), GuestSize::default_request());
            pool.assign_job("w1", job, JobKind::Exec, 500, 0, None);
        }
        let mut worker = pool.worker_caps("w1").unwrap();
        let inventory = worker.exec.clone().unwrap();
        assert_eq!(inventory.guest_capacity.memory_mb.free, 0);
        worker.capabilities.exec = true;
        worker.architectures = vec!["x86_64-linux".into()];
        let third = ExecRequirement {
            architecture: "x86_64-linux".into(),
            guest: GuestSize::default_request(),
            ..ExecRequirement::default()
        };
        assert!(!worker.fits_exec(&third, DeviceCount::Free, ProjectId::nil()));
        assert!(worker.fits_exec(&third, DeviceCount::Total, ProjectId::nil()));
    }

    #[test]
    fn a_listed_worker_shows_only_exec_labels_and_devices() {
        use gradient_wire::types::{ExecAllow, ExecDefaults};
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_exec_inventory(
            "w1",
            Some(ExecInventory {
                labels: vec!["w1".into()],
                devices: vec![DeviceClass {
                    name: "kvm".into(),
                    total: 1,
                    free: 1,
                }],
                mounts: vec!["datasets".into()],
                secrets: vec!["hf-token".into()],
                allow: ExecAllow {
                    custom_images: true,
                    ..ExecAllow::default()
                },
                defaults: ExecDefaults {
                    network: true,
                    ..ExecDefaults::default()
                },
                warm_guests: 2,
                ..ExecInventory::default()
            }),
        );

        let listed =
            serde_json::to_value(gradient_api_types::WorkerInfo::from(&pool.all_workers()[0]))
                .expect("serializes");

        assert_eq!(
            listed["exec"],
            serde_json::json!({
                "labels": ["w1"],
                "devices": [{ "name": "kvm", "total": 1, "free": 1 }],
            })
        );
    }

    #[test]
    fn update_running_build_usage_releases_passed_ram_peak_only_after_observation() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            WorkerProfile {
                architectures: vec!["x86_64-linux".into()],
                max_concurrent_builds: 8,
                cpu_count: 64,
                ram_total_mb: 128_000,
                ..WorkerProfile::default()
            },
        );
        let t0 = Instant::now();
        pool.assign_job("w1", "job-1", JobKind::Build, 40_000, 16_000, None);
        pool.set_job_predicted_resource_usage(
            "w1",
            "job-1",
            vec![
                ResourceUsageSegment {
                    duration_ms: 60_000,
                    avg_millicores: 8_000,
                    peak_ram_mb: 40_000,
                },
                ResourceUsageSegment {
                    duration_ms: 60_000,
                    avg_millicores: 2_000,
                    peak_ram_mb: 12_000,
                },
            ],
        );

        let after_peak_phase = t0 + Duration::from_secs(70);
        pool.update_running_build_usage(
            "w1",
            Some(vec![BuildUsageSample {
                job_id: "job-1".into(),
                current_ram_mb: 10_000,
                peak_ram_mb: 10_000,
                recent_cpu_millicores: 2_000,
            }]),
            after_peak_phase,
        );
        assert_eq!(pool.metrics_for("w1").unwrap().ram_reserved_mb, 40_000);

        pool.update_running_build_usage(
            "w1",
            Some(vec![BuildUsageSample {
                job_id: "job-1".into(),
                current_ram_mb: 10_000,
                peak_ram_mb: 38_000,
                recent_cpu_millicores: 2_000,
            }]),
            after_peak_phase,
        );
        assert_eq!(pool.metrics_for("w1").unwrap().ram_reserved_mb, 12_000);
    }

    #[test]
    fn free_build_slots_uses_phase_cpu_during_low_cpu_phase() {
        let mut pool = WorkerPool::new();
        pool.register("w1".into(), caps(), ProjectAccess::AllProjects, port().0);
        pool.update_capabilities(
            "w1",
            WorkerProfile {
                architectures: vec!["x86_64-linux".into()],
                max_concurrent_builds: 32,
                cpu_count: 64,
                ram_total_mb: 128_000,
                ..WorkerProfile::default()
            },
        );
        pool.assign_job("w1", "job-1", JobKind::Build, 8_000, 64_000, None);
        assert_eq!(pool.free_build_slots("w1", 2_000), 0);

        pool.set_job_predicted_resource_usage(
            "w1",
            "job-1",
            vec![
                ResourceUsageSegment {
                    duration_ms: 600_000,
                    avg_millicores: 2_000,
                    peak_ram_mb: 8_000,
                },
                ResourceUsageSegment {
                    duration_ms: 60_000,
                    avg_millicores: 64_000,
                    peak_ram_mb: 8_000,
                },
            ],
        );
        assert_eq!(pool.free_build_slots("w1", 2_000), 31);
    }
}
