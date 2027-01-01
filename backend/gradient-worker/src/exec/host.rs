/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use gradient_vm::{
    DeviceInventory, GuestAddresses, GuestBudget, GuestPool, GuestUnits, SysfsProbe, plan_reattach,
    read_states,
};
use gradient_wire::types::ExecInventory;
use tokio_util::sync::CancellationToken;
use tracing::info;

use super::inventory::{advertised, advertised_exec_inventory};
use super::job::WORK_DISK_IMAGE;
use super::reattach::{ResumedJob, resumable};
use super::run_agent_job::HostExecUnits;
use super::sops::WorkerSecrets;
use crate::config::{ExecArgs, HostResources, SystemArgs, WorkerConfig, budget_share};

const BYTES_PER_MB: u64 = 1024 * 1024;

pub struct VmHostResources {
    pub pool: Arc<GuestPool>,
    pub devices: DeviceInventory,
    pub addresses: GuestAddresses,
}

pub enum ExecJobLocation {
    CloudHypervisor(VmHostResources),
    WorkerHost(HostExecUnits),
}

pub struct ExecHost {
    pub location: ExecJobLocation,
    pub config: ExecArgs,
    pub worker_id: String,
    pub zone: Option<String>,
    pub secrets: Arc<WorkerSecrets>,
    worker_stop: CancellationToken,
}

impl ExecHost {
    pub async fn start(
        config: &WorkerConfig,
        worker_id: String,
        worker_stop: CancellationToken,
    ) -> Result<(Arc<ExecHost>, Vec<ResumedJob>)> {
        let host = Self::new(config, worker_id, worker_stop).await?;
        let resumed = match &host.location {
            ExecJobLocation::WorkerHost(units) => {
                units.stop_leftover_agent_units().await;
                Vec::new()
            }
            ExecJobLocation::CloudHypervisor(vm) if host.config.stop_guests_with_worker => {
                vm.pool.stop_every_unit().await;
                Vec::new()
            }
            ExecJobLocation::CloudHypervisor(vm) => reattach(vm).await?,
        };
        if let Some(vm) = host.vm_resources() {
            vm.pool.refill();
        }
        Ok((host, resumed))
    }

    async fn new(
        config: &WorkerConfig,
        worker_id: String,
        worker_stop: CancellationToken,
    ) -> Result<Arc<ExecHost>> {
        let secrets = WorkerSecrets::open(
            &config.exec.sops_files,
            config.exec.sops_key_file.as_deref(),
        )?;
        let location = match config.exec.run_without_vm {
            true => ExecJobLocation::WorkerHost(HostExecUnits::connect(&config.base_dir).await?),
            false => ExecJobLocation::CloudHypervisor(VmHostResources::new(config).await?),
        };
        Ok(Arc::new(ExecHost {
            location,
            config: config.exec.clone(),
            worker_id,
            zone: config.zone.clone().filter(|zone| !zone.is_empty()),
            secrets,
            worker_stop,
        }))
    }

    pub fn vm_resources(&self) -> Option<&VmHostResources> {
        match &self.location {
            ExecJobLocation::CloudHypervisor(vm) => Some(vm),
            ExecJobLocation::WorkerHost(_) => None,
        }
    }

    pub fn max_concurrent_jobs(&self) -> u32 {
        match self.location {
            ExecJobLocation::CloudHypervisor(_) => u32::MAX,
            ExecJobLocation::WorkerHost(_) => 1,
        }
    }

    pub fn exec_jobs_survive_stop(&self) -> bool {
        self.vm_resources().is_some() && !self.config.stop_guests_with_worker
    }

    pub fn inventory(&self) -> ExecInventory {
        let secrets = self.secrets.project_access_by_secret_name();
        match &self.location {
            ExecJobLocation::CloudHypervisor(vm) => advertised(
                &vm.devices,
                &self.config,
                &self.worker_id,
                vm.pool.warm_guests(),
                secrets,
                vm.pool.capacity(),
            ),
            ExecJobLocation::WorkerHost(_) => {
                advertised_exec_inventory(&self.config, &self.worker_id, secrets)
            }
        }
    }

    pub fn start_session(&self) {
        if let Some(vm) = self.vm_resources() {
            vm.pool.want_warm_guests(Vec::new());
            vm.pool.reopen();
        }
    }

