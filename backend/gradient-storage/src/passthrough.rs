/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use gradient_types::NAR_CHUNK_BYTES_RANGE;
use gradient_util::telemetry::{STATS, metric};
use gradient_wire::messages::ServerMessage;
use gradient_wire::session::frame::{MAX_PROTO_MESSAGE_SIZE, ProtoWriter, send_server_msg};
use tracing::{error, trace, warn};

use crate::{NarSource, NarStore};

const _: () = assert!(*NAR_CHUNK_BYTES_RANGE.end() * 2 <= MAX_PROTO_MESSAGE_SIZE as u64);

pub struct PassthroughLimits {
    pub open: Duration,
    pub chunk_read: Duration,
    pub chunk_bytes: usize,
}

pub struct PassthroughRequest<'a> {
    pub job_id: &'a str,
    pub store_path: &'a str,
    pub key: &'a str,
    pub resume_from: u64,
    pub client_token: Option<&'a str>,
}

#[derive(Debug, thiserror::Error)]
pub enum PassthroughError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Aborted(String),
}

/// A `NotFound` sends nothing: the caller decides between `NarUnavailable` and another source.
/// Every other failure is a `NarAbort`, retried without touching the cache.
enum Failure {
    NotFound,
    StorageTimeout,
    StorageError,
    SendStalled,
    Stopped,
}

impl Failure {
    fn is_missing(&self) -> bool {
        matches!(self, Self::NotFound)
    }

    fn label(&self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::StorageTimeout => "storage_timeout",
            Self::StorageError => "storage_error",
            Self::SendStalled => "send_stalled",
            Self::Stopped => "stopped",
        }
    }
}

async fn fail_transfer(
    writer: &ProtoWriter,
    job_id: &str,
    store_path: &str,
    failure: Failure,
    reason: String,
) -> PassthroughError {
    STATS.record(metric::NAR_SERVE_FAILURES, failure.label(), 1.0);

    if failure.is_missing() {
        return PassthroughError::NotFound(reason);
    }

    let _ = send_server_msg(
        writer,
        &ServerMessage::NarAbort {
            job_id: job_id.to_owned(),
            store_path: store_path.to_owned(),
            reason: reason.clone(),
        },
    )
    .await;

    PassthroughError::Aborted(reason)
}

pub trait SendChunkCheck: Send {
    fn wait_for_chunk(&mut self) -> impl Future<Output = bool> + Send;
}

impl SendChunkCheck for () {
    async fn wait_for_chunk(&mut self) -> bool {
        true
    }
}

