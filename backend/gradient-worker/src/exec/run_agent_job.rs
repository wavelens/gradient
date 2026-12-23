/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use gradient_vm::{GUEST_BOOT_TIMEOUT, PluggedDevices, SystemdUnitControl, wait_ready_host};
use tokio::time::Instant;
use tracing::{info, warn};
use uuid::Uuid;

use super::agent_client::AgentClient;
use super::channels::GuestChannelMux;
use super::checkout::{WorkSource, checkout_work};
use super::exec_messages::ExecInbox;
use super::guest_console_oom_kill_reporter::OutOfMemoryDetection;
use super::guest_report_counts::GuestReportCounts;
use super::job::{
    ExecRun, GuestJob, finish, flake_dir_of, named_secrets_to_hide_in_exec_job_console_output,
    program_store_path, unless_aborted_or_timed_out,
};
use super::job_channels::JobChannels;
use super::keep_vm::KeepVmRunning;
use super::stop_at_phase::StopAtPhaseRequest;
use super::uploads::{GuestUploads, guest_upload_staging_bytes_from_requested_disk_mb};
use crate::executor::failure::{BuildError, run_job_catching_panic};
use crate::executor::watchdog::Watchdog;
use crate::proto::credentials::JobCredentials;

const HOST_AGENT_SOURCES_DIR_NAME: &str = "host-agent-sources";
const HOST_AGENT_OUTPUT_DIR_NAME: &str = "host-agent-outputs";
const EXEC_JOB_UNIT_GLOB: &str = "gradient-host-agent@*";

pub struct HostExecUnits {
    control: SystemdUnitControl,
    worker_base_dir: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ExecJobAttempt {
    agent_instance_id: String,
    source_dir: PathBuf,
    outputs_dir: PathBuf,
}

impl HostExecUnits {
    pub async fn connect(worker_base_dir: &Path) -> Result<Self> {
        Ok(Self {
            control: SystemdUnitControl::connect().await?,
            worker_base_dir: worker_base_dir.to_owned(),
        })
    }

    pub fn new_attempt(&self) -> ExecJobAttempt {
        ExecJobAttempt::new(&self.worker_base_dir, Uuid::now_v7())
    }

    pub async fn stop_leftover_agent_units(&self) {
        match self.control.list(EXEC_JOB_UNIT_GLOB).await {
            Ok(units) => {
                for (unit, _) in units {
                    self.stop_unit(&unit).await;
                }
            }
            Err(e) => {
                warn!(error = %format!("{e:#}"), "Failed to list the systemd units of exec jobs left over from an earlier worker run");
            }
        }
        for dir in [HOST_AGENT_SOURCES_DIR_NAME, HOST_AGENT_OUTPUT_DIR_NAME] {
            remove_entries(&self.worker_base_dir.join(dir)).await;
        }
    }

    async fn stop_attempt(&self, attempt: &ExecJobAttempt) {
        self.stop_unit(&attempt.systemd_service_unit_name()).await;
        remove_attempt_dirs(attempt).await;
    }

    async fn stop_unit(&self, unit: &str) {
        if let Err(e) = self.control.stop(unit).await {
            warn!(unit, error = %format!("{e:#}"), "Failed to stop the systemd unit for the exec job");
        }
    }
}

impl ExecJobAttempt {
    fn new(worker_base_dir: &Path, instance: Uuid) -> Self {
        let agent_instance_id = instance.simple().to_string();
        Self {
            source_dir: worker_base_dir
                .join(HOST_AGENT_SOURCES_DIR_NAME)
                .join(&agent_instance_id),
            outputs_dir: worker_base_dir
                .join(HOST_AGENT_OUTPUT_DIR_NAME)
                .join(&agent_instance_id),
            agent_instance_id,
        }
    }

    pub fn systemd_service_unit_name(&self) -> String {
        format!("gradient-host-agent@{}.service", self.agent_instance_id)
    }

    pub fn agent_socket_path(&self) -> PathBuf {
        PathBuf::from(format!(
            "/run/gradient-host-agent/{}.sock",
            self.agent_instance_id
        ))
    }
}

fn memory_events_path(cgroup: &str) -> PathBuf {
    Path::new("/sys/fs/cgroup")
        .join(cgroup.trim_start_matches('/'))
        .join("memory.events")
}

impl ExecRun<'_> {
    pub(super) async fn run_job_on_agent_unit(
        &mut self,
        units: &HostExecUnits,
        credentials: &JobCredentials,
        inbox: ExecInbox,
    ) -> Result<()> {
        let attempt = units.new_attempt();
        let outcome =
            run_job_catching_panic(self.run_on_attempt(units, &attempt, credentials, inbox)).await;
        units.stop_attempt(&attempt).await;
        outcome
    }

