/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
#[cfg(feature = "exec")]
use futures::future::BoxFuture;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_util::sync::Mutex;
use gradient_wire::messages::{
    CachedPath, ClientMessage, GuestChannelKind, JobKind, RunningAssignment,
};
use gradient_worker_client::connection::ProtoWriter;
use gradient_worker_client::connection::reconnecting::ReconnectingWriter;
use gradient_worker_client::correlation::{
    AssignmentHandle, CacheWaiters, ImportWaiters, InputWaiters, KnownDerivationWaiters,
};
use gradient_worker_client::nar_recv::NarReceiver;
use gradient_worker_client::upload::UploadClient;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, warn};

use crate::config::WorkerConfig;
use crate::count::clamp_to_u32;
use crate::exec::exec_messages::ExecInbox;
use crate::exec::exec_messages::{GuestChannelCommand, GuestChannelReadBytesByChannelId};
use crate::executor::AbortSignal;
#[cfg(feature = "exec")]
use crate::executor::failure::run_job_catching_panic;
use crate::executor::failure::{BuildError, ReturnJobError};
use crate::executor::timeline::JobTimeline;
use crate::exit_clock;
use crate::nix::store::LocalNixStore;
use crate::proto::eval_cache_recv::EvalCacheReceiver;
use crate::proto::eval_shard_replies::EvalShardReplies;
use crate::proto::job::JobUpdater;
use crate::proto::job_log::{JOB_LOG_BUFFER_CAP, JobLog, LogChunkSender, file_key};

use super::slots::{JOB_KINDS_BY_INDEX, SessionSlotUsage};

pub(super) type JobDone = (String, Result<()>);

const GUEST_CHANNEL_INBOX: usize = 256;
const CLOSE_RESERVED_SLOTS: usize = 64 * 1024;
pub(super) const MAX_JOB_RETURN_COUNT: u32 = 3;

pub(super) struct ActiveJob {
    pub(super) kind: JobKind,
    pub(super) assignment_id: AssignmentHandle,
    abort: watch::Sender<bool>,
    pub(super) timeline: Arc<JobTimeline>,
    pub(super) cluster: Option<String>,
    pub(super) log: JobLog,
    guest_channels: Option<mpsc::Sender<GuestChannelCommand>>,
    read_bytes_by_guest_channel_sender: watch::Sender<GuestChannelReadBytesByChannelId>,
    keep_vm_running: watch::Sender<bool>,
    stop_at_phase_end: watch::Sender<bool>,
    work_finished: bool,
    awaiting_inputs_commit: watch::Sender<bool>,
    committed_inputs_sender: Option<oneshot::Sender<Vec<CachedPath>>>,
}

