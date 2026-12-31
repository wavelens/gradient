/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::future::Future;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use gradient_wire::messages::ClientMessage;
use gradient_worker_client::connection::reconnecting::ReconnectingWriter;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Mutex, watch};
use tracing::{debug, warn};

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
    hold_requested: AtomicBool,
    start_sent: AtomicBool,
}

#[derive(Default)]
struct State {
    buffering: bool,
    file_len: u64,
    offset: u64,
    marker_len: u64,
    dropped: u64,
    lost_bytes: u64,
    batch: Vec<u8>,
    batch_accepted: u64,
}

impl State {
    fn count_lost_bytes(&mut self, bytes: u64, error: &anyhow::Error) {
        if self.lost_bytes == 0 {
            warn!(error = %format!("{error:#}"), "The worker can't write to or read the job log file. Parts of the log get lost. The job can continue running.");
        }
        self.lost_bytes += bytes;
    }

    fn take_lost_bytes_log_line(&mut self) -> Option<String> {
        match std::mem::take(&mut self.lost_bytes) {
            0 => None,
            n => Some(format!(
                "\n[gradient] The worker lost {n} bytes of log after the log file write or read failed\n"
            )),
        }
    }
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
                hold_requested: AtomicBool::new(false),
                start_sent: AtomicBool::new(true),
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
        let offset = match read_number(&dir.join(format!("{key}.offset")))? {
            offset if offset <= file_len => offset,
            _ => 0,
        };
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

    pub async fn send(&self, writer: &impl LogChunkSender, data: Vec<u8>) {
        self.add_to_batch(writer, &data, true).await;
    }

    #[cfg(feature = "exec")]
    pub async fn send_note(&self, writer: &impl LogChunkSender, data: Vec<u8>) {
        self.add_to_batch(writer, &data, false).await;
    }

    #[cfg(feature = "exec")]
    pub async fn skip(&self, bytes: u64) {
        let mut state = self.inner.state.lock().await;
        if state.batch.is_empty() {
            self.count_accepted(bytes).await;
        } else {
            state.batch_accepted += bytes;
        }
    }

    pub async fn flush(&self, writer: &impl LogChunkSender) {
        let mut state = self.inner.state.lock().await;
        self.send_batch(writer, &mut state).await;
    }

    pub fn hold_log(&self) {
        self.inner.hold_requested.store(true, Ordering::SeqCst);
    }

    pub fn release_hold(&self) {
        self.inner.hold_requested.store(false, Ordering::SeqCst);
    }

    pub fn keep_log_until_start(&self) {
        self.inner.start_sent.store(false, Ordering::SeqCst);
    }

    pub fn release_hold_and_upload(&self, writer: &impl LogChunkSender) {
        if !self.inner.start_sent.swap(true, Ordering::SeqCst) {
            self.spawn_upload_task(writer);
        }
    }

