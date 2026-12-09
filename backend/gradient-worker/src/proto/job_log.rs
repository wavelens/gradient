/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::future::Future;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use gradient_wire::messages::ClientMessage;
use gradient_worker_client::connection::reconnecting::ReconnectingWriter;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Mutex, watch};
use tracing::debug;

pub const JOB_LOG_BUFFER_CAP: u64 = 1 << 30;

const REPLAY_CHUNK_BYTES: u64 = 256 * 1024;

const BATCH_BYTES: usize = 64 * 1024;

const BATCH_WINDOW: Duration = Duration::from_millis(100);

pub trait LogChunkSender: Clone + Send + Sync + 'static {
    fn send_now(&self, msg: ClientMessage) -> impl Future<Output = Result<()>> + Send;
}

impl LogChunkSender for ReconnectingWriter {
    fn send_now(&self, msg: ClientMessage) -> impl Future<Output = Result<()>> + Send {
        ReconnectingWriter::send_now(self, msg)
    }
}

#[derive(Clone)]
pub struct JobLog {
    inner: Arc<Inner>,
}

struct Inner {
    job_id: String,
    dir: PathBuf,
    log: PathBuf,
    offset: PathBuf,
    accepted_file: Option<PathBuf>,
    accepted: AtomicU64,
    cap: u64,
    state: Mutex<State>,
    drained: watch::Sender<bool>,
}

#[derive(Default)]
struct State {
    buffering: bool,
    file_len: u64,
    offset: u64,
    marker_len: u64,
    dropped: u64,
    batch: Vec<u8>,
    batch_accepted: u64,
}

pub(crate) fn file_key(job_id: &str) -> String {
    job_id
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'-' {
                char::from(b)
            } else {
                '_'
            }
        })
        .collect()
}

impl JobLog {
    pub fn open(dir: &Path, job_id: &str, cap: u64) -> Self {
        Self::with_state(dir, job_id, cap, false, State::default(), 0)
    }

    pub fn open_resumable(dir: &Path, job_id: &str, cap: u64) -> Self {
        Self::with_state(dir, job_id, cap, true, State::default(), 0)
    }

    fn with_state(
        dir: &Path,
        job_id: &str,
        cap: u64,
        resumable: bool,
        state: State,
        accepted: u64,
    ) -> Self {
        let key = file_key(job_id);
        let drained = !state.buffering;
        Self {
            inner: Arc::new(Inner {
                job_id: job_id.to_owned(),
                dir: dir.to_owned(),
                log: dir.join(format!("{key}.log")),
                offset: dir.join(format!("{key}.offset")),
                accepted_file: resumable.then(|| dir.join(format!("{key}.accepted"))),
                accepted: AtomicU64::new(accepted),
                cap,
                state: Mutex::new(state),
                drained: watch::Sender::new(drained),
            }),
        }
    }

