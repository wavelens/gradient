/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![allow(
    clippy::disallowed_methods,
    reason = "tests stand in for their peers by hand"
)]

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;
use gradient_test_support::prelude::MockProtoServer;
use gradient_util::sync::Mutex;
use gradient_wire::messages::{
    BuildFailureKind, BuildProgressPhase, BuildSpec, BuildStage, CachedPath, ClientMessage,
    DerivationOutput, ServerMessage,
};
use gradient_wire::testing::MockServerConn;
use gradient_wire::types::{
    BuildSpecKind, ComputeJob, ComputeStep, GrantTarget, JobPhase, JobUpdateKind,
    PresignedMultipart, UploadMetadata, UploadOutcome,
};
use gradient_worker_client::connection::{ProtoConnection, ProtoReader};
use gradient_worker_client::correlation::{CacheQueryError, CacheWaiters, deliver_cache_reply};
use gradient_worker_client::nar::sha256_nix32;
use gradient_worker_client::nar_recv::NarReceiver;
use gradient_worker_client::upload::UploadClient;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use super::AbortSignal;
use super::failure::wire_failure;
use super::timeline::JobTimeline;
use crate::proto::job::JobUpdater;

const MIB: usize = 1024 * 1024;
const TEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
enum FakeCacheReply {
    Whole,
    BreakOffAfter(usize),
    WrongByteAfter(usize),
    PauseAfter(usize),
    SlowAfter(usize),
    NotFound,
}

#[derive(Clone, Copy)]
enum UploadReply {
    Store,
    Resume,
    Put,
    Multipart,
    Reject,
    CacheFull,
    Retry,
    NoGrant,
}

struct FakeBuildOutput {
    narinfo: CachedPath,
    body: Vec<u8>,
    replies: VecDeque<FakeCacheReply>,
}

struct EndToEndTestSetup {
    upstream: Arc<Mutex<HashMap<String, FakeBuildOutput>>>,
    fake_download_semaphore: Arc<Semaphore>,
    upload_replies: Arc<Mutex<VecDeque<UploadReply>>>,
    received: Arc<Mutex<Vec<ClientMessage>>>,
    queries_left_to_fail: Arc<AtomicUsize>,
    http_url: String,
    server_url: String,
    staged: tempfile::TempDir,
}

fn noise(len: usize) -> Vec<u8> {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect()
}

async fn start_fake_http_cache(
    mut socket: tokio::net::TcpStream,
    upstream: Arc<Mutex<HashMap<String, FakeBuildOutput>>>,
    semaphore: Arc<Semaphore>,
) {
    let mut request = Vec::new();
    loop {
        while !request.ends_with(b"\r\n\r\n") {
            match socket.read_u8().await {
                Ok(byte) => request.push(byte),
                Err(_) => return,
            }
        }
        let head = String::from_utf8(std::mem::take(&mut request)).unwrap();
        if head.starts_with("PUT") {
            let body_len = head
                .to_lowercase()
                .lines()
                .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
                .unwrap();
            let mut body = vec![0; body_len];
            let answer = b"HTTP/1.1 200 OK\r\netag: \"part\"\r\ncontent-length: 0\r\n\r\n";
            if socket.read_exact(&mut body).await.is_err()
                || socket.write_all(answer).await.is_err()
            {
                return;
            }
            continue;
        }
        let file = head
            .split(' ')
            .nth(1)
            .unwrap()
            .trim_start_matches('/')
            .to_owned();
        let (mut body, reply) = {
            let mut upstream = upstream.lock();
            let output = upstream.get_mut(&file).unwrap();
            let reply = if output.replies.len() > 1 {
                output.replies.pop_front()
            } else {
                output.replies.front().copied()
            };
            (output.body.clone(), reply.unwrap())
        };
        let (status, sent_first) = match reply {
            FakeCacheReply::NotFound => ("404 Not Found", 0),
            FakeCacheReply::Whole => ("200 OK", body.len()),
            FakeCacheReply::BreakOffAfter(sent)
            | FakeCacheReply::WrongByteAfter(sent)
            | FakeCacheReply::PauseAfter(sent)
            | FakeCacheReply::SlowAfter(sent) => ("200 OK", sent),
        };
        if let FakeCacheReply::WrongByteAfter(sent) = reply {
            body[sent / 2] ^= 1;
        }
        let len = match reply {
            FakeCacheReply::NotFound => 0,
            _ => body.len(),
        };
        let head = format!("HTTP/1.1 {status}\r\ncontent-length: {len}\r\n\r\n");
        if socket.write_all(head.as_bytes()).await.is_err()
            || socket.write_all(&body[..sent_first]).await.is_err()
        {
            return;
        }
        match reply {
            FakeCacheReply::BreakOffAfter(_) | FakeCacheReply::WrongByteAfter(_) => return,
            FakeCacheReply::PauseAfter(_) => {
                semaphore.acquire().await.unwrap().forget();
                if socket.write_all(&body[sent_first..]).await.is_err() {
                    return;
                }
            }
            FakeCacheReply::SlowAfter(_) => {
                for piece in body[sent_first..].chunks(64 * 1024) {
                    let pause = Duration::from_millis(50);
                    let _ = tokio::time::timeout(pause, semaphore.acquire()).await;
                    if socket.write_all(piece).await.is_err() {
                        return;
                    }
                }
            }
            FakeCacheReply::Whole | FakeCacheReply::NotFound => {}
        }
    }
}

