/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::executor::input_fetch::{
    InputDownloader, InputFetchJob, SubprocessDownloader, UpdaterFetchReport, fetch_input,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
#[cfg(feature = "exec")]
use gradient_vm::AddressLease;
use gradient_wire::messages::{
    BuildFailureKind, BuildSpec, CachedPath, ClientMessage, ClusterAddress, ClusterMembership,
    ClusterPeer, GuestChannelKind, JOB_LIMITS_SINCE, Job, JobKind, JobPhaseSpan, ServerMessage,
};
use gradient_wire::types::WorkerDiskSpace;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::config::{SystemArgs, WorkerConfig};
use crate::connection_state::Side;
use crate::exec::exec_messages::{ExecInbox, GuestChannelCommand};
#[cfg(feature = "exec")]
use crate::exec::job::lease_guest_address;
use crate::executor::eval_split::SplitMember;
use crate::executor::failure::{BuildError, ReturnJobError, run_job_catching_panic};
use crate::executor::timeline::{JobTimeline, TimelineSnapshot};
use crate::executor::{AbortSignal, EarlyBuildInputs, JobExecutor};
use crate::exit_clock;
use crate::proto::credentials::{CredentialStore, JobCredentials};
use crate::proto::job::JobUpdater;
use gradient_util::error_cause_chain_formatting::redact_and_truncate;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_worker_client::connection::{ProtoReader, ProtoWriter};
use gradient_worker_client::correlation::{AssignmentHandle, CacheQueryError};

use super::cluster::{ClusterChannels, ClusterHolds, ClusterStart, HeldJob};
use super::early_input_download_worker::EarlyInputDownloadWorker;
use super::jobs::{GuestCommandDelivery, Readoption, WorkerJobs, report_when_drained};
use super::local_store_path_bloom_filter_sender::BloomFilterRebuildLastStartAndRunningTaskHandle;
use super::slots::{JOB_KINDS_BY_INDEX, SessionSlots, job_kind_index};

const STOP_BUDGET: Duration = Duration::from_secs(5);
const GUEST_CHANNEL_QUEUE_FULL: &str = "the job does not read the channel input fast enough";
const BUILD_JOB_TRANSFER_TIMEOUT_EXTRA: Duration = Duration::from_secs(60 * 60);
const WORKER_UNRECLAIMABLE_RAM_SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
const MAX_FREE_DISK_SPACE_READ_WAIT: Duration = Duration::from_secs(2);
const NO_JOB_SESSION: u64 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LoopEnd {
    pub(super) draining: bool,
    pub(super) refused: bool,
}

pub(super) async fn run_message_loop(
    state: &mut MessageLoopState,
    mut reader: ProtoReader,
    stop: CancellationToken,
) -> Result<LoopEnd> {
    let job_session = state.start_session(&mut reader).await?;
    let jobs = Arc::clone(&state.jobs);
    let mut done_rx = jobs.done_rx.lock().await;

    let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(10));
    heartbeat.tick().await;
    let mut build_ram_sample_interval =
        tokio::time::interval(WORKER_UNRECLAIMABLE_RAM_SAMPLE_INTERVAL);
    build_ram_sample_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let daemon_cgroup = state.config.build.cgroup.clone();

    let mut stop_deadline = None;

    let limits = state.config.exit_limits();
    let mut exit_check = tokio::time::interval(Duration::from_secs(1));

    #[cfg(feature = "exec")]
    let _vm_report = state.spawn_vm_report();

    state.check_disk_space().await?;
    info!("entering dispatch loop");

    loop {
        state.send_changed_job_limits().await?;
        tokio::select! {
            biased;

            _ = stop.cancelled(), if !state.stopping => {
                state.begin_stop().await?;
                if state.idle_for_stop() {
                    break;
                }
                stop_deadline = Some(tokio::time::Instant::now() + STOP_BUDGET);
            }

            () = stop_budget_elapsed(stop_deadline) => {
                warn!(active = state.jobs.registry.lock().len(), "stop budget expired; closing without the remaining job reports");
                break;
            }

            () = jobs.writer.lost(job_session) => {
                warn!("a job report could not be sent; ending the session");
                break;
            }

            Some((job_id, result)) = done_rx.recv() => {
                state.on_job_done(job_id, result).await?;
                if state.stopping && state.idle_for_stop() {
                    info!("stopped: every aborted job has reported");
                    break;
                }
            }

            _ = exit_check.tick(), if limits.is_set() => {
                state.report_busy();
                if exit_clock::clock().exit_due(&limits, Instant::now()) {
                    if !state.exiting {
                        info!(?limits, "exit limit reached; draining before exit");
                        state.exiting = true;
                        state.begin_drain().await?;
                        state.report_busy();
                    }
                    if exit_clock::clock().is_idle() {
                        info!("exit limit reached and every job has finished; exiting");
                        stop.cancel();
                        break;
                    }
                }
            }

            _ = heartbeat.tick() => {
                state.on_heartbeat().await?;
            }

            Some(_) = state.fetches.join_next(), if !state.fetches.is_empty() => {}

            () = state.session_slots.changed() => {}

            _ = build_ram_sample_interval.tick(), if daemon_cgroup.is_some() => {
                if let Some(daemon_cgroup) = daemon_cgroup.clone()
                    && crate::executor::worker_has_any_running_build()
                {
                    drop(tokio::task::spawn_blocking(move || {
                        crate::executor::sample_running_build_unreclaimable_ram_maxima_from_nix_daemon_cgroup(
                            &daemon_cgroup,
                        );
                    }));
                }
            }

            inbound = reader.recv() => {
                let Some(inbound) = inbound else {
                    info!("server closed connection");
                    break;
                };
                state.handle_server_message(inbound).await?;
            }
        }
        state.report_busy();
    }

    state.jobs.report_busy(0);
    Ok(LoopEnd {
        draining: state.draining && !state.stopping,
        refused: state.refused,
    })
}

