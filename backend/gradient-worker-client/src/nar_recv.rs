/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_util::sync::Mutex;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

use anyhow::Result;
use bytes::Bytes;
use gradient_storage::{PartialStore, PartialWriter};
use gradient_wire::messages::{CompressedNar, ServerMessage, TRANSFER_TIMEOUT};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio_util::task::TaskTracker;
use tracing::{debug, warn};

use crate::download_reader::DownloadStateSender;
use crate::shared_download::LowPriorityDownload;

const STAGE_QUEUE_DEPTH: usize = 8;
pub const MAX_OPEN_REQUESTS: usize = 32;
pub const MAX_OPEN_SMALL_NAR_REQUESTS: usize = 8;

static NEXT_TRANSFER_NUMBER: AtomicU64 = AtomicU64::new(0);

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
pub struct DownloadSink {
    sink: Option<Sink>,
    state: Option<DownloadStateSender>,
    low_priority: Option<LowPriorityDownload>,
}

impl From<Sink> for DownloadSink {
    fn from(sink: Sink) -> Self {
        Self {
            sink: Some(sink),
            state: None,
            low_priority: None,
        }
    }
}

impl DownloadSink {
    pub fn memory() -> Self {
        Sink::Memory(Vec::new()).into()
    }

    pub fn set_low_priority(&mut self, low_priority: LowPriorityDownload) {
        self.low_priority = Some(low_priority);
    }

    pub async fn announce_file_and_byte_counts(
        &mut self,
        sender: DownloadStateSender,
    ) -> Result<()> {
        if let Some(Sink::Disk { store, key, .. }) = &self.sink {
            sender.send_opened_file(store.open_read(key).await?.into_std().await);
            self.state = Some(sender);
        }
        Ok(())
    }

    pub fn len(&self) -> u64 {
        self.sink.as_ref().map_or(0, Sink::len)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub async fn append(&mut self, data: &[u8]) -> Result<()> {
        if let Some(low_priority) = &mut self.low_priority {
            low_priority.wait_for_no_download().await;
        }
        let offset = self.len();
        if let Some(sink) = &mut self.sink {
            sink.append(offset, data).await?;
        }
        if let Some(state) = &self.state {
            state.send_stored_bytes(self.len());
        }
        Ok(())
    }

    pub async fn finish(mut self) -> Result<NarPayload> {
        match self.sink.take() {
            Some(sink) => {
                tokio::runtime::Handle::current()
                    .spawn(sink.finish())
                    .await?
            }
            None => Ok(Vec::new().into()),
        }
    }

    pub async fn remove_partial_file(mut self) {
        if let Some(sink) = self.sink.take() {
            sink.discard().await;
        }
    }
}

impl Drop for DownloadSink {
    fn drop(&mut self) {
        if let Some(sink) = self.sink.take()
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

type Waiter = oneshot::Sender<Result<NarPayload, TransferFailure>>;

struct RequestedNar {
    number: u64,
    session: u64,
    request_sent: bool,
    last_chunk_sent: bool,
    waiter: Option<Waiter>,
    stream: Option<mpsc::Sender<NarChunk>>,
    staging: TaskTracker,
    progress: watch::Sender<u64>,
}

#[derive(Default)]
struct Inner {
    sending_transfers: HashMap<Key, RequestedNar>,
    batch_reply_senders: HashMap<(String, u64), oneshot::Sender<Vec<CompressedNar>>>,
}

impl Inner {
    fn detach_requester(&mut self, key: &Key, number: u64) -> Option<Waiter> {
        let transfer = self
            .sending_transfers
            .get_mut(key)
            .filter(|transfer| transfer.number == number)?;
        transfer.stream = None;
        let waiter = transfer.waiter.take();
        if transfer.last_chunk_sent || !transfer.request_sent {
            self.sending_transfers.remove(key);
        }
        waiter
    }
}

pub struct PendingNarBatch {
    inner: Arc<Mutex<Inner>>,
    key: (String, u64),
    reply: oneshot::Receiver<Vec<CompressedNar>>,
    nar_part_sent: watch::Receiver<()>,
}

impl PendingNarBatch {
    pub fn request_id(&self) -> u64 {
        self.key.1
    }

    pub async fn wait_for_reply(mut self) -> Vec<CompressedNar> {
        loop {
            tokio::select! {
                biased;
                reply = &mut self.reply => return reply.unwrap_or_default(),
                Ok(()) = self.nar_part_sent.changed() => {}
                () = tokio::time::sleep(TRANSFER_TIMEOUT) => return Vec::new(),
            }
        }
    }
}

impl Drop for PendingNarBatch {
    fn drop(&mut self) {
        self.reply.close();
        let mut inner = self.inner.lock();
        if inner
            .batch_reply_senders
            .get(&self.key)
            .is_some_and(oneshot::Sender::is_closed)
        {
            inner.batch_reply_senders.remove(&self.key);
        }
    }
}

pub struct NarBatchGuard(Arc<AtomicUsize>);

impl Drop for NarBatchGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct NarReceiver {
    inner: Arc<Mutex<Inner>>,
    partial: Option<PartialStore>,
    stagers: TaskTracker,
    downloads: crate::shared_download::SharedDownloads,
    request_slots: Arc<Semaphore>,
    open_batch_requests: Arc<AtomicUsize>,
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
            open_batch_requests: Arc::default(),
            nar_part_sent_tx: watch::Sender::new(()),
        }
    }
}

pub struct PendingNar {
    stager: Stager,
    key: Key,
    number: u64,
    disk_key: Option<String>,
    staging: TaskTracker,
    rx: oneshot::Receiver<Result<NarPayload, TransferFailure>>,
    progress: watch::Receiver<u64>,
}

impl PendingNar {
    pub fn store_path(&self) -> &str {
        &self.key.1
    }