pub(super) struct JobRegistry {
    pub(super) running: HashMap<String, ActiveJob>,
    channel_jobs: HashMap<u64, String>,
    done_tx: mpsc::UnboundedSender<JobDone>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum GuestCommandDelivery {
    Delivered,
    NoRunningJob,
    QueueFull { channel_id: u64 },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Readoption {
    Readopted,
    Aborting,
    NotRunning,
}

pub(super) struct Registered {
    pub(super) assignment_id: AssignmentHandle,
    pub(super) abort: AbortSignal,
    pub(super) timeline: Arc<JobTimeline>,
    pub(super) log: JobLog,
    pub(super) done_tx: mpsc::UnboundedSender<JobDone>,
    pub(super) exec_inbox: ExecInbox,
    pub(super) committed_inputs: Option<oneshot::Receiver<Vec<CachedPath>>>,
    pub(super) awaiting_inputs_commit: watch::Receiver<bool>,
}

impl ActiveJob {
    pub(super) fn awaits_inputs_commit(&self) -> bool {
        *self.awaiting_inputs_commit.borrow()
    }
}

impl JobRegistry {
    pub(super) fn active(&self, kind: JobKind) -> u32 {
        clamp_to_u32(
            self.running
                .values()
                .filter(|j| j.kind == kind && !j.awaits_inputs_commit())
                .count(),
        )
    }

    fn count_unfinished(&self, kind: &JobKind) -> u32 {
        clamp_to_u32(
            self.running
                .values()
                .filter(|j| j.kind == *kind && !j.work_finished)
                .count(),
        )
    }

    pub(super) fn is_unfinished_split_member(&self) -> bool {
        self.running
            .values()
            .any(|j| j.kind == JobKind::Flake && j.cluster.is_some() && !j.work_finished)
    }

    fn mark_work_ended(&mut self, job_id: &str) -> bool {
        let Some(job) = self.running.get_mut(job_id) else {
            return false;
        };
        job.work_finished = true;
        true
    }

    pub(super) fn len(&self) -> usize {
        self.running.len()
    }

    #[cfg(any(test, feature = "exec"))]
    pub(super) fn runs(&self, job_id: &str) -> bool {
        self.running.contains_key(job_id)
    }

    fn register(
        &mut self,
        job_id: String,
        kind: JobKind,
        assignment_id: String,
        cluster: Option<String>,
        log: JobLog,
        awaiting_inputs_commit: bool,
    ) -> Registered {
        let assignment_id = AssignmentHandle::new(assignment_id);
        let (abort, abort_rx) = AbortSignal::channel();
        let timeline = JobTimeline::new();
        let (commands, inbox) = mpsc::channel(GUEST_CHANNEL_INBOX + CLOSE_RESERVED_SLOTS);
        let (keep_vm_running, keep_vm_running_updates) = watch::channel(false);
        let (stop_at_phase_end, stop_at_phase_end_updates) = watch::channel(false);
        let (read_bytes_by_guest_channel_sender, channel_read_totals_watch) =
            watch::channel(GuestChannelReadBytesByChannelId::new());
        let (committed_inputs_sender, committed_inputs) = match awaiting_inputs_commit {
            true => {
                let (sender, receiver) = oneshot::channel();
                (Some(sender), Some(receiver))
            }
            false => (None, None),
        };
        let (awaiting_inputs_commit, awaiting_inputs_commit_updates) =
            watch::channel(awaiting_inputs_commit);
        self.running.insert(
            job_id,
            ActiveJob {
                guest_channels: (kind == JobKind::Exec).then_some(commands),
                read_bytes_by_guest_channel_sender,
                keep_vm_running,
                stop_at_phase_end,
                work_finished: false,
                awaiting_inputs_commit,
                committed_inputs_sender,
                kind,
                assignment_id: assignment_id.clone(),
                abort,
                timeline: Arc::clone(&timeline),
                cluster,
                log: log.clone(),
            },
        );
        Registered {
            assignment_id,
            abort: abort_rx,
            timeline,
            log,
            done_tx: self.done_tx.clone(),
            exec_inbox: ExecInbox {
                channels: inbox,
                channel_read_totals_watch,
                keep_vm_running: keep_vm_running_updates,
                stop_at_phase_end: stop_at_phase_end_updates,
            },
            committed_inputs,
            awaiting_inputs_commit: awaiting_inputs_commit_updates,
        }
    }

    fn deliver_inputs(&mut self, job_id: &str, paths: Vec<CachedPath>) -> bool {
        let Some(job) = self.running.get_mut(job_id) else {
            return false;
        };
        let Some(sender) = job.committed_inputs_sender.take() else {
            return false;
        };
        job.awaiting_inputs_commit.send_replace(false);
        sender.send(paths).is_ok()
    }

    pub(super) fn keep_vm_running(&self, job_id: &str, keep: bool) -> bool {
        match self.running.get(job_id) {
            Some(job) if job.kind == JobKind::Exec => {
                job.keep_vm_running.send_replace(keep);
                true
            }
            _ => false,
        }
    }

    pub(super) fn stop_at_phase_end(&self, job_id: &str) -> bool {
        match self.running.get(job_id) {
            Some(job) if job.kind == JobKind::Exec => {
                job.keep_vm_running.send_replace(false);
                job.stop_at_phase_end.send_replace(true);
                true
            }
            _ => false,
        }
    }

    pub(super) fn open_guest_channel(
        &mut self,
        job_id: &str,
        channel_id: u64,
        kind: GuestChannelKind,
        max_unread_output_bytes: Option<u64>,
    ) -> GuestCommandDelivery {
        let Some(commands) = self
            .running
            .get(job_id)
            .and_then(|job| job.guest_channels.as_ref())
        else {
            return GuestCommandDelivery::NoRunningJob;
        };
        if commands.capacity() <= CLOSE_RESERVED_SLOTS {
            return GuestCommandDelivery::QueueFull { channel_id };
        }
        let open = GuestChannelCommand::Open {
            channel_id,
            kind,
            max_unread_output_bytes,
        };
        if commands.try_send(open).is_err() {
            return GuestCommandDelivery::NoRunningJob;
        }
        self.channel_jobs.insert(channel_id, job_id.to_owned());
        GuestCommandDelivery::Delivered
    }

    pub(super) fn route_guest_channel(
        &mut self,
        command: GuestChannelCommand,
    ) -> GuestCommandDelivery {
        let channel_id = match &command {
            GuestChannelCommand::Data { channel_id, .. }
            | GuestChannelCommand::Resize { channel_id, .. } => *channel_id,
            GuestChannelCommand::Close { channel_id } => {
                return self.close_guest_channel(*channel_id);
            }
            GuestChannelCommand::Open { .. } | GuestChannelCommand::CloseAll => {
                return GuestCommandDelivery::NoRunningJob;
            }
        };
        let Some(commands) = self.guest_channel_queue(channel_id) else {
            return GuestCommandDelivery::NoRunningJob;
        };
        if commands.capacity() <= CLOSE_RESERVED_SLOTS {
            self.close_guest_channel(channel_id);
            return GuestCommandDelivery::QueueFull { channel_id };
        }
        match commands.try_send(command) {
            Ok(()) => GuestCommandDelivery::Delivered,
            Err(_) => GuestCommandDelivery::NoRunningJob,
        }
    }

    fn close_guest_channel(&mut self, channel_id: u64) -> GuestCommandDelivery {
        let closed = self
            .guest_channel_queue(channel_id)
            .is_some_and(|commands| {
                commands
                    .try_send(GuestChannelCommand::Close { channel_id })
                    .is_ok()
            });
        self.remove_guest_channel_client_read_byte_count(channel_id);
        self.channel_jobs.remove(&channel_id);
        match closed {
            true => GuestCommandDelivery::Delivered,
            false => GuestCommandDelivery::NoRunningJob,
        }
    }

    pub(super) fn record_guest_channel_total_output_bytes_read(&self, channel_id: u64, total: u64) {
        if let Some(job) = self.find_active_job_by_guest_channel_id(channel_id) {
            job.read_bytes_by_guest_channel_sender.send_if_modified(
                |client_read_bytes_by_guest_channel_id| {
                    if client_read_bytes_by_guest_channel_id
                        .get(&channel_id)
                        .is_some_and(|&known| known >= total)
                    {
                        return false;
                    }
                    client_read_bytes_by_guest_channel_id.insert(channel_id, total);
                    true
                },
            );
        }
    }

    fn remove_guest_channel_client_read_byte_count(&self, channel_id: u64) {
        if let Some(job) = self.find_active_job_by_guest_channel_id(channel_id) {
            job.read_bytes_by_guest_channel_sender.send_if_modified(
                |client_read_bytes_by_guest_channel_id| {
                    client_read_bytes_by_guest_channel_id.remove(&channel_id);
                    false
                },
            );
        }
    }

    fn find_active_job_by_guest_channel_id(&self, channel_id: u64) -> Option<&ActiveJob> {
        self.channel_jobs
            .get(&channel_id)
            .and_then(|job_id| self.running.get(job_id))
    }

    fn guest_channel_queue(&self, channel_id: u64) -> Option<&mpsc::Sender<GuestChannelCommand>> {
        self.find_active_job_by_guest_channel_id(channel_id)
            .and_then(|job| job.guest_channels.as_ref())
    }

    pub(super) fn close_guest_channels(&mut self) {
        self.channel_jobs.clear();
        for job in self.running.values() {
            job.read_bytes_by_guest_channel_sender.send_if_modified(
                |client_read_bytes_by_guest_channel_id| {
                    client_read_bytes_by_guest_channel_id.clear();
                    false
                },
            );
        }
        for commands in self
            .running
            .values()
            .filter_map(|job| job.guest_channels.as_ref())
        {
            if commands.try_send(GuestChannelCommand::CloseAll).is_err() {
                debug!("an exec job did not take the guest channel close");
            }
        }
    }

    pub(super) fn readopt(&self, job_id: &str, assignment_id: &str) -> Readoption {
        match self.running.get(job_id) {
            Some(job) if *job.abort.borrow() => Readoption::Aborting,
            Some(job) => {
                job.assignment_id.set(assignment_id.to_owned());
                Readoption::Readopted
            }
            None => Readoption::NotRunning,
        }
    }

    pub(super) fn abort(&self, job_id: &str) -> bool {
        match self.running.get(job_id) {
            Some(job) => job.abort.send(true).is_ok(),
            None => false,
        }
    }

    pub(super) fn abort_for_stop(&self, keep_exec_jobs: bool) -> usize {
        self.aborting(|j| !(keep_exec_jobs && j.kind == JobKind::Exec))
    }

    pub(super) fn is_idle_for_stop(&self, keep_exec_jobs: bool) -> bool {
        self.running
            .values()
            .all(|j| keep_exec_jobs && j.kind == JobKind::Exec)
    }

    pub(super) fn abort_attempt(&self, attempt: &str) -> usize {
        self.aborting(|j| j.cluster.as_deref() == Some(attempt))
    }

    fn abort_non_vm_members(&self) -> usize {
        self.aborting(|j| j.cluster.is_some() && j.kind != JobKind::Exec)
    }

    fn abort_awaiting_last_input(&self) -> usize {
        self.aborting(ActiveJob::awaits_inputs_commit)
    }

    fn aborting(&self, selected: impl Fn(&ActiveJob) -> bool) -> usize {
        self.running
            .values()
            .filter(|j| selected(j))
            .filter(|j| j.abort.send(true).is_ok())
            .count()
    }

    pub(super) fn finish(&mut self, job_id: &str) -> Option<ActiveJob> {
        self.channel_jobs.retain(|_, owner| owner != job_id);
        self.running.remove(job_id)
    }

    fn running_assignments(&self) -> Vec<RunningAssignment> {
        self.running
            .values()
            .filter(|j| !*j.abort.borrow() && !j.awaits_inputs_commit())
            .map(|j| RunningAssignment {
                assignment_id: j.assignment_id.get(),
                kind: j.kind.clone(),
            })
            .collect()
    }

    fn log(&self, job_id: &str) -> Option<JobLog> {
        self.running.get(job_id).map(|job| job.log.clone())
    }

    fn logs(&self) -> Vec<JobLog> {
        self.running.values().map(|j| j.log.clone()).collect()
    }
}

pub(crate) struct WorkerJobs {
    pub(super) registry: Mutex<JobRegistry>,
    pub(super) done_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<JobDone>>,
    pub(super) cache_waiters: CacheWaiters,
    pub(super) known_derivation_waiters: KnownDerivationWaiters,
    pub(super) import_waiters: ImportWaiters,
    pub(super) input_waiters: InputWaiters,
    pub(super) nar_recv: NarReceiver,
    pub(super) eval_cache_recv: EvalCacheReceiver,
    pub(super) eval_shard_replies: EvalShardReplies,
    pub(super) uploads: UploadClient,
    eval_result_batch_byte_limit: usize,
    pub(super) http_client_for_user_urls: Mutex<HttpClientForUserSuppliedUrls>,
    pub(super) writer: ReconnectingWriter,
    slot_usage: SessionSlotUsage,
    reporting: Mutex<HashMap<String, JobKind>>,
    returned_without_result_counts: Mutex<HashMap<String, u32>>,
    log_dir: PathBuf,
    busy_session: u64,
}

pub(super) async fn report_when_drained(
    log: JobLog,
    writer: &impl LogChunkSender,
    done_tx: mpsc::UnboundedSender<JobDone>,
    done: JobDone,
) {
    log.flush(writer).await;
    tokio::select! {
        () = log.drained() => {
            let _ = done_tx.send(done);
        }
        () = done_tx.closed() => log.remove(),
    }
}

pub(crate) fn clear_job_logs(config: &WorkerConfig, kept_jobs: &[String]) -> std::io::Result<()> {
    let dir = config.job_log_dir();
    std::fs::create_dir_all(&dir)?;
    let kept: HashSet<String> = kept_jobs.iter().map(|job_id| file_key(job_id)).collect();
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let key = name.to_string_lossy();
        if kept.contains(key.split('.').next().unwrap_or_default()) {
            continue;
        }
        match entry.file_type()?.is_dir() {
            true => std::fs::remove_dir_all(entry.path())?,
            false => std::fs::remove_file(entry.path())?,
        }
    }
    Ok(())
}

impl WorkerJobs {
    pub(crate) fn new(config: &WorkerConfig, slot_usage: SessionSlotUsage) -> Self {
        let nar_recv = match gradient_storage::PartialStore::new(config.nar_partial_dir()) {
            Ok(store) => NarReceiver::with_partial_store(store),
            Err(e) => {
                warn!(error = %e, "failed to init NAR partial dir; downloads will not resume");
                NarReceiver::new()
            }
        };
        let writer = ReconnectingWriter::new();
        let uploads = UploadClient::new(
            writer.clone(),
            usize::try_from(config.nar.max_concurrent_uploads.get()).unwrap_or(usize::MAX),
        )
        .with_chunk_bytes(usize::try_from(config.nar.chunk_bytes).unwrap_or(usize::MAX));
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        Self {
            registry: Mutex::new(JobRegistry {
                running: HashMap::new(),
                channel_jobs: HashMap::new(),
                done_tx,
            }),
            done_rx: tokio::sync::Mutex::new(done_rx),
            cache_waiters: CacheWaiters::default(),
            known_derivation_waiters: KnownDerivationWaiters::default(),
            import_waiters: ImportWaiters::default(),
            input_waiters: InputWaiters::default(),
            nar_recv,
            eval_cache_recv: EvalCacheReceiver::new(),
            eval_shard_replies: EvalShardReplies::default(),
            uploads,
            eval_result_batch_byte_limit: usize::try_from(config.eval.chunk_bytes)
                .unwrap_or(usize::MAX),
            http_client_for_user_urls: Mutex::new(
                HttpClientForUserSuppliedUrls::shared_public_only().clone(),
            ),
            writer,
            slot_usage,
            reporting: Mutex::default(),
            returned_without_result_counts: Mutex::default(),
            log_dir: config.job_log_dir(),
            busy_session: exit_clock::new_session(),
        }
    }