    #[cfg(feature = "exec")]
    pub fn reopen(dir: &Path, job_id: &str, cap: u64) -> Result<Self> {
        let key = file_key(job_id);
        let file_len = match std::fs::metadata(dir.join(format!("{key}.log"))) {
            Ok(metadata) => metadata.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e).context("read the job log size"),
        };
        let offset = read_number(&dir.join(format!("{key}.offset")))?;
        let accepted = read_number(&dir.join(format!("{key}.accepted")))?;
        let state = State {
            buffering: file_len > offset,
            file_len,
            offset,
            ..State::default()
        };
        Ok(Self::with_state(dir, job_id, cap, true, state, accepted))
    }

    #[cfg(feature = "exec")]
    pub fn accepted(&self) -> u64 {
        self.inner.accepted.load(Ordering::SeqCst)
    }

    pub async fn send(&self, writer: &impl LogChunkSender, data: Vec<u8>) -> Result<()> {
        self.add_to_batch(writer, &data, true).await
    }

    #[cfg(feature = "exec")]
    pub async fn send_note(&self, writer: &impl LogChunkSender, data: Vec<u8>) -> Result<()> {
        self.add_to_batch(writer, &data, false).await
    }

    #[cfg(feature = "exec")]
    pub async fn skip(&self, bytes: u64) -> Result<()> {
        let mut state = self.inner.state.lock().await;
        if state.batch.is_empty() {
            self.count_accepted(bytes).await
        } else {
            state.batch_accepted += bytes;
            Ok(())
        }
    }

    pub async fn flush(&self, writer: &impl LogChunkSender) -> Result<()> {
        let mut state = self.inner.state.lock().await;
        self.send_batch(writer, &mut state).await
    }

    async fn add_to_batch(
        &self,
        writer: &impl LogChunkSender,
        data: &[u8],
        counted: bool,
    ) -> Result<()> {
        let mut state = self.inner.state.lock().await;
        let opens_batch = state.batch.is_empty();
        state.batch.extend_from_slice(data);
        if counted {
            state.batch_accepted += data.len() as u64;
        }
        if state.batch.len() >= BATCH_BYTES {
            return self.send_batch(writer, &mut state).await;
        }
        if opens_batch {
            self.flush_after_window(writer.clone());
        }
        Ok(())
    }

    fn flush_after_window(&self, writer: impl LogChunkSender) {
        let log = self.clone();
        #[expect(
            clippy::disallowed_methods,
            reason = "Run for one batch window, then exit. Completed jobs flush their own batch."
        )]
        tokio::spawn(async move {
            tokio::time::sleep(BATCH_WINDOW).await;
            if let Err(e) = log.flush(&writer).await {
                debug!(error = %e, "Failed to send or buffer a batch of job logs");
            }
        });
    }

    async fn send_batch(&self, writer: &impl LogChunkSender, state: &mut State) -> Result<()> {
        let mut rest = Bytes::from(std::mem::take(&mut state.batch));
        while !rest.is_empty() {
            let piece = rest.split_to(BATCH_BYTES.min(rest.len()));
            self.deliver(writer, state, piece).await?;
        }
        let accepted = std::mem::take(&mut state.batch_accepted);
        if accepted > 0 {
            self.count_accepted(accepted).await?;
        }
        Ok(())
    }

    async fn deliver(
        &self,
        writer: &impl LogChunkSender,
        state: &mut State,
        data: Bytes,
    ) -> Result<()> {
        let sent = !state.buffering && writer.send_now(self.chunk(data.clone())).await.is_ok();
        if !sent {
            if !state.buffering {
                state.buffering = true;
                self.inner.drained.send_replace(false);
            }
            self.append(state, &data).await?;
        }
        Ok(())
    }

    async fn count_accepted(&self, bytes: u64) -> Result<()> {
        let accepted = self.inner.accepted.fetch_add(bytes, Ordering::SeqCst) + bytes;
        match &self.inner.accepted_file {
            Some(path) => store_number(path, accepted).await,
            None => Ok(()),
        }
    }

    pub async fn replay(&self, writer: &impl LogChunkSender) -> Result<()> {
        loop {
            let mut state = self.inner.state.lock().await;
            if !state.buffering {
                return self.send_batch(writer, &mut state).await;
            }
            if state.offset == state.file_len {
                self.remove();
                *state = State {
                    batch: std::mem::take(&mut state.batch),
                    batch_accepted: state.batch_accepted,
                    ..State::default()
                };
                self.inner.drained.send_replace(true);
                continue;
            }
            let len = REPLAY_CHUNK_BYTES.min(state.file_len - state.offset);
            let chunk = self.read_at(state.offset, len).await?;
            writer.send_now(self.chunk(chunk.into())).await?;
            state.offset += len;
            self.store_offset(state.offset).await?;
        }
    }

    pub async fn drained(&self) {
        let mut drained = self.inner.drained.subscribe();
        let _ = drained.wait_for(|drained| *drained).await;
    }

    pub fn remove(&self) {
        let _ = std::fs::remove_file(&self.inner.log);
        let _ = std::fs::remove_file(&self.inner.offset);
        if let Some(accepted) = &self.inner.accepted_file {
            let _ = std::fs::remove_file(accepted);
        }
    }

    fn chunk(&self, data: Bytes) -> ClientMessage {
        ClientMessage::LogChunk {
            job_id: self.inner.job_id.clone(),
            data,
        }
    }

    async fn append(&self, state: &mut State, data: &[u8]) -> Result<()> {
        if state.file_len == 0 {
            tokio::fs::create_dir_all(&self.inner.dir)
                .await
                .with_context(|| format!("create job log dir {}", self.inner.dir.display()))?;
        }
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.inner.log)
            .await
            .with_context(|| format!("open job log {}", self.inner.log.display()))?;
        file.write_all(data).await.context("append to job log")?;
        file.flush().await.context("flush job log")?;
        state.file_len += data.len() as u64;
        let cap = self.inner.cap;
        if unsent_log_bytes(state) > cap + cap / 16 {
            self.drop_oldest(state).await?;
        }
        Ok(())
    }

    async fn drop_oldest(&self, state: &mut State) -> Result<()> {
        let cap = self.inner.cap;
        let carried = if state.offset < state.marker_len {
            state.dropped
        } else {
            0
        };
        let dropped = carried + unsent_log_bytes(state) - cap;
        let marker = format!(
            "\n[gradient] {dropped} bytes of log dropped while the server was unreachable\n"
        );

        let rewritten = self.inner.log.with_extension("log.tmp");
        let mut target = tokio::fs::File::create(&rewritten)
            .await
            .context("create rewritten job log")?;
        target.write_all(marker.as_bytes()).await?;
        let mut source = tokio::fs::File::open(&self.inner.log).await?;
        source.seek(SeekFrom::Start(state.file_len - cap)).await?;
        tokio::io::copy(&mut source.take(cap), &mut target).await?;
        target.flush().await?;
        tokio::fs::rename(&rewritten, &self.inner.log)
            .await
            .context("replace job log")?;

        state.marker_len = marker.len() as u64;
        state.dropped = dropped;
        state.file_len = state.marker_len + cap;
        state.offset = 0;
        self.store_offset(0).await
    }

    async fn read_at(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        let mut file = tokio::fs::File::open(&self.inner.log)
            .await
            .with_context(|| format!("open job log {}", self.inner.log.display()))?;
        file.seek(SeekFrom::Start(offset)).await?;
        let mut chunk = vec![0; usize::try_from(len).context("replay chunk size")?];
        file.read_exact(&mut chunk).await.context("read job log")?;
        Ok(chunk)
    }

    async fn store_offset(&self, offset: u64) -> Result<()> {
        store_number(&self.inner.offset, offset).await
    }
}

