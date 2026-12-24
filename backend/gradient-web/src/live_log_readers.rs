/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::endpoints::log_stream::{MAX_CHUNK_BYTES, char_boundary_at_or_below};
use async_stream::stream;
use futures::Stream;
use gradient_core::ServerState;
use gradient_db::lookup::by_id;
use gradient_db::scheduling::build_attempt::latest_attempt_id;
use gradient_db::status::log_tail::LogTail;
use gradient_entity::build::BuildStatus;
use gradient_types::events::{Event, EventRx};
use gradient_types::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;

const RUNNING_READ_INTERVAL: Duration = Duration::from_millis(500);
const QUEUED_READ_INTERVAL: Duration = Duration::from_secs(5);
const MAX_RECENT_LOG_BYTES: usize = 1024 * 1024;

/// Build logs go into storage in chunks during a build. All viewers of one build log share one
/// reader. The reader can keep the latest text in memory. Slower viewers read stored chunks one at
/// a time from log storage.
#[derive(Default)]
pub struct LiveLogReaders {
    open: Mutex<HashMap<DerivationBuildId, Weak<watch::Sender<BuildLogSnapshot>>>>,
}

#[derive(Debug, Default)]
struct BuildLogSnapshot {
    state: BuildLogReaderState,
    attempt: Option<BuildAttemptId>,
    recent_start: u64,
    recent: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum BuildLogReaderState {
    #[default]
    Waiting,
    Following,
    Finished,
    Unavailable,
}

#[derive(Debug, PartialEq, Eq)]
enum LogViewerNextStep {
    SendRecentText {
        attempt: BuildAttemptId,
        text: String,
        end: u64,
    },
    ReadStoredChunk {
        attempt: BuildAttemptId,
        recent_start: u64,
    },
    WaitForChange,
    End,
    Abort,
}

impl LiveLogReaders {
    pub fn build_log_stream(
        self: &Arc<Self>,
        state: &Arc<ServerState>,
        build: DerivationBuildId,
    ) -> impl Stream<Item = Result<String, axum::Error>> + Send + 'static {
        let mut snapshot = self.watch_or_start_reader(state, build);
        let state = Arc::clone(state);
        stream! {
            let mut tail = LogTail::default();
            loop {
                let next = snapshot.borrow_and_update().next_step(&tail);
                match next {
                    LogViewerNextStep::SendRecentText { attempt, text, end } => {
                        tail.set_read_position(attempt, end);
                        yield Ok(text);
                    }
                    LogViewerNextStep::ReadStoredChunk { attempt, recent_start } => {
                        match tail.read_next_chunk(&state.web_db, state.log_storage.as_ref(), attempt).await {
                            Ok(Some(text)) => yield Ok(text),
                            Ok(None) => tail.set_read_position(attempt, recent_start),
                            Err(error) => {
                                tracing::warn!(%build, %error, "build log stream could not read the log");
                                yield Err(axum::Error::new(LogUnavailable));
                                break;
                            }
                        }
                    }
                    LogViewerNextStep::WaitForChange => {
                        if snapshot.changed().await.is_err() {
                            yield Err(axum::Error::new(LogUnavailable));
                            break;
                        }
                    }
                    LogViewerNextStep::End => break,
                    LogViewerNextStep::Abort => {
                        yield Err(axum::Error::new(LogUnavailable));
                        break;
                    }
                }
            }
        }
    }

    fn watch_or_start_reader(
        self: &Arc<Self>,
        state: &Arc<ServerState>,
        build: DerivationBuildId,
    ) -> watch::Receiver<BuildLogSnapshot> {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(reader) = open.get(&build).and_then(Weak::upgrade) {
            return reader.subscribe();
        }
        let (sender, receiver) = watch::channel(BuildLogSnapshot::default());
        let sender = Arc::new(sender);
        open.insert(build, Arc::downgrade(&sender));
        let readers = Arc::clone(self);
        let reader_state = Arc::clone(state);
        state.shutdown.spawn(async move {
            let mut tail = LogTail::default();
            loop {
                let finished =
                    read_and_publish_build_status_and_log(&reader_state, build, &mut tail, &sender)
                        .await;
                if readers.remove_reader(build, &sender, finished) {
                    break;
                }
            }
        });
        receiver
    }

