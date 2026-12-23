/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gradient_wire::session::frame::{BULK_CHUNK_SIZE, HANDSHAKE_TIMEOUT, MAX_PROTO_MESSAGE_SIZE};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, accept_async_with_config};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{error, info, warn};

use crate::config::WorkerConfig;
use crate::executor::JobExecutor;
use crate::worker::{JobSlotCounts, Worker};

const MAX_PENDING_LOGINS: usize = 64;
const PAUSE_AFTER_ACCEPT_ERROR: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub struct IncomingConnections {
    sessions: TaskTracker,
    stop_accepting: CancellationToken,
    stop: CancellationToken,
}

impl IncomingConnections {
    pub fn new(stop: CancellationToken) -> Self {
        Self {
            sessions: TaskTracker::new(),
            stop_accepting: stop.child_token(),
            stop,
        }
    }

    pub async fn stop_accepting_and_wait_for_sessions(&self) {
        self.stop_accepting.cancel();
        self.sessions.close();
        if !self.sessions.is_empty() {
            info!(
                sessions = self.sessions.len(),
                "waiting for inbound sessions to stop"
            );
        }
        self.sessions.wait().await;
    }
}

pub async fn bind_listener(config: &WorkerConfig) -> Result<TcpListener> {
    let addr = format!("{}:{}", config.listen_addr, config.port);
    TcpListener::bind(&addr)
        .await
        .with_context(|| format!("bind listener on {addr}"))
}

pub async fn accept_connections(
    listener: TcpListener,
    incoming: IncomingConnections,
    config: WorkerConfig,
    executor: JobExecutor,
    slot_counts: Arc<JobSlotCounts>,
) {
    let logins = Arc::new(Semaphore::new(MAX_PENDING_LOGINS));
    let next_connection = async || {
        let login = Arc::clone(&logins).acquire_owned().await;
        (login, accept_tuned(&listener).await)
    };
    loop {
        let (login, accepted) = tokio::select! {
            _ = incoming.stop_accepting.cancelled() => {
                info!("shutdown requested; closing inbound listener");
                return;
            }
            next = next_connection() => next,
        };
        let (stream, addr) = match accepted {
            Ok(accepted) => accepted,
            Err(e) => {
                warn!(error = %e, "listener accept error");
                tokio::time::sleep(PAUSE_AFTER_ACCEPT_ERROR).await;
                continue;
            }
        };
        info!(%addr, "incoming connection accepted");
        let config = config.clone();
        let stop = incoming.stop.clone();
        let executor = executor.clone();
        let slot_counts = Arc::clone(&slot_counts);
        incoming.sessions.spawn(async move {
            let logged_in = async {
                let ws = upgrade_to_websocket(stream).await?;
                Worker::from_accepted(ws, config, executor, slot_counts).await
            };
            let worker = tokio::select! {
                _ = stop.cancelled() => return,
                worker = logged_in => worker,
            };
            drop(login);
            let ended = match worker {
                Ok(worker) => worker.run(stop).await.1.map(|_| ()),
                Err(e) => Err(e),
            };
            if let Err(e) = ended {
                error!(%addr, error = %e, "incoming connection failed");
            }
        });
    }
}

/// Nagle is disabled on each inbound connection.
/// The kernel must not hold back control frames the server is blocked on.
async fn accept_tuned(
    listener: &TcpListener,
) -> std::io::Result<(TcpStream, std::net::SocketAddr)> {
    let (stream, addr) = listener.accept().await?;
    gradient_util::net::disable_nagle(&stream);
    gradient_util::net::limit_unacknowledged_data(&stream);
    Ok((stream, addr))
}

async fn upgrade_to_websocket(
    stream: TcpStream,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(MAX_PROTO_MESSAGE_SIZE))
        .max_frame_size(Some(MAX_PROTO_MESSAGE_SIZE))
        .read_buffer_size(BULK_CHUNK_SIZE);
    let upgrade = accept_async_with_config(MaybeTlsStream::Plain(stream), Some(ws_config));
    tokio::time::timeout(HANDSHAKE_TIMEOUT, upgrade)
        .await
        .with_context(|| {
            format!(
                "the WebSocket upgrade took longer than {} s",
                HANDSHAKE_TIMEOUT.as_secs()
            )
        })?
        .context("upgrade the WebSocket")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn accept_tuned_disables_nagle_on_the_inbound_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let (accepted, client) = tokio::join!(
            accept_tuned(&listener),
            tokio::net::TcpStream::connect(addr)
        );
        let (stream, _peer) = accepted.expect("accept");
        let _client = client.expect("connect");

        assert!(stream.nodelay().expect("read nodelay"));
    }

    async fn listen(base: &std::path::Path) -> (std::net::SocketAddr, IncomingConnections) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let incoming = IncomingConnections::new(CancellationToken::new());
        let config = WorkerConfig {
            base_dir: base.to_owned(),
            ..WorkerConfig::default()
        };
        #[expect(clippy::disallowed_methods, reason = "ends with the test runtime")]
        tokio::spawn(accept_connections(
            listener,
            incoming.clone(),
            config,
            crate::worker::test_executor(base),
            JobSlotCounts::new(1, 1, 0),
        ));
        (addr, incoming)
    }

    #[tokio::test]
    async fn a_silent_connection_does_not_hold_the_shutdown() {
        let base = tempfile::tempdir().expect("tempdir");
        let (addr, incoming) = listen(base.path()).await;
        let _silent = TcpStream::connect(addr).await.expect("connect");
        while incoming.sessions.is_empty() {
            tokio::task::yield_now().await;
        }

        incoming.stop.cancel();

        tokio::time::timeout(
            Duration::from_secs(5),
            incoming.stop_accepting_and_wait_for_sessions(),
        )
        .await
        .expect("the silent connection is dropped");
    }

    #[tokio::test]
    async fn an_address_in_use_fails_the_start() {
        let taken = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let config = WorkerConfig {
            port: taken.local_addr().expect("local addr").port(),
            ..WorkerConfig::default()
        };
        assert!(bind_listener(&config).await.is_err());
    }
}
