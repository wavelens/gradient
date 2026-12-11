/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::ops::RangeInclusive;

use futures::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::codec::agreement::{agree, version_frame};
use crate::codec::{from_bytes, to_bytes};
use crate::messages::{ClientMessage, ServerMessage};
use crate::session::frame::ProtoSocket;

pub struct OldProtocolWorker {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    offered: RangeInclusive<u16>,
    version: Option<u16>,
}

impl OldProtocolWorker {
    fn new(ws: WebSocketStream<MaybeTlsStream<TcpStream>>, newest: u16) -> Self {
        Self {
            ws,
            offered: *crate::PROTO_VERSIONS.start()..=newest,
            version: None,
        }
    }

    async fn agree_version(&mut self) -> u16 {
        if let Some(version) = self.version {
            return version;
        }
        self.ws
            .send(Message::Binary(version_frame(&self.offered)))
            .await
            .expect("send the version frame");
        let Some(Ok(Message::Binary(frame))) = self.ws.next().await else {
            panic!("expected the server's version frame");
        };
        let version = agree(&self.offered, &frame).expect("a shared version");
        *self.version.insert(version)
    }

    pub async fn send(&mut self, msg: ClientMessage) {
        let version = self.agree_version().await;
        let bytes = to_bytes(&msg, version).expect("encode");
        self.ws.send(Message::Binary(bytes)).await.expect("send");
    }

    pub async fn recv(&mut self) -> ServerMessage {
        let version = self.agree_version().await;
        let Some(Ok(Message::Binary(bytes))) = self.ws.next().await else {
            panic!("expected a server message");
        };
        from_bytes(bytes, version).expect("decode")
    }
}

pub async fn old_worker_dials_server(newest: u16) -> (ProtoSocket, OldProtocolWorker) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("ws://{}", listener.local_addr().expect("local addr"));
    let accept = async {
        let (tcp, _) = listener.accept().await.expect("accept");
        let ws = tokio_tungstenite::accept_async(MaybeTlsStream::Plain(tcp))
            .await
            .expect("upgrade");
        ProtoSocket::tungstenite(ws)
    };
    let (server, worker) = tokio::join!(accept, tokio_tungstenite::connect_async(url));
    (
        server,
        OldProtocolWorker::new(worker.expect("dial").0, newest),
    )
}

pub async fn dial_version_limited_worker(newest: u16) -> (ProtoSocket, OldProtocolWorker) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("ws://{}", listener.local_addr().expect("local addr"));
    let accept = async {
        let (tcp, _) = listener.accept().await.expect("accept");
        tokio_tungstenite::accept_async(MaybeTlsStream::Plain(tcp))
            .await
            .expect("upgrade")
    };
    let (worker, server) = tokio::join!(accept, crate::client::dial(&url));
    (
        server.expect("dial"),
        OldProtocolWorker::new(worker, newest),
    )
}
