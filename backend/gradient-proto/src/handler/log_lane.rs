/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, LazyLock, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use gradient_db::build_log_chunks::LogAttempt;
use gradient_db::status::build_log_upload::BuildLogChunkWriter;
use gradient_db::{DbContext, WorkerDb};
use gradient_storage::LogStorage;
use gradient_types::ids::{BuildAttemptId, DispatchedJobId, ExecJobAttemptId};
use gradient_util::shutdown::{CancellationToken, Shutdown};
use gradient_util::sync::Mutex;
use gradient_wire::PAUSE_JOB_LOG_SINCE;
use gradient_wire::messages::ServerMessage;
use gradient_wire::session::frame::{ProtoWriter, SendError};
use tokio::sync::{
    AcquireError, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore, SemaphorePermit, mpsc, oneshot,
};
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;

const PAUSE_LOG_BYTES: usize = 512 * 1024;

const JOB_LOG_CONTINUE_LIMIT_BYTES: usize = 256 * 1024;

const SESSION_PAUSE_LOG_BYTES: usize = 32 * 1024 * 1024;

const SESSION_LOG_BYTES_LIMIT: usize = 64 * 1024 * 1024;

const MAX_CONCURRENT_LOG_WRITES: usize = 4;

const MIN_COUNTED_CHUNK_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum LogTarget {
    Build(DispatchedJobId),
    ExecAttempt(ExecJobAttemptId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LogsToFinish {
    FinishTargetLog(LogTarget),
    SessionLogsFinished,
}

enum Entry {
    Chunk {
        job_id: String,
        data: Vec<u8>,
        counted_bytes: OwnedSemaphorePermit,
    },
    Finish(oneshot::Sender<()>),
    After(oneshot::Receiver<()>),
}

pub(super) struct LogLane {
    writer: Arc<LogWriter>,
    _pause_continue_task: Option<AbortOnDropHandle<()>>,
}

struct LogQueue {
    entries: mpsc::UnboundedSender<Entry>,
    job_finished_token: CancellationToken,
    job_id: String,
    waiting_bytes: usize,
    paused: bool,
}

struct LogWriter {
    shutdown: Shutdown,
    append: Box<dyn Fn(LogTarget, Vec<u8>) -> BoxFuture<'static, ()> + Send + Sync>,
    finish: Arc<dyn Fn(LogsToFinish) -> BoxFuture<'static, ()> + Send + Sync>,
    by_target: Mutex<HashMap<LogTarget, LogQueue>>,
    session_free_bytes: Arc<Semaphore>,
    log_write_slots: Semaphore,
    finished_job_log_slots: Semaphore,
    worker_control_sender: Option<mpsc::UnboundedSender<ServerMessage>>,
    _finish_logs_sender: oneshot::Sender<()>,
}

/// One lock per log for the whole server process. After a reconnect, the new session can write to the log only after the old session has written the lines still in its queue.
static LOG_LOCKS: LazyLock<Mutex<HashMap<LogTarget, Weak<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Mutex::default);

async fn acquire_write_lock(target: LogTarget) -> OwnedMutexGuard<()> {
    let lock = {
        let mut locks = LOG_LOCKS.lock();
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = locks
            .get(&target)
            .and_then(Weak::upgrade)
            .unwrap_or_default();
        locks.insert(target, Arc::downgrade(&lock));
        lock
    };
    lock.lock_owned().await
}

impl LogWriter {
    fn enqueue_entry(self: &Arc<Self>, target: LogTarget, entry: Entry) {
        let mut by_target = self.by_target.lock();
        let queue = by_target.entry(target).or_insert_with(|| {
            let (entries, waiting) = mpsc::unbounded_channel();
            let job_finished_token = CancellationToken::new();
            self.shutdown.spawn(Arc::clone(self).flush_entries(
                target,
                waiting,
                job_finished_token.clone(),
            ));
            LogQueue {
                entries,
                job_finished_token,
                job_id: String::new(),
                waiting_bytes: 0,
                paused: false,
            }
        });
        let is_chunk = matches!(entry, Entry::Chunk { .. });
        match &entry {
            Entry::Chunk {
                job_id,
                counted_bytes,
                ..
            } => {
                queue.job_id.clone_from(job_id);
                queue.waiting_bytes += counted_bytes.num_permits();
            }
            Entry::Finish(_) => queue.job_finished_token.cancel(),
            Entry::After(_) => {}
        }
        let _ = queue.entries.send(entry);
        if is_chunk {
            self.pause_job_with_most_waiting_bytes(&mut by_target);
        }
    }

    fn pause_job_with_most_waiting_bytes(&self, by_target: &mut HashMap<LogTarget, LogQueue>) {
        if let Some(worker) = &self.worker_control_sender
            && let Some(queue) = by_target
                .values_mut()
                .filter(|queue| {
                    !queue.paused
                        && queue.waiting_bytes > 0
                        && !queue.job_finished_token.is_cancelled()
                })
                .max_by_key(|queue| queue.waiting_bytes)
            && (queue.waiting_bytes >= PAUSE_LOG_BYTES || self.waiting_bytes_reached_pause())
        {
            queue.paused = true;
            let _ = worker.send(ServerMessage::SetJobLogPaused {
                job_id: queue.job_id.clone(),
                hold_logs_back: true,
            });
        }
    }

    fn waiting_bytes_reached_pause(&self) -> bool {
        let free = self.session_free_bytes.available_permits();
        SESSION_LOG_BYTES_LIMIT - free >= SESSION_PAUSE_LOG_BYTES
    }

    async fn flush_entries(
        self: Arc<Self>,
        target: LogTarget,
        mut waiting: mpsc::UnboundedReceiver<Entry>,
        job_finished_token: CancellationToken,
    ) {
        let _write_lock = acquire_write_lock(target).await;
        while let Some(entry) = self.take_next_entry(target, &mut waiting) {
            match entry {
                Entry::Chunk {
                    data,
                    counted_bytes,
                    ..
                } => {
                    let slot = self.wait_for_write_slot(&job_finished_token).await;
                    (self.append)(target, data).await;
                    drop(slot);
                    self.chunk_written(target, counted_bytes);
                }
                Entry::Finish(done) => {
                    let _slot = self.wait_for_write_slot(&job_finished_token).await;
                    (self.finish)(LogsToFinish::FinishTargetLog(target)).await;
                    let _ = done.send(());
                }
                Entry::After(applied) => {
                    let _ = applied.await;
                }
            }
        }
    }

    fn take_next_entry(
        &self,
        target: LogTarget,
        waiting: &mut mpsc::UnboundedReceiver<Entry>,
    ) -> Option<Entry> {
        let mut by_target = self.by_target.lock();
        let next = waiting.try_recv().ok();
        if next.is_none() {
            by_target.remove(&target);
        }
        next
    }

    async fn wait_for_write_slot(
        &self,
        job_finished_token: &CancellationToken,
    ) -> Result<SemaphorePermit<'_>, AcquireError> {
        tokio::select! {
            slot = self.log_write_slots.acquire() => slot,
            slot = async {
                job_finished_token.cancelled().await;
                self.finished_job_log_slots.acquire().await
            } => slot,
        }
    }

    fn chunk_written(&self, target: LogTarget, counted_bytes: OwnedSemaphorePermit) {
        let mut by_target = self.by_target.lock();
        let Some(queue) = by_target.get_mut(&target) else {
            return;
        };
        queue.waiting_bytes -= counted_bytes.num_permits();
        let caught_up = queue.waiting_bytes == 0
            || (queue.waiting_bytes <= JOB_LOG_CONTINUE_LIMIT_BYTES
                && !self.waiting_bytes_reached_pause());
        if queue.paused
            && caught_up
            && let Some(worker) = &self.worker_control_sender
        {
            queue.paused = false;
            let _ = worker.send(ServerMessage::SetJobLogPaused {
                job_id: queue.job_id.clone(),
                hold_logs_back: false,
            });
        }
    }
}

