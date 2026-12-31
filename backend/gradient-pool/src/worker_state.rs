/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::{Duration, Instant};

pub const OLD_WORKER_REQUEST_JOB_TIMEOUT: Duration = Duration::from_secs(25);

use chrono::NaiveDateTime;
use gradient_wire::types::{
    BuildStage, DeviceClass, DeviceRequest, ExecInventory, GradientCapabilities, GuestCapacity,
    GuestSize, JobKind, JobTotals, ResourceUsageSegment, VmKind, WorkerDiskSpace,
};
use gradient_wire::worker_store_path_bloom_filter::WorkerStorePathBloomFilter;

use crate::estimate::BuildResourceTimeline;

use crate::worker_caps::{effective_free, effective_free_amount};

use crate::project_access::ProjectAccess;
use crate::resetting_drv_bloom_filter::ResettingDrvBloomFilter;
use crate::score::FirstAssignmentDurations;
use crate::session_port::SessionPort;
use crate::worker_jobs::JobsWithTotals;

const UPLOAD_RESERVED_RAM_MB: u64 = 150;

mod private {
    pub trait Sealed {}
    impl Sealed for super::Active {}
    impl Sealed for super::Draining {}
}

pub trait WorkerMarker: private::Sealed + std::fmt::Debug + 'static {}

#[derive(Debug)]
pub struct Active;

#[derive(Debug)]
pub struct Draining;

impl WorkerMarker for Active {}
impl WorkerMarker for Draining {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum BuildSlotUse {
    #[default]
    WorkerBuildLimit,
    UploadResultSlot(String),
    SentBeforeInputs,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AssignedJob {
    pub kind: JobKind,
    pub runs_build: bool,
    pub stage: Option<BuildStage>,
    pub reserved_ram_mb: u64,
    pub initial_reserved_ram_mb: u64,
    pub reserved_cpu_millicores: u32,
    pub expected_end: Option<Instant>,
    pub build_started_at: Option<Instant>,
    pub usage_phases: Vec<ResourceUsageSegment>,
    pub observed_ram_mb: u64,
    pub observed_current_ram_mb: Option<u64>,
    pub observed_cpu_millicores: Option<u32>,
    pub devices: Vec<DeviceRequest>,
    pub guest: GuestSize,
    pub waiting_for_input: bool,
    pub slot: BuildSlotUse,
    pub split_member: bool,
    pub assigned_at: NaiveDateTime,
    pub expected_work: JobTotals,
}

impl AssignedJob {
    pub fn live_cpu_millicores(&self) -> u32 {
        if stage_reserves_cpu_cores(self) {
            self.reserved_cpu_millicores
        } else {
            0
        }
    }

    fn is_uploading(&self) -> bool {
        self.stage == Some(BuildStage::Upload)
    }

    pub fn live_ram_mb(&self) -> u64 {
        if self.is_uploading() {
            0
        } else if !self.usage_phases.is_empty() {
            self.observed_current_ram_mb.unwrap_or(self.observed_ram_mb)
        } else {
            self.observed_ram_mb
        }
    }

    pub fn current_reserved_ram_mb(&self) -> u64 {
        if self.is_uploading() {
            self.reserved_ram_mb.min(UPLOAD_RESERVED_RAM_MB)
        } else {
            self.reserved_ram_mb.max(self.live_ram_mb())
        }
    }

    pub fn unused_reserved_ram_mb(&self) -> u64 {
        if self.is_uploading() {
            0
        } else {
            self.reserved_ram_mb.saturating_sub(self.live_ram_mb())
        }
    }

