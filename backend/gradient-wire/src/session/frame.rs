/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame as AxumCloseFrame, Message as AxumMessage, WebSocket};
use bytes::Bytes;
use futures::stream::SplitStream;
use futures::{Sink, SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;
use tokio_tungstenite::tungstenite::protocol::CloseFrame as TungsteniteCloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::{debug, trace, warn};

use gradient_util::shutdown::Shutdown;
use gradient_util::sync::Mutex;
use gradient_util::telemetry::{GAUGES, STATS, fill_permille, metric};
use gradient_util::urgent_keyed_channel::{self, KeyedUrgentSender, urgent_keyed_channel};

use crate::codec::agreement::{agree, version_frame};
use crate::codec::{self, Proto};
use crate::messages::{ClientMessage, PROTO_VERSIONS, ServerMessage};
use crate::rejection::Rejection;
use crate::types::{JobUpdateKind, StepResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SendError {
    #[error("message failed to encode")]
    Encode,
    #[error("message is {0} bytes, the limit is {MAX_PROTO_MESSAGE_SIZE} bytes")]
    MessageTooLarge(usize),
    #[error("WebSocket closed")]
    Closed,
    #[error("WS writer queue full beyond send timeout - peer TCP stalled")]
    Stalled,
}

type WriterTask = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

pub use crate::constants::BULK_CHUNK_SIZE;

pub const MAX_PROTO_MESSAGE_SIZE: usize = 8 * 1024 * 1024;
const _: () = assert!(
    BULK_CHUNK_SIZE * 2 <= MAX_PROTO_MESSAGE_SIZE && MAX_PROTO_MESSAGE_SIZE <= 16 * 1024 * 1024
);

/// [`MAX_PROTO_MESSAGE_SIZE`] is bounding memory, not liveness. A message far larger than the send
/// buffer is leaving its sender blocked mid-write. Two peers blocked mid-write never return to
/// reading, and the connection is dying on a send timeout. One-way bulk transfers like `NarPush`
/// are exempt.
pub const SAFE_INFLIGHT_MESSAGE_SIZE: usize = 2 * 1024 * 1024;

pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

pub const MAX_HANDSHAKE_MESSAGE_SIZE: usize = 64 * 1024;

const WRITER_QUEUE_DEPTH: usize = 16;

const CONTROL_QUEUE_DEPTH: usize = 256;

const WRITE_BATCH: usize = 32;

const BULK_BATCH_BYTES: usize = 256 * 1024;

const CONTROL_BATCH_BYTES: usize = SAFE_INFLIGHT_MESSAGE_SIZE;

pub trait WireMessage: Proto + std::fmt::Debug + Send + 'static {
    fn variant_name(&self) -> &'static str;

    fn carries_secret(&self) -> bool;

    fn is_bulk(&self) -> bool;

    fn is_job_result(&self) -> bool {
        false
    }

    fn job_id(&self, _job_ids_by_upload: &mut HashMap<u64, String>) -> Option<String> {
        None
    }
}

pub struct Redacted<'a, M>(pub &'a M);

impl<M: WireMessage> std::fmt::Debug for Redacted<'_, M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.carries_secret() {
            return write!(f, "{} {{ .. }}", self.0.variant_name());
        }

        std::fmt::Debug::fmt(self.0, f)
    }
}

#[allow(
    clippy::large_enum_variant,
    reason = "Connections each create one value of this type and destructure it right away. The size of that value doesn't matter."
)]
pub enum FirstMessage {
    Worker(ClientMessage),
    Server(ServerMessage),
}

fn first_message(bytes: Bytes, version: u16) -> Option<FirstMessage> {
    if let Ok(greeting @ ClientMessage::InitConnection { .. }) =
        codec::from_bytes(bytes.clone(), version)
    {
        return Some(FirstMessage::Worker(greeting));
    }

    match codec::from_bytes(bytes, version) {
        Ok(authenticate @ ServerMessage::Authenticate { .. }) => {
            Some(FirstMessage::Server(authenticate))
        }
        _ => None,
    }
}

fn encode<M: WireMessage>(msg: &M, version: u16) -> Result<Bytes, SendError> {
    let bytes = codec::to_bytes(msg, version).map_err(|e| {
        warn!(error = %e, "failed to encode {}", msg.variant_name());
        SendError::Encode
    })?;
    if bytes.len() > MAX_PROTO_MESSAGE_SIZE {
        let error = SendError::MessageTooLarge(bytes.len());
        warn!(%error, "{} not sent", msg.variant_name());
        return Err(error);
    }
    Ok(bytes)
}

pub struct EncodedFrame<M> {
    bytes: Bytes,
    bulk: bool,
    is_job_result: bool,
    job_id: Option<String>,
    _direction: PhantomData<M>,
}

impl<M> EncodedFrame<M> {
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    pub fn attach(self, drop_after_write: impl Send + 'static) -> Self {
        Self {
            bytes: Bytes::from_owner(BytesWithValue {
                bytes: self.bytes,
                _value: drop_after_write,
            }),
            ..self
        }
    }
}

struct BytesWithValue<T> {
    bytes: Bytes,
    _value: T,
}

impl<T> AsRef<[u8]> for BytesWithValue<T> {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl WireMessage for ClientMessage {
    fn variant_name(&self) -> &'static str {
        ClientMessage::variant_name(self)
    }

    fn carries_secret(&self) -> bool {
        ClientMessage::carries_secret(self)
    }

    fn is_bulk(&self) -> bool {
        self.is_job_result()
            || matches!(
                self,
                ClientMessage::UploadChunk { .. }
                    | ClientMessage::UploadOutputs { .. }
                    | ClientMessage::LogChunk { .. }
            )
    }

    fn is_job_result(&self) -> bool {
        matches!(
            self,
            ClientMessage::JobCompleted { .. }
                | ClientMessage::JobFailed { .. }
                | ClientMessage::JobUpdate {
                    update_number: 1..,
                    ..
                }
                | ClientMessage::JobUpdate {
                    update: JobUpdateKind::EvalResult { .. }
                        | JobUpdateKind::SbomEvalReport(_)
                        | JobUpdateKind::StepResult(StepResult::OutputFiles(_)),
                    ..
                }
                | ClientMessage::EvalShardRequest {
                    finished: Some(_),
                    ..
                }
                | ClientMessage::ImportRequest { .. }
        )
    }

    fn job_id(&self, job_ids_by_upload: &mut HashMap<u64, String>) -> Option<String> {
        match self {
            ClientMessage::UploadRequest {
                job_id, request_id, ..
            } => {
                job_ids_by_upload.insert(*request_id, job_id.clone());
                Some(job_id.clone())
            }
            ClientMessage::UploadChunk { request_id, .. } => {
                job_ids_by_upload.get(request_id).cloned()
            }
            ClientMessage::UploadFinished { request_id, .. }
            | ClientMessage::UploadCancel { request_id } => job_ids_by_upload.remove(request_id),
            ClientMessage::JobCompleted { job_id, .. }
            | ClientMessage::JobFailed { job_id, .. } => {
                job_ids_by_upload.retain(|_, upload_job_id| upload_job_id != job_id);
                Some(job_id.clone())
            }
            _ => ClientMessage::job_id(self).map(str::to_owned),
        }
    }
}

impl WireMessage for ServerMessage {
    fn variant_name(&self) -> &'static str {
        ServerMessage::variant_name(self)
    }

    fn carries_secret(&self) -> bool {
        ServerMessage::carries_secret(self)
    }

    fn is_bulk(&self) -> bool {
        matches!(
            self,
            ServerMessage::NarPush { .. }
                | ServerMessage::NarBatch { .. }
                | ServerMessage::NarStreamHeader { .. }
                | ServerMessage::NarUnavailable { .. }
                | ServerMessage::NarAbort { .. }
                | ServerMessage::EvalCachePullResult { .. }
                | ServerMessage::EvalCacheChunk { .. }
        )
    }
}

pub struct ProtoSocket {
    transport: Transport,
    agreement: Option<Result<u16, String>>,
    offered_version_range: std::ops::RangeInclusive<u16>,
}

enum Transport {
    Axum(Box<WebSocket>),
    Tungstenite(Box<WebSocketStream<MaybeTlsStream<TcpStream>>>),
}

const PROTOCOL_ERROR: u16 = 1002;

fn log_close_reason(reason: &str) {
    if !reason.is_empty() {
        warn!(%reason, "peer closed /proto");
    }
}

impl Transport {
    async fn recv_bytes(&mut self) -> Option<Bytes> {
        match self {
            Self::Axum(ws) => loop {
                match ws.recv().await? {
                    Ok(AxumMessage::Binary(bytes)) => return Some(bytes),
                    Ok(AxumMessage::Close(frame)) => {
                        log_close_reason(frame.as_ref().map_or("", |f| f.reason.as_str()));
                        return None;
                    }
                    Ok(_) => continue,
                    Err(e) => {
                        warn!(error = %e, "WebSocket recv error");
                        return None;
                    }
                }
            },
            Self::Tungstenite(ws) => loop {
                match ws.next().await? {
                    Ok(TungsteniteMessage::Binary(bytes)) => return Some(bytes),
                    Ok(TungsteniteMessage::Close(frame)) => {
                        log_close_reason(frame.as_ref().map_or("", |f| f.reason.as_str()));
                        return None;
                    }
                    Ok(_) => continue,
                    Err(e) => {
                        warn!(error = %e, "WebSocket recv error");
                        return None;
                    }
                }
            },
        }
    }

