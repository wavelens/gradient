/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_util::sync::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use anyhow::Result;
use bytes::Bytes;
use gradient_storage::{PartialStore, PartialWriter};
use gradient_wire::messages::{CompressedNar, ServerMessage, TRANSFER_TIMEOUT};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, warn};

const STAGE_QUEUE_DEPTH: usize = 8;
pub const MAX_OPEN_REQUESTS: usize = 32;

type Key = (String, String);

struct NarChunk {
    data: Bytes,
    offset: u64,
    is_final: bool,
}

pub struct StagedBody(PathBuf);

impl StagedBody {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagedBody {
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.0);
        let remove = move || {
            if let Err(e) = std::fs::remove_file(&path) {
                warn!(path = %path.display(), error = %e, "could not remove a staged NAR");
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(remove)),
            Err(_) => remove(),
        }
    }
}

/// Clones share a staged body, and the last clone removes its file. Failed and aborted jobs
/// leave nothing behind that way.
#[derive(Clone)]
pub enum NarPayload {
    File(Arc<StagedBody>),
    Bytes(Arc<Vec<u8>>),
}

impl From<Vec<u8>> for NarPayload {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Bytes(Arc::new(bytes))
    }
}

impl From<PathBuf> for NarPayload {
    fn from(staged: PathBuf) -> Self {
        Self::File(Arc::new(StagedBody(staged)))
    }
}

impl std::fmt::Debug for NarPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NarPayload::File(body) => write!(f, "NarPayload::File({})", body.path().display()),
            NarPayload::Bytes(bytes) => write!(f, "NarPayload::Bytes({} bytes)", bytes.len()),
        }
    }
}

pub(crate) enum WeakNarPayload {
    File(Weak<StagedBody>),
    Bytes(Weak<Vec<u8>>),
}

impl WeakNarPayload {
    pub(crate) fn upgrade(&self) -> Option<NarPayload> {
        match self {
            Self::File(body) => body.upgrade().map(NarPayload::File),
            Self::Bytes(bytes) => bytes.upgrade().map(NarPayload::Bytes),
        }
    }
}

impl NarPayload {
    pub(crate) fn downgrade(&self) -> WeakNarPayload {
        match self {
            NarPayload::File(body) => WeakNarPayload::File(Arc::downgrade(body)),
            NarPayload::Bytes(bytes) => WeakNarPayload::Bytes(Arc::downgrade(bytes)),
        }
    }

    pub fn reader(&self) -> std::io::Result<Box<dyn std::io::Read + Send + '_>> {
        match self {
            NarPayload::Bytes(bytes) => Ok(Box::new(std::io::Cursor::new(bytes.as_slice()))),
            NarPayload::File(body) => Ok(Box::new(std::fs::File::open(body.path())?)),
        }
    }

    pub async fn read_bytes(&self) -> Result<std::borrow::Cow<'_, [u8]>> {
        match self {
            NarPayload::Bytes(bytes) => Ok(std::borrow::Cow::Borrowed(bytes.as_slice())),
            NarPayload::File(body) => Ok(std::borrow::Cow::Owned(
                tokio::fs::read(body.path()).await.map_err(|e| {
                    anyhow::anyhow!("read staged NAR {}: {e}", body.path().display())
                })?,
            )),
        }
    }

    pub async fn byte_len(&self) -> u64 {
        match self {
            NarPayload::Bytes(bytes) => bytes.len() as u64,
            NarPayload::File(body) => tokio::fs::metadata(body.path())
                .await
                .map_or(0, |m| m.len()),
        }
    }

    pub async fn into_bytes(self) -> Result<Vec<u8>> {
        match self {
            NarPayload::Bytes(bytes) => Ok(Arc::unwrap_or_clone(bytes)),
            file => Ok(file.read_bytes().await?.into_owned()),
        }
    }
}

enum Sink {
    Disk {
        writer: Box<PartialWriter>,
        store: PartialStore,
        key: String,
    },
    Memory(Vec<u8>),
}

impl Sink {
    async fn append(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        match self {
            Sink::Disk { writer, .. } => writer.append(offset, data).await,
            Sink::Memory(buf) => {
                anyhow::ensure!(
                    offset == buf.len() as u64,
                    "offset {offset} does not match length {}",
                    buf.len()
                );
                buf.extend_from_slice(data);
                Ok(())
            }
        }
    }

    fn len(&self) -> u64 {
        match self {
            Sink::Disk { writer, .. } => writer.len(),
            Sink::Memory(buf) => buf.len() as u64,
        }
    }

    async fn finish(self) -> Result<NarPayload> {
        match self {
            Sink::Memory(buf) => Ok(buf.into()),
            Sink::Disk { writer, store, key } => {
                let staged = writer.finish_without_fsync().await?;
                match store.detach(&key).await? {
                    Some(claim) => Ok(store.path(&claim).into()),
                    None => Ok(staged.path.into()),
                }
            }
        }
    }

    async fn discard(self) {
        if let Sink::Disk { writer, store, key } = self {
            drop(writer);
            if let Err(e) = store.discard(&key).await {
                warn!(%key, error = %e, "could not discard a failed NAR partial");
            }
        }
    }
}

/// A presigned download takes the same staging as a pushed NAR and ends as the same payload.
/// An unfinished download has no resume, and its partial goes with the sink.
pub struct DownloadSink(Option<Sink>);

impl DownloadSink {
    pub fn memory() -> Self {
        Self(Some(Sink::Memory(Vec::new())))
    }