    pub fn received(&self) -> watch::Receiver<u64> {
        self.progress.clone()
    }

    pub fn mark_request_sent(&self) {
        if let Some(inner) = self.stager.inner.upgrade()
            && let Some(transfer) = inner.lock().sending_transfers.get_mut(&self.key)
        {
            transfer.request_sent = true;
        }
    }

    pub async fn resumable(&self) -> (u64, Option<String>) {
        match (&self.stager.partial, &self.disk_key) {
            (Some(store), Some(key)) => (store.staged_len(key).await, store.token(key).await),
            _ => (0, None),
        }
    }

    pub async fn interrupt(&self) {
        drop(self.stager.detach_requester(&self.key, self.number));
        self.staging.wait().await;
    }
}

impl Drop for PendingNar {
    fn drop(&mut self) {
        drop(self.stager.detach_requester(&self.key, self.number));
        if let (Some(store), Some(disk_key)) = (self.stager.partial.clone(), self.disk_key.take())
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let staging = self.staging.clone();
            runtime.spawn(async move {
                staging.wait().await;
                if let Err(e) = store.discard(&disk_key).await {
                    warn!(%disk_key, error = %e, "could not discard a failed NAR partial");
                }
            });
        }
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

fn partial_key(job_id: &str, store_path: &str, number: u64) -> Option<String> {
    store_hash(store_path).map(|hash| format!("{job_id}/{hash}.{number}"))
}

#[derive(Clone, Copy)]
enum Resume {
    Staged,
    Fresh,
}

struct StreamSpec {
    key: Key,
    number: u64,
    disk_key: Option<String>,
    token: String,
    expected: Option<u64>,
    progress: watch::Sender<u64>,
}

/// The link back is weak on purpose. A full clone would keep its own sender alive, and a lost
/// connection would leak the task and its open `.partial`.
struct Stager {
    inner: Weak<Mutex<Inner>>,
    partial: Option<PartialStore>,
}

impl Stager {
    fn detach_requester(&self, key: &Key, number: u64) -> Option<Waiter> {
        let inner = self.inner.upgrade()?;
        inner.lock().detach_requester(key, number)
    }

    async fn deliver(&self, spec: &StreamSpec, result: Result<NarPayload, TransferFailure>) {
        let waiter = self.detach_requester(&spec.key, spec.number);
        if waiter.is_none_or(|waiter| waiter.send(result).is_err()) {
            debug!(job_id = %spec.key.0, store_path = %spec.key.1, "NAR waiter went away before delivery");
        }
    }