    pub fn spawn_upload_task(&self, writer: &impl LogChunkSender) {
        let (log, writer) = (self.clone(), writer.clone());
        #[expect(
            clippy::disallowed_methods,
            reason = "ends with the replay; a lost session ends it early"
        )]
        tokio::spawn(async move {
            if let Err(e) = log.replay(&writer).await {
                debug!(error = %e, "job log replay cut short; the next session resumes it");
            }
        });
    }

    fn is_held(&self) -> bool {
        self.inner.hold_requested.load(Ordering::SeqCst)
            || !self.inner.start_sent.load(Ordering::SeqCst)
    }

    async fn add_to_batch(&self, writer: &impl LogChunkSender, data: &[u8], counted: bool) {
        let mut state = self.inner.state.lock().await;
        let opens_batch = state.batch.is_empty();
        state.batch.extend_from_slice(data);
        if counted {
            state.batch_accepted += data.len() as u64;
        }
        if state.batch.len() >= BATCH_BYTES {
            self.send_batch(writer, &mut state).await;
        } else if opens_batch {
            self.flush_after_window(writer.clone());
        }
    }

    fn flush_after_window(&self, writer: impl LogChunkSender) {
        let log = self.clone();
        #[expect(
            clippy::disallowed_methods,
            reason = "Run for one batch window, then exit. Completed jobs flush their own batch."
        )]
        tokio::spawn(async move {
            tokio::time::sleep(BATCH_WINDOW).await;
            log.flush(&writer).await;
        });
    }

    async fn send_batch(&self, writer: &impl LogChunkSender, state: &mut State) {
        let mut rest = Bytes::from(std::mem::take(&mut state.batch));
        while !rest.is_empty() {
            let piece = rest.split_to(BATCH_BYTES.min(rest.len()));
            self.deliver(writer, state, piece).await;
        }
        let accepted = std::mem::take(&mut state.batch_accepted);
        if accepted > 0 {
            self.count_accepted(accepted).await;
        }
    }

    async fn deliver(&self, writer: &impl LogChunkSender, state: &mut State, data: Bytes) {
        if !state.buffering {
            if !self.is_held() && writer.send_now(self.chunk(data.clone())).await.is_ok() {
                return;
            }
            state.buffering = true;
            self.inner.drained.send_replace(false);
        }
        self.append(state, &data).await;
    }

    async fn count_accepted(&self, bytes: u64) {
        let accepted = self.inner.accepted.fetch_add(bytes, Ordering::SeqCst) + bytes;
        if let Some(path) = &self.inner.accepted_file
            && let Err(e) = store_number(path, accepted).await
        {
            debug!(error = %format!("{e:#}"), "accepted output bytes not stored; a restarted worker sends them again");
        }
    }

    pub async fn replay(&self, writer: &impl LogChunkSender) -> Result<()> {
        loop {
            let mut state = self.inner.state.lock().await;
            if !state.buffering {
                self.send_batch(writer, &mut state).await;
                return Ok(());
            }
            if state.offset == state.file_len {
                if let Some(line) = state.take_lost_bytes_log_line() {
                    writer
                        .send_now(self.chunk(line.into_bytes().into()))
                        .await?;
                }
                self.remove();
                *state = State {
                    batch: std::mem::take(&mut state.batch),
                    batch_accepted: state.batch_accepted,
                    ..State::default()
                };
                self.inner.drained.send_replace(true);
                continue;
            }
            if self.is_held() {
                return Ok(());
            }
            let len = REPLAY_CHUNK_BYTES.min(state.file_len - state.offset);
            match self.read_at(state.offset, len).await {
                Ok(chunk) => writer.send_now(self.chunk(chunk.into())).await?,
                Err(e) => state.count_lost_bytes(len, &e),
            }
            state.offset += len;
            if let Err(e) = self.store_offset(state.offset).await {
                debug!(error = %format!("{e:#}"), "job log offset not stored; a restarted worker sends the part again");
            }
        }
    }

    pub async fn drained(&self) {
        let mut drained = self.inner.drained.subscribe();
        let _ = drained.wait_for(|drained| *drained).await;
    }

    pub async fn discard_buffered_log(&self) {
        let mut state = self.inner.state.lock().await;
        *state = State::default();
        self.remove();
        self.inner.drained.send_replace(true);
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

    async fn append(&self, state: &mut State, data: &[u8]) {
        let lost_before = state.lost_bytes;
        let mut text = state
            .take_lost_bytes_log_line()
            .unwrap_or_default()
            .into_bytes();
        text.extend_from_slice(data);
        if let Err(e) = self.write_to_file(state, &text).await {
            state.lost_bytes = lost_before;
            state.count_lost_bytes(data.len() as u64, &e);
            return;
        }
        state.file_len += text.len() as u64;
        let cap = self.inner.cap;
        if unsent_log_bytes(state) > cap + cap / 16
            && let Err(e) = self.drop_oldest(state).await
        {
            debug!(error = %format!("{e:#}"), "job log above its limit not shortened");
        }
    }

    async fn write_to_file(&self, state: &State, data: &[u8]) -> Result<()> {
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
        let written = async {
            file.write_all(data).await.context("append to job log")?;
            file.flush().await.context("flush job log")
        }
        .await;
        if written.is_err() {
            file.set_len(state.file_len)
                .await
                .context("remove a half-written part of the job log")?;
        }
        written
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
            "\n[gradient] {dropped} bytes of log dropped while the server accepted no log\n"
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
        self.store_offset(0).await?;
        tokio::fs::rename(&rewritten, &self.inner.log)
            .await
            .context("replace job log")?;

        state.marker_len = marker.len() as u64;
        state.dropped = dropped;
        state.file_len = state.marker_len + cap;
        state.offset = 0;
        Ok(())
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
            log.send(&attached, line.clone()).await;
        }
        log.flush(&attached).await;

        assert_eq!(attached.received(), lines.concat());
        let chunks = attached.chunks.load(Ordering::SeqCst);
        assert!(chunks * 100 < lines.len(), "{chunks} chunks");
    }

    #[tokio::test(start_paused = true)]
    async fn lines_followed_by_a_pause_go_out_together() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:x", JOB_LOG_BUFFER_CAP);
        let attached = Recorder::attached();

        log.send(&attached, b"first\n".to_vec()).await;
        log.send(&attached, b"second\n".to_vec()).await;
        tokio::time::sleep(Duration::from_secs(1)).await;

        assert_eq!(attached.received(), b"first\nsecond\n");
        assert_eq!(attached.chunks.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn chunks_sent_while_detached_replay_in_order_after_attach() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:x", JOB_LOG_BUFFER_CAP);
        let detached = Recorder::detached();
        log.send(&detached, b"a".to_vec()).await;
        log.send(&detached, b"b".to_vec()).await;
        log.flush(&detached).await;
        assert!(detached.received().is_empty());

        let attached = Recorder::attached();
        log.replay(&attached).await.unwrap();

        assert_eq!(attached.received(), b"ab");
        assert!(!dir.path().join("build_x.log").exists());
        assert!(!dir.path().join("build_x.offset").exists());
    }

    #[tokio::test]
    async fn a_held_log_waits_on_disk_and_goes_out_in_order_once_released() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:x", JOB_LOG_BUFFER_CAP);
        let attached = Recorder::attached();
        log.send(&attached, b"a".to_vec()).await;
        log.flush(&attached).await;

        log.hold_log();
        log.send(&attached, b"b".to_vec()).await;
        log.flush(&attached).await;
        log.replay(&attached).await.unwrap();
        assert_eq!(attached.received(), b"a");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), log.drained())
                .await
                .is_err(),
            "the job end waits for the held lines of its own log"
        );

        log.release_hold();
        log.send(&attached, b"c".to_vec()).await;
        log.flush(&attached).await;
        log.replay(&attached).await.unwrap();
        log.drained().await;
        assert_eq!(attached.received(), b"abc");
    }

    #[tokio::test]
    async fn a_discarded_log_is_never_sent_and_holds_no_job_end_back() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:x", JOB_LOG_BUFFER_CAP);
        let attached = Recorder::attached();
        log.keep_log_until_start();
        log.send(&attached, b"on disk".to_vec()).await;
        log.flush(&attached).await;
        log.send(&attached, b"in memory".to_vec()).await;

        log.discard_buffered_log().await;
        log.flush(&attached).await;
        tokio::time::timeout(Duration::from_millis(100), log.drained())
            .await
            .expect("the job end waits for no discarded line");

        log.release_hold_and_upload(&attached);
        log.replay(&attached).await.unwrap();
        assert!(attached.received().is_empty());
        assert!(!dir.path().join("build_x.log").exists());
    }

    #[tokio::test]
    async fn neither_a_reconnect_nor_the_server_releases_a_log_before_the_build_start_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:x", JOB_LOG_BUFFER_CAP);
        let attached = Recorder::attached();
        log.keep_log_until_start();
        log.send(&attached, b"early line".to_vec()).await;
        log.flush(&attached).await;

        log.release_hold();
        log.replay(&attached).await.unwrap();
        assert!(attached.received().is_empty());

        log.release_hold_and_upload(&attached);
        tokio::time::timeout(Duration::from_secs(5), log.drained())
            .await
            .unwrap();
        assert_eq!(attached.received(), b"early line");
    }

    #[cfg(feature = "exec")]
    #[tokio::test]
    async fn notes_leave_the_accepted_count_and_skipped_bytes_join_it() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open_resumable(dir.path(), "exec:x", JOB_LOG_BUFFER_CAP);
        let attached = Recorder::attached();

        log.send(&attached, b"hello".to_vec()).await;
        log.send_note(&attached, b"[note]".to_vec()).await;
        log.skip(3).await;
        log.flush(&attached).await;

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
        log.send(&detached, b"hello".to_vec()).await;
        log.flush(&detached).await;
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
            log.send(&detached, chunk.to_vec()).await;
        }
        log.flush(&detached).await;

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
        log.send(&Recorder::detached(), buffered.clone()).await;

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
        live.await.unwrap();
        log.flush(&attached).await;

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
            log.send(&detached, chunk.clone()).await;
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
    async fn an_unreadable_buffer_is_replaced_by_a_note_and_drained() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:x", JOB_LOG_BUFFER_CAP);
        let detached = Recorder::detached();
        log.send(&detached, b"pending".to_vec()).await;
        log.flush(&detached).await;
        std::fs::remove_file(dir.path().join("build_x.log")).unwrap();

        let next = Recorder::attached();
        log.replay(&next).await.unwrap();

        let received = String::from_utf8(next.received()).unwrap();
        assert!(received.contains("lost 7 bytes"), "{received}");
        tokio::time::timeout(Duration::from_millis(100), log.drained())
            .await
            .expect("the result of the job is not held back");
    }

    #[tokio::test]
    async fn output_that_fits_no_file_is_counted_in_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        std::fs::write(&log_dir, "a file in place of the directory").unwrap();
        let log = JobLog::open_resumable(&log_dir, "exec:x", JOB_LOG_BUFFER_CAP);
        let detached = Recorder::detached();
        log.send(&detached, b"lost".to_vec()).await;
        log.flush(&detached).await;
        std::fs::remove_file(&log_dir).unwrap();
        log.send(&detached, b"kept".to_vec()).await;
        log.flush(&detached).await;

        let next = Recorder::attached();
        log.replay(&next).await.unwrap();

        let received = String::from_utf8(next.received()).unwrap();
        assert!(received.contains("lost 4 bytes"), "{received}");
        assert!(received.ends_with("\nkept"), "{received}");
    }

    #[cfg(feature = "exec")]
    #[tokio::test]
    async fn an_offset_beyond_the_log_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("exec_x.offset"), "99").unwrap();
        let log = JobLog::reopen(dir.path(), "exec:x", JOB_LOG_BUFFER_CAP).unwrap();
        let detached = Recorder::detached();
        log.send(&detached, b"new".to_vec()).await;
        log.flush(&detached).await;

        let next = Recorder::attached();
        log.replay(&next).await.unwrap();
        assert_eq!(next.received(), b"new");
    }

    #[tokio::test]
    async fn drained_waits_until_the_buffer_is_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::open(dir.path(), "build:x", JOB_LOG_BUFFER_CAP);
        let detached = Recorder::detached();
        log.send(&detached, b"pending".to_vec()).await;
        log.flush(&detached).await;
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
