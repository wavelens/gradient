/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::future::Future;
use std::sync::Arc;

use gradient_db::WorkerDb;
use gradient_db::status::build_log_upload::BuildLogChunkWriter;
use gradient_storage::LogStorage;
use gradient_types::ids::{DerivationBuildId, ExecJobAttemptId};
use gradient_util::shutdown::Shutdown;
use tokio::sync::{mpsc, oneshot};
use tracing::debug;

const LOG_QUEUE: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LogTarget {
    Build(DerivationBuildId),
    ExecAttempt(ExecJobAttemptId),
}

enum Entry {
    Chunk { target: LogTarget, data: Vec<u8> },
    Flush(oneshot::Sender<()>),
    After(oneshot::Receiver<()>),
}

pub(super) struct LogLane {
    tx: mpsc::Sender<Entry>,
}

impl LogLane {
    #[cfg(test)]
    pub(super) fn spawn<F, Fut>(shutdown: &Shutdown, append: F) -> Self
    where
        F: Fn(LogTarget, Vec<u8>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
    {
        Self::spawn_with_flush(shutdown, append, |_| async {})
    }

    pub(super) fn spawn_with_flush<F, Fut, G, GFut>(
        shutdown: &Shutdown,
        append: F,
        flush: G,
    ) -> Self
    where
        F: Fn(LogTarget, Vec<u8>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
        G: Fn(bool) -> GFut + Send + 'static,
        GFut: Future<Output = ()> + Send,
    {
        let (tx, mut rx) = mpsc::channel(LOG_QUEUE);
        shutdown.spawn(async move {
            while let Some(entry) = rx.recv().await {
                match entry {
                    Entry::Chunk { target, data } => append(target, data).await,
                    Entry::Flush(done) => {
                        flush(false).await;
                        let _ = done.send(());
                    }
                    Entry::After(applied) => {
                        let _ = applied.await;
                    }
                }
            }
            flush(true).await;
        });
        Self { tx }
    }

    pub(super) fn to_storage(
        shutdown: &Shutdown,
        db: WorkerDb,
        log_storage: Arc<dyn LogStorage>,
        chunk_bytes: usize,
    ) -> Self {
        let writer = Arc::new(tokio::sync::Mutex::new(BuildLogChunkWriter::new(
            chunk_bytes,
        )));
        let append = {
            let (db, log_storage, writer) =
                (db.clone(), Arc::clone(&log_storage), Arc::clone(&writer));
            move |target, data: Vec<u8>| {
                let (db, log_storage, writer) =
                    (db.clone(), Arc::clone(&log_storage), Arc::clone(&writer));
                async move {
                    append_to_storage(
                        &db,
                        log_storage.as_ref(),
                        &mut *writer.lock().await,
                        target,
                        &data,
                    )
                    .await
                }
            }
        };
        Self::spawn_with_flush(shutdown, append, move |closing| {
            let (db, log_storage, writer) =
                (db.clone(), Arc::clone(&log_storage), Arc::clone(&writer));
            async move {
                let mut writer = writer.lock().await;
                let stored = if closing {
                    writer.save_and_delete_logs(&db, log_storage.as_ref()).await
                } else {
                    writer
                        .store_remaining_log_bytes(&db, log_storage.as_ref())
                        .await
                };
                if let Err(e) = stored {
                    debug!(error = format!("{e:#}"), "build log chunk store failed");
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
    pub(super) async fn flushed(&self) -> oneshot::Receiver<()> {
        let (done, flushed) = oneshot::channel();
        let _ = self.tx.send(Entry::Flush(done)).await;
        flushed
    }
}

async fn append_to_storage(
    db: &WorkerDb,
    log_storage: &dyn LogStorage,
    writer: &mut BuildLogChunkWriter,
    target: LogTarget,
    data: &[u8],
) {
    let text = String::from_utf8_lossy(data);
    let appended = match target {
        LogTarget::ExecAttempt(attempt) => {
            log_storage
                .append(gradient_db::exec_jobs::log_key(attempt), &text)
                .await
        }
        LogTarget::Build(build) => {
            match gradient_db::scheduling::build_attempt::running_attempt_id(db, build)
                .await
                .unwrap_or(None)
            {
                Some(attempt) => {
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
        let _ = lane.flushed().await.await;

        assert_eq!(*written.lock(), vec![b"one".to_vec(), b"two".to_vec()]);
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
        let _ = lane.flushed().await.await;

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
        let flushed = lane.flushed().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*written.lock(), vec![b"before".to_vec()]);

        start_applied.send(()).unwrap();
        let _ = flushed.await;
        assert_eq!(*written.lock(), vec![b"before".to_vec(), b"after".to_vec()]);
    }
}
