/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use gradient_wire::messages::{
    BuildFailureKind, ClientMessage, GradientCapabilities, Job, JobKind, ServerMessage,
};
use gradient_wire::session::handshake::HandshakeResult;
use gradient_wire::testing::{MockProtoServer, MockServerConn, SCRIPT_TIMEOUT};
use gradient_wire::types::UploadedNar;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::connection::handshake::perform_handshake;
use crate::connection::reconnecting::ReconnectingWriter;
use crate::connection::{ProtoConnection, ProtoReader, ProtoWriter, WriterFlush};
use crate::correlation::AssignmentHandle;
use crate::nar::{NarSource, upload_nar};
use crate::nar_recv::NarReceiver;
use crate::upload::{UploadClient, UploadJob};

pub fn upload_job(job_id: &str) -> UploadJob {
    UploadJob {
        job_id: job_id.to_owned(),
        assignment_id: AssignmentHandle::new(String::new()),
        output_reported: None,
    }
}

pub struct PeerSpec {
    pub id: String,
    pub tokens: Vec<(String, gradient_secret::SecretString)>,
    pub capabilities: GradientCapabilities,
    pub architectures: Vec<String>,
    pub system_features: Vec<String>,
    pub max_concurrent_builds: u32,
}

impl Default for PeerSpec {
    fn default() -> Self {
        Self {
            id: uuid::Uuid::now_v7().to_string(),
            tokens: vec![],
            capabilities: GradientCapabilities {
                build: true,
                ..Default::default()
            },
            architectures: vec!["x86_64-linux".into()],
            system_features: vec![],
            max_concurrent_builds: 1,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Assignment {
    pub job_id: String,
    pub assignment_id: String,
    pub job: Job,
}

#[derive(Default)]
struct FrameCounts {
    to_server: AtomicU64,
    from_server: AtomicU64,
}

pub struct ProtoPeer {
    pub handshake: HandshakeResult,
    writer: ProtoWriter,
    inbox: mpsc::UnboundedReceiver<ServerMessage>,
    nar_recv: NarReceiver,
    uploads: UploadClient,
    frames: Arc<FrameCounts>,
    pump: JoinHandle<()>,
}

impl Drop for ProtoPeer {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

impl ProtoPeer {
    pub async fn connect(url: &str, spec: PeerSpec) -> Result<Self> {
        let mut conn = ProtoConnection::open(url).await?;
        let handshake = tokio::time::timeout(
            SCRIPT_TIMEOUT,
            perform_handshake(&mut conn, spec.id, spec.tokens, spec.capabilities),
        )
        .await
        .context("the authority never finished the handshake")??;

        let (writer, mut reader, _flush) = conn.split();
        let nar_recv = NarReceiver::new();
        let (tx, inbox) = mpsc::unbounded_channel();
        let routed = nar_recv.clone();
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(writer.clone()), 8);
        let delivered = uploads.clone();
        let frames = Arc::new(FrameCounts::default());
        let received = Arc::clone(&frames);

        #[expect(
            clippy::disallowed_methods,
            reason = "test harness, no shutdown tracker"
        )]
        let pump = tokio::spawn(async move {
            while let Some(msg) = reader.recv().await {
                received.from_server.fetch_add(1, Ordering::Relaxed);
                match routed.absorb(msg).await {
                    Some(
                        msg @ (ServerMessage::UploadGrant { .. }
                        | ServerMessage::UploadCommitted { .. }
                        | ServerMessage::UploadPathResults { .. }),
                    ) => delivered.deliver(msg),
                    Some(msg) => {
                        if tx.send(msg).is_err() {
                            break;
                        }
                    }
                    None => {}
                }
            }
        });

        let peer = Self {
            handshake,
            writer,
            inbox,
            nar_recv,
            uploads,
            frames,
            pump,
        };
        if peer.handshake.negotiated.build {
            peer.send(ClientMessage::WorkerCapabilities {
                architectures: spec.architectures,
                system_features: spec.system_features,
                max_concurrent_builds: spec.max_concurrent_builds,
                cpu_count: 1,
                ram_total_mb: 1024,
                cpu_core_score: 1,
                zone: None,
                endpoint: None,
                build_cores: None,
                exec: None,
            })
            .await?;
        }

        Ok(peer)
    }

    pub fn id(&self) -> &str {
        &self.handshake.peer_id
    }

    pub async fn send(&self, msg: ClientMessage) -> Result<()> {
        self.frames.to_server.fetch_add(1, Ordering::Relaxed);
        self.writer.send(msg).await
    }

    pub fn take_message_receiver(&mut self) -> mpsc::UnboundedReceiver<ServerMessage> {
        std::mem::replace(&mut self.inbox, mpsc::unbounded_channel().1)
    }

    pub fn sent_and_received_frame_counts(&self) -> (u64, u64) {
        (
            self.frames.to_server.load(Ordering::Relaxed),
            self.frames.from_server.load(Ordering::Relaxed),
        )
    }

    pub fn upload_outputs(
        &self,
        assignment: &Assignment,
        built_before_input_confirmation: bool,
        nars: Vec<UploadedNar>,
    ) -> impl Future<Output = Result<Vec<(String, String)>>> + use<> {
        self.frames.to_server.fetch_add(1, Ordering::Relaxed);
        let job = UploadJob {
            job_id: assignment.job_id.clone(),
            assignment_id: AssignmentHandle::new(assignment.assignment_id.clone()),
            output_reported: built_before_input_confirmation.then(|| watch::channel(false).1),
        };
        let uploads = self.uploads.clone();
        async move { uploads.upload_outputs(&job, nars).await }
    }

    pub async fn recv_until<T>(
        &mut self,
        mut pick: impl FnMut(ServerMessage) -> Option<T>,
    ) -> Result<T> {
        tokio::time::timeout(SCRIPT_TIMEOUT, async {
            loop {
                let msg = self.inbox.recv().await.context("the authority closed")?;
                if let Some(picked) = pick(msg) {
                    return Ok(picked);
                }
            }
        })
        .await
        .context("the authority never sent the message the script waits for")?
    }

    pub async fn claim(&mut self, kind: JobKind) -> Result<Assignment> {
        self.send(ClientMessage::JobLimit { kind, limit: 1 })
            .await?;
        let assignment = self
            .recv_until(|msg| match msg {
                ServerMessage::AssignJob {
                    job_id,
                    assignment_id,
                    job,
                    ..
                } => Some(Assignment {
                    job_id,
                    assignment_id,
                    job,
                }),
                _ => None,
            })
            .await?;
        self.send(ClientMessage::AssignJobResponse {
            job_id: assignment.job_id.clone(),
            accepted: true,
            reason: None,
            endpoint: None,
            job_limit_exceeded: false,
        })
        .await?;
        Ok(assignment)
    }

    pub async fn complete(&self, assignment: &Assignment) -> Result<()> {
        self.send(ClientMessage::JobCompleted {
            job_id: assignment.job_id.clone(),
            assignment_id: assignment.assignment_id.clone(),
            spans: vec![],
            elapsed_ms: 0,
        })
        .await
    }

    pub async fn fail(&self, assignment: &Assignment, kind: BuildFailureKind) -> Result<()> {
        self.send(ClientMessage::JobFailed {
            job_id: assignment.job_id.clone(),
            assignment_id: assignment.assignment_id.clone(),
            error: "scripted failure".into(),
            kind,
            missing_paths: vec![],
            spans: vec![],
            elapsed_ms: 0,
            metrics: None,
        })
        .await
    }

    pub async fn push_nar(&self, job_id: &str, store_path: &str, nar: Vec<u8>) -> Result<()> {
        let source = NarSource::Raw {
            nar,
            references: vec![],
            deriver: None,
            ca: None,
        };
        upload_nar(
            &self.uploads,
            &upload_job(job_id),
            store_path,
            &source,
            &mut |_| {},
        )
        .await
        .map(drop)
    }

    pub async fn pull_nar(&self, job_id: &str, store_path: &str) -> Result<Vec<u8>> {
        let mut pending = self.nar_recv.begin_download(job_id, store_path);
        self.nar_recv.register(&mut pending, 0).await;
        self.send(ClientMessage::NarRequest {
            job_id: job_id.into(),
            paths: vec![store_path.into()],
        })
        .await?;
        pending.mark_request_sent();
        let delivered = self.nar_recv.await_pending(&mut pending);
        let payload = tokio::time::timeout(SCRIPT_TIMEOUT, delivered)
            .await
            .context("the authority never served the NAR")??;
        Ok(payload.read_bytes().await?.into_owned())
    }
}

pub struct MockSession {
    pub writer: ProtoWriter,
    pub server: MockServerConn,
    pub reader: ProtoReader,
    pub flush: WriterFlush,
}

pub async fn mock_session() -> MockSession {
    let listener = MockProtoServer::bind().await;
    let (server, conn) = tokio::join!(listener.accept(), ProtoConnection::open(listener.url()));
    let (writer, reader, flush) = conn.expect("the mock server accepts").split();
    MockSession {
        writer,
        server,
        reader,
        flush,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_wire::messages::BuildJob;
    use gradient_wire::testing::{MockProtoServer, MockServerConn};

    const PATH: &str = "/nix/store/0c0f6hb8s2q2wbdrhl5ch9fwr8v2rq7x-peer";

    fn build_caps() -> GradientCapabilities {
        GradientCapabilities {
            build: true,
            ..Default::default()
        }
    }

    async fn pair(spec: PeerSpec) -> (MockServerConn, ProtoPeer) {
        let server = MockProtoServer::bind().await;
        let (conn, peer) = tokio::join!(
            async {
                let mut conn = server.accept().await;
                conn.handshake(build_caps()).await.unwrap();
                conn
            },
            ProtoPeer::connect(server.url(), spec)
        );
        (conn, peer.unwrap())
    }

    #[tokio::test]
    async fn connecting_advertises_the_spec() {
        let spec = PeerSpec {
            architectures: vec!["aarch64-linux".into()],
            max_concurrent_builds: 3,
            ..Default::default()
        };
        let id = spec.id.clone();
        let (mut conn, peer) = pair(spec).await;
        assert_eq!(peer.id(), id);

        let (archs, slots) = conn
            .recv_until(|msg| match msg {
                ClientMessage::WorkerCapabilities {
                    architectures,
                    max_concurrent_builds,
                    ..
                } => Some((architectures, max_concurrent_builds)),
                _ => None,
            })
            .await
            .unwrap();
        assert_eq!((archs, slots), (vec!["aarch64-linux".to_owned()], 3));
    }

    #[tokio::test]
    async fn a_job_goes_claim_complete() {
        let (mut conn, mut peer) = pair(PeerSpec::default()).await;
        let job = Job::Build(BuildJob {
            build: gradient_wire::types::BuildSpec::default(),
            requirement: Default::default(),
        });
        let server_side = async {
            assert_eq!(conn.job_request().await.unwrap(), JobKind::Build);
            assert!(conn.assign("build:1", "d-1", job.clone()).await.unwrap());
            conn.report("build:1").await.unwrap()
        };
        let peer_side = async {
            let assignment = peer.claim(JobKind::Build).await.unwrap();
            assert_eq!(assignment.assignment_id, "d-1");
            peer.complete(&assignment).await.unwrap();
        };
        let (report, ()) = tokio::join!(server_side, peer_side);
        assert!(matches!(
            report,
            ClientMessage::JobCompleted { assignment_id, .. } if assignment_id == "d-1"
        ));
    }

    #[tokio::test]
    async fn a_pushed_nar_arrives_compressed_with_its_metadata() {
        let (mut conn, peer) = pair(PeerSpec::default()).await;
        let nar = b"nix-archive-1 peer test".to_vec();
        let (pushed, sent) = tokio::join!(
            conn.receive_push(),
            peer.push_nar("build:1", PATH, nar.clone())
        );
        sent.unwrap();
        let pushed = pushed.unwrap();
        assert_eq!(pushed.store_path, PATH);
        assert_eq!(pushed.nar_size, nar.len() as u64);
        assert_eq!(zstd::decode_all(pushed.compressed.as_slice()).unwrap(), nar);
    }

    #[tokio::test]
    async fn a_pulled_nar_is_the_object_the_authority_sent() {
        let (mut conn, peer) = pair(PeerSpec::default()).await;
        let object = vec![7u8; gradient_wire::constants::BULK_CHUNK_SIZE + 5];
        let (served, pulled) =
            tokio::join!(conn.serve_pull(&object), peer.pull_nar("build:1", PATH));
        assert_eq!(served.unwrap(), ("build:1".to_owned(), PATH.to_owned()));
        assert_eq!(pulled.unwrap(), object);
    }

    #[tokio::test(start_paused = true)]
    async fn an_authority_that_never_answers_the_handshake_fails_the_connect() {
        let server = MockProtoServer::bind().await;
        let (_conn, peer) = tokio::join!(
            server.accept(),
            ProtoPeer::connect(server.url(), PeerSpec::default())
        );
        assert!(peer.is_err());
    }

    #[tokio::test]
    async fn a_pull_the_authority_ignores_fails_the_script() {
        let (_conn, peer) = pair(PeerSpec::default()).await;
        tokio::time::pause();
        assert!(peer.pull_nar("build:1", PATH).await.is_err());
    }
}