    pub async fn stop_resumed(&self, resumed: Vec<ResumedJob>) {
        let Some(vm) = self.vm_resources() else {
            return;
        };
        for job in resumed {
            tracing::warn!(job_id = %job.stored.job_id, "no server URL to report a resumed exec job to, stopping its guest");
            job.guest.guest.teardown(vm.pool.units()).await;
        }
    }

    pub async fn stop_with_worker(&self) {
        match &self.location {
            ExecJobLocation::WorkerHost(units) => units.stop_leftover_agent_units().await,
            ExecJobLocation::CloudHypervisor(vm) if self.config.stop_guests_with_worker => {
                vm.pool.stop_all_units().await;
            }
            ExecJobLocation::CloudHypervisor(vm) => vm.pool.stop_boots().await,
        }
    }

    pub fn worker_stop_keeping_guests(&self) -> CancellationToken {
        match self.exec_jobs_survive_stop() {
            true => self.worker_stop.clone(),
            false => CancellationToken::new(),
        }
    }
}

impl VmHostResources {
    async fn new(config: &WorkerConfig) -> Result<Self> {
        let (guest_bridge_ipv4_subnet, guest_bridge_ipv6_subnet) =
            config.exec.parse_guest_subnets()?;
        let vm = config.exec.vm_config(config.guests_dir());
        let units = GuestUnits::connect().await?;
        let devices = DeviceInventory::from_config(&vm.devices, &SysfsProbe);
        let addresses = GuestAddresses::new(
            guest_bridge_ipv4_subnet,
            guest_bridge_ipv6_subnet,
            &config.exec.nameservers,
        );
        let guests_dir = config.guests_dir();
        let total = config
            .exec
            .guest_budget(&host_resources(&guests_dir, &config.system)?);
        let budget = match config.exec.guest_disk_mb {
            Some(_) => GuestBudget::new(total),
            None => GuestBudget::with_remeasured_total(total, move || disk_budget_mb(&guests_dir)),
        };
        let total = budget.total();
        info!(
            cpus = total.cpus,
            memory_mb = total.memory_mb,
            disk_mb = total.disk_mb,
            "guest budget"
        );
        Ok(Self {
            pool: GuestPool::new(vm, units, budget),
            devices,
            addresses,
        })
    }
}

async fn reattach(vm: &VmHostResources) -> Result<Vec<ResumedJob>> {
    let units = vm.pool.units().list().await?;
    let states = read_states(&vm.pool.config().guests_dir);
    let plan = plan_reattach(&units, states);
    let busy = gradient_vm::reattach::apply(plan, &vm.pool, &vm.devices, &vm.addresses).await;
    Ok(resumable(busy, vm.pool.units()).await)
}

fn disk_budget_mb(guests_dir: &Path) -> Option<u64> {
    let measured = gradient_storage::disk_space_of_dir(guests_dir)
        .map(|space| space.free_bytes)
        .and_then(|free| Ok(free + total_allocated_work_bytes(guests_dir)?));
    match measured {
        Ok(bytes) => Some(budget_share(bytes / BYTES_PER_MB)),
        Err(e) => {
            tracing::warn!(error = %e, "Can't measure the free disk space for guests. Use the last known amount.");
            None
        }
    }
}

fn total_allocated_work_bytes(guests_dir: &Path) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt as _;
    let mut bytes = 0;
    for entry in std::fs::read_dir(guests_dir)? {
        match std::fs::symlink_metadata(entry?.path().join(WORK_DISK_IMAGE)) {
            Ok(image) => bytes += image.blocks() * 512,
            Err(e) if is_path_missing_error(&e) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(bytes)
}

fn is_path_missing_error(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

fn host_resources(guests_dir: &Path, system: &SystemArgs) -> Result<HostResources> {
    std::fs::create_dir_all(guests_dir)
        .with_context(|| format!("create {}", guests_dir.display()))?;
    let free_bytes = gradient_storage::disk_space_of_dir(guests_dir)?.free_bytes;
    let host = crate::metrics::host_static();
    Ok(HostResources {
        cpus: host.cpu_count,
        memory_mb: system.ram_to_report(host.ram_total_mb),
        guests_dir_free_mb: free_bytes / BYTES_PER_MB,
    })
}