    async fn send_bytes(&mut self, bytes: Bytes) -> Result<(), SendError> {
        match self {
            Self::Axum(ws) => ws
                .send(AxumMessage::Binary(bytes))
                .await
                .map_err(|e| debug!(error = %e, "WebSocket send error")),
            Self::Tungstenite(ws) => ws
                .send(TungsteniteMessage::Binary(bytes))
                .await
                .map_err(|e| debug!(error = %e, "WebSocket send error")),
        }
        .map_err(|()| SendError::Closed)
    }

    async fn close(&mut self, reason: String) {
        let sent = match self {
            Self::Axum(ws) => ws
                .send(AxumMessage::Close(Some(AxumCloseFrame {
                    code: PROTOCOL_ERROR,
                    reason: reason.into(),
                })))
                .await
                .map_err(|e| e.to_string()),
            Self::Tungstenite(ws) => ws
                .send(TungsteniteMessage::Close(Some(TungsteniteCloseFrame {
                    code: CloseCode::from(PROTOCOL_ERROR),
                    reason: reason.into(),
                })))
                .await
                .map_err(|e| e.to_string()),
        };
        if let Err(error) = sent {
            debug!(%error, "WebSocket close failed");
        }
    }
}

impl ProtoSocket {
    pub fn axum(ws: WebSocket) -> Self {
        Self {
            transport: Transport::Axum(Box::new(ws)),
            agreement: None,
            offered_version_range: PROTO_VERSIONS,
        }
    }

    pub fn tungstenite(ws: WebSocketStream<MaybeTlsStream<TcpStream>>) -> Self {
        Self {
            transport: Transport::Tungstenite(Box::new(ws)),
            agreement: None,
            offered_version_range: PROTO_VERSIONS,
        }
    }

