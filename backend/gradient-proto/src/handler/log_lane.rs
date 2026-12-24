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
use tokio::sync::{mpsc, oneshot};
use tracing::debug;

const LOG_QUEUE: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    Chunk { target: LogTarget, data: Vec<u8> },
    Finish(Option<LogTarget>, oneshot::Sender<()>),
    After(oneshot::Receiver<()>),
}

pub(super) struct LogLane {
    tx: mpsc::Sender<Entry>,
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

type SharedUnfinishedAttempts = Arc<gradient_util::sync::Mutex<UnfinishedAttempts>>;

impl LogLane {
    #[cfg(test)]
    pub(super) fn spawn<F, Fut>(shutdown: &Shutdown, append: F) -> Self
    where
        F: Fn(LogTarget, Vec<u8>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
    {
        Self::spawn_with_finish(shutdown, append, |_| async {})
    }

    pub(super) fn spawn_with_finish<F, Fut, G, GFut>(
        shutdown: &Shutdown,
        append: F,
        finish: G,
    ) -> Self
    where
        F: Fn(LogTarget, Vec<u8>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
        G: Fn(LogsToFinish) -> GFut + Send + 'static,
        GFut: Future<Output = ()> + Send,
    {
        let (tx, mut rx) = mpsc::channel(LOG_QUEUE);
        shutdown.spawn(async move {
            while let Some(entry) = rx.recv().await {
                match entry {
                    Entry::Chunk { target, data } => append(target, data).await,
                    Entry::Finish(target, done) => {
                        if let Some(target) = target {
                            finish(LogsToFinish::FinishTargetLog(target)).await;
                        }
                        let _ = done.send(());
                    }
                    Entry::After(applied) => {
                        let _ = applied.await;
                    }
                }
            }
            finish(LogsToFinish::SessionLogsFinished).await;
        });
        Self { tx }
    }

    pub(super) fn to_storage(ctx: &DbContext) -> Self {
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
        Self::spawn_with_finish(&ctx.shutdown, append, move |logs| {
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

    pub(super) async fn append(&self, target: LogTarget, data: Vec<u8>) {
        let _ = self.tx.send(Entry::Chunk { target, data }).await;
    }

    pub(super) async fn after(&self, applied: oneshot::Receiver<()>) {
        let _ = self.tx.send(Entry::After(applied)).await;
    }

    /// A job's last lines must land before its completion is closing the log.
    pub(super) async fn finished(&self, target: Option<LogTarget>) -> oneshot::Receiver<()> {
        let (done, finished) = oneshot::channel();
        let _ = self.tx.send(Entry::Finish(target, done)).await;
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
    use std::time::Duration;

    #[tokio::test]
    async fn a_flush_returns_once_every_earlier_chunk_is_written() {
        let shutdown = Shutdown::new();
        let written = Arc::new(gradient_util::sync::Mutex::new(Vec::new()));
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

        lane.append(build, b"one".to_vec()).await;
        lane.append(build, b"two".to_vec()).await;
        let _ = lane.finished(None).await.await;

        assert_eq!(*written.lock(), vec![b"one".to_vec(), b"two".to_vec()]);
    }

    #[tokio::test]
    async fn a_job_end_finishes_only_its_log_and_the_session_end_finishes_the_rest() {
        let shutdown = Shutdown::new();
        let finished = Arc::new(gradient_util::sync::Mutex::new(Vec::new()));
        let lane = LogLane::spawn_with_finish(&shutdown, |_, _| async {}, {
            let finished = Arc::clone(&finished);
            move |logs| {
                let finished = Arc::clone(&finished);
                async move { finished.lock().push(logs) }
            }
        });
        let build = LogTarget::Build(DerivationBuildId::now_v7());

        let _ = lane.finished(Some(build)).await.await;
        let _ = lane.finished(None).await.await;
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
        let written = Arc::new(gradient_util::sync::Mutex::new(Vec::new()));
        let lane = LogLane::spawn(&shutdown, {
            let written = Arc::clone(&written);
            move |target, data| {
                let written = Arc::clone(&written);
                async move { written.lock().push((target, data)) }
            }
        });
        let attempt = ExecJobAttemptId::now_v7();

        lane.append(LogTarget::ExecAttempt(attempt), b"hi".to_vec())
            .await;
        let _ = lane.finished(None).await.await;

        assert_eq!(
            *written.lock(),
            vec![(LogTarget::ExecAttempt(attempt), b"hi".to_vec())]
        );
    }

    #[tokio::test]
    async fn chunks_after_a_build_start_wait_until_the_start_is_applied() {
        let shutdown = Shutdown::new();
        let written = Arc::new(gradient_util::sync::Mutex::new(Vec::new()));
        let lane = LogLane::spawn(&shutdown, {
            let written = Arc::clone(&written);
            move |_, data| {
                let written = Arc::clone(&written);
                async move { written.lock().push(data) }
            }
        });
        let build = LogTarget::Build(DerivationBuildId::now_v7());
        let (start_applied, applied) = oneshot::channel();

        lane.append(build, b"before".to_vec()).await;
        lane.after(applied).await;
        lane.append(build, b"after".to_vec()).await;
        let flushed = lane.finished(None).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*written.lock(), vec![b"before".to_vec()]);

        start_applied.send(()).unwrap();
        let _ = flushed.await;
        assert_eq!(*written.lock(), vec![b"before".to_vec(), b"after".to_vec()]);
    }
}