    pub fn phase_timeline(&self, job_key: &str, now: Instant) -> BuildResourceTimeline {
        let elapsed_ms = self.build_started_at.map_or(0, |started| {
            u64::try_from(now.saturating_duration_since(started).as_millis()).unwrap_or(u64::MAX)
        });
        let remaining_ms = self.expected_end.map(|end| {
            u64::try_from(end.saturating_duration_since(now).as_millis()).unwrap_or(u64::MAX)
        });
        BuildResourceTimeline {
            job_key: job_key.to_owned(),
            elapsed_ms,
            remaining_ms,
            usage_phases: self.usage_phases.clone(),
            flat_cpu_millicores: self.reserved_cpu_millicores,
            flat_ram_mb: self.initial_reserved_ram_mb.max(self.reserved_ram_mb),
            observed_peak_ram_mb: self.observed_ram_mb,
            observed_current_ram_mb: self.observed_current_ram_mb,
            observed_cpu_millicores: self.observed_cpu_millicores,
        }
    }
}

pub fn stage_reserves_cpu_cores(job: &AssignedJob) -> bool {
    match job.stage {
        _ if job.slot == BuildSlotUse::SentBeforeInputs => false,
        None | Some(BuildStage::Build) => true,
        Some(BuildStage::Prefetch | BuildStage::Upload) => false,
    }
}

fn lower_by_held(capacity: &mut GuestCapacity, held: &GuestSize) {
    capacity.cpus.free = effective_free_amount(&capacity.cpus, u64::from(held.cpus));
    capacity.memory_mb.free = effective_free_amount(&capacity.memory_mb, held.memory_mb);
    capacity.disk_mb.free = effective_free_amount(&capacity.disk_mb, held.disk_mb);
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkerProfile {
    pub architectures: Vec<String>,
    pub system_features: Vec<String>,
    pub max_concurrent_builds: u32,
    pub cpu_count: u32,
    pub ram_total_mb: u64,
    pub cpu_core_score: u32,
    pub zone: Option<String>,
    pub endpoint: Option<String>,
    pub build_cores: Option<u32>,
    pub exec: Option<ExecInventory>,
}

#[derive(Debug, Clone, Copy)]
pub struct IdleWorkerState {
    pub idle_since: Instant,
    pub first_job_at: Option<Instant>,
}

impl IdleWorkerState {
    fn idle_from_now() -> Self {
        Self {
            idle_since: Instant::now(),
            first_job_at: None,
        }
    }

    fn first_assignment_durations(&self, now: Instant) -> FirstAssignmentDurations {
        let first_job_at = self.first_job_at.unwrap_or(now);
        FirstAssignmentDurations {
            idle_before_first: first_job_at.saturating_duration_since(self.idle_since),
            first_assignment_age: now.saturating_duration_since(first_job_at),
        }
    }
}

pub struct WorkerShared {
    pub idle_state: Option<IdleWorkerState>,
    pub capabilities: GradientCapabilities,
    pub architectures: Vec<String>,
    pub system_features: Vec<String>,
    pub max_concurrent_builds: u32,
    pub cpu_count: u32,
    pub ram_total_mb: u64,
    pub cpu_core_score: u32,
    pub zone: Option<String>,
    pub endpoint: Option<String>,
    pub build_cores: Option<u32>,
    pub exec: Option<ExecInventory>,
    pub cpu_usage_pct: Option<f32>,
    pub assigned_cpu_build_jobs_at_report: u32,
    pub ram_free_mb: Option<u64>,
    pub ram_without_jobs_mb: Option<u64>,
    pub ram_without_jobs_mb_with_only_builds: Option<u64>,
    pub disk_space: Option<WorkerDiskSpace>,
    pub disk_speed_mbps: Option<f32>,
    pub upload_speed_mbps: Option<f32>,
    pub download_speed_mbps: Option<f32>,
    pub assigned_jobs: JobsWithTotals,
    pub job_kind_limits: HashMap<JobKind, u32>,
    pub job_kind_requested_at: HashMap<JobKind, Instant>,
    pub observes_build_ram: bool,
    pub reclaims_jobs: bool,
    pub protocol_version: u16,
    pub proxy_worker_id: Option<String>,
    pub manages_workers: bool,
    pub vm_kinds: Vec<VmKind>,
    pub admin_stop_requested: bool,
    pub project_access: ProjectAccess,
    pub local_store_bloom_filter: Option<WorkerStorePathBloomFilter>,
    pub sent_drv_bloom_filter: Option<ResettingDrvBloomFilter>,
    pub session: Arc<dyn SessionPort>,
    /// The session loop is bumping this lock-free on every inbound frame. The liveness watchdog is
    /// reading it to detect a worker that died without a clean TCP close.
    pub last_seen: Arc<AtomicI64>,
}

impl WorkerShared {
    pub fn first_assignment_durations(&self, now: Instant) -> Option<FirstAssignmentDurations> {
        self.idle_state
            .map(|idle| idle.first_assignment_durations(now))
    }

    pub(crate) fn assign_job(&mut self, job_id: String, job: AssignedJob) {
        if let Some(idle) = &mut self.idle_state {
            idle.first_job_at.get_or_insert_with(Instant::now);
        }
        self.assigned_jobs.insert(job_id, job);
    }

    pub(crate) fn unassign_job(&mut self, job_id: &str) {
        self.assigned_jobs.remove(job_id);
        if self.assigned_jobs.is_empty() {
            let idle = self
                .idle_state
                .get_or_insert_with(IdleWorkerState::idle_from_now);
            idle.first_job_at = None;
        }
    }

    pub fn build_jobs(&self) -> u32 {
        self.count_jobs_of_kind(&JobKind::Build)
    }

    pub fn count_jobs_of_kind(&self, kind: &JobKind) -> u32 {
        self.assigned_jobs.count_of_kind(kind)
    }

    fn has_split_evaluation(&self) -> bool {
        self.assigned_jobs.values().any(|job| job.split_member)
    }

    pub fn assigned_cpu_build_jobs(&self) -> u32 {
        self.assigned_jobs.cpu_build_jobs()
    }

    pub fn scaled_cpu_percent(&self) -> Option<f32> {
        let at_report = self.assigned_cpu_build_jobs_at_report;
        let now = self.assigned_cpu_build_jobs();
        self.cpu_usage_pct.map(|pct| match at_report {
            0 => pct,
            _ => (pct * now as f32 / at_report as f32).min(100.0),
        })
    }

    pub fn next_build_to_finish(&self, now: Instant) -> Option<(Duration, &str, &AssignedJob)> {
        self.assigned_jobs.next_build_to_finish(now)
    }

    pub fn ram_reserved_mb(&self) -> u64 {
        self.assigned_jobs.ram_reserved_mb()
    }

    pub fn cpu_reserved_millicores(&self) -> u32 {
        self.assigned_jobs.cpu_reserved_millicores()
    }

    pub fn ram_reserved_unused_mb(&self) -> Option<u64> {
        self.observes_build_ram
            .then(|| self.assigned_jobs.ram_reserved_unused_mb())
    }

    pub fn assigned_jobs_live_ram_mb(&self) -> u64 {
        self.assigned_jobs
            .iter()
            .map(|(_, job)| {
                if self.observes_build_ram || job.is_uploading() {
                    job.live_ram_mb()
                } else {
                    job.current_reserved_ram_mb()
                }
            })
            .sum()
    }

    pub fn observed_build_ram(&self) -> impl Iterator<Item = (String, u64)> + '_ {
        self.assigned_jobs
            .iter()
            .filter(|(_, job)| job.observed_ram_mb > 0)
            .map(|(job_id, job)| (job_id.clone(), job.observed_ram_mb))
    }

    pub fn jobs_in(&self, stage: BuildStage) -> u32 {
        self.assigned_jobs.in_stage(stage)
    }

    pub fn jobs_waiting_for_input(&self) -> usize {
        self.assigned_jobs.waiting_for_input()
    }

    pub fn profile(&self) -> WorkerProfile {
        WorkerProfile {
            architectures: self.architectures.clone(),
            system_features: self.system_features.clone(),
            max_concurrent_builds: self.max_concurrent_builds,
            cpu_count: self.cpu_count,
            ram_total_mb: self.ram_total_mb,
            cpu_core_score: self.cpu_core_score,
            zone: self.zone.clone(),
            endpoint: self.endpoint.clone(),
            build_cores: self.build_cores,
            exec: self.exec.clone(),
        }
    }

    pub fn exec_inventory(&self) -> Option<ExecInventory> {
        let mut inventory = self.exec.clone()?;
        for class in &mut inventory.devices {
            class.free = effective_free(class, self.held_units(class));
        }
        lower_by_held(&mut inventory.guest_capacity, &self.held_guest());
        Some(inventory)
    }

    fn held_guest(&self) -> GuestSize {
        self.assigned_jobs
            .values()
            .fold(GuestSize::default(), |held, job| GuestSize {
                cpus: held.cpus.saturating_add(job.guest.cpus),
                memory_mb: held.memory_mb.saturating_add(job.guest.memory_mb),
                disk_mb: held.disk_mb.saturating_add(job.guest.disk_mb),
            })
    }

    fn held_units(&self, class: &DeviceClass) -> u32 {
        self.assigned_jobs
            .values()
            .flat_map(|job| &job.devices)
            .filter(|device| device.name == class.name)
            .map(|device| device.count)
            .sum()
    }

    pub fn apply_profile(&mut self, profile: WorkerProfile) {
        self.architectures = profile.architectures;
        self.system_features = profile.system_features;
        self.max_concurrent_builds = profile.max_concurrent_builds;
        self.cpu_count = profile.cpu_count;
        self.ram_total_mb = profile.ram_total_mb;
        self.cpu_core_score = profile.cpu_core_score;
        self.zone = profile.zone.filter(|z| !z.is_empty());
        self.endpoint = profile.endpoint.filter(|e| !e.is_empty());
        self.build_cores = profile.build_cores;
        self.exec = profile.exec;
    }
}

impl std::fmt::Debug for WorkerShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerShared")
            .field("capabilities", &self.capabilities)
            .field("architectures", &self.architectures)
            .field("assigned_jobs", &self.assigned_jobs)
            .field("project_access", &self.project_access)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct TypedWorker<S: WorkerMarker> {
    pub(crate) shared: WorkerShared,
    _state: PhantomData<S>,
}

impl<S: WorkerMarker> std::ops::Deref for TypedWorker<S> {
    type Target = WorkerShared;
    fn deref(&self) -> &WorkerShared {
        &self.shared
    }
}

impl<S: WorkerMarker> std::ops::DerefMut for TypedWorker<S> {
    fn deref_mut(&mut self) -> &mut WorkerShared {
        &mut self.shared
    }
}

impl TypedWorker<Draining> {
    pub fn into_active(self) -> TypedWorker<Active> {
        TypedWorker {
            shared: self.shared,
            _state: PhantomData,
        }
    }
}

impl TypedWorker<Active> {
    pub fn new(
        capabilities: GradientCapabilities,
        project_access: ProjectAccess,
        session: Arc<dyn SessionPort>,
    ) -> Self {
        Self {
            shared: WorkerShared {
                idle_state: Some(IdleWorkerState::idle_from_now()),
                capabilities,
                architectures: vec![],
                system_features: vec![],
                max_concurrent_builds: 1,
                cpu_count: 0,
                ram_total_mb: 0,
                cpu_core_score: 0,
                zone: None,
                endpoint: None,
                build_cores: None,
                exec: None,
                cpu_usage_pct: None,
                assigned_cpu_build_jobs_at_report: 0,
                ram_free_mb: None,
                ram_without_jobs_mb: None,
                ram_without_jobs_mb_with_only_builds: None,
                disk_space: None,
                disk_speed_mbps: None,
                upload_speed_mbps: None,
                download_speed_mbps: None,
                assigned_jobs: JobsWithTotals::default(),
                job_kind_limits: HashMap::new(),
                job_kind_requested_at: HashMap::new(),
                observes_build_ram: false,
                reclaims_jobs: false,
                protocol_version: 0,
                proxy_worker_id: None,
                manages_workers: false,
                vm_kinds: Vec::new(),
                admin_stop_requested: false,
                project_access,
                local_store_bloom_filter: None,
                sent_drv_bloom_filter: None,
                session,
                last_seen: Arc::new(AtomicI64::new(
                    gradient_types::now().and_utc().timestamp_millis(),
                )),
            },
            _state: PhantomData,
        }
    }