    async fn abandon(&self, spec: &StreamSpec, reason: String) {
        if let (Some(store), Some(disk_key)) = (self.partial.as_ref(), spec.disk_key.as_deref())
            && let Err(e) = store.discard(disk_key).await
        {
            warn!(job_id = %spec.key.0, store_path = %spec.key.1, error = %e, "could not discard a failed NAR partial");
        }
        self.deliver(spec, Err(TransferFailure::Transient(reason)))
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
            spec.progress.send_replace(sink.len());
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
            Ok(payload) => stager.deliver(&spec, Ok(payload)).await,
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

    fn new_stager(&self) -> Stager {
        Stager {
            inner: Arc::downgrade(&self.inner),
            partial: self.partial.clone(),
        }
    }

    pub fn free_disk_bytes(&self) -> Option<u64> {
        gradient_storage::disk_space_of_dir(self.partial.as_ref()?.root())
            .ok()
            .map(|space| space.free_bytes)
    }

    pub async fn acquire_permit(&self) -> Result<OwnedSemaphorePermit> {
        Ok(self.request_slots.clone().acquire_owned().await?)
    }

    pub fn shared_downloads(&self) -> &crate::shared_download::SharedDownloads {
        &self.downloads
    }

    pub async fn stage_download(&self, job_id: &str, store_path: &str) -> Result<DownloadSink> {
        let number = NEXT_TRANSFER_NUMBER.fetch_add(1, Ordering::Relaxed);
        let key = partial_key(job_id, store_path, number);
        let (Some(store), Some(key)) = (self.partial.as_ref(), key) else {
            return Ok(DownloadSink::memory());
        };
        let store = store.clone();
        let opening = async move {
            let writer = store.open_writer(&key, "", 0, 0).await?;
            Ok(Sink::Disk {
                writer: Box::new(writer),
                store,
                key,
            }
            .into())
        };
        self.stagers.spawn(opening).await?
    }

    pub fn begin_download(&self, job_id: &str, store_path: &str) -> PendingNar {
        let number = NEXT_TRANSFER_NUMBER.fetch_add(1, Ordering::Relaxed);
        let staging = TaskTracker::new();
        staging.close();
        PendingNar {
            stager: self.new_stager(),
            key: (job_id.to_owned(), store_path.to_owned()),
            number,
            disk_key: partial_key(job_id, store_path, number),
            staging,
            rx: oneshot::channel().1,
            progress: watch::channel(0).1,
        }
    }

    pub async fn register(&self, pending: &mut PendingNar, session: u64) {
        loop {
            let (number, mut progress) = {
                let mut g = self.inner.lock();
                g.sending_transfers
                    .retain(|_, transfer| transfer.session == session || transfer.waiter.is_some());
                match g.sending_transfers.get(&pending.key) {
                    Some(earlier) if earlier.session == session => {
                        (earlier.number, earlier.progress.subscribe())
                    }
                    _ => {
                        let (waiter, rx) = oneshot::channel();
                        let (progress, progress_rx) = watch::channel(0);
                        let requested = RequestedNar {
                            number: pending.number,
                            session,
                            request_sent: false,
                            last_chunk_sent: false,
                            waiter: Some(waiter),
                            stream: None,
                            staging: pending.staging.clone(),
                            progress,
                        };
                        g.sending_transfers.insert(pending.key.clone(), requested);
                        pending.rx = rx;
                        pending.progress = progress_rx;
                        return;
                    }
                }
            };
            let next_part = tokio::time::timeout(TRANSFER_TIMEOUT, progress.changed());
            if next_part.await.is_err() {
                let mut g = self.inner.lock();
                g.sending_transfers
                    .retain(|_, transfer| transfer.number != number);
            }
        }
    }

    pub async fn await_pending(&self, pending: &mut PendingNar) -> Result<NarPayload> {
        let outcome = tokio::select! {
            delivered = &mut pending.rx => Ok(delivered),
            () = stalled(pending.progress.clone(), self.nar_part_sent_tx.subscribe()) => Err(()),
        };
        let (job_id, store_path) = pending.key.clone();
        match outcome {
            Ok(Ok(Ok(payload))) => {
                pending.disk_key = None;
                Ok(payload)
            }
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
                self.inner
                    .lock()
                    .sending_transfers
                    .retain(|_, transfer| transfer.number != pending.number);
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

    pub fn note_header(&self, job_id: &str, store_path: &str, total_bytes: u64, token: &str) {
        let key = (job_id.to_owned(), store_path.to_owned());
        if let Some(transfer) = self.inner.lock().sending_transfers.get_mut(&key)
            && transfer.waiter.is_some()
        {
            self.open_stream(key, transfer, token, Some(total_bytes));
        }
    }

    async fn accept_chunk(&self, job_id: &str, store_path: &str, chunk: NarChunk) {
        self.nar_part_sent_tx.send_replace(());
        let key = (job_id.to_owned(), store_path.to_owned());
        let tx = {
            let mut g = self.inner.lock();
            let Some(transfer) = g.sending_transfers.get_mut(&key) else {
                warn!(%job_id, %store_path, "NarPush for a path nothing requested - discarding");
                return;
            };
            transfer.last_chunk_sent |= chunk.is_final;
            if transfer.waiter.is_none() {
                transfer.progress.send_modify(|_| {});
                let number = transfer.number;
                g.detach_requester(&key, number);
                return;
            }
            match &transfer.stream {
                Some(tx) => tx.clone(),
                None => self.open_stream(key, transfer, "", None),
            }
        };

        if tx.send(chunk).await.is_err() {
            debug!(%job_id, %store_path, "NAR chunk for a finished stream - discarding");
        }
    }

    fn open_stream(
        &self,
        key: Key,
        transfer: &mut RequestedNar,
        token: &str,
        expected: Option<u64>,
    ) -> mpsc::Sender<NarChunk> {
        let (tx, rx) = mpsc::channel(STAGE_QUEUE_DEPTH);
        transfer.request_sent = true;
        transfer.stream = Some(tx.clone());
        let spec = StreamSpec {
            number: transfer.number,
            disk_key: partial_key(&key.0, &key.1, transfer.number),
            key,
            token: token.to_owned(),
            expected,
            progress: transfer.progress.clone(),
        };
        let stager = self.new_stager();
        let staging = transfer.staging.track_future(async move {
            match stager.open_sink(&spec, Resume::Staged).await {
                Ok(sink) => stage_pull(stager, spec, sink, rx).await,
                Err(e) => {
                    let failure = TransferFailure::Transient(format!("could not stage NAR: {e}"));
                    stager.deliver(&spec, Err(failure)).await;
                }
            }
        });
        self.stagers.spawn(staging);
        tx
    }

    pub fn fail(&self, job_id: &str, store_path: &str, failure: TransferFailure) {
        let key = (job_id.to_owned(), store_path.to_owned());
        let reason = match &failure {
            TransferFailure::Unavailable(r) | TransferFailure::Transient(r) => r.clone(),
        };
        let transfer = self.inner.lock().sending_transfers.remove(&key);
        match transfer.and_then(|transfer| transfer.waiter) {
            Some(waiter) => {
                warn!(%job_id, %store_path, %reason, "the server cannot send this NAR");
                if waiter.send(Err(failure)).is_err() {
                    debug!(%job_id, %store_path, "NAR failure waiter went away before delivery");
                }
            }
            None => {
                debug!(%job_id, %store_path, %reason, "NarUnavailable/NarAbort with no waiter - discarding");
            }
        }
    }

    pub fn forget_job(&self, job_id: &str) {
        let mut g = self.inner.lock();
        for (_, transfer) in g
            .sending_transfers
            .iter_mut()
            .filter(|(key, _)| key.0 == job_id)
        {
            transfer.stream = None;
            transfer.waiter = None;
        }
        g.batch_reply_senders.retain(|(job, _), _| job != job_id);
    }

    /// Open requests of all jobs on a connection count together. Many jobs on a slow connection
    /// therefore keep one open request each. A job with no open request can always open one.
    pub fn try_acquire_batch_request(&self, job_has_open_request: bool) -> Option<NarBatchGuard> {
        self.open_batch_requests
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |open| {
                (!job_has_open_request || open < MAX_OPEN_SMALL_NAR_REQUESTS).then_some(open + 1)
            })
            .ok()
            .map(|_| NarBatchGuard(Arc::clone(&self.open_batch_requests)))
    }

    pub fn try_register_batch_waiter(
        &self,
        job_id: &str,
        numbered: bool,
    ) -> Option<PendingNarBatch> {
        let request_id = match numbered {
            true => NEXT_TRANSFER_NUMBER.fetch_add(1, Ordering::Relaxed),
            false => 0,
        };
        let key = (job_id.to_owned(), request_id);
        let (tx, reply) = oneshot::channel();
        match self.inner.lock().batch_reply_senders.entry(key.clone()) {
            Entry::Occupied(_) => return None,
            Entry::Vacant(vacant) => vacant.insert(tx),
        };
        Some(PendingNarBatch {
            inner: Arc::clone(&self.inner),
            key,
            reply,
            nar_part_sent: self.nar_part_sent_tx.subscribe(),
        })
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
                self.fail(&job_id, &store_path, TransferFailure::Unavailable(reason));
                None
            }
            ServerMessage::NarAbort {
                job_id,
                store_path,
                reason,
            } => {
                self.fail(&job_id, &store_path, TransferFailure::Transient(reason));
                None
            }
            ServerMessage::NarBatch {
                job_id,
                nars,
                request_id,
            } => {
                self.nar_part_sent_tx.send_replace(());
                let key = (job_id, request_id);
                let waiter = self.inner.lock().batch_reply_senders.remove(&key);
                if waiter.is_none_or(|tx| tx.send(nars).is_err()) {
                    debug!(job_id = %key.0, request_id, "NarBatch with no waiter - discarding");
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
    const TEST_WEBSOCKET_SESSION_ID: u64 = 1;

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

    async fn begin_registered_download(
        r: &NarReceiver,
        job_id: &str,
        store_path: &str,
    ) -> PendingNar {
        let mut pending = r.begin_download(job_id, store_path);
        r.register(&mut pending, TEST_WEBSOCKET_SESSION_ID).await;
        pending
    }

    async fn wait_for(r: &NarReceiver, job_id: &str, store_path: &str) -> Result<NarPayload> {
        let mut pending = begin_registered_download(r, job_id, store_path).await;
        r.await_pending(&mut pending).await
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
            async || std::fs::read_dir(dir.path()).unwrap().count() == 0,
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
        let wait_until_no_left_files = || {
            tokio::time::timeout(Duration::from_secs(20), async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                while left_files() > 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
        };

        for polls in 1..=8 {
            let mut opening = Box::pin(receiver.stage_download("job", &path));
            for _ in 0..polls {
                if futures::poll!(&mut opening).is_ready() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            drop(opening);
            let removal = wait_until_no_left_files().await;
            assert!(removal.is_ok(), "opening was polled {polls} times");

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
            let removal = wait_until_no_left_files().await;
            assert!(removal.is_ok(), "finishing was polled {polls} times");
        }
    }

    #[tokio::test]
    async fn a_stopped_download_does_not_remove_a_newer_download_file() {
        let dir = TempDir::new().unwrap();
        let receiver = NarReceiver::with_partial_store(PartialStore::new(dir.path()).unwrap());
        let path = format!("/nix/store/{}-hello", "a".repeat(32));

        let mut stopped = receiver.stage_download("job", &path).await.unwrap();
        stopped.append(b"half").await.unwrap();
        let mut newer = receiver.stage_download("job", &path).await.unwrap();
        newer.append(b"compressed ").await.unwrap();
        stopped.remove_partial_file().await;
        newer.append(b"nar").await.unwrap();

        assert_eq!(
            file_bytes(newer.finish().await.unwrap()).await,
            b"compressed nar"
        );
    }

    #[tokio::test]
    async fn late_chunks_do_not_reach_newer_transfer_of_same_path() {
        let r = NarReceiver::new();
        let stopped = begin_registered_download(&r, "j", "/nix/store/x").await;
        r.accept_chunk("j", "/nix/store/x", chunk(0, b"abc", false))
            .await;
        drop(stopped);

        let mut newer = r.begin_download("j", "/nix/store/x");
        let mut registering = Box::pin(r.register(&mut newer, TEST_WEBSOCKET_SESSION_ID));
        assert!(futures::poll!(&mut registering).is_pending());
        final_chunk_at(&r, "j", "/nix/store/x", 3, b"old").await;
        registering.await;
        final_chunk(&r, "j", "/nix/store/x", b"abcnew").await;
        assert_eq!(bytes(r.await_pending(&mut newer).await.unwrap()), b"abcnew");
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
        let task = tokio::spawn(async move { wait_for(&r2, "j", "/nix/store/x").await });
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
        let task = tokio::spawn(async move { wait_for(&r2, "j", "/nix/store/big").await });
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
        let task = tokio::spawn(async move { wait_for(&r2, "j", "/nix/store/stuck").await });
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
        let queued =
            tokio::spawn(async move { wait_for(&waiting, "j", "/nix/store/queued").await });
        let _busy = tokio::spawn(async move { wait_for(&busy, "j", "/nix/store/busy").await });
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
        let mut pending = begin_registered_download(&r, "j", "/nix/store/x").await;
        r.accept_chunk("j", "/nix/store/x", chunk(0, b"abc", false))
            .await;
        final_chunk_at(&r, "j", "/nix/store/x", 6, b"ghi").await;

        let error =
            tokio::time::timeout(BACKGROUND_DISK_WORK_TIMEOUT, r.await_pending(&mut pending))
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
        let r = NarReceiver::with_partial_store(PartialStore::new(dir.path()).unwrap());
        let path = format!("/nix/store/{}-x", "a".repeat(32));
        let r2 = r.clone();
        let p = path.clone();
        let task = tokio::spawn(async move { wait_for(&r2, "j", &p).await });
        tokio::task::yield_now().await;
        r.note_header("j", &path, 6, "len-6");
        r.accept_chunk("j", &path, chunk(0, b"abc", false)).await;
        r.accept_chunk("j", &path, chunk(3, b"def", true)).await;

        let payload = task.await.unwrap().unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_eq!(file_bytes(payload).await, b"abcdef");
    }

    #[tokio::test]
    async fn a_pending_nar_reports_the_bytes_staged_so_far() {
        let r = NarReceiver::new();
        let mut pending = begin_registered_download(&r, "j", "/nix/store/x").await;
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

        assert_eq!(bytes(r.await_pending(&mut pending).await.unwrap()), b"abcd");
        assert_eq!(*received.borrow(), 4);
    }

    #[tokio::test]
    async fn final_with_no_waiter_is_discarded() {
        let r = NarReceiver::new();
        final_chunk(&r, "j", "/nix/store/x", b"orphan").await;
        assert!(
            r.inner.lock().sending_transfers.is_empty(),
            "no waiter, no stream"
        );
        let r2 = r.clone();
        let task = tokio::spawn(async move { wait_for(&r2, "j", "/nix/store/x").await });
        tokio::task::yield_now().await;
        final_chunk(&r, "j", "/nix/store/x", b"second").await;
        assert_eq!(bytes(task.await.unwrap().unwrap()), b"second");
    }

    #[tokio::test]
    async fn forget_job_cancels_waiters() {
        let r = NarReceiver::new();
        let r2 = r.clone();
        let task = tokio::spawn(async move { wait_for(&r2, "doomed", "/nix/store/x").await });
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
        let mut pending = begin_registered_download(&r, "j", &path).await;

        r.note_header("j", &path, 20, "t");
        r.absorb(ServerMessage::NarPush {
            job_id: "j".into(),
            store_path: path.clone(),
            data: Bytes::from_static(&[1; 10]),
            offset: 0,
            is_final: false,
        })
        .await;
        pending.interrupt().await;

        assert_eq!(pending.resumable().await, (10, Some("t".into())));
        assert!(
            r.await_pending(&mut pending).await.is_err(),
            "the interrupted waiter is released"
        );
    }

    #[tokio::test]
    async fn fail_resolves_waiter_with_reason() {
        let r = NarReceiver::new();
        let r2 = r.clone();
        let task = tokio::spawn(async move { wait_for(&r2, "j", "/nix/store/x").await });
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
        let mut gone = begin_registered_download(&r, "j", "/nix/store/gone").await;
        let mut dropped = begin_registered_download(&r, "j", "/nix/store/dropped").await;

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

        let gone = r.await_pending(&mut gone).await.unwrap_err();
        assert_eq!(
            gone.downcast_ref::<NarUnavailable>().map(|u| &u.store_path),
            Some(&"/nix/store/gone".to_owned()),
        );
        assert!(
            r.await_pending(&mut dropped)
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
        let mut p1 = begin_registered_download(&r, "job", "/nix/store/a").await;
        let mut p2 = begin_registered_download(&r, "job", "/nix/store/b").await;

        r.fail(
            "job",
            "/nix/store/a",
            TransferFailure::Transient("missing".into()),
        );
        final_chunk(&r, "job", "/nix/store/b", b"hello").await;

        let r1 = r.await_pending(&mut p1).await;
        assert!(r1.unwrap_err().to_string().contains("missing"));
        assert_eq!(bytes(r.await_pending(&mut p2).await.unwrap()), b"hello");
    }

    #[tokio::test]
    async fn partial_store_resumes_across_reconnect() {
        let dir = TempDir::new().unwrap();
        let r = NarReceiver::with_partial_store(PartialStore::new(dir.path()).unwrap());
        let path = format!("/nix/store/{}-pkg", "a".repeat(32));
        let mut pending = begin_registered_download(&r, "j", &path).await;

        r.note_header("j", &path, 9, "len-9");
        r.accept_chunk("j", &path, chunk(0, b"abc", false)).await;
        r.accept_chunk("j", &path, chunk(3, b"def", false)).await;
        pending.interrupt().await;
        assert_eq!(pending.resumable().await, (6, Some("len-9".into())));

        r.register(&mut pending, TEST_WEBSOCKET_SESSION_ID + 1)
            .await;
        r.note_header("j", &path, 9, "len-9");
        r.accept_chunk("j", &path, chunk(6, b"ghi", true)).await;
        let payload = r.await_pending(&mut pending).await.unwrap();
        assert_eq!(file_bytes(payload).await, b"abcdefghi");
    }

    #[tokio::test]
    async fn a_new_transfer_waits_only_while_the_earlier_one_can_send_chunks() {
        let r = NarReceiver::new();
        let session = TEST_WEBSOCKET_SESSION_ID;
        for (sent, next_session, waits) in [
            (false, session, false),
            (true, session, true),
            (true, session + 1, false),
        ] {
            let earlier = begin_registered_download(&r, "j", "/nix/store/x").await;
            if sent {
                earlier.mark_request_sent();
            }
            drop(earlier);

            let mut newer = r.begin_download("j", "/nix/store/x");
            let mut registering = Box::pin(r.register(&mut newer, next_session));
            assert_eq!(futures::poll!(&mut registering).is_pending(), waits);
            if waits {
                r.fail(
                    "j",
                    "/nix/store/x",
                    TransferFailure::Transient("NarAbort".into()),
                );
                registering.await;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_transfer_times_out_waiting_for_stopped_transfer() {
        let r = NarReceiver::new();
        let earlier = begin_registered_download(&r, "j", "/nix/store/x").await;
        earlier.mark_request_sent();
        drop(earlier);

        let begun = tokio::time::Instant::now();
        let mut newer = begin_registered_download(&r, "j", "/nix/store/x").await;
        assert_eq!(begun.elapsed(), TRANSFER_TIMEOUT);
        final_chunk(&r, "j", "/nix/store/x", b"nar").await;
        assert_eq!(bytes(r.await_pending(&mut newer).await.unwrap()), b"nar");
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_request_after_a_timed_out_one_starts_at_once() {
        let r = NarReceiver::new();
        let mut stalled = begin_registered_download(&r, "j", "/nix/store/x").await;
        stalled.mark_request_sent();
        assert!(r.await_pending(&mut stalled).await.is_err());
        drop(stalled);

        let begun = tokio::time::Instant::now();
        let mut newer = begin_registered_download(&r, "j", "/nix/store/x").await;

        assert_eq!(begun.elapsed(), Duration::ZERO);
        final_chunk(&r, "j", "/nix/store/x", b"nar").await;
        assert_eq!(bytes(r.await_pending(&mut newer).await.unwrap()), b"nar");
    }

    #[tokio::test]
    async fn concurrent_jobs_same_path_do_not_collide() {
        let dir = TempDir::new().unwrap();
        let store = PartialStore::new(dir.path()).unwrap();
        let hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let path = format!("/nix/store/{hash}-pkg");

        let r = NarReceiver::with_partial_store(store);
        let mut p1 = begin_registered_download(&r, "j1", &path).await;
        let mut p2 = begin_registered_download(&r, "j2", &path).await;
        r.note_header("j1", &path, 6, "t1");
        r.note_header("j2", &path, 6, "t2");

        r.accept_chunk("j1", &path, chunk(0, b"aaa", false)).await;
        r.accept_chunk("j2", &path, chunk(0, b"bbb", false)).await;
        r.accept_chunk("j1", &path, chunk(3, b"AAA", true)).await;
        r.accept_chunk("j2", &path, chunk(3, b"BBB", true)).await;

        assert_eq!(
            file_bytes(r.await_pending(&mut p1).await.unwrap()).await,
            b"aaaAAA"
        );
        assert_eq!(
            file_bytes(r.await_pending(&mut p2).await.unwrap()).await,
            b"bbbBBB"
        );
    }

    #[tokio::test]
    async fn a_restart_from_zero_drops_the_resumed_prefix() {
        let dir = TempDir::new().unwrap();
        let store = PartialStore::new(dir.path()).unwrap();
        let hash = "cccccccccccccccccccccccccccccccc";
        let path = format!("/nix/store/{hash}-pkg");
        let r = NarReceiver::with_partial_store(store.clone());
        let mut pending = begin_registered_download(&r, "j", &path).await;
        let disk_key = pending.disk_key.clone().unwrap();
        store
            .append(&disk_key, "len-4", 0, b"stale!")
            .await
            .unwrap();
        r.note_header("j", &path, 4, "len-4");
        r.accept_chunk("j", &path, chunk(0, b"abcd", false)).await;
        r.accept_chunk("j", &path, chunk(4, b"", true)).await;

        assert_eq!(
            file_bytes(r.await_pending(&mut pending).await.unwrap()).await,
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
        let pending = begin_registered_download(&r, "j", &path).await;
        r.note_header("j", &path, 9, "len-9");
        r.accept_chunk("j", &path, chunk(0, b"abc", false)).await;

        drop(r);
        stagers.close();
        tokio::time::timeout(BACKGROUND_DISK_WORK_TIMEOUT, stagers.wait())
            .await
            .expect("a stager must end when the last receiver is dropped");

        assert_eq!(pending.resumable().await.0, 3);
    }

    #[tokio::test]
    async fn a_chunk_nothing_requested_is_not_staged() {
        let dir = TempDir::new().unwrap();
        let store = PartialStore::new(dir.path()).unwrap();
        let hash = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let path = format!("/nix/store/{hash}-pkg");

        let r = NarReceiver::with_partial_store(store.clone());
        r.accept_chunk("gone", &path, chunk(0, b"abc", false)).await;

        assert!(r.inner.lock().sending_transfers.is_empty());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn absorb_feeds_a_pull_stream_into_its_waiter() {
        let r = NarReceiver::new();
        let mut pending = begin_registered_download(&r, "j", "/nix/store/p").await;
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

        assert_eq!(bytes(r.await_pending(&mut pending).await.unwrap()), b"abc");
    }

    #[tokio::test]
    async fn absorb_types_an_unavailable_nar_and_an_abort_apart() {
        let r = NarReceiver::new();
        let mut gone = begin_registered_download(&r, "j", "/nix/store/gone").await;
        let mut dropped = begin_registered_download(&r, "j", "/nix/store/dropped").await;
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

        let gone = r.await_pending(&mut gone).await.unwrap_err();
        assert!(gone.downcast_ref::<NarUnavailable>().is_some());
        let dropped = r.await_pending(&mut dropped).await.unwrap_err();
        assert!(dropped.downcast_ref::<NarUnavailable>().is_none());
    }

    #[tokio::test]
    async fn unnumbered_nar_batches_allow_one_open_request_per_job() {
        let r = NarReceiver::new();
        let pending = r.try_register_batch_waiter("j", false).unwrap();
        assert_eq!(pending.request_id(), 0);
        assert!(r.try_register_batch_waiter("j", false).is_none());
        assert!(r.try_register_batch_waiter("other", false).is_some());

        let (reply, nar) = nar_batch(0, "/nix/store/p");
        assert!(r.absorb(reply).await.is_none());
        assert_eq!(pending.wait_for_reply().await, vec![nar]);

        drop(r.try_register_batch_waiter("j", false).unwrap());
        let abandoned = r.try_register_batch_waiter("j", false).unwrap();
        r.forget_job("j");
        assert!(abandoned.wait_for_reply().await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_nar_batch_waits_while_other_nars_arrive_and_leaves_no_waiter_behind() {
        let r = NarReceiver::new();
        let begun = tokio::time::Instant::now();
        let pending = r.try_register_batch_waiter("j", true).unwrap();
        let reply = tokio::spawn(pending.wait_for_reply());
        for _ in 0..3 {
            tokio::time::sleep(TRANSFER_TIMEOUT * 2 / 3).await;
            r.absorb(nar_batch(u64::MAX, "/nix/store/other").0).await;
        }

        assert!(reply.await.unwrap().is_empty());
        assert_eq!(begun.elapsed(), TRANSFER_TIMEOUT * 3);
        assert!(r.inner.lock().batch_reply_senders.is_empty());
    }

    #[test]
    fn jobs_share_the_open_nar_batch_requests_and_each_job_can_always_open_one() {
        let r = NarReceiver::new();
        let mut open: Vec<_> = (0..MAX_OPEN_SMALL_NAR_REQUESTS)
            .map(|request| r.try_acquire_batch_request(request > 0).unwrap())
            .collect();

        assert!(r.try_acquire_batch_request(true).is_none());
        let first_of_other_job = r.try_acquire_batch_request(false).unwrap();
        open.pop();
        assert!(r.try_acquire_batch_request(true).is_none());
        drop(first_of_other_job);
        assert!(r.try_acquire_batch_request(true).is_some());
    }

    #[tokio::test]
    async fn numbered_nar_batches_of_a_job_get_their_own_reply_in_any_order() {
        let r = NarReceiver::new();
        let first = r.try_register_batch_waiter("j", true).unwrap();
        let second = r.try_register_batch_waiter("j", true).unwrap();
        let abandoned = r.try_register_batch_waiter("j", true).unwrap();

        let (second_reply, second_nar) = nar_batch(second.request_id(), "/nix/store/q");
        let (first_reply, first_nar) = nar_batch(first.request_id(), "/nix/store/p");
        assert!(r.absorb(second_reply).await.is_none());
        assert!(r.absorb(first_reply).await.is_none());

        assert_eq!(first.wait_for_reply().await, vec![first_nar]);
        assert_eq!(second.wait_for_reply().await, vec![second_nar]);
        r.forget_job("j");
        assert!(abandoned.wait_for_reply().await.is_empty());
    }

    fn nar_batch(request_id: u64, store_path: &str) -> (ServerMessage, CompressedNar) {
        let nar = CompressedNar {
            store_path: store_path.into(),
            data: Bytes::from_static(b"zst"),
        };
        let reply = ServerMessage::NarBatch {
            job_id: "j".into(),
            nars: vec![nar.clone()],
            request_id,
        };
        (reply, nar)
    }

    #[tokio::test]
    async fn absorb_hands_back_what_is_not_a_nar_transfer() {
        let r = NarReceiver::new();
        let back = r.absorb(ServerMessage::Draining).await;
        assert!(matches!(back, Some(ServerMessage::Draining)));
    }
}