fn all_chunks_arrived(msg: &ClientMessage, chunk_bytes: &HashMap<u64, u64>) -> bool {
    match msg {
        ClientMessage::UploadFinished {
            request_id,
            metadata: UploadMetadata::Nar(nar),
        } => chunk_bytes
            .get(request_id)
            .is_none_or(|bytes| *bytes == nar.file_size),
        _ => true,
    }
}

fn grant_target(reply: UploadReply, http_url: &str) -> GrantTarget {
    let file_url = |name: &str| format!("{http_url}/{name}").into();
    match reply {
        UploadReply::Put => GrantTarget::Put {
            url: file_url("put"),
        },
        UploadReply::Multipart => GrantTarget::Multipart(PresignedMultipart {
            upload_id: "multipart".to_owned(),
            part_size: 5 * MIB as u64,
            part_urls: ["1", "2", "3", "4"].map(file_url).into(),
        }),
        UploadReply::Resume => GrantTarget::Passthrough {
            resume_offset: MIB as u64,
        },
        _ => GrantTarget::Passthrough { resume_offset: 0 },
    }
}

async fn answer_worker_messages(
    mut conn: MockServerConn,
    http_url: String,
    upstream: Arc<Mutex<HashMap<String, FakeBuildOutput>>>,
    upload_replies: Arc<Mutex<VecDeque<UploadReply>>>,
    received: Arc<Mutex<Vec<ClientMessage>>>,
    queries_left_to_fail: Arc<AtomicUsize>,
) {
    let mut open = HashMap::new();
    let mut chunk_bytes: HashMap<u64, u64> = HashMap::new();
    let mut finished: Vec<ClientMessage> = Vec::new();
    while let Ok(mut msg) = conn.recv().await {
        received.lock().push(msg.clone());
        if let ClientMessage::UploadChunk {
            request_id, data, ..
        } = &msg
        {
            *chunk_bytes.entry(*request_id).or_default() += data.len() as u64;
            let complete = finished
                .iter()
                .position(|finish| all_chunks_arrived(finish, &chunk_bytes));
            if let Some(at) = complete {
                msg = finished.swap_remove(at);
            }
        }
        if !all_chunks_arrived(&msg, &chunk_bytes) {
            finished.push(msg);
            continue;
        }
        let committed = |request_id, outcome| ServerMessage::UploadCommitted {
            request_id,
            outcome,
        };
        let answer = match msg {
            ClientMessage::CacheQuery {
                query_id,
                external: false,
                ..
            } if queries_left_to_fail
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok() =>
            {
                Some(ServerMessage::CacheError {
                    query_id,
                    message: "database under load".to_owned(),
                    answer_too_large: false,
                })
            }
            ClientMessage::CacheQuery {
                query_id,
                paths,
                external,
                ..
            } => {
                let upstream = upstream.lock();
                let cached = paths
                    .into_iter()
                    .map(|path| {
                        let narinfo = upstream.values().find(|o| o.narinfo.path == path);
                        match narinfo {
                            Some(output) if external => output.narinfo.clone(),
                            _ => CachedPath {
                                path,
                                ..CachedPath::default()
                            },
                        }
                    })
                    .collect();
                Some(ServerMessage::CacheStatus { query_id, cached })
            }
            ClientMessage::UploadRequest { request_id, .. } => {
                let reply = upload_replies
                    .lock()
                    .pop_front()
                    .unwrap_or(UploadReply::Store);
                open.insert(request_id, reply);
                let reason = "the storage limit is reached".to_owned();
                match reply {
                    UploadReply::CacheFull => {
                        Some(committed(request_id, UploadOutcome::CacheFull { reason }))
                    }
                    UploadReply::NoGrant => None,
                    _ => {
                        let target = grant_target(reply, &http_url);
                        if let GrantTarget::Passthrough { resume_offset } = target {
                            chunk_bytes.insert(request_id, resume_offset);
                        }
                        Some(ServerMessage::UploadGrant { request_id, target })
                    }
                }
            }
            ClientMessage::UploadFinished { request_id, .. } => {
                let reason = "test".to_owned();
                Some(committed(
                    request_id,
                    match open[&request_id] {
                        UploadReply::Reject => UploadOutcome::Rejected { reason },
                        UploadReply::Retry => UploadOutcome::Retry { reason },
                        _ => UploadOutcome::Ok,
                    },
                ))
            }
            ClientMessage::UploadOutputs { request_id, .. } => {
                Some(ServerMessage::UploadPathResults {
                    request_id,
                    rejected: Vec::new(),
                })
            }
            _ => None,
        };
        if let Some(answer) = answer
            && conn.send(answer).await.is_err()
        {
            return;
        }
    }
}

