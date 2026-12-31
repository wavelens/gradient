/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use gradient_types::RepositoryLocation;
use gradient_types::secret::SecretString;
use gradient_util::error_cause_chain_formatting::redact_and_truncate;
use gradient_vm::{
    AddressLease, BudgetHold, DeviceConfig, DeviceHold, DeviceUnit, GUEST_BOOT_TIMEOUT, Guest,
    GuestBootError, GuestStorePassthrough, GuestSupervisorHostConfigurationError, MountConfig,
    NO_GUEST_BUDGET, PlugPlan, PluggedDevices, wait_ready,
};
use gradient_wire::guest::{
    AGENT_KILL_GRACE, AGENT_PATCH_WRITE_TIMEOUT, AGENT_POST_SCRIPT_TIMEOUT, AgentToWorker,
    GUEST_IPV6_NETWORK_CONFIGURATION_SINCE, GUEST_WORK_DISK_SINCE, GuestMount, GuestNetwork,
    GuestSecret, RunJob, WorkerToAgent,
};
use gradient_wire::types::{
    BuildFailureKind, DeviceRequest, ExecJob, ExecMetrics, GuestSize, UploadObject,
};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::agent_client::AgentClient;
use super::channels::GuestChannelMux;
use super::checkout::{WorkSource, checkout_work};
use super::context::{ClusterContext, cluster_context, context_layers};
use super::exec_messages::ExecInbox;
use super::guest_console_oom_kill_reporter::{
    GuestKernelOutOfMemoryKillLogScanner, OutOfMemoryDetection,
};
use super::guest_report_counts::GuestReportCounts;
use super::host::{ExecHost, ExecJobLocation, VmHostResources};
use super::image_files::{ensure_image_files_in_closure, resolve_image_files};
use super::inventory::device_requests;
use super::job_channels::JobChannels;
use super::keep_vm::{KeepVmRunning, marker_file};
use super::sops::WorkerSecrets;
use super::state::StoredJob;
use super::stop_at_phase::StopAtPhaseRequest;
use super::uploads::{
    GuestUploads, OutputUpload, guest_upload_staging_bytes_from_requested_disk_mb,
};
use super::work_disk::{WorkDiskError, build_work_disk};
use crate::executor::failure::{BuildError, JobAborted, run_job_catching_panic};
use crate::executor::watchdog::{Watchdog, Watched};
use crate::executor::{AbortSignal, unless_aborted};
use crate::nix::gcroots::{GcRootHandle, GcRootKeeper};
use crate::nix::store::LocalNixStore;
use crate::proto::credentials::JobCredentials;
use crate::proto::job::{JobUpdater, push_exec_output};
use crate::worker::cluster::ClusterStart;

pub(super) const STORE_DIR: &str = "/nix/store/";
const EXEC_KEY_PREFIX: &str = "exec:";
const STOPPED_PROGRAM_UPLOAD_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const PROGRAM_STOP_TIMEOUT: Duration = AGENT_KILL_GRACE
    .saturating_add(AGENT_POST_SCRIPT_TIMEOUT)
    .saturating_add(AGENT_PATCH_WRITE_TIMEOUT)
    .saturating_add(STOPPED_PROGRAM_UPLOAD_TIMEOUT);
const MAX_START_DELAY: Duration = Duration::from_secs(60 * 60);
const NO_FREE_ADDRESS: &str = "No free guest addresses in `exec.subnet.v4`";
const WORK_STAGING: &str = "work-staging";
pub(super) const WORK_DISK_IMAGE: &str = "work.img";
const SHUTDOWN_ABORT_WAIT: Duration = Duration::from_secs(30);
const GUEST_SHUT_DOWN: &str = "the guest was shut down";
const GUEST_SHUTDOWN_NOTE: &str = "the guest shuts down, the job ends as aborted";
const GUEST_STORE_CONNECTIONS: usize = 4;
const STORE_FAILURE_CONSOLE_BYTES: u64 = 16 * 1024;

#[async_trait]
pub trait ExecReport: Send {
    async fn program_started(&mut self) -> Result<()>;
    async fn program_exited(&mut self, code: i32) -> Result<()>;
    async fn abort_requested(&mut self) -> Result<()>;
    async fn output(&mut self, data: Vec<u8>) -> Result<()>;
    async fn output_dropped(&mut self, bytes: u64) -> Result<()>;
    async fn phase(&mut self, name: String, payload: Vec<u8>, finish_on_abort: bool) -> Result<()>;
    async fn note(&mut self, line: &str) -> Result<()>;
    async fn send_usage_window(&mut self, metrics: ExecMetrics);
    async fn channel_data(&mut self, channel_id: u64, data: Vec<u8>);
    async fn channel_closed(
        &mut self,
        channel_id: u64,
        exit_code: Option<i32>,
        message: Option<String>,
    );
    fn output_upload(&self, path: String, file: PathBuf, size: u64) -> OutputUpload;
}

#[async_trait]
impl ExecReport for JobUpdater {
    fn output_upload(&self, path: String, file: PathBuf, size: u64) -> OutputUpload {
        let uploads = self.uploads.clone();
        let job_id = self.job_id.clone();
        Box::pin(async move {
            let object = UploadObject::ExecOutput {
                job: exec_job_of(&job_id).to_owned(),
                path,
            };
            push_exec_output(&uploads, &job_id, object, &file, size).await
        })
    }

    async fn program_started(&mut self) -> Result<()> {
        self.report_program_started().await
    }

    async fn program_exited(&mut self, code: i32) -> Result<()> {
        self.report_program_exited(code).await
    }

    async fn abort_requested(&mut self) -> Result<()> {
        self.report_abort_requested().await
    }

    async fn output(&mut self, data: Vec<u8>) -> Result<()> {
        self.log.send(&self.writer, data).await;
        Ok(())
    }

    async fn output_dropped(&mut self, bytes: u64) -> Result<()> {
        self.skip_log_bytes(bytes).await;
        self.send_log_note(&format!("{bytes} bytes of output dropped in the guest"))
            .await;
        Ok(())
    }

    async fn phase(&mut self, name: String, payload: Vec<u8>, finish_on_abort: bool) -> Result<()> {
        self.send_job_phase(name, payload, finish_on_abort).await
    }

    async fn note(&mut self, line: &str) -> Result<()> {
        self.send_log_note(line).await;
        Ok(())
    }

    async fn send_usage_window(&mut self, metrics: ExecMetrics) {
        if let Err(e) = self.send_exec_metrics(metrics).await {
            debug!(error = %e, "usage window for exec job dropped");
        }
    }

    async fn channel_data(&mut self, channel_id: u64, data: Vec<u8>) {
        if let Err(e) = self.send_guest_channel_data(channel_id, data).await {
            debug!(channel_id, error = %e, "guest channel output dropped");
        }
    }

    async fn channel_closed(
        &mut self,
        channel_id: u64,
        exit_code: Option<i32>,
        message: Option<String>,
    ) {
        if let Err(e) = self
            .send_guest_channel_closed(channel_id, exit_code, message)
            .await
        {
            debug!(channel_id, error = %e, "guest channel close dropped");
        }
    }
}

#[derive(Debug)]
pub enum Followed {
    Exited(i32),
    Ended(BuildError),
    Stopped(Stop),
    LeftRunning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Silent(Duration),
    Total(Duration),
    Aborted,
}

impl Stop {
    fn log_line(self) -> Option<String> {
        match self {
            Stop::Silent(after) => Some(format!(
                "program produced no output for {}s (maxSilent exceeded)",
                after.as_secs()
            )),
            Stop::Total(after) => Some(format!(
                "program exceeded wall-clock timeout of {}s",
                after.as_secs()
            )),
            Stop::Aborted => None,
        }
    }

    fn into_error(self) -> anyhow::Error {
        match self.log_line() {
            Some(line) => BuildError::timeout(anyhow!(line)).into(),
            None => JobAborted("exec job aborted by server".to_owned()).into(),
        }
    }
}

pub struct StoreAccess<'a> {
    pub store: &'a LocalNixStore,
    pub gcroots: &'a GcRootKeeper,
}

#[expect(
    clippy::too_many_arguments,
    reason = "arg-heavy; refactor tracked in #503"
)]
pub async fn execute(
    host: &ExecHost,
    nix: StoreAccess<'_>,
    mut job: ExecJob,
    updater: &mut JobUpdater,
    credentials: &JobCredentials,
    abort: AbortSignal,
    inbox: ExecInbox,
    cluster: Option<ClusterStart>,
) -> Result<()> {
    let cluster_attempt_id = cluster.as_ref().map(|start| start.attempt_id.clone());
    let (cluster, held_address) = cluster_member(cluster, job.context.master_port)?;
    let token = SecretString::new(std::mem::take(&mut job.context.token));
    let project = parse_project_uuid_from_job_context(&job.context.project)?;
    let secrets = job_secrets(
        &job.secrets,
        &project,
        credentials,
        &host.secrets,
        &host.worker_id,
    )?;
    let mut run = ExecRun {
        host,
        job,
        project_uuid: project,
        token,
        secrets,
        updater,
        nix,
        abort,
        cluster,
        cluster_attempt_id,
        latest_start: Instant::now() + MAX_START_DELAY,
    };
    program_store_path(&run.job.program)?;
    let vm = match &host.location {
        ExecJobLocation::WorkerHost(units) => {
            return run.run_job_on_agent_unit(units, credentials, inbox).await;
        }
        ExecJobLocation::CloudHypervisor(vm) => vm,
    };
    let source = guest_source(&run.job, host.config.allow_custom_images)?;
    let devices = run.reserve_devices(vm)?;
    let address = match held_address {
        Some(address) => Some(address),
        None => run.lease_address(vm)?,
    };
    let (mut guest, budget, image_root) = run.take_guest(vm, source, &devices).await?;
    let outcome = run_job_catching_panic(run.run_in_guest(
        &mut guest,
        &devices,
        address.as_ref(),
        credentials,
        inbox,
    ))
    .await;
    vm.pool
        .retire(guest, (devices, image_root, address, budget));
    outcome
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GuestSource {
    Warm,
    Custom(PathBuf),
}

pub(crate) fn guest_source(
    job: &ExecJob,
    allow_custom_images: bool,
) -> Result<GuestSource, BuildError> {
    match &job.image {
        None => Ok(GuestSource::Warm),
        Some(_) if !allow_custom_images => Err(BuildError::guest_boot(anyhow!(
            "custom images are not allowed on this worker"
        ))),
        Some(image) => Ok(GuestSource::Custom(PathBuf::from(image))),
    }
}

pub(crate) fn parse_project_uuid_from_job_context(project: &str) -> Result<Uuid, BuildError> {
    Uuid::parse_str(project).map_err(|error| {
        BuildError::permanent(anyhow!(
            "job project {project:?} is not a project UUID: {error}"
        ))
    })
}

fn find_mount_config_released_to_project_or_error<'a>(
    configured: &'a [MountConfig],
    name: &str,
    project: &Uuid,
) -> Result<&'a MountConfig, BuildError> {
    configured
        .iter()
        .find(|mount| mount.name == name && mount.projects.contains(project))
        .ok_or_else(|| {
            BuildError::permanent(anyhow!("mount {name} is not configured on this worker"))
        })
}