async fn forward_pause_continue(
    writer: ProtoWriter,
    mut messages: mpsc::UnboundedReceiver<ServerMessage>,
) {
    while let Some(message) = messages.recv().await {
        while writer.send_msg(&message).await == Err(SendError::Stalled) {}
    }
}

#[derive(Default)]
struct UnfinishedAttempts {
    by_build: HashMap<DispatchedJobId, BuildAttemptId>,
    exec: HashSet<ExecJobAttemptId>,
}

impl UnfinishedAttempts {
    fn take(&mut self, logs: LogsToFinish) -> Vec<LogAttempt> {
        match logs {
            LogsToFinish::FinishTargetLog(LogTarget::Build(assignment)) => self
                .by_build
                .remove(&assignment)
                .map(LogAttempt::from)
                .into_iter()
                .collect(),
            LogsToFinish::FinishTargetLog(LogTarget::ExecAttempt(attempt)) => self
                .exec
                .take(&attempt)
                .map(LogAttempt::from)
                .into_iter()
                .collect(),
            LogsToFinish::SessionLogsFinished => self
                .by_build
                .drain()
                .map(|(_, attempt)| attempt.into())
                .chain(self.exec.drain().map(LogAttempt::from))
                .collect(),
        }
    }
}

type SharedUnfinishedAttempts = Arc<Mutex<UnfinishedAttempts>>;