    pub(super) fn register(
        &self,
        job_id: String,
        kind: JobKind,
        assignment_id: String,
        cluster: Option<String>,
        awaiting_inputs_commit: bool,
    ) -> Registered {
        self.writer.remove_job_messages(&job_id);
        let log = match kind {
            JobKind::Exec => JobLog::open_resumable(&self.log_dir, &job_id, JOB_LOG_BUFFER_CAP),
            JobKind::Flake | JobKind::Build => {
                JobLog::open(&self.log_dir, &job_id, JOB_LOG_BUFFER_CAP)
            }
        };
        if awaiting_inputs_commit {
            log.keep_log_until_start();
        }
        self.registry.lock().register(
            job_id,
            kind,
            assignment_id,
            cluster,
            log,
            awaiting_inputs_commit,
        )
    }

    pub(super) fn deliver_inputs(&self, job_id: &str, paths: Vec<CachedPath>) -> bool {
        self.registry.lock().deliver_inputs(job_id, paths)
    }

    #[cfg(feature = "exec")]
    pub(super) fn resume_job(
        self: &Arc<Self>,
        job_id: String,
        assignment_id: String,
        cluster: Option<String>,
        run: impl FnOnce(JobUpdater, AbortSignal, ExecInbox) -> BoxFuture<'static, Result<()>>,
    ) {
        self.writer.remove_job_messages(&job_id);
        let log = JobLog::reopen(&self.log_dir, &job_id, JOB_LOG_BUFFER_CAP).unwrap_or_else(|e| {
            warn!(%job_id, error = %e, "unreadable log of a resumed exec job, its output starts over");
            JobLog::open_resumable(&self.log_dir, &job_id, JOB_LOG_BUFFER_CAP)
        });
        let registered = self.registry.lock().register(
            job_id.clone(),
            JobKind::Exec,
            assignment_id,
            cluster,
            log,
            false,
        );
        let updater = self.updater(
            job_id.clone(),
            registered.assignment_id,
            registered.timeline,
            registered.log.clone(),
            None,
        );
        self.recount_running_jobs();
        let job = run(updater, registered.abort, registered.exec_inbox);
        let (log, done_tx) = (registered.log, registered.done_tx);
        let writer = self.writer.clone();
        let jobs = Arc::downgrade(self);
        #[expect(
            clippy::disallowed_methods,
            reason = "reports back on done_tx and aborts through the registry"
        )]
        tokio::spawn(async move {
            let result = run_job_catching_panic(job).await;
            if let Some(jobs) = jobs.upgrade() {
                jobs.mark_work_ended(&job_id);
            }
            report_when_drained(log, &writer, done_tx, (job_id, result)).await;
        });
    }

    pub(super) async fn enforce_job_return_limit(
        &self,
        updater: &JobUpdater,
        build_id: Option<String>,
        result: Result<()>,
    ) -> Result<()> {
        let return_error = result
            .as_ref()
            .err()
            .and_then(ReturnJobError::find_error_in_chain);
        if let Some(ReturnJobError::StorePathStillHeld(_)) = return_error {
            return result;
        }
        let reason = {
            let mut counts = self.returned_without_result_counts.lock();
            let count = counts.remove(&updater.job_id).unwrap_or_default();
            let Some(error) = return_error else {
                return result;
            };
            if count < MAX_JOB_RETURN_COUNT {
                counts.insert(updater.job_id.clone(), count + 1);
                return result;
            }
            format!(
                "This worker returned the job to the server {MAX_JOB_RETURN_COUNT} times without a result. The last reason was {error}"
            )
        };
        if let Some(build_id) = build_id {
            updater.report_building(build_id).await?;
        }
        Err(BuildError::transient(anyhow!(reason)).into())
    }

    pub(super) fn mark_work_ended(&self, job_id: &str) {
        if self.registry.lock().mark_work_ended(job_id) {
            self.recount_running_jobs();
        }
    }

    fn recount_running_jobs(&self) {
        for kind in &JOB_KINDS_BY_INDEX {
            self.slot_usage
                .set_used_if_disconnected(kind, || self.registry.lock().count_unfinished(kind));
        }
        self.slot_usage
            .set_split_evaluation_member_if_disconnected(|| {
                self.registry.lock().is_unfinished_split_member()
            });
    }

    pub(super) fn abort_job(&self, job_id: &str) -> bool {
        self.writer.remove_job_messages(job_id);
        self.registry.lock().abort(job_id)
    }

    pub(super) fn updater(
        &self,
        job_id: String,
        assignment_id: AssignmentHandle,
        timeline: Arc<JobTimeline>,
        log: JobLog,
        store: Option<Arc<LocalNixStore>>,
    ) -> JobUpdater {
        JobUpdater::new(
            job_id,
            assignment_id,
            self.writer.clone(),
            Arc::clone(&self.cache_waiters),
            Arc::clone(&self.known_derivation_waiters),
            Arc::clone(&self.import_waiters),
            Arc::clone(&self.input_waiters),
            self.nar_recv.clone(),
            self.eval_cache_recv.clone(),
            self.eval_shard_replies.clone(),
            store,
            timeline,
            self.uploads.clone(),
            log,
        )
        .with_eval_result_batch_byte_limit(self.eval_result_batch_byte_limit)
        .with_http_client_for_user_urls(self.http_client_for_user_urls.lock().clone())
    }

    pub(super) fn log(&self, job_id: &str) -> JobLog {
        JobLog::open(&self.log_dir, job_id, JOB_LOG_BUFFER_CAP)
    }

    pub(super) fn forget_job(&self, job_id: &str) {
        use gradient_worker_client::correlation as c;
        c::forget_cache_waiters_for_job(&self.cache_waiters, job_id);
        c::forget_known_derivation_waiters_for_job(&self.known_derivation_waiters, job_id);
        c::forget_import_waiters_for_job(&self.import_waiters, job_id);
        c::forget_input_waiters_for_job(&self.input_waiters, job_id);
        self.nar_recv.forget_job(job_id);
        self.eval_cache_recv.forget_job(job_id);
        self.eval_shard_replies.forget_job(job_id);
        self.uploads.forget_job(job_id);
    }

    pub(super) fn report_busy(&self, held: usize) {
        let busy = self.registry.lock().len() + held;
        exit_clock::clock().report(self.busy_session, busy, Instant::now());
    }

    pub(super) async fn send_final_report(&self, kind: JobKind, report: ClientMessage) {
        if let ClientMessage::JobCompleted { assignment_id, .. }
        | ClientMessage::JobFailed { assignment_id, .. } = &report
        {
            self.reporting.lock().insert(assignment_id.clone(), kind);
        }
        let _ = self.writer.send(report).await;
    }

    pub(crate) fn running_assignments(&self) -> Vec<RunningAssignment> {
        let mut running = self.registry.lock().running_assignments();
        let queued = self.writer.queued_final_reports();
        let mut reporting = self.reporting.lock();
        reporting.retain(|assignment_id, _| queued.contains(assignment_id));
        running.extend(
            reporting
                .iter()
                .map(|(assignment_id, kind)| RunningAssignment {
                    assignment_id: assignment_id.clone(),
                    kind: kind.clone(),
                }),
        );
        running
    }

    pub(crate) async fn start_session(&self, writer: ProtoWriter) -> Result<u64> {
        self.writer.attach(writer).await?;
        let session = self
            .writer
            .current_session()
            .context("the session ended while it started")?;
        let logs = self.registry.lock().logs();
        for log in logs {
            log.release_hold();
            log.spawn_upload_task(&self.writer);
        }
        Ok(session)
    }

    pub(crate) fn set_job_log_paused(&self, job_id: &str, hold_logs_back: bool) {
        let Some(log) = self.registry.lock().log(job_id) else {
            debug!(%job_id, "the server paused or continued the log of no running job");
            return;
        };
        if hold_logs_back {
            log.hold_log();
        } else {
            log.release_hold();
            log.spawn_upload_task(&self.writer);
        }
    }

    pub(crate) fn end_session(&self) {
        self.writer.detach();
        let mut registry = self.registry.lock();
        registry.close_guest_channels();
        let members = registry.abort_non_vm_members();
        let waiting = registry.abort_awaiting_last_input();
        drop(registry);
        self.recount_running_jobs();
        debug!(members, waiting, "session ended");
    }
}