fn check_requested_device_classes_are_configured_and_released_to_project(
    configured: &[DeviceConfig],
    requests: &[DeviceRequest],
    project: &Uuid,
) -> Result<(), BuildError> {
    for class in requests.iter().map(|request| &request.name) {
        let mut entries = configured
            .iter()
            .filter(|device| &device.name == class)
            .peekable();
        let released =
            entries.peek().is_some() && entries.all(|device| device.projects.contains(project));
        if !released {
            return Err(BuildError::permanent(anyhow!(
                "this worker does not offer device {class}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn job_secrets(
    names: &[String],
    project: &Uuid,
    credentials: &JobCredentials,
    worker: &WorkerSecrets,
    worker_id: &str,
) -> Result<Vec<GuestSecret>, BuildError> {
    names
        .iter()
        .map(|name| {
            let value = match (
                credentials.secret_value_by_name(name),
                worker.secret_value_if_released_to_project(name, project),
            ) {
                (Some(value), None) | (None, Some(value)) => value,
                (Some(_), Some(_)) => {
                    return Err(BuildError::permanent(anyhow!(
                        "secret \"{name}\" found in two sources: server, worker sops of {worker_id}"
                    )));
                }
                (None, None) => {
                    return Err(BuildError::permanent(anyhow!(
                        "secret \"{name}\" not available on this worker"
                    )));
                }
            };
            Ok(GuestSecret {
                name: name.clone(),
                value,
            })
        })
        .collect()
}

fn cluster_member(
    start: Option<ClusterStart>,
    master_port: Option<u16>,
) -> Result<(Option<ClusterContext>, Option<AddressLease>), BuildError> {
    let Some(ClusterStart { inbox, address, .. }) = start else {
        return Ok((None, None));
    };
    let context = cluster_context(&inbox.me, &inbox.roster, master_port)
        .map_err(|e| BuildError::permanent(anyhow!(e)))?;
    Ok((Some(context), Some(address)))
}

fn classify_mount_and_device_plug_error(error: anyhow::Error) -> BuildError {
    match error
        .chain()
        .any(|cause| cause.is::<GuestSupervisorHostConfigurationError>())
    {
        true => BuildError::permanent(error),
        false => BuildError::transient(error),
    }
}

fn guest_boot_failure(error: GuestBootError) -> BuildError {
    match error.0 == NO_GUEST_BUDGET {
        true => BuildError::transient(error),
        false => BuildError::guest_boot(error),
    }
}

pub(crate) fn lease_guest_address(vm: &VmHostResources) -> Result<AddressLease, BuildError> {
    vm.addresses
        .lease()
        .ok_or_else(|| BuildError::transient(anyhow!(NO_FREE_ADDRESS)))
}

fn exec_job_of(job_id: &str) -> &str {
    job_id.strip_prefix(EXEC_KEY_PREFIX).unwrap_or(job_id)
}

pub(crate) fn named_secrets_to_hide_in_exec_job_console_output(
    secrets: &[GuestSecret],
    token: &str,
) -> Vec<GuestSecret> {
    let token = (!token.is_empty()).then(|| GuestSecret {
        name: "job-token".to_owned(),
        value: token.as_bytes().to_vec().into(),
    });
    secrets.iter().cloned().chain(token).collect()
}

pub struct GuestJob {
    pub watchdog: Watchdog,
    pub abort: AbortSignal,
    pub leave_running: CancellationToken,
    pub channels: JobChannels,
    pub uploads: GuestUploads,
    pub keep_vm_running: KeepVmRunning,
    pub stop_at_phase_end: StopAtPhaseRequest,
    pub out_of_memory: OutOfMemoryDetection,
    pub report_counts: GuestReportCounts,
}

pub async fn finish<R: ExecReport>(
    agent: &mut AgentClient,
    reporter: &mut R,
    job: &mut GuestJob,
) -> Result<()> {
    let followed = follow(agent, reporter, job).await;
    let followed =
        change_lost_guest_agent_error_to_out_of_memory_failure_when_console_shows_oom_kills(
            followed,
            &mut job.out_of_memory,
            reporter,
        )
        .await;
    let (exit_code, outcome) = match followed {
        Followed::Exited(code) if code != 0 && job.stop_at_phase_end.requested() => {
            (Some(code), Err(Stop::Aborted.into_error()))
        }
        Followed::Exited(code) => (Some(code), exit_result(code).map_err(anyhow::Error::from)),
        Followed::Ended(e) => (None, Err(e.into())),
        Followed::Stopped(stop) => (
            stop_program(stop, agent, reporter, job).await,
            Err(stop.into_error()),
        ),
        Followed::LeftRunning => leave_in_guest().await,
    };
    job.channels.end(exit_code, agent, reporter).await;
    outcome
}

async fn leave_in_guest<T>() -> T {
    info!("the worker stops and leaves the exec job running in its guest");
    std::future::pending().await
}

async fn stop_program<R: ExecReport>(
    stop: Stop,
    agent: &mut AgentClient,
    reporter: &mut R,
    job: &mut GuestJob,
) -> Option<i32> {
    if let Some(line) = stop.log_line()
        && let Err(e) = reporter.note(&line).await
    {
        warn!(error = %e, "could not log the timeout");
    }
    if let Err(e) = agent.kill().await {
        warn!(error = %e, "could not ask the guest agent to stop the program");
        return None;
    }
    match stop {
        Stop::Aborted => None,
        _ => wait_for_exit_after_stop(agent, reporter, job).await,
    }
}

async fn wait_for_exit_after_stop<R: ExecReport>(
    agent: &mut AgentClient,
    reporter: &mut R,
    job: &mut GuestJob,
) -> Option<i32> {
    job.watchdog = Watchdog::new(Instant::now(), Some(PROGRAM_STOP_TIMEOUT), None);
    job.keep_vm_running = KeepVmRunning::new(watch::channel(false).1, false, None);
    match follow(agent, reporter, job).await {
        Followed::Exited(code) => Some(code),
        Followed::LeftRunning => leave_in_guest().await,
        Followed::Stopped(Stop::Aborted) => None,
        Followed::Stopped(_) => {
            warn!(
                "the program did not exit within {}s of the kill",
                PROGRAM_STOP_TIMEOUT.as_secs()
            );
            None
        }
        Followed::Ended(e) => {
            warn!(error = %e, "lost the guest agent after the kill");
            None
        }
    }
}

pub async fn follow<R: ExecReport>(
    agent: &mut AgentClient,
    reporter: &mut R,
    job: &mut GuestJob,
) -> Followed {
    let GuestJob {
        watchdog,
        abort,
        leave_running,
        channels,
        uploads,
        keep_vm_running,
        stop_at_phase_end,
        out_of_memory,
        report_counts,
    } = job;
    let mut exited = None;
    loop {
        if let Some(code) = exited
            && !keep_vm_running.requested()
        {
            tokio::select! {
                () = abort.aborted() => return Followed::Stopped(Stop::Aborted),
                () = answer_open_uploads(agent, uploads) => return Followed::Exited(code),
            }
        }
        watchdog
            .update_vm_pinned_and_restart_max_silent_timer_on_unpin(keep_vm_running.requested());
        let watched = match watchdog.try_next(abort) {
            _ if leave_running.is_cancelled() => return Followed::LeftRunning,
            Some(stopped) => stopped,
            None => tokio::select! {
                biased;
                () = leave_running.cancelled() => return Followed::LeftRunning,
                () = keep_vm_running.changed() => continue,
                () = stop_at_phase_end.arrived() => {
                    if let Err(e) = StopAtPhaseRequest::forward(agent).await {
                        warn!(error = %e, "could not ask the guest agent to stop after the phase");
                    }
                    continue;
                }
                event = channels.next_event() => {
                    channels.handle(event, agent, reporter).await;
                    continue;
                }
                Some((upload_id, error)) = uploads.next_settled() => {
                    answer_upload(agent, upload_id, error).await;
                    continue;
                }
                watched = async { watchdog.next(&mut agent.messages(), abort).await } => watched,
            },
        };
        let message = match watched {
            Watched::Item(Ok(message)) => message,
            lost @ (Watched::End | Watched::Item(Err(_))) => {
                return exited.map_or_else(|| agent_lost(lost), Followed::Exited);
            }
            Watched::Silent(after) => return Followed::Stopped(Stop::Silent(after)),
            Watched::TotalExceeded(after) if exited.is_some() => {
                return held_past_timeout(reporter, after).await;
            }
            Watched::TotalExceeded(after) => return Followed::Stopped(Stop::Total(after)),
            Watched::Aborted if leave_running.is_cancelled() => return Followed::LeftRunning,
            Watched::Aborted => return Followed::Stopped(Stop::Aborted),
        };
        let Some(message) = take_side_message(message, agent, reporter, channels, uploads).await
        else {
            continue;
        };
        if message == AgentToWorker::GuestShutdown {
            return match exited {
                Some(code) => Followed::Exited(code),
                None => end_on_guest_shutdown(reporter, abort).await,
            };
        }
        if matches!(
            message,
            AgentToWorker::Output { .. } | AgentToWorker::OutputDropped { .. }
        ) {
            watchdog.saw_output();
        }
        match forward(message, reporter, report_counts).await {
            Ok(None) => {}
            Ok(Some(Followed::Exited(code))) => {
                tokio::select! {
                    () = abort.aborted() => return Followed::Stopped(Stop::Aborted),
                    () = answer_open_uploads(agent, uploads) => {}
                }
                exited = Some(code);
                if code != 0 {
                    out_of_memory.check_and_report(reporter).await;
                }
                report_program_exit(reporter, code).await;
                if keep_vm_running.requested() {
                    info!(code, "the program exited, the guest keeps running");
                }
            }
            Ok(Some(end)) => return end,
            Err(e) => return Followed::Ended(BuildError::transient(e)),
        }
    }
}

async fn change_lost_guest_agent_error_to_out_of_memory_failure_when_console_shows_oom_kills<
    R: ExecReport,
>(
    followed: Followed,
    out_of_memory: &mut OutOfMemoryDetection,
    reporter: &mut R,
) -> Followed {
    let Followed::Ended(error) = followed else {
        return followed;
    };
    if error.kind != BuildFailureKind::Transient || !out_of_memory.check_and_report(reporter).await
    {
        return Followed::Ended(error);
    }
    Followed::Ended(BuildError::permanent(anyhow!(
        out_of_memory.job_out_of_memory_message()
    )))
}

fn agent_lost(watched: Watched<Result<AgentToWorker>>) -> Followed {
    let error = match watched {
        Watched::Item(Err(e)) => e.context("lost the guest agent"),
        _ => anyhow!("the guest agent closed the connection before the program exited"),
    };
    Followed::Ended(BuildError::transient(error))
}

async fn report_program_exit<R: ExecReport>(reporter: &mut R, code: i32) {
    if let Err(e) = reporter.program_exited(code).await {
        warn!(error = %e, "Failed to report program exit");
    }
}

async fn held_past_timeout<R: ExecReport>(reporter: &mut R, after: Duration) -> Followed {
    let line = Stop::Total(after).log_line().unwrap_or_default();
    if let Err(e) = reporter.note(&line).await {
        warn!(error = %e, "could not log the timeout");
    }
    Followed::Ended(BuildError::timeout(anyhow!(line)))
}

async fn end_on_guest_shutdown<R: ExecReport>(
    reporter: &mut R,
    abort: &mut AbortSignal,
) -> Followed {
    if let Err(e) = reporter.note(GUEST_SHUTDOWN_NOTE).await {
        warn!(error = %e, "could not log the guest shutdown");
    }
    if let Err(e) = reporter.abort_requested().await {
        warn!(error = %e, "could not ask the server to abort the job");
        return guest_shut_down();
    }
    match tokio::time::timeout(SHUTDOWN_ABORT_WAIT, abort.aborted()).await {
        Ok(()) => Followed::Stopped(Stop::Aborted),
        Err(_) => guest_shut_down(),
    }
}

fn guest_shut_down() -> Followed {
    Followed::Ended(BuildError::permanent(anyhow!(GUEST_SHUT_DOWN)))
}

async fn take_side_message<R: ExecReport>(
    message: AgentToWorker,
    agent: &mut AgentClient,
    reporter: &mut R,
    channels: &mut JobChannels,
    uploads: &mut GuestUploads,
) -> Option<AgentToWorker> {
    match message {
        AgentToWorker::ChannelData { channel_id, data } => {
            channels.agent_data(channel_id, data, agent, reporter).await;
        }
        AgentToWorker::CloseChannel {
            channel_id,
            exit_code,
            message,
        } => {
            channels
                .agent_closed(channel_id, exit_code, message, agent, reporter)
                .await;
        }
        AgentToWorker::JobSecrets { secrets, token } => {
            let secrets = named_secrets_to_hide_in_exec_job_console_output(&secrets, &token);
            channels.open_console_once(&secrets, agent, reporter).await;
        }
        AgentToWorker::UploadStart {
            upload_id,
            path,
            size,
        } => {
            if let Err(e) = uploads.start(upload_id, path, size).await {
                debug!(upload_id, error = %e, "guest upload not staged");
            }
        }
        AgentToWorker::UploadChunk { upload_id, data } => {
            if let Err(e) = uploads.chunk(upload_id, &data).await {
                debug!(upload_id, error = %e, "guest upload chunk refused");
            }
        }
        AgentToWorker::UploadEnd { upload_id } => {
            uploads.end(upload_id, |path, file, size| {
                reporter.output_upload(path, file, size)
            });
        }
        message => return Some(message),
    }
    None
}

async fn answer_open_uploads(agent: &mut AgentClient, uploads: &mut GuestUploads) {
    for (upload_id, error) in uploads.drain().await {
        answer_upload(agent, upload_id, error).await;
    }
}

async fn answer_upload(agent: &mut AgentClient, upload_id: u64, error: Option<String>) {
    let settled = WorkerToAgent::UploadSettled { upload_id, error };
    if let Err(e) = agent.send(settled).await {
        warn!(upload_id, error = %e, "could not tell the guest agent an upload settled");
    }
}

pub fn exit_result(code: i32) -> Result<(), BuildError> {
    match code {
        0 => Ok(()),
        code => Err(BuildError::permanent(anyhow!(
            "program exited with code {code}"
        ))),
    }
}

async fn forward<R: ExecReport>(
    message: AgentToWorker,
    reporter: &mut R,
    report_counts: &mut GuestReportCounts,
) -> Result<Option<Followed>> {
    match message {
        AgentToWorker::Ready { agent_version } => {
            debug!(%agent_version, "guest agent sent Ready again");
        }
        AgentToWorker::ProgramStarted => reporter.program_started().await?,
        AgentToWorker::Output { data } => reporter.output(data).await?,
        AgentToWorker::OutputDropped { bytes } => reporter.output_dropped(bytes).await?,
        AgentToWorker::Phase {
            name,
            payload,
            finish_on_abort,
        } => match report_counts.count_phase_message(&name, &payload) {
            Ok(()) => reporter.phase(name, payload, finish_on_abort).await?,
            Err(Some(note)) => reporter.note(&note).await?,
            Err(None) => {}
        },
        AgentToWorker::SetupFailed { message, retryable } => {
            let error = anyhow!(redact_and_truncate(&message));
            return Ok(Some(Followed::Ended(match retryable {
                true => BuildError::guest_boot(error),
                false => BuildError::permanent(error),
            })));
        }
        AgentToWorker::JobLost => {
            return Ok(Some(Followed::Ended(BuildError::transient(anyhow!(
                "the guest agent restarted and lost the job"
            )))));
        }
        AgentToWorker::Exited { code } => return Ok(Some(Followed::Exited(code))),
        AgentToWorker::ChannelData { channel_id, .. }
        | AgentToWorker::CloseChannel { channel_id, .. } => {
            debug!(channel_id, "guest channel frame dropped");
        }
        AgentToWorker::JobSecrets { .. } => debug!("job secrets from the guest agent dropped"),
        AgentToWorker::GuestShutdown => debug!("guest shutdown after the program end dropped"),
        AgentToWorker::ResourceUsageWindow(m) => {
            if report_counts.count_window_if_allowed(&m) {
                reporter.send_usage_window(m).await;
            }
        }
        AgentToWorker::UploadStart { upload_id, .. }
        | AgentToWorker::UploadChunk { upload_id, .. }
        | AgentToWorker::UploadEnd { upload_id } => {
            debug!(upload_id, "guest upload frame dropped");
        }
    }
    Ok(None)
}

pub(super) struct ExecRun<'a> {
    pub(super) host: &'a ExecHost,
    pub(super) job: ExecJob,
    project_uuid: Uuid,
    pub(super) token: SecretString,
    pub(super) secrets: Vec<GuestSecret>,
    pub(super) updater: &'a mut JobUpdater,
    pub(super) nix: StoreAccess<'a>,
    pub(super) abort: AbortSignal,
    pub(super) cluster: Option<ClusterContext>,
    cluster_attempt_id: Option<String>,
    pub(super) latest_start: Instant,
}

impl ExecRun<'_> {
    async fn substitute_program(&mut self, guest: &Guest) -> Result<()> {
        let program = program_store_path(&self.job.program)?.to_owned();
        let passthrough = GuestStorePassthrough::open(guest.dir(), guest.vsock_socket())
            .map_err(BuildError::transient)?;
        let store = LocalNixStore::connect_at(
            &passthrough.socket().to_string_lossy(),
            GUEST_STORE_CONNECTIONS,
        )
        .map_err(BuildError::transient)?;
        let abort = self.abort.clone();
        let fetch = crate::proto::prefetch::ensure_path(&store, &program, self.updater);
        unless_aborted(&abort, fetch).await?.map_err(|e| {
            warn!(
                guest = %guest.id(),
                error = %format!("{e:#}"),
                console = %guest.console_tail(STORE_FAILURE_CONSOLE_BYTES),
                "guest store import failed"
            );
            BuildError::transient(e)
        })?;
        Ok(())
    }

    fn reserve_devices(&self, vm: &VmHostResources) -> Result<DeviceHold> {
        check_requested_device_classes_are_configured_and_released_to_project(
            &self.host.config.devices,
            &self.job.requirement.devices,
            &self.project_uuid,
        )?;
        let requests = device_requests(&self.job.requirement.devices);
        vm.devices
            .reserve(&requests)
            .ok_or_else(|| BuildError::transient(anyhow!("devices no longer free")).into())
    }

    fn lease_address(&self, vm: &VmHostResources) -> Result<Option<AddressLease>, BuildError> {
        if !self.job.requirement.network {
            return Ok(None);
        }
        lease_guest_address(vm).map(Some)
    }

    async fn take_guest(
        &mut self,
        vm: &VmHostResources,
        source: GuestSource,
        devices: &DeviceHold,
    ) -> Result<(Guest, BudgetHold, Option<GcRootHandle>)> {
        let job_id = self.updater.job_id.clone();
        let size = self.job.requirement.guest;
        let has_nested_virtualization = devices
            .units()
            .iter()
            .any(|(_, unit)| *unit == DeviceUnit::Kvm);
        let (booted, image_root) = match source {
            GuestSource::Warm => {
                let warm = vm.pool.take(job_id, size, has_nested_virtualization);
                let taken = async { Ok(warm.await) };
                let warm = unless_aborted_or_timed_out(&self.abort, self.latest_start, taken);
                (warm.await?, None)
            }
            GuestSource::Custom(image) => {
                let root = self.realise_image(&image).await?;
                let files = resolve_image_files(&image).await?;
                ensure_image_files_in_closure(self.nix.store, &image, &files).await?;
                let custom = vm
                    .pool
                    .boot_custom(files, job_id, size, has_nested_virtualization);
                let booted = async { Ok(custom.await) };
                let custom = unless_aborted_or_timed_out(&self.abort, self.latest_start, booted);
                (custom.await?, Some(root))
            }
        };
        let (guest, budget) = booted.map_err(guest_boot_failure)?;
        Ok((guest, budget, image_root))
    }

    pub(super) async fn realise_image(&mut self, image: &Path) -> Result<GcRootHandle> {
        let image = image.to_string_lossy();
        let root = self.nix.gcroots.add(&image).await;
        let abort = self.abort.clone();
        let fetch = crate::proto::prefetch::ensure_path(self.nix.store, &image, self.updater);
        unless_aborted_or_timed_out(&abort, self.latest_start, async {
            fetch.await.map_err(|e| BuildError::transient(e).into())
        })
        .await?;
        Ok(root)
    }

    async fn run_in_guest(
        &mut self,
        guest: &mut Guest,
        devices: &DeviceHold,
        address: Option<&AddressLease>,
        credentials: &JobCredentials,
        inbox: ExecInbox,
    ) -> Result<()> {
        let (abort, latest_start) = (self.abort.clone(), self.latest_start);
        let started = self.start_program(guest, devices, address, credentials);
        let mut agent = unless_aborted_or_timed_out(&abort, latest_start, started).await?;
        let requirement = &self.job.requirement;
        let mut mux =
            GuestChannelMux::new(requirement.ssh, requirement.ports.clone(), agent.version());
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
            channels: JobChannels::new(
                inbox.channels,
                inbox.channel_read_totals_watch,
                mux,
                Some(gradient_vm::guest_supervisor_directory_path(guest.id())),
            ),
            uploads: GuestUploads::new(
                guest.dir().join("outputs"),
                guest_upload_staging_bytes_from_requested_disk_mb(requirement.guest.disk_mb),
            ),
            keep_vm_running: KeepVmRunning::new(
                inbox.keep_vm_running,
                self.job.keep_vm_running,
                Some(marker_file(guest.dir())),
            ),
            stop_at_phase_end: StopAtPhaseRequest::new(inbox.stop_at_phase_end),
            out_of_memory: OutOfMemoryDetection::ScanKernelConsoleLog(
                GuestKernelOutOfMemoryKillLogScanner::new(
                    &gradient_vm::guest_supervisor_directory_path(guest.id()),
                    guest.state().size.memory_mb,
                ),
            ),
            report_counts: GuestReportCounts::default(),
        };
        finish(&mut agent, &mut *self.updater, &mut job).await
    }

    async fn start_program(
        &mut self,
        guest: &mut Guest,
        devices: &DeviceHold,
        address: Option<&AddressLease>,
        credentials: &JobCredentials,
    ) -> Result<AgentClient> {
        guest
            .record_job(&self.stored_job(false))
            .map_err(BuildError::transient)?;
        let flake_dir = flake_dir_of(&self.job.context.repository)?;
        let staging = self.check_out(guest, credentials).await?;
        guest.resume().await.map_err(BuildError::transient)?;
        let ready = wait_ready(&guest.vsock_socket(), GUEST_BOOT_TIMEOUT)
            .await
            .map_err(BuildError::guest_boot)?;
        let mut agent = AgentClient::from(ready);
        info!(
            agent_version = agent.agent_version(),
            "guest agent ready for the job"
        );
        require_guest_work_disk_support(agent.version())?;
        self.substitute_program(guest).await?;
        let work_disk_image_path = guest.dir().join(WORK_DISK_IMAGE);
        fill_work_disk(
            &staging,
            &work_disk_image_path,
            GuestSize::work_disk_size_mb_for_requested_disk_size_mb(
                self.job.requirement.guest.disk_mb,
            ),
        )
        .await?;

        let mounts = self.mounts(guest)?;
        let cid = guest.state().cid;
        let network = address
            .map(|lease| lease.network(cid))
            .transpose()
            .map_err(BuildError::transient)?;
        note_ipv6_network_configuration_not_supported_by_guest_agent_version(
            &mut *self.updater,
            agent.version(),
            network.as_ref(),
        )
        .await;
        let plan = PlugPlan {
            units: devices.units(),
            mounts: mounts.clone(),
            work_disk_image_path,
            network: network.clone(),
        };
        let plugged = guest
            .plug(&plan)
            .await
            .map_err(classify_mount_and_device_plug_error)?;
        let run_job = self.run_job(&plugged, &mounts, network, flake_dir);
        agent.attach(0).await.map_err(BuildError::transient)?;
        agent.run(run_job).await.map_err(BuildError::transient)?;
        guest
            .record_job(&self.stored_job(true))
            .map_err(BuildError::transient)?;
        Ok(agent)
    }

    async fn check_out(
        &mut self,
        guest: &Guest,
        credentials: &JobCredentials,
    ) -> Result<PathBuf, BuildError> {
        let staging = guest.dir().join(WORK_STAGING);
        std::fs::create_dir_all(&staging)
            .with_context(|| format!("create {}", staging.display()))
            .map_err(BuildError::transient)?;
        let source = WorkSource::of(&self.job.context)?;
        self.job.context.commit =
            checkout_work(&staging, source, &self.nix, credentials, self.updater).await?;
        Ok(staging)
    }

    fn mounts(&self, guest: &Guest) -> Result<Vec<(MountConfig, PathBuf)>, BuildError> {
        self.job
            .requirement
            .mounts
            .iter()
            .map(|name| {
                let mount = find_mount_config_released_to_project_or_error(
                    &self.host.config.mounts,
                    name,
                    &self.project_uuid,
                )?;
                Ok((mount.clone(), mount.host_directory_for_guest(guest.id())))
            })
            .collect()
    }

    pub(super) fn run_job(
        &self,
        plugged: &PluggedDevices,
        mounts: &[(MountConfig, PathBuf)],
        network: Option<GuestNetwork>,
        flake_dir: String,
    ) -> RunJob {
        let names: Vec<String> = mounts.iter().map(|(mount, _)| mount.name.clone()).collect();
        let context = context_layers(
            &self.job,
            &self.token,
            &self.host.worker_id,
            self.host.zone.as_deref(),
            plugged,
            &names,
            network.as_ref().map(|network| network.address.as_str()),
            self.cluster.as_ref(),
        );
        RunJob {
            program: self.job.program.clone(),
            args: self.job.args.clone(),
            env: self.job.env.clone(),
            context,
            last_phase_payload: self
                .job
                .context
                .last_phase
                .as_ref()
                .map(|phase| phase.payload.clone())
                .unwrap_or_default(),
            secrets: self.secrets.clone(),
            mounts: guest_mounts(mounts),
            groups: plugged.groups.clone(),
            network,
            relays: plugged.relays.clone(),
            usb_bus_ids: plugged.usb_bus_ids.clone(),
            program_pty: self.job.requirement.ssh,
            flake_dir,
            work_disk: true,
            wait_for_terminal: self.job.wait_for_terminal,
        }
    }

    fn stored_job(&self, sent_to_agent: bool) -> StoredJob {
        StoredJob {
            job_id: self.updater.job_id.clone(),
            assignment_id: self.updater.assignment_id.get(),
            attempt: self.job.attempt,
            timeout_secs: self.job.timeout_secs,
            max_silent_secs: self.job.max_silent_secs,
            started_at_unix: unix_now(),
            sent_to_agent,
            ssh: self.job.requirement.ssh,
            ports: self.job.requirement.ports.clone(),
            disk_mb: self.job.requirement.guest.disk_mb,
            cluster_attempt_id: self.cluster_attempt_id.clone(),
        }
    }
}

async fn note_ipv6_network_configuration_not_supported_by_guest_agent_version<R: ExecReport>(
    reporter: &mut R,
    agent_protocol: u16,
    network: Option<&GuestNetwork>,
) {
    let has_ipv6_configuration =
        network.is_some_and(|network| network.ipv6_configuration.is_some());
    if !has_ipv6_configuration || agent_protocol >= GUEST_IPV6_NETWORK_CONFIGURATION_SINCE {
        return;
    }
    let line = format!(
        "The guest image is too old for IPv6. The protocol of the guest agent in this image is {agent_protocol}. The first protocol with IPv6 support is {GUEST_IPV6_NETWORK_CONFIGURATION_SINCE}. IPv4 is the only option for this job. Rebuild the guest image to provide IPv6 for the job."
    );
    if let Err(e) = reporter.note(&line).await {
        warn!(error = %e, "failed to log that the guest image is too old for IPv6");
    }
}

fn require_guest_work_disk_support(agent_protocol: u16) -> Result<(), BuildError> {
    if agent_protocol >= GUEST_WORK_DISK_SINCE {
        return Ok(());
    }
    Err(BuildError::permanent(anyhow!(
        "The protocol of the guest agent is {agent_protocol}. Exec jobs require at least protocol {GUEST_WORK_DISK_SINCE} for the work disk. Update the guest image."
    )))
}

async fn fill_work_disk(staging: &Path, image: &Path, disk_mb: u64) -> Result<(), BuildError> {
    build_work_disk(staging, image, disk_mb)
        .await
        .map_err(work_disk_failure)?;
    tokio::fs::remove_dir_all(staging)
        .await
        .with_context(|| format!("remove {}", staging.display()))
        .map_err(BuildError::transient)
}

fn work_disk_failure(error: WorkDiskError) -> BuildError {
    match error {
        WorkDiskError::TooSmall { .. } => BuildError::permanent(error),
        WorkDiskError::Start(_) | WorkDiskError::Failed(_) => BuildError::transient(error),
    }
}

fn guest_mounts(mounts: &[(MountConfig, PathBuf)]) -> Vec<GuestMount> {
    mounts
        .iter()
        .map(|(mount, _)| GuestMount {
            tag: mount.name.clone(),
            path: format!("/mnt/{}", mount.name),
            read_only: mount.read_only,
        })
        .collect()
}

pub(super) fn flake_dir_of(repository: &str) -> Result<String, BuildError> {
    let location = RepositoryLocation::check(repository).map_err(BuildError::permanent)?;
    Ok(location.flake_dir.unwrap_or_default().to_owned())
}

pub(super) fn program_store_path(program: &str) -> Result<&str, BuildError> {
    let name = program
        .strip_prefix(STORE_DIR)
        .and_then(|rest| rest.split('/').next())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| BuildError::permanent(anyhow!("program {program} is not in /nix/store")))?;
    Ok(&program[..STORE_DIR.len() + name.len()])
}

pub(super) async fn unless_aborted_or_timed_out<T>(
    abort: &AbortSignal,
    latest_start: Instant,
    start: impl Future<Output = Result<T>>,
) -> Result<T> {
    unless_aborted(abort, tokio::time::timeout_at(latest_start, start))
        .await?
        .unwrap_or_else(|_| {
            Err(BuildError::transient(anyhow!(
                "The job did not start within {} minutes.",
                MAX_START_DELAY.as_secs() / 60
            ))
            .into())
        })
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use gradient_vm::ReadyAgent;
    use gradient_wire::guest::{
        AgentToWorker, GUEST_CHANNELS_AGENT_SINCE, GuestConnection, GuestNetworkIpv6, WorkerToAgent,
    };
    use gradient_wire::host_resource_project_access::WorkerResourceProjectAccess;
    use gradient_wire::messages::{BuildFailureKind, CredentialKind, GuestChannelKind};
    use gradient_wire::types::MAX_PHASE_PAYLOAD;
    use tokio::net::UnixStream;
    use tokio::sync::{mpsc, watch};

    use crate::exec::exec_messages::{GuestChannelCommand, GuestChannelReadBytesByChannelId};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_job_that_does_not_start_ends_at_the_start_limit() {
        let (_abort, signal) = AbortSignal::channel();
        let latest_start = Instant::now() + MAX_START_DELAY;
        let never = std::future::pending::<Result<()>>();
        let error = unless_aborted_or_timed_out(&signal, latest_start, never)
            .await
            .unwrap_err();
        let failure = error.downcast_ref::<BuildError>().unwrap();
        assert_eq!(failure.kind, BuildFailureKind::Transient);
        assert!(failure.to_string().contains("60 minutes"), "{failure}");
    }

    #[derive(Debug, PartialEq)]
    enum Reported {
        Started,
        Exited(i32),
        AbortRequested,
        Output(Vec<u8>),
        Dropped(u64),
        Phase(String),
        Note(String),
        ChannelData(u64, Vec<u8>),
        ChannelClosed(u64, Option<i32>),
        UsageWindow(ExecMetrics),
    }

    type Uploaded = std::sync::Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>;

    #[derive(Default)]
    struct Recorder(Vec<Reported>, Uploaded, Option<watch::Sender<bool>>);

    #[async_trait]
    impl ExecReport for Recorder {
        fn output_upload(&self, path: String, file: PathBuf, _size: u64) -> OutputUpload {
            let uploaded = self.1.clone();
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let bytes = tokio::fs::read(&file).await?;
                uploaded.lock().unwrap().push((path, bytes));
                Ok(())
            })
        }

        async fn program_started(&mut self) -> Result<()> {
            self.0.push(Reported::Started);
            Ok(())
        }

        async fn program_exited(&mut self, code: i32) -> Result<()> {
            self.0.push(Reported::Exited(code));
            Ok(())
        }

        async fn abort_requested(&mut self) -> Result<()> {
            self.0.push(Reported::AbortRequested);
            if let Some(abort) = &self.2 {
                abort.send_replace(true);
            }
            Ok(())
        }

        async fn output(&mut self, data: Vec<u8>) -> Result<()> {
            self.0.push(Reported::Output(data));
            Ok(())
        }

        async fn output_dropped(&mut self, bytes: u64) -> Result<()> {
            self.0.push(Reported::Dropped(bytes));
            Ok(())
        }

        async fn phase(
            &mut self,
            name: String,
            _payload: Vec<u8>,
            _finish_on_abort: bool,
        ) -> Result<()> {
            self.0.push(Reported::Phase(name));
            Ok(())
        }

        async fn note(&mut self, line: &str) -> Result<()> {
            self.0.push(Reported::Note(line.to_owned()));
            Ok(())
        }

        async fn send_usage_window(&mut self, metrics: ExecMetrics) {
            self.0.push(Reported::UsageWindow(metrics));
        }

        async fn channel_data(&mut self, channel_id: u64, data: Vec<u8>) {
            self.0.push(Reported::ChannelData(channel_id, data));
        }

        async fn channel_closed(
            &mut self,
            channel_id: u64,
            exit_code: Option<i32>,
            _message: Option<String>,
        ) {
            self.0.push(Reported::ChannelClosed(channel_id, exit_code));
        }
    }

    fn job_channels(ssh: bool) -> (mpsc::Sender<GuestChannelCommand>, JobChannels) {
        let (commands, inbox) = mpsc::channel(8);
        let mux = GuestChannelMux::new(ssh, Vec::new(), GUEST_CHANNELS_AGENT_SINCE);
        let channel_read_totals_watch = watch::channel(GuestChannelReadBytesByChannelId::new()).1;
        (
            commands,
            JobChannels::new(inbox, channel_read_totals_watch, mux, None),
        )
    }

    fn guest_job(watchdog: Watchdog) -> GuestJob {
        GuestJob {
            watchdog,
            abort: AbortSignal::never(),
            leave_running: CancellationToken::new(),
            channels: job_channels(false).1,
            uploads: GuestUploads::new(PathBuf::new(), 1024),
            keep_vm_running: KeepVmRunning::new(watch::channel(false).1, false, None),
            stop_at_phase_end: StopAtPhaseRequest::never(),
            out_of_memory: OutOfMemoryDetection::ScanKernelConsoleLog(
                GuestKernelOutOfMemoryKillLogScanner::new(Path::new(""), 500),
            ),
            report_counts: GuestReportCounts::default(),
        }
    }

    fn unwatched_job() -> GuestJob {
        guest_job(Watchdog::new(Instant::now(), None, None))
    }

    fn kept_job() -> (watch::Sender<bool>, GuestJob) {
        let (switch, updates) = watch::channel(true);
        let job = GuestJob {
            keep_vm_running: KeepVmRunning::new(updates, true, None),
            ..guest_job(Watchdog::new(
                Instant::now(),
                None,
                Some(Duration::from_secs(5)),
            ))
        };
        (switch, job)
    }

    #[tokio::test]
    async fn follow_waits_for_open_uploads_before_the_exit() {
        let (mut agent, mut guest) = connected().await;
        let fake_agent = async move {
            let script = [
                AgentToWorker::UploadStart {
                    upload_id: 1,
                    path: "model/w.bin".into(),
                    size: 3,
                },
                AgentToWorker::UploadChunk {
                    upload_id: 1,
                    data: b"abc".to_vec(),
                },
                AgentToWorker::UploadEnd { upload_id: 1 },
                AgentToWorker::Exited { code: 0 },
            ];
            for message in script {
                guest.send(&message).await.unwrap();
            }
            let settled = tokio::time::timeout(Duration::from_secs(5), guest.recv())
                .await
                .expect("the worker answers the upload");
            (settled.unwrap(), guest)
        };
        let mut recorder = Recorder::default();
        let uploaded = recorder.1.clone();
        let dir = tempfile::tempdir().unwrap();
        let mut job = GuestJob {
            uploads: GuestUploads::new(dir.path().join("outputs"), 1024),
            ..unwatched_job()
        };

        let (followed, (settled, _guest)) =
            tokio::join!(follow(&mut agent, &mut recorder, &mut job), fake_agent);

        assert!(matches!(followed, Followed::Exited(0)), "{followed:?}");
        assert_eq!(
            settled,
            Some(WorkerToAgent::UploadSettled {
                upload_id: 1,
                error: None
            })
        );
        assert_eq!(
            *uploaded.lock().unwrap(),
            [("model/w.bin".to_owned(), b"abc".to_vec())]
        );
    }

    async fn connected() -> (AgentClient, GuestConnection<UnixStream>) {
        let (worker_end, agent_end) = UnixStream::pair().unwrap();
        let (worker, agent) = tokio::join!(
            GuestConnection::agree(worker_end),
            GuestConnection::agree(agent_end)
        );
        let client = AgentClient::from(ReadyAgent {
            conn: worker.unwrap(),
            agent_version: "test".into(),
        });
        (client, agent.unwrap())
    }

    #[tokio::test]
    async fn a_stop_at_the_phase_end_reaches_the_guest_once_and_the_program_exit_ends_the_job() {
        let (mut agent, mut guest) = connected().await;
        let (switch, updates) = watch::channel(false);
        let mut job = GuestJob {
            stop_at_phase_end: StopAtPhaseRequest::new(updates),
            ..unwatched_job()
        };
        let fake_agent = async move {
            switch.send_replace(true);
            let asked = guest.recv::<WorkerToAgent>().await.unwrap();
            guest
                .send(&AgentToWorker::Exited { code: 0 })
                .await
                .unwrap();
            (asked, switch)
        };

        let mut recorder = Recorder::default();
        let (followed, (asked, _switch)) =
            tokio::join!(follow(&mut agent, &mut recorder, &mut job), fake_agent);

        assert_eq!(asked, Some(WorkerToAgent::StopAfterPhase));
        assert!(matches!(followed, Followed::Exited(0)), "{followed:?}");
    }

    #[tokio::test]
    async fn a_program_killed_after_an_abort_request_ends_the_job_as_aborted() {
        let (mut agent, mut guest) = connected().await;
        let (switch, updates) = watch::channel(false);
        let mut job = GuestJob {
            stop_at_phase_end: StopAtPhaseRequest::new(updates),
            ..unwatched_job()
        };
        let fake_agent = async move {
            switch.send_replace(true);
            guest.recv::<WorkerToAgent>().await.unwrap();
            guest
                .send(&AgentToWorker::Exited { code: 143 })
                .await
                .unwrap();
            (guest, switch)
        };

        let mut recorder = Recorder::default();
        let (finished, _guest) =
            tokio::join!(finish(&mut agent, &mut recorder, &mut job), fake_agent);

        let error = finished.unwrap_err();
        assert!(error.downcast_ref::<JobAborted>().is_some(), "{error:?}");
    }

    async fn followed_in(
        mut job: GuestJob,
        mut recorder: Recorder,
        script: Vec<AgentToWorker>,
    ) -> (Followed, Vec<Reported>) {
        let (mut agent, mut guest) = connected().await;
        let fake_agent = async move {
            for message in script {
                guest.send(&message).await.unwrap();
            }
        };
        let (followed, ()) = tokio::join!(follow(&mut agent, &mut recorder, &mut job), fake_agent);
        (followed, recorder.0)
    }

    async fn followed(script: Vec<AgentToWorker>) -> (Followed, Vec<Reported>) {
        followed_in(unwatched_job(), Recorder::default(), script).await
    }

    #[tokio::test]
    async fn a_silent_program_is_killed_and_its_last_output_kept() {
        let (mut agent, mut guest) = connected().await;
        let fake_agent = async move {
            guest.send(&AgentToWorker::ProgramStarted).await.unwrap();
            let kill = guest.recv::<WorkerToAgent>().await.unwrap();
            assert_eq!(kill, Some(WorkerToAgent::Kill));
            guest
                .send(&AgentToWorker::Output {
                    data: b"bye".to_vec(),
                })
                .await
                .unwrap();
            guest
                .send(&AgentToWorker::Exited { code: 143 })
                .await
                .unwrap();
            guest
        };
        let mut recorder = Recorder::default();
        let mut job = guest_job(Watchdog::new(
            Instant::now(),
            None,
            Some(Duration::from_secs(1)),
        ));
        let finished = finish(&mut agent, &mut recorder, &mut job);

        let (finished, _guest) = tokio::join!(finished, fake_agent);

        let error = finished.unwrap_err();
        assert_eq!(
            error.downcast_ref::<BuildError>().unwrap().kind,
            BuildFailureKind::Timeout
        );
        assert_eq!(
            recorder.0,
            [
                Reported::Started,
                Reported::Note("program produced no output for 1s (maxSilent exceeded)".into()),
                Reported::Output(b"bye".to_vec()),
                Reported::Exited(143),
            ]
        );
    }

    #[tokio::test]
    async fn uploads_of_a_program_stopped_by_a_timeout_are_kept() {
        let (mut agent, mut guest) = connected().await;
        let fake_agent = async move {
            let kill = guest.recv::<WorkerToAgent>().await.unwrap();
            assert_eq!(kill, Some(WorkerToAgent::Kill));
            for message in [
                AgentToWorker::UploadStart {
                    upload_id: 1,
                    path: "model/w.bin".into(),
                    size: 3,
                },
                AgentToWorker::UploadChunk {
                    upload_id: 1,
                    data: b"abc".to_vec(),
                },
                AgentToWorker::UploadEnd { upload_id: 1 },
            ] {
                guest.send(&message).await.unwrap();
            }
            let settled = guest.recv::<WorkerToAgent>().await.unwrap();
            guest
                .send(&AgentToWorker::Exited { code: 143 })
                .await
                .unwrap();
            (settled, guest)
        };
        let mut recorder = Recorder::default();
        let uploaded = recorder.1.clone();
        let dir = tempfile::tempdir().unwrap();
        let mut job = GuestJob {
            uploads: GuestUploads::new(dir.path().join("outputs"), 1024),
            ..guest_job(Watchdog::new(
                Instant::now(),
                Some(Duration::from_millis(100)),
                None,
            ))
        };

        let (finished, (settled, _guest)) =
            tokio::join!(finish(&mut agent, &mut recorder, &mut job), fake_agent);

        assert_eq!(
            finished
                .unwrap_err()
                .downcast_ref::<BuildError>()
                .unwrap()
                .kind,
            BuildFailureKind::Timeout
        );
        assert_eq!(
            settled,
            Some(WorkerToAgent::UploadSettled {
                upload_id: 1,
                error: None
            })
        );
        assert_eq!(
            *uploaded.lock().unwrap(),
            [("model/w.bin".to_owned(), b"abc".to_vec())]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn constant_console_input_does_not_delay_the_total_timeout() {
        let (mut agent, _guest) = connected().await;
        let (commands, channels) = job_channels(true);
        let mut job = GuestJob {
            channels,
            ..guest_job(Watchdog::new(
                Instant::now(),
                Some(Duration::from_secs(5)),
                None,
            ))
        };
        let typing = async {
            loop {
                let sent = commands.send(GuestChannelCommand::Data {
                    channel_id: 9,
                    data: b"x".to_vec(),
                });
                if sent.await.is_err() {
                    return;
                }
                tokio::time::advance(Duration::from_millis(100)).await;
            }
        };
        let mut recorder = Recorder::default();

        let followed = tokio::select! {
            followed = follow(&mut agent, &mut recorder, &mut job) => followed,
            () = typing => panic!("the job channels closed"),
        };

        assert!(
            matches!(followed, Followed::Stopped(Stop::Total(_))),
            "{followed:?}"
        );
    }

    #[tokio::test]
    async fn a_worker_stop_keeping_guests_leaves_the_program_running() {
        let (mut agent, _guest) = connected().await;
        let stopping = CancellationToken::new();
        stopping.cancel();
        let mut job = GuestJob {
            leave_running: stopping,
            ..unwatched_job()
        };

        let followed = follow(&mut agent, &mut Recorder::default(), &mut job).await;

        assert!(matches!(followed, Followed::LeftRunning), "{followed:?}");
    }

    #[tokio::test]
    async fn the_dropped_job_registration_of_a_stopping_worker_leaves_the_program_running() {
        let (mut agent, _guest) = connected().await;
        let stopping = CancellationToken::new();
        stopping.cancel();
        let (registration, abort) = AbortSignal::channel();
        drop(registration);
        let mut job = GuestJob {
            abort,
            leave_running: stopping,
            ..unwatched_job()
        };

        for _ in 0..32 {
            let followed = follow(&mut agent, &mut Recorder::default(), &mut job).await;

            assert!(matches!(followed, Followed::LeftRunning), "{followed:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn channel_traffic_does_not_reset_max_silent() {
        let (mut agent, mut guest) = connected().await;
        let (commands, channels) = job_channels(true);
        let shell = GuestChannelKind::Shell {
            pty: true,
            attach: false,
        };
        commands
            .send(GuestChannelCommand::Open {
                channel_id: 4,
                kind: shell,
                max_unread_output_bytes: None,
            })
            .await
            .unwrap();
        let fake_agent = async move {
            tokio::time::sleep(Duration::from_secs(9)).await;
            guest
                .send(&AgentToWorker::ChannelData {
                    channel_id: 4,
                    data: b"$ ".to_vec(),
                })
                .await
                .unwrap();
            guest
        };
        let mut recorder = Recorder::default();
        let started = Instant::now();
        let mut job = GuestJob {
            channels,
            ..guest_job(Watchdog::new(started, None, Some(Duration::from_secs(10))))
        };

        let (followed, _guest) =
            tokio::join!(follow(&mut agent, &mut recorder, &mut job), fake_agent);

        assert!(
            matches!(followed, Followed::Stopped(Stop::Silent(_))),
            "{followed:?}"
        );
        assert_eq!(started.elapsed(), Duration::from_secs(10));
        assert_eq!(recorder.0, [Reported::ChannelData(4, b"$ ".to_vec())]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_exit_while_the_vm_is_kept_holds_the_job_until_the_release() {
        let (mut agent, mut guest) = connected().await;
        let (switch, mut job) = kept_job();
        let started = Instant::now();
        let release = async move {
            guest
                .send(&AgentToWorker::Exited { code: 3 })
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(60)).await;
            switch.send_replace(false);
            (guest, switch)
        };
        let mut recorder = Recorder::default();

        let (followed, _guest) = tokio::join!(follow(&mut agent, &mut recorder, &mut job), release);

        assert!(matches!(followed, Followed::Exited(3)), "{followed:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(60));
        assert_eq!(recorder.0, [Reported::Exited(3)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_kept_vm_holds_a_silent_running_program_until_the_release() {
        let (mut agent, guest) = connected().await;
        let (switch, mut job) = kept_job();
        let started = Instant::now();
        let release = async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            switch.send_replace(false);
            (guest, switch)
        };
        let mut recorder = Recorder::default();

        let (followed, _guest) = tokio::join!(follow(&mut agent, &mut recorder, &mut job), release);

        assert!(
            matches!(followed, Followed::Stopped(Stop::Silent(_))),
            "{followed:?}"
        );
        assert_eq!(started.elapsed(), Duration::from_secs(65));
    }

    #[tokio::test]
    async fn a_guest_agent_lost_to_an_out_of_memory_kill_fails_the_job() {
        let (mut agent, guest) = connected().await;
        drop(guest);
        let dir = tempfile::tempdir().unwrap();
        let console = dir.path().join(gradient_vm::console::CONSOLE_LOG);
        std::fs::write(
            &console,
            "[    0.1] Out of memory: Killed process 9 (boot)\n",
        )
        .unwrap();
        let mut job = GuestJob {
            out_of_memory: OutOfMemoryDetection::ScanKernelConsoleLog(
                GuestKernelOutOfMemoryKillLogScanner::new(dir.path(), 500),
            ),
            ..unwatched_job()
        };
        std::fs::write(
            &console,
            "[    0.1] Out of memory: Killed process 9 (boot)\n\
             [   42.1] gradient-guest- invoked oom-killer: order=0, oom_score_adj=0\n",
        )
        .unwrap();
        let mut recorder = Recorder::default();

        let error = finish(&mut agent, &mut recorder, &mut job)
            .await
            .unwrap_err();

        let error = error.downcast_ref::<BuildError>().unwrap();
        assert_eq!(error.kind, BuildFailureKind::Permanent);
        assert_eq!(
            error.to_string(),
            "guest ran out of memory at 500 MB. increase `memoryMb` for the job"
        );
        assert_eq!(
            recorder.0,
            [
                Reported::Note(
                    "Guest kernel: gradient-guest- invoked oom-killer: order=0, oom_score_adj=0"
                        .into()
                ),
                Reported::Note(
                    "guest ran out of memory at 500 MB. increase `memoryMb` for the job".into()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn a_release_while_the_program_runs_only_clears_the_switch() {
        let (switch, job) = kept_job();
        switch.send_replace(false);

        let (followed, reported) = followed_in(
            job,
            Recorder::default(),
            vec![AgentToWorker::Exited { code: 0 }],
        )
        .await;

        assert!(matches!(followed, Followed::Exited(0)), "{followed:?}");
        assert_eq!(reported, [Reported::Exited(0)]);
    }

    #[tokio::test]
    async fn every_program_exit_is_reported_with_its_code() {
        let (followed, reported) = followed(vec![
            AgentToWorker::ProgramStarted,
            AgentToWorker::Exited { code: 4 },
        ])
        .await;

        assert!(matches!(followed, Followed::Exited(4)), "{followed:?}");
        assert_eq!(reported, [Reported::Started, Reported::Exited(4)]);
    }

    #[tokio::test]
    async fn a_guest_shutdown_while_the_program_runs_asks_the_server_to_abort() {
        let (abort_job, abort) = AbortSignal::channel();
        let recorder = Recorder(Vec::new(), Uploaded::default(), Some(abort_job));
        let job = GuestJob {
            abort,
            ..unwatched_job()
        };

        let (followed, reported) = followed_in(
            job,
            recorder,
            vec![AgentToWorker::ProgramStarted, AgentToWorker::GuestShutdown],
        )
        .await;

        assert!(
            matches!(followed, Followed::Stopped(Stop::Aborted)),
            "{followed:?}"
        );
        assert_eq!(
            reported,
            [
                Reported::Started,
                Reported::Note(GUEST_SHUTDOWN_NOTE.into()),
                Reported::AbortRequested,
            ]
        );
    }

    #[tokio::test]
    async fn a_guest_shutdown_of_a_kept_vm_ends_the_job_with_the_exit_code() {
        let (_switch, job) = kept_job();

        let (followed, reported) = followed_in(
            job,
            Recorder::default(),
            vec![
                AgentToWorker::Exited { code: 2 },
                AgentToWorker::GuestShutdown,
            ],
        )
        .await;

        assert!(matches!(followed, Followed::Exited(2)), "{followed:?}");
        assert_eq!(reported, [Reported::Exited(2)]);
    }

    fn credential(name: &str, value: &[u8]) -> JobCredentials {
        let mut store = crate::proto::credentials::CredentialStore::default();
        store.store(
            CredentialKind::JobSecret {
                job_id: "exec:1".into(),
                name: name.into(),
            },
            value.into(),
        );
        store.take_credentials_for_job("exec:1", None, Vec::new(), Vec::new())
    }

    fn worker_sops(
        released_to_project_names: WorkerResourceProjectAccess,
    ) -> std::sync::Arc<WorkerSecrets> {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../gradient-sops/tests/fixtures");
        WorkerSecrets::open(
            &[gradient_vm::SopsSecretFileEntry {
                path: fixtures.join("worker.yaml"),
                projects: released_to_project_names,
            }],
            Some(&fixtures.join("ed25519")),
        )
        .unwrap()
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn secrets_come_from_the_credential_or_the_worker_sops() {
        let credentials = credential("wandb-token", b"s3cr3t-value");
        let secrets = job_secrets(
            &names(&["lab-key", "wandb-token"]),
            &Uuid::now_v7(),
            &credentials,
            &worker_sops(WorkerResourceProjectAccess::EveryProject),
            "worker-7",
        )
        .unwrap();

        assert_eq!(
            secrets,
            [
                GuestSecret {
                    name: "lab-key".into(),
                    value: b"lab-value-123".to_vec().into()
                },
                GuestSecret {
                    name: "wandb-token".into(),
                    value: b"s3cr3t-value".to_vec().into()
                },
            ]
        );
    }

    #[test]
    fn a_name_in_the_credential_and_the_worker_sops_fails() {
        let credentials = credential("lab-key", b"other-value");
        let error = job_secrets(
            &names(&["lab-key"]),
            &Uuid::now_v7(),
            &credentials,
            &worker_sops(WorkerResourceProjectAccess::EveryProject),
            "worker-7",
        )
        .unwrap_err();

        assert_eq!(error.kind, BuildFailureKind::Permanent);
        assert_eq!(
            error.to_string(),
            r#"secret "lab-key" found in two sources: server, worker sops of worker-7"#
        );
    }

    #[test]
    fn a_missing_secret_names_itself() {
        let error = job_secrets(
            &names(&["hf-token"]),
            &Uuid::now_v7(),
            &JobCredentials::default(),
            &worker_sops(WorkerResourceProjectAccess::EveryProject),
            "worker-7",
        )
        .unwrap_err();

        assert_eq!(error.kind, BuildFailureKind::Permanent);
        assert_eq!(
            error.to_string(),
            r#"secret "hf-token" not available on this worker"#
        );
    }

    #[test]
    fn worker_secret_released_to_one_project_is_not_available_to_job_of_other_project() {
        let released_to_project_uuid = Uuid::now_v7();
        let project_uuid_without_worker_secret_access = Uuid::now_v7();
        let worker = worker_sops(WorkerResourceProjectAccess::OnlyProjects(
            [released_to_project_uuid].into(),
        ));

        let error = job_secrets(
            &names(&["lab-key"]),
            &project_uuid_without_worker_secret_access,
            &JobCredentials::default(),
            &worker,
            "worker-7",
        )
        .unwrap_err();
        assert_eq!(error.kind, BuildFailureKind::Permanent);
        assert_eq!(
            error.to_string(),
            r#"secret "lab-key" not available on this worker"#
        );

        let secrets = job_secrets(
            &names(&["lab-key"]),
            &released_to_project_uuid,
            &JobCredentials::default(),
            &worker,
            "worker-7",
        )
        .unwrap();
        assert_eq!(secrets[0].value, b"lab-value-123".to_vec().into());
    }

    #[test]
    fn worker_secret_released_to_all_projects_is_given_to_job_of_any_project() {
        let worker = worker_sops(WorkerResourceProjectAccess::EveryProject);
        for _ in 0..3 {
            let secrets = job_secrets(
                &names(&["lab-key"]),
                &Uuid::now_v7(),
                &JobCredentials::default(),
                &worker,
                "worker-7",
            )
            .unwrap();
            assert_eq!(secrets[0].value, b"lab-value-123".to_vec().into());
        }
    }

    fn worker_mount_configs_with_scratch_released_to_project(project: Uuid) -> Vec<MountConfig> {
        vec![MountConfig {
            name: "scratch".to_owned(),
            path: "/srv/scratch".into(),
            projects: WorkerResourceProjectAccess::OnlyProjects([project].into()),
            read_only: false,
            per_job: false,
        }]
    }

    fn worker_device_configs_with_project_released_device_class(
        project: Uuid,
    ) -> Vec<DeviceConfig> {
        vec![DeviceConfig {
            name: "gpu".to_owned(),
            projects: WorkerResourceProjectAccess::OnlyProjects([project].into()),
            vfio: Vec::new(),
            dev: Some("/dev/dri/renderD128".into()),
            usb: None,
        }]
    }

    #[test]
    fn mount_released_to_other_project_is_refused_like_unknown_mount_and_found_for_owner() {
        let released_to_project_uuid = Uuid::now_v7();
        let project_uuid_without_worker_secret_access = Uuid::now_v7();
        let mounts =
            worker_mount_configs_with_scratch_released_to_project(released_to_project_uuid);

        let refused = find_mount_config_released_to_project_or_error(
            &mounts,
            "scratch",
            &project_uuid_without_worker_secret_access,
        )
        .unwrap_err();
        let unknown = find_mount_config_released_to_project_or_error(
            &mounts,
            "other",
            &released_to_project_uuid,
        )
        .unwrap_err();
        assert_eq!(refused.kind, BuildFailureKind::Permanent);
        assert_eq!(
            refused.to_string(),
            "mount scratch is not configured on this worker"
        );
        assert_eq!(unknown.kind, BuildFailureKind::Permanent);
        assert_eq!(
            unknown.to_string(),
            "mount other is not configured on this worker"
        );

        let found = find_mount_config_released_to_project_or_error(
            &mounts,
            "scratch",
            &released_to_project_uuid,
        )
        .unwrap();
        assert_eq!(found.name, "scratch");
    }

    #[test]
    fn device_class_released_only_to_project_p1_is_refused_for_project_p2_job_and_accepted_for_project_p1_job()
     {
        let released_to_project_uuid = Uuid::now_v7();
        let project_uuid_without_worker_secret_access = Uuid::now_v7();
        let devices =
            worker_device_configs_with_project_released_device_class(released_to_project_uuid);
        let request = |name: &str| {
            vec![DeviceRequest {
                name: name.to_owned(),
                count: 1,
            }]
        };

        let refused = check_requested_device_classes_are_configured_and_released_to_project(
            &devices,
            &request("gpu"),
            &project_uuid_without_worker_secret_access,
        )
        .unwrap_err();
        let unknown = check_requested_device_classes_are_configured_and_released_to_project(
            &devices,
            &request("tpu"),
            &released_to_project_uuid,
        )
        .unwrap_err();
        assert_eq!(refused.kind, BuildFailureKind::Permanent);
        assert_eq!(refused.to_string(), "this worker does not offer device gpu");
        assert_eq!(unknown.kind, BuildFailureKind::Permanent);
        assert_eq!(unknown.to_string(), "this worker does not offer device tpu");

        check_requested_device_classes_are_configured_and_released_to_project(
            &devices,
            &request("gpu"),
            &released_to_project_uuid,
        )
        .unwrap();
    }

    #[test]
    fn test_exec_job_project_that_is_not_uuid_is_permanent_build_error() {
        let error = parse_project_uuid_from_job_context("not-a-project").unwrap_err();
        assert_eq!(error.kind, BuildFailureKind::Permanent);
        assert!(
            error
                .to_string()
                .starts_with(r#"job project "not-a-project" is not a project UUID"#),
            "{error}"
        );
        let project = Uuid::now_v7();
        assert_eq!(
            parse_project_uuid_from_job_context(&project.to_string()).unwrap(),
            project
        );
    }

    #[test]
    fn the_job_token_is_masked_as_job_token() {
        assert_eq!(
            named_secrets_to_hide_in_exec_job_console_output(&[], "gr_job_abcdefgh123"),
            [GuestSecret {
                name: "job-token".into(),
                value: b"gr_job_abcdefgh123".to_vec().into()
            }]
        );
    }

    #[test]
    fn exit_codes_map_to_job_results() {
        assert!(exit_result(0).is_ok());
        let failed = exit_result(3).unwrap_err();
        assert_eq!(failed.kind, BuildFailureKind::Permanent);
        assert_eq!(failed.to_string(), "program exited with code 3");
    }

    #[tokio::test]
    async fn a_closed_agent_without_exit_is_a_lost_guest() {
        let (followed, reported) = followed(vec![
            AgentToWorker::ProgramStarted,
            AgentToWorker::Output {
                data: b"tick".to_vec(),
            },
        ])
        .await;

        assert!(
            matches!(&followed, Followed::Ended(e) if e.kind == BuildFailureKind::Transient),
            "{followed:?}"
        );
        assert_eq!(
            reported,
            [Reported::Started, Reported::Output(b"tick".to_vec())]
        );
    }

    #[tokio::test]
    async fn output_dropped_in_the_guest_moves_the_log_offset() {
        let (followed, reported) = followed(vec![
            AgentToWorker::OutputDropped { bytes: 4096 },
            AgentToWorker::Exited { code: 0 },
        ])
        .await;

        assert!(matches!(followed, Followed::Exited(0)), "{followed:?}");
        assert_eq!(reported, [Reported::Dropped(4096), Reported::Exited(0)]);
    }

    #[tokio::test]
    async fn a_setup_failure_ends_the_job_only_without_a_retryable_cause() {
        for (retryable, kind) in [
            (true, BuildFailureKind::GuestBoot),
            (false, BuildFailureKind::Permanent),
        ] {
            let (followed, _) = followed(vec![AgentToWorker::SetupFailed {
                message: "no disk".into(),
                retryable,
            }])
            .await;

            assert!(
                matches!(&followed, Followed::Ended(e) if e.kind == kind),
                "{followed:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_phase_with_a_name_or_payload_above_the_limit_is_dropped() {
        let (_, reported) = followed(vec![
            AgentToWorker::Phase {
                name: "n".repeat(1 << 20),
                payload: Vec::new(),
                finish_on_abort: false,
            },
            AgentToWorker::Phase {
                name: "big".into(),
                payload: vec![0; MAX_PHASE_PAYLOAD + 1],
                finish_on_abort: false,
            },
            AgentToWorker::Phase {
                name: "small".into(),
                payload: vec![0; MAX_PHASE_PAYLOAD],
                finish_on_abort: false,
            },
            AgentToWorker::Exited { code: 0 },
        ])
        .await;

        assert_eq!(
            reported,
            [
                Reported::Note(
                    "phase dropped: phase name must be 1 to 128 printable characters".into()
                ),
                Reported::Note(
                    "phase dropped: phase payload is 65537 bytes, the limit is 65536".into()
                ),
                Reported::Phase("small".into()),
                Reported::Exited(0)
            ]
        );
    }

    #[tokio::test]
    async fn usage_windows_are_forwarded_to_the_reporter() {
        let window = ExecMetrics {
            sequence: 3,
            window_ms: 10_000,
            cpu_avg: 1.5,
            cpu_max: 2.0,
            ram_avg_bytes: 100,
            ram_max_bytes: 200,
            ram_total_bytes: 400,
            disk_max_bytes: 50,
            disk_total_bytes: 500,
        };
        let mut recorder = Recorder::default();

        let followed = forward(
            AgentToWorker::ResourceUsageWindow(window.clone()),
            &mut recorder,
            &mut GuestReportCounts::default(),
        )
        .await
        .unwrap();

        assert!(followed.is_none());
        assert_eq!(recorder.0, [Reported::UsageWindow(window)]);
    }

    #[test]
    fn the_flake_directory_comes_from_the_repository_url() {
        assert_eq!(flake_dir_of("https://h/o/r?dir=nix").unwrap(), "nix");
        assert_eq!(flake_dir_of("https://h/o/r").unwrap(), "");
        let escaping = flake_dir_of("https://h/o/r?dir=../x").unwrap_err();
        assert_eq!(
            escaping.kind,
            gradient_wire::types::BuildFailureKind::Permanent
        );
    }

    #[test]
    fn a_program_runs_from_its_store_path() {
        assert_eq!(
            program_store_path("/nix/store/aaaa-train/bin/train").unwrap(),
            "/nix/store/aaaa-train"
        );
        assert!(program_store_path("/usr/bin/train").is_err());
        assert!(program_store_path("/nix/store/").is_err());
    }

    #[test]
    fn a_worker_without_custom_images_refuses_an_image_job() {
        let image = "/nix/store/bbbb-nixos-system-trainer";
        let plain = ExecJob {
            program: "/nix/store/aaaa-train/bin/train".into(),
            args: vec![],
            env: Default::default(),
            image: None,
            requirement: Default::default(),
            context: Default::default(),
            secrets: vec![],
            keep_running: false,
            timeout_secs: None,
            max_silent_secs: None,
            attempt: 1,
            keep_vm_running: false,
            wait_for_terminal: false,
        };
        let with_image = ExecJob {
            image: Some(image.into()),
            ..plain.clone()
        };

        let refused = guest_source(&with_image, false).unwrap_err();
        assert_eq!(
            refused.kind,
            gradient_wire::types::BuildFailureKind::GuestBoot
        );
        assert_eq!(
            refused.to_string(),
            "custom images are not allowed on this worker"
        );
        assert_eq!(
            guest_source(&with_image, true).unwrap(),
            GuestSource::Custom(image.into())
        );
        assert_eq!(guest_source(&plain, false).unwrap(), GuestSource::Warm);
    }

    #[test]
    fn plug_error_with_permanent_supervisor_refusal_becomes_permanent_build_error_and_other_plug_error_becomes_transient()
     {
        let permanent_supervisor_configuration_refusal_build_error =
            classify_mount_and_device_plug_error(
                anyhow::Error::new(GuestSupervisorHostConfigurationError(String::new()))
                    .context("plug"),
            );
        assert_eq!(
            permanent_supervisor_configuration_refusal_build_error.kind,
            BuildFailureKind::Permanent
        );
        assert_eq!(
            classify_mount_and_device_plug_error(anyhow!("plug")).kind,
            BuildFailureKind::Transient
        );
    }

    #[test]
    fn test_guest_agent_protocol_version_older_than_guest_work_disk_since_is_refused_with_permanent_error_and_current_version_is_accepted()
     {
        let refused = require_guest_work_disk_support(GUEST_WORK_DISK_SINCE - 1).unwrap_err();
        assert_eq!(refused.kind, BuildFailureKind::Permanent);
        assert!(refused.to_string().contains("Update the guest image."));
        assert!(require_guest_work_disk_support(GUEST_WORK_DISK_SINCE).is_ok());
    }

    #[tokio::test]
    async fn test_guest_protocol_version_10_with_ipv6_network_logs_guest_image_too_old_for_ipv6_once_and_version_11_network_without_ipv6_configuration_and_no_network_log_nothing()
     {
        let build_guest_network_message_with_optional_ipv6 = |ipv6_configuration| GuestNetwork {
            address: "10.233.0.2".into(),
            prefix: 16,
            gateway: "10.233.0.1".into(),
            nameservers: Vec::new(),
            mac: "02:47:52:00:00:02".into(),
            ipv6_configuration,
        };
        let with_ipv6 = build_guest_network_message_with_optional_ipv6(Some(GuestNetworkIpv6 {
            address: "fd00:ec2:6::2".into(),
            prefix: 64,
            gateway: "fd00:ec2:6::1".into(),
        }));
        let without_ipv6 = build_guest_network_message_with_optional_ipv6(None);
        let cases = [
            (
                GUEST_IPV6_NETWORK_CONFIGURATION_SINCE - 1,
                Some(&with_ipv6),
                1,
            ),
            (GUEST_IPV6_NETWORK_CONFIGURATION_SINCE, Some(&with_ipv6), 0),
            (
                GUEST_IPV6_NETWORK_CONFIGURATION_SINCE - 1,
                Some(&without_ipv6),
                0,
            ),
            (GUEST_IPV6_NETWORK_CONFIGURATION_SINCE - 1, None, 0),
        ];
        for (agent_protocol, network, expected) in cases {
            let mut reporter = Recorder::default();
            note_ipv6_network_configuration_not_supported_by_guest_agent_version(
                &mut reporter,
                agent_protocol,
                network,
            )
            .await;
            let recorded_notes: Vec<&String> = reporter
                .0
                .iter()
                .filter_map(|reported| match reported {
                    Reported::Note(line) => Some(line),
                    _ => None,
                })
                .collect();
            assert_eq!(recorded_notes.len(), expected, "protocol {agent_protocol}");
            assert!(recorded_notes.iter().all(|line| {
                line.contains("too old for IPv6") && line.contains("Rebuild the guest image")
            }));
        }
    }

    #[test]
    fn only_a_checkout_too_large_for_its_disk_fails_for_good() {
        let too_small = work_disk_failure(WorkDiskError::TooSmall { disk_mb: 64 });
        assert_eq!(
            too_small.kind,
            gradient_wire::types::BuildFailureKind::Permanent
        );
        assert_eq!(
            too_small.to_string(),
            "the checkout does not fit in diskMb = 64"
        );
        let broken = work_disk_failure(WorkDiskError::Failed("bad superblock".into()));
        assert_ne!(
            broken.kind,
            gradient_wire::types::BuildFailureKind::Permanent
        );
    }
}