fn deliver_answers(mut reader: ProtoReader, uploads: UploadClient, waiters: CacheWaiters) {
    tokio::spawn(async move {
        while let Some(msg) = reader.recv().await {
            match msg {
                ServerMessage::CacheStatus { query_id, cached } => {
                    deliver_cache_reply(&waiters, &query_id, Ok(cached));
                }
                ServerMessage::CacheError {
                    query_id,
                    message,
                    answer_too_large,
                } => {
                    let error = CacheQueryError {
                        message,
                        answer_too_large,
                    };
                    deliver_cache_reply(&waiters, &query_id, Err(error));
                }
                msg => uploads.deliver(msg),
            }
        }
    });
}

impl EndToEndTestSetup {
    async fn new() -> Self {
        let upstream: Arc<Mutex<HashMap<String, FakeBuildOutput>>> = Arc::default();
        let fake_download_semaphore = Arc::new(Semaphore::new(0));
        let upload_replies: Arc<Mutex<VecDeque<UploadReply>>> = Arc::default();
        let received: Arc<Mutex<Vec<ClientMessage>>> = Arc::default();
        let queries_left_to_fail: Arc<AtomicUsize> = Arc::default();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_url = format!("http://{}", listener.local_addr().unwrap());
        let (outputs, semaphore) = (upstream.clone(), fake_download_semaphore.clone());
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(start_fake_http_cache(
                    socket,
                    outputs.clone(),
                    semaphore.clone(),
                ));
            }
        });

        let server = MockProtoServer::bind().await;
        let server_url = server.url().to_owned();
        let (outputs, replies, messages) =
            (upstream.clone(), upload_replies.clone(), received.clone());
        let fake_http_url = http_url.clone();
        let query_failures = Arc::clone(&queries_left_to_fail);
        tokio::spawn(async move {
            loop {
                let conn = server.accept().await;
                tokio::spawn(answer_worker_messages(
                    conn,
                    fake_http_url.clone(),
                    outputs.clone(),
                    replies.clone(),
                    messages.clone(),
                    Arc::clone(&query_failures),
                ));
            }
        });

        Self {
            upstream,
            fake_download_semaphore,
            upload_replies,
            received,
            queries_left_to_fail,
            http_url,
            server_url,
            staged: tempfile::tempdir().unwrap(),
        }
    }

    fn add_upstream_output(&self, name: &str, nar: &[u8], replies: &[FakeCacheReply]) -> String {
        let path = format!("/nix/store/{}-{name}", "a".repeat(32));
        let body = zstd::encode_all(nar, 1).unwrap();
        let narinfo = CachedPath {
            path: path.clone(),
            cached: true,
            file_size: Some(body.len() as u64),
            nar_size: Some(nar.len() as u64),
            url: Some(format!("{}/{name}.nar.zst", self.http_url).into()),
            nar_hash: Some(sha256_nix32(nar)),
            references: Some(vec![format!("/nix/store/{}-dep", "b".repeat(32))]),
            ..CachedPath::default()
        };
        self.upstream.lock().insert(
            format!("{name}.nar.zst"),
            FakeBuildOutput {
                narinfo,
                body,
                replies: replies.iter().copied().collect(),
            },
        );
        path
    }

    fn edit_upstream_output(&self, path: &str, change: impl FnOnce(&mut FakeBuildOutput)) {
        change(
            self.upstream
                .lock()
                .values_mut()
                .find(|output| output.narinfo.path == path)
                .unwrap(),
        );
    }

    async fn updater(&self) -> JobUpdater {
        let conn = ProtoConnection::open(&self.server_url).await.unwrap();
        let (mut updater, reader) =
            crate::proto::job::tests::make_updater("job-1".to_owned(), conn);
        updater.nar_recv = NarReceiver::with_partial_store(
            gradient_storage::PartialStore::new(self.staged.path()).unwrap(),
        );
        deliver_answers(
            reader,
            updater.uploads.clone(),
            Arc::clone(&updater.cache_waiters),
        );
        updater
    }

    async fn spawn_copy_outputs_job(&self) -> JoinHandle<Result<()>> {
        self.spawn_copy_job_with_updater(self.updater().await)
    }

    fn spawn_copy_job_with_updater(&self, mut updater: JobUpdater) -> JoinHandle<Result<()>> {
        let mut outputs: Vec<_> = self
            .upstream
            .lock()
            .values()
            .map(|output| DerivationOutput {
                name: output.narinfo.path.rsplit('-').next().unwrap().to_owned(),
                path: output.narinfo.path.clone(),
            })
            .collect();
        outputs.sort_by(|a, b| a.name.cmp(&b.name));
        let job = ComputeJob {
            build: BuildSpec {
                build_id: "build-1".to_owned(),
                kind: BuildSpecKind::Substitute,
                outputs,
                ..BuildSpec::default()
            },
            requirement: Default::default(),
            steps: [ComputeStep::Build, ComputeStep::Upload]
                .into_iter()
                .collect(),
        };
        tokio::spawn(async move {
            let gcroots = tempfile::tempdir().unwrap();
            let executor = crate::worker::test_executor(gcroots.path());
            executor
                .execute_compute_job(job, &mut updater, AbortSignal::never(), None)
                .await
        })
    }

    async fn run_failing_copy_job(&self) -> (BuildFailureKind, Vec<String>) {
        let job = self.spawn_copy_outputs_job().await;
        let ended = tokio::time::timeout(TEST_TIMEOUT, job).await;
        wire_failure(&ended.expect("the job ends").unwrap().unwrap_err())
    }

    async fn wait_until_server_messages_match(
        &self,
        expected: &str,
        matches: impl Fn(&[ClientMessage]) -> bool,
    ) {
        let matched = async {
            while !matches(&self.received.lock()) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), matched)
            .await
            .unwrap_or_else(|_| panic!("not seen by the server: {expected}"));
    }

    async fn assert_chunk_reached_server_before_upload_stage_reported(&self) {
        self.wait_until_server_messages_match("a chunk during the download", |received| {
            received.iter().any(is_chunk)
        })
        .await;
        assert!(
            self.received_message_positions_matching(is_stage_upload)
                .is_empty()
        );
        assert_eq!(self.count_finished_uploads(), 0);
    }

    async fn wait_until_downloads_empty(&self) {
        let removed = async {
            while std::fs::read_dir(self.staged.path()).unwrap().count() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), removed)
            .await
            .expect("the download file is removed");
    }

    async fn assert_uploads_cancelled_and_no_download_file(&self) {
        self.wait_until_server_messages_match("a cancel for every upload", |received| {
            let count =
                |kind: fn(&ClientMessage) -> bool| received.iter().filter(|m| kind(m)).count();
            count(|m| matches!(m, ClientMessage::UploadRequest { .. }))
                == count(|m| matches!(m, ClientMessage::UploadCancel { .. }))
        })
        .await;
        self.wait_until_downloads_empty().await;
        assert_eq!(self.count_finished_uploads(), 0);
    }

    fn count_finished_uploads(&self) -> usize {
        self.received_message_positions_matching(|m| {
            matches!(
                m,
                ClientMessage::UploadFinished { .. } | ClientMessage::UploadOutputs { .. }
            )
        })
        .len()
    }

    fn received_message_positions_matching(
        &self,
        wanted: impl Fn(&ClientMessage) -> bool,
    ) -> Vec<usize> {
        self.received
            .lock()
            .iter()
            .enumerate()
            .filter_map(|(at, msg)| wanted(msg).then_some(at))
            .collect()
    }

    fn accepted_upload_bytes(&self) -> Vec<u8> {
        let received = self.received.lock();
        let (finished, metadata) = received
            .iter()
            .rev()
            .find_map(|msg| match msg {
                ClientMessage::UploadFinished {
                    request_id,
                    metadata: UploadMetadata::Nar(metadata),
                } => Some((*request_id, metadata.clone())),
                _ => None,
            })
            .expect("a finished upload");
        let compressed: Vec<u8> = received
            .iter()
            .filter_map(|msg| match msg {
                ClientMessage::UploadChunk {
                    request_id, data, ..
                } if *request_id == finished => Some(data.to_vec()),
                _ => None,
            })
            .flatten()
            .collect();
        let nar = zstd::decode_all(&compressed[..]).unwrap();
        assert_eq!(metadata.file_hash, sha256_nix32(&compressed));
        assert_eq!(metadata.file_size, compressed.len() as u64);
        assert_eq!(metadata.nar_hash, sha256_nix32(&nar));
        assert_eq!(metadata.nar_size, nar.len() as u64);
        assert_eq!(metadata.references, [format!("{}-dep", "b".repeat(32))]);
        nar
    }
}