impl LogLane {
    #[cfg(test)]
    pub(super) fn spawn<F, Fut>(shutdown: &Shutdown, append: F) -> Self
    where
        F: Fn(LogTarget, Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        Self::spawn_with_finish(shutdown, None, append, |_| async {})
    }

    pub(super) fn spawn_with_finish<F, Fut, G, GFut>(
        shutdown: &Shutdown,
        writer: Option<&ProtoWriter>,
        append: F,
        finish: G,
    ) -> Self
    where
        F: Fn(LogTarget, Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
        G: Fn(LogsToFinish) -> GFut + Send + Sync + 'static,
        GFut: Future<Output = ()> + Send + 'static,
    {
        let (worker_control_sender, pause_continue_task) = writer
            .filter(|writer| writer.version() >= PAUSE_JOB_LOG_SINCE)
            .map(|writer| {
                let (sender, messages) = mpsc::unbounded_channel();
                let task = shutdown.spawn(forward_pause_continue(writer.clone(), messages));
                (sender, AbortOnDropHandle::new(task))
            })
            .unzip();
        let finish: Arc<dyn Fn(LogsToFinish) -> BoxFuture<'static, ()> + Send + Sync> =
            Arc::new(move |logs| finish(logs).boxed());
        let (_finish_logs_sender, all_logs_written) = oneshot::channel();
        let finish_session_logs = Arc::clone(&finish);
        shutdown.spawn(async move {
            let _ = all_logs_written.await;
            finish_session_logs(LogsToFinish::SessionLogsFinished).await;
        });
        Self {
            writer: Arc::new(LogWriter {
                shutdown: shutdown.clone(),
                append: Box::new(move |target, data| append(target, data).boxed()),
                finish,
                by_target: Mutex::default(),
                session_free_bytes: Arc::new(Semaphore::new(SESSION_LOG_BYTES_LIMIT)),
                log_write_slots: Semaphore::new(MAX_CONCURRENT_LOG_WRITES),
                finished_job_log_slots: Semaphore::new(MAX_CONCURRENT_LOG_WRITES),
                worker_control_sender,
                _finish_logs_sender,
            }),
            _pause_continue_task: pause_continue_task,
        }
    }

    pub(super) fn to_storage(ctx: &DbContext, session: &ProtoWriter) -> Self {
        let writer = Arc::new(BuildLogChunkWriter::new(
            ctx.config.log.chunk_bytes.get(),
            ctx.memory.build_log_write_states.clone(),
        ));
        let unfinished_attempts = SharedUnfinishedAttempts::default();
        let (db, log_storage) = (ctx.worker_db.clone(), Arc::clone(&ctx.storage.log_storage));
        let append = {
            let (db, log_storage, writer, unfinished_attempts) = (
                db.clone(),
                Arc::clone(&log_storage),
                Arc::clone(&writer),
                Arc::clone(&unfinished_attempts),
            );
            move |target, data: Vec<u8>| {
                let (db, log_storage, writer, unfinished_attempts) = (
                    db.clone(),
                    Arc::clone(&log_storage),
                    Arc::clone(&writer),
                    Arc::clone(&unfinished_attempts),
                );
                async move {
                    append_to_storage(
                        &db,
                        log_storage.as_ref(),
                        &writer,
                        &unfinished_attempts,
                        target,
                        &data,
                    )
                    .await
                }
            }
        };
        Self::spawn_with_finish(&ctx.shutdown, Some(session), append, move |logs| {
            let (db, log_storage, writer) =
                (db.clone(), Arc::clone(&log_storage), Arc::clone(&writer));
            let attempts = unfinished_attempts.lock().take(logs);
            async move {
                for attempt in attempts {
                    finish_attempt_log(&db, log_storage.as_ref(), &writer, attempt).await;
                }
            }
        })
    }

    /// Workers on older protocol versions can't pause the job log. That session can wait at the limit here instead.
    pub(super) async fn append(&self, target: LogTarget, job_id: &str, data: Vec<u8>) {
        let bytes = data
            .len()
            .clamp(MIN_COUNTED_CHUNK_BYTES, SESSION_LOG_BYTES_LIMIT);
        let Ok(counted_bytes) = Arc::clone(&self.writer.session_free_bytes)
            .acquire_many_owned(u32::try_from(bytes).unwrap_or(u32::MAX))
            .await
        else {
            return;
        };
        self.writer.enqueue_entry(
            target,
            Entry::Chunk {
                job_id: job_id.to_owned(),
                data,
                counted_bytes,
            },
        );
    }

    pub(super) fn after(&self, target: LogTarget, applied: oneshot::Receiver<()>) {
        self.writer.enqueue_entry(target, Entry::After(applied));
    }

    pub(super) fn finished(&self, target: Option<LogTarget>) -> oneshot::Receiver<()> {
        let (done, finished) = oneshot::channel();
        if let Some(target) = target {
            self.writer.enqueue_entry(target, Entry::Finish(done));
        }
        finished
    }
}

async fn finish_attempt_log(
    db: &WorkerDb,
    log_storage: &dyn LogStorage,
    writer: &BuildLogChunkWriter,
    attempt: impl Into<LogAttempt>,
) {
    let attempt = attempt.into();
    if let Err(e) = writer.finish_attempt_log(db, log_storage, attempt).await {
        debug!(?attempt, error = format!("{e:#}"), "log chunk store failed");
    }
}

async fn append_to_storage(
    db: &WorkerDb,
    log_storage: &dyn LogStorage,
    writer: &BuildLogChunkWriter,
    unfinished_attempts: &SharedUnfinishedAttempts,
    target: LogTarget,
    data: &[u8],
) {
    let text = String::from_utf8_lossy(data);
    let appended = match target {
        LogTarget::ExecAttempt(attempt) => {
            unfinished_attempts.lock().exec.insert(attempt);
            writer
                .append_and_store_chunks(db, log_storage, attempt, &text)
                .await
        }
        LogTarget::Build(assignment) => {
            match gradient_db::scheduling::build_attempt::log_writable_attempt_id(db, assignment)
                .await
                .unwrap_or(None)
            {
                Some(attempt) => {
                    let replaced = unfinished_attempts
                        .lock()
                        .by_build
                        .insert(assignment, attempt);
                    if let Some(replaced) = replaced.filter(|replaced| *replaced != attempt) {
                        finish_attempt_log(db, log_storage, writer, replaced).await;
                    }
                    writer
                        .append_and_store_chunks(db, log_storage, attempt, &text)
                        .await
                }
                None => {
                    debug!(%assignment, bytes = data.len(), "log chunk dropped: no running or completed attempt for the assignment");
                    return;
                }
            }
        }
    };

    if let Err(e) = appended {
        debug!(?target, error = format!("{e:#}"), "log append failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handler::inbound::fixture::decode;
    use crate::handler::session_actor::tests::capped_protocol_pair;
    use futures::StreamExt as _;
    use std::time::Duration;
    use tokio::sync::Semaphore;

    #[tokio::test]
    async fn a_flush_returns_once_every_earlier_chunk_is_written() {
        let shutdown = Shutdown::new();
        let written = Arc::new(Mutex::new(Vec::new()));
        let lane = LogLane::spawn(&shutdown, {
            let written = Arc::clone(&written);
            move |_, data| {
                let written = Arc::clone(&written);
                async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    written.lock().push(data);
                }
            }
        });
        let build = LogTarget::Build(DispatchedJobId::now_v7());

        lane.append(build, "job", b"one".to_vec()).await;
        lane.append(build, "job", b"two".to_vec()).await;
        lane.finished(Some(build)).await.unwrap();

        assert_eq!(*written.lock(), vec![b"one".to_vec(), b"two".to_vec()]);
    }

    type Written = Arc<Mutex<Vec<Vec<u8>>>>;

    fn slow_storage(
        written: &Written,
        storage_slots: &Arc<Semaphore>,
    ) -> impl Fn(LogTarget, Vec<u8>) -> futures::future::BoxFuture<'static, ()> + Send + Sync + 'static
    {
        let (written, storage_slots) = (Arc::clone(written), Arc::clone(storage_slots));
        move |_, data| {
            let (written, storage_slots) = (Arc::clone(&written), Arc::clone(&storage_slots));
            Box::pin(async move {
                storage_slots.acquire().await.unwrap().forget();
                written.lock().push(data);
            })
        }
    }

    #[tokio::test]
    async fn hanging_writes_and_pending_updates_hold_back_no_job_end_of_another_job() {
        let shutdown = Shutdown::new();
        let written = Written::default();
        let new_target = |()| LogTarget::Build(DispatchedJobId::now_v7());
        let (hanging, update_pending, own) =
            ([(); 10].map(new_target), new_target(()), new_target(()));
        let lane = LogLane::spawn(&shutdown, {
            let written = Arc::clone(&written);
            move |target, data| {
                let written = Arc::clone(&written);
                async move {
                    if hanging.contains(&target) {
                        std::future::pending::<()>().await;
                    }
                    written.lock().push(data);
                }
            }
        });
        let (_update_applied, applied) = oneshot::channel();

        lane.after(update_pending, applied);
        lane.append(update_pending, "pending", b"later".to_vec())
            .await;
        for target in hanging {
            lane.append(target, "hanging", b"never".to_vec()).await;
        }
        for line in [b"1", b"2"] {
            lane.append(own, "own", line.to_vec()).await;
        }
        tokio::task::yield_now().await;

        tokio::time::timeout(Duration::from_secs(5), lane.finished(Some(own)))
            .await
            .expect("the end of a job waits for no other log")
            .unwrap();
        assert_eq!(*written.lock(), [b"1", b"2"]);
    }

    #[tokio::test]
    async fn a_new_session_writes_a_log_after_the_queued_lines_of_the_old_session() {
        let shutdown = Shutdown::new();
        let (written, storage_slots) = (Written::default(), Arc::new(Semaphore::new(0)));
        let [old, new] =
            [(); 2].map(|()| LogLane::spawn(&shutdown, slow_storage(&written, &storage_slots)));
        let build = LogTarget::Build(DispatchedJobId::now_v7());

        for line in [b"1", b"2", b"3"] {
            old.append(build, "job", line.to_vec()).await;
        }
        tokio::task::yield_now().await;
        new.append(build, "job", b"4".to_vec()).await;
        drop(old);
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            storage_slots.add_permits(1);
        }
        new.finished(Some(build)).await.unwrap();

        assert_eq!(*written.lock(), [b"1", b"2", b"3", b"4"]);
    }

    fn read_paused_messages(sent: &mut mpsc::Receiver<bytes::Bytes>) -> Vec<(String, bool)> {
        std::iter::from_fn(|| sent.try_recv().ok())
            .map(|bytes| match decode(bytes) {
                ServerMessage::SetJobLogPaused {
                    job_id,
                    hold_logs_back,
                } => (job_id, hold_logs_back),
                other => panic!("unexpected message {other:?}"),
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn many_small_logs_pause_the_jobs_with_the_most_waiting_log_before_the_reader_waits() {
        const JOBS: usize = 128;
        let shutdown = Shutdown::new();
        let (writer, mut sent) = ProtoWriter::spy(Duration::from_secs(5));
        let (written, storage_slots) = (Written::default(), Arc::new(Semaphore::new(0)));
        let lane = LogLane::spawn_with_finish(
            &shutdown,
            Some(&writer),
            slow_storage(&written, &storage_slots),
            |_| async {},
        );
        let targets = [(); JOBS].map(|()| LogTarget::Build(DispatchedJobId::now_v7()));

        for (job, target) in targets.into_iter().enumerate() {
            let bytes = 250 * 1024 + if job == 7 { 100 * 1024 } else { job };
            lane.append(target, &job.to_string(), vec![b'x'; bytes])
                .await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(read_paused_messages(&mut sent), []);

        lane.append(targets[0], "0", vec![b'x'; 1024 * 1024]).await;
        lane.append(targets[1], "1", vec![b'x'; 1024]).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let paused = ["0", "7"].map(|job| (job.to_owned(), true));
        assert_eq!(read_paused_messages(&mut sent), paused);

        storage_slots.add_permits(JOBS + 2);
        for target in targets {
            lane.finished(Some(target)).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut continued = read_paused_messages(&mut sent);
        continued.sort();
        assert_eq!(continued, ["0", "7"].map(|job| (job.to_owned(), false)));
    }

    #[tokio::test]
    async fn a_session_that_ends_with_queued_logs_closes_at_once_and_still_stores_them() {
        let shutdown = Shutdown::new();
        let (writer, mut sent) = ProtoWriter::spy(Duration::from_secs(5));
        let (written, storage_slots) = (Written::default(), Arc::new(Semaphore::new(0)));
        let (session_end_reached, mut all_finished) = mpsc::unbounded_channel();
        let lane = LogLane::spawn_with_finish(
            &shutdown,
            Some(&writer),
            slow_storage(&written, &storage_slots),
            move |logs| {
                let _ = session_end_reached.send(logs);
                async {}
            },
        );
        let build = LogTarget::Build(DispatchedJobId::now_v7());
        for line in [b"1", b"2", b"3"] {
            lane.append(build, "job", line.to_vec()).await;
        }

        drop((lane, writer));
        let closed = tokio::time::timeout(Duration::from_secs(5), sent.recv()).await;
        assert_eq!(closed.expect("queued logs keep no connection open"), None);
        assert!(all_finished.try_recv().is_err());
        storage_slots.add_permits(3);

        let finished = tokio::time::timeout(Duration::from_secs(5), all_finished.recv()).await;
        assert_eq!(finished.unwrap(), Some(LogsToFinish::SessionLogsFinished));
        assert_eq!(
            *written.lock(),
            vec![b"1".to_vec(), b"2".to_vec(), b"3".to_vec()]
        );
    }

    #[tokio::test]
    async fn a_worker_pauses_only_the_log_that_storage_falls_behind_on_and_continues_it_later() {
        let shutdown = Shutdown::new();
        let (writer, mut sent) = ProtoWriter::spy(Duration::from_secs(5));
        let (written, storage_slots) = (Written::default(), Arc::new(Semaphore::new(0)));
        let lane = LogLane::spawn_with_finish(
            &shutdown,
            Some(&writer),
            slow_storage(&written, &storage_slots),
            |_| async {},
        );
        let [noisy, quiet] = [(); 2].map(|()| LogTarget::Build(DispatchedJobId::now_v7()));
        let paused = |hold_logs_back| ServerMessage::SetJobLogPaused {
            job_id: "noisy".into(),
            hold_logs_back,
        };

        lane.append(quiet, "quiet", b"line".to_vec()).await;
        for _ in 0..PAUSE_LOG_BYTES / 1024 + 5 {
            lane.append(noisy, "noisy", vec![b'x'; 1024]).await;
        }
        let first = tokio::time::timeout(Duration::from_secs(5), sent.recv()).await;
        assert_eq!(decode(first.unwrap().unwrap()), paused(true));
        assert!(sent.try_recv().is_err());

        storage_slots.add_permits(PAUSE_LOG_BYTES);
        let second = tokio::time::timeout(Duration::from_secs(5), sent.recv()).await;
        assert_eq!(decode(second.unwrap().unwrap()), paused(false));
        lane.finished(Some(noisy)).await.unwrap();
        assert!(sent.try_recv().is_err());
        tokio::time::timeout(Duration::from_secs(5), async {
            while !lane.writer.by_target.lock().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("a written log leaves no queue behind");
    }

    #[tokio::test]
    async fn an_older_worker_waits_at_the_session_limit_and_loses_no_line() {
        const CHUNKS: usize = 4;
        let shutdown = Shutdown::new();
        let (socket, mut client) = capped_protocol_pair(PAUSE_JOB_LOG_SINCE - 1).await;
        let (_reader, writer, _) = socket.split(Duration::from_secs(5), None, &shutdown);
        let (written, storage_slots) = (Written::default(), Arc::new(Semaphore::new(0)));
        let lane = LogLane::spawn_with_finish(
            &shutdown,
            Some(&writer),
            slow_storage(&written, &storage_slots),
            |_| async {},
        );
        let build = LogTarget::Build(DispatchedJobId::now_v7());

        for _ in 0..CHUNKS {
            let chunk = vec![b'x'; SESSION_LOG_BYTES_LIMIT / CHUNKS];
            lane.append(build, "job", chunk).await;
        }
        let mut last = std::pin::pin!(lane.append(build, "job", b"last".to_vec()));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), last.as_mut())
                .await
                .is_err()
        );
        storage_slots.add_permits(CHUNKS + 1);
        tokio::time::timeout(Duration::from_secs(5), last)
            .await
            .expect("stored chunks make room");
        lane.finished(Some(build)).await.unwrap();

        assert_eq!(written.lock().len(), CHUNKS + 1);
        assert_eq!(written.lock().last().unwrap(), b"last");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), client.next())
                .await
                .is_err(),
            "a worker below the protocol version gets no pause message"
        );
    }

    #[tokio::test]
    async fn a_job_end_finishes_only_its_log_and_the_session_end_finishes_the_rest() {
        let shutdown = Shutdown::new();
        let finished = Arc::new(Mutex::new(Vec::new()));
        let lane = LogLane::spawn_with_finish(&shutdown, None, |_, _| async {}, {
            let finished = Arc::clone(&finished);
            move |logs| {
                let finished = Arc::clone(&finished);
                async move { finished.lock().push(logs) }
            }
        });
        let build = LogTarget::Build(DispatchedJobId::now_v7());

        lane.finished(Some(build)).await.unwrap();
        assert!(lane.finished(None).await.is_err());
        drop(lane);
        tokio::time::timeout(Duration::from_secs(5), async {
            while finished.lock().len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        assert_eq!(
            *finished.lock(),
            vec![
                LogsToFinish::FinishTargetLog(build),
                LogsToFinish::SessionLogsFinished
            ]
        );
    }

    #[test]
    fn exec_attempts_are_finished_at_their_job_end_or_the_session_end() {
        let (ended, open) = (ExecJobAttemptId::now_v7(), ExecJobAttemptId::now_v7());
        let build_attempt = BuildAttemptId::now_v7();
        let mut unfinished = UnfinishedAttempts {
            by_build: HashMap::from([(DispatchedJobId::now_v7(), build_attempt)]),
            exec: HashSet::from([ended, open]),
        };

        assert_eq!(
            unfinished.take(LogsToFinish::FinishTargetLog(LogTarget::ExecAttempt(ended))),
            vec![LogAttempt::ExecJobAttempt(ended)]
        );
        assert_eq!(
            unfinished.take(LogsToFinish::SessionLogsFinished),
            vec![
                LogAttempt::BuildAttempt(build_attempt),
                LogAttempt::ExecJobAttempt(open)
            ]
        );
    }

    #[tokio::test]
    async fn an_exec_chunk_reaches_the_attempt_log() {
        let shutdown = Shutdown::new();
        let written = Arc::new(Mutex::new(Vec::new()));
        let lane = LogLane::spawn(&shutdown, {
            let written = Arc::clone(&written);
            move |target, data| {
                let written = Arc::clone(&written);
                async move { written.lock().push((target, data)) }
            }
        });
        let attempt = ExecJobAttemptId::now_v7();

        lane.append(LogTarget::ExecAttempt(attempt), "job", b"hi".to_vec())
            .await;
        lane.finished(Some(LogTarget::ExecAttempt(attempt)))
            .await
            .unwrap();

        assert_eq!(
            *written.lock(),
            vec![(LogTarget::ExecAttempt(attempt), b"hi".to_vec())]
        );
    }

    #[tokio::test]
    async fn chunks_after_a_build_start_wait_until_the_start_is_applied() {
        let shutdown = Shutdown::new();
        let written = Arc::new(Mutex::new(Vec::new()));
        let lane = LogLane::spawn(&shutdown, {
            let written = Arc::clone(&written);
            move |_, data| {
                let written = Arc::clone(&written);
                async move { written.lock().push(data) }
            }
        });
        let build = LogTarget::Build(DispatchedJobId::now_v7());
        let (start_applied, applied) = oneshot::channel();

        lane.append(build, "job", b"before".to_vec()).await;
        lane.after(build, applied);
        lane.append(build, "job", b"after".to_vec()).await;
        let flushed = lane.finished(Some(build));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*written.lock(), vec![b"before".to_vec()]);

        start_applied.send(()).unwrap();
        let _ = flushed.await;
        assert_eq!(*written.lock(), vec![b"before".to_vec(), b"after".to_vec()]);
    }
}