    pub fn remaining_capacity(&self, kind: &JobKind) -> u32 {
        self.remaining_capacity_at(kind, Instant::now())
    }

    pub fn remaining_capacity_at(&self, kind: &JobKind, now: Instant) -> u32 {
        if self.manages_workers || *kind == JobKind::Flake && self.has_split_evaluation() {
            return 0;
        }
        if let Some(&limit) = self.job_kind_limits.get(kind) {
            return match kind {
                JobKind::Build => limit
                    .min(self.max_concurrent_builds)
                    .saturating_sub(self.build_jobs()),
                JobKind::Flake => limit.saturating_sub(self.count_jobs_of_kind(kind)),
                JobKind::Exec if self.exec.is_none() => 0,
                JobKind::Exec => limit.saturating_sub(self.count_jobs_of_kind(kind)),
            };
        }
        let Some(&requested_at) = self.job_kind_requested_at.get(kind) else {
            return 0;
        };
        if now.saturating_duration_since(requested_at) > OLD_WORKER_REQUEST_JOB_TIMEOUT {
            return 0;
        }
        match kind {
            JobKind::Build => u32::from(self.build_jobs() < self.max_concurrent_builds),
            JobKind::Flake => 1,
            JobKind::Exec => u32::from(self.exec.is_some()),
        }
    }

    pub fn into_draining(mut self) -> TypedWorker<Draining> {
        self.shared.job_kind_requested_at.clear();
        TypedWorker {
            shared: self.shared,
            _state: PhantomData,
        }
    }
}
