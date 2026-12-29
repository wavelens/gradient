/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_pool::WorkerInfo;
use gradient_wire::types::VmKind;

use crate::Scheduler;
use crate::actor::SchedulerMsg;

impl Scheduler {
    pub async fn set_vm_kinds(&self, proxy_worker_id: &str, kinds: Vec<VmKind>) -> Result<()> {
        self.workers
            .update(proxy_worker_id, |r| r.vm_kinds.clone_from(&kinds));
        let proxy_worker_id = proxy_worker_id.to_owned();
        self.call(|reply| SchedulerMsg::SetVmKinds {
            proxy_worker_id,
            kinds,
            reply,
        })
        .await?;
        self.build_kick.kick();
        Ok(())
    }
}

pub(crate) fn runnable_workers(sessions: &[WorkerInfo]) -> Vec<WorkerInfo> {
    let (proxies, workers): (Vec<_>, Vec<_>) =
        sessions.iter().partition(|session| session.manages_workers);
    let vm_kinds = proxies
        .into_iter()
        .filter(|proxy| !proxy.draining)
        .flat_map(|proxy| {
            proxy
                .vm_kinds
                .iter()
                .map(|kind| worker_info_for_vm_kind(proxy, kind))
        });
    workers.into_iter().cloned().chain(vm_kinds).collect()
}

fn worker_info_for_vm_kind(proxy: &WorkerInfo, kind: &VmKind) -> WorkerInfo {
    WorkerInfo {
        id: proxy.id.clone(),
        capabilities: kind.capabilities.clone(),
        architectures: kind.architectures.clone(),
        system_features: kind.system_features.clone(),
        max_concurrent_builds: kind.slots,
        assigned_job_count: 0,
        assigned_build_count: 0,
        draining: false,
        project_access: proxy.project_access.clone(),
        cpu_usage_pct: None,
        ram_free_mb: None,
        ram_without_jobs_mb: None,
        ram_without_jobs_mb_with_only_builds: None,
        disk_space: None,
        ram_total_mb: kind.ram_mb,
        disk_speed_mbps: None,
        upload_speed_mbps: None,
        download_speed_mbps: None,
        zone: None,
        exec: kind.exec.clone(),
        protocol_version: proxy.protocol_version,
        proxy_worker_id: Some(proxy.id.clone()),
        manages_workers: false,
        vm_kinds: Vec::new(),
    }
}