pub async fn send_nar(
    store: &NarStore,
    writer: &ProtoWriter,
    req: PassthroughRequest<'_>,
    limits: PassthroughLimits,
    check: &mut impl SendChunkCheck,
) -> Result<u64, PassthroughError> {
    let PassthroughRequest {
        job_id,
        store_path,
        key,
        resume_from,
        client_token,
    } = req;
    let PassthroughLimits {
        open: storage_open_timeout,
        chunk_read: chunk_read_timeout,
        chunk_bytes,
    } = limits;

    let open = |offset: u64| async move {
        tokio::time::timeout(storage_open_timeout, store.open(key, offset)).await
    };

    let mut source = match open(resume_from).await {
        Ok(Ok(Some(source))) => source,
        Ok(Ok(None)) => {
            let reason = format!("NAR not found in cache for {store_path}");
            return Err(fail_transfer(writer, job_id, store_path, Failure::NotFound, reason).await);
        }
        Ok(Err(e)) => {
            let reason = format!("nar_storage.open({key}) failed: {e}");
            error!(%store_path, error = %e, "NAR storage read error");
            return Err(
                fail_transfer(writer, job_id, store_path, Failure::StorageError, reason).await,
            );
        }
        Err(_) => {
            let reason = format!(
                "nar_storage.open({key}) timed out after {}s",
                storage_open_timeout.as_secs()
            );
            warn!(%store_path, "NAR storage open timed out");
            return Err(
                fail_transfer(writer, job_id, store_path, Failure::StorageTimeout, reason).await,
            );
        }
    };

    let size = source.size();

    // The stored object is immutable per key, so key and size make the pull token. A worker
    // holding an outdated token restarts from 0.
    let server_token = size.map(|size| format!("{key}-{size}"));
    let restart = match (size, &server_token) {
        (Some(size), Some(token)) => resume_from > size || client_token.is_some_and(|t| t != token),
        _ => resume_from > 0,
    };
    let mut start = resume_from;
    if restart {
        match open(0).await {
            Ok(Ok(Some(s))) => {
                source = s;
                start = 0;
            }
            reopened => {
                let failure = match reopened {
                    Err(_) => Failure::StorageTimeout,
                    _ => Failure::StorageError,
                };
                let reason = format!("failed to reopen {store_path} for fresh transfer");
                return Err(fail_transfer(writer, job_id, store_path, failure, reason).await);
            }
        }
    }

    if let (Some(total_bytes), Some(stream_token)) = (size, server_token) {
        send_server_msg(
            writer,
            &ServerMessage::NarStreamHeader {
                job_id: job_id.to_owned(),
                store_path: store_path.to_owned(),
                total_bytes,
                stream_token,
            },
        )
        .await
        .ok();
    }

    let mut stream = match source {
        NarSource::Hot(bytes) => {
            let tail = bytes.slice(usize::try_from(start).unwrap_or(0)..);
            futures::stream::once(async move { Ok(tail) }).boxed()
        }
        NarSource::Stream { stream, .. } => stream,
    };

    let mut buf: Vec<u8> = Vec::with_capacity(chunk_bytes);
    let mut offset: u64 = start;
    let mut total: u64 = 0;
    let mut chunks_sent: u64 = 0;

    loop {
        if !check.wait_for_chunk().await {
            let reason = format!("transfer of {store_path} stopped");
            return Err(fail_transfer(writer, job_id, store_path, Failure::Stopped, reason).await);
        }
        let next = tokio::time::timeout(chunk_read_timeout, stream.next()).await;
        let item = match next {
            Ok(Some(x)) => x,
            Ok(None) => break,
            Err(_) => {
                let reason = format!(
                    "NAR storage read stalled > {}s mid-transfer",
                    chunk_read_timeout.as_secs()
                );
                warn!(%store_path, "NAR storage read stall");
                return Err(fail_transfer(
                    writer,
                    job_id,
                    store_path,
                    Failure::StorageTimeout,
                    reason,
                )
                .await);
            }
        };
        let bytes = match item {
            Ok(b) => b,
            Err(e) => {
                let reason = format!("NAR storage stream error: {e}");
                error!(%store_path, error = %e, "NAR storage stream error");
                return Err(fail_transfer(
                    writer,
                    job_id,
                    store_path,
                    Failure::StorageError,
                    reason,
                )
                .await);
            }
        };

        let mut slice = &bytes[..];
        while !slice.is_empty() {
            let want = chunk_bytes - buf.len();
            let take = slice.len().min(want);
            buf.extend_from_slice(&slice[..take]);
            slice = &slice[take..];
            if buf.len() == chunk_bytes {
                let chunk = std::mem::replace(&mut buf, Vec::with_capacity(chunk_bytes));
                let chunk_len = chunk.len() as u64;
                if send_server_msg(
                    writer,
                    &ServerMessage::NarPush {
                        job_id: job_id.to_owned(),
                        store_path: store_path.to_owned(),
                        data: Bytes::from(chunk),
                        offset,
                        is_final: false,
                    },
                )
                .await
                .is_err()
                {
                    let reason = format!("WebSocket send stalled mid-NarPush at offset {offset}");
                    return Err(fail_transfer(
                        writer,
                        job_id,
                        store_path,
                        Failure::SendStalled,
                        reason,
                    )
                    .await);
                }
                offset += chunk_len;
                total += chunk_len;
                chunks_sent += 1;
            }
        }
    }

    let final_len = buf.len() as u64;
    if send_server_msg(
        writer,
        &ServerMessage::NarPush {
            job_id: job_id.to_owned(),
            store_path: store_path.to_owned(),
            data: Bytes::from(buf),
            offset,
            is_final: true,
        },
    )
    .await
    .is_err()
    {
        let reason = format!("WebSocket send stalled on final NarPush at offset {offset}");
        return Err(fail_transfer(writer, job_id, store_path, Failure::SendStalled, reason).await);
    }
    total += final_len;
    chunks_sent += 1;

    trace!(%store_path, bytes = total, chunks = chunks_sent, "NarRequest served (streaming)");
    Ok(total)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gradient_wire::PROTO_VERSIONS;
    use gradient_wire::codec::from_bytes;
    use gradient_wire::constants::BULK_CHUNK_SIZE;
    use gradient_wire::messages::ServerMessage;
    use tempfile::TempDir;

    use super::*;

    const HASH: &str = "0c5bbq5r7gbpcbym1ilmd0r3mcjq7dfy";
    const PATH: &str = "/nix/store/0c5bbq5r7gbpcbym1ilmd0r3mcjq7dfy-hello";

    fn limits() -> PassthroughLimits {
        PassthroughLimits {
            open: Duration::from_secs(5),
            chunk_read: Duration::from_secs(5),
            chunk_bytes: BULK_CHUNK_SIZE,
        }
    }

    fn empty_store() -> (TempDir, NarStore) {
        let dir = TempDir::new().expect("tempdir");
        let store = NarStore::local(dir.path()).expect("local store");
        (dir, store)
    }

    async fn stored(len: usize) -> (TempDir, NarStore) {
        let (dir, store) = empty_store();
        store.put(HASH, vec![7; len]).await.expect("put");
        (dir, store)
    }

    async fn serve(
        store: &NarStore,
        store_path: &str,
        resume_from: u64,
        client_token: Option<&str>,
    ) -> (Result<u64, PassthroughError>, Vec<ServerMessage>) {
        serve_within(store, HASH, store_path, resume_from, client_token, limits()).await
    }

    async fn serve_within(
        store: &NarStore,
        key: &str,
        store_path: &str,
        resume_from: u64,
        client_token: Option<&str>,
        limits: PassthroughLimits,
    ) -> (Result<u64, PassthroughError>, Vec<ServerMessage>) {
        let (writer, mut sent) = ProtoWriter::spy(Duration::from_secs(5));
        let req = PassthroughRequest {
            job_id: "build:1",
            store_path,
            key,
            resume_from,
            client_token,
        };
        let result = send_nar(store, &writer, req, limits, &mut ()).await;
        drop(writer);
        let mut frames = Vec::new();
        while let Some(bytes) = sent.recv().await {
            frames.push(from_bytes(bytes, *PROTO_VERSIONS.end()).expect("decode"));
        }
        (result, frames)
    }

    #[tokio::test]
    async fn the_key_names_the_object_and_the_store_path_only_the_messages() {
        let (_dir, store) = empty_store();
        store.put("0abcnarhash", vec![9; 10]).await.expect("put");
        let (writer, mut sent) = ProtoWriter::spy(Duration::from_secs(5));
        let req = PassthroughRequest {
            job_id: "build:1",
            store_path: PATH,
            key: "0abcnarhash",
            resume_from: 0,
            client_token: None,
        };
        let result = send_nar(&store, &writer, req, limits(), &mut ()).await;
        drop(writer);
        assert_eq!(result.expect("sent"), 10);
        let header =
            from_bytes(sent.recv().await.expect("header"), *PROTO_VERSIONS.end()).expect("decode");
        assert!(matches!(
            header,
            ServerMessage::NarStreamHeader { store_path, stream_token, .. }
                if store_path == PATH && stream_token == "0abcnarhash-10"
        ));
    }

    fn first_push_offset(frames: &[ServerMessage]) -> u64 {
        frames
            .iter()
            .find_map(|m| match m {
                ServerMessage::NarPush { offset, .. } => Some(*offset),
                _ => None,
            })
            .expect("a NarPush frame")
    }

    #[tokio::test]
    async fn streams_a_header_then_bulk_chunks_then_a_final_frame() {
        let len = BULK_CHUNK_SIZE + BULK_CHUNK_SIZE / 2;
        let (_dir, store) = stored(len).await;
        let (result, frames) = serve(&store, PATH, 0, None).await;
        assert_eq!(result.expect("served"), len as u64);
        let ServerMessage::NarStreamHeader {
            total_bytes,
            stream_token,
            ..
        } = &frames[0]
        else {
            panic!("header first, got {frames:?}");
        };
        assert_eq!(*total_bytes, len as u64);
        assert_eq!(stream_token.as_str(), format!("{HASH}-{len}"));
        assert!(matches!(
            &frames[1],
            ServerMessage::NarPush { offset: 0, is_final: false, data, .. } if data.len() == BULK_CHUNK_SIZE
        ));
        assert!(matches!(
            &frames[2],
            ServerMessage::NarPush { is_final: true, offset, .. } if *offset == BULK_CHUNK_SIZE as u64
        ));
    }

    #[tokio::test]
    async fn pushes_follow_the_configured_chunk_bytes() {
        let (_dir, store) = stored(2500).await;
        let small = PassthroughLimits {
            chunk_bytes: 1000,
            ..limits()
        };
        let (_, frames) = serve_within(&store, HASH, PATH, 0, None, small).await;
        let pushes: Vec<(usize, bool)> = frames
            .iter()
            .filter_map(|m| match m {
                ServerMessage::NarPush { data, is_final, .. } => Some((data.len(), *is_final)),
                _ => None,
            })
            .collect();
        assert_eq!(pushes, [(1000, false), (1000, false), (500, true)]);
    }

    #[tokio::test]
    async fn a_matching_token_resumes_from_the_offset() {
        let (_dir, store) = stored(1000).await;
        let (_, frames) = serve(&store, PATH, 100, Some(&format!("{HASH}-1000"))).await;
        assert_eq!(first_push_offset(&frames), 100);
    }

    #[tokio::test]
    async fn a_stale_token_or_an_offset_past_the_end_restarts_from_zero() {
        let (_dir, store) = stored(1000).await;
        let (_, stale) = serve(&store, PATH, 100, Some(&format!("{HASH}-1"))).await;
        assert_eq!(first_push_offset(&stale), 0);

        let (_, past_end) = serve(&store, PATH, 1001, None).await;
        assert_eq!(first_push_offset(&past_end), 0);
    }

    async fn send_nar_from_offset(
        resume_from: u64,
    ) -> (Result<u64, PassthroughError>, Vec<ServerMessage>, Vec<u8>) {
        let tmp = TempDir::new().expect("tempdir");
        let (store, _server) = crate::nix_store::start_mock_nix_daemon_store(&tmp).await;
        let (metadata, nar) =
            crate::nix_store::add_single_file_nar_to_host_store_with_gc_root(&store, '1').await;
        let key = format!("/nix/store/{}", metadata.path);
        let (result, frames) = serve_within(&store, &key, PATH, resume_from, None, limits()).await;
        (result, frames, nar.to_vec())
    }

    fn concat_nar_push_chunks(frames: &[ServerMessage]) -> Vec<u8> {
        frames
            .iter()
            .filter_map(|m| match m {
                ServerMessage::NarPush { data, .. } => Some(data.to_vec()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    #[tokio::test]
    async fn send_nar_skips_header_for_unknown_size() {
        let (result, frames, nar) = send_nar_from_offset(0).await;
        let pushed = concat_nar_push_chunks(&frames);
        assert_eq!(result.expect("served"), pushed.len() as u64);
        assert_eq!(zstd::decode_all(pushed.as_slice()).expect("zstd"), nar);
        assert!(matches!(
            &frames[0],
            ServerMessage::NarPush { offset: 0, .. }
        ));
        assert!(
            !frames
                .iter()
                .any(|m| matches!(m, ServerMessage::NarStreamHeader { .. })),
            "{frames:?}"
        );
    }

    #[tokio::test]
    async fn send_nar_restarts_resume_for_unknown_size() {
        let (result, frames, nar) = send_nar_from_offset(4096).await;
        let pushed = concat_nar_push_chunks(&frames);
        assert_eq!(result.expect("served"), pushed.len() as u64);
        assert_eq!(first_push_offset(&frames), 0);
        assert_eq!(zstd::decode_all(pushed.as_slice()).expect("zstd"), nar);
    }

    #[tokio::test]
    async fn a_missing_object_reports_not_found_and_leaves_the_answer_to_the_caller() {
        let (_dir, store) = empty_store();
        let (result, frames) = serve(&store, PATH, 0, None).await;
        assert!(matches!(result, Err(PassthroughError::NotFound(_))));
        assert!(frames.is_empty(), "{frames:?}");
    }

    #[tokio::test]
    async fn a_storage_open_that_times_out_aborts_without_claiming_the_nar_is_gone() {
        let hung = object_store::throttle::ThrottledStore::new(
            object_store::memory::InMemory::new(),
            object_store::throttle::ThrottleConfig {
                wait_get_per_call: Duration::from_secs(3600),
                ..Default::default()
            },
        );
        let store = NarStore::over(std::sync::Arc::new(hung));
        let short = PassthroughLimits {
            open: Duration::from_millis(50),
            ..limits()
        };
        let (result, frames) = serve_within(&store, HASH, PATH, 0, None, short).await;
        assert!(
            matches!(result, Err(PassthroughError::Aborted(_))),
            "{result:?}"
        );
        assert!(
            matches!(frames.as_slice(), [ServerMessage::NarAbort { .. }]),
            "{frames:?}"
        );
    }

    fn failures(label: &str) -> i64 {
        gradient_util::telemetry::STATS
            .snapshot()
            .iter()
            .filter(|(k, _)| {
                k.metric == gradient_util::telemetry::metric::NAR_SERVE_FAILURES && k.label == label
            })
            .map(|(_, a)| a.count)
            .sum()
    }

    #[tokio::test]
    async fn a_missing_nar_is_recorded_as_not_found() {
        let before = failures("not_found");
        let (_dir, store) = empty_store();
        let _ = serve(&store, PATH, 0, None).await;

        assert!(failures("not_found") > before);
    }

    #[test]
    fn only_not_found_answers_unavailable() {
        assert!(Failure::NotFound.is_missing());
        for f in [
            Failure::StorageTimeout,
            Failure::StorageError,
            Failure::SendStalled,
        ] {
            assert!(!f.is_missing(), "{}", f.label());
        }
    }
}