#[cfg(feature = "exec")]
fn read_number(path: &Path) -> Result<u64> {
    match std::fs::read_to_string(path) {
        Ok(text) => text
            .trim()
            .parse()
            .with_context(|| format!("parse {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

async fn store_number(path: &Path, value: u64) -> Result<()> {
    let mut written = path.as_os_str().to_owned();
    written.push(".tmp");
    tokio::fs::write(&written, value.to_string()).await?;
    tokio::fs::rename(&written, path)
        .await
        .with_context(|| format!("store {}", path.display()))
}

fn unsent_log_bytes(state: &State) -> u64 {
    state.file_len - state.offset.max(state.marker_len)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::disallowed_methods,
        reason = "tests stand in for their peers by hand"
    )]

    use super::*;
    use gradient_util::sync::Mutex as SyncMutex;
    use gradient_worker_client::connection::reconnecting::SessionLost;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::Semaphore;

    #[derive(Clone)]
    struct Recorder(Arc<Recording>);

    impl std::ops::Deref for Recorder {
        type Target = Recording;

        fn deref(&self) -> &Recording {
            &self.0
        }
    }

    struct Recording {
        accepts: AtomicUsize,
        received: SyncMutex<Vec<u8>>,
        chunks: AtomicUsize,
        permits: Option<Semaphore>,
    }

    impl Recorder {
        fn recording(accepts: usize, permits: Option<Semaphore>) -> Self {
            Self(Arc::new(Recording {
                accepts: AtomicUsize::new(accepts),
                received: SyncMutex::new(Vec::new()),
                chunks: AtomicUsize::new(0),
                permits,
            }))
        }

        fn accepting(accepts: usize) -> Self {
            Self::recording(accepts, None)
        }

        fn detached() -> Self {
            Self::accepting(0)
        }

        fn attached() -> Self {
            Self::accepting(usize::MAX)
        }

        fn gated() -> Self {
            Self::recording(usize::MAX, Some(Semaphore::new(0)))
        }

        fn received(&self) -> Vec<u8> {
            self.received.lock().clone()
        }
    }

    impl LogChunkSender for Recorder {
        async fn send_now(&self, msg: ClientMessage) -> Result<()> {
            if let Some(permits) = &self.permits {
                permits.acquire().await?.forget();
            }
            let ClientMessage::LogChunk { data, .. } = msg else {
                panic!("only log chunks")
            };
            if self
                .accepts
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_err()
            {
                return Err(SessionLost.into());
            }
            self.received.lock().extend_from_slice(&data);
            self.chunks.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn chunk_len() -> usize {
        usize::try_from(REPLAY_CHUNK_BYTES).unwrap()
    }

    #[tokio::test]
    async fn many_small_lines_travel_in_few_chunks_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:x", JOB_LOG_BUFFER_CAP);
        let attached = Recorder::attached();
        let lines: Vec<Vec<u8>> = (0..20_000)
            .map(|i| format!("line {i}\n").into_bytes())
            .collect();

        for line in &lines {
            log.send(&attached, line.clone()).await.unwrap();
        }
        log.flush(&attached).await.unwrap();

        assert_eq!(attached.received(), lines.concat());
        let chunks = attached.chunks.load(Ordering::SeqCst);
        assert!(chunks * 100 < lines.len(), "{chunks} chunks");
    }

    #[tokio::test(start_paused = true)]
    async fn lines_followed_by_a_pause_go_out_together() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:x", JOB_LOG_BUFFER_CAP);
        let attached = Recorder::attached();

        log.send(&attached, b"first\n".to_vec()).await.unwrap();
        log.send(&attached, b"second\n".to_vec()).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;

        assert_eq!(attached.received(), b"first\nsecond\n");
        assert_eq!(attached.chunks.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn chunks_sent_while_detached_replay_in_order_after_attach() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:x", JOB_LOG_BUFFER_CAP);
        let detached = Recorder::detached();
        log.send(&detached, b"a".to_vec()).await.unwrap();
        log.send(&detached, b"b".to_vec()).await.unwrap();
        log.flush(&detached).await.unwrap();
        assert!(detached.received().is_empty());

        let attached = Recorder::attached();
        log.replay(&attached).await.unwrap();

        assert_eq!(attached.received(), b"ab");
        assert!(!dir.path().join("build_x.log").exists());
        assert!(!dir.path().join("build_x.offset").exists());
    }

    #[cfg(feature = "exec")]
    #[tokio::test]
    async fn notes_leave_the_accepted_count_and_skipped_bytes_join_it() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open_resumable(dir.path(), "exec:x", JOB_LOG_BUFFER_CAP);
        let attached = Recorder::attached();

        log.send(&attached, b"hello".to_vec()).await.unwrap();
        log.send_note(&attached, b"[note]".to_vec()).await.unwrap();
        log.skip(3).await.unwrap();
        log.flush(&attached).await.unwrap();

        assert_eq!(attached.received(), b"hello[note]");
        assert_eq!(log.accepted(), 8);
        let stored = std::fs::read_to_string(dir.path().join("exec_x.accepted")).unwrap();
        assert_eq!(stored, "8");
    }

    #[cfg(feature = "exec")]
    #[tokio::test]
    async fn accepted_bytes_survive_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open_resumable(dir.path(), "exec:x", JOB_LOG_BUFFER_CAP);
        let detached = Recorder::detached();
        log.send(&detached, b"hello".to_vec()).await.unwrap();
        log.flush(&detached).await.unwrap();
        drop(log);

        let log = JobLog::reopen(dir.path(), "exec:x", JOB_LOG_BUFFER_CAP).unwrap();
        assert_eq!(log.accepted(), 5);
        let attached = Recorder::attached();
        log.replay(&attached).await.unwrap();
        assert_eq!(attached.received(), b"hello");
    }

    #[tokio::test]
    async fn a_full_buffer_drops_the_oldest_bytes_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:x", 8);
        let detached = Recorder::detached();
        for chunk in b"0123456789abcdef".chunks(4) {
            log.send(&detached, chunk.to_vec()).await.unwrap();
        }
        log.flush(&detached).await.unwrap();

        let attached = Recorder::attached();
        log.replay(&attached).await.unwrap();

        let received = String::from_utf8(attached.received()).unwrap();
        let (marker, kept) = received.trim_start_matches('\n').split_once('\n').unwrap();
        assert!(marker.contains("bytes of log dropped"), "{marker}");
        assert_eq!(kept, "89abcdef");
    }

    #[tokio::test]
    async fn lines_written_during_a_replay_follow_the_replayed_ones() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:x", JOB_LOG_BUFFER_CAP);
        let buffered = vec![7u8; 4 * chunk_len()];
        log.send(&Recorder::detached(), buffered.clone())
            .await
            .unwrap();

        let attached = Recorder::gated();
        let replay = tokio::spawn({
            let (log, attached) = (log.clone(), attached.clone());
            async move { log.replay(&attached).await }
        });
        attached.permits.as_ref().unwrap().add_permits(1);
        while attached.chunks.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        let live = tokio::spawn({
            let (log, attached) = (log.clone(), attached.clone());
            async move { log.send(&attached, b"live".to_vec()).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        attached.permits.as_ref().unwrap().add_permits(100);
        replay.await.unwrap().unwrap();
        live.await.unwrap().unwrap();
        log.flush(&attached).await.unwrap();

        let received = attached.received();
        assert_eq!(&received[..buffered.len()], &buffered[..]);
        assert_eq!(&received[buffered.len()..], b"live");
    }

    #[tokio::test]
    async fn a_replay_cut_by_a_session_loss_resumes_at_the_stored_offset() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:x", JOB_LOG_BUFFER_CAP);
        let detached = Recorder::detached();
        let chunks: Vec<Vec<u8>> = (0u8..3).map(|i| vec![i; chunk_len()]).collect();
        for chunk in &chunks {
            log.send(&detached, chunk.clone()).await.unwrap();
        }

        let cut = Recorder::accepting(1);
        assert!(log.replay(&cut).await.is_err());
        assert_eq!(cut.received(), chunks[0]);
        let stored = std::fs::read_to_string(dir.path().join("build_x.offset")).unwrap();
        assert_eq!(stored, chunk_len().to_string());

        let next = Recorder::attached();
        log.replay(&next).await.unwrap();
        assert_eq!(next.received(), [&chunks[1][..], &chunks[2][..]].concat());
    }

    #[tokio::test]
    async fn drained_waits_until_the_buffer_is_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:x", JOB_LOG_BUFFER_CAP);
        let detached = Recorder::detached();
        log.send(&detached, b"pending".to_vec()).await.unwrap();
        log.flush(&detached).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), log.drained())
                .await
                .is_err()
        );

        log.replay(&Recorder::attached()).await.unwrap();
        tokio::time::timeout(Duration::from_millis(100), log.drained())
            .await
            .expect("a replayed buffer is drained");
    }
}