    pub fn with_max_protocol_version(mut self, max: u16) -> anyhow::Result<Self> {
        let oldest = *PROTO_VERSIONS.start();
        anyhow::ensure!(
            max >= oldest,
            "Maximum protocol version {max} is older than the oldest supported protocol version {oldest}."
        );
        self.offered_version_range = oldest..=max.min(*PROTO_VERSIONS.end());
        Ok(self)
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn with_version(mut self, version: u16) -> Self {
        self.agreement = Some(Ok(version));
        self
    }

    pub fn version(&self) -> Option<u16> {
        match self.agreement {
            Some(Ok(version)) => Some(version),
            _ => None,
        }
    }

    pub fn refusal(&self) -> Option<&str> {
        match &self.agreement {
            Some(Err(reason)) => Some(reason),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn tungstenite_stream(&self) -> Option<&WebSocketStream<MaybeTlsStream<TcpStream>>> {
        match &self.transport {
            Transport::Tungstenite(ws) => Some(ws),
            Transport::Axum(_) => None,
        }
    }

    pub async fn agree_version(&mut self) -> Option<u16> {
        if self.agreement.is_none() {
            self.agreement = self.agree().await;
        }

        self.version()
    }

    async fn agree(&mut self) -> Option<Result<u16, String>> {
        self.transport
            .send_bytes(version_frame(&self.offered_version_range))
            .await
            .ok()?;

        let frame = self.transport.recv_bytes().await?;
        let agreement = agree(&self.offered_version_range, &frame);
        match &agreement {
            Ok(version) => debug!(version, "agreed on the /proto version"),
            Err(reason) => {
                warn!(%reason, "closing /proto connection");
                self.transport.close(reason.clone()).await;
            }
        }

        Some(agreement)
    }

    async fn recv_bytes(&mut self) -> Option<(Bytes, u16)> {
        let version = self.agree_version().await?;
        let bytes = self.transport.recv_bytes().await?;
        if bytes.len() > MAX_HANDSHAKE_MESSAGE_SIZE {
            let reason = format!(
                "a handshake message is limited to {MAX_HANDSHAKE_MESSAGE_SIZE} bytes, got {}",
                bytes.len()
            );
            warn!(%reason, "closing /proto connection");
            self.transport.close(reason).await;
            return None;
        }

        Some((bytes, version))
    }

    async fn send<M: WireMessage>(&mut self, msg: &M) -> Result<(), SendError> {
        let version = self.agree_version().await.ok_or(SendError::Closed)?;
        let bytes = encode(msg, version)?;
        trace!(msg = ?Redacted(msg), bytes = bytes.len(), "send message");
        self.transport.send_bytes(bytes).await
    }

    pub async fn recv_server_msg(&mut self) -> Option<ServerMessage> {
        let (bytes, version) = self.recv_bytes().await?;
        let len = bytes.len();
        match codec::from_bytes::<ServerMessage>(bytes, version) {
            Ok(msg) => {
                trace!(msg = ?Redacted(&msg), bytes = len, "recv ServerMessage");
                Some(msg)
            }
            Err(e) => {
                warn!(error = %e, "failed to decode server message");
                None
            }
        }
    }

    pub async fn send_client_msg(&mut self, msg: &ClientMessage) -> Result<(), SendError> {
        self.send(msg).await
    }

    pub async fn recv_first_message(&mut self) -> Option<FirstMessage> {
        let (bytes, version) = self.recv_bytes().await?;
        first_message(bytes, version)
    }

    pub async fn recv_msg(&mut self) -> Option<ClientMessage> {
        let (bytes, version) = self.recv_bytes().await?;
        let len = bytes.len();
        match codec::from_bytes::<ClientMessage>(bytes, version) {
            Ok(msg) => {
                trace!(msg = ?Redacted(&msg), bytes = len, "recv ClientMessage");
                Some(msg)
            }
            Err(e) => {
                warn!(error = %e, "failed to decode client message");
                self.send_error(400, "malformed message".into()).await;
                None
            }
        }
    }

    pub async fn send_msg(&mut self, msg: &ServerMessage) -> Result<(), SendError> {
        self.send(msg).await
    }

    pub async fn send_error(&mut self, code: u16, message: String) {
        let _ = self.send_msg(&ServerMessage::Error { code, message }).await;
    }

    pub async fn send_reject(&mut self, rejection: Rejection) {
        let _ = self.send_msg(&rejection.into()).await;
    }

    pub fn split(
        self,
        send_chunk_timeout: Duration,
        outgoing_frame_accept_timeout: Option<Duration>,
        shutdown: &Shutdown,
    ) -> (ProtoReader, ProtoWriter, JoinHandle<()>) {
        self.split_typed(send_chunk_timeout, outgoing_frame_accept_timeout, |task| {
            shutdown.spawn(task)
        })
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "no shutdown tracker on the peer side"
    )]
    pub fn split_peer(
        self,
        send_chunk_timeout: Duration,
    ) -> (ServerReader, ClientWriter, JoinHandle<()>) {
        self.split_typed(send_chunk_timeout, None, |task| tokio::spawn(task))
    }

    fn split_typed<In: WireMessage, Out: WireMessage>(
        self,
        send_chunk_timeout: Duration,
        outgoing_frame_accept_timeout: Option<Duration>,
        spawn: impl FnOnce(WriterTask) -> JoinHandle<()>,
    ) -> (MsgReader<In>, MsgWriter<Out>, JoinHandle<()>) {
        let version = self
            .version()
            .expect("the handshake agreed a protocol version before the split");

        let (bulk_tx, bulk_rx) = BulkLaneSender::new();
        let (control_tx, control_rx) = mpsc::channel::<Bytes>(CONTROL_QUEUE_DEPTH);
        let writer = MsgWriter {
            bulk_tx: Some(bulk_tx),
            control_tx,
            send_chunk_timeout,
            version,
            observer: None,
            _direction: PhantomData,
        };
        let lanes = WriterLanes::new(control_rx, bulk_rx);
        let (inner, writer_task) = match self.transport {
            Transport::Axum(ws) => {
                let (sink, stream) = (*ws).split();
                let writer_task = spawn(Box::pin(write_frame_batches_to_sink(
                    lanes,
                    sink,
                    AxumMessage::Binary,
                    outgoing_frame_accept_timeout,
                )));
                (ReaderInner::Axum(stream), writer_task)
            }
            Transport::Tungstenite(ws) => {
                let (sink, stream) = (*ws).split();
                let writer_task = spawn(Box::pin(write_frame_batches_to_sink(
                    lanes,
                    sink,
                    TungsteniteMessage::Binary,
                    outgoing_frame_accept_timeout,
                )));
                (ReaderInner::Tungstenite(stream), writer_task)
            }
        };
        (
            MsgReader {
                inner,
                version,
                observer: None,
            },
            writer,
            writer_task,
        )
    }
}

enum ReaderInner {
    Axum(SplitStream<WebSocket>),
    Tungstenite(SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>),
}

impl ReaderInner {
    async fn recv_bytes(&mut self) -> Option<Bytes> {
        loop {
            match self {
                Self::Axum(s) => match s.next().await? {
                    Ok(AxumMessage::Binary(bytes)) => return Some(bytes),
                    Ok(AxumMessage::Close(frame)) => {
                        log_close_reason(frame.as_ref().map_or("", |f| f.reason.as_str()));
                        return None;
                    }
                    Ok(_) => continue,
                    Err(e) => {
                        warn!(error = %e, "WebSocket recv error");
                        return None;
                    }
                },
                Self::Tungstenite(s) => match s.next().await? {
                    Ok(TungsteniteMessage::Binary(bytes)) => return Some(bytes),
                    Ok(TungsteniteMessage::Close(frame)) => {
                        log_close_reason(frame.as_ref().map_or("", |f| f.reason.as_str()));
                        return None;
                    }
                    Ok(_) => continue,
                    Err(e) => {
                        warn!(error = %e, "WebSocket recv error");
                        return None;
                    }
                },
            }
        }
    }
}

pub struct MsgReader<M> {
    inner: ReaderInner,
    version: u16,
    observer: Option<Arc<dyn MsgObserver<M>>>,
}

pub type ProtoReader = MsgReader<ClientMessage>;
pub type ServerReader = MsgReader<ServerMessage>;

impl<M> MsgReader<M> {
    pub fn with_observer(mut self, observer: Arc<dyn MsgObserver<M>>) -> Self {
        self.observer = Some(observer);
        self
    }
}

impl<M: WireMessage> MsgReader<M> {
    pub async fn recv(&mut self) -> Option<M> {
        self.recv_sized().await.map(|(msg, _)| msg)
    }

    pub async fn recv_sized(&mut self) -> Option<(M, usize)> {
        let bytes = self.inner.recv_bytes().await?;
        let len = bytes.len();
        let msg = codec::from_bytes::<M>(bytes, self.version)
            .map_err(|e| warn!(error = %e, "failed to decode message"))
            .ok()?;
        trace!(variant = msg.variant_name(), bytes = len, "recv message");
        if let Some(observer) = &self.observer {
            observer.observe(&msg, len);
        }

        Some((msg, len))
    }
}

pub trait MsgObserver<M>: Send + Sync {
    fn observe(&self, msg: &M, len: usize);
}

struct BulkFrame {
    bytes: Bytes,
    _permit: FramePermit,
}

struct FramePermit {
    _slot: OwnedSemaphorePermit,
    frame_bytes: usize,
    last_taken_bytes: watch::Sender<usize>,
}

impl Drop for FramePermit {
    fn drop(&mut self) {
        self.last_taken_bytes.send_replace(self.frame_bytes);
    }
}

type BulkReceiver = urgent_keyed_channel::Receiver<Option<String>, BulkFrame>;

#[derive(Clone)]
pub(crate) struct BulkLaneSender {
    frames: KeyedUrgentSender<Option<String>, BulkFrame>,
    data_slots: Arc<Semaphore>,
    job_result_slots: Arc<Semaphore>,
    last_taken_bytes: watch::Sender<usize>,
    job_ids_by_upload: Arc<Mutex<HashMap<u64, String>>>,
}

impl BulkLaneSender {
    fn new() -> (Self, BulkReceiver) {
        let (frames, bulk_rx) = urgent_keyed_channel();
        let bulk_tx = Self {
            frames,
            data_slots: Arc::new(Semaphore::new(WRITER_QUEUE_DEPTH)),
            job_result_slots: Arc::new(Semaphore::new(WRITER_QUEUE_DEPTH)),
            last_taken_bytes: watch::Sender::new(0),
            job_ids_by_upload: Arc::default(),
        };
        (bulk_tx, bulk_rx)
    }

    async fn send(
        &self,
        job_id: Option<String>,
        is_job_result: bool,
        bytes: Bytes,
    ) -> Result<(), SendError> {
        let slots = if is_job_result {
            &self.job_result_slots
        } else {
            &self.data_slots
        };
        let slot = Arc::clone(slots)
            .acquire_owned()
            .await
            .map_err(|_| SendError::Closed)?;
        let permit = FramePermit {
            _slot: slot,
            frame_bytes: bytes.len(),
            last_taken_bytes: self.last_taken_bytes.clone(),
        };
        let frame = BulkFrame {
            bytes,
            _permit: permit,
        };
        let queued = if is_job_result {
            self.frames.send_before_other_keys(job_id, frame)
        } else {
            self.frames.send(job_id, frame)
        };
        queued.map_err(|_| SendError::Closed)?;
        GAUGES
            .bulk_lane_peak
            .observe(fill_permille(slots.available_permits(), WRITER_QUEUE_DEPTH));
        Ok(())
    }

    /// A send over a slow connection can take longer than the timeout as long as frames keep
    /// leaving the queue. The send can only fail when no frame leaves the queue within the time
    /// that the last frame can need.
    async fn send_with_stall_timeout(
        &self,
        per_chunk: Duration,
        send: impl Future<Output = Result<(), SendError>>,
    ) -> Result<(), SendError> {
        let mut last_taken_bytes = self.last_taken_bytes.subscribe();
        tokio::pin!(send);
        loop {
            let timeout = send_timeout_for_bytes(per_chunk, *last_taken_bytes.borrow_and_update());
            tokio::select! {
                biased;
                sent = &mut send => return sent,
                Ok(()) = last_taken_bytes.changed() => {}
                () = tokio::time::sleep(timeout) => return Err(SendError::Stalled),
            }
        }
    }
}

pub struct MsgWriter<M> {
    pub(crate) bulk_tx: Option<BulkLaneSender>,
    pub(crate) control_tx: mpsc::Sender<Bytes>,
    pub(crate) send_chunk_timeout: Duration,
    pub(crate) version: u16,
    pub(crate) observer: Option<Arc<dyn MsgObserver<M>>>,
    pub(crate) _direction: PhantomData<M>,
}

pub type ProtoWriter = MsgWriter<ServerMessage>;
pub type ClientWriter = MsgWriter<ClientMessage>;

impl<M> Clone for MsgWriter<M> {
    fn clone(&self) -> Self {
        Self {
            bulk_tx: self.bulk_tx.clone(),
            control_tx: self.control_tx.clone(),
            send_chunk_timeout: self.send_chunk_timeout,
            version: self.version,
            observer: self.observer.clone(),
            _direction: PhantomData,
        }
    }
}

impl<M> MsgWriter<M> {
    pub fn version(&self) -> u16 {
        self.version
    }

    pub fn with_observer(mut self, observer: Arc<dyn MsgObserver<M>>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub async fn wait_for_writer_task_end(&self) {
        self.control_tx.closed().await;
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn spy(send_chunk_timeout: Duration) -> (Self, mpsc::Receiver<Bytes>) {
        Self::spy_at_version(send_chunk_timeout, *PROTO_VERSIONS.end())
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn spy_at_version(
        send_chunk_timeout: Duration,
        version: u16,
    ) -> (Self, mpsc::Receiver<Bytes>) {
        let (control_tx, rx) = mpsc::channel(64);
        let writer = Self {
            bulk_tx: None,
            control_tx,
            send_chunk_timeout,
            version,
            observer: None,
            _direction: PhantomData,
        };
        (writer, rx)
    }
}

impl<M: WireMessage> MsgWriter<M> {
    pub fn encode(&self, msg: &M) -> Result<EncodedFrame<M>, SendError> {
        let bytes = encode(msg, self.version)?;
        trace!(msg = ?Redacted(msg), bytes = bytes.len(), "send message");
        if let Some(observer) = &self.observer {
            observer.observe(msg, bytes.len());
        }

        let job_id = self
            .bulk_tx
            .as_ref()
            .and_then(|bulk_tx| msg.job_id(&mut bulk_tx.job_ids_by_upload.lock()));
        Ok(EncodedFrame {
            bytes,
            bulk: msg.is_bulk(),
            is_job_result: msg.is_job_result(),
            job_id,
            _direction: PhantomData,
        })
    }

    pub async fn send_msg(&self, msg: &M) -> Result<(), SendError> {
        self.send_encoded(self.encode(msg)?).await
    }

    pub async fn send_encoded(&self, frame: EncodedFrame<M>) -> Result<(), SendError> {
        let EncodedFrame {
            bytes,
            bulk,
            is_job_result,
            job_id,
            ..
        } = frame;
        let timeout = self.send_chunk_timeout;
        let queued = match &self.bulk_tx {
            Some(bulk_tx) if bulk => {
                let send = bulk_tx.send(job_id, is_job_result, bytes);
                bulk_tx.send_with_stall_timeout(timeout, send).await
            }
            _ => {
                let lane = &self.control_tx;
                match tokio::time::timeout(timeout, lane.send(bytes)).await {
                    Ok(Ok(())) => {
                        GAUGES
                            .control_lane_peak
                            .observe(fill_permille(lane.capacity(), lane.max_capacity()));
                        Ok(())
                    }
                    Ok(Err(_)) => Err(SendError::Closed),
                    Err(_) => Err(SendError::Stalled),
                }
            }
        };
        if queued == Err(SendError::Stalled) {
            let lane_name = if bulk { "bulk" } else { "control" };
            STATS.record(metric::PROTO_SEND_STALLS, lane_name, 1.0);
            warn!(
                timeout_secs = timeout.as_secs(),
                bulk,
                "{}",
                SendError::Stalled
            );
        }
        queued
    }
}

pub(crate) struct WriterLanes {
    control: mpsc::Receiver<Bytes>,
    bulk: BulkReceiver,
    control_open: bool,
    bulk_open: bool,
}

impl WriterLanes {
    fn new(control: mpsc::Receiver<Bytes>, bulk: BulkReceiver) -> Self {
        Self {
            control,
            bulk,
            control_open: true,
            bulk_open: true,
        }
    }

    /// A batch is never mixing lanes. The writer task is flushing only after feeding the whole
    /// batch. A bulk chunk blocked mid-feed would strand a reply queued in front of it.
    pub(crate) async fn next_batch(&mut self, batch: &mut Vec<Bytes>) -> bool {
        loop {
            if !self.control_open && !self.bulk_open {
                return false;
            }
            for lane in [Lane::Control, Lane::Bulk] {
                self.drain_ready(lane, batch);
                if !batch.is_empty() {
                    return true;
                }
            }
            if !self.control_open && !self.bulk_open {
                return false;
            }
            let (lane, woke) = tokio::select! {
                biased;
                m = self.control.recv(), if self.control_open => (Lane::Control, m),
                m = self.bulk.recv(), if self.bulk_open => (Lane::Bulk, m.map(|frame| frame.bytes)),
            };
            match woke {
                Some(bytes) => {
                    batch.push(bytes);
                    self.drain_ready(lane, batch);
                    return true;
                }
                None => self.close(lane),
            }
        }
    }

    fn drain_ready(&mut self, lane: Lane, batch: &mut Vec<Bytes>) {
        if !self.is_open(lane) {
            return;
        }
        let mut bytes: usize = batch.iter().map(Bytes::len).sum();
        let mut disconnected = false;
        while !batch_full(lane, batch.len(), bytes) {
            let next = match lane {
                Lane::Control => self.control.try_recv(),
                Lane::Bulk => self.bulk.try_recv().map(|frame| frame.bytes),
            };
            match next {
                Ok(msg) => {
                    bytes += msg.len();
                    batch.push(msg);
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected {
            self.close(lane);
        }
    }

    fn is_open(&self, lane: Lane) -> bool {
        match lane {
            Lane::Control => self.control_open,
            Lane::Bulk => self.bulk_open,
        }
    }

    fn close(&mut self, lane: Lane) {
        match lane {
            Lane::Control => self.control_open = false,
            Lane::Bulk => self.bulk_open = false,
        }
    }
}

fn batch_full(lane: Lane, count: usize, bytes: usize) -> bool {
    match lane {
        Lane::Control => count >= WRITE_BATCH || bytes >= CONTROL_BATCH_BYTES,
        Lane::Bulk => count >= WRITE_BATCH || bytes >= BULK_BATCH_BYTES,
    }
}

#[derive(Clone, Copy)]
enum Lane {
    Control,
    Bulk,
}

async fn write_frame_batches_to_sink<S, T>(
    mut lanes: WriterLanes,
    mut sink: S,
    frame: fn(Bytes) -> T,
    outgoing_frame_accept_timeout: Option<Duration>,
) where
    S: Sink<T> + Unpin,
    S::Error: std::fmt::Display,
{
    let mut batch = Vec::with_capacity(WRITE_BATCH);
    while lanes.next_batch(&mut batch).await {
        let deadline = outgoing_frame_accept_timeout
            .map(|per_chunk| send_timeout_for_batch(per_chunk, &batch));
        let write = write_frame_batch_to_sink_and_flush(&mut sink, &mut batch, frame);
        let written = match deadline {
            Some(deadline) => tokio::time::timeout(deadline, write).await,
            None => Ok(write.await),
        };
        match written {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                debug!(error = %e, "Writer task for WS: send failed. The task stopped.");
                return;
            }
            Err(_) => {
                warn!("Close WebSocket. Peer did not accept sent frames in time.");
                return;
            }
        }
    }
}

async fn write_frame_batch_to_sink_and_flush<S, T>(
    sink: &mut S,
    batch: &mut Vec<Bytes>,
    frame: fn(Bytes) -> T,
) -> Result<(), S::Error>
where
    S: Sink<T> + Unpin,
{
    for bytes in batch.iter().cloned() {
        sink.feed(frame(bytes)).await?;
    }
    sink.flush().await?;
    batch.clear();
    Ok(())
}

/// The deadline can grow with batch size, so peers that read at least one 512 KiB chunk per send timeout can keep the connection.
fn send_timeout_for_batch(per_chunk: Duration, batch: &[Bytes]) -> Duration {
    send_timeout_for_bytes(per_chunk, batch.iter().map(Bytes::len).sum())
}

fn send_timeout_for_bytes(per_chunk: Duration, bytes: usize) -> Duration {
    let chunks = u32::try_from(bytes.div_ceil(BULK_CHUNK_SIZE).max(1)).unwrap_or(u32::MAX);
    per_chunk.saturating_mul(chunks)
}

pub async fn recv_client_msg(reader: &mut ProtoReader) -> Option<ClientMessage> {
    reader.recv().await
}

pub async fn send_server_msg(writer: &ProtoWriter, msg: &ServerMessage) -> Result<(), SendError> {
    writer.send_msg(msg).await
}

pub async fn send_error(writer: &ProtoWriter, code: u16, message: String) {
    let _ = writer
        .send_msg(&ServerMessage::Error { code, message })
        .await;
}

pub async fn recv_server_msg(socket: &mut ProtoSocket) -> anyhow::Result<ServerMessage> {
    socket
        .recv_server_msg()
        .await
        .ok_or_else(|| anyhow::anyhow!("connection closed before next ServerMessage"))
}

pub async fn send_client_msg(socket: &mut ProtoSocket, msg: &ClientMessage) -> anyhow::Result<()> {
    socket
        .send_client_msg(msg)
        .await
        .map_err(|_| anyhow::anyhow!("failed to send ClientMessage"))
}

pub fn accept_tungstenite(
    ws: tokio_tungstenite::WebSocketStream<MaybeTlsStream<TcpStream>>,
) -> ProtoSocket {
    ProtoSocket::tungstenite(ws)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bulk(bytes: usize) -> Bytes {
        Bytes::from(vec![0xbb; bytes])
    }

    #[tokio::test]
    async fn a_bulk_batch_stops_at_the_byte_cap() {
        let (bulk_tx, bulk_rx) = BulkLaneSender::new();
        let (prio_tx, prio_rx) = mpsc::channel::<Bytes>(WRITER_QUEUE_DEPTH);
        let mut lanes = WriterLanes::new(prio_rx, bulk_rx);
        for _ in 0..8 {
            bulk_tx.send(None, false, bulk(100 * 1024)).await.unwrap();
        }
        prio_tx.send(Bytes::from_static(&[0xff])).await.unwrap();

        let mut batch = Vec::new();
        assert!(lanes.next_batch(&mut batch).await);
        assert_eq!(batch, vec![Bytes::from_static(&[0xff])]);

        batch.clear();
        assert!(lanes.next_batch(&mut batch).await);
        assert_eq!(
            batch.len(),
            3,
            "100 KiB messages fill a 256 KiB batch at three"
        );

        prio_tx.send(Bytes::from_static(&[0xee])).await.unwrap();
        batch.clear();
        assert!(lanes.next_batch(&mut batch).await);
        assert_eq!(
            batch,
            vec![Bytes::from_static(&[0xee])],
            "control overtakes the five bulk messages still queued"
        );
    }

    #[tokio::test]
    async fn an_oversized_bulk_message_is_admitted_alone() {
        let (bulk_tx, bulk_rx) = BulkLaneSender::new();
        let (_prio_tx, prio_rx) = mpsc::channel::<Bytes>(WRITER_QUEUE_DEPTH);
        let mut lanes = WriterLanes::new(prio_rx, bulk_rx);
        bulk_tx
            .send(None, false, bulk(BULK_CHUNK_SIZE))
            .await
            .unwrap();
        bulk_tx
            .send(None, false, bulk(BULK_CHUNK_SIZE))
            .await
            .unwrap();

        let mut batch = Vec::new();
        assert!(lanes.next_batch(&mut batch).await);
        assert_eq!(batch.len(), 1);
    }

    #[tokio::test]
    async fn a_control_batch_stops_at_the_byte_cap() {
        let (control_tx, control_rx) = mpsc::channel::<Bytes>(CONTROL_QUEUE_DEPTH);
        let (_bulk_tx, bulk_rx) = BulkLaneSender::new();
        let mut lanes = WriterLanes::new(control_rx, bulk_rx);
        for _ in 0..3 {
            control_tx
                .send(bulk(CONTROL_BATCH_BYTES / 2 + 1))
                .await
                .unwrap();
        }

        let mut batch = Vec::new();
        assert!(lanes.next_batch(&mut batch).await);
        assert_eq!(batch.len(), 2);

        batch.clear();
        assert!(lanes.next_batch(&mut batch).await);
        assert_eq!(batch.len(), 1);
    }

    #[test]
    fn the_bulk_batch_cap_fits_in_a_chunk() {
        const { assert!(BULK_BATCH_BYTES <= BULK_CHUNK_SIZE) };
    }

    #[test]
    fn upload_bytes_ride_bulk_and_the_handshake_rides_control() {
        assert!(
            ClientMessage::UploadChunk {
                request_id: 1,
                data: Bytes::from_static(&[0; 8]),
                offset: 0,
                is_final: false,
            }
            .is_bulk()
        );
        assert!(
            !ClientMessage::UploadRequest {
                job_id: "build:1".into(),
                assignment_id: String::new(),
                built_before_input_confirmation: false,
                request_id: 1,
                object: crate::types::UploadObject::Nar {
                    store_path: "/nix/store/aaa-foo".into()
                },
                size: 1,
            }
            .is_bulk()
        );
        assert!(!ClientMessage::UploadCancel { request_id: 1 }.is_bulk());
        assert!(
            !ServerMessage::UploadGrant {
                request_id: 1,
                target: crate::types::GrantTarget::Skip,
            }
            .is_bulk()
        );
    }

    fn nar_chunk(offset: u64) -> ServerMessage {
        ServerMessage::NarPush {
            job_id: "build:1".into(),
            store_path: "/nix/store/aaa-foo".into(),
            data: Bytes::from_static(&[0; 8]),
            offset,
            is_final: false,
        }
    }

    fn cache_reply() -> ServerMessage {
        ServerMessage::CacheStatus {
            query_id: "q1".into(),
            cached: Vec::new(),
        }
    }

    #[test]
    fn bulk_transfers_and_control_plane_take_different_lanes() {
        assert!(nar_chunk(0).is_bulk());
        assert!(
            ServerMessage::NarStreamHeader {
                job_id: "build:1".into(),
                store_path: "/nix/store/aaa-foo".into(),
                total_bytes: 1,
                stream_token: "t".into(),
            }
            .is_bulk()
        );
        assert!(!cache_reply().is_bulk());
        assert!(
            !ServerMessage::CacheError {
                query_id: "q1".into(),
                message: "boom".into(),
                answer_too_large: false,
            }
            .is_bulk()
        );
    }

    #[test]
    fn a_job_end_rides_behind_its_log_chunks() {
        assert!(
            ClientMessage::JobCompleted {
                job_id: "build:1".into(),
                assignment_id: "dispatch-1".into(),
                spans: Vec::new(),
                elapsed_ms: 0,
            }
            .is_bulk()
        );
        assert!(
            ClientMessage::JobFailed {
                job_id: "build:1".into(),
                assignment_id: "dispatch-1".into(),
                error: "builder failed".into(),
                kind: crate::types::BuildFailureKind::Permanent,
                missing_paths: Vec::new(),
                spans: Vec::new(),
                elapsed_ms: 0,
                metrics: None,
            }
            .is_bulk()
        );
    }

    #[test]
    fn the_files_of_an_output_ride_the_bulk_lane_and_its_hashes_the_control_lane() {
        let update = |result| ClientMessage::JobUpdate {
            job_id: "compute:1".into(),
            assignment_id: "dispatch-1".into(),
            update: JobUpdateKind::StepResult(result),
            update_number: 0,
        };

        assert!(update(StepResult::OutputFiles(Vec::new())).is_bulk());
        assert!(!update(StepResult::OutputHashes(Vec::new())).is_bulk());
    }

    #[test]
    fn eval_result_and_finished_shard_request_ride_bulk_lane() {
        assert!(
            ClientMessage::JobUpdate {
                job_id: "eval:1".into(),
                assignment_id: "dispatch-1".into(),
                update: crate::types::JobUpdateKind::EvalResult {
                    derivations: Vec::new(),
                    warnings: Vec::new(),
                    errors: Vec::new(),
                },
                update_number: 0,
            }
            .is_bulk()
        );
        assert!(
            ClientMessage::JobUpdate {
                job_id: "eval:1".into(),
                assignment_id: "dispatch-1".into(),
                update: crate::types::JobUpdateKind::SbomEvalReport(Vec::new()),
                update_number: 0,
            }
            .is_bulk()
        );
        for (update_number, keeps_order_of_job) in [(0, false), (1, true)] {
            let update = ClientMessage::JobUpdate {
                job_id: "eval:1".into(),
                assignment_id: "dispatch-1".into(),
                update: crate::types::JobUpdateKind::EvaluatingDerivations,
                update_number,
            };
            assert_eq!(update.is_bulk(), keeps_order_of_job);
        }
        assert!(
            ClientMessage::EvalShardRequest {
                job_id: "eval:1".into(),
                have_source: true,
                finished: Some(crate::types::FinishedShard {
                    id: "shard:1".into(),
                    deferred: Vec::new(),
                }),
                held: Vec::new(),
            }
            .is_bulk()
        );
        assert!(
            !ClientMessage::EvalShardRequest {
                job_id: "eval:1".into(),
                have_source: true,
                finished: None,
                held: Vec::new(),
            }
            .is_bulk()
        );
    }

    #[test]
    fn ifd_import_request_follows_eval_result_on_bulk_lane() {
        assert!(
            ClientMessage::ImportRequest {
                job_id: "eval:1".into(),
                request_id: "import-1".into(),
                drv_paths: Vec::new(),
            }
            .is_bulk()
        );
    }

    #[tokio::test]
    async fn a_cache_reply_overtakes_nar_chunks_already_queued() {
        let (bulk_tx, bulk_rx) = BulkLaneSender::new();
        let (prio_tx, prio_rx) = mpsc::channel::<Bytes>(WRITER_QUEUE_DEPTH);
        let mut lanes = WriterLanes::new(prio_rx, bulk_rx);

        for i in 0..8u8 {
            bulk_tx
                .send(None, false, Bytes::from(vec![i]))
                .await
                .unwrap();
        }
        prio_tx.send(Bytes::from_static(&[0xff])).await.unwrap();

        let mut batch = Vec::new();
        assert!(lanes.next_batch(&mut batch).await);
        assert_eq!(
            batch,
            vec![Bytes::from_static(&[0xff])],
            "the control lane must drain before queued bulk chunks, and must not \
             share a batch with them: the writer flushes only after feeding the \
             whole batch, so a chunk blocking mid-feed would strand the reply"
        );

        batch.clear();
        assert!(lanes.next_batch(&mut batch).await);
        assert_eq!(
            batch,
            (0..8u8).map(|i| Bytes::from(vec![i])).collect::<Vec<_>>(),
            "the bulk chunks follow in order, none dropped"
        );
    }

    #[tokio::test]
    async fn bulk_still_drains_and_the_writer_stops_when_both_lanes_close() {
        let (bulk_tx, bulk_rx) = BulkLaneSender::new();
        let (prio_tx, prio_rx) = mpsc::channel::<Bytes>(WRITER_QUEUE_DEPTH);
        let mut lanes = WriterLanes::new(prio_rx, bulk_rx);

        bulk_tx
            .send(None, false, Bytes::from_static(&[1]))
            .await
            .unwrap();
        bulk_tx
            .send(None, false, Bytes::from_static(&[2]))
            .await
            .unwrap();
        drop(bulk_tx);
        drop(prio_tx);

        let mut batch = Vec::new();
        assert!(lanes.next_batch(&mut batch).await);
        assert_eq!(
            batch,
            vec![Bytes::from_static(&[1]), Bytes::from_static(&[2])]
        );

        batch.clear();
        assert!(
            !lanes.next_batch(&mut batch).await,
            "both lanes closed and drained ends the writer task"
        );
    }

    #[tokio::test]
    async fn a_writer_that_never_sent_anything_stops_cleanly() {
        let (bulk_tx, bulk_rx) = BulkLaneSender::new();
        let (prio_tx, prio_rx) = mpsc::channel::<Bytes>(WRITER_QUEUE_DEPTH);
        let mut lanes = WriterLanes::new(prio_rx, bulk_rx);
        drop(bulk_tx);
        drop(prio_tx);

        let mut batch = Vec::new();
        assert!(!lanes.next_batch(&mut batch).await);
        assert!(batch.is_empty());
    }

    #[test]
    fn a_full_cache_query_and_its_worst_case_reply_stay_inflight_safe() {
        use crate::messages::{CACHE_QUERY_MAX_PATHS, CachedPath};

        let paths: Vec<String> = (0..CACHE_QUERY_MAX_PATHS)
            .map(|i| format!("/nix/store/{:0>32}-some-package-name-1.2.3-{i}", i))
            .collect();

        let query = ClientMessage::CacheQuery {
            job_id: "eval:019fcd73-aa63-7a41-b51c-05ed673c6d1f".to_owned(),
            query_id: "6c1a5e2c-0f52-4f9e-9a0e-2f1b7c4d8e90".to_owned(),
            paths: paths.clone(),
            mode: crate::types::QueryMode::Push,
            nar_sizes: vec![Some(u64::MAX); paths.len()],
            external: false,
        };

        let cached: Vec<CachedPath> = paths
            .iter()
            .map(|p| CachedPath {
                path: p.clone(),
                cached: false,
                file_size: Some(1),
                nar_size: Some(1),
                url: Some(format!("https://s3.example.com{p}?{}", "x".repeat(512)).into()),
                nar_hash: Some(format!("sha256:{}", "y".repeat(52))),
                file_hash: Some(format!("sha256:{}", "z".repeat(52))),
                references: None,
                signatures: None,
                deriver: None,
                ca: None,
            })
            .collect();
        let reply = ServerMessage::CacheStatus {
            query_id: "6c1a5e2c-0f52-4f9e-9a0e-2f1b7c4d8e90".to_owned(),
            cached,
        };

        let newest = *PROTO_VERSIONS.end();
        let query_bytes = encode(&query, newest).expect("query encodes").len();
        let reply_bytes = encode(&reply, newest).expect("reply encodes").len();
        assert!(
            query_bytes <= SAFE_INFLIGHT_MESSAGE_SIZE,
            "CacheQuery of {CACHE_QUERY_MAX_PATHS} paths encodes to {query_bytes} bytes"
        );
        assert!(
            reply_bytes <= SAFE_INFLIGHT_MESSAGE_SIZE,
            "worst-case CacheStatus encodes to {reply_bytes} bytes"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_writer_task_ends_after_deadline_and_drops_queues_when_sink_never_accepts_frame() {
        let (control_tx, control_rx) = mpsc::channel::<Bytes>(CONTROL_QUEUE_DEPTH);
        let (bulk_tx, bulk_rx) = BulkLaneSender::new();
        let never_accepts = Box::pin(futures::sink::unfold((), |(), _: Bytes| {
            std::future::pending::<Result<(), std::convert::Infallible>>()
        }));
        let accept_timeout = Duration::from_secs(30);
        let mut writer_task = tokio::task::JoinSet::new();
        writer_task.spawn(write_frame_batches_to_sink(
            WriterLanes::new(control_rx, bulk_rx),
            never_accepts,
            std::convert::identity,
            Some(accept_timeout),
        ));
        control_tx.send(Bytes::from_static(&[1])).await.unwrap();
        bulk_tx
            .send(None, false, bulk(BULK_CHUNK_SIZE))
            .await
            .unwrap();

        assert!(
            tokio::time::timeout(accept_timeout * 2, writer_task.join_next())
                .await
                .is_ok(),
            "Each writer task can exit at the deadline when no frames reach the peer."
        );
        assert!(
            control_tx.is_closed()
                && bulk_tx.send(None, false, bulk(1)).await == Err(SendError::Closed),
            "The writer task ended and dropped both queues. The session can then detect that the writer has exited."
        );
    }

    #[tokio::test(start_paused = true)]
    async fn slow_sink_within_deadline_receives_every_frame_including_2_mib_frame() {
        let (control_tx, control_rx) = mpsc::channel::<Bytes>(CONTROL_QUEUE_DEPTH);
        let (bulk_tx, bulk_rx) = BulkLaneSender::new();
        let accept_timeout = Duration::from_secs(30);
        let received = Arc::new(std::sync::Mutex::new(Vec::new()));
        let slow_sink = Box::pin(futures::sink::unfold(
            Arc::clone(&received),
            |received, frame: Bytes| async move {
                let chunks = u32::try_from(frame.len().div_ceil(BULK_CHUNK_SIZE)).unwrap();
                tokio::time::sleep(Duration::from_secs(25) * chunks).await;
                received.lock().unwrap().push(frame.len());
                Ok::<_, std::convert::Infallible>(received)
            },
        ));
        control_tx.send(bulk(4 * BULK_CHUNK_SIZE)).await.unwrap();
        for _ in 0..3 {
            bulk_tx
                .send(None, false, bulk(BULK_CHUNK_SIZE))
                .await
                .unwrap();
        }
        drop((control_tx, bulk_tx));

        tokio::time::timeout(
            Duration::from_secs(600),
            write_frame_batches_to_sink(
                WriterLanes::new(control_rx, bulk_rx),
                slow_sink,
                std::convert::identity,
                Some(accept_timeout),
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            *received.lock().unwrap(),
            [
                4 * BULK_CHUNK_SIZE,
                BULK_CHUNK_SIZE,
                BULK_CHUNK_SIZE,
                BULK_CHUNK_SIZE
            ],
            "Peers that accept all frames within their deadline receive all frames."
        );
    }
}

#[cfg(test)]
mod writer_tests {
    use super::*;
    use std::convert::Infallible;
    use std::time::Duration;
    use tokio::sync::{Semaphore, mpsc};
    use tokio::task::JoinSet;

    fn unwired_writer<M>(
        control_capacity: usize,
        timeout: Duration,
    ) -> (MsgWriter<M>, mpsc::Receiver<Bytes>, BulkReceiver) {
        let (bulk_tx, bulk_rx) = BulkLaneSender::new();
        let (control_tx, control_rx) = mpsc::channel::<Bytes>(control_capacity);
        (
            MsgWriter {
                bulk_tx: Some(bulk_tx),
                control_tx,
                send_chunk_timeout: timeout,
                version: *PROTO_VERSIONS.end(),
                observer: None,
                _direction: PhantomData,
            },
            control_rx,
            bulk_rx,
        )
    }

    fn stalls(label: &str) -> i64 {
        STATS
            .snapshot()
            .iter()
            .filter(|(k, _)| k.metric == metric::PROTO_SEND_STALLS && k.label == label)
            .map(|(_, a)| a.count)
            .sum()
    }

    fn bulk_message() -> ServerMessage {
        ServerMessage::NarPush {
            job_id: "j".into(),
            store_path: "/nix/store/x".into(),
            data: Bytes::from_static(&[0]),
            offset: 0,
            is_final: true,
        }
    }

    #[tokio::test]
    async fn a_queued_bulk_message_raises_the_lane_peak() {
        let (writer, _control_rx, _bulk_rx) = unwired_writer(1, Duration::from_secs(1));
        for _ in 0..WRITER_QUEUE_DEPTH / 2 {
            writer.send_msg(&bulk_message()).await.expect("send");
        }

        assert!(GAUGES.bulk_lane_peak.get() >= 500);
    }

    #[tokio::test(start_paused = true)]
    async fn send_msg_times_out_when_queue_is_full() {
        let (writer, _control_rx, _bulk_rx) = unwired_writer(1, Duration::from_secs(5));
        writer
            .control_tx
            .send(Bytes::from_static(&[1, 2, 3]))
            .await
            .unwrap();

        let msg = ServerMessage::Reject {
            code: 400,
            reason: "stalled".into(),
        };
        let before = stalls("control");
        assert_eq!(
            writer.send_msg(&msg).await,
            Err(SendError::Stalled),
            "send_msg must report a stall when the writer queue stays full past send_chunk_timeout",
        );
        assert!(stalls("control") > before);
    }

    #[tokio::test]
    async fn a_message_above_the_receive_limit_is_refused_and_the_next_one_is_sent() {
        let (writer, mut control_rx, _bulk_rx) = unwired_writer(2, Duration::from_secs(5));
        let reject = |bytes: usize| ServerMessage::Reject {
            code: 400,
            reason: "r".repeat(bytes),
        };

        assert!(matches!(
            writer.send_msg(&reject(MAX_PROTO_MESSAGE_SIZE)).await,
            Err(SendError::MessageTooLarge(bytes)) if bytes > MAX_PROTO_MESSAGE_SIZE
        ));
        assert!(control_rx.try_recv().is_err());

        writer.send_msg(&reject(8)).await.unwrap();
        assert!(control_rx.try_recv().is_ok());
    }

    fn job_completed(job_id: &str) -> ClientMessage {
        ClientMessage::JobCompleted {
            job_id: job_id.into(),
            assignment_id: "a".into(),
            spans: Vec::new(),
            elapsed_ms: 0,
        }
    }

    fn eval_result(job_id: &str) -> ClientMessage {
        ClientMessage::JobUpdate {
            job_id: job_id.into(),
            assignment_id: "a".into(),
            update: crate::types::JobUpdateKind::EvalResult {
                derivations: Vec::new(),
                warnings: Vec::new(),
                errors: Vec::new(),
            },
            update_number: 0,
        }
    }

    fn log_line(job_id: &str, line: &'static str) -> ClientMessage {
        ClientMessage::LogChunk {
            job_id: job_id.into(),
            data: Bytes::from_static(line.as_bytes()),
        }
    }

    fn upload_request(job_id: &str, request_id: u64) -> ClientMessage {
        ClientMessage::UploadRequest {
            job_id: job_id.into(),
            assignment_id: String::new(),
            built_before_input_confirmation: false,
            request_id,
            object: crate::types::UploadObject::Nar {
                store_path: "/nix/store/aaa-foo".into(),
            },
            size: 1,
        }
    }

    fn upload_chunk(request_id: u64, offset: u64) -> ClientMessage {
        ClientMessage::UploadChunk {
            request_id,
            data: Bytes::from_static(&[1]),
            offset,
            is_final: false,
        }
    }

    async fn written_order(sent: &[ClientMessage]) -> Vec<ClientMessage> {
        let (writer, control_rx, bulk_rx) =
            unwired_writer(WRITER_QUEUE_DEPTH, Duration::from_secs(5));
        for msg in sent {
            writer.send_msg(msg).await.expect("the queue has room");
        }
        drop(writer);

        let mut lanes = WriterLanes::new(control_rx, bulk_rx);
        let (mut written, mut batch) = (Vec::new(), Vec::new());
        while lanes.next_batch(&mut batch).await {
            written.extend(batch.drain(..).map(|bytes| {
                codec::from_bytes::<ClientMessage>(bytes, *PROTO_VERSIONS.end()).expect("decodes")
            }));
        }
        written
    }

    #[tokio::test]
    async fn a_resumed_download_and_its_later_cancel_keep_their_order_before_large_messages() {
        let (job_id, store_path) = ("early:1".to_owned(), "/nix/store/aaa-foo".to_owned());
        let resume = ClientMessage::NarRequestResume {
            job_id: job_id.clone(),
            store_path: store_path.clone(),
            received_bytes: 1,
            stream_token: "t".into(),
        };
        let cancel = ClientMessage::CancelNarTransfer { job_id, store_path };
        let mut sent = vec![upload_request("build", 1)];
        sent.extend((0..8).map(|offset| upload_chunk(1, offset)));
        sent.extend([resume.clone(), cancel.clone()]);

        let written = written_order(&sent).await;

        assert_eq!(written[..3], [upload_request("build", 1), resume, cancel]);
        assert_eq!(written.len(), sent.len());
    }

    #[tokio::test]
    async fn job_results_overtake_logs_and_uploads_of_another_job() {
        let sent = [
            upload_request("noisy", 1),
            log_line("noisy", "one"),
            upload_chunk(1, 0),
            log_line("noisy", "two"),
            eval_result("eval"),
            job_completed("fast"),
        ];

        assert_eq!(
            written_order(&sent).await,
            [
                upload_request("noisy", 1),
                eval_result("eval"),
                job_completed("fast"),
                log_line("noisy", "one"),
                upload_chunk(1, 0),
                log_line("noisy", "two"),
            ]
        );
    }

    #[tokio::test]
    async fn a_completed_job_stays_behind_its_own_logs_and_uploads() {
        let sent = [
            upload_request("noisy", 1),
            upload_request("own", 2),
            log_line("noisy", "one"),
            log_line("own", "first"),
            upload_chunk(1, 0),
            upload_chunk(2, 0),
            log_line("own", "last"),
            job_completed("own"),
            log_line("noisy", "two"),
        ];

        assert_eq!(
            written_order(&sent).await[2..],
            [
                log_line("own", "first"),
                upload_chunk(2, 0),
                log_line("own", "last"),
                job_completed("own"),
                log_line("noisy", "one"),
                upload_chunk(1, 0),
                log_line("noisy", "two"),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_queue_full_of_logs_accepts_the_completion_of_another_job() {
        let (writer, _control_rx, _bulk_rx) =
            unwired_writer(WRITER_QUEUE_DEPTH, Duration::from_secs(5));
        for _ in 0..WRITER_QUEUE_DEPTH {
            writer.send_msg(&log_line("noisy", "x")).await.unwrap();
        }

        assert_eq!(
            writer.send_msg(&log_line("noisy", "x")).await,
            Err(SendError::Stalled)
        );
        assert_eq!(writer.send_msg(&job_completed("fast")).await, Ok(()));
    }

    async fn failed_sends_over_slow_link(megabits_per_second: u64, jobs: usize) -> (usize, usize) {
        const OPEN_GROUPS_PER_JOB: usize = 4;
        const SERVES_PER_CONNECTION: usize = 32;
        const LARGE_NAR_CHUNKS: usize = 20;

        let (writer, control_rx, bulk_rx) = unwired_writer(8, Duration::from_secs(30));
        let link = Box::pin(futures::sink::unfold(
            (),
            move |(), frame: Bytes| async move {
                let bits = frame.len() as u64 * 8;
                tokio::time::sleep(Duration::from_micros(bits / megabits_per_second)).await;
                Ok::<_, Infallible>(())
            },
        ));
        let mut writer_task = JoinSet::new();
        writer_task.spawn(write_frame_batches_to_sink(
            WriterLanes::new(control_rx, bulk_rx),
            link,
            std::convert::identity,
            None,
        ));

        let serves = Semaphore::new(SERVES_PER_CONNECTION);
        let full_group = Bytes::from(vec![7; 4 * 1024 * 1024 - 1024]);
        let groups = (0..jobs * OPEN_GROUPS_PER_JOB).map(|group| {
            let message = ServerMessage::NarBatch {
                job_id: format!("job-{}", group % jobs),
                nars: vec![crate::messages::CompressedNar {
                    store_path: "/nix/store/x".into(),
                    data: full_group.clone(),
                }],
                request_id: group as u64,
            };
            let (writer, serves) = (&writer, &serves);
            async move {
                let _serve = serves.acquire().await.unwrap();
                writer.send_msg(&message).await.is_err()
            }
        });
        let large_nar = async {
            let mut failed = 0;
            for chunk in 0..LARGE_NAR_CHUNKS {
                let message = ServerMessage::NarPush {
                    job_id: "large".into(),
                    store_path: "/nix/store/large".into(),
                    data: full_group.slice(..BULK_CHUNK_SIZE),
                    offset: (chunk * BULK_CHUNK_SIZE) as u64,
                    is_final: chunk + 1 == LARGE_NAR_CHUNKS,
                };
                failed += usize::from(writer.send_msg(&message).await.is_err());
            }
            failed
        };
        let (groups, failed_chunks) = tokio::join!(futures::future::join_all(groups), large_nar);
        (
            groups.into_iter().filter(|failed| *failed).count(),
            failed_chunks,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_link_loses_no_nar_while_it_keeps_sending() {
        for (megabits_per_second, jobs) in [(1, 16), (5, 8), (10, 16), (20, 16), (50, 16)] {
            assert_eq!(
                failed_sends_over_slow_link(megabits_per_second, jobs).await,
                (0, 0),
                "{megabits_per_second} Mbit/s with {jobs} jobs"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn logs_get_through_while_an_evaluation_always_has_a_result_waiting() {
        let (writer, _control_rx, mut bulk_rx) =
            unwired_writer(WRITER_QUEUE_DEPTH, Duration::from_secs(5));
        for _ in 0..WRITER_QUEUE_DEPTH {
            writer.send_msg(&log_line("build", "x")).await.unwrap();
        }
        writer.send_msg(&eval_result("eval")).await.unwrap();
        let evaluation = async {
            for _ in 0..2 * WRITER_QUEUE_DEPTH {
                writer.send_msg(&eval_result("eval")).await.unwrap();
                drop(bulk_rx.try_recv().unwrap());
                tokio::task::yield_now().await;
            }
        };

        let last = log_line("build", "last");
        let (log_sent, ()) = tokio::join!(writer.send_msg(&last), evaluation);
        assert_eq!(log_sent, Ok(()));
    }

    #[tokio::test]
    async fn the_final_report_of_a_job_ends_the_tracking_of_its_uploads() {
        let (writer, _control_rx, _bulk_rx) =
            unwired_writer(WRITER_QUEUE_DEPTH, Duration::from_secs(5));
        for (job_id, request_id) in [("done", 1), ("running", 2), ("done", 3)] {
            let request = upload_request(job_id, request_id);
            writer.send_msg(&request).await.unwrap();
        }

        writer.send_msg(&job_completed("done")).await.unwrap();

        let bulk_tx = writer.bulk_tx.as_ref().unwrap();
        assert_eq!(
            *bulk_tx.job_ids_by_upload.lock(),
            HashMap::from([(2, "running".to_owned())])
        );
    }

    #[tokio::test]
    async fn send_msg_succeeds_when_queue_has_room() {
        let (writer, mut control_rx, _bulk_rx) = unwired_writer(2, Duration::from_secs(5));
        let msg = ServerMessage::Reject {
            code: 200,
            reason: "ok".into(),
        };
        writer.send_msg(&msg).await.expect("queue had room");
        let bytes = control_rx.try_recv().expect("byte buffer enqueued");
        assert!(!bytes.is_empty(), "serialised message should be non-empty");
    }

    fn control_message_at_least_bytes(bytes: usize) -> ServerMessage {
        ServerMessage::Error {
            code: 400,
            message: "x".repeat(bytes),
        }
    }

    async fn send_frames_with_permits(writer: &ProtoWriter, count: usize) -> Arc<Semaphore> {
        let permits = Arc::new(Semaphore::new(count));
        for _ in 0..count {
            let permit = Arc::clone(&permits).try_acquire_owned().unwrap();
            let frame = writer.encode(&control_message_at_least_bytes(1)).unwrap();
            writer.send_encoded(frame.attach(permit)).await.unwrap();
        }
        permits
    }

    #[tokio::test]
    async fn an_attached_value_does_not_change_the_sent_bytes() {
        let (writer, mut control_rx, mut bulk_rx) = unwired_writer(2, Duration::from_secs(5));
        for msg in [control_message_at_least_bytes(8), bulk_message()] {
            writer.send_msg(&msg).await.unwrap();
            let frame = writer.encode(&msg).unwrap();
            writer.send_encoded(frame.attach([1u8; 4])).await.unwrap();
        }

        assert_eq!(
            control_rx.try_recv().unwrap(),
            control_rx.try_recv().unwrap()
        );
        assert_eq!(
            bulk_rx.try_recv().unwrap().bytes,
            bulk_rx.try_recv().unwrap().bytes
        );
    }

    #[tokio::test(start_paused = true)]
    async fn attached_values_are_held_until_their_batch_was_flushed() {
        let (writer, control_rx, bulk_rx) = unwired_writer(8, Duration::from_secs(5));
        let accepted = Arc::new(Semaphore::new(0));
        let sink_that_copies_frames = Box::pin(futures::sink::unfold(
            Arc::clone(&accepted),
            |accepted, frame: Bytes| {
                drop(frame);
                async move {
                    accepted.acquire().await.unwrap().forget();
                    Ok::<_, Infallible>(accepted)
                }
            },
        ));
        let permits = Arc::new(Semaphore::new(3));
        for bytes in [CONTROL_BATCH_BYTES, 1, 1] {
            let permit = Arc::clone(&permits).try_acquire_owned().unwrap();
            let frame = writer
                .encode(&control_message_at_least_bytes(bytes))
                .unwrap();
            writer.send_encoded(frame.attach(permit)).await.unwrap();
        }
        let mut writer_task = JoinSet::new();
        writer_task.spawn(write_frame_batches_to_sink(
            WriterLanes::new(control_rx, bulk_rx),
            sink_that_copies_frames,
            std::convert::identity,
            None,
        ));

        for free_permits in [0, 1, 1, 3] {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(permits.available_permits(), free_permits);
            accepted.add_permits(1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn attached_values_are_freed_when_the_writer_task_ends() {
        const FRAMES: usize = WRITE_BATCH + 8;
        let never_accepts = || {
            Box::pin(futures::sink::unfold((), |(), _: Bytes| {
                std::future::pending::<Result<(), Infallible>>()
            }))
        };
        let fails = Box::pin(futures::sink::unfold((), |(), _: Bytes| async {
            Err::<(), _>("connection reset")
        }));
        let mut writer_task = JoinSet::new();

        let (writer, control_rx, bulk_rx) = unwired_writer(FRAMES, Duration::from_secs(5));
        let permits = send_frames_with_permits(&writer, FRAMES).await;
        writer_task.spawn(write_frame_batches_to_sink(
            WriterLanes::new(control_rx, bulk_rx),
            fails,
            std::convert::identity,
            None,
        ));
        writer_task.join_next().await.unwrap().unwrap();
        assert_eq!(permits.available_permits(), FRAMES, "sink error");

        let (writer, control_rx, bulk_rx) = unwired_writer(FRAMES, Duration::from_secs(5));
        let permits = send_frames_with_permits(&writer, FRAMES).await;
        writer_task.spawn(write_frame_batches_to_sink(
            WriterLanes::new(control_rx, bulk_rx),
            never_accepts(),
            std::convert::identity,
            Some(Duration::from_secs(30)),
        ));
        tokio::time::sleep(Duration::from_secs(29)).await;
        assert_eq!(permits.available_permits(), 0);
        writer_task.join_next().await.unwrap().unwrap();
        assert_eq!(permits.available_permits(), FRAMES, "deadline");

        let (writer, control_rx, bulk_rx) = unwired_writer(FRAMES, Duration::from_secs(5));
        let permits = send_frames_with_permits(&writer, FRAMES).await;
        writer_task.spawn(write_frame_batches_to_sink(
            WriterLanes::new(control_rx, bulk_rx),
            never_accepts(),
            std::convert::identity,
            None,
        ));
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(permits.available_permits(), 0);
        writer_task.shutdown().await;
        assert_eq!(permits.available_permits(), FRAMES, "aborted task");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_frame_frees_its_attached_value() {
        let (writer, control_rx, _bulk_rx) = unwired_writer(1, Duration::from_secs(5));
        let _queued = send_frames_with_permits(&writer, 1).await;
        let permits = Arc::new(Semaphore::new(1));
        let frame = || {
            let permit = Arc::clone(&permits).try_acquire_owned().unwrap();
            let frame = writer.encode(&control_message_at_least_bytes(1)).unwrap();
            frame.attach(permit)
        };

        assert_eq!(writer.send_encoded(frame()).await, Err(SendError::Stalled));
        assert_eq!(permits.available_permits(), 1);

        drop(control_rx);
        assert_eq!(writer.send_encoded(frame()).await, Err(SendError::Closed));
        assert_eq!(permits.available_permits(), 1);
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::*;

    #[test]
    fn a_traced_handshake_message_never_shows_its_tokens() {
        let authenticate = ServerMessage::Authenticate {
            worker_id: "w1".into(),
            tokens: vec![("p1".into(), "s3cret".into())],
        };
        let response = ClientMessage::AuthResponse {
            tokens: vec![("p1".into(), "s3cret".into())],
        };

        assert!(!format!("{:?}", Redacted(&authenticate)).contains("s3cret"));
        assert!(!format!("{:?}", Redacted(&response)).contains("s3cret"));
        assert!(format!("{:?}", Redacted(&ServerMessage::Draining)).contains("Draining"));
    }
}

#[cfg(test)]
mod first_message_tests {
    use super::*;
    use crate::messages::GradientCapabilities;

    fn first_message_of<M: WireMessage>(msg: &M) -> Option<FirstMessage> {
        let newest = *PROTO_VERSIONS.end();
        first_message(encode(msg, newest).expect("encodes"), newest)
    }

    #[test]
    fn a_worker_greeting_and_a_server_authenticate_are_told_apart() {
        let greeting = ClientMessage::InitConnection {
            capabilities: GradientCapabilities::default(),
            id: "w1".into(),
        };
        let authenticate = ServerMessage::Authenticate {
            worker_id: "w1".into(),
            tokens: vec![("p1".into(), "s3cret".into())],
        };

        assert!(matches!(
            first_message_of(&greeting),
            Some(FirstMessage::Worker(ClientMessage::InitConnection { .. }))
        ));
        assert!(matches!(
            first_message_of(&authenticate),
            Some(FirstMessage::Server(ServerMessage::Authenticate { .. }))
        ));
    }

    #[test]
    fn any_other_opening_frame_is_neither() {
        let response = ClientMessage::AuthResponse { tokens: vec![] };

        assert!(first_message_of(&response).is_none());
        assert!(first_message_of(&ServerMessage::Draining).is_none());
        assert!(first_message(Bytes::new(), *PROTO_VERSIONS.end()).is_none());
    }
}

#[cfg(test)]
mod agreement_tests {
    use futures::{SinkExt, StreamExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::testing::loopback;

    #[tokio::test]
    async fn both_sides_agree_on_the_newest_shared_version_before_the_first_message() {
        let (mut accepted, mut dialing) = loopback().await;
        let (received, sent) = tokio::join!(
            accepted.recv_msg(),
            dialing.send_client_msg(&ClientMessage::Draining),
        );

        assert_eq!(sent, Ok(()));
        assert_eq!(received, Some(ClientMessage::Draining));
        assert_eq!(accepted.version(), Some(*PROTO_VERSIONS.end()));
        assert_eq!(dialing.version(), Some(*PROTO_VERSIONS.end()));
    }

    async fn raw_peer() -> (ProtoSocket, WebSocketStream<MaybeTlsStream<TcpStream>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let accept = async {
            let (tcp, _) = listener.accept().await.expect("accept");
            let ws = tokio_tungstenite::accept_async(MaybeTlsStream::Plain(tcp))
                .await
                .expect("upgrade");

            ProtoSocket::tungstenite(ws)
        };
        let (server, client) = tokio::join!(
            accept,
            tokio_tungstenite::connect_async(format!("ws://{addr}"))
        );

        (server, client.expect("dial").0)
    }

    #[tokio::test]
    async fn a_peer_without_a_shared_version_is_refused_with_both_ranges() {
        let (mut server, mut client) = raw_peer().await;
        let newest = *PROTO_VERSIONS.end();
        let peer = newest + 1..=newest + 2;
        client
            .send(TungsteniteMessage::Binary(version_frame(&peer)))
            .await
            .expect("send");

        assert_eq!(
            server.send_msg(&ServerMessage::Draining).await,
            Err(SendError::Closed)
        );
        let expected =
            format!("no shared protocol version: ours {PROTO_VERSIONS:?}, peer {peer:?}");
        assert_eq!(server.refusal(), Some(expected.as_str()));
    }

    #[tokio::test]
    async fn a_server_websocket_session_at_protocol_version_67_closes_a_worker_announcing_only_protocol_version_66_with_the_refusal_text()
     {
        let (mut server, mut client) = raw_peer().await;
        client
            .send(TungsteniteMessage::Binary(version_frame(&(66..=66))))
            .await
            .expect("send");

        assert_eq!(
            server.send_msg(&ServerMessage::Draining).await,
            Err(SendError::Closed)
        );
        let newest = PROTO_VERSIONS.end();
        let expected = format!("no shared protocol version: ours 67..={newest}, peer 66..=66");
        assert_eq!(server.refusal(), Some(expected.as_str()));
    }

    async fn close_frame(
        client: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
    ) -> TungsteniteCloseFrame {
        let close = loop {
            match client.next().await {
                Some(Ok(TungsteniteMessage::Close(frame))) => break frame,
                Some(Ok(_)) => continue,
                other => panic!("expected a close frame, got {other:?}"),
            }
        };

        close.expect("a close frame with a reason")
    }

    #[tokio::test]
    async fn a_peer_without_a_version_frame_is_closed_with_the_reason() {
        let (mut server, mut client) = raw_peer().await;
        client
            .send(TungsteniteMessage::Binary(Bytes::from_static(b"rkyv")))
            .await
            .expect("send");

        assert_eq!(server.recv_msg().await, None);
        let close = close_frame(&mut client).await;
        assert_eq!(close.code, CloseCode::Protocol);
        let expected = format!("peer protocol is older than {}", PROTO_VERSIONS.start());
        assert_eq!(close.reason.as_str(), expected);
    }

    #[tokio::test]
    async fn an_oversized_handshake_message_is_refused_without_decoding() {
        let (mut server, mut client) = raw_peer().await;
        let newest = *PROTO_VERSIONS.end();
        let greeting = ClientMessage::InitConnection {
            capabilities: crate::messages::GradientCapabilities::default(),
            id: "w".repeat(MAX_HANDSHAKE_MESSAGE_SIZE),
        };
        for frame in [
            version_frame(&PROTO_VERSIONS),
            encode(&greeting, newest).expect("encodes"),
        ] {
            client
                .send(TungsteniteMessage::Binary(frame))
                .await
                .expect("send");
        }

        assert_eq!(server.recv_msg().await, None);
        assert_eq!(close_frame(&mut client).await.code, CloseCode::Protocol);
    }

    #[tokio::test]
    async fn with_max_protocol_version_caps_agreement_and_rejects_versions_below_oldest() {
        let oldest = *PROTO_VERSIONS.start();
        let (server, client) = raw_peer().await;
        assert!(
            ProtoSocket::tungstenite(client)
                .with_max_protocol_version(oldest - 1)
                .is_err()
        );

        let (mut server2, client2) = raw_peer().await;
        let mut client2 = ProtoSocket::tungstenite(client2)
            .with_max_protocol_version(crate::MIN_WORKER_PROTO_VERSION)
            .expect("minimum worker protocol version is supported");
        let (server_ver, client_ver) =
            tokio::join!(server2.agree_version(), client2.agree_version());
        assert_eq!(server_ver, Some(crate::MIN_WORKER_PROTO_VERSION));
        assert_eq!(client_ver, Some(crate::MIN_WORKER_PROTO_VERSION));
        drop(server);
    }
}