    fn remove_reader(
        &self,
        build: DerivationBuildId,
        sender: &watch::Sender<BuildLogSnapshot>,
        finished: bool,
    ) -> bool {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        let remove = finished || sender.receiver_count() == 0;
        if remove {
            open.remove(&build);
        }
        remove
    }
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("build log unavailable")]
struct LogUnavailable;

impl BuildLogSnapshot {
    fn next_step(&self, viewer: &LogTail) -> LogViewerNextStep {
        if self.state == BuildLogReaderState::Unavailable {
            return LogViewerNextStep::Abort;
        }
        if let Some(attempt) = self.attempt {
            let position = viewer.read_position(attempt);
            if position < self.recent_start {
                return LogViewerNextStep::ReadStoredChunk {
                    attempt,
                    recent_start: self.recent_start,
                };
            }
            let read = usize::try_from(position - self.recent_start).unwrap_or(usize::MAX);
            if read < self.recent.len() {
                let from = char_boundary_at_or_below(&self.recent, read);
                let until = char_boundary_at_or_below(
                    &self.recent,
                    (from + MAX_CHUNK_BYTES).min(self.recent.len()),
                );
                return LogViewerNextStep::SendRecentText {
                    attempt,
                    text: self.recent[from..until].to_owned(),
                    end: self.recent_start + until as u64,
                };
            }
        }
        match self.state {
            BuildLogReaderState::Finished => LogViewerNextStep::End,
            _ => LogViewerNextStep::WaitForChange,
        }
    }

    fn append_drop_oldest(&mut self, text: &str, stored_end: u64) {
        self.recent.push_str(text);
        let stored = stored_end.saturating_sub(self.recent_start);
        let dropped = self
            .recent
            .len()
            .saturating_sub(MAX_RECENT_LOG_BYTES)
            .min(usize::try_from(stored).unwrap_or(usize::MAX));
        let dropped = char_boundary_at_or_below(&self.recent, dropped);
        self.recent.drain(..dropped);
        self.recent_start += dropped as u64;
    }
}

async fn read_and_publish_build_status_and_log(
    state: &ServerState,
    build: DerivationBuildId,
    tail: &mut LogTail,
    snapshot: &watch::Sender<BuildLogSnapshot>,
) -> bool {
    let mut events = state.events.subscribe();
    loop {
        let reader_state = read_once(state, build, tail, snapshot)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%build, %error, "the shared reader could not read the build log");
                BuildLogReaderState::Unavailable
            });
        snapshot.send_if_modified(|snapshot| {
            std::mem::replace(&mut snapshot.state, reader_state) != reader_state
        });
        let interval = match reader_state {
            BuildLogReaderState::Waiting => QUEUED_READ_INTERVAL,
            BuildLogReaderState::Following => RUNNING_READ_INTERVAL,
            BuildLogReaderState::Finished | BuildLogReaderState::Unavailable => return true,
        };
        tokio::select! {
            () = state.shutdown.cancelled() => return true,
            () = snapshot.closed() => return false,
            () = tokio::time::sleep(interval) => {}
            () = wait_for_status_event(&mut events, build) => {}
        }
    }
}