    pub fn len(&self) -> u64 {
        self.0.as_ref().map_or(0, Sink::len)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub async fn append(&mut self, data: &[u8]) -> Result<()> {
        let offset = self.len();
        match self.0.as_mut() {
            Some(sink) => sink.append(offset, data).await,
            None => Ok(()),
        }
    }

    pub async fn finish(mut self) -> Result<NarPayload> {
        match self.0.take() {
            Some(sink) => {
                tokio::runtime::Handle::current()
                    .spawn(sink.finish())
                    .await?
            }
            None => Ok(Vec::new().into()),
        }
    }

    pub async fn remove_partial_file(mut self) {
        if let Some(sink) = self.0.take() {
            sink.discard().await;
        }
    }
}

impl Drop for DownloadSink {
    fn drop(&mut self) {
        if let Some(sink) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(sink.discard());
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferFailure {
    Unavailable(String),
    Transient(String),
}

#[derive(Debug)]
pub struct NarUnavailable {
    pub store_path: String,
    pub reason: String,
}

impl std::fmt::Display for NarUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the cache cannot serve {}: {}",
            self.store_path, self.reason
        )
    }
}

impl std::error::Error for NarUnavailable {}

#[derive(Default)]
struct Inner {
    streams: HashMap<Key, mpsc::Sender<NarChunk>>,
    waiters: HashMap<Key, Waiter>,
    staging: HashMap<Key, CancellationToken>,
    batch_reply_senders: HashMap<String, oneshot::Sender<Vec<CompressedNar>>>,
}

pub type PendingNarBatch = oneshot::Receiver<Vec<CompressedNar>>;

#[derive(Clone)]
pub struct NarReceiver {
    inner: Arc<Mutex<Inner>>,
    partial: Option<PartialStore>,
    stagers: TaskTracker,
    downloads: crate::shared_download::SharedDownloads,
    request_slots: Arc<Semaphore>,
    nar_part_sent_tx: watch::Sender<()>,
}

impl Default for NarReceiver {
    fn default() -> Self {
        Self {
            inner: Arc::default(),
            partial: None,
            stagers: TaskTracker::default(),
            downloads: crate::shared_download::SharedDownloads::default(),
            request_slots: Arc::new(Semaphore::new(MAX_OPEN_REQUESTS)),
            nar_part_sent_tx: watch::Sender::new(()),
        }
    }
}

struct Waiter {
    tx: oneshot::Sender<Result<NarPayload, TransferFailure>>,
    progress: watch::Sender<u64>,
}

pub struct PendingNar {
    job_id: String,
    store_path: String,
    rx: oneshot::Receiver<Result<NarPayload, TransferFailure>>,
    progress: watch::Receiver<u64>,
}

impl PendingNar {
    pub fn store_path(&self) -> &str {
        &self.store_path
    }

    pub fn received(&self) -> watch::Receiver<u64> {
        self.progress.clone()
    }
}