impl Drop for WorkerJobs {
    fn drop(&mut self) {
        exit_clock::clock().report(self.busy_session, 0, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::failure::JobAborted;
    use crate::worker::slots::JobSlotCounts;
    use std::time::Duration;

    use gradient_wire::messages::JobUpdateKind;
    use gradient_wire::traits::JobReporter as _;

    fn registry() -> (JobRegistry, mpsc::UnboundedReceiver<JobDone>) {
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        (
            JobRegistry {
                running: HashMap::new(),
                channel_jobs: HashMap::new(),
                done_tx,
            },
            done_rx,
        )
    }

    fn log() -> JobLog {
        JobLog::open(&std::env::temp_dir(), "unused", JOB_LOG_BUFFER_CAP)
    }

    fn worker_jobs() -> (WorkerJobs, tempfile::TempDir) {
        let base = tempfile::tempdir().unwrap();
        let config = WorkerConfig {
            base_dir: base.path().to_owned(),
            ..WorkerConfig::default()
        };
        let slot_usage = JobSlotCounts::new(1, 1, 0).register_session().usage();
        (WorkerJobs::new(&config, slot_usage), base)
    }

    impl WorkerJobs {
        fn register_waiting(&self, job_id: &str, assignment_id: &str) -> Registered {
            self.register(
                job_id.to_owned(),
                JobKind::Build,
                assignment_id.to_owned(),
                None,
                true,
            )
        }
    }

    #[tokio::test]
    async fn a_waiting_job_is_not_listed_in_running_jobs_until_its_inputs_are_committed() {
        let (jobs, _base) = worker_jobs();
        let _waiting = jobs.register_waiting("a", "as1");

        assert_eq!(jobs.running_assignments(), vec![]);
        assert!(jobs.deliver_inputs("a", vec![]));
        assert_eq!(jobs.running_assignments().len(), 1);
    }

    #[tokio::test]
    async fn a_session_end_aborts_waiting_jobs_and_turns_away_their_reassignment() {
        let (jobs, _base) = worker_jobs();
        let waiting = jobs.register_waiting("a", "as1");

        jobs.end_session();

        assert!(waiting.abort.is_aborted());
        assert_eq!(jobs.running_assignments(), vec![]);
        assert_eq!(
            jobs.registry.lock().readopt("a", "as2"),
            Readoption::Aborting,
            "the old task must stop before the job runs again"
        );
        assert_eq!(waiting.assignment_id.get(), "as1");
    }

    #[test]
    fn a_reassigned_running_job_keeps_its_task_and_takes_the_new_assignment_id() {
        let (mut jobs, _done_rx) = registry();
        let registered = jobs.register(
            "job-1".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            None,
            log(),
            false,
        );

        assert_eq!(jobs.readopt("job-1", "dispatch-2"), Readoption::Readopted);

        assert_eq!(
            registered.assignment_id.get(),
            "dispatch-2",
            "the task reports under the new id"
        );
        assert_eq!(
            jobs.active(JobKind::Build),
            1,
            "no second task is registered"
        );
        assert!(jobs.abort("job-1"));
        assert!(
            registered.abort.is_aborted(),
            "the first task still hears the abort"
        );
        assert_eq!(
            jobs.readopt("job-9", "dispatch-3"),
            Readoption::NotRunning,
            "an unknown job is a fresh assignment"
        );
    }

    #[test]
    fn an_aborted_job_assigned_again_is_refused_and_keeps_its_assignment_id() {
        let (mut jobs, _done_rx) = registry();
        let registered = jobs.register(
            "job-1".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            None,
            log(),
            false,
        );
        assert!(jobs.abort("job-1"));

        assert_eq!(jobs.readopt("job-1", "dispatch-2"), Readoption::Aborting);

        assert_eq!(
            registered.assignment_id.get(),
            "dispatch-1",
            "the aborted task must not report under the new assignment"
        );
    }

    #[test]
    fn a_kept_exec_job_survives_a_worker_stop() {
        let (mut jobs, _done_rx) = registry();
        let build = jobs.register(
            "build:x".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            None,
            log(),
            false,
        );
        let exec = jobs.register(
            "exec:y".to_owned(),
            JobKind::Exec,
            "dispatch-2".to_owned(),
            None,
            log(),
            false,
        );

        assert_eq!(jobs.abort_for_stop(true), 1);

        assert!(build.abort.is_aborted());
        assert!(!exec.abort.is_aborted());
        assert!(!jobs.is_idle_for_stop(true));
        jobs.finish("build:x");
        assert!(jobs.is_idle_for_stop(true));
        assert!(!jobs.is_idle_for_stop(false));
    }

    #[test]
    fn phase_end_stop_clears_keep_vm() {
        let (mut jobs, _done_rx) = registry();
        let exec = jobs.register(
            "exec:y".to_owned(),
            JobKind::Exec,
            "dispatch-1".to_owned(),
            None,
            log(),
            false,
        );
        assert!(jobs.keep_vm_running("exec:y", true));

        assert!(jobs.stop_at_phase_end("exec:y"));

        assert!(!*exec.exec_inbox.keep_vm_running.borrow());
        assert!(*exec.exec_inbox.stop_at_phase_end.borrow());
    }

    #[test]
    fn a_stopped_worker_aborts_its_exec_jobs_too() {
        let (mut jobs, _done_rx) = registry();
        let build = jobs.register(
            "build:x".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            None,
            log(),
            false,
        );
        let exec = jobs.register(
            "exec:y".to_owned(),
            JobKind::Exec,
            "dispatch-2".to_owned(),
            None,
            log(),
            false,
        );

        assert_eq!(jobs.abort_for_stop(false), 2);

        assert!(build.abort.is_aborted());
        assert!(exec.abort.is_aborted());
    }

    #[test]
    fn aborting_an_attempt_stops_only_its_members() {
        let (mut jobs, _done_rx) = registry();
        let member = jobs.register(
            "build:x".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            Some("a1".to_owned()),
            log(),
            false,
        );
        let single = jobs.register(
            "build:y".to_owned(),
            JobKind::Build,
            "dispatch-2".to_owned(),
            None,
            log(),
            false,
        );

        assert_eq!(jobs.abort_attempt("a1"), 1);

        assert!(member.abort.is_aborted(), "the member hears the abort");
        assert!(!single.abort.is_aborted(), "a single job keeps running");
    }

    #[test]
    fn finishing_a_job_hands_back_its_current_assignment_id() {
        let (mut jobs, _done_rx) = registry();
        jobs.register(
            "job-1".to_owned(),
            JobKind::Flake,
            "dispatch-1".to_owned(),
            None,
            log(),
            false,
        );
        jobs.readopt("job-1", "dispatch-2");

        let job = jobs.finish("job-1").expect("the job was running");

        assert_eq!(job.assignment_id.get(), "dispatch-2");
        assert_eq!(jobs.len(), 0);
        assert!(jobs.finish("job-1").is_none());
    }

    #[tokio::test]
    async fn dropping_the_jobs_of_a_dialed_worker_stops_every_job() {
        let (jobs, _base) = worker_jobs();
        let waiting = jobs.register(
            "build:x".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            None,
            false,
        );
        let idle = jobs.register(
            "eval:y".to_owned(),
            JobKind::Flake,
            "dispatch-2".to_owned(),
            None,
            false,
        );
        let mut job = std::pin::pin!(super::super::message_loop::until_aborted(
            std::future::pending(),
            waiting.abort
        ));
        assert!(futures::poll!(job.as_mut()).is_pending());

        drop(jobs);

        let err = tokio::time::timeout(std::time::Duration::from_secs(5), job)
            .await
            .expect("the job stops once its worker is gone")
            .expect_err("a job of a dropped worker fails");
        assert!(
            err.downcast_ref::<JobAborted>().is_some(),
            "reported as an abort: {err:#}"
        );
        assert!(
            idle.abort.is_aborted(),
            "a job between checkpoints sees it too"
        );
    }

    #[tokio::test]
    async fn a_running_job_survives_the_session_end_and_is_listed() {
        let (jobs, _base) = worker_jobs();
        let registered = jobs.register(
            "job-1".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            None,
            false,
        );

        jobs.end_session();

        assert!(!registered.abort.is_aborted());
        assert_eq!(
            jobs.running_assignments(),
            vec![RunningAssignment {
                assignment_id: "dispatch-1".into(),
                kind: JobKind::Build,
            }]
        );
    }

    #[tokio::test]
    async fn a_session_end_aborts_build_members_and_keeps_vm_members_listed() {
        let (jobs, _base) = worker_jobs();
        let single = jobs.register(
            "build:x".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            None,
            false,
        );
        let member = jobs.register(
            "build:y".to_owned(),
            JobKind::Build,
            "dispatch-2".to_owned(),
            Some("a1".to_owned()),
            false,
        );
        let node = jobs.register(
            "exec:z".to_owned(),
            JobKind::Exec,
            "dispatch-3".to_owned(),
            Some("a2".to_owned()),
            false,
        );

        jobs.end_session();

        assert!(!single.abort.is_aborted());
        assert!(member.abort.is_aborted());
        assert!(!node.abort.is_aborted());
        let mut listed: Vec<String> = jobs
            .running_assignments()
            .into_iter()
            .map(|running| running.assignment_id)
            .collect();
        listed.sort();
        assert_eq!(listed, ["dispatch-1", "dispatch-3"]);
    }

    #[tokio::test]
    async fn a_final_report_queued_while_detached_keeps_its_assignment_listed() {
        let (jobs, _base) = worker_jobs();
        jobs.send_final_report(
            JobKind::Build,
            ClientMessage::JobCompleted {
                job_id: "build:1".into(),
                assignment_id: "dispatch-1".into(),
                spans: vec![],
                elapsed_ms: 1,
            },
        )
        .await;

        assert_eq!(
            jobs.running_assignments(),
            vec![RunningAssignment {
                assignment_id: "dispatch-1".into(),
                kind: JobKind::Build,
            }],
            "the server must hold the assignment until the report arrives"
        );

        let session = gradient_worker_client::testing::mock_session().await;
        jobs.writer.attach(session.writer.clone()).await.unwrap();
        assert!(jobs.running_assignments().is_empty());
    }

    fn completed(job_id: &str, assignment_id: &str) -> ClientMessage {
        ClientMessage::JobCompleted {
            job_id: job_id.into(),
            assignment_id: assignment_id.into(),
            spans: vec![],
            elapsed_ms: 1,
        }
    }

    async fn reported_into_an_ended_session(jobs: &WorkerJobs) {
        let session = gradient_worker_client::testing::mock_session().await;
        jobs.start_session(session.writer.clone()).await.unwrap();
        jobs.send_final_report(JobKind::Build, completed("build:1", "dispatch-1"))
            .await;
        jobs.end_session();
    }

    #[tokio::test]
    async fn a_final_report_sent_before_the_session_ended_keeps_its_assignment_listed() {
        let (jobs, _base) = worker_jobs();

        reported_into_an_ended_session(&jobs).await;

        assert_eq!(
            jobs.running_assignments(),
            vec![RunningAssignment {
                assignment_id: "dispatch-1".into(),
                kind: JobKind::Build,
            }],
            "the report may have died in the socket"
        );
    }

    async fn received_eval_result_names(
        session: &mut gradient_worker_client::testing::MockSession,
        count: usize,
    ) -> Vec<(u64, Vec<String>)> {
        let mut received = Vec::new();
        while received.len() < count {
            let message = tokio::time::timeout(Duration::from_secs(5), session.server.recv())
                .await
                .expect("the worker sends every result")
                .expect("the session is open");
            let ClientMessage::JobUpdate {
                update: JobUpdateKind::EvalResult { warnings, .. },
                update_number,
                ..
            } = message
            else {
                panic!("expected an evaluation result, received {message:?}");
            };
            received.push((update_number, warnings));
        }
        received
    }

    #[tokio::test]
    async fn unacknowledged_results_reach_the_next_session_in_order_before_the_final_report() {
        let (jobs, _base) = worker_jobs();
        let registered = jobs.register_waiting("eval:1", "as1");
        let updater = jobs.updater(
            "eval:1".to_owned(),
            registered.assignment_id,
            registered.timeline,
            registered.log,
            None,
        );
        let mut first = gradient_worker_client::testing::mock_session().await;
        jobs.start_session(first.writer.clone()).await.unwrap();
        for name in ["a", "b", "c", "d"] {
            updater
                .report_eval_result(vec![], vec![name.to_owned()], vec![])
                .await
                .unwrap();
        }
        let sent = received_eval_result_names(&mut first, 4).await;
        assert!(jobs.writer.remove_acknowledged_job_update(sent[1].0));

        jobs.end_session();
        jobs.send_final_report(JobKind::Flake, completed("eval:1", "as1"))
            .await;
        let mut second = gradient_worker_client::testing::mock_session().await;
        jobs.start_session(second.writer.clone()).await.unwrap();

        let resent = received_eval_result_names(&mut second, 3).await;
        assert_eq!(resent, [sent[0].clone(), sent[2].clone(), sent[3].clone()]);
        assert_eq!(
            second.server.recv().await.unwrap(),
            completed("eval:1", "as1")
        );
    }

    #[tokio::test]
    async fn a_paused_job_log_stays_on_disk_until_the_server_continues_it() {
        let (jobs, _base) = worker_jobs();
        let registered = jobs.register(
            "build:1".to_owned(),
            JobKind::Build,
            "as1".to_owned(),
            None,
            false,
        );
        let mut session = gradient_worker_client::testing::mock_session().await;
        jobs.start_session(session.writer.clone()).await.unwrap();

        jobs.set_job_log_paused("build:1", true);
        jobs.set_job_log_paused("build:of-an-ended-job", true);
        registered.log.send(&jobs.writer, b"line".to_vec()).await;
        registered.log.flush(&jobs.writer).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), session.server.recv())
                .await
                .is_err()
        );