async fn stop_budget_elapsed(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

pub(super) struct MessageLoopState {
    writer: ProtoWriter,
    side: Side,
    jobs: Arc<WorkerJobs>,
    holds: ClusterHolds,
    channels: ClusterChannels,
    session_slots: SessionSlots,
    last_sent_job_limits: [Option<u32>; 3],
    requested_job_kinds: [bool; 3],
    credentials: CredentialStore,
    executor: JobExecutor,
    downloader: Arc<dyn InputDownloader>,
    fetches: tokio::task::JoinSet<()>,
    download_abort_handles: HashMap<String, tokio::task::AbortHandle>,
    early_downloads: EarlyInputDownloadWorker,
    config: WorkerConfig,
    disk_space: Option<WorkerDiskSpace>,
    running_disk_space_read: Option<tokio::task::JoinHandle<Option<WorkerDiskSpace>>>,
    draining: bool,
    server_draining: bool,
    warm_guests_stopped: bool,
    stopping: bool,
    refused: bool,
    exiting: bool,
    hourly_store_bloom_filter_resend_scheduler: BloomFilterRebuildLastStartAndRunningTaskHandle,
}

impl MessageLoopState {
    pub(super) fn new(
        writer: ProtoWriter,
        side: Side,
        jobs: &Arc<WorkerJobs>,
        session_slots: SessionSlots,
        config: WorkerConfig,
        executor: JobExecutor,
        http_client_for_git_urls_limited_to_allowed_destinations: HttpClientForUserSuppliedUrls,
    ) -> Self {
        let channels = ClusterChannels::new(writer.clone());
        session_slots.mark_connected();
        *jobs.http_client_for_user_urls.lock() =
            http_client_for_git_urls_limited_to_allowed_destinations.clone();
        Self {
            writer,
            side,
            jobs: Arc::clone(jobs),
            holds: ClusterHolds::default(),
            channels,
            session_slots,
            last_sent_job_limits: [None; 3],
            requested_job_kinds: [false; 3],
            credentials: CredentialStore::new_with_git_connection_http_client(
                http_client_for_git_urls_limited_to_allowed_destinations,
            ),
            downloader: Arc::new(SubprocessDownloader(
                executor.evaluator.resolver().config().clone(),
            )),
            fetches: tokio::task::JoinSet::new(),
            download_abort_handles: HashMap::new(),
            early_downloads: EarlyInputDownloadWorker::new([
                PathBuf::from("/nix/store"),
                config.base_dir.clone(),
            ]),
            executor,
            config,
            disk_space: None,
            running_disk_space_read: None,
            draining: false,
            server_draining: false,
            warm_guests_stopped: false,
            stopping: false,
            refused: false,
            exiting: false,
            hourly_store_bloom_filter_resend_scheduler:
                BloomFilterRebuildLastStartAndRunningTaskHandle::new(),
        }
    }

    pub(super) fn disconnect_and_return_slots(self) -> SessionSlots {
        self.session_slots.mark_disconnected();
        self.session_slots
    }

    async fn send_changed_job_limits(&mut self) -> Result<()> {
        self.write_occupied_counts();
        if self.speaks_job_limits() {
            self.send_job_limit_for_changed_kinds().await
        } else {
            self.request_jobs_for_free_slots().await
        }
    }

    fn write_occupied_counts(&self) {
        for kind in &JOB_KINDS_BY_INDEX {
            self.session_slots
                .set_used_job_count(kind, self.occupied(kind.clone()));
        }
        let holds_split_member = self.holds.held(&JobKind::Flake) > 0
            || self.jobs.registry.lock().is_unfinished_split_member();
        self.session_slots
            .set_has_split_evaluation_member(holds_split_member);
    }

    async fn send_job_limit_for_changed_kinds(&mut self) -> Result<()> {
        for kind in JOB_KINDS_BY_INDEX {
            let limit = self.job_limit_for_kind(&kind);
            let last_sent = &mut self.last_sent_job_limits[job_kind_index(&kind)];
            if *last_sent != Some(limit) {
                *last_sent = Some(limit);
                self.writer
                    .send(ClientMessage::JobLimit { kind, limit })
                    .await?;
            }
        }
        Ok(())
    }

    async fn request_jobs_for_free_slots(&mut self) -> Result<()> {
        for kind in JOB_KINDS_BY_INDEX {
            let index = job_kind_index(&kind);
            if !self.requested_job_kinds[index]
                && self.job_limit_for_kind(&kind) > self.occupied(kind.clone())
            {
                self.requested_job_kinds[index] = true;
                self.session_slots.set_request_job_unanswered(&kind, true);
                self.writer.send(ClientMessage::RequestJob { kind }).await?;
            }
        }
        Ok(())
    }

    fn speaks_job_limits(&self) -> bool {
        self.writer.version() >= JOB_LIMITS_SINCE
    }

    fn job_limit_for_kind(&self, kind: &JobKind) -> u32 {
        if self.draining || self.disk_space.is_some_and(|disk| disk.nearly_full) {
            0
        } else if self.speaks_job_limits() {
            self.session_slots.job_limit_for_kind(kind)
        } else {
            self.session_slots.job_limit_for_kind_with_one_request(kind)
        }
    }

    fn clear_unanswered_requests(&mut self) {
        for kind in &JOB_KINDS_BY_INDEX {
            self.clear_unanswered_request(kind);
        }
    }

    fn clear_unanswered_request(&mut self, kind: &JobKind) {
        let requested = &mut self.requested_job_kinds[job_kind_index(kind)];
        if *requested {
            *requested = false;
            self.session_slots.set_request_job_unanswered(kind, false);
        }
    }

    #[cfg(feature = "exec")]
    fn spawn_vm_report(&self) -> Option<tokio_util::task::AbortOnDropHandle<()>> {
        let vm = self.executor.exec.as_ref()?.vm_resources()?;
        Some(super::vm_report::spawn_vm_report(
            vm.pool.states(),
            Arc::clone(&self.jobs),
            self.writer.clone(),
        ))
    }

    fn report_busy(&self) {
        let held = self.holds.held(&JobKind::Flake) + self.holds.held(&JobKind::Build);
        self.jobs
            .report_busy(usize::try_from(held).unwrap_or(usize::MAX));
    }

    async fn begin_drain(&mut self) -> Result<()> {
        self.draining = true;
        self.drop_early_downloads().await?;
        self.clear_unanswered_requests();
        self.session_slots.stop_taking_jobs();
        let held = self.holds.release_all();
        self.report_released(held, "worker draining").await?;
        self.writer.send(ClientMessage::Draining).await?;
        self.send_changed_job_limits().await
    }

    async fn on_drain_cancelled(&mut self) -> Result<()> {
        if self.exiting || self.stopping {
            info!(
                "The server canceled the drain. This worker entered shutdown, so keep the drain."
            );
            return self.writer.send(ClientMessage::Draining).await;
        }
        info!("The server canceled the drain. Job requests resume.");
        self.draining = false;
        self.server_draining = false;
        self.clear_unanswered_requests();
        if self.executor.has_exec_host() {
            self.executor.reopen_exec_pool();
        }
        Ok(())
    }

    async fn begin_stop(&mut self) -> Result<()> {
        self.stopping = true;
        self.begin_drain().await?;
        self.fetches.abort_all();
        self.executor.drain_pool();
        let keep_exec_jobs = self.keeps_exec_jobs();
        let aborted = self.jobs.registry.lock().abort_for_stop(keep_exec_jobs);
        info!(
            aborted,
            keep_exec_jobs, "stopping: aborted the running jobs, collecting their reports"
        );
        Ok(())
    }

    fn keeps_exec_jobs(&self) -> bool {
        self.executor.keeps_exec_jobs_running()
    }

    fn idle_for_stop(&self) -> bool {
        self.jobs
            .registry
            .lock()
            .is_idle_for_stop(self.keeps_exec_jobs())
    }

    fn stop_warm_guests_once_idle(&mut self) {
        if !self.executor.has_exec_host() {
            return;
        }
        let exec_jobs = self.jobs.registry.lock().active(JobKind::Exec);
        if warm_guests_due_to_stop(self.server_draining, self.warm_guests_stopped, exec_jobs) {
            self.warm_guests_stopped = true;
            self.executor.stop_warm_vms();
        }
    }

    fn occupied(&self, kind: JobKind) -> u32 {
        let fetches = match kind {
            JobKind::Build => u32::try_from(self.fetches.len()).unwrap_or(u32::MAX),
            JobKind::Flake | JobKind::Exec => 0,
        };
        self.jobs.registry.lock().active(kind.clone()) + self.holds.held(&kind) + fetches
    }

    async fn start_session(&mut self, reader: &mut ProtoReader) -> Result<u64> {
        let jobs = Arc::clone(&self.jobs);
        let mut session_start = std::pin::pin!(jobs.start_session(self.writer.clone()));
        loop {
            tokio::select! {
                session = &mut session_start => {
                    return Ok(session.unwrap_or_else(|e| {
                        warn!(error = %e, "the new session closed before the queued job reports went out");
                        NO_JOB_SESSION
                    }));
                }
                inbound = reader.recv() => {
                    let Some(inbound) = inbound else {
                        warn!("the new session closed before the queued job reports went out");
                        return Ok(NO_JOB_SESSION);
                    };
                    self.handle_server_message(inbound).await?;
                }
            }
        }
    }

    async fn handle_server_message(&mut self, inbound: ServerMessage) -> Result<()> {
        let started = std::time::Instant::now();
        let kind = inbound.variant_name();
        let result = match self.jobs.nar_recv.absorb(inbound).await {
            None => Ok(()),
            Some(msg) => self.route(msg).await,
        };
        let elapsed_ms = started.elapsed().as_millis();
        if elapsed_ms > 1_000 {
            warn!(kind, elapsed_ms, "slow message dispatch - loop was blocked");
        }
        result
    }

    async fn route(&mut self, msg: ServerMessage) -> Result<()> {
        match msg {
            ServerMessage::AssignJob {
                job_id,
                assignment_id,
                job,
                cluster,
                ssh_key,
                ssh_host_keys,
                https_git_credentials,
                uncommitted_input_paths,
                git_credential_scope,
            } => {
                let credentials = self
                    .take_credentials_for_job_assignment(
                        &job_id,
                        ssh_key,
                        ssh_host_keys,
                        https_git_credentials,
                    )
                    .with_scope(git_credential_scope);
                self.on_assign_job(
                    job_id,
                    assignment_id,
                    job,
                    cluster.map(|m| *m),
                    credentials,
                    uncommitted_input_paths,
                )
                .await?;
            }
            ServerMessage::StartCluster { attempt, roster } => {
                self.on_start_cluster(attempt, roster).await?;
            }
            ServerMessage::ClusterSignal {
                attempt,
                from,
                payload,
            } => {
                if !self.channels.deliver(&attempt, from, payload.into()) {
                    debug!(%attempt, "ClusterSignal for an attempt with no running member - dropped");
                }
            }
            ServerMessage::AbortCluster { attempt, reason } => {
                self.on_abort_cluster(attempt, reason).await?;
            }
            ServerMessage::AbortJob { job_id, reason } => {
                self.on_abort_job(job_id, reason).await?;
            }
            ServerMessage::Credential { kind, data } => {
                self.on_credential(kind, data);
            }
            ServerMessage::Draining => {
                info!("server is draining; finishing in-flight work then disconnecting");
                self.draining = true;
                self.server_draining = true;
                self.clear_unanswered_requests();
                self.session_slots.stop_taking_jobs();
                self.executor.drain_pool();
                self.stop_warm_guests_once_idle();
            }
            ServerMessage::DrainCancelled => {
                self.on_drain_cancelled().await?;
            }
            ServerMessage::PreWarmVms { count, sizes } => {
                self.executor.pre_warm(count, sizes);
            }
            ServerMessage::JobDemand { kind, ready } if !self.draining => {
                self.session_slots.set_ready_job_count(&kind, ready);
            }
            ServerMessage::JobDemand { .. } => {}
            ServerMessage::InputsCommitted { job_id, paths } => {
                if !self.jobs.deliver_inputs(&job_id, paths) {
                    debug!(%job_id, "InputsCommitted for a job that waits for no inputs; dropped");
                }
            }
            msg @ (ServerMessage::WorkerDecision { .. }
            | ServerMessage::QueuedAndRunningWork { .. }) => {
                debug!(variant = msg.variant_name(), "message for a proxy; ignored");
            }
            ServerMessage::Error { code, message } => {
                error!(code, %message, "protocol error from server");
            }
            ServerMessage::Reject { code, reason } => {
                warn!(code, %reason, "server refused the session");
                self.refused = true;
            }
            ServerMessage::InitAck { .. } | ServerMessage::Authenticate { .. } => {
                warn!("unexpected handshake message in dispatch loop - ignoring");
            }
            ServerMessage::AuthChallenge { peers } => {
                self.on_auth_challenge(peers).await?;
            }
            ServerMessage::AuthUpdate {
                authorized_peers,
                failed_peers,
            } => {
                self.on_auth_update(authorized_peers, failed_peers);
            }
            ServerMessage::CacheStatus { query_id, cached } => {
                self.on_cache_status(query_id, cached);
            }
            ServerMessage::CacheError {
                query_id,
                message,
                answer_too_large,
            } => {
                self.on_cache_error(
                    query_id,
                    CacheQueryError {
                        message,
                        answer_too_large,
                    },
                );
            }
            msg @ (ServerMessage::UploadGrant { .. }
            | ServerMessage::UploadCommitted { .. }
            | ServerMessage::UploadPathResults { .. }) => {
                self.jobs.uploads.deliver(msg);
            }
            ServerMessage::KnownDerivations { query_id, known } => {
                self.on_known_derivations(query_id, known);
            }
            ServerMessage::EvalCachePullResult { job_id, outcome } => {
                self.jobs
                    .eval_cache_recv
                    .deliver_pull_result(&job_id, outcome);
            }
            ServerMessage::EvalCacheChunk {
                job_id,
                data,
                offset,
                is_final,
            } => {
                self.jobs
                    .eval_cache_recv
                    .deliver_pull_chunk(&job_id, &data, offset, is_final);
            }
            ServerMessage::EvalShardReply { job_id, outcome } => {
                if !self.jobs.eval_shard_replies.deliver(&job_id, outcome) {
                    debug!(%job_id, "EvalShardReply arrived after its waiter cleared");
                }
            }
            ServerMessage::NarPush { .. }
            | ServerMessage::NarStreamHeader { .. }
            | ServerMessage::NarUnavailable { .. }
            | ServerMessage::NarAbort { .. }
            | ServerMessage::NarBatch { .. } => {
                warn!("a NAR frame reached the control dispatch");
            }
            ServerMessage::ImportResult {
                job_id,
                request_id,
                outcome,
            } => {
                self.on_import_result(job_id, request_id, outcome);
            }
            ServerMessage::InputResult {
                job_id,
                request_id,
                outcome,
            } => {
                if !gradient_worker_client::correlation::deliver_input_result(
                    &self.jobs.input_waiters,
                    &request_id,
                    outcome,
                ) {
                    debug!(%job_id, %request_id, "InputResult arrived after its waiter cleared");
                }
            }
            ServerMessage::InputProgress {
                request_id,
                bytes_done,
                bytes_total,
                ..
            } => {
                gradient_worker_client::correlation::deliver_input_progress(
                    &self.jobs.input_waiters,
                    &request_id,
                    bytes_done,
                    bytes_total,
                );
            }
            ServerMessage::FetchInput {
                fetch_id,
                project,
                request,
                ssh_key,
                ssh_host_keys,
                https_git_credentials,
                needs_pure_eval_off,
                hide_other_evaluations,
                ssh_key_scope,
            } => {
                self.on_fetch_input(InputFetchJob {
                    fetch_id,
                    project,
                    request,
                    ssh_key,
                    ssh_key_scope,
                    ssh_host_keys,
                    https_git_credentials,
                    needs_pure_eval_off,
                    hide_other_evaluations,
                });
            }
            ServerMessage::DownloadPendingInputs {
                download_id,
                build,
                pending_input_paths,
            } => {
                self.on_download_pending_inputs(download_id, build, pending_input_paths)
                    .await?;
            }
            ServerMessage::OpenGuestChannel {
                job_id,
                channel_id,
                kind,
                max_unread_output_bytes,
            } => {
                self.on_open_guest_channel(&job_id, channel_id, kind, max_unread_output_bytes)
                    .await;
            }
            ServerMessage::GuestChannelTotalOutputBytesRead { channel_id, total } => {
                self.jobs
                    .registry
                    .lock()
                    .record_guest_channel_total_output_bytes_read(channel_id, total);
            }
            ServerMessage::GuestChannelData { channel_id, data } => {
                self.route_guest_channel(GuestChannelCommand::Data { channel_id, data })
                    .await;
            }
            ServerMessage::GuestChannelResize {
                channel_id,
                cols,
                rows,
            } => {
                self.route_guest_channel(GuestChannelCommand::Resize {
                    channel_id,
                    cols,
                    rows,
                })
                .await;
            }
            ServerMessage::CloseGuestChannel { channel_id } => {
                self.route_guest_channel(GuestChannelCommand::Close { channel_id })
                    .await;
            }
            ServerMessage::ExecKeepVmRunning {
                job_id,
                keep_vm_running,
            } => {
                let registry = self.jobs.registry.lock();
                if !registry.keep_vm_running(&job_id, keep_vm_running) {
                    debug!(%job_id, "the keep VM running switch for no running exec job was dropped");
                }
            }
            ServerMessage::SetJobLogPaused {
                job_id,
                hold_logs_back,
            } => {
                self.jobs.set_job_log_paused(&job_id, hold_logs_back);
            }
            ServerMessage::JobUpdateAcknowledged {
                job_id,
                update_number,
            } => {
                if !self
                    .jobs
                    .writer
                    .remove_acknowledged_job_update(update_number)
                {
                    debug!(%job_id, update_number, "the acknowledged job update is not kept any more");
                }
            }
            ServerMessage::StopJobAtPhaseEnd { job_id } => {
                let registry = self.jobs.registry.lock();
                if !registry.stop_at_phase_end(&job_id) {
                    debug!(%job_id, "the stop at the phase end for no running exec job was dropped");
                }
            }
        }
        Ok(())
    }

    async fn on_open_guest_channel(
        &self,
        job_id: &str,
        channel_id: u64,
        kind: GuestChannelKind,
        max_unread_output_bytes: Option<u64>,
    ) {
        let delivery = self.jobs.registry.lock().open_guest_channel(
            job_id,
            channel_id,
            kind,
            max_unread_output_bytes,
        );
        match delivery {
            GuestCommandDelivery::Delivered => {}
            GuestCommandDelivery::NoRunningJob => {
                self.report_closed_guest_channel(channel_id, "the exec job is not running")
                    .await;
            }
            GuestCommandDelivery::QueueFull { channel_id } => {
                self.report_closed_guest_channel(channel_id, GUEST_CHANNEL_QUEUE_FULL)
                    .await;
            }
        }
    }

    async fn route_guest_channel(&self, command: GuestChannelCommand) {
        let delivery = self.jobs.registry.lock().route_guest_channel(command);
        match delivery {
            GuestCommandDelivery::Delivered => {}
            GuestCommandDelivery::NoRunningJob => {
                debug!("a guest channel frame for no running exec job was dropped");
            }
            GuestCommandDelivery::QueueFull { channel_id } => {
                self.report_closed_guest_channel(channel_id, GUEST_CHANNEL_QUEUE_FULL)
                    .await;
            }
        }
    }

    async fn report_closed_guest_channel(&self, channel_id: u64, message: &str) {
        let closed = ClientMessage::CloseGuestChannel {
            channel_id,
            exit_code: None,
            message: Some(message.to_owned()),
        };
        if let Err(e) = self.jobs.writer.send_now(closed).await {
            debug!(channel_id, error = %e, "guest channel close not sent");
        }
    }

    async fn on_job_done(&mut self, job_id: String, result: Result<()>) -> Result<()> {
        let job = self
            .jobs
            .registry
            .lock()
            .finish(&job_id)
            .expect("a job task is registered before it is spawned");
        if let Some(attempt) = &job.cluster {
            self.channels.close(attempt);
        }
        self.jobs.forget_job(&job_id);
        job.log.remove();
        if job.awaits_inputs_commit() {
            debug!(%job_id, "job stopped before its inputs were committed; the server holds no claim to report to");
            return Ok(());
        }

        if let Some(error) = return_job_error(&result) {
            warn!(%job_id, %error, "rejecting assigned job");
            self.jobs
                .writer
                .send(ClientMessage::AssignJobResponse {
                    job_id,
                    accepted: false,
                    reason: Some(error.to_string()),
                    endpoint: None,
                    job_limit_exceeded: false,
                })
                .await?;
            return Ok(());
        }

        let completed_kind = job.kind;
        let assignment_id = job.assignment_id.get();
        let dropped_spans = job.timeline.dropped();
        let TimelineSnapshot { spans, elapsed_ms } = job.timeline.snapshot();

        if dropped_spans > 0 {
            debug!(%job_id, dropped_spans, "phase timeline hit its span cap");
        }

        match result {
            Ok(()) => {
                info!(%job_id, phases = spans.len(), "job completed");
                let completed = ClientMessage::JobCompleted {
                    job_id,
                    assignment_id,
                    spans,
                    elapsed_ms,
                };
                self.jobs
                    .send_final_report(completed_kind.clone(), completed)
                    .await;
            }
            Err(e) => {
                let failed = self.failure_report(job_id, assignment_id, &e, spans, elapsed_ms);
                self.jobs.send_final_report(completed_kind, failed).await;
            }
        }

        self.stop_warm_guests_once_idle();
        Ok(())
    }

    fn failure_report(
        &self,
        job_id: String,
        assignment_id: String,
        e: &anyhow::Error,
        spans: Vec<JobPhaseSpan>,
        elapsed_ms: u64,
    ) -> ClientMessage {
        let (kind, missing_paths) = crate::executor::failure::wire_failure(e);
        let kind = failure_kind_reported_to_server(kind, self.stopping);

        let error = match kind {
            BuildFailureKind::Canceled => {
                info!(%job_id, phases = spans.len(), "job stopped; reported as canceled");
                "the worker stopped before the job finished".to_owned()
            }
            _ => {
                let error = format!("{e:#}");
                error!(%job_id, %error, ?kind, phases = spans.len(), "job failed");
                redact_and_truncate(&error)
            }
        };
        ClientMessage::JobFailed {
            job_id,
            assignment_id,
            error,
            kind,
            missing_paths,
            spans,
            elapsed_ms,
            metrics: crate::executor::failure::failure_metrics(e),
        }
    }

    async fn check_disk_space(&mut self) -> Result<()> {
        let mut read = self.running_disk_space_read.take().unwrap_or_else(|| {
            let base_dir = self.config.base_dir.clone();
            tokio::task::spawn_blocking(move || {
                crate::metrics::read_worker_disk_space(Path::new("/nix/store"), &base_dir)
            })
        });
        let Ok(disk_space) = tokio::time::timeout(MAX_FREE_DISK_SPACE_READ_WAIT, &mut read).await
        else {
            warn!("Free disk space reads take too long. The last known value is still in use.");
            self.running_disk_space_read = Some(read);
            return Ok(());
        };
        let disk_space = disk_space.unwrap_or_default();
        let nearly_full = |disk: Option<WorkerDiskSpace>| disk.is_some_and(|disk| disk.nearly_full);
        match (nearly_full(self.disk_space), nearly_full(disk_space)) {
            (false, true) => warn!(
                ?disk_space,
                "This worker's disk is almost full. No new jobs go to the worker until free space is available again."
            ),
            (true, false) => info!(
                ?disk_space,
                "Enough free space is available again on the disk of this worker. The worker can accept new jobs."
            ),
            _ => {}
        }
        self.disk_space = disk_space;
        if nearly_full(disk_space) {
            self.drop_early_downloads().await?;
        }
        Ok(())
    }

    async fn drop_early_downloads(&mut self) -> Result<()> {
        for download_id in self.early_downloads.stop_all() {
            self.jobs.forget_job(&download_id);
            self.writer
                .send(ClientMessage::EarlyInputsDropped { download_id })
                .await?;
        }
        Ok(())
    }

    /// A failed send is ending the session.
    /// The control lane is only staying full past its timeout when the peer has stopped reading.
    /// A peer that stalled without closing is never ending the read half.
    /// Warning and carrying on left the worker building jobs it could no longer report.
    async fn on_heartbeat(&mut self) -> Result<()> {
        self.check_disk_space().await?;
        send_live_metrics(
            &self.writer,
            self.config.system.clone(),
            self.config.build.cgroup.clone(),
            self.config.exit_limits(),
            self.executor.exec_inventory(),
            self.disk_space,
        );
        let expired = self.holds.expired(std::time::Instant::now());
        self.report_released(expired, "cluster start timed out")
            .await?;
        self.hourly_store_bloom_filter_resend_scheduler
            .start_rebuild_and_send_if_due_and_not_running(&self.executor.store, &self.writer);
        self.clear_unanswered_requests();
        Ok(())
    }

    async fn on_assign_job(
        &mut self,
        job_id: String,
        assignment_id: String,
        job: Job,
        cluster: Option<ClusterMembership>,
        credentials: JobCredentials,
        uncommitted_input_paths: Vec<String>,
    ) -> Result<()> {
        let kind = job.worker_kind();
        self.clear_unanswered_request(&kind);
        let readoption = self.jobs.registry.lock().readopt(&job_id, &assignment_id);
        match readoption {
            Readoption::Readopted => {
                warn!(%job_id, dispatch = %assignment_id, "job assigned again while still running; reporting under the new dispatch id");
                self.writer
                    .send(ClientMessage::AssignJobResponse {
                        job_id,
                        accepted: true,
                        reason: None,
                        endpoint: None,
                        job_limit_exceeded: false,
                    })
                    .await?;
                return Ok(());
            }
            Readoption::Aborting => {
                warn!(%job_id, dispatch = %assignment_id, "rejecting assigned job - its aborted run has not stopped yet");
                self.writer
                    .send(ClientMessage::AssignJobResponse {
                        job_id,
                        accepted: false,
                        reason: Some("an aborted run of this job is still stopping".to_owned()),
                        endpoint: None,
                        job_limit_exceeded: false,
                    })
                    .await?;
                return Ok(());
            }
            Readoption::NotRunning => {}
        }

        if self.draining {
            warn!(%job_id, "rejecting assigned job - draining");
            return self
                .reject_job_at_limit(job_id, &kind, "worker is draining".to_owned())
                .await;
        }

        let occupied = self.occupied(kind.clone());
        let own_demand = (!self.speaks_job_limits()).then_some(1);
        let split_evaluation_member = kind == JobKind::Flake && cluster.is_some();
        if uncommitted_input_paths.is_empty()
            && let Err(limit) = self.session_slots.try_reserve_job_slot(
                &kind,
                occupied,
                own_demand,
                split_evaluation_member,
            )
        {
            warn!(%job_id, ?kind, occupied, limit, "rejecting assigned job - at capacity");
            return self
                .reject_job_at_limit(job_id, &kind, format!("at capacity ({occupied}/{limit})"))
                .await;
        }

        if let Some(membership) = cluster {
            let attempt = membership.attempt.clone();
            #[cfg(feature = "exec")]
            let address = match self.member_address(&job) {
                Ok(address) => address,
                Err(reason) => {
                    warn!(%job_id, %attempt, %reason, "rejecting cluster member");
                    self.writer
                        .send(ClientMessage::AssignJobResponse {
                            job_id,
                            accepted: false,
                            reason: Some(reason),
                            endpoint: None,
                            job_limit_exceeded: false,
                        })
                        .await?;
                    return Ok(());
                }
            };
            #[cfg(feature = "exec")]
            let endpoint = address.as_ref().map(AddressLease::address);
            #[cfg(not(feature = "exec"))]
            let endpoint = None;
            let held = HeldJob {
                job_id: job_id.clone(),
                assignment_id,
                job,
                kind: kind.clone(),
                credentials,
                #[cfg(feature = "exec")]
                address,
            };
            let accepted = self.holds.hold(membership, held, std::time::Instant::now());
            info!(%job_id, %attempt, accepted, ?endpoint, "cluster member assigned - holding its slot");
            return self
                .writer
                .send(ClientMessage::AssignJobResponse {
                    job_id,
                    accepted,
                    reason: (!accepted)
                        .then(|| "already holds a member of this cluster attempt".to_owned()),
                    endpoint: endpoint.filter(|_| accepted),
                    job_limit_exceeded: false,
                })
                .await;
        }

        info!(%job_id, ?kind, "job assigned - accepting");
        self.writer
            .send(ClientMessage::AssignJobResponse {
                job_id: job_id.clone(),
                accepted: true,
                reason: None,
                endpoint: None,
                job_limit_exceeded: false,
            })
            .await?;

        self.spawn_job(
            job_id.clone(),
            kind,
            assignment_id,
            job,
            None,
            None,
            None,
            credentials,
            uncommitted_input_paths,
        );

        Ok(())
    }

    async fn reject_job_at_limit(
        &mut self,
        job_id: String,
        kind: &JobKind,
        reason: String,
    ) -> Result<()> {
        self.last_sent_job_limits[job_kind_index(kind)] = None;
        if self.speaks_job_limits() {
            self.send_job_limit_for_changed_kinds().await?;
        }
        self.writer
            .send(ClientMessage::AssignJobResponse {
                job_id,
                accepted: false,
                reason: Some(reason),
                endpoint: None,
                job_limit_exceeded: true,
            })
            .await
    }

    #[cfg(feature = "exec")]
    fn member_address(&self, job: &Job) -> Result<Option<AddressLease>, String> {
        let Job::Exec(_) = job else {
            return Ok(None);
        };
        let host = self
            .executor
            .exec
            .as_deref()
            .ok_or("this worker runs no exec jobs")?;
        let vm = host.vm_resources().ok_or(
            "This worker can run exec jobs without VMs. Cluster members lack guest addresses.",
        )?;
        lease_guest_address(vm).map(Some).map_err(|e| e.to_string())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "arg-heavy; refactor tracked in #503"
    )]
    fn spawn_job(
        &mut self,
        job_id: String,
        kind: JobKind,
        assignment_id: String,
        job: Job,
        cluster: Option<String>,
        split: Option<SplitMember>,
        exec_member: Option<ClusterStart>,
        credentials: JobCredentials,
        uncommitted_input_paths: Vec<String>,
    ) {
        let registered = self.jobs.register(
            job_id.clone(),
            kind,
            assignment_id,
            cluster,
            !uncommitted_input_paths.is_empty(),
        );
        let early_inputs = registered
            .committed_inputs
            .map(|committed| EarlyBuildInputs {
                uncommitted_input_paths,
                committed,
            });
        let executor = self.executor.clone();
        let mut updater = self.jobs.updater(
            job_id.clone(),
            registered.assignment_id,
            registered.timeline,
            registered.log.clone(),
            Some(Arc::clone(&executor.store)),
        );
        let (log, abort, done_tx) = (registered.log, registered.abort, registered.done_tx);
        let awaiting_inputs_commit = registered.awaiting_inputs_commit;
        let abort_of_failed_job = abort.clone();
        let exec_inbox = registered.exec_inbox;
        let writer = self.jobs.writer.clone();
        let jobs = Arc::downgrade(&self.jobs);
        let build_id = job.build_spec().map(|build| build.build_id.clone());

        #[expect(
            clippy::disallowed_methods,
            reason = "reports back on done_tx and aborts through the registry"
        )]
        tokio::spawn(async move {
            let mut result = run_job_catching_panic(run_job(
                executor,
                job,
                &mut updater,
                &credentials,
                abort,
                split,
                exec_inbox,
                exec_member,
                early_inputs,
                awaiting_inputs_commit.clone(),
            ))
            .await;
            if let Some(jobs) = jobs.upgrade() {
                result = jobs
                    .enforce_job_return_limit(&updater, build_id, result)
                    .await;
            }
            if wait_until_assignment_confirmed_or_aborted(
                awaiting_inputs_commit,
                abort_of_failed_job,
            )
            .await
                && return_job_error(&result).is_none()
            {
                log.release_hold_and_upload(&writer);
            } else {
                log.discard_buffered_log().await;
            }
            if let Some(jobs) = jobs.upgrade() {
                jobs.mark_work_ended(&job_id);
            }
            report_when_drained(log, &writer, done_tx, (job_id, result)).await;
        });
    }

    fn on_fetch_input(&mut self, fetch: InputFetchJob) {
        let updater = self.jobs.updater(
            fetch.fetch_id.clone(),
            AssignmentHandle::new(String::new()),
            JobTimeline::new(),
            self.jobs.log(&fetch.fetch_id),
            Some(Arc::clone(&self.executor.store)),
        );
        let downloader = Arc::clone(&self.downloader);
        let writer = self.writer.clone();
        let binpath_ssh = self.executor.binpath_ssh.clone();
        let http_client_for_user_urls = self.jobs.http_client_for_user_urls.lock().clone();
        let fetch_id = fetch.fetch_id.clone();
        self.download_abort_handles
            .retain(|_, download| !download.is_finished());
        let download = self.fetches.spawn(async move {
            let fetch_id = fetch.fetch_id.clone();
            let report = UpdaterFetchReport {
                updater,
                session: writer,
            };
            let outcome = fetch_input(
                fetch,
                &*downloader,
                &report,
                &binpath_ssh,
                &http_client_for_user_urls,
            )
            .await;
            report.updater.uploads.forget_job(&fetch_id);
            if let Err(e) = report
                .session
                .send(ClientMessage::InputFetched { fetch_id, outcome })
                .await
            {
                warn!(error = %e, "input fetch answer not sent");
            }
        });
        self.download_abort_handles.insert(fetch_id, download);
    }

    async fn on_download_pending_inputs(
        &mut self,
        download_id: String,
        build: BuildSpec,
        pending_input_paths: Vec<String>,
    ) -> Result<()> {
        if self.draining || self.disk_space.is_some_and(|disk| disk.nearly_full) {
            let refusal = ClientMessage::EarlyInputsDropped { download_id };
            return self.writer.send(refusal).await;
        }
        let store = Arc::clone(&self.executor.store);
        let updater = self.jobs.updater(
            download_id.clone(),
            AssignmentHandle::new(String::new()),
            JobTimeline::new(),
            self.jobs.log(&download_id),
            Some(Arc::clone(&store)),
        );
        self.early_downloads.start(
            updater,
            store,
            self.executor.gcroots.clone(),
            build,
            pending_input_paths,
        );
        Ok(())
    }

    async fn on_start_cluster(&mut self, attempt: String, roster: Vec<ClusterPeer>) -> Result<()> {
        let Some((membership, held)) = self.holds.start(&attempt) else {
            warn!(%attempt, "StartCluster for an attempt this worker does not hold - ignoring");
            return Ok(());
        };
        info!(%attempt, job_id = %held.job_id, peers = roster.len(), ?roster, "cluster started - running the held member");
        let split = SplitMember::of_role(&membership.role);
        let me = ClusterAddress {
            role: membership.role,
            index: membership.index,
        };
        self.channels.open(&attempt, me, roster);
        #[cfg(not(feature = "exec"))]
        let exec_member = None;
        #[cfg(feature = "exec")]
        let exec_member = held.address.and_then(|address| {
            let inbox = self.channels.take(&attempt)?;
            Some(ClusterStart {
                attempt_id: attempt.clone(),
                inbox,
                address,
            })
        });
        self.spawn_job(
            held.job_id,
            held.kind,
            held.assignment_id,
            held.job,
            Some(attempt),
            split,
            exec_member,
            held.credentials,
            Vec::new(),
        );

        Ok(())
    }

    async fn on_abort_cluster(&mut self, attempt: String, reason: String) -> Result<()> {
        let held = self.holds.drop_attempt(&attempt);
        let running = self.jobs.registry.lock().abort_attempt(&attempt);
        self.channels.close(&attempt);
        warn!(%attempt, %reason, held = held.is_some(), running, "cluster attempt aborted by server");
        Ok(())
    }

    async fn report_released(&mut self, released: Vec<HeldJob>, error: &str) -> Result<()> {
        for job in released {
            warn!(job_id = %job.job_id, %error, "releasing a held cluster member");
            self.jobs
                .writer
                .send(ClientMessage::JobFailed {
                    job_id: job.job_id,
                    assignment_id: job.assignment_id,
                    error: error.to_owned(),
                    kind: BuildFailureKind::Aborted,
                    missing_paths: Vec::new(),
                    spans: Vec::new(),
                    elapsed_ms: 0,
                    metrics: None,
                })
                .await?;
        }

        Ok(())
    }

    async fn on_abort_job(&mut self, job_id: String, reason: String) -> Result<()> {
        if self.early_downloads.stop(&job_id) {
            self.jobs.forget_job(&job_id);
            return Ok(());
        }
        warn!(%job_id, %reason, "job aborted by server");
        if let Some(held) = self.holds.drop_job(&job_id) {
            return self.report_released(vec![held], "aborted by server").await;
        }
        if let Some(download) = self.download_abort_handles.remove(&job_id) {
            download.abort();
        } else if !self.jobs.abort_job(&job_id) {
            debug!(%job_id, "abort for a job this worker does not run");
        }
        self.jobs.uploads.cancel_job(&job_id).await;

        Ok(())
    }

    fn on_credential(
        &mut self,
        kind: gradient_wire::messages::CredentialKind,
        data: gradient_types::SecretBytes,
    ) {
        debug!(?kind, "received credential");
        self.credentials.store(kind, data);
    }

    fn take_credentials_for_job_assignment(
        &mut self,
        job_id: &str,
        ssh_key: Option<gradient_types::SecretString>,
        ssh_host_keys: Vec<gradient_wire::messages::GitServerSshHostKey>,
        https_git_credentials: Vec<gradient_sources::HttpsGitCredential>,
    ) -> JobCredentials {
        self.credentials.take_credentials_for_job(
            job_id,
            ssh_key,
            ssh_host_keys,
            https_git_credentials,
        )
    }

    fn on_cache_status(&mut self, query_id: String, cached: Vec<CachedPath>) {
        let count = cached.len();
        if !gradient_worker_client::correlation::deliver_cache_reply(
            &self.jobs.cache_waiters,
            &query_id,
            Ok(cached),
        ) {
            debug!(%query_id, count, "CacheStatus arrived after waiter cleared");
        }
    }

    fn on_cache_error(&mut self, query_id: String, error: CacheQueryError) {
        if !gradient_worker_client::correlation::deliver_cache_reply(
            &self.jobs.cache_waiters,
            &query_id,
            Err(error),
        ) {
            debug!(%query_id, "CacheError arrived after waiter cleared");
        }
    }

    fn on_known_derivations(&mut self, query_id: String, known: Vec<String>) {
        let count = known.len();
        if !gradient_worker_client::correlation::deliver_known_derivations(
            &self.jobs.known_derivation_waiters,
            &query_id,
            known,
        ) {
            debug!(%query_id, count, "KnownDerivations arrived after waiter cleared");
        }
    }

    fn on_import_result(
        &mut self,
        job_id: String,
        request_id: String,
        outcome: gradient_wire::types::ImportOutcome,
    ) {
        if !gradient_worker_client::correlation::deliver_import_result(
            &self.jobs.import_waiters,
            &request_id,
            outcome,
        ) {
            debug!(%job_id, %request_id, "ImportResult arrived after its waiter cleared");
        }
    }

    async fn on_auth_challenge(&mut self, peers: Vec<String>) -> Result<()> {
        if self.side == Side::Inbound {
            bail!("The server opened this connection, so the worker doesn't send tokens.");
        }
        debug!(
            ?peers,
            "mid-connection AuthChallenge - sending AuthResponse"
        );
        let peer_tokens = self.config.peer_tokens()?;
        let tokens = gradient_worker_client::connection::handshake::resolve_tokens_for_challenge(
            &peer_tokens,
            &peers,
        );
        self.writer
            .send(ClientMessage::AuthResponse { tokens })
            .await?;
        Ok(())
    }

    fn on_auth_update(
        &mut self,
        authorized_peers: Vec<String>,
        failed_peers: Vec<gradient_wire::messages::FailedPeer>,
    ) {
        info!(
            authorized = authorized_peers.len(),
            failed = failed_peers.len(),
            "auth updated"
        );
        for fp in &failed_peers {
            warn!(peer_id = %fp.peer_id, reason = %fp.reason, "peer auth failed");
        }
    }
}