async fn read_once(
    state: &ServerState,
    build: DerivationBuildId,
    tail: &mut LogTail,
    snapshot: &watch::Sender<BuildLogSnapshot>,
) -> anyhow::Result<BuildLogReaderState> {
    let db = &state.web_db;
    let Some(row) = by_id::<EDerivationBuild, _>(db, build).await? else {
        return Ok(BuildLogReaderState::Finished);
    };
    if matches!(row.status, BuildStatus::Created | BuildStatus::Queued) {
        return Ok(BuildLogReaderState::Waiting);
    }
    let Some(attempt) = latest_attempt_id(db, build).await? else {
        return Ok(BuildLogReaderState::Finished);
    };
    if snapshot.borrow().attempt != Some(attempt) {
        tail.seek_to_last_chunk_end(db, attempt).await?;
        let recent_start = tail.read_position(attempt);
        snapshot.send_modify(|snapshot| {
            snapshot.attempt = Some(attempt);
            snapshot.recent_start = recent_start;
            snapshot.recent.clear();
        });
    }
    while let Some(text) = tail
        .appended(db, state.log_storage.as_ref(), attempt)
        .await?
    {
        let stored_end = tail.stored_end();
        snapshot.send_modify(|snapshot| snapshot.append_drop_oldest(&text, stored_end));
    }

    Ok(match row.status {
        BuildStatus::Building => BuildLogReaderState::Following,
        _ => BuildLogReaderState::Finished,
    })
}

