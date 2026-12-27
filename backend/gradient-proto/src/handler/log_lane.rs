/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;

use gradient_db::build_log_chunks::LogAttempt;
use gradient_db::status::build_log_upload::BuildLogChunkWriter;
use gradient_db::{DbContext, WorkerDb};
use gradient_storage::LogStorage;
use gradient_types::ids::{BuildAttemptId, DerivationBuildId, ExecJobAttemptId};
use gradient_util::shutdown::Shutdown;
use gradient_util::sync::Mutex;
use gradient_util::urgent_keyed_channel::{KeyedUrgentSender, urgent_keyed_channel};
use gradient_wire::PAUSE_JOB_LOG_SINCE;
use gradient_wire::messages::ServerMessage;
use gradient_wire::session::frame::{ProtoWriter, SendError};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;

const PAUSE_LOG_BYTES: usize = 512 * 1024;

const JOB_LOG_CONTINUE_LIMIT_BYTES: usize = 256 * 1024;

const SESSION_LOG_BYTES_LIMIT: usize = 64 * 1024 * 1024;

const MIN_COUNTED_CHUNK_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum LogTarget {
    Build(DerivationBuildId),
    ExecAttempt(ExecJobAttemptId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LogsToFinish {
    FinishTargetLog(LogTarget),
    SessionLogsFinished,
}

enum Entry {
    Chunk {
        target: LogTarget,
        data: Vec<u8>,
        counted_bytes: OwnedSemaphorePermit,
    },
    Finish(LogTarget, oneshot::Sender<()>),
    After(oneshot::Receiver<()>),
}

pub(super) struct LogLane {
    tx: KeyedUrgentSender<LogTarget, Entry>,
    limits: Arc<WaitingLogLimits>,
    _pause_continue_task: Option<AbortOnDropHandle<()>>,
}

#[derive(Default)]
struct LogLaneState {
    waiting_bytes: usize,
    paused_job_id: Option<String>,
}

struct WaitingLogLimits {
    session_free_bytes: Arc<Semaphore>,
    by_target: Mutex<HashMap<LogTarget, LogLaneState>>,
    worker_control_sender: Option<mpsc::UnboundedSender<ServerMessage>>,
}

impl WaitingLogLimits {
    fn count_bytes_and_pause(&self, target: LogTarget, job_id: &str, bytes: usize) {
        let mut by_target = self.by_target.lock();
        let state = by_target.entry(target).or_default();
        state.waiting_bytes += bytes;
        if state.waiting_bytes >= PAUSE_LOG_BYTES
            && state.paused_job_id.is_none()
            && let Some(worker) = &self.worker_control_sender
        {
            state.paused_job_id = Some(job_id.to_owned());
            let _ = worker.send(ServerMessage::SetJobLogPaused {
                job_id: job_id.to_owned(),
                hold_logs_back: true,
            });
        }
    }

    fn chunk_written(&self, target: LogTarget, counted_bytes: OwnedSemaphorePermit) {
        let mut by_target = self.by_target.lock();
        let state = by_target.entry(target).or_default();
        state.waiting_bytes -= counted_bytes.num_permits();
        if state.waiting_bytes <= JOB_LOG_CONTINUE_LIMIT_BYTES
            && let Some(job_id) = state.paused_job_id.take()
            && let Some(worker) = &self.worker_control_sender
        {
            let _ = worker.send(ServerMessage::SetJobLogPaused {
                job_id,
                hold_logs_back: false,
            });
        }
        if state.waiting_bytes == 0 {
            by_target.remove(&target);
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
    by_build: HashMap<DerivationBuildId, BuildAttemptId>,
    exec: HashSet<ExecJobAttemptId>,
}

impl UnfinishedAttempts {
    fn take(&mut self, logs: LogsToFinish) -> Vec<LogAttempt> {
        match logs {
            LogsToFinish::FinishTargetLog(LogTarget::Build(build)) => self
                .by_build
                .remove(&build)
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
        F: Fn(LogTarget, Vec<u8>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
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
        F: Fn(LogTarget, Vec<u8>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
        G: Fn(LogsToFinish) -> GFut + Send + 'static,
        GFut: Future<Output = ()> + Send,
    {
        let (worker_control_sender, pause_continue_task) = writer
            .filter(|writer| writer.version() >= PAUSE_JOB_LOG_SINCE)
            .map(|writer| {
                let (sender, messages) = mpsc::unbounded_channel();
                let task = shutdown.spawn(forward_pause_continue(writer.clone(), messages));
                (sender, AbortOnDropHandle::new(task))
            })
            .unzip();
        let limits = Arc::new(WaitingLogLimits {
            session_free_bytes: Arc::new(Semaphore::new(SESSION_LOG_BYTES_LIMIT)),
            by_target: Mutex::default(),
            worker_control_sender,
        });
        let (tx, mut rx) = urgent_keyed_channel();
        let consumer_limits = Arc::clone(&limits);
        shutdown.spawn(async move {
            while let Some(entry) = rx.recv().await {
                match entry {
                    Entry::Chunk {
                        target,
                        data,
                        counted_bytes,
                    } => {
                        append(target, data).await;
                        consumer_limits.chunk_written(target, counted_bytes);
                    }
                    Entry::Finish(target, done) => {
                        finish(LogsToFinish::FinishTargetLog(target)).await;
                        let _ = done.send(());
                    }
                    Entry::After(applied) => {
                        let _ = applied.await;
                    }
                }
            }
            finish(LogsToFinish::SessionLogsFinished).await;
        });
        Self {
            tx,
            limits,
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
        self.limits.count_bytes_and_pause(target, job_id, bytes);
        let Ok(counted_bytes) = Arc::clone(&self.limits.session_free_bytes)
            .acquire_many_owned(u32::try_from(bytes).unwrap_or(u32::MAX))
            .await
        else {
            return;
        };
        let _ = self.tx.send(
            target,
            Entry::Chunk {
                target,
                data,
                counted_bytes,
            },
        );
    }

    pub(super) fn after(&self, target: LogTarget, applied: oneshot::Receiver<()>) {
        let _ = self.tx.send(target, Entry::After(applied));
    }

    /// A job's last lines must land before its completion is closing the log.
    pub(super) fn finished(&self, target: Option<LogTarget>) -> oneshot::Receiver<()> {
        let (done, finished) = oneshot::channel();
        if let Some(target) = target {
            let _ = self
                .tx
                .send_before_other_keys(target, Entry::Finish(target, done));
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
        LogTarget::Build(build) => {
            match gradient_db::scheduling::build_attempt::running_attempt_id(db, build)
                .await
                .unwrap_or(None)
            {
                Some(attempt) => {
                    let replaced = unfinished_attempts.lock().by_build.insert(build, attempt);
                    if let Some(replaced) = replaced.filter(|replaced| *replaced != attempt) {
                        finish_attempt_log(db, log_storage, writer, replaced).await;
                    }
                    writer
                        .append_and_store_chunks(db, log_storage, attempt, &text)
                        .await
                }
                None => {
                    debug!(%build, bytes = data.len(), "log chunk dropped: no running attempt for the shared build");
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
        let build = LogTarget::Build(DerivationBuildId::now_v7());

        lane.append(build, "job", b"one".to_vec()).await;
        lane.append(build, "job", b"two".to_vec()).await;
        lane.finished(Some(build)).await.unwrap();

        assert_eq!(*written.lock(), vec![b"one".to_vec(), b"two".to_vec()]);
    }

    type Written = Arc<Mutex<Vec<Vec<u8>>>>;

    fn slow_storage(
        written: &Written,
        storage_slots: &Arc<Semaphore>,
    ) -> impl Fn(LogTarget, Vec<u8>) -> futures::future::BoxFuture<'static, ()> + Send + 'static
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
    async fn a_job_end_waits_for_its_own_log_and_not_for_the_log_of_another_job() {
        let shutdown = Shutdown::new();
        let (written, storage_slots) = (Written::default(), Arc::new(Semaphore::new(0)));
        let lane = LogLane::spawn(&shutdown, slow_storage(&written, &storage_slots));
        let [noisy, own] = [(); 2].map(|()| LogTarget::Build(DerivationBuildId::now_v7()));

        for line in [b"n1", b"n2", b"n3"] {
            lane.append(noisy, "job", line.to_vec()).await;
        }
        for line in [b"o1", b"o2"] {
            lane.append(own, "job", line.to_vec()).await;
        }
        let flushed = lane.finished(Some(own));
        storage_slots.add_permits(3);

        tokio::time::timeout(Duration::from_secs(5), flushed)
            .await
            .expect("the log of the other job is not waited for")
            .unwrap();
        let own_position = |line: &[u8]| written.lock().iter().position(|w| w == line);
        assert!(own_position(b"o1").unwrap() < own_position(b"o2").unwrap());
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
        let build = LogTarget::Build(DerivationBuildId::now_v7());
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
        let [noisy, quiet] = [(); 2].map(|()| LogTarget::Build(DerivationBuildId::now_v7()));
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
        assert!(lane.limits.by_target.lock().is_empty());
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
        let build = LogTarget::Build(DerivationBuildId::now_v7());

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
        let build = LogTarget::Build(DerivationBuildId::now_v7());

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
            by_build: HashMap::from([(DerivationBuildId::now_v7(), build_attempt)]),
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
        let build = LogTarget::Build(DerivationBuildId::now_v7());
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