fn send_live_metrics(
    writer: &ProtoWriter,
    system: SystemArgs,
    daemon_cgroup: Option<std::path::PathBuf>,
    limits: exit_clock::ExitLimits,
    exec: Option<gradient_wire::types::ExecInventory>,
    disk_space: Option<WorkerDiskSpace>,
) {
    let writer = writer.clone();
    #[expect(
        clippy::disallowed_methods,
        reason = "one sample per heartbeat, never awaited"
    )]
    tokio::spawn(async move {
        let sampled = tokio::task::spawn_blocking(move || {
            (
                crate::metrics::host_dynamic(),
                crate::executor::peak_ram_of_running_builds(daemon_cgroup.as_deref()),
                crate::executor::running_build_samples(daemon_cgroup.as_deref()),
                crate::metrics::read_disk_speed(),
            )
        });
        let (m, build_peak_ram_mb, running_build_cpu_ram_samples, disk_speed_mbps) = match sampled
            .await
        {
            Ok((Some(m), build_peak_ram_mb, running_build_cpu_ram_samples, disk_speed_mbps)) => (
                m,
                build_peak_ram_mb,
                running_build_cpu_ram_samples,
                disk_speed_mbps,
            ),
            Ok((None, ..)) => return,
            Err(e) => {
                debug!(error = %e, "host_dynamic sampling task failed");
                return;
            }
        };
        if let Err(e) = writer
            .send(ClientMessage::WorkerMetrics {
                cpu_usage_pct: m.cpu_usage_pct,
                ram_free_mb: system.ram_to_report(m.ram_free_mb),
                disk_speed_mbps,
                upload_speed_mbps: gradient_worker_client::throughput::UPLOAD.megabits_per_sec(),
                download_speed_mbps: gradient_worker_client::throughput::DOWNLOAD
                    .megabits_per_sec(),
                build_peak_ram_mb,
                lifetime_left_secs: exit_clock::clock()
                    .lifetime_left(&limits, Instant::now())
                    .map(|left| left.as_secs()),
                exec: exec.map(Box::new),
                running_build_cpu_ram_samples,
                disk_space,
            })
            .await
        {
            debug!(error = %e, "heartbeat WorkerMetrics send failed");
        }
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "arg-heavy; refactor tracked in #503"
)]
async fn run_job(
    executor: JobExecutor,
    job: Job,
    updater: &mut JobUpdater,
    credentials: &JobCredentials,
    abort: AbortSignal,
    split: Option<SplitMember>,
    exec_inbox: ExecInbox,
    exec_member: Option<ClusterStart>,
    early_inputs: Option<EarlyBuildInputs>,
    awaiting_inputs_commit: watch::Receiver<bool>,
) -> Result<()> {
    let job_abort = abort.clone();
    match job {
        Job::Flake(flake_job) => {
            let run =
                executor.execute_flake_job(*flake_job, updater, credentials, job_abort, split);
            until_aborted(Box::pin(run), abort).await
        }
        Job::Build(build_job) => {
            let limit = max_build_job_duration(&build_job.build);
            let run =
                executor.execute_compute_job(build_job.into(), updater, job_abort, early_inputs);
            let run = until_aborted(Box::pin(run), abort);
            run_build_job_with_timeout(run, limit, awaiting_inputs_commit).await
        }
        Job::Compute(compute_job) => {
            let limit = max_build_job_duration(&compute_job.build);
            let run = executor.execute_compute_job(compute_job, updater, job_abort, early_inputs);
            let run = until_aborted(Box::pin(run), abort);
            run_build_job_with_timeout(run, limit, awaiting_inputs_commit).await
        }
        Job::Exec(exec_job) => {
            Box::pin(executor.execute_exec_job(
                *exec_job,
                updater,
                credentials,
                abort,
                exec_inbox,
                exec_member,
            ))
            .await
        }
    }
}