fn store_hash(store_path: &str) -> Option<&str> {
    let hash = store_path
        .strip_prefix("/nix/store/")
        .unwrap_or(store_path)
        .split('-')
        .next()?;
    (hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(hash)
}

/// The key is namespaced by `job_id` because two jobs can transfer the same store path at once.
/// Interleaved appends to a shared partial would fail "non-contiguous" and corrupt the staged NAR.
fn partial_key(job_id: &str, store_path: &str) -> Option<String> {
    store_hash(store_path).map(|hash| format!("{job_id}/{hash}"))
}

#[derive(Clone, Copy)]
enum Resume {
    Staged,
    Fresh,
}

struct StreamSpec {
    key: Key,
    disk_key: Option<String>,
    token: String,
    expected: Option<u64>,
    progress: Option<watch::Sender<u64>>,
}

/// The link back is weak on purpose. A full clone would keep its own sender alive, and a lost
/// connection would leak the task and its open `.partial`.
struct Stager {
    inner: Weak<Mutex<Inner>>,
    partial: Option<PartialStore>,
}

impl Stager {
    async fn deliver(&self, key: &Key, result: Result<NarPayload, TransferFailure>) {
        match self.inner.upgrade() {
            None => {}
            Some(inner) => {
                let mut g = inner.lock();
                g.streams.remove(key);
                g.staging.remove(key);
                match g.waiters.remove(key) {
                    Some(waiter) => {
                        if waiter.tx.send(result).is_err() {
                            debug!(job_id = %key.0, store_path = %key.1, "NAR waiter went away before delivery");
                        }
                    }
                    None => {
                        warn!(job_id = %key.0, store_path = %key.1, "NAR delivery with no waiter - discarding");
                    }
                }
            }
        }
    }

    async fn abandon(&self, spec: &StreamSpec, reason: String) {
        if let (Some(store), Some(disk_key)) = (self.partial.as_ref(), spec.disk_key.as_deref())
            && let Err(e) = store.discard(disk_key).await
        {
            warn!(job_id = %spec.key.0, store_path = %spec.key.1, error = %e, "could not discard a failed NAR partial");
        }
        self.deliver(&spec.key, Err(TransferFailure::Transient(reason)))
            .await;
    }

    async fn open_sink(&self, spec: &StreamSpec, resume: Resume) -> Result<Sink> {
        let (Some(store), Some(disk_key)) = (self.partial.as_ref(), spec.disk_key.as_deref())
        else {
            return Ok(Sink::Memory(Vec::new()));
        };

        let resume_from = match resume {
            Resume::Staged => store.received_len(disk_key, &spec.token).await.unwrap_or(0),
            Resume::Fresh => 0,
        };
        let writer = store
            .open_writer(disk_key, &spec.token, resume_from, 0)
            .await?;
        debug!(job_id = %spec.key.0, store_path = %spec.key.1, resume_from, "staging pulled NAR to disk");
        Ok(Sink::Disk {
            writer: Box::new(writer),
            store: store.clone(),
            key: disk_key.to_owned(),
        })
    }
}

async fn stage_pull(
    stager: Stager,
    spec: StreamSpec,
    mut sink: Sink,
    mut rx: mpsc::Receiver<NarChunk>,
) {
    let key = &spec.key;

    while let Some(NarChunk {
        data,
        offset,
        is_final,
    }) = rx.recv().await
    {
        if offset == 0 && sink.len() != 0 {
            warn!(job_id = %key.0, store_path = %key.1, "server restarted the NAR transfer from 0");
            sink = match stager.open_sink(&spec, Resume::Fresh).await {
                Ok(fresh) => fresh,
                Err(e) => {
                    stager
                        .abandon(&spec, format!("could not restage NAR: {e}"))
                        .await;
                    return;
                }
            };
        }

        if !data.is_empty() {
            if let Err(e) = sink.append(offset, &data).await {
                stager
                    .abandon(&spec, format!("partial append failed: {e}"))
                    .await;
                return;
            }
            if let Some(progress) = &spec.progress {
                progress.send_replace(sink.len());
            }
        }

        if !is_final {
            continue;
        }

        let staged = sink.len();

        if let Some(total) = spec.expected
            && staged != total
        {
            drop(sink);
            stager
                .abandon(
                    &spec,
                    format!("assembled NAR {staged} bytes != advertised {total} bytes"),
                )
                .await;
            return;
        }

        match sink.finish().await {
            Ok(payload) => stager.deliver(key, Ok(payload)).await,
            Err(e) => {
                stager
                    .abandon(&spec, format!("staging {} failed: {e}", key.1))
                    .await;
            }
        }
        return;
    }

    if let Sink::Disk { writer, .. } = sink
        && let Err(e) = writer.finish_without_fsync().await
    {
        warn!(job_id = %key.0, store_path = %key.1, error = %e, "flushing an interrupted NAR staging failed");
    }
}

async fn stalled(mut progress: watch::Receiver<u64>, mut nar_part_sent: watch::Receiver<()>) {
    loop {
        let waits_for_first_byte = *progress.borrow_and_update() == 0;
        tokio::select! {
            changed = progress.changed() => if changed.is_err() {
                std::future::pending::<()>().await;
            },
            Ok(()) = nar_part_sent.changed(), if waits_for_first_byte => {}
            () = tokio::time::sleep(TRANSFER_TIMEOUT) => return,
        }
    }
}

impl NarReceiver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_partial_store(store: PartialStore) -> Self {
        Self {
            partial: Some(store),
            ..Self::default()
        }
    }

    pub fn free_disk_bytes(&self) -> Option<u64> {
        gradient_storage::disk_space_of_dir(self.partial.as_ref()?.root())
            .ok()
            .map(|space| space.free_bytes)
    }

    pub async fn resumable(&self, job_id: &str, store_path: &str) -> (u64, Option<String>) {
        let Some(store) = self.partial.as_ref() else {
            return (0, None);
        };
        let Some(key) = partial_key(job_id, store_path) else {
            return (0, None);
        };
        (store.staged_len(&key).await, store.token(&key).await)
    }

    pub async fn acquire_permit(&self) -> Result<OwnedSemaphorePermit> {
        Ok(self.request_slots.clone().acquire_owned().await?)
    }

    pub fn shared_downloads(&self) -> &crate::shared_download::SharedDownloads {
        &self.downloads
    }

    pub async fn stage_download(&self, job_id: &str, store_path: &str) -> Result<DownloadSink> {
        let (Some(store), Some(key)) = (self.partial.as_ref(), partial_key(job_id, store_path))
        else {
            return Ok(DownloadSink::memory());
        };
        let store = store.clone();
        let opening = async move {
            let writer = store.open_writer(&key, "", 0, 0).await?;
            Ok(DownloadSink(Some(Sink::Disk {
                writer: Box::new(writer),
                store,
                key,
            })))
        };
        self.stagers.spawn(opening).await?
    }

    pub async fn discard_partial(&self, job_id: &str, store_path: &str) {
        if let (Some(store), Some(key)) = (self.partial.as_ref(), partial_key(job_id, store_path))
            && let Err(e) = store.discard(&key).await
        {
            warn!(%job_id, %store_path, error = %e, "could not discard an unused NAR partial");
        }
    }

    pub fn register(&self, job_id: &str, store_path: &str) -> PendingNar {
        let key = (job_id.to_owned(), store_path.to_owned());
        let (tx, rx) = oneshot::channel();
        let (progress, progress_rx) = watch::channel(0);
        self.inner
            .lock()
            .waiters
            .insert(key, Waiter { tx, progress });
        PendingNar {
            job_id: job_id.to_owned(),
            store_path: store_path.to_owned(),
            rx,
            progress: progress_rx,
        }
    }

    pub async fn await_pending(&self, pending: PendingNar) -> Result<NarPayload> {
        let PendingNar {
            job_id,
            store_path,
            rx,
            progress,
        } = pending;
        let key = (job_id.clone(), store_path.clone());
        let outcome = tokio::select! {
            delivered = rx => Ok(delivered),
            () = stalled(progress, self.nar_part_sent_tx.subscribe()) => Err(()),
        };
        match outcome {
            Ok(Ok(Ok(payload))) => Ok(payload),
            Ok(Ok(Err(TransferFailure::Unavailable(reason)))) => {
                Err(anyhow::Error::new(NarUnavailable { store_path, reason }))
            }
            Ok(Ok(Err(TransferFailure::Transient(reason)))) => Err(anyhow::anyhow!(
                "NAR transfer for {} failed: {}",
                store_path,
                reason
            )),
            Ok(Err(_)) => Err(anyhow::anyhow!(
                "NarPush waiter dropped for {}/{} - connection closed or superseded?",
                job_id,
                store_path
            )),
            Err(_) => {
                let mut g = self.inner.lock();
                g.streams.remove(&key);
                g.waiters.remove(&key);
                g.staging.remove(&key);
                Err(anyhow::anyhow!(
                    "NarRequest for {} made no progress for {}s waiting for NarPush \
                     (job_id={})",
                    store_path,
                    TRANSFER_TIMEOUT.as_secs(),
                    job_id,
                ))
            }
        }
    }

    #[cfg(test)]
    pub async fn wait_for(&self, job_id: &str, store_path: &str) -> Result<NarPayload> {
        let pending = self.register(job_id, store_path);
        self.await_pending(pending).await
    }

    pub fn note_header(&self, job_id: &str, store_path: &str, total_bytes: u64, token: &str) {
        self.open_stream(self.spec(job_id, store_path, token, Some(total_bytes)));
    }

    fn spec(
        &self,
        job_id: &str,
        store_path: &str,
        token: &str,
        expected: Option<u64>,
    ) -> StreamSpec {
        StreamSpec {
            key: (job_id.to_owned(), store_path.to_owned()),
            disk_key: self
                .partial
                .as_ref()
                .and_then(|_| partial_key(job_id, store_path)),
            token: token.to_owned(),
            expected,
            progress: None,
        }
    }

    async fn accept_chunk(&self, job_id: &str, store_path: &str, chunk: NarChunk) {
        self.nar_part_sent_tx.send_replace(());
        let key = (job_id.to_owned(), store_path.to_owned());
        let tx = {
            let g = self.inner.lock();
            match g.streams.get(&key).cloned() {
                Some(tx) => Some(tx),
                None => {
                    let requested = g.waiters.contains_key(&key);
                    drop(g);
                    requested.then(|| self.open_stream(self.spec(job_id, store_path, "", None)))
                }
            }
        };

        let Some(tx) = tx else {
            warn!(%job_id, %store_path, "NarPush for a path nothing requested - discarding");
            return;
        };

        if tx.send(chunk).await.is_err() {
            debug!(%job_id, %store_path, "NAR chunk for a finished stream - discarding");
        }
    }

    fn open_stream(&self, mut spec: StreamSpec) -> mpsc::Sender<NarChunk> {
        let (tx, rx) = mpsc::channel(STAGE_QUEUE_DEPTH);
        let staging = CancellationToken::new();
        {
            let mut g = self.inner.lock();
            spec.progress = g.waiters.get(&spec.key).map(|w| w.progress.clone());
            g.streams.insert(spec.key.clone(), tx.clone());
            g.staging.insert(spec.key.clone(), staging.clone());
        }

        let stager = Stager {
            inner: Arc::downgrade(&self.inner),
            partial: self.partial.clone(),
        };
        self.stagers.spawn(async move {
            let _staged = staging.drop_guard();
            match stager.open_sink(&spec, Resume::Staged).await {
                Ok(sink) => stage_pull(stager, spec, sink, rx).await,
                Err(e) => {
                    stager
                        .deliver(
                            &spec.key,
                            Err(TransferFailure::Transient(format!(
                                "could not stage NAR: {e}"
                            ))),
                        )
                        .await;
                }
            }
        });
        tx
    }

    pub fn fail(&self, job_id: &str, store_path: &str, failure: TransferFailure) {
        let key = (job_id.to_owned(), store_path.to_owned());
        let reason = match &failure {
            TransferFailure::Unavailable(r) | TransferFailure::Transient(r) => r.clone(),
        };
        let mut g = self.inner.lock();
        g.streams.remove(&key);
        g.staging.remove(&key);
        match g.waiters.remove(&key) {
            Some(waiter) => {
                if waiter.tx.send(Err(failure)).is_err() {
                    debug!(%job_id, %store_path, "NAR failure waiter went away before delivery");
                }
            }
            None => {
                warn!(%job_id, %store_path, %reason, "NarUnavailable/NarAbort with no waiter - discarding");
            }
        }
    }

    pub fn forget_job(&self, job_id: &str) {
        let mut g = self.inner.lock();
        g.streams.retain(|(j, _), _| j != job_id);
        g.waiters.retain(|(j, _), _| j != job_id);
        g.staging.retain(|(j, _), _| j != job_id);
        g.batch_reply_senders.remove(job_id);
    }

    pub fn try_register_batch_waiter(&self, job_id: &str) -> Option<PendingNarBatch> {
        let mut g = self.inner.lock();
        if g.batch_reply_senders
            .get(job_id)
            .is_some_and(|tx| !tx.is_closed())
        {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        g.batch_reply_senders.insert(job_id.to_owned(), tx);
        Some(rx)
    }

    pub async fn interrupt(&self, job_id: &str, store_path: &str) {
        let key = (job_id.to_owned(), store_path.to_owned());
        let staging = {
            let mut g = self.inner.lock();
            g.streams.remove(&key);
            g.waiters.remove(&key);
            g.staging.remove(&key)
        };
        if let Some(staging) = staging {
            staging.cancelled().await;
        }
    }

    pub async fn absorb(&self, msg: ServerMessage) -> Option<ServerMessage> {
        match msg {
            ServerMessage::NarPush {
                job_id,
                store_path,
                data,
                offset,
                is_final,
            } => {
                debug!(%job_id, %store_path, offset, is_final, bytes = data.len(), "received NAR chunk");
                let chunk = NarChunk {
                    data,
                    offset,
                    is_final,
                };
                self.accept_chunk(&job_id, &store_path, chunk).await;
                None
            }
            ServerMessage::NarStreamHeader {
                job_id,
                store_path,
                total_bytes,
                stream_token,
            } => {
                self.note_header(&job_id, &store_path, total_bytes, &stream_token);
                None
            }
            ServerMessage::NarUnavailable {
                job_id,
                store_path,
                reason,
            } => {
                warn!(%job_id, %store_path, %reason, "the cache cannot serve this NAR");
                self.fail(&job_id, &store_path, TransferFailure::Unavailable(reason));
                None
            }
            ServerMessage::NarAbort {
                job_id,
                store_path,
                reason,
            } => {
                warn!(%job_id, %store_path, %reason, "server aborted a NAR transfer");
                self.fail(&job_id, &store_path, TransferFailure::Transient(reason));
                None
            }
            ServerMessage::NarBatch { job_id, nars } => {
                self.nar_part_sent_tx.send_replace(());
                let waiter = self.inner.lock().batch_reply_senders.remove(&job_id);
                if waiter.is_none_or(|tx| tx.send(nars).is_err()) {
                    debug!(%job_id, "NarBatch with no waiter - discarding");
                }
                None
            }
            other => Some(other),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::disallowed_methods,
        reason = "tests stand in for their peers by hand"
    )]

    use super::*;
    use std::time::Duration;
    use tempfile::TempDir;

    const BACKGROUND_DISK_WORK_TIMEOUT: Duration = Duration::from_secs(60);

    fn chunk(offset: u64, data: &[u8], is_final: bool) -> NarChunk {
        NarChunk {
            data: Bytes::copy_from_slice(data),
            offset,
            is_final,
        }
    }

    async fn final_chunk(r: &NarReceiver, job: &str, path: &str, data: &[u8]) {
        r.accept_chunk(job, path, chunk(0, data, true)).await;
    }

    fn bytes(payload: NarPayload) -> Vec<u8> {
        match payload {
            NarPayload::Bytes(b) => Arc::unwrap_or_clone(b),
            NarPayload::File(p) => panic!("memory mode yields bytes, got {}", p.path().display()),
        }
    }

    async fn settle(r: &NarReceiver) {
        r.stagers.close();
        r.stagers.wait().await;
    }

    async fn file_bytes(payload: NarPayload) -> Vec<u8> {
        match payload {
            NarPayload::File(p) => tokio::fs::read(p.path()).await.unwrap(),
            NarPayload::Bytes(_) => panic!("disk mode yields a file"),
        }
    }

    async fn eventually(mut done: impl AsyncFnMut() -> bool, what: &str) {
        tokio::time::timeout(BACKGROUND_DISK_WORK_TIMEOUT, async {
            while !done().await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect(what);
    }

    #[tokio::test]
    async fn a_staged_file_is_removed_with_its_last_clone() {
        let dir = TempDir::new().unwrap();
        let staged = dir.path().join("nar");
        tokio::fs::write(&staged, b"compressed nar").await.unwrap();
        let payload = NarPayload::from(staged.clone());
        let of_another_job = payload.clone();

        drop(payload);
        assert_eq!(
            of_another_job.into_bytes().await.unwrap(),
            b"compressed nar"
        );
        eventually(async || !staged.exists(), "the last clone removes the file").await;
    }

    #[tokio::test]
    async fn a_download_is_staged_like_a_pushed_nar() {
        let dir = TempDir::new().unwrap();
        let receiver = NarReceiver::with_partial_store(PartialStore::new(dir.path()).unwrap());
        let path = format!("/nix/store/{}-hello", "a".repeat(32));

        let mut sink = receiver.stage_download("job", &path).await.unwrap();
        sink.append(b"compressed ").await.unwrap();
        sink.append(b"nar").await.unwrap();
        assert_eq!(sink.len(), 14);
        assert_eq!(
            file_bytes(sink.finish().await.unwrap()).await,
            b"compressed nar"
        );

        let mut failed = receiver.stage_download("job", &path).await.unwrap();
        failed.append(b"half").await.unwrap();
        drop(failed);
        eventually(
            async || receiver.resumable("job", &path).await == (0, None),
            "an unfinished download leaves no partial",
        )
        .await;

        let mut memory = NarReceiver::new()
            .stage_download("job", &path)
            .await
            .unwrap();
        memory.append(b"nar").await.unwrap();
        let payload = memory.finish().await.unwrap();
        assert_eq!(payload.into_bytes().await.unwrap(), b"nar");
    }

    #[tokio::test]
    async fn a_download_cancelled_while_it_opens_or_finishes_leaves_no_file() {
        let dir = TempDir::new().unwrap();
        let receiver = NarReceiver::with_partial_store(PartialStore::new(dir.path()).unwrap());
        let path = format!("/nix/store/{}-hello", "a".repeat(32));
        let left_files = || std::fs::read_dir(dir.path()).unwrap().count();

        for polls in 1..=8 {
            let mut opening = Box::pin(receiver.stage_download("job", &path));
            for _ in 0..polls {
                if futures::poll!(&mut opening).is_ready() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            drop(opening);
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(left_files(), 0, "opening was polled {polls} times");

            let mut sink = receiver.stage_download("job", &path).await.unwrap();
            sink.append(b"nar").await.unwrap();
            let mut finishing = Box::pin(sink.finish());
            for _ in 0..polls {
                if futures::poll!(&mut finishing).is_ready() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            drop(finishing);
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(left_files(), 0, "finishing was polled {polls} times");
        }
    }

    #[tokio::test]
    async fn a_payload_measures_its_transferred_bytes() {
        let dir = TempDir::new().unwrap();
        let staged = dir.path().join("nar");
        tokio::fs::write(&staged, b"compressed nar").await.unwrap();

        assert_eq!(NarPayload::from(staged).byte_len().await, 14);
        assert_eq!(NarPayload::from(vec![0; 3]).byte_len().await, 3);
    }

    #[tokio::test]
    async fn multi_chunk_assembled_in_order() {
        let r = NarReceiver::new();
        let r2 = r.clone();
        let task = tokio::spawn(async move { r2.wait_for("j", "/nix/store/x").await });
        tokio::task::yield_now().await;
        r.accept_chunk("j", "/nix/store/x", chunk(0, b"abc", false))
            .await;
        r.accept_chunk("j", "/nix/store/x", chunk(3, b"def", false))
            .await;
        r.accept_chunk("j", "/nix/store/x", chunk(6, b"ghi", true))
            .await;
        assert_eq!(bytes(task.await.unwrap().unwrap()), b"abcdefghi");
    }

    #[tokio::test(start_paused = true)]
    async fn a_transfer_that_keeps_progressing_outlives_the_transfer_timeout() {
        let r = NarReceiver::new();
        let r2 = r.clone();
        let task = tokio::spawn(async move { r2.wait_for("j", "/nix/store/big").await });
        tokio::task::yield_now().await;

        for i in 0..3u64 {
            r.accept_chunk("j", "/nix/store/big", chunk(i, b"x", false))
                .await;
            tokio::time::advance(TRANSFER_TIMEOUT / 2).await;
        }
        final_chunk_at(&r, "j", "/nix/store/big", 3, b"y").await;

        assert_eq!(bytes(task.await.unwrap().unwrap()), b"xxxy");
    }

    #[tokio::test(start_paused = true)]
    async fn a_transfer_without_progress_times_out() {
        let r = NarReceiver::new();
        let r2 = r.clone();
        let task = tokio::spawn(async move { r2.wait_for("j", "/nix/store/stuck").await });
        tokio::task::yield_now().await;
        r.accept_chunk("j", "/nix/store/stuck", chunk(0, b"x", false))
            .await;

        tokio::time::advance(TRANSFER_TIMEOUT + Duration::from_secs(1)).await;

        let err = task.await.unwrap().expect_err("stalled transfer fails");
        assert!(err.to_string().contains("no progress"), "{err}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_queued_request_waits_while_the_server_sends_other_nars() {
        let r = NarReceiver::new();
        let (waiting, busy) = (r.clone(), r.clone());
        let queued = tokio::spawn(async move { waiting.wait_for("j", "/nix/store/queued").await });
        let _busy = tokio::spawn(async move { busy.wait_for("j", "/nix/store/busy").await });
        tokio::task::yield_now().await;

        for offset in 0..4 {
            tokio::time::sleep(TRANSFER_TIMEOUT / 2).await;
            r.accept_chunk("j", "/nix/store/busy", chunk(offset, b"x", false))
                .await;
        }
        assert!(!queued.is_finished());

        final_chunk(&r, "j", "/nix/store/queued", b"nar").await;
        assert_eq!(bytes(queued.await.unwrap().unwrap()), b"nar");
    }

    #[tokio::test]
    async fn a_worker_opens_a_limited_number_of_requests() {
        let r = NarReceiver::new();
        let mut open = Vec::new();
        for _ in 0..MAX_OPEN_REQUESTS {
            open.push(r.acquire_permit().await.unwrap());
        }
        assert_eq!(r.request_slots.available_permits(), 0);
        open.pop();
        drop(r.acquire_permit().await.unwrap());
    }

    async fn final_chunk_at(r: &NarReceiver, job: &str, path: &str, offset: u64, data: &[u8]) {
        r.accept_chunk(job, path, chunk(offset, data, true)).await;
    }

    #[tokio::test]
    async fn a_chunk_at_the_wrong_offset_fails_the_transfer_in_memory() {
        let r = NarReceiver::new();
        let pending = r.register("j", "/nix/store/x");
        r.accept_chunk("j", "/nix/store/x", chunk(0, b"abc", false))
            .await;
        final_chunk_at(&r, "j", "/nix/store/x", 6, b"ghi").await;

        let error = tokio::time::timeout(BACKGROUND_DISK_WORK_TIMEOUT, r.await_pending(pending))
            .await
            .expect("the transfer ends")
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("offset 6 does not match length 3"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn disk_mode_delivers_the_staged_file() {
        let dir = TempDir::new().unwrap();
        let store = PartialStore::new(dir.path()).unwrap();
        let store_for_key = store.clone();
        let r = NarReceiver::with_partial_store(store);
        let path = format!("/nix/store/{}-x", "a".repeat(32));
        let r2 = r.clone();
        let p = path.clone();
        let task = tokio::spawn(async move { r2.wait_for("j", &p).await });
        tokio::task::yield_now().await;
        r.note_header("j", &path, 6, "len-6");
        r.accept_chunk("j", &path, chunk(0, b"abc", false)).await;
        r.accept_chunk("j", &path, chunk(3, b"def", true)).await;

        let payload = task.await.unwrap().unwrap();
        let NarPayload::File(delivered) = &payload else {
            panic!("disk mode yields a file");
        };
        assert_ne!(
            delivered.path(),
            store_for_key.path(&format!("j/{}", "a".repeat(32)))
        );
        assert_eq!(r.resumable("j", &path).await.0, 0);
        assert_eq!(file_bytes(payload).await, b"abcdef");
    }

    #[tokio::test]
    async fn a_pending_nar_reports_the_bytes_staged_so_far() {
        let r = NarReceiver::new();
        let pending = r.register("j", "/nix/store/x");
        let received = pending.received();
        let staged = |want: u64| {
            let mut received = received.clone();
            async move {
                tokio::time::timeout(
                    BACKGROUND_DISK_WORK_TIMEOUT,
                    received.wait_for(|n| *n == want),
                )
                .await
                .expect("staged bytes reported")
                .map(|_| ())
            }
        };

        r.accept_chunk("j", "/nix/store/x", chunk(0, b"abc", false))
            .await;
        staged(3).await.unwrap();
        r.accept_chunk("j", "/nix/store/x", chunk(0, b"ab", false))
            .await;
        staged(2).await.unwrap();
        r.accept_chunk("j", "/nix/store/x", chunk(2, b"cd", true))
            .await;

        assert_eq!(bytes(r.await_pending(pending).await.unwrap()), b"abcd");
        assert_eq!(*received.borrow(), 4);
    }

    #[tokio::test]
    async fn final_with_no_waiter_is_discarded() {
        let r = NarReceiver::new();
        final_chunk(&r, "j", "/nix/store/x", b"orphan").await;
        assert!(r.inner.lock().streams.is_empty(), "no waiter, no stream");
        let r2 = r.clone();
        let task = tokio::spawn(async move { r2.wait_for("j", "/nix/store/x").await });
        tokio::task::yield_now().await;
        final_chunk(&r, "j", "/nix/store/x", b"second").await;
        assert_eq!(bytes(task.await.unwrap().unwrap()), b"second");
    }

    #[tokio::test]
    async fn forget_job_cancels_waiters() {
        let r = NarReceiver::new();
        let r2 = r.clone();
        let task = tokio::spawn(async move { r2.wait_for("doomed", "/nix/store/x").await });
        tokio::task::yield_now().await;
        r.forget_job("doomed");
        assert!(
            task.await.unwrap().is_err(),
            "waiter should have been cancelled"
        );
    }

    #[tokio::test]
    async fn an_interrupted_pull_keeps_its_staged_bytes() {
        let dir = TempDir::new().unwrap();
        let r = NarReceiver::with_partial_store(PartialStore::new(dir.path()).unwrap());
        let path = format!("/nix/store/{}-pkg", "c".repeat(32));
        let pending = r.register("j", &path);

        r.note_header("j", &path, 20, "t");
        r.absorb(ServerMessage::NarPush {
            job_id: "j".into(),
            store_path: path.clone(),
            data: Bytes::from_static(&[1; 10]),
            offset: 0,
            is_final: false,
        })
        .await;
        r.interrupt("j", &path).await;

        assert_eq!(r.resumable("j", &path).await, (10, Some("t".into())));
        assert!(
            r.await_pending(pending).await.is_err(),
            "the interrupted waiter is released"
        );
    }

    #[tokio::test]
    async fn fail_resolves_waiter_with_reason() {
        let r = NarReceiver::new();
        let r2 = r.clone();
        let task = tokio::spawn(async move { r2.wait_for("j", "/nix/store/x").await });
        tokio::task::yield_now().await;
        r.fail(
            "j",
            "/nix/store/x",
            TransferFailure::Transient("not in nar_storage".into()),
        );
        let err = task.await.unwrap().unwrap_err().to_string();
        assert!(err.contains("not in nar_storage"), "got: {err}");
    }

    #[tokio::test]
    async fn an_unavailable_nar_is_typed_apart_from_an_aborted_transfer() {
        let r = NarReceiver::new();
        let gone = r.register("j", "/nix/store/gone");
        let dropped = r.register("j", "/nix/store/dropped");

        r.fail(
            "j",
            "/nix/store/gone",
            TransferFailure::Unavailable("NAR not found in cache".into()),
        );
        r.fail(
            "j",
            "/nix/store/dropped",
            TransferFailure::Transient("NarAbort".into()),
        );

        let gone = r.await_pending(gone).await.unwrap_err();
        assert_eq!(
            gone.downcast_ref::<NarUnavailable>().map(|u| &u.store_path),
            Some(&"/nix/store/gone".to_owned()),
        );
        assert!(
            r.await_pending(dropped)
                .await
                .unwrap_err()
                .downcast_ref::<NarUnavailable>()
                .is_none(),
            "an abort stays a transport failure"
        );
    }

    #[tokio::test]
    async fn register_synchronously_installs_waiter_before_response() {
        let r = NarReceiver::new();
        let p1 = r.register("job", "/nix/store/a");
        let p2 = r.register("job", "/nix/store/b");

        r.fail(
            "job",
            "/nix/store/a",
            TransferFailure::Transient("missing".into()),
        );
        final_chunk(&r, "job", "/nix/store/b", b"hello").await;

        let r1 = r.await_pending(p1).await;
        assert!(r1.unwrap_err().to_string().contains("missing"));
        assert_eq!(bytes(r.await_pending(p2).await.unwrap()), b"hello");
    }

    #[tokio::test]
    async fn partial_store_resumes_across_reconnect() {
        let dir = TempDir::new().unwrap();
        let store = PartialStore::new(dir.path()).unwrap();
        let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let path = format!("/nix/store/{hash}-pkg");

        let r1 = NarReceiver::with_partial_store(store.clone());
        r1.note_header("j", &path, 9, "len-9");
        r1.accept_chunk("j", &path, chunk(0, b"abc", false)).await;
        r1.accept_chunk("j", &path, chunk(3, b"def", false)).await;
        r1.fail("j", &path, TransferFailure::Transient("NarAbort".into()));
        settle(&r1).await;

        let (staged, token) = r1.resumable("j", &path).await;
        assert_eq!(staged, 6);
        assert_eq!(token.as_deref(), Some("len-9"));

        let r2 = NarReceiver::with_partial_store(store);
        let r2c = r2.clone();
        let pathc = path.clone();
        let task = tokio::spawn(async move { r2c.wait_for("j", &pathc).await });
        tokio::task::yield_now().await;
        r2.note_header("j", &path, 9, "len-9");
        r2.accept_chunk("j", &path, chunk(6, b"ghi", true)).await;
        assert_eq!(file_bytes(task.await.unwrap().unwrap()).await, b"abcdefghi");
    }

    #[tokio::test]
    async fn concurrent_jobs_same_path_do_not_collide() {
        let dir = TempDir::new().unwrap();
        let store = PartialStore::new(dir.path()).unwrap();
        let hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let path = format!("/nix/store/{hash}-pkg");

        let r = NarReceiver::with_partial_store(store);
        r.note_header("j1", &path, 6, "t1");
        r.note_header("j2", &path, 6, "t2");
        let p1 = r.register("j1", &path);
        let p2 = r.register("j2", &path);

        r.accept_chunk("j1", &path, chunk(0, b"aaa", false)).await;
        r.accept_chunk("j2", &path, chunk(0, b"bbb", false)).await;
        r.accept_chunk("j1", &path, chunk(3, b"AAA", true)).await;
        r.accept_chunk("j2", &path, chunk(3, b"BBB", true)).await;

        assert_eq!(
            file_bytes(r.await_pending(p1).await.unwrap()).await,
            b"aaaAAA"
        );
        assert_eq!(
            file_bytes(r.await_pending(p2).await.unwrap()).await,
            b"bbbBBB"
        );
    }

    #[tokio::test]
    async fn a_restart_from_zero_drops_the_resumed_prefix() {
        let dir = TempDir::new().unwrap();
        let store = PartialStore::new(dir.path()).unwrap();
        let hash = "cccccccccccccccccccccccccccccccc";
        let path = format!("/nix/store/{hash}-pkg");
        store
            .append(&format!("j/{hash}"), "len-4", 0, b"stale!")
            .await
            .unwrap();

        let r = NarReceiver::with_partial_store(store);
        let pending = r.register("j", &path);
        r.note_header("j", &path, 4, "len-4");
        r.accept_chunk("j", &path, chunk(0, b"abcd", false)).await;
        r.accept_chunk("j", &path, chunk(4, b"", true)).await;

        assert_eq!(
            file_bytes(r.await_pending(pending).await.unwrap()).await,
            b"abcd"
        );
    }

    #[tokio::test]
    async fn dropping_the_receiver_ends_every_stager() {
        let dir = TempDir::new().unwrap();
        let store = PartialStore::new(dir.path()).unwrap();
        let hash = "dddddddddddddddddddddddddddddddd";
        let path = format!("/nix/store/{hash}-pkg");

        let r = NarReceiver::with_partial_store(store.clone());
        let stagers = r.stagers.clone();
        let _pending = r.register("j", &path);
        r.note_header("j", &path, 9, "len-9");
        r.accept_chunk("j", &path, chunk(0, b"abc", false)).await;

        drop(r);
        stagers.close();
        tokio::time::timeout(BACKGROUND_DISK_WORK_TIMEOUT, stagers.wait())
            .await
            .expect("a stager must end when the last receiver is dropped");

        assert_eq!(store.staged_len(&format!("j/{hash}")).await, 3);
    }

    #[tokio::test]
    async fn a_chunk_nothing_requested_is_not_staged() {
        let dir = TempDir::new().unwrap();
        let store = PartialStore::new(dir.path()).unwrap();
        let hash = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let path = format!("/nix/store/{hash}-pkg");

        let r = NarReceiver::with_partial_store(store.clone());
        r.accept_chunk("gone", &path, chunk(0, b"abc", false)).await;

        assert!(r.inner.lock().streams.is_empty());
        assert_eq!(store.staged_len(&format!("gone/{hash}")).await, 0);
    }

    #[tokio::test]
    async fn absorb_feeds_a_pull_stream_into_its_waiter() {
        let r = NarReceiver::new();
        let pending = r.register("j", "/nix/store/p");
        let header = ServerMessage::NarStreamHeader {
            job_id: "j".into(),
            store_path: "/nix/store/p".into(),
            total_bytes: 3,
            stream_token: "t".into(),
        };
        assert!(r.absorb(header).await.is_none());

        for (offset, data, is_final) in [(0, &b"abc"[..], false), (3, &b""[..], true)] {
            let push = ServerMessage::NarPush {
                job_id: "j".into(),
                store_path: "/nix/store/p".into(),
                data: Bytes::copy_from_slice(data),
                offset,
                is_final,
            };
            assert!(r.absorb(push).await.is_none());
        }

        assert_eq!(bytes(r.await_pending(pending).await.unwrap()), b"abc");
    }

    #[tokio::test]
    async fn absorb_types_an_unavailable_nar_and_an_abort_apart() {
        let r = NarReceiver::new();
        let gone = r.register("j", "/nix/store/gone");
        let dropped = r.register("j", "/nix/store/dropped");
        let unavailable = ServerMessage::NarUnavailable {
            job_id: "j".into(),
            store_path: "/nix/store/gone".into(),
            reason: "missing".into(),
        };
        let abort = ServerMessage::NarAbort {
            job_id: "j".into(),
            store_path: "/nix/store/dropped".into(),
            reason: "reset".into(),
        };
        assert!(r.absorb(unavailable).await.is_none());
        assert!(r.absorb(abort).await.is_none());

        let gone = r.await_pending(gone).await.unwrap_err();
        assert!(gone.downcast_ref::<NarUnavailable>().is_some());
        let dropped = r.await_pending(dropped).await.unwrap_err();
        assert!(dropped.downcast_ref::<NarUnavailable>().is_none());
    }

    #[tokio::test]
    async fn one_nar_batch_per_job_is_in_flight_and_its_reply_reaches_it() {
        let r = NarReceiver::new();
        let pending = r.try_register_batch_waiter("j").unwrap();
        assert!(r.try_register_batch_waiter("j").is_none());
        assert!(r.try_register_batch_waiter("other").is_some());

        let nar = CompressedNar {
            store_path: "/nix/store/p".into(),
            data: Bytes::from_static(b"zst"),
        };
        let reply = ServerMessage::NarBatch {
            job_id: "j".into(),
            nars: vec![nar.clone()],
        };
        assert!(r.absorb(reply).await.is_none());
        assert_eq!(pending.await.unwrap(), vec![nar]);

        drop(r.try_register_batch_waiter("j").unwrap());
        let abandoned = r.try_register_batch_waiter("j").unwrap();
        r.forget_job("j");
        assert!(abandoned.await.is_err());
    }

    #[tokio::test]
    async fn absorb_hands_back_what_is_not_a_nar_transfer() {
        let r = NarReceiver::new();
        let back = r.absorb(ServerMessage::Draining).await;
        assert!(matches!(back, Some(ServerMessage::Draining)));
    }
}