        jobs.set_job_log_paused("build:1", false);
        assert_eq!(
            session.server.recv().await.unwrap(),
            ClientMessage::LogChunk {
                job_id: "build:1".into(),
                data: b"line".to_vec().into(),
            }
        );
    }

    #[tokio::test]
    async fn an_abort_of_a_reported_job_stops_listing_it() {
        let (jobs, _base) = worker_jobs();
        reported_into_an_ended_session(&jobs).await;

        assert!(!jobs.abort_job("build:1"));

        assert!(jobs.running_assignments().is_empty());
    }

    #[tokio::test]
    async fn a_new_assignment_of_a_reported_job_stops_listing_the_old_one() {
        let (jobs, _base) = worker_jobs();
        reported_into_an_ended_session(&jobs).await;

        jobs.register(
            "build:1".to_owned(),
            JobKind::Build,
            "dispatch-2".to_owned(),
            None,
            false,
        );

        assert_eq!(
            jobs.running_assignments(),
            vec![RunningAssignment {
                assignment_id: "dispatch-2".into(),
                kind: JobKind::Build,
            }]
        );
    }

    #[test]
    fn a_channel_reaches_its_job_and_unknown_jobs_are_refused() {
        let (mut jobs, _done_rx) = registry();
        let mut a = jobs.register(
            "exec:a".to_owned(),
            JobKind::Exec,
            "d-a".to_owned(),
            None,
            log(),
            false,
        );
        let mut b = jobs.register(
            "exec:b".to_owned(),
            JobKind::Exec,
            "d-b".to_owned(),
            None,
            log(),
            false,
        );
        let data = |channel_id| GuestChannelCommand::Data {
            channel_id,
            data: b"ls
"
            .to_vec(),
        };

        assert_eq!(
            jobs.open_guest_channel("exec:b", 9, GuestChannelKind::Console, Some(1024)),
            GuestCommandDelivery::Delivered
        );
        assert_eq!(
            b.exec_inbox.channels.try_recv().ok(),
            Some(GuestChannelCommand::Open {
                channel_id: 9,
                kind: GuestChannelKind::Console,
                max_unread_output_bytes: Some(1024)
            })
        );
        assert!(a.exec_inbox.channels.try_recv().is_err());
        assert_eq!(
            jobs.route_guest_channel(data(9)),
            GuestCommandDelivery::Delivered
        );
        assert_eq!(b.exec_inbox.channels.try_recv().ok(), Some(data(9)));
        assert_eq!(
            jobs.open_guest_channel("exec:x", 10, GuestChannelKind::Console, None),
            GuestCommandDelivery::NoRunningJob
        );
        assert_eq!(
            jobs.route_guest_channel(data(10)),
            GuestCommandDelivery::NoRunningJob
        );
    }

    #[test]
    fn a_full_queue_closes_the_channel_and_never_drops_a_close() {
        let (mut jobs, _done_rx) = registry();
        let mut job = jobs.register(
            "exec:a".to_owned(),
            JobKind::Exec,
            "d-a".to_owned(),
            None,
            log(),
            false,
        );
        let mut open = |channel_id| {
            jobs.open_guest_channel("exec:a", channel_id, GuestChannelKind::Console, None)
        };
        assert_eq!(open(8), GuestCommandDelivery::Delivered);
        assert_eq!(open(9), GuestCommandDelivery::Delivered);
        let input = GuestChannelCommand::Data {
            channel_id: 9,
            data: vec![0],
        };
        for _ in 2..GUEST_CHANNEL_INBOX {
            assert_eq!(
                jobs.route_guest_channel(input.clone()),
                GuestCommandDelivery::Delivered
            );
        }

        assert_eq!(
            jobs.route_guest_channel(input.clone()),
            GuestCommandDelivery::QueueFull { channel_id: 9 }
        );
        assert_eq!(
            jobs.route_guest_channel(input),
            GuestCommandDelivery::NoRunningJob
        );
        assert_eq!(
            jobs.route_guest_channel(GuestChannelCommand::Close { channel_id: 8 }),
            GuestCommandDelivery::Delivered
        );

        let queued: Vec<_> =
            std::iter::from_fn(|| job.exec_inbox.channels.try_recv().ok()).collect();
        assert_eq!(
            queued[GUEST_CHANNEL_INBOX..],
            [
                GuestChannelCommand::Close { channel_id: 9 },
                GuestChannelCommand::Close { channel_id: 8 }
            ]
        );
    }

    #[test]
    fn exec_job_read_byte_count_watch_channel_grows_then_removed_on_guest_channel_close() {
        let (mut jobs, _done_rx) = registry();
        let mut job = jobs.register(
            "exec:a".to_owned(),
            JobKind::Exec,
            "d-a".to_owned(),
            None,
            log(),
            false,
        );
        let mut channel_read_totals_watch = job.exec_inbox.channel_read_totals_watch.clone();
        jobs.open_guest_channel("exec:a", 9, GuestChannelKind::Console, Some(1024));

        jobs.record_guest_channel_total_output_bytes_read(9, 500);
        jobs.record_guest_channel_total_output_bytes_read(10, 700);
        assert!(channel_read_totals_watch.has_changed().unwrap());
        assert_eq!(
            *channel_read_totals_watch.borrow_and_update(),
            GuestChannelReadBytesByChannelId::from([(9, 500)])
        );
        jobs.record_guest_channel_total_output_bytes_read(9, 300);
        assert!(!channel_read_totals_watch.has_changed().unwrap());

        jobs.route_guest_channel(GuestChannelCommand::Close { channel_id: 9 });
        assert!(channel_read_totals_watch.borrow().is_empty());
        assert!(job.exec_inbox.channels.try_recv().is_ok());
    }

    #[tokio::test]
    async fn a_session_end_closes_the_channels_of_every_exec_job() {
        let (jobs, _base) = worker_jobs();
        let mut a = jobs.register(
            "exec:a".to_owned(),
            JobKind::Exec,
            "d-a".to_owned(),
            None,
            false,
        );
        let mut b = jobs.register(
            "exec:b".to_owned(),
            JobKind::Exec,
            "d-b".to_owned(),
            None,
            false,
        );

        jobs.end_session();

        assert_eq!(
            a.exec_inbox.channels.try_recv().ok(),
            Some(GuestChannelCommand::CloseAll)
        );
        assert_eq!(
            b.exec_inbox.channels.try_recv().ok(),
            Some(GuestChannelCommand::CloseAll)
        );
        assert!(!a.abort.is_aborted() && !b.abort.is_aborted());
    }

    #[test]
    fn logs_of_resumed_jobs_survive_the_start_cleanup() {
        let base = tempfile::tempdir().unwrap();
        let config = WorkerConfig {
            base_dir: base.path().to_owned(),
            ..WorkerConfig::default()
        };
        let dir = config.job_log_dir();
        std::fs::create_dir_all(&dir).unwrap();
        for file in [
            "exec_1.log",
            "exec_1.accepted",
            "build_2.log",
            "build_2.offset",
        ] {
            std::fs::write(dir.join(file), "x").unwrap();
        }

        clear_job_logs(&config, &["exec:1".to_owned()]).unwrap();

        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["exec_1.accepted", "exec_1.log"]);
    }

    #[tokio::test]
    async fn a_job_of_a_dropped_worker_gives_up_its_buffered_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:1", JOB_LOG_BUFFER_CAP);
        let writer = ReconnectingWriter::new();
        log.send(&writer, b"unsent".to_vec()).await;
        log.flush(&writer).await;
        assert!(dir.path().join("build_1.log").exists());
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        drop(done_rx);

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            report_when_drained(log, &writer, done_tx, ("build:1".to_owned(), Ok(()))),
        )
        .await
        .expect("nobody can replay the log once the worker is gone");
        assert!(!dir.path().join("build_1.log").exists());
    }

    #[derive(Clone, Default)]
    struct SentChunks(Arc<Mutex<Vec<u8>>>);

    impl LogChunkSender for SentChunks {
        async fn send_now(&self, msg: ClientMessage) -> Result<()> {
            if let ClientMessage::LogChunk { data, .. } = msg {
                self.0.lock().extend_from_slice(&data);
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_last_lines_go_out_before_the_job_reports_done() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:1", JOB_LOG_BUFFER_CAP);
        let sent = SentChunks::default();
        log.send(&sent, b"last line\n".to_vec()).await;
        let (done_tx, mut done_rx) = mpsc::unbounded_channel();

        report_when_drained(log, &sent, done_tx, ("build:1".to_owned(), Ok(()))).await;

        assert!(done_rx.try_recv().is_ok());
        assert_eq!(*sent.0.lock(), b"last line\n");
    }
}