fn return_job_error(result: &Result<()>) -> Option<&ReturnJobError> {
    ReturnJobError::find_error_in_chain(result.as_ref().err()?)
}

async fn wait_until_assignment_confirmed_or_aborted(
    mut awaiting_inputs_commit: watch::Receiver<bool>,
    mut abort: AbortSignal,
) -> bool {
    tokio::select! {
        biased;
        committed = awaiting_inputs_commit.wait_for(|awaiting| !awaiting) => committed.is_ok(),
        () = abort.aborted() => false,
    }
}

fn max_build_job_duration(build: &BuildSpec) -> Option<Duration> {
    let builds = if build.compile_cache.is_some() { 2 } else { 1 };
    let timeout = Duration::from_secs(build.timeout_secs?);
    Some(
        timeout
            .saturating_mul(builds)
            .saturating_add(BUILD_JOB_TRANSFER_TIMEOUT_EXTRA),
    )
}

async fn run_build_job_with_timeout(
    run: impl std::future::Future<Output = Result<()>>,
    limit: Option<Duration>,
    mut awaiting_inputs_commit: watch::Receiver<bool>,
) -> Result<()> {
    let Some(limit) = limit else {
        return run.await;
    };
    let time_limit = async {
        let _ = awaiting_inputs_commit.wait_for(|awaiting| !awaiting).await;
        tokio::time::sleep(limit).await;
    };
    tokio::select! {
        biased;
        result = run => result,
        () = time_limit => Err(BuildError::timeout(anyhow!(
            "The job with its downloads and uploads took longer than {} seconds.",
            limit.as_secs()
        ))
        .into()),
    }
}

fn failure_kind_reported_to_server(kind: BuildFailureKind, stopping: bool) -> BuildFailureKind {
    match (kind, stopping) {
        (BuildFailureKind::Aborted | BuildFailureKind::Transient, true) => {
            BuildFailureKind::Canceled
        }
        (kind, _) => kind,
    }
}