    async fn run_on_attempt(
        &mut self,
        units: &HostExecUnits,
        attempt: &ExecJobAttempt,
        credentials: &JobCredentials,
        inbox: ExecInbox,
    ) -> Result<()> {
        let program = program_store_path(&self.job.program)?.to_owned();
        let _program_root = self.realise_image(Path::new(&program)).await?;
        let (abort, latest_start) = (self.abort.clone(), self.latest_start);
        let started = self.start_agent_unit(units, attempt, credentials);
        let (mut agent, memory_events) =
            unless_aborted_or_timed_out(&abort, latest_start, started).await?;
        let mut mux = GuestChannelMux::new(false, Vec::new(), agent.version());
        mux.mask_console(&named_secrets_to_hide_in_exec_job_console_output(
            &self.secrets,
            self.token.expose(),
        ));
        let mut job = GuestJob {
            watchdog: Watchdog::new(
                Instant::now(),
                self.job.timeout_secs.map(Duration::from_secs),
                self.job.max_silent_secs.map(Duration::from_secs),
            ),
            abort,
            leave_running: self.host.worker_stop_keeping_guests(),
            channels: JobChannels::new(inbox.channels, inbox.channel_read_totals_watch, mux, None),
            uploads: GuestUploads::new(
                attempt.outputs_dir.clone(),
                guest_upload_staging_bytes_from_requested_disk_mb(
                    self.job.requirement.guest.disk_mb,
                ),
            ),
            keep_vm_running: KeepVmRunning::new(inbox.keep_vm_running, false, None),
            stop_at_phase_end: StopAtPhaseRequest::new(inbox.stop_at_phase_end),
            out_of_memory: OutOfMemoryDetection::OomKillInMemoryEvents(memory_events),
            report_counts: GuestReportCounts::default(),
        };
        finish(&mut agent, &mut *self.updater, &mut job).await
    }

    async fn start_agent_unit(
        &mut self,
        units: &HostExecUnits,
        attempt: &ExecJobAttempt,
        credentials: &JobCredentials,
    ) -> Result<(AgentClient, PathBuf)> {
        let flake_dir = flake_dir_of(&self.job.context.repository)?;
        tokio::fs::create_dir_all(&attempt.source_dir)
            .await
            .with_context(|| format!("create {}", attempt.source_dir.display()))
            .map_err(BuildError::transient)?;
        let source = WorkSource::of(&self.job.context)?;
        self.job.context.commit = checkout_work(
            &attempt.source_dir,
            source,
            &self.nix,
            credentials,
            self.updater,
        )
        .await?;
        let unit = attempt.systemd_service_unit_name();
        units
            .control
            .start(&unit)
            .await
            .map_err(BuildError::transient)?;
        let cgroup = units
            .control
            .cgroup_path(&unit)
            .await
            .map_err(BuildError::transient)?;
        let ready = wait_ready_host(&attempt.agent_socket_path(), GUEST_BOOT_TIMEOUT)
            .await
            .map_err(BuildError::guest_boot)?;
        let mut agent = AgentClient::from(ready);
        info!(
            unit,
            agent_version = agent.agent_version(),
            "agent on the worker host ready for the job"
        );
        let mut run_job = self.run_job(&PluggedDevices::default(), &[], None, flake_dir);
        run_job.work_disk = false;
        agent.attach(0).await.map_err(BuildError::transient)?;
        agent.run(run_job).await.map_err(BuildError::transient)?;
        Ok((agent, memory_events_path(&cgroup)))
    }
}

async fn remove_attempt_dirs(attempt: &ExecJobAttempt) {
    for dir in [&attempt.source_dir, &attempt.outputs_dir] {
        remove_dir(dir).await;
    }
}

async fn remove_entries(dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        remove_dir(&entry.path()).await;
    }
}

async fn remove_dir(dir: &Path) {
    match tokio::fs::remove_dir_all(dir).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            warn!(dir = %dir.display(), error = %e, "Failed to delete the directory for the exec job");
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_attempt_gets_its_own_unit_socket_and_directories() {
        let instance = Uuid::parse_str("0f8e2c1a-6b3d-4e5f-9a7b-8c9d0e1f2a3b").unwrap();
        let attempt = ExecJobAttempt::new(Path::new("/var/lib/gradient-worker"), instance);
        assert_eq!(
            (
                attempt.systemd_service_unit_name(),
                attempt.agent_socket_path(),
                attempt.source_dir,
                attempt.outputs_dir,
            ),
            (
                "gradient-host-agent@0f8e2c1a6b3d4e5f9a7b8c9d0e1f2a3b.service".to_owned(),
                PathBuf::from("/run/gradient-host-agent/0f8e2c1a6b3d4e5f9a7b8c9d0e1f2a3b.sock"),
                PathBuf::from(
                    "/var/lib/gradient-worker/host-agent-sources/0f8e2c1a6b3d4e5f9a7b8c9d0e1f2a3b"
                ),
                PathBuf::from(
                    "/var/lib/gradient-worker/host-agent-outputs/0f8e2c1a6b3d4e5f9a7b8c9d0e1f2a3b"
                ),
            )
        );
    }

    #[test]
    fn memory_events_live_in_the_cgroup_systemd_reports_for_the_unit() {
        assert_eq!(
            memory_events_path(
                "/system.slice/system-gradient\\x2dhost\\x2dagent.slice/gradient-host-agent@0f8e2c1a6b3d4e5f9a7b8c9d0e1f2a3b.service"
            ),
            PathBuf::from(
                "/sys/fs/cgroup/system.slice/system-gradient\\x2dhost\\x2dagent.slice/gradient-host-agent@0f8e2c1a6b3d4e5f9a7b8c9d0e1f2a3b.service/memory.events"
            )
        );
    }
}