async fn wait_for_status_event(events: &mut EventRx, build: DerivationBuildId) {
    loop {
        match events.recv().await {
            Ok(envelope) => {
                if let Event::BuildStatusChanged(changed) = &envelope.event
                    && changed.derivation_build == build
                {
                    return;
                }
            }
            Err(RecvError::Lagged(_)) => return,
            Err(RecvError::Closed) => std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;
    use gradient_entity::{build_attempt, build_log_chunk, derivation_build};
    use gradient_fixtures::mock::mock_db;
    use gradient_test_support::log_storage::InMemoryLogStorage;
    use gradient_test_support::state::TestState;

    fn snapshot(recent_start: u64, recent: &str, state: BuildLogReaderState) -> BuildLogSnapshot {
        BuildLogSnapshot {
            state,
            attempt: Some(BuildAttemptId::nil()),
            recent_start,
            recent: recent.to_owned(),
        }
    }

    #[test]
    fn viewer_reads_stored_chunks_then_recent_text_then_ends() {
        let snapshot = snapshot(4, "recent", BuildLogReaderState::Finished);
        let attempt = BuildAttemptId::nil();
        let mut viewer = LogTail::default();

        assert_eq!(
            snapshot.next_step(&viewer),
            LogViewerNextStep::ReadStoredChunk {
                attempt,
                recent_start: 4
            }
        );
        viewer.set_read_position(attempt, 6);
        assert_eq!(
            snapshot.next_step(&viewer),
            LogViewerNextStep::SendRecentText {
                attempt,
                text: "cent".into(),
                end: 10
            }
        );
        viewer.set_read_position(attempt, 10);
        assert_eq!(snapshot.next_step(&viewer), LogViewerNextStep::End);
    }

    #[test]
    fn recent_text_is_sent_in_pieces_and_only_stored_text_is_dropped() {
        let attempt = BuildAttemptId::nil();
        let mut log = snapshot(0, "", BuildLogReaderState::Following);
        log.append_drop_oldest(&"a".repeat(2 * MAX_RECENT_LOG_BYTES), 0);
        assert_eq!(log.recent.len(), 2 * MAX_RECENT_LOG_BYTES);

        let LogViewerNextStep::SendRecentText { text, end, .. } =
            log.next_step(&LogTail::default())
        else {
            panic!("recent text is available");
        };
        assert_eq!((text.len(), end), (MAX_CHUNK_BYTES, MAX_CHUNK_BYTES as u64));

        log.append_drop_oldest("b", 100);
        assert_eq!(log.recent_start, 100);
        log.append_drop_oldest("c", 3 * MAX_RECENT_LOG_BYTES as u64);
        assert_eq!(log.recent.len(), MAX_RECENT_LOG_BYTES);
        assert!(log.recent.ends_with("bc"));
        assert_eq!(log.attempt, Some(attempt));
    }

    #[tokio::test(start_paused = true)]
    async fn many_viewers_of_one_build_share_one_reader() {
        let build = DerivationBuildId::now_v7();
        let attempt = BuildAttemptId::now_v7();
        let with_status = |status| {
            vec![derivation_build::Model {
                id: build,
                status,
                ..Default::default()
            }]
        };
        let attempts = || {
            vec![build_attempt::Model {
                id: attempt,
                derivation_build: build,
                ..Default::default()
            }]
        };
        let no_chunks = Vec::<build_log_chunk::Model>::new;
        let db = mock_db()
            .append_query_results([with_status(BuildStatus::Building)])
            .append_query_results([attempts()])
            .append_query_results([no_chunks(), no_chunks(), no_chunks()])
            .append_query_results([no_chunks(), no_chunks()])
            .append_query_results([with_status(BuildStatus::Completed)])
            .append_query_results([attempts()])
            .append_query_results([no_chunks(), no_chunks()])
            .into_connection();
        let logs = InMemoryLogStorage::new();
        logs.seed(attempt, "one line\n");
        let state = TestState::new()
            .web_db(db)
            .log_storage(Arc::new(logs))
            .build();
        let readers = Arc::new(LiveLogReaders::default());

        let viewers = (0..20).map(|_| {
            readers
                .build_log_stream(&state, build)
                .map(|text| text.expect("the log is readable"))
                .collect::<String>()
        });
        let texts = futures::future::join_all(viewers).await;

        assert!(texts.iter().all(|text| text == "one line\n"), "{texts:?}");
        assert!(readers.open.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restarted_reader_gives_new_viewer_each_line_once() {
        let build = DerivationBuildId::now_v7();
        let attempt = BuildAttemptId::now_v7();
        let status = |status| {
            vec![derivation_build::Model {
                id: build,
                status,
                ..Default::default()
            }]
        };
        let attempts = || {
            vec![build_attempt::Model {
                id: attempt,
                derivation_build: build,
                ..Default::default()
            }]
        };
        let no_chunks = Vec::<build_log_chunk::Model>::new;
        let db = mock_db()
            .append_query_results([status(BuildStatus::Building)])
            .append_query_results([attempts()])
            .append_query_results([no_chunks(), no_chunks(), no_chunks()])
            .append_query_results([no_chunks(), no_chunks()])
            .append_query_results([status(BuildStatus::Completed)])
            .append_query_results([attempts()])
            .append_query_results([no_chunks(), no_chunks()])
            .into_connection();
        let logs = InMemoryLogStorage::new();
        logs.seed(attempt, "one line\n");
        let state = TestState::new()
            .web_db(db)
            .log_storage(Arc::new(logs))
            .build();
        let readers = Arc::new(LiveLogReaders::default());
        let mut first = readers.watch_or_start_reader(&state, build);
        first
            .wait_for(|snapshot| snapshot.state == BuildLogReaderState::Following)
            .await
            .expect("the reader follows the build");

        let mut second = {
            let open = readers.open.lock().unwrap();
            drop(first);
            std::thread::sleep(Duration::from_millis(100));
            let reader = open.get(&build).and_then(Weak::upgrade);
            reader.expect("the reader still exists").subscribe()
        };

        let snapshot = second
            .wait_for(|snapshot| snapshot.state == BuildLogReaderState::Finished)
            .await
            .expect("the reader starts again");
        assert_eq!(snapshot.recent, "one line\n");
    }

    #[tokio::test(start_paused = true)]
    async fn failed_read_aborts_the_stream_and_removes_the_reader() {
        let build = DerivationBuildId::now_v7();
        let db = mock_db()
            .append_query_errors([sea_orm::DbErr::Custom("database down".into())])
            .into_connection();
        let state = TestState::new().web_db(db).build();
        let readers = Arc::new(LiveLogReaders::default());

        let items: Vec<_> = readers.build_log_stream(&state, build).collect().await;

        assert_eq!(items.len(), 1);
        assert!(items[0].is_err());
        assert!(readers.open.lock().unwrap().is_empty());
    }
}
