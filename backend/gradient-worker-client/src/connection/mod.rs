/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod handshake;
pub mod reconnecting;

use anyhow::{Context, Result};
use gradient_wire::messages::{ClientMessage, ServerMessage};
use gradient_wire::session::frame::{
    ClientWriter, EncodedFrame, ProtoSocket, ServerReader, accept_tungstenite,
};
use std::borrow::Borrow;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::instrument;

const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

pub struct ProtoConnection {
    socket: ProtoSocket,
}

impl ProtoConnection {
    #[instrument(skip_all, fields(%url))]
    pub async fn open(url: &str) -> Result<Self> {
        Self::open_with_max_protocol_version(url, None).await
    }

    #[instrument(skip_all, fields(%url))]
    pub async fn open_with_max_protocol_version(
        url: &str,
        max_protocol_version: Option<u16>,
    ) -> Result<Self> {
        tokio::time::timeout(
            OPEN_TIMEOUT,
            Self::connect_and_agree(url, max_protocol_version),
        )
        .await
        .map_err(|_| Unresponsive)
        .with_context(|| format!("connect to {url}"))?
    }

    async fn connect_and_agree(url: &str, max_protocol_version: Option<u16>) -> Result<Self> {
        let mut socket = gradient_wire::client::dial(url)
            .await
            .with_context(|| format!("connect to {url}"))?;
        if let Some(max) = max_protocol_version {
            socket = socket.with_max_protocol_version(max)?;
        }

        if socket.agree_version().await.is_none() {
            let reason = socket
                .refusal()
                .unwrap_or("connection closed during version agreement");
            anyhow::bail!("{url}: {reason}");
        }

        Ok(Self { socket })
    }

    pub fn from_accepted(socket: WebSocketStream<MaybeTlsStream<TcpStream>>) -> Self {
        Self {
            socket: accept_tungstenite(socket),
        }
    }

    pub fn with_max_protocol_version(mut self, max_protocol_version: Option<u16>) -> Result<Self> {
        if let Some(max) = max_protocol_version {
            self.socket = self.socket.with_max_protocol_version(max)?;
        }
        Ok(self)
    }

    pub fn socket_mut(&mut self) -> &mut ProtoSocket {
        &mut self.socket
    }

    pub async fn send(&mut self, msg: ClientMessage) -> Result<()> {
        self.socket
            .send_client_msg(&msg)
            .await
            .map_err(|_| anyhow::anyhow!("WebSocket send failed"))
    }

    pub fn split(self) -> (ProtoWriter, ProtoReader, WriterFlush) {
        let (reader, writer, task) = self
            .socket
            .split_peer(gradient_util::net::UNACKNOWLEDGED_DATA_LIMIT);
        (
            ProtoWriter { inner: writer },
            ProtoReader { inner: reader },
            WriterFlush(task),
        )
    }
}

pub struct WriterFlush(tokio::task::JoinHandle<()>);

impl WriterFlush {
    /// A send is only enqueuing, and a worker exiting right after its last report would drop it.
    /// The budget is bounding the wait while a background task is still holding a writer clone.
    pub async fn flush(self, budget: Duration) {
        if tokio::time::timeout(budget, self.0).await.is_err() {
            tracing::warn!(
                budget_secs = budget.as_secs(),
                "writer did not flush in time; the server may not have every final report"
            );
        }
    }

    /// Background tasks may still hold writer clones. The session would stay open with nobody
    /// reading it, and the server would refuse the reconnect.
    pub fn close(self) {
        self.0.abort();
    }
}

#[derive(Clone)]
pub struct ProtoWriter {
    inner: ClientWriter,
}

impl ProtoWriter {
    pub fn version(&self) -> u16 {
        self.inner.version()
    }

    pub async fn send(&self, msg: impl Borrow<ClientMessage>) -> Result<()> {
        self.send_encoded(self.encode(msg.borrow())?).await
    }

    fn encode(&self, msg: &ClientMessage) -> Result<EncodedFrame<ClientMessage>> {
        Ok(self.inner.encode(msg)?)
    }

    async fn send_encoded(&self, frame: EncodedFrame<ClientMessage>) -> Result<()> {
        self.inner
            .send_encoded(frame)
            .await
            .map_err(|_| WriterUnavailable.into())
    }
}

#[derive(Debug)]
pub struct WriterUnavailable;

impl std::fmt::Display for WriterUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("writer channel closed or send timed out")
    }
}
impl std::error::Error for WriterUnavailable {}

#[derive(Debug)]
pub struct Unresponsive;

impl std::fmt::Display for Unresponsive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server or object store did not answer in time")
    }
}
impl std::error::Error for Unresponsive {}

pub struct ProtoReader {
    inner: ServerReader,
}

impl ProtoReader {
    pub async fn recv(&mut self) -> Option<ServerMessage> {
        self.inner.recv().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_wire::testing::MockProtoServer;

    #[tokio::test(start_paused = true)]
    async fn a_server_that_never_answers_fails_the_open() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());

        let error = ProtoConnection::open(&url)
            .await
            .err()
            .expect("an unanswered upgrade must fail the open");

        assert!(
            error.downcast_ref::<Unresponsive>().is_some(),
            "unexpected error: {error:#}"
        );
    }

    #[tokio::test]
    async fn closing_the_writer_drops_the_socket_while_a_background_clone_lives() {
        let server = MockProtoServer::bind().await;
        let (mut sc, conn) = tokio::join!(server.accept(), ProtoConnection::open(server.url()));
        let conn = conn.unwrap();

        let (writer, reader, flush) = conn.split();
        let background = writer.clone();
        drop((writer, reader));
        flush.close();

        let seen = tokio::time::timeout(Duration::from_secs(5), sc.recv())
            .await
            .expect("the server must see the socket close, not wait on a dead session");
        assert!(seen.is_err());
        assert!(background.send(ClientMessage::Draining).await.is_err());
    }

    #[tokio::test]
    async fn worker_waits_with_queued_bulk_reports_until_server_reads_again() {
        const REPORTS: usize = 256;
        let server = MockProtoServer::bind().await;
        let (mut sc, conn) = tokio::join!(server.accept(), ProtoConnection::open(server.url()));
        let (writer, _reader, _flush) = conn.unwrap().split();

        let sending = async {
            for _ in 0..REPORTS {
                writer
                    .send(ClientMessage::LogChunk {
                        job_id: "eval:1".into(),
                        data: bytes::Bytes::from(vec![0u8; 256 * 1024]),
                    })
                    .await?;
            }
            anyhow::Ok(())
        };
        tokio::pin!(sending);
        tokio::time::pause();
        tokio::select! {
            sent = &mut sending => panic!("a server busy for a minute must not end the session: {sent:?}"),
            () = tokio::time::sleep(gradient_util::net::UNACKNOWLEDGED_DATA_LIMIT / 2) => {}
        }
        tokio::time::resume();

        let receiving = tokio::time::timeout(Duration::from_secs(60), async {
            for _ in 0..REPORTS {
                sc.recv().await.expect("every queued report arrives");
            }
        });
        let (sent, received) = tokio::join!(sending, receiving);
        received.expect("the queued reports arrive once the server reads again");
        sent.expect("every report was sent");
    }
}