fn is_chunk(msg: &ClientMessage) -> bool {
    matches!(msg, ClientMessage::UploadChunk { .. })
}

fn is_stage_upload(msg: &ClientMessage) -> bool {
    matches!(
        msg,
        ClientMessage::JobUpdate {
            update: JobUpdateKind::Stage(BuildStage::Upload),
            ..
        }
    )
}

fn is_progress(msg: &ClientMessage, wanted: BuildProgressPhase) -> bool {
    matches!(msg, ClientMessage::BuildProgress { phase, .. } if *phase == wanted)
}

fn phase_duration(timeline: &JobTimeline, phase: JobPhase) -> Duration {
    let spans = timeline.snapshot().spans;
    let of_phase = spans.iter().filter(|span| span.phase == phase);
    Duration::from_millis(of_phase.map(|span| span.end_ms - span.start_ms).sum())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_output_is_uploaded_while_its_download_runs() {
    let setup = EndToEndTestSetup::new().await;
    let nar = noise(32 * MIB);
    setup.add_upstream_output("out", &nar, &[FakeCacheReply::SlowAfter(24 * MIB)]);

    let job = setup.spawn_copy_outputs_job().await;
    setup
        .assert_chunk_reached_server_before_upload_stage_reported()
        .await;
    setup.fake_download_semaphore.add_permits(1);
    job.await.unwrap().unwrap();

    assert_eq!(setup.accepted_upload_bytes(), nar);
    assert_eq!(
        setup
            .received_message_positions_matching(is_stage_upload)
            .len(),
        1
    );
    let downloaded =
        setup.received_message_positions_matching(|m| is_progress(m, BuildProgressPhase::Download));
    let uploaded =
        setup.received_message_positions_matching(|m| is_progress(m, BuildProgressPhase::Upload));
    assert!(downloaded.last() < uploaded.first());
    setup.wait_until_downloads_empty().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_upload_time_leaves_out_a_paused_download_of_a_later_output() {
    const UPLOAD_DURATION_UNCHANGED_PERIOD: Duration = Duration::from_secs(1);
    for (size, sent_before_pause) in [(32 * MIB, 24 * MIB), (32 * MIB, 0), (MIB, 0)] {
        let setup = EndToEndTestSetup::new().await;
        setup.add_upstream_output("a", &noise(16 * MIB), &[FakeCacheReply::Whole]);
        let paused = FakeCacheReply::PauseAfter(sent_before_pause);
        setup.add_upstream_output("b", &noise(size), &[paused]);
        let updater = setup.updater().await;
        let timeline = Arc::clone(&updater.timeline);

        let job = setup.spawn_copy_job_with_updater(updater);
        let upload_durations = || {
            [JobPhase::Compress, JobPhase::NarPush, JobPhase::NarCompress]
                .map(|phase| phase_duration(&timeline, phase))
        };
        let durations_in_pause = tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                let before = upload_durations();
                tokio::time::sleep(UPLOAD_DURATION_UNCHANGED_PERIOD).await;
                if before.iter().all(|duration| !duration.is_zero()) && upload_durations() == before
                {
                    return before;
                }
            }
        })
        .await
        .expect("the upload time stands still while the download is paused");
        let released = std::time::Instant::now();
        assert!(
            setup
                .received_message_positions_matching(is_stage_upload)
                .is_empty()
        );
        setup.fake_download_semaphore.add_permits(1);
        job.await.unwrap().unwrap();

        let fetch = phase_duration(&timeline, JobPhase::SubstituteFetch);
        assert!(fetch >= UPLOAD_DURATION_UNCHANGED_PERIOD);
        let longest_growth = released.elapsed() + UPLOAD_DURATION_UNCHANGED_PERIOD / 2;
        for (duration, in_pause) in upload_durations().into_iter().zip(durations_in_pause) {
            assert!(
                duration <= in_pause + longest_growth,
                "{duration:?} after {in_pause:?}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_upload_time_leaves_out_the_waits_for_a_slow_download() {
    let setup = EndToEndTestSetup::new().await;
    setup.add_upstream_output(
        "out",
        &noise(32 * MIB),
        &[FakeCacheReply::SlowAfter(24 * MIB)],
    );
    let updater = setup.updater().await;
    let timeline = Arc::clone(&updater.timeline);

    let job = setup.spawn_copy_job_with_updater(updater);
    setup
        .assert_chunk_reached_server_before_upload_stage_reported()
        .await;
    job.await.unwrap().unwrap();

    let download = phase_duration(&timeline, JobPhase::SubstituteFetch);
    for phase in [JobPhase::Compress, JobPhase::NarPush] {
        let duration = phase_duration(&timeline, phase);
        assert!(!duration.is_zero(), "{phase:?}");
        assert!(
            duration < download / 2,
            "{phase:?} took {duration:?} of {download:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_small_output_is_uploaded_after_its_download() {
    let setup = EndToEndTestSetup::new().await;
    setup.add_upstream_output(
        "out",
        &noise(4 * MIB),
        &[FakeCacheReply::PauseAfter(3 * MIB)],
    );

    let job = setup.spawn_copy_outputs_job().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        setup
            .received_message_positions_matching(|m| matches!(
                m,
                ClientMessage::UploadRequest { .. }
            ))
            .is_empty()
    );
    setup.fake_download_semaphore.add_permits(1);
    job.await.unwrap().unwrap();

    assert_eq!(setup.accepted_upload_bytes(), noise(4 * MIB));
}

#[tokio::test(flavor = "multi_thread")]
async fn upstream_copy_job_sends_one_output_query_and_lookup() {
    let setup = EndToEndTestSetup::new().await;
    setup.add_upstream_output("out", &noise(1024), &[FakeCacheReply::Whole]);

    let job = setup.spawn_copy_outputs_job().await;
    job.await.unwrap().unwrap();

    let count_queries = |external_lookup| {
        setup
            .received_message_positions_matching(|m| {
                matches!(m, ClientMessage::CacheQuery { external, .. } if *external == external_lookup)
            })
            .len()
    };
    assert_eq!(count_queries(false), 1);
    assert_eq!(count_queries(true), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn copy_job_output_query_error_is_transient() {
    let setup = EndToEndTestSetup::new().await;
    let path = setup.add_upstream_output("out", &noise(1024), &[FakeCacheReply::NotFound]);
    setup.edit_upstream_output(&path, |output| output.narinfo.cached = false);
    setup.queries_left_to_fail.store(1, Ordering::SeqCst);

    assert_eq!(
        setup.run_failing_copy_job().await,
        (BuildFailureKind::Transient, Vec::new())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nar_with_another_hash_is_never_uploaded_completely() {
    for size in [4 * MIB, 32 * MIB, 1000] {
        let setup = EndToEndTestSetup::new().await;
        let path = setup.add_upstream_output("out", &noise(size), &[FakeCacheReply::Whole]);
        setup.edit_upstream_output(&path, |output| {
            output.narinfo.nar_hash = Some(sha256_nix32(b"another NAR"));
        });

        assert_eq!(
            setup.run_failing_copy_job().await,
            (BuildFailureKind::InputsUnavailable, vec![path])
        );
        setup.assert_uploads_cancelled_and_no_download_file().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nar_with_another_hash_is_never_uploaded_completely_to_any_target() {
    for reply in [
        UploadReply::Put,
        UploadReply::Multipart,
        UploadReply::Resume,
    ] {
        for hash_matches in [true, false] {
            let setup = EndToEndTestSetup::new().await;
            let path = setup.add_upstream_output("out", &noise(16 * MIB), &[FakeCacheReply::Whole]);
            setup.upload_replies.lock().push_back(reply);
            if hash_matches {
                setup.spawn_copy_outputs_job().await.await.unwrap().unwrap();
                assert_eq!(setup.count_finished_uploads(), 1);
                continue;
            }
            setup.edit_upstream_output(&path, |output| {
                output.narinfo.nar_hash = Some(sha256_nix32(b"another NAR"));
            });

            assert_eq!(
                setup.run_failing_copy_job().await,
                (BuildFailureKind::InputsUnavailable, vec![path])
            );
            setup.assert_uploads_cancelled_and_no_download_file().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nar_with_another_size_is_never_uploaded_completely() {
    for difference in [-1i64, 1] {
        let setup = EndToEndTestSetup::new().await;
        let path = setup.add_upstream_output("out", &noise(16 * MIB), &[FakeCacheReply::Whole]);
        setup.edit_upstream_output(&path, |output| {
            output.narinfo.nar_size = Some((16 * MIB as u64).saturating_add_signed(difference));
        });

        assert_eq!(
            setup.run_failing_copy_job().await,
            (BuildFailureKind::InputsUnavailable, vec![path])
        );
        setup.assert_uploads_cancelled_and_no_download_file().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_swapped_or_cut_off_object_is_an_unavailable_input() {
    let cut_off = |body: &mut Vec<u8>| body.truncate(12 * MIB);
    let swapped = |body: &mut Vec<u8>| *body = b"<html>Not here</html>".to_vec();
    for damage in [cut_off as fn(&mut Vec<u8>), swapped] {
        let setup = EndToEndTestSetup::new().await;
        let path = setup.add_upstream_output("out", &noise(32 * MIB), &[FakeCacheReply::Whole]);
        setup.edit_upstream_output(&path, |output| damage(&mut output.body));

        assert_eq!(
            setup.run_failing_copy_job().await,
            (BuildFailureKind::InputsUnavailable, vec![path])
        );
        setup.assert_uploads_cancelled_and_no_download_file().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_that_breaks_off_once_is_uploaded_from_its_repetition() {
    for first in [
        FakeCacheReply::BreakOffAfter(20 * MIB),
        FakeCacheReply::WrongByteAfter(20 * MIB),
    ] {
        let setup = EndToEndTestSetup::new().await;
        let nar = noise(32 * MIB);
        setup.add_upstream_output("out", &nar, &[first, FakeCacheReply::Whole]);

        setup.spawn_copy_outputs_job().await.await.unwrap().unwrap();

        assert_eq!(setup.count_finished_uploads(), 1);
        assert_eq!(setup.accepted_upload_bytes(), nar);
        setup.wait_until_downloads_empty().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_that_always_breaks_off_is_a_transient_failure() {
    let setup = EndToEndTestSetup::new().await;
    setup.add_upstream_output(
        "out",
        &noise(32 * MIB),
        &[FakeCacheReply::BreakOffAfter(20 * MIB)],
    );

    assert_eq!(
        setup.run_failing_copy_job().await,
        (BuildFailureKind::Transient, Vec::new())
    );
    setup.assert_uploads_cancelled_and_no_download_file().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_object_is_reported_before_any_upload() {
    let setup = EndToEndTestSetup::new().await;
    let path = setup.add_upstream_output("out", &noise(32 * MIB), &[FakeCacheReply::NotFound]);

    assert_eq!(
        setup.run_failing_copy_job().await,
        (BuildFailureKind::InputsUnavailable, vec![path])
    );
    assert!(
        setup
            .received_message_positions_matching(|m| matches!(
                m,
                ClientMessage::UploadRequest { .. }
                    | ClientMessage::JobUpdate {
                        update: JobUpdateKind::BuildOutput { .. },
                        ..
                    }
            ))
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_second_download_fails_the_job_with_its_own_cause() {
    let setup = EndToEndTestSetup::new().await;
    setup.add_upstream_output("a", &noise(16 * MIB), &[FakeCacheReply::Whole]);
    let missing = setup.add_upstream_output("b", &noise(16 * MIB), &[FakeCacheReply::NotFound]);

    assert_eq!(
        setup.run_failing_copy_job().await,
        (BuildFailureKind::InputsUnavailable, vec![missing])
    );
    setup.wait_until_downloads_empty().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_cache_ends_the_job_without_its_download() {
    let setup = EndToEndTestSetup::new().await;
    setup.add_upstream_output(
        "out",
        &noise(32 * MIB),
        &[FakeCacheReply::PauseAfter(24 * MIB)],
    );
    setup
        .upload_replies
        .lock()
        .push_back(UploadReply::CacheFull);

    assert_eq!(
        setup.run_failing_copy_job().await,
        (BuildFailureKind::CacheFull, Vec::new())
    );
    setup.wait_until_downloads_empty().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_upload_is_a_transient_failure() {
    let setup = EndToEndTestSetup::new().await;
    setup.add_upstream_output("out", &noise(16 * MIB), &[FakeCacheReply::Whole]);
    setup.upload_replies.lock().push_back(UploadReply::Reject);

    assert_eq!(
        setup.run_failing_copy_job().await,
        (BuildFailureKind::Transient, Vec::new())
    );
    setup.wait_until_downloads_empty().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_upload_sends_the_whole_nar_again() {
    let setup = EndToEndTestSetup::new().await;
    let nar = noise(16 * MIB);
    setup.add_upstream_output("out", &nar, &[FakeCacheReply::Whole]);
    setup.upload_replies.lock().push_back(UploadReply::Retry);

    setup.spawn_copy_outputs_job().await.await.unwrap().unwrap();

    assert_eq!(setup.count_finished_uploads(), 2);
    assert_eq!(setup.accepted_upload_bytes(), nar);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_download_ends_the_job_without_a_grant() {
    let setup = EndToEndTestSetup::new().await;
    setup.add_upstream_output(
        "out",
        &noise(32 * MIB),
        &[FakeCacheReply::BreakOffAfter(20 * MIB)],
    );
    setup.upload_replies.lock().push_back(UploadReply::NoGrant);

    assert_eq!(
        setup.run_failing_copy_job().await,
        (BuildFailureKind::Transient, Vec::new())
    );
    setup.assert_uploads_cancelled_and_no_download_file().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_aborted_job_cancels_its_upload_and_removes_the_download() {
    let setup = EndToEndTestSetup::new().await;
    setup.add_upstream_output(
        "out",
        &noise(32 * MIB),
        &[FakeCacheReply::SlowAfter(24 * MIB)],
    );

    let job = setup.spawn_copy_outputs_job().await;
    setup
        .assert_chunk_reached_server_before_upload_stage_reported()
        .await;
    job.abort();

    setup.assert_uploads_cancelled_and_no_download_file().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_connection_repeats_the_upload_during_the_same_download() {
    let setup = EndToEndTestSetup::new().await;
    let nar = noise(32 * MIB);
    setup.add_upstream_output("out", &nar, &[FakeCacheReply::SlowAfter(24 * MIB)]);
    let updater = setup.updater().await;
    let (writer, uploads, waiters) = (
        updater.writer.clone(),
        updater.uploads.clone(),
        Arc::clone(&updater.cache_waiters),
    );

    let job = setup.spawn_copy_job_with_updater(updater);
    setup
        .assert_chunk_reached_server_before_upload_stage_reported()
        .await;
    writer.detach();
    let (next_writer, reader, _flush) = ProtoConnection::open(&setup.server_url)
        .await
        .unwrap()
        .split();
    deliver_answers(reader, uploads, waiters);
    writer.attach(next_writer).await.unwrap();
    setup
        .wait_until_server_messages_match("a second upload request", |received| {
            let requests = received
                .iter()
                .filter(|m| matches!(m, ClientMessage::UploadRequest { .. }));
            requests.count() == 2
        })
        .await;
    setup.fake_download_semaphore.add_permits(1);
    job.await.unwrap().unwrap();

    assert_eq!(setup.count_finished_uploads(), 1);
    assert_eq!(setup.accepted_upload_bytes(), nar);
}