fn warm_guests_due_to_stop(server_draining: bool, already_stopped: bool, exec_jobs: u32) -> bool {
    server_draining && !already_stopped && exec_jobs == 0
}

pub(super) async fn until_aborted(
    job: impl std::future::Future<Output = Result<()>>,
    mut abort: AbortSignal,
) -> Result<()> {
    abort.check()?;

    tokio::select! {
        biased;
        result = job => result,
        () = abort.aborted() => abort.check(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::early_build_tests::{
        EarlyBuildTest, build_of_target_with_input, target_output,
    };
    use crate::executor::failure::JobAborted;
    use crate::proto::credentials::parse_allowlist_entries_and_build_http_client;
    use crate::proto::prefetch::multi_nar_tests::{
        B_OUT, BuildReply, C_OUT, SMALL, make_nar_with_cache_metadata,
    };
    use crate::worker::JobSlotCounts;
    use crate::worker::jobs::MAX_JOB_RETURN_COUNT;
    use gradient_test_support::prelude::{MockProtoServer, MockServerConn};
    use gradient_wire::PROTO_VERSIONS;
    use gradient_wire::types::JobUpdateKind;
    use gradient_wire::types::{ComputeJob, ComputeStep};
    use std::sync::atomic::Ordering;

    #[test]
    fn stopping_worker_reports_aborted_and_transient_failures_as_canceled_keeps_permanent_failures_and_does_not_remap_when_not_stopping()
     {
        assert_eq!(
            failure_kind_reported_to_server(BuildFailureKind::Aborted, true),
            BuildFailureKind::Canceled
        );
        assert_eq!(
            failure_kind_reported_to_server(BuildFailureKind::Transient, true),
            BuildFailureKind::Canceled
        );
        assert_eq!(
            failure_kind_reported_to_server(BuildFailureKind::Transient, false),
            BuildFailureKind::Transient
        );
        assert_eq!(
            failure_kind_reported_to_server(BuildFailureKind::Permanent, true),
            BuildFailureKind::Permanent
        );
        assert_eq!(
            failure_kind_reported_to_server(BuildFailureKind::Aborted, false),
            BuildFailureKind::Aborted
        );
    }

    #[tokio::test]
    async fn an_aborted_job_stops_without_reaching_a_checkpoint() {
        let (abort, abort_rx) = AbortSignal::channel();
        abort.send(true).expect("the job listens");

        let err = until_aborted(std::future::pending(), abort_rx)
            .await
            .expect_err("an aborted job fails");

        assert!(
            err.downcast_ref::<JobAborted>().is_some(),
            "reported as an abort, not a failure: {err:#}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_build_job_without_an_end_times_out_one_hour_after_the_limit_of_its_build() {
        let started = tokio::time::Instant::now();
        let build = BuildSpec {
            timeout_secs: Some(600),
            ..BuildSpec::default()
        };

        let error = run_build_job_with_timeout(
            std::future::pending(),
            max_build_job_duration(&build),
            watch::channel(false).1,
        )
        .await
        .unwrap_err();

        assert_eq!(started.elapsed().as_secs(), 600 + 3600);
        assert_eq!(
            error.downcast_ref::<BuildError>().map(|e| e.kind),
            Some(BuildFailureKind::Timeout)
        );
        let slow = async {
            tokio::time::sleep(Duration::from_secs(90_000)).await;
            Ok(())
        };
        let no_limit = max_build_job_duration(&BuildSpec::default());
        let inputs_committed = watch::channel(false).1;
        assert!(
            run_build_job_with_timeout(slow, no_limit, inputs_committed)
                .await
                .is_ok()
        );
    }

    #[test]
    fn job_time_limit_covers_both_builds() {
        let limit = |timeout_secs, compile_cache| {
            max_build_job_duration(&BuildSpec {
                timeout_secs,
                compile_cache,
                ..BuildSpec::default()
            })
        };
        let cache = Some(gradient_wire::types::CompileCache::default());
        assert_eq!(limit(Some(600), None), Some(Duration::from_secs(4200)));
        assert_eq!(
            limit(Some(600), cache.clone()),
            Some(Duration::from_secs(4800))
        );
        assert_eq!(limit(None, cache), None);
    }

    #[tokio::test]
    async fn an_abort_from_the_server_stops_a_running_input_download() {
        struct Endless(tokio::sync::mpsc::UnboundedSender<()>);

        #[async_trait::async_trait]
        impl InputDownloader for Endless {
            async fn download(
                &self,
                _: String,
                _: gradient_eval::nix_eval::EvalMode,
                _: bool,
                _: Vec<(String, String)>,
                _: Option<&str>,
                _: Arc<dyn gradient_eval::pool::DownloadSink>,
            ) -> Result<String> {
                self.0.send(()).unwrap();
                std::future::pending().await
            }
        }

        let (mut state, _server, _slots, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &["127.0.0.0/8".to_owned()],
                *PROTO_VERSIONS.end(),
            )
            .await;
        let (started, mut downloads) = tokio::sync::mpsc::unbounded_channel();
        state.downloader = Arc::new(Endless(started));
        state.on_fetch_input(InputFetchJob {
            hide_other_evaluations: false,
            ssh_key_scope: None,
            fetch_id: "f1".into(),
            project: "p1".into(),
            request: r#"{"builtin":"fetchTarball","args":{"url":"http://127.0.0.1/a.tar.gz"}}"#
                .into(),
            ssh_key: None,
            ssh_host_keys: Vec::new(),
            https_git_credentials: Vec::new(),
            needs_pure_eval_off: false,
        });
        downloads.recv().await.unwrap();

        state
            .on_abort_job("f1".into(), "nobody waits".into())
            .await
            .unwrap();

        let ended = state.fetches.join_next().await.unwrap();
        assert!(ended.unwrap_err().is_cancelled());
        assert!(state.download_abort_handles.is_empty());
    }

    #[test]
    fn warm_guests_stop_once_a_draining_server_has_no_exec_job_left() {
        assert!(warm_guests_due_to_stop(true, false, 0));
        assert!(!warm_guests_due_to_stop(true, false, 1));
        assert!(!warm_guests_due_to_stop(true, true, 0));
        assert!(!warm_guests_due_to_stop(false, false, 0));
    }

    #[tokio::test]
    async fn a_job_nobody_aborts_reports_its_own_result() {
        let (_abort, abort_rx) = AbortSignal::channel();

        let result = until_aborted(async { Err(anyhow::anyhow!("nix failed")) }, abort_rx).await;

        assert_eq!(
            format!("{:#}", result.expect_err("its own error")),
            "nix failed"
        );
    }

    struct StalledDownloader;

    #[async_trait::async_trait]
    impl InputDownloader for StalledDownloader {
        async fn download(
            &self,
            _request: String,
            _eval_mode: gradient_eval::nix_eval::EvalMode,
            _hide_other_evaluations: bool,
            _git_subprocess_environment: Vec<(String, String)>,
            _project_with_credentials: Option<&str>,
            _sink: Arc<dyn gradient_eval::pool::DownloadSink>,
        ) -> Result<String> {
            std::future::pending().await
        }
    }

    struct OfflineDownloader;

    #[async_trait::async_trait]
    impl InputDownloader for OfflineDownloader {
        async fn download(
            &self,
            _request: String,
            _eval_mode: gradient_eval::nix_eval::EvalMode,
            _hide_other_evaluations: bool,
            _git_subprocess_environment: Vec<(String, String)>,
            _project_with_credentials: Option<&str>,
            _sink: Arc<dyn gradient_eval::pool::DownloadSink>,
        ) -> Result<String> {
            Err(anyhow::anyhow!("offline"))
        }
    }

    async fn start_fake_protocol_server_connect_worker_and_make_message_loop_state(
        user_url_destination_allowlist: &[String],
        max_protocol_version: u16,
    ) -> (
        MessageLoopState,
        MockServerConn,
        Arc<JobSlotCounts>,
        tempfile::TempDir,
    ) {
        let server = MockProtoServer::bind().await;
        let (server_conn, conn) = tokio::join!(
            server.accept_worker_websocket_with_max_protocol_version(max_protocol_version),
            gradient_worker_client::connection::ProtoConnection::open(server.url())
        );
        let (writer, _reader, _flush) = conn.unwrap().split();
        let gcroots = tempfile::tempdir().unwrap();
        let config = WorkerConfig {
            base_dir: gcroots.path().to_owned(),
            ..WorkerConfig::default()
        };
        let executor = super::super::test_executor(gcroots.path());
        let slot_counts = JobSlotCounts::new(
            1,
            config.build.max_concurrent.get(),
            executor.max_exec_jobs(),
        );
        let session_slots = slot_counts.register_session();
        let jobs = Arc::new(WorkerJobs::new(&config, session_slots.usage()));
        let state = MessageLoopState::new(
            writer,
            Side::Outbound,
            &jobs,
            session_slots,
            config,
            executor,
            parse_allowlist_entries_and_build_http_client(user_url_destination_allowlist).unwrap(),
        );
        (state, server_conn, slot_counts, gcroots)
    }

    async fn read_messages_until_end_marker(
        state: &MessageLoopState,
        server: &mut MockServerConn,
    ) -> Vec<ClientMessage> {
        let end_marker = ClientMessage::RunningJobs {
            assignments: Vec::new(),
        };
        state.writer.send(end_marker.clone()).await.unwrap();
        let mut messages = Vec::new();
        loop {
            let message = server.recv().await.unwrap();
            if message == end_marker {
                return messages;
            }
            messages.push(message);
        }
    }

    fn build_job_assignment_message(job_id: &str) -> ServerMessage {
        ServerMessage::AssignJob {
            job_id: job_id.to_owned(),
            assignment_id: format!("dispatch-{job_id}"),
            job: Job::Build(gradient_wire::messages::BuildJob {
                build: Default::default(),
                requirement: Default::default(),
            }),
            cluster: None,
            ssh_key: None,
            ssh_host_keys: Vec::new(),
            https_git_credentials: Vec::new(),
            uncommitted_input_paths: Vec::new(),
            git_credential_scope: None,
        }
    }

    fn connect_job_limits(state: &MessageLoopState, build: u32) -> Vec<ClientMessage> {
        vec![
            ClientMessage::JobLimit {
                kind: JobKind::Flake,
                limit: 1,
            },
            ClientMessage::JobLimit {
                kind: JobKind::Build,
                limit: build,
            },
            ClientMessage::JobLimit {
                kind: JobKind::Exec,
                limit: state.executor.max_exec_jobs(),
            },
        ]
    }

    fn request_job_kinds(messages: Vec<ClientMessage>) -> Vec<JobKind> {
        messages
            .into_iter()
            .filter_map(|message| match message {
                ClientMessage::RequestJob { kind } => Some(kind),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn only_a_server_the_worker_connected_to_receives_its_tokens() {
        for (side, receives_tokens) in [(Side::Outbound, true), (Side::Inbound, false)] {
            let (mut state, mut server, _slot_counts, _gcroots) =
                start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                    &[],
                    *PROTO_VERSIONS.end(),
                )
                .await;
            state.side = side;
            state.config.peers = Some(format!("*:{}", "a".repeat(64)));

            let answered = state
                .route(ServerMessage::AuthChallenge {
                    peers: vec!["peer-1".to_owned()],
                })
                .await;

            assert_eq!(answered.is_ok(), receives_tokens, "{side:?}");
            let sent = read_messages_until_end_marker(&state, &mut server).await;
            assert_eq!(!sent.is_empty(), receives_tokens, "{side:?}: {sent:?}");
        }
    }

    #[tokio::test]
    async fn an_abort_job_ends_a_job_waiting_for_its_inputs_without_a_report() {
        let (mut state, _server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        let waiting = state.jobs.register(
            "build:b1".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            None,
            true,
        );

        state
            .route(ServerMessage::AbortJob {
                job_id: "build:b1".to_owned(),
                reason: "canceled".to_owned(),
            })
            .await
            .unwrap();
        assert!(waiting.abort.is_aborted());
        state
            .on_job_done(
                "build:b1".to_owned(),
                Err(JobAborted("build aborted by server".to_owned()).into()),
            )
            .await
            .unwrap();

        assert_eq!(
            state.jobs.writer.queued_final_reports(),
            Vec::<String>::new()
        );
        assert!(!state.jobs.registry.lock().runs("build:b1"));
        assert!(state.jobs.running_assignments().is_empty());
    }

    #[tokio::test]
    async fn a_job_failing_before_its_inputs_are_committed_gets_reported_after_the_commit() {
        let (mut state, _server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        let failed = state.jobs.register(
            "build:b1".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            None,
            true,
        );
        drop(failed.committed_inputs);
        let mut confirmed = Box::pin(wait_until_assignment_confirmed_or_aborted(
            failed.awaiting_inputs_commit,
            failed.abort,
        ));
        assert!(futures::poll!(confirmed.as_mut()).is_pending());

        state
            .route(ServerMessage::InputsCommitted {
                job_id: "build:b1".to_owned(),
                paths: Vec::new(),
            })
            .await
            .unwrap();
        assert!(futures::poll!(confirmed.as_mut()).is_ready());
        state
            .on_job_done("build:b1".to_owned(), Err(anyhow!("the job panicked")))
            .await
            .unwrap();

        assert_eq!(
            state.jobs.writer.queued_final_reports(),
            vec!["dispatch-1".to_owned()]
        );
    }

    #[tokio::test]
    async fn the_server_receives_the_error_of_a_failed_job_without_the_login() {
        let (mut state, mut server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        let _failed = state.jobs.register(
            "eval:e1".to_owned(),
            JobKind::Flake,
            "dispatch-1".to_owned(),
            None,
            false,
        );
        let writer = state.writer.clone();
        state.jobs.writer.attach(writer).await.unwrap();
        let cause = anyhow!("unable to download 'https://me:SEC/RET@h/r?token=SECRET': 403");

        state
            .on_job_done("eval:e1".to_owned(), Err(cause.context("lock inputs")))
            .await
            .unwrap();

        let report = server.recv().await.unwrap();
        let ClientMessage::JobFailed { error, .. } = report else {
            panic!("expected the error of the job, got {report:?}");
        };
        assert_eq!(error, "lock inputs: unable to download 'https://h/r': 403");
    }

    #[tokio::test]
    async fn an_abort_ends_the_wait_of_a_failed_job_for_its_inputs_commit() {
        let (state, _server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        let failed = state.jobs.register(
            "build:b1".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            None,
            true,
        );
        state.jobs.abort_job("build:b1");

        tokio::time::timeout(
            Duration::from_secs(5),
            wait_until_assignment_confirmed_or_aborted(failed.awaiting_inputs_commit, failed.abort),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_hanging_disk_space_read_keeps_the_last_value_and_is_not_started_twice() {
        let (mut state, _server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        let last_value = Some(WorkerDiskSpace {
            nearly_full: true,
            ..WorkerDiskSpace::default()
        });
        state.disk_space = last_value;
        #[expect(clippy::disallowed_methods, reason = "ends with the test runtime")]
        let hanging = tokio::spawn(std::future::pending());
        let id = hanging.id();
        state.running_disk_space_read = Some(hanging);

        state.check_disk_space().await.unwrap();

        assert_eq!(state.disk_space, last_value);
        assert_eq!(
            state.running_disk_space_read.map(|read| read.id()),
            Some(id)
        );
    }

    #[tokio::test]
    async fn a_waiting_job_reassigned_after_a_reconnect_is_turned_away_until_its_old_task_stops() {
        let (mut state, mut server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        state
            .jobs
            .start_session(state.writer.clone())
            .await
            .unwrap();
        let waiting = state.jobs.register(
            "build:b1".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            None,
            true,
        );

        state.jobs.end_session();
        state
            .route(build_job_assignment_message("build:b1"))
            .await
            .unwrap();
        state
            .on_job_done(
                "build:b1".to_owned(),
                Err(JobAborted("build aborted by server".to_owned()).into()),
            )
            .await
            .unwrap();

        assert!(waiting.abort.is_aborted());
        assert_eq!(
            read_messages_until_end_marker(&state, &mut server).await,
            vec![ClientMessage::AssignJobResponse {
                job_id: "build:b1".to_owned(),
                accepted: false,
                reason: Some("an aborted run of this job is still stopping".to_owned()),
                endpoint: None,
                job_limit_exceeded: false,
            }]
        );
        assert_eq!(
            state.jobs.writer.queued_final_reports(),
            Vec::<String>::new()
        );
        assert!(!state.jobs.registry.lock().runs("build:b1"));
    }

    #[tokio::test]
    async fn ack_and_abort_during_resend() {
        const UPDATES: u64 = 64;
        let (mut state, _first_server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        let server = MockProtoServer::bind().await;
        let (mut server, connection) = tokio::join!(
            server.accept_worker_websocket_with_max_protocol_version(*PROTO_VERSIONS.end()),
            gradient_worker_client::connection::ProtoConnection::open(server.url())
        );
        let (writer, mut reader, _flush) = connection.unwrap().split();
        state.writer = writer;
        for _ in 0..UPDATES {
            let update = JobUpdateKind::FetchResult {
                flake_source: Some("x".repeat(1024 * 1024)),
                flake_generated: false,
                nix_channel_pins: Vec::new(),
            };
            state
                .jobs
                .writer
                .send_job_update_until_acknowledged("eval:2", "dispatch-2".to_owned(), update)
                .await
                .unwrap();
        }
        let running = state.jobs.register(
            "eval:1".to_owned(),
            JobKind::Flake,
            "dispatch-1".to_owned(),
            None,
            false,
        );

        let mut session_start = Box::pin(state.start_session(&mut reader));
        for message in [
            ServerMessage::JobUpdateAcknowledged {
                job_id: "eval:2".to_owned(),
                update_number: UPDATES,
            },
            ServerMessage::AbortJob {
                job_id: "eval:1".to_owned(),
                reason: "canceled".to_owned(),
            },
        ] {
            server.send(message).await.unwrap();
        }
        let aborted = async {
            while !running.abort.is_aborted() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            _ = &mut session_start => panic!("the server reads nothing yet"),
            aborted = tokio::time::timeout(Duration::from_secs(20), aborted) => {
                aborted.expect("the worker handles the abort during the resend");
            }
        }

        let resent = async {
            let mut numbers = Vec::new();
            while numbers.len() < usize::try_from(UPDATES).unwrap() - 1 {
                if let ClientMessage::JobUpdate { update_number, .. } = server.recv().await.unwrap()
                {
                    numbers.push(update_number);
                }
            }
            numbers
        };
        let (session, numbers) = tokio::join!(&mut session_start, resent);
        drop(session_start);
        assert_ne!(session.unwrap(), NO_JOB_SESSION);
        assert_eq!(numbers, (1..UPDATES).collect::<Vec<_>>());
        let later = read_messages_until_end_marker(&state, &mut server).await;
        assert!(
            !later
                .iter()
                .any(|message| matches!(message, ClientMessage::JobUpdate { .. })),
            "the acknowledged update is not resent"
        );
    }

    #[tokio::test]
    async fn an_input_fetch_runs_while_the_eval_pool_is_full() {
        let (mut state, mut server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        state.downloader = Arc::new(OfflineDownloader);
        let _running = state.jobs.register(
            "eval:e1".to_owned(),
            JobKind::Flake,
            "dispatch-1".to_owned(),
            None,
            false,
        );
        assert_eq!(state.occupied(JobKind::Flake), 1);

        state
            .route(ServerMessage::FetchInput {
                fetch_id: "f1".into(),
                project: "p1".into(),
                request:
                    r#"{"builtin":"fetchTree","args":{"type":"git","url":"https://1.1.1.1/r"}}"#
                        .into(),
                ssh_key: None,
                ssh_host_keys: Vec::new(),
                https_git_credentials: Vec::new(),
                needs_pure_eval_off: false,
                hide_other_evaluations: false,
                ssh_key_scope: None,
            })
            .await
            .unwrap();

        let sent = tokio::time::timeout(std::time::Duration::from_secs(5), server.recv())
            .await
            .expect("the fetch answers while every eval slot is taken")
            .unwrap();
        assert_eq!(
            sent,
            ClientMessage::InputFetched {
                fetch_id: "f1".into(),
                outcome: gradient_wire::types::InputOutcome::Failed {
                    message: crate::executor::input_fetch::InputFetchFailureReason::Other
                        .to_string()
                },
            }
        );
    }

    #[tokio::test]
    async fn a_worker_with_an_almost_full_disk_takes_no_jobs_until_space_is_free() {
        let (mut state, mut server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        let disk_space = |nearly_full| {
            Some(WorkerDiskSpace {
                nearly_full,
                ..WorkerDiskSpace::default()
            })
        };
        let connected = connect_job_limits(&state, state.config.build.max_concurrent.get());
        let limits_sent = |messages: Vec<ClientMessage>| {
            messages
                .into_iter()
                .filter(|message| matches!(message, ClientMessage::JobLimit { .. }))
                .collect::<Vec<_>>()
        };

        state.disk_space = disk_space(false);
        state.send_changed_job_limits().await.unwrap();
        assert_eq!(
            limits_sent(read_messages_until_end_marker(&state, &mut server).await),
            connected
        );

        state.disk_space = disk_space(true);
        state.send_changed_job_limits().await.unwrap();
        let stopped = limits_sent(read_messages_until_end_marker(&state, &mut server).await);
        assert!(!stopped.is_empty());
        assert!(
            stopped
                .iter()
                .all(|message| matches!(message, ClientMessage::JobLimit { limit: 0, .. }))
        );
    }

    fn download_request(download_id: &str) -> ServerMessage {
        ServerMessage::DownloadPendingInputs {
            download_id: download_id.to_owned(),
            build: BuildSpec::default(),
            pending_input_paths: Vec::new(),
        }
    }

    async fn read_dropped_early_downloads(
        state: &MessageLoopState,
        server: &mut MockServerConn,
    ) -> Vec<String> {
        let messages = read_messages_until_end_marker(state, server).await;
        let mut dropped: Vec<String> = messages
            .into_iter()
            .filter_map(|message| match message {
                ClientMessage::EarlyInputsDropped { download_id } => Some(download_id),
                _ => None,
            })
            .collect();
        dropped.sort();
        dropped
    }

    #[tokio::test]
    async fn the_server_learns_about_every_dropped_early_download() {
        let nearly_full = Some(WorkerDiskSpace {
            nearly_full: true,
            ..WorkerDiskSpace::default()
        });
        for drains in [true, false] {
            let (mut state, mut server, _slot_counts, _gcroots) =
                start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                    &[],
                    *PROTO_VERSIONS.end(),
                )
                .await;
            for download_id in ["early-1", "early-2"] {
                state.route(download_request(download_id)).await.unwrap();
            }
            assert!(
                read_dropped_early_downloads(&state, &mut server)
                    .await
                    .is_empty()
            );

            if drains {
                state.begin_drain().await.unwrap();
            } else {
                state.running_disk_space_read =
                    Some(tokio::task::spawn_blocking(move || nearly_full));
                state.check_disk_space().await.unwrap();
            }
            assert_eq!(
                read_dropped_early_downloads(&state, &mut server).await,
                ["early-1", "early-2"]
            );

            state.route(download_request("early-3")).await.unwrap();
            assert_eq!(
                read_dropped_early_downloads(&state, &mut server).await,
                ["early-3"],
                "a refused request counts as dropped"
            );
        }
    }

    #[tokio::test]
    async fn an_ended_input_fetch_requests_a_build_job_for_the_freed_slot() {
        let (mut state, mut server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                JOB_LIMITS_SINCE - 1,
            )
            .await;
        state.downloader = Arc::new(OfflineDownloader);
        let max_build = state.config.build.max_concurrent.get();
        for n in 1..max_build {
            let _running = state.jobs.register(
                format!("build:b{n}"),
                JobKind::Build,
                format!("dispatch-{n}"),
                None,
                false,
            );
        }
        state
            .route(ServerMessage::FetchInput {
                fetch_id: "f1".into(),
                project: "p1".into(),
                request:
                    r#"{"builtin":"fetchTree","args":{"type":"github","owner":"o","repo":"r"}}"#
                        .into(),
                ssh_key: None,
                ssh_host_keys: Vec::new(),
                https_git_credentials: Vec::new(),
                needs_pure_eval_off: false,
                hide_other_evaluations: false,
                ssh_key_scope: None,
            })
            .await
            .unwrap();
        state.send_changed_job_limits().await.unwrap();
        assert_eq!(
            request_job_kinds(read_messages_until_end_marker(&state, &mut server).await),
            vec![JobKind::Flake],
            "the running fetch takes the last build slot"
        );

        state.on_heartbeat().await.unwrap();
        state.fetches.join_next().await;
        state.send_changed_job_limits().await.unwrap();

        assert_eq!(
            request_job_kinds(read_messages_until_end_marker(&state, &mut server).await),
            vec![JobKind::Flake, JobKind::Build]
        );
    }

    #[tokio::test]
    async fn test_two_job_assignments_get_session_git_connection_allowlist() {
        let session_allowlist = vec!["10.0.0.0/8".to_owned(), "git.internal".to_owned()];
        let (mut state, _server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &session_allowlist,
                *PROTO_VERSIONS.end(),
            )
            .await;

        let eval =
            state.take_credentials_for_job_assignment("eval:1", None, Vec::new(), Vec::new());
        let exec =
            state.take_credentials_for_job_assignment("exec:2", None, Vec::new(), Vec::new());

        assert_eq!(
            [&eval, &exec].map(|credentials| {
                credentials
                    .git_credentials_for_clone_and_fetch()
                    .http_client()
                    .allowlist()
                    .allowlist_entries_as_strings()
            }),
            [session_allowlist.clone(), session_allowlist]
        );
    }

    #[tokio::test]
    async fn two_job_assignments_do_not_share_ssh_key_or_git_credential() {
        let (mut state, _server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;

        let first = state.take_credentials_for_job_assignment(
            "build:1",
            Some("project-b".into()),
            Vec::new(),
            vec![gradient_sources::HttpsGitCredential {
                host: "github.com".into(),
                username: "x-access-token".into(),
                password: "ghp-secret".into(),
            }],
        );
        let second =
            state.take_credentials_for_job_assignment("build:2", None, Vec::new(), Vec::new());

        assert_eq!(
            [&first, &second].map(|credentials| credentials.ssh_private_key_text()),
            [Some("project-b"), None]
        );
        assert_eq!(
            [&first, &second].map(|credentials| {
                credentials
                    .git_credentials_for_clone_and_fetch()
                    .https_git_credentials
                    .len()
            }),
            [1, 0]
        );
    }

    #[tokio::test]
    async fn a_running_input_fetch_occupies_a_build_slot() {
        let (mut state, _server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        state.downloader = Arc::new(StalledDownloader);
        let _running = state.jobs.register(
            "build:b1".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            None,
            false,
        );

        state
            .route(ServerMessage::FetchInput {
                fetch_id: "f1".into(),
                project: "p1".into(),
                request: "{}".into(),
                ssh_key: None,
                ssh_host_keys: Vec::new(),
                https_git_credentials: Vec::new(),
                needs_pure_eval_off: false,
                hide_other_evaluations: false,
                ssh_key_scope: None,
            })
            .await
            .unwrap();

        assert_eq!(state.occupied(JobKind::Build), 2);
        assert_eq!(state.occupied(JobKind::Flake), 0);
        state.fetches.abort_all();
        while state.fetches.join_next().await.is_some() {}
        assert_eq!(
            state.occupied(JobKind::Build),
            1,
            "an ended fetch frees its slot"
        );
    }

    #[tokio::test]
    async fn a_new_session_sends_its_job_limits_once_and_no_job_request() {
        let (mut state, mut server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        let max_build = state.config.build.max_concurrent.get();

        state.send_changed_job_limits().await.unwrap();
        assert_eq!(
            read_messages_until_end_marker(&state, &mut server).await,
            connect_job_limits(&state, max_build)
        );

        state.send_changed_job_limits().await.unwrap();
        assert_eq!(
            read_messages_until_end_marker(&state, &mut server).await,
            Vec::new()
        );
    }

    #[tokio::test]
    async fn split_evaluation_keeps_slot_count_after_connection_loss() {
        let (mut state, _server, slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        slot_counts.set_max_from_running(|_| 3);
        let other = slot_counts.register_session();
        other.mark_connected();
        other.set_ready_job_count(&JobKind::Flake, 2);
        state.send_changed_job_limits().await.unwrap();
        assert_eq!(other.job_limit_for_kind(&JobKind::Flake), 3);

        let _running = state.jobs.register(
            "eval:e1".to_owned(),
            JobKind::Flake,
            "dispatch-e1".to_owned(),
            Some("attempt-1".to_owned()),
            false,
        );
        state.send_changed_job_limits().await.unwrap();
        assert_eq!(other.job_limit_for_kind(&JobKind::Flake), 0);

        let jobs = Arc::clone(&state.jobs);
        let _session_slots = state.disconnect_and_return_slots();
        jobs.end_session();
        assert_eq!(other.job_limit_for_kind(&JobKind::Flake), 0);
        jobs.mark_work_ended("eval:e1");
        assert_eq!(other.job_limit_for_kind(&JobKind::Flake), 3);
    }

    #[tokio::test]
    async fn split_evaluation_slot_blocks_other_session() {
        let (mut state, _server, slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        slot_counts.set_max_from_running(|_| 3);
        let other = slot_counts.register_session();
        other.mark_connected();
        other.set_ready_job_count(&JobKind::Flake, 2);
        state.session_slots.set_ready_job_count(&JobKind::Flake, 1);
        state.send_changed_job_limits().await.unwrap();

        let membership = ClusterMembership {
            attempt: "attempt-1".to_owned(),
            role: "primary".to_owned(),
            index: 0,
            hold_secs: 40,
        };
        state
            .on_assign_job(
                "eval:e1".to_owned(),
                "dispatch-e1".to_owned(),
                Job::Flake(Box::new(crate::executor::tests::cached_source_job())),
                Some(membership),
                JobCredentials::default(),
                Vec::new(),
            )
            .await
            .unwrap();

        assert_eq!(state.holds.held(&JobKind::Flake), 1);
        assert_eq!(
            other.try_reserve_job_slot(&JobKind::Flake, 0, None, false),
            Err(0)
        );
    }

    #[tokio::test]
    async fn a_finished_job_does_not_resend_an_unchanged_limit() {
        let (mut state, mut server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        state.send_changed_job_limits().await.unwrap();
        read_messages_until_end_marker(&state, &mut server).await;

        let _running = state.jobs.register(
            "build:b1".to_owned(),
            JobKind::Build,
            "dispatch-b1".to_owned(),
            None,
            false,
        );
        state.send_changed_job_limits().await.unwrap();
        assert_eq!(state.session_slots.used_slot_count(&JobKind::Build), 1);
        state
            .on_job_done("build:b1".to_owned(), Ok(()))
            .await
            .unwrap();
        state.send_changed_job_limits().await.unwrap();

        assert_eq!(state.session_slots.used_slot_count(&JobKind::Build), 0);
        assert_eq!(
            read_messages_until_end_marker(&state, &mut server).await,
            Vec::new()
        );
    }

    #[tokio::test]
    async fn draining_sends_job_limit_zero_and_cancelling_resends_the_limits() {
        let (mut state, mut server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        let max_build = state.config.build.max_concurrent.get();
        assert_eq!(
            state.executor.max_exec_jobs(),
            0,
            "the exec limit stays 0 and is not sent again"
        );
        state.send_changed_job_limits().await.unwrap();
        read_messages_until_end_marker(&state, &mut server).await;

        state.begin_drain().await.unwrap();
        let drained = read_messages_until_end_marker(&state, &mut server).await;

        state.on_drain_cancelled().await.unwrap();
        state.send_changed_job_limits().await.unwrap();
        let resumed = read_messages_until_end_marker(&state, &mut server).await;

        assert_eq!(
            drained,
            vec![
                ClientMessage::Draining,
                ClientMessage::JobLimit {
                    kind: JobKind::Flake,
                    limit: 0
                },
                ClientMessage::JobLimit {
                    kind: JobKind::Build,
                    limit: 0
                },
            ]
        );
        assert_eq!(
            resumed,
            vec![
                ClientMessage::JobLimit {
                    kind: JobKind::Flake,
                    limit: 1
                },
                ClientMessage::JobLimit {
                    kind: JobKind::Build,
                    limit: max_build
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_changed_evaluation_limit_is_sent_to_the_server() {
        let (mut state, mut server, slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        state.send_changed_job_limits().await.unwrap();
        read_messages_until_end_marker(&state, &mut server).await;

        slot_counts.set_max_from_running(|_| 2);
        state.send_changed_job_limits().await.unwrap();

        assert_eq!(
            read_messages_until_end_marker(&state, &mut server).await,
            vec![ClientMessage::JobLimit {
                kind: JobKind::Flake,
                limit: 2
            }]
        );
    }

    #[tokio::test]
    async fn job_limit_is_sent_before_declining_assignment() {
        let (mut state, mut server, slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        state.send_changed_job_limits().await.unwrap();
        read_messages_until_end_marker(&state, &mut server).await;

        let other = slot_counts.register_session();
        other.set_used_job_count(&JobKind::Build, state.config.build.max_concurrent.get());
        state
            .route(build_job_assignment_message("build:b1"))
            .await
            .unwrap();
        state.send_changed_job_limits().await.unwrap();

        let sent = read_messages_until_end_marker(&state, &mut server).await;
        assert!(
            matches!(
                &sent[..],
                [
                    ClientMessage::JobLimit {
                        kind: JobKind::Build,
                        limit: 0
                    },
                    ClientMessage::AssignJobResponse {
                        accepted: false,
                        job_limit_exceeded: true,
                        ..
                    }
                ]
            ),
            "{sent:?}"
        );
    }

    #[tokio::test]
    async fn job_demand_of_another_session_lowers_this_sessions_limit() {
        let (mut state, mut server, slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        let max_build = state.config.build.max_concurrent.get();
        state.send_changed_job_limits().await.unwrap();
        read_messages_until_end_marker(&state, &mut server).await;

        let other = slot_counts.register_session();
        other.mark_connected();
        other.set_ready_job_count(&JobKind::Build, 9);
        state
            .route(ServerMessage::JobDemand {
                kind: JobKind::Build,
                ready: 1,
            })
            .await
            .unwrap();
        state.send_changed_job_limits().await.unwrap();

        let sent = read_messages_until_end_marker(&state, &mut server).await;
        assert!(
            sent.iter().any(|message| matches!(
                message,
                ClientMessage::JobLimit { kind: JobKind::Build, limit } if *limit < max_build
            )),
            "{sent:?}"
        );
    }

    #[tokio::test]
    async fn a_session_below_job_limits_since_requests_jobs_only_within_its_share() {
        let (mut state, mut server, slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                JOB_LIMITS_SINCE - 1,
            )
            .await;

        state.send_changed_job_limits().await.unwrap();
        let first = read_messages_until_end_marker(&state, &mut server).await;
        assert_eq!(
            first,
            vec![
                ClientMessage::RequestJob {
                    kind: JobKind::Flake
                },
                ClientMessage::RequestJob {
                    kind: JobKind::Build
                },
            ]
        );

        let other = slot_counts.register_session();
        other.set_used_job_count(&JobKind::Build, state.config.build.max_concurrent.get());
        state.on_heartbeat().await.unwrap();
        state.send_changed_job_limits().await.unwrap();

        assert_eq!(
            request_job_kinds(read_messages_until_end_marker(&state, &mut server).await),
            vec![JobKind::Flake]
        );
    }

    #[tokio::test]
    async fn a_draining_session_with_demand_does_not_lower_the_other_sessions_limit() {
        let (mut state, _server, slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        let max_build = state.config.build.max_concurrent.get();
        let other = slot_counts.register_session();
        other.mark_connected();
        other.set_ready_job_count(&JobKind::Build, 1);
        let job_demand = ServerMessage::JobDemand {
            kind: JobKind::Build,
            ready: 9,
        };
        state.route(job_demand.clone()).await.unwrap();
        assert!(other.job_limit_for_kind(&JobKind::Build) < max_build);

        state.begin_drain().await.unwrap();
        assert_eq!(other.job_limit_for_kind(&JobKind::Build), max_build);

        state.route(job_demand).await.unwrap();
        assert_eq!(other.job_limit_for_kind(&JobKind::Build), max_build);
    }

    #[tokio::test]
    async fn a_disconnected_session_whose_job_ends_frees_the_slot_for_the_other_session() {
        let (state, _server, slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        let max_build = state.config.build.max_concurrent.get();
        let other = slot_counts.register_session();
        other.mark_connected();
        other.set_ready_job_count(&JobKind::Build, 1);
        let jobs = Arc::clone(&state.jobs);
        let _running = jobs.register(
            "build:b1".to_owned(),
            JobKind::Build,
            "dispatch-b1".to_owned(),
            None,
            false,
        );

        let _session_slots = state.disconnect_and_return_slots();
        jobs.end_session();
        assert_eq!(other.job_limit_for_kind(&JobKind::Build), max_build - 1);

        jobs.mark_work_ended("build:b1");
        assert_eq!(other.job_limit_for_kind(&JobKind::Build), max_build);
    }

    async fn assign_target_before_input_commit(
        test: &EarlyBuildTest,
        input: &str,
    ) -> (MessageLoopState, MockServerConn, tempfile::TempDir) {
        let (mut state, server, _slot_counts, gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        state.executor = test.executor.clone();
        state
            .jobs
            .start_session(state.writer.clone())
            .await
            .unwrap();
        let assignment = target_assign_job_message(input, &[input]);
        state.route(assignment).await.unwrap();
        (state, server, gcroots)
    }

    fn target_assign_job_message(
        input: &str,
        uncommitted_input_paths_of_target: &[&str],
    ) -> ServerMessage {
        let mut assignment = build_job_assignment_message("build:b1");
        if let ServerMessage::AssignJob {
            job,
            uncommitted_input_paths,
            ..
        } = &mut assignment
        {
            *job = Job::Compute(ComputeJob {
                build: BuildSpec {
                    timeout_secs: Some(600),
                    ..build_of_target_with_input(input)
                },
                requirement: Default::default(),
                steps: vec![ComputeStep::Prefetch, ComputeStep::Build].into(),
            });
            uncommitted_input_paths.extend(
                uncommitted_input_paths_of_target
                    .iter()
                    .map(|path| (*path).to_owned()),
            );
        }
        assignment
    }

    async fn job_end(state: &mut MessageLoopState) {
        let jobs = Arc::clone(&state.jobs);
        let mut done_rx = jobs.done_rx.lock().await;
        let (job_id, result) = tokio::time::timeout(Duration::from_secs(5), done_rx.recv())
            .await
            .expect("the early build ends")
            .unwrap();
        state.on_job_done(job_id, result).await.unwrap();
    }

    async fn job_reports(
        state: &MessageLoopState,
        server: &mut MockServerConn,
    ) -> Vec<ClientMessage> {
        let mut messages = read_messages_until_end_marker(state, server).await;
        while let Ok(Ok(message)) =
            tokio::time::timeout(Duration::from_millis(300), server.recv()).await
        {
            messages.push(message);
        }
        messages.retain(|message| {
            [
                "JobUpdate",
                "LogChunk",
                "JobFailed",
                "JobCompleted",
                "AssignJobResponse",
            ]
            .contains(&message.variant_name())
                && !matches!(
                    message,
                    ClientMessage::AssignJobResponse { accepted: true, .. }
                )
        });
        messages
    }

    async fn commit_input(state: &mut MessageLoopState, input: &str) {
        state
            .route(ServerMessage::InputsCommitted {
                job_id: "build:b1".to_owned(),
                paths: vec![make_nar_with_cache_metadata(input, SMALL).0],
            })
            .await
            .unwrap();
    }

    async fn build_ends_well_after_a_wait_longer_than_its_time_limit(input: &str) {
        let test = EarlyBuildTest::new().await;
        test.reply_to_target(finished_build());
        let (mut state, mut server, _gcroots) =
            assign_target_before_input_commit(&test, input).await;
        let builds_early = input == B_OUT;
        if builds_early {
            test.wait_for_target_in_daemon(true).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(test.build_requests(), usize::from(builds_early));

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(600 + 3600 + 1)).await;
        tokio::time::resume();
        tokio::time::sleep(Duration::from_millis(200)).await;
        test.fixture.mark_store_path_valid(input);
        commit_input(&mut state, input).await;
        job_end(&mut state).await;

        let reports = job_reports(&state, &mut server).await;
        assert!(
            matches!(reports.last(), Some(ClientMessage::JobCompleted { .. })),
            "{reports:?}"
        );
        assert_eq!(test.build_requests(), 1);
    }

    #[tokio::test]
    async fn the_time_limit_leaves_out_the_wait_for_an_unbuilt_input() {
        build_ends_well_after_a_wait_longer_than_its_time_limit(C_OUT).await;
    }

    #[tokio::test]
    async fn the_time_limit_leaves_out_the_wait_for_the_commit_of_an_input() {
        build_ends_well_after_a_wait_longer_than_its_time_limit(B_OUT).await;
    }

    #[tokio::test]
    async fn a_job_whose_old_outputs_cannot_be_deleted_is_rejected_without_a_failure() {
        let (mut state, mut server, _slot_counts, _gcroots) =
            start_fake_protocol_server_connect_worker_and_make_message_loop_state(
                &[],
                *PROTO_VERSIONS.end(),
            )
            .await;
        state
            .jobs
            .start_session(state.writer.clone())
            .await
            .unwrap();
        let delete_failed = || {
            anyhow::Error::from(ReturnJobError::EarlyOutputDeleteFailed(anyhow!(
                "still alive"
            )))
        };
        let errors = [
            delete_failed(),
            BuildError::transient(delete_failed()).into(),
        ];
        for error in errors {
            let _running = state.jobs.register(
                "build:b1".to_owned(),
                JobKind::Build,
                "dispatch-b1".to_owned(),
                None,
                false,
            );
            state
                .on_job_done("build:b1".to_owned(), Err(error))
                .await
                .unwrap();
        }

        let reports = job_reports(&state, &mut server).await;
        assert_eq!(reports.len(), 2);
        for report in &reports {
            assert!(
                matches!(
                    report,
                    ClientMessage::AssignJobResponse {
                        accepted: false,
                        ..
                    }
                ),
                "{report:?}"
            );
        }
    }

    fn other_build_of_target_output() -> ServerMessage {
        let mut assignment = target_assign_job_message(B_OUT, &[]);
        if let ServerMessage::AssignJob { job_id, .. } = &mut assignment {
            *job_id = "build:other".to_owned();
        }
        assignment
    }

    #[tokio::test]
    async fn a_build_never_fails_because_an_early_build_uses_its_output_for_long() {
        let test = EarlyBuildTest::new().await;
        let (mut state, mut server, _gcroots) =
            assign_target_before_input_commit(&test, B_OUT).await;
        test.wait_for_target_in_daemon(true).await;
        job_reports(&state, &mut server).await;

        for _ in 0..=MAX_JOB_RETURN_COUNT {
            let started = std::time::Instant::now();
            state.route(other_build_of_target_output()).await.unwrap();
            job_end(&mut state).await;
            assert!(started.elapsed() > Duration::from_secs(1));
            let reports = job_reports(&state, &mut server).await;
            assert!(
                matches!(
                    reports.as_slice(),
                    [ClientMessage::AssignJobResponse {
                        accepted: false,
                        ..
                    }]
                ),
                "{reports:?}"
            );
        }
        assert_eq!(test.fixture.daemon.count("collect_garbage"), 0);
    }

    async fn other_build_goes_on_after(
        end_early_build: impl AsyncFnOnce(&mut MessageLoopState),
        expected_builds: usize,
    ) {
        let test = EarlyBuildTest::new().await;
        let (mut state, mut server, _gcroots) =
            assign_target_before_input_commit(&test, B_OUT).await;
        test.wait_for_target_in_daemon(true).await;
        state.route(other_build_of_target_output()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(test.build_requests(), 1);

        end_early_build(&mut state).await;
        job_end(&mut state).await;
        job_end(&mut state).await;

        let reports = job_reports(&state, &mut server).await;
        assert!(
            reports.iter().any(|message| matches!(
                message,
                ClientMessage::JobCompleted { job_id, .. } if job_id == "build:other"
            )),
            "{reports:?}"
        );
        assert_eq!(test.build_requests(), expected_builds);
        assert!(test.store_has_target().await);
    }

    #[tokio::test]
    async fn a_build_goes_on_after_the_commit_of_an_early_build_with_the_same_output() {
        other_build_goes_on_after(async |state| commit_input(state, B_OUT).await, 1).await;
    }

    #[tokio::test]
    async fn a_build_goes_on_after_the_abort_of_an_early_build_with_the_same_output() {
        other_build_goes_on_after(abort_by_server, 2).await;
    }

    #[tokio::test]
    async fn a_job_that_is_returned_again_and_again_fails_with_the_reason() {
        let test = EarlyBuildTest::new().await;
        let (mut state, mut server, _gcroots) =
            assign_target_before_input_commit(&test, B_OUT).await;
        test.wait_for_target_in_daemon(true).await;
        abort_by_server(&mut state).await;
        job_end(&mut state).await;
        job_reports(&state, &mut server).await;
        let untrusted_outputs = &test.executor.store.untrusted_outputs;
        drop(untrusted_outputs.claim(&[target_output()]).await.unwrap());
        let refuse_delete = &test.fixture.daemon.refuse_delete;
        refuse_delete.store(true, Ordering::Relaxed);

        for _ in 0..MAX_JOB_RETURN_COUNT {
            let assignment = target_assign_job_message(B_OUT, &[]);
            state.route(assignment).await.unwrap();
            job_end(&mut state).await;
            let reports = job_reports(&state, &mut server).await;
            assert!(
                matches!(
                    reports.as_slice(),
                    [ClientMessage::AssignJobResponse {
                        accepted: false,
                        ..
                    }]
                ),
                "{reports:?}"
            );
        }

        let assignment = target_assign_job_message(B_OUT, &[]);
        state.route(assignment).await.unwrap();
        job_end(&mut state).await;
        let reports = job_reports(&state, &mut server).await;
        let [
            ClientMessage::JobUpdate {
                update: gradient_wire::types::JobUpdateKind::Building { build_id },
                ..
            },
            ClientMessage::JobFailed { error, kind, .. },
        ] = reports.as_slice()
        else {
            panic!("{reports:?}");
        };
        assert_eq!(build_id, "build-1");
        assert_eq!(*kind, BuildFailureKind::Transient);
        assert!(error.contains("the path is still alive"), "{error}");

        refuse_delete.store(false, Ordering::Relaxed);
        let assignment = target_assign_job_message(B_OUT, &[]);
        state.route(assignment).await.unwrap();
        job_end(&mut state).await;
        let reports = job_reports(&state, &mut server).await;
        assert!(
            matches!(reports.last(), Some(ClientMessage::JobCompleted { .. })),
            "{reports:?}"
        );
    }

    async fn stopped_early_build_leaves_nothing_usable(
        input: &str,
        reply: BuildReply,
        stop: impl AsyncFnOnce(&mut MessageLoopState),
    ) {
        let test = EarlyBuildTest::new().await;
        let runs_until_stopped = reply.end.is_some();
        test.reply_to_target(reply);
        let (mut state, mut server, _gcroots) =
            assign_target_before_input_commit(&test, input).await;
        if input == B_OUT {
            test.wait_for_received_build_requests(1).await;
            if !runs_until_stopped {
                test.wait_for_target_in_daemon(true).await;
            }
        } else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(test.build_requests(), 0);
        }
        assert_eq!(state.jobs.registry.lock().len(), 1);
        assert_eq!(state.occupied(JobKind::Build), 0);

        stop(&mut state).await;
        job_end(&mut state).await;

        assert_eq!(state.jobs.registry.lock().len(), 0);
        assert!(!test.store_has_target().await);
        let mut reports = job_reports(&state, &mut server).await;
        reports.retain(|message| !is_end_of_early_build(message));
        assert_eq!(reports, Vec::<ClientMessage>::new());
        state.jobs.end_session();
        assert_eq!(
            state.jobs.writer.queued_final_reports(),
            Vec::<String>::new()
        );
    }

    fn is_end_of_early_build(message: &ClientMessage) -> bool {
        matches!(
            message,
            ClientMessage::JobUpdate {
                update: gradient_wire::types::JobUpdateKind::EarlyBuildOutput { .. }
                    | gradient_wire::types::JobUpdateKind::EarlyBuildFailed,
                update_number: 0,
                ..
            }
        )
    }

    fn finished_build() -> BuildReply {
        BuildReply {
            log_line: Some("line of the early build"),
            ..BuildReply::default()
        }
    }

    fn running_build() -> BuildReply {
        BuildReply {
            end: Some(Arc::new(tokio::sync::Notify::new())),
            ..finished_build()
        }
    }

    async fn abort_by_server(state: &mut MessageLoopState) {
        state
            .route(ServerMessage::AbortJob {
                job_id: "build:b1".to_owned(),
                reason: "the input upload was refused".to_owned(),
            })
            .await
            .unwrap();
    }

    async fn lose_connection(state: &mut MessageLoopState) {
        state.jobs.end_session();
    }

    async fn stop_worker(state: &mut MessageLoopState) {
        assert_eq!(state.jobs.registry.lock().abort_for_stop(false), 1);
    }

    #[tokio::test]
    async fn an_abort_by_the_server_leaves_nothing_usable_of_an_early_build() {
        stopped_early_build_leaves_nothing_usable(B_OUT, finished_build(), abort_by_server).await;
        stopped_early_build_leaves_nothing_usable(B_OUT, running_build(), abort_by_server).await;
        stopped_early_build_leaves_nothing_usable(C_OUT, finished_build(), abort_by_server).await;
    }

    #[tokio::test]
    async fn a_lost_connection_leaves_nothing_usable_of_an_early_build() {
        stopped_early_build_leaves_nothing_usable(B_OUT, finished_build(), lose_connection).await;
        stopped_early_build_leaves_nothing_usable(B_OUT, running_build(), lose_connection).await;
        stopped_early_build_leaves_nothing_usable(C_OUT, finished_build(), lose_connection).await;
    }

    #[tokio::test]
    async fn a_worker_stop_leaves_nothing_usable_of_an_early_build() {
        stopped_early_build_leaves_nothing_usable(B_OUT, finished_build(), stop_worker).await;
        stopped_early_build_leaves_nothing_usable(B_OUT, running_build(), stop_worker).await;
        stopped_early_build_leaves_nothing_usable(C_OUT, finished_build(), stop_worker).await;
    }

    #[tokio::test]
    async fn log_lines_of_an_early_build_follow_the_building_report_after_the_commit() {
        let test = EarlyBuildTest::new().await;
        test.reply_to_target(finished_build());
        let (mut state, mut server, _gcroots) =
            assign_target_before_input_commit(&test, B_OUT).await;
        test.wait_for_target_in_daemon(true).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !read_messages_until_end_marker(&state, &mut server)
                .await
                .iter()
                .filter(|message| !is_end_of_early_build(message))
                .any(|message| ["JobUpdate", "LogChunk"].contains(&message.variant_name()))
        );

        commit_input(&mut state, B_OUT).await;

        tokio::time::timeout(Duration::from_secs(5), async {
            let mut building = false;
            loop {
                match server.recv().await.unwrap() {
                    ClientMessage::JobUpdate {
                        update: gradient_wire::types::JobUpdateKind::Building { .. },
                        ..
                    } => building = true,
                    ClientMessage::LogChunk { .. } => {
                        assert!(building, "the server drops log lines before Building");
                        return;
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
    }
}
