/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use futures::StreamExt;
use gradient_util::nix_hash::nix32_encode;
use gradient_wire::messages::{ClientMessage, NAR_ZSTD_LEVEL};
use sha2::{Digest, Sha256};
use tracing::{debug, warn};
use zstd::zstd_safe::CParameter;

use gradient_util::store_path::nix_store_path;

use crate::connection::reconnecting::ReconnectingWriter;
use crate::nar_multipart::PartUploader;
use crate::nar_send_compressed::{
    CompressionSemaphores, ExpectedUploadedNar, NarCompression, NarSourceError,
    UncompressedNarSource, spawn_nar_packing,
};
use crate::upload::{Upload, UploadClient, UploadJob};
use gradient_wire::constants::BULK_CHUNK_SIZE;
use gradient_wire::types::{
    CompletedMultipart, GrantTarget, JobPhase, NarUploadMetadata, UploadMetadata, UploadObject,
};

pub(crate) const ZSTD_JOB_SIZE: u32 = 1 << 20;

pub fn sha256_nix32(data: &[u8]) -> String {
    sha256_digest_nix32(&Sha256::digest(data))
}

pub fn sha256_digest_nix32(digest: &[u8]) -> String {
    format!("sha256:{}", nix32_encode(digest))
}

pub(crate) fn finalize_nix32(hasher: Sha256) -> String {
    sha256_digest_nix32(&hasher.finalize())
}

pub fn nar_encoder<W: std::io::Write>(
    sink: W,
    threads: u32,
) -> Result<zstd::stream::Encoder<'static, W>> {
    let mut encoder =
        zstd::stream::Encoder::new(sink, NAR_ZSTD_LEVEL).context("create zstd encoder")?;
    if threads > 0 {
        encoder
            .multithread(threads)
            .and_then(|()| encoder.set_parameter(CParameter::JobSize(ZSTD_JOB_SIZE)))
            .context("enable multithreaded zstd")?;
    }
    Ok(encoder)
}

fn trim_for_resume(
    part_len: usize,
    produced: u64,
    resume_from: u64,
) -> Option<(u64, std::ops::Range<usize>)> {
    let end = produced + part_len as u64;
    if end <= resume_from {
        None
    } else if produced >= resume_from {
        Some((produced, 0..part_len))
    } else {
        let skip = usize::try_from(resume_from - produced).unwrap_or(part_len);
        Some((resume_from, skip..part_len))
    }
}

#[async_trait::async_trait]
pub trait NarReader: Send + Sync {
    fn open(&self) -> Result<Box<dyn std::io::Read + Send + '_>>;

    fn start_count(&self) -> u64 {
        0
    }

    fn reader_blocked(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        None
    }

    async fn wait_until_upload_can_start(&self) -> Result<()> {
        Ok(())
    }

    async fn wait_for_download(&self) -> Result<()> {
        Ok(())
    }
}

impl NarReader for Vec<u8> {
    fn open(&self) -> Result<Box<dyn std::io::Read + Send + '_>> {
        Ok(Box::new(std::io::Cursor::new(self.as_slice())))
    }
}

pub enum NarSource<'a> {
    Path {
        meta: Option<&'a dyn PathMetaSource>,
    },
    Raw {
        nar: Vec<u8>,
        references: Vec<String>,
        deriver: Option<String>,
        ca: Option<String>,
    },
    Stream {
        nar: std::sync::Arc<dyn NarReader>,
        nar_size: u64,
        nar_hash: String,
        references: Vec<String>,
        deriver: Option<String>,
        ca: Option<String>,
    },
}

impl NarSource<'_> {
    pub fn nar_size(&self) -> Option<u64> {
        match self {
            NarSource::Path { .. } => None,
            NarSource::Raw { nar, .. } => Some(nar.len() as u64),
            NarSource::Stream { nar_size, .. } => Some(*nar_size),
        }
    }
}

#[derive(Clone)]
pub struct CompressedNarMeta {
    pub file_hash: String,
    pub file_size: u64,
    pub nar_hash: String,
    pub nar_size: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UploadedNar {
    pub nar_size: u64,
    pub file_size: u64,
}

impl std::ops::AddAssign for UploadedNar {
    fn add_assign(&mut self, other: Self) {
        self.nar_size += other.nar_size;
        self.file_size += other.file_size;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadEvent {
    Granted,
    Read(u64),
    PartStarted(JobPhase),
    PartEnded(JobPhase),
    WaitForDownload(bool),
}

pub async fn upload_nar(
    uploads: &UploadClient,
    job: &UploadJob,
    store_path: &str,
    source: &NarSource<'_>,
    events: &mut (dyn FnMut(UploadEvent) + Send),
) -> Result<UploadedNar> {
    if let NarSource::Stream { nar, .. } = source {
        events(UploadEvent::WaitForDownload(true));
        nar.wait_until_upload_can_start().await?;
        events(UploadEvent::WaitForDownload(false));
        let start_count = nar.start_count();
        let uploaded = upload_nar_once(uploads, job, store_path, source, events).await;
        let Err(e) = uploaded else {
            return uploaded;
        };
        if !e.is::<NarSourceError>() {
            return Err(e);
        }
        events(UploadEvent::WaitForDownload(true));
        nar.wait_for_download().await?;
        events(UploadEvent::WaitForDownload(false));
        if !can_repeat_upload_from_file(&e, nar.start_count() != start_count) {
            return Err(e);
        }
        warn!(
            store_path,
            error = format!("{e:#}"),
            "The download took too long or restarted from its first byte during the upload. The upload can now restart from the complete file."
        );
    }
    upload_nar_once(uploads, job, store_path, source, events).await
}

fn can_repeat_upload_from_file(error: &anyhow::Error, download_started_again: bool) -> bool {
    download_started_again
        || error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
        })
}

async fn upload_nar_once(
    uploads: &UploadClient,
    job: &UploadJob,
    store_path: &str,
    source: &NarSource<'_>,
    events: &mut (dyn FnMut(UploadEvent) + Send),
) -> Result<UploadedNar> {
    let store_path = nix_store_path(store_path);
    let object = UploadObject::Nar {
        store_path: store_path.clone(),
    };
    let (nar, path_meta) = split_nar_source(source, &store_path).await?;
    let nar_size = match path_meta.nar_size {
        Some(size) => size,
        None => measure_nar(&store_path).await?,
    };
    let mut upload = uploads.start(job, object, nar_size).await?;
    let mut before_grant = Some(uploads.spawn_nar_packing(nar.clone(), nar_size));
    while let Some((request_id, target)) = upload.next_grant().await? {
        events(UploadEvent::Granted);
        let compression = before_grant
            .take()
            .unwrap_or_else(|| uploads.spawn_nar_packing(nar.clone(), nar_size));
        let sent = send_nar(
            uploads,
            request_id,
            &store_path,
            compression,
            target,
            events,
        )
        .await;
        if let Some(uploaded) = settle(&mut upload, sent, &path_meta, events).await? {
            return Ok(uploaded);
        }
    }

    Ok(UploadedNar::default())
}

async fn send_nar(
    uploads: &UploadClient,
    request_id: u64,
    store_path: &str,
    mut compression: NarCompression,
    target: GrantTarget,
    events: &mut (dyn FnMut(UploadEvent) + Send),
) -> Result<(CompressedNarMeta, Option<CompletedMultipart>)> {
    events(UploadEvent::PartStarted(JobPhase::NarCompress));
    let sent = match target {
        GrantTarget::Passthrough { resume_offset } => {
            debug!(store_path, resume_offset, "passthrough NAR upload");
            let mut passthrough =
                PassthroughStream::new(request_id, uploads.writer(), resume_offset);
            while let Some(chunk) = next_chunk_with_progress(&mut compression, None, events).await {
                events(UploadEvent::PartStarted(JobPhase::SendingNarBytes));
                passthrough.send_bytes(chunk).await?;
            }
            let meta = compression.finish().await?;
            passthrough.finish().await?;
            (meta, None)
        }
        GrantTarget::Put { url } => {
            debug!(store_path, "presigned NAR upload");
            let mut compressed = Vec::new();
            while let Some(chunk) = next_chunk_with_progress(&mut compression, None, events).await {
                compressed.extend_from_slice(&chunk);
            }
            let meta = compression.finish().await?;
            events(UploadEvent::PartStarted(JobPhase::SendingNarBytes));
            http_put(url.as_full_url_with_access_credential_query(), compressed).await?;
            (meta, None)
        }
        GrantTarget::Multipart(grant) => {
            debug!(
                store_path,
                parts = grant.part_urls.len(),
                "presigned multipart NAR upload"
            );
            let mut uploader = PartUploader::new(&grant);
            while let Some(chunk) = next_chunk_with_progress(
                &mut compression,
                Some(uploader.part_task_sender()),
                events,
            )
            .await
            {
                events(UploadEvent::PartStarted(JobPhase::SendingNarBytes));
                uploader.send_bytes(&chunk).await?;
            }
            let meta = compression.finish().await?;
            (meta, Some(uploader.finish().await?))
        }
        GrantTarget::Skip => bail!("a skipped upload has no transfer"),
    };
    events(UploadEvent::PartEnded(JobPhase::SendingNarBytes));
    Ok(sent)
}

async fn next_chunk_with_progress(
    compression: &mut NarCompression,
    part_task_sender: Option<&tokio::sync::watch::Sender<()>>,
    events: &mut (dyn FnMut(UploadEvent) + Send),
) -> Option<Bytes> {
    let chunk = compression
        .next_with_reader_state(part_task_sender, &mut |blocked| {
            events(UploadEvent::WaitForDownload(blocked))
        })
        .await;
    events(UploadEvent::Read(compression.uncompressed_bytes_read()));
    if compression.is_finished() || chunk.is_none() {
        events(UploadEvent::PartEnded(JobPhase::NarCompress));
    }
    chunk
}

async fn settle(
    upload: &mut Upload<'_>,
    sent: Result<(CompressedNarMeta, Option<CompletedMultipart>)>,
    path: &PathMeta,
    events: &mut (dyn FnMut(UploadEvent) + Send),
) -> Result<Option<UploadedNar>> {
    let uploaded = sent.as_ref().ok().map(|(meta, _)| UploadedNar {
        nar_size: meta.nar_size,
        file_size: meta.file_size,
    });
    events(UploadEvent::PartStarted(JobPhase::NarStoreWait));
    let stored = upload
        .settle(sent.map(|(meta, multipart)| {
            UploadMetadata::Nar(Box::new(nar_metadata(meta, path, multipart)))
        }))
        .await?;
    events(UploadEvent::PartEnded(JobPhase::NarStoreWait));

    Ok(uploaded.filter(|_| stored))
}

fn nar_metadata(
    meta: CompressedNarMeta,
    path: &PathMeta,
    multipart: Option<CompletedMultipart>,
) -> NarUploadMetadata {
    NarUploadMetadata {
        file_hash: meta.file_hash,
        file_size: meta.file_size,
        nar_size: meta.nar_size,
        nar_hash: meta.nar_hash,
        references: path.references.clone(),
        deriver: path.deriver.clone(),
        ca: path.ca.clone(),
        multipart,
    }
}

pub async fn read_compress_nar(
    semaphores: &CompressionSemaphores,
    store_path: &str,
    source: &NarSource<'_>,
) -> Result<gradient_wire::types::UploadedNar> {
    let store_path = nix_store_path(store_path);
    let (nar, path_meta) = split_nar_source(source, &store_path).await?;
    let mut compression = spawn_nar_packing(semaphores, BULK_CHUNK_SIZE, nar, path_meta.nar_size);
    let mut compressed = Vec::new();
    while let Some(chunk) = compression.next().await {
        compressed.extend_from_slice(&chunk);
    }
    let meta = compression.finish().await?;
    Ok(gradient_wire::types::UploadedNar {
        store_path,
        data: Bytes::from(compressed),
        metadata: nar_metadata(meta, &path_meta, None),
    })
}

async fn split_nar_source(
    source: &NarSource<'_>,
    store_path: &str,
) -> Result<(UncompressedNarSource, PathMeta)> {
    let (nar, expected, nar_size, references, deriver, ca) = match source {
        NarSource::Path { meta } => {
            let path_meta = resolve_path_meta(*meta, store_path).await?;
            return Ok((
                UncompressedNarSource::Path(store_path.to_owned()),
                path_meta,
            ));
        }
        NarSource::Raw {
            nar,
            references,
            deriver,
            ca,
        } => {
            let nar_size = nar.len() as u64;
            let nar: std::sync::Arc<dyn NarReader> = std::sync::Arc::new(nar.clone());
            (nar, None, nar_size, references, deriver, ca)
        }
        NarSource::Stream {
            nar,
            nar_size,
            nar_hash,
            references,
            deriver,
            ca,
        } => (
            std::sync::Arc::clone(nar),
            Some(ExpectedUploadedNar {
                store_path: store_path.to_owned(),
                nar_hash: nar_hash.clone(),
                nar_size: *nar_size,
            }),
            *nar_size,
            references,
            deriver,
            ca,
        ),
    };
    let path_meta = PathMeta {
        nar_size: Some(nar_size),
        references: references.clone(),
        deriver: deriver.clone(),
        ca: ca.clone(),
    };
    Ok((UncompressedNarSource::Reader { nar, expected }, path_meta))
}

async fn measure_nar(store_path: &str) -> Result<u64> {
    let mut nar_stream = harmonia_file_nar::NarByteStream::new(store_path.to_owned().into());
    let mut size = 0u64;
    while let Some(chunk) = nar_stream.next().await {
        size += chunk.context("NAR stream error")?.len() as u64;
    }
    Ok(size)
}

struct PassthroughStream<'a> {
    request_id: u64,
    writer: &'a ReconnectingWriter,
    resume_from: u64,
    produced: u64,
}

impl<'a> PassthroughStream<'a> {
    fn new(request_id: u64, writer: &'a ReconnectingWriter, resume_from: u64) -> Self {
        Self {
            request_id,
            writer,
            resume_from,
            produced: 0,
        }
    }

    async fn send_bytes(&mut self, chunk: Bytes) -> Result<()> {
        if let Some((offset, range)) = trim_for_resume(chunk.len(), self.produced, self.resume_from)
        {
            self.writer
                .send_now(ClientMessage::UploadChunk {
                    request_id: self.request_id,
                    data: chunk.slice(range),
                    offset,
                    is_final: false,
                })
                .await?;
        }
        self.produced += chunk.len() as u64;
        Ok(())
    }

    async fn finish(self) -> Result<()> {
        self.writer
            .send_now(ClientMessage::UploadChunk {
                request_id: self.request_id,
                data: Bytes::new(),
                offset: self.produced,
                is_final: true,
            })
            .await?;
        Ok(())
    }
}

async fn http_put(url: &str, body: Vec<u8>) -> Result<()> {
    crate::object_put::put_object(url, body.into(), Some("application/x-nix-nar")).await?;
    Ok(())
}

#[derive(Debug, Default, Clone)]
pub struct PathMeta {
    pub nar_size: Option<u64>,
    pub references: Vec<String>,
    pub deriver: Option<String>,
    pub ca: Option<String>,
}

#[async_trait::async_trait]
pub trait PathMetaSource: Send + Sync {
    async fn path_meta(&self, store_path: &str) -> Option<PathMeta>;
}

/// A missing answer from a provided source is a hard error. Empty references would store an
/// incomplete `cached_path` row, and a later prefetch would fail with `path '...' is not valid`.
async fn resolve_path_meta(
    meta: Option<&dyn PathMetaSource>,
    store_path: &str,
) -> Result<PathMeta> {
    let Some(source) = meta else {
        return Ok(PathMeta::default());
    };
    source.path_meta(store_path).await.ok_or_else(|| {
        anyhow::anyhow!(
            "path metadata unavailable for {}; refusing to push NAR with incomplete cache entry",
            store_path
        )
    })
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::disallowed_methods,
        reason = "tests stand in for their peers by hand"
    )]

    use super::*;
    use std::io::Write as _;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    fn compress_nar(raw_nar: &[u8]) -> Result<(Vec<u8>, CompressedNarMeta)> {
        let nar_size = raw_nar.len() as u64;
        let nar_hash = sha256_nix32(raw_nar);

        let mut encoder = nar_encoder(Vec::with_capacity(raw_nar.len() / 2), 0)?;
        encoder.write_all(raw_nar).context("compress with zstd")?;
        let compressed = encoder.finish().context("finish zstd encoder")?;

        let meta = CompressedNarMeta {
            file_hash: sha256_nix32(&compressed),
            file_size: compressed.len() as u64,
            nar_hash,
            nar_size,
        };
        Ok((compressed, meta))
    }
    use crate::testing::upload_job;
    use gradient_wire::testing::MockProtoServer;
    use gradient_wire::testing::ServedUpload;
    use std::time::Duration;

    struct Unreachable;

    #[async_trait::async_trait]
    impl PathMetaSource for Unreachable {
        async fn path_meta(&self, _: &str) -> Option<PathMeta> {
            None
        }
    }

    struct Known(PathMeta);

    #[async_trait::async_trait]
    impl PathMetaSource for Known {
        async fn path_meta(&self, _: &str) -> Option<PathMeta> {
            Some(self.0.clone())
        }
    }

    fn store_path(name: &str) -> String {
        format!("/nix/store/{}-{name}", "b".repeat(32))
    }

    async fn client(url: &str) -> (UploadClient, tokio::task::JoinHandle<()>) {
        let conn = crate::connection::ProtoConnection::open(url).await.unwrap();
        let (writer, mut reader, _flush) = conn.split();
        let uploads = UploadClient::new(ReconnectingWriter::attached_to(writer), 4);
        let delivered = uploads.clone();
        let pump = tokio::spawn(async move {
            while let Some(msg) = reader.recv().await {
                delivered.deliver(msg);
            }
        });
        (uploads, pump)
    }

    async fn served<T>(
        target: GrantTarget,
        upload: impl AsyncFnOnce(&UploadClient) -> Result<T>,
    ) -> ServedUpload {
        served_in_chunks(BULK_CHUNK_SIZE, target, upload).await
    }

    async fn served_in_chunks<T>(
        chunk_bytes: usize,
        target: GrantTarget,
        upload: impl AsyncFnOnce(&UploadClient) -> Result<T>,
    ) -> ServedUpload {
        let server = MockProtoServer::bind().await;
        let url = server.url().to_owned();
        let script = tokio::spawn(async move {
            let mut sc = server.accept().await;
            sc.serve_upload(target).await.unwrap()
        });
        let (uploads, pump) = client(&url).await;
        let uploads = uploads.with_chunk_bytes(chunk_bytes);
        upload(&uploads).await.unwrap();
        pump.abort();
        script.await.unwrap()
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

    #[tokio::test]
    async fn passthrough_frames_follow_the_configured_chunk_bytes() {
        let dir = make_temp_store_path();
        std::fs::write(dir.join("noise"), noise(64 * 1024)).unwrap();
        let path = dir.to_str().unwrap().to_owned();

        let upload = served_in_chunks(
            4096,
            GrantTarget::Passthrough { resume_offset: 0 },
            async |uploads| {
                upload_nar(
                    uploads,
                    &upload_job("job-small-chunks"),
                    &path,
                    &NarSource::Path { meta: None },
                    &mut |_| {},
                )
                .await
            },
        )
        .await;

        let full = upload
            .chunks
            .iter()
            .filter(|(data, ..)| data.len() == 4096)
            .count();
        assert!(upload.chunks.iter().all(|(data, ..)| data.len() <= 4096));
        assert!(
            full >= 16,
            "64 KiB of noise is at least 16 full chunks, got {full}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_temp_store_path() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gradient-nar-test-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello"), b"gradient nar test data").unwrap();
        dir
    }

    #[tokio::test]
    async fn path_passthrough_carries_the_sources_references() {
        let dir = make_temp_store_path();
        let path = dir.to_str().unwrap().to_owned();
        let deriver = store_path("x.drv");
        let meta = Known(PathMeta {
            references: vec![format!("{}-dep", "c".repeat(32))],
            deriver: Some(deriver.clone()),
            ..Default::default()
        });

        let served = served(
            GrantTarget::Passthrough { resume_offset: 0 },
            async |uploads| {
                upload_nar(
                    uploads,
                    &upload_job("job-123"),
                    &path,
                    &NarSource::Path { meta: Some(&meta) },
                    &mut |_| {},
                )
                .await
            },
        )
        .await;

        assert_eq!(served.job_id, "job-123");
        assert_eq!(served.nar().references, [format!("{}-dep", "c".repeat(32))]);
        assert_eq!(served.nar().deriver.as_deref(), Some(deriver.as_str()));
        assert_eq!(
            served.size,
            served.nar().nar_size,
            "the request names the NAR size"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_path_upload_reports_its_grant_and_then_the_nar_bytes_it_read() {
        let dir = make_temp_store_path();
        let path = dir.to_str().unwrap().to_owned();
        let mut events = Vec::new();

        let served = served(
            GrantTarget::Passthrough { resume_offset: 0 },
            async |uploads| {
                let source = NarSource::Path { meta: None };
                upload_nar(uploads, &upload_job("job-read"), &path, &source, &mut |e| {
                    events.push(e)
                })
                .await
            },
        )
        .await;

        assert_eq!(events.first(), Some(&UploadEvent::Granted));
        let read: Vec<u64> = events[1..]
            .iter()
            .filter_map(|e| match e {
                UploadEvent::Read(n) => Some(*n),
                UploadEvent::Granted => panic!("a second grant: {events:?}"),
                UploadEvent::PartStarted(_)
                | UploadEvent::PartEnded(_)
                | UploadEvent::WaitForDownload(_) => None,
            })
            .collect();
        assert_eq!(read.last().copied(), Some(served.nar().nar_size));
        assert!(read.is_sorted());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn path_passthrough_sends_contiguous_zstd_chunks_and_an_empty_final() {
        let dir = make_temp_store_path();
        let path = dir.to_str().unwrap().to_owned();

        let served = served(
            GrantTarget::Passthrough { resume_offset: 0 },
            async |uploads| {
                upload_nar(
                    uploads,
                    &upload_job("job-123"),
                    &path,
                    &NarSource::Path { meta: None },
                    &mut |_| {},
                )
                .await
            },
        )
        .await;

        let mut expected = 0u64;
        for (data, offset, _) in &served.chunks {
            assert_eq!(*offset, expected, "chunks are contiguous");
            expected += data.len() as u64;
        }
        let (last, _, is_final) = served.chunks.last().unwrap();
        assert!(
            *is_final && last.is_empty(),
            "the stream closes with an empty final chunk"
        );
        let passed_through = served.passed_through();
        assert_eq!(passed_through.len() as u64, served.nar().file_size);
        assert_eq!(sha256_nix32(&passed_through), served.nar().file_hash);
        let decoded = zstd::decode_all(passed_through.as_slice()).unwrap();
        assert_eq!(decoded.len() as u64, served.nar().nar_size);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_large_final_flush_is_split_into_bulk_chunks() {
        let dir = make_temp_store_path();
        std::fs::write(dir.join("noise"), noise(12 * 1024 * 1024)).unwrap();
        let path = dir.to_str().unwrap().to_owned();

        let served = served(
            GrantTarget::Passthrough { resume_offset: 0 },
            async |uploads| {
                upload_nar(
                    uploads,
                    &upload_job("job-tail"),
                    &path,
                    &NarSource::Path { meta: None },
                    &mut |_| {},
                )
                .await
            },
        )
        .await;

        for (data, offset, _) in &served.chunks {
            assert!(
                data.len() <= BULK_CHUNK_SIZE,
                "a {} byte frame at offset {offset} exceeds the bulk chunk",
                data.len()
            );
        }
        let file_size = served.nar().file_size;
        assert_eq!(
            served.chunks.last().unwrap().1,
            file_size,
            "the final offset is the bytes sent"
        );
        assert!(
            file_size > 8 * 1024 * 1024,
            "the noise must not compress away, or the tail never exceeds a chunk"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_resumed_passthrough_sends_only_the_tail() {
        let raw = b"a raw nar long enough to resume part of it".to_vec();
        let (compressed, _) = compress_nar(&raw).unwrap();

        let served = served(
            GrantTarget::Passthrough { resume_offset: 3 },
            async |uploads| {
                let source = NarSource::Raw {
                    nar: raw.clone(),
                    references: vec![],
                    deriver: None,
                    ca: None,
                };
                upload_nar(
                    uploads,
                    &upload_job("job-resume"),
                    &store_path("r"),
                    &source,
                    &mut |_| {},
                )
                .await
            },
        )
        .await;

        assert_eq!(served.chunks.first().unwrap().1, 3);
        assert_eq!(served.passed_through(), compressed[3..]);
    }

    #[test]
    fn trim_for_resume_skips_trims_and_passes() {
        assert_eq!(super::trim_for_resume(100, 0, 150), None);
        assert_eq!(super::trim_for_resume(100, 100, 150), Some((150, 50..100)));
        assert_eq!(super::trim_for_resume(100, 200, 150), Some((200, 0..100)));
        assert_eq!(super::trim_for_resume(100, 0, 0), Some((0, 0..100)));
    }

    async fn one_shot_http_server() -> (String, tokio::task::JoinHandle<Vec<u8>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}/upload");

        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let mut total = 0;
            loop {
                let n = stream.read(&mut buf[total..]).await.unwrap();
                if n == 0 {
                    break;
                }
                total += n;
                if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            buf[..total].to_vec()
        });

        (url, handle)
    }

    #[tokio::test]
    async fn path_presigned_puts_and_finishes_with_its_metadata() {
        let dir = make_temp_store_path();
        let path = dir.to_str().unwrap().to_owned();
        let (http_url, http_task) = one_shot_http_server().await;

        let served = served(
            GrantTarget::Put {
                url: http_url.into(),
            },
            async |uploads| {
                upload_nar(
                    uploads,
                    &upload_job("job-xyz"),
                    &path,
                    &NarSource::Path { meta: None },
                    &mut |_| {},
                )
                .await
            },
        )
        .await;

        assert!(
            served.chunks.is_empty(),
            "a presigned upload passes nothing through"
        );
        let meta = served.nar();
        assert!(meta.file_size > 0 && meta.nar_size > 0);
        assert!(meta.file_hash.starts_with("sha256:"), "{}", meta.file_hash);
        assert!(meta.nar_hash.starts_with("sha256:"), "{}", meta.nar_hash);
        assert!(
            !http_task.await.unwrap().is_empty(),
            "the PUT reached the URL"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn path_multipart_uploads_parts_and_reports_their_etags() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, Request, ResponseTemplate};

        let dir = make_temp_store_path();
        let path = dir.to_str().unwrap().to_owned();

        let s3 = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(|req: &Request| {
                ResponseTemplate::new(200).insert_header("ETag", format!("\"{}\"", req.url.path()))
            })
            .mount(&s3)
            .await;
        let grant = gradient_wire::types::PresignedMultipart {
            upload_id: "up-1".into(),
            part_size: 16,
            part_urls: (1..=4096)
                .map(|i| format!("{}/{i:05}", s3.uri()))
                .map(Into::into)
                .collect(),
        };

        let served = served(GrantTarget::Multipart(grant), async |uploads| {
            upload_nar(
                uploads,
                &upload_job("job-multipart"),
                &path,
                &NarSource::Path { meta: None },
                &mut |_| {},
            )
            .await
        })
        .await;

        let meta = served.nar();
        let receipt = meta.multipart.as_ref().expect("a multipart receipt");
        let mut parts = s3.received_requests().await.unwrap();
        parts.sort_by(|a, b| a.url.path().cmp(b.url.path()));
        let expected_etags: Vec<String> = parts
            .iter()
            .map(|r| format!("\"{}\"", r.url.path()))
            .collect();
        assert_eq!(receipt.upload_id, "up-1");
        assert_eq!(receipt.etags, expected_etags);
        assert!(parts.len() > 1, "a 16-byte part size must split the NAR");
        let object: Vec<u8> = parts.iter().flat_map(|r| r.body.clone()).collect();
        assert_eq!(object.len() as u64, meta.file_size);
        assert_eq!(sha256_nix32(&object), meta.file_hash);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_upload_without_path_metadata_fails_before_its_request() {
        let dir = make_temp_store_path();
        let path = dir.to_str().unwrap().to_owned();
        let server = MockProtoServer::bind().await;
        let url = server.url().to_owned();
        let script = tokio::spawn(async move {
            let mut sc = server.accept().await;
            tokio::time::timeout(Duration::from_millis(300), sc.recv())
                .await
                .is_err()
        });
        let (uploads, _pump) = client(&url).await;

        let result = upload_nar(
            &uploads,
            &upload_job("job-meta"),
            &path,
            &NarSource::Path {
                meta: Some(&Unreachable),
            },
            &mut |_| {},
        )
        .await;

        assert!(result.is_err());
        assert!(script.await.unwrap(), "no upload request was sent");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn raw_passthrough_compresses_streams_and_confirms() {
        let raw = b"verbatim upstream nar payload".to_vec();

        let served = served(
            GrantTarget::Passthrough { resume_offset: 0 },
            async |uploads| {
                let source = NarSource::Raw {
                    nar: raw.clone(),
                    references: vec![],
                    deriver: None,
                    ca: None,
                };
                upload_nar(
                    uploads,
                    &upload_job("job-raw"),
                    &store_path("raw"),
                    &source,
                    &mut |_| {},
                )
                .await
            },
        )
        .await;

        assert_eq!(
            zstd::decode_all(served.passed_through().as_slice()).unwrap(),
            raw
        );
        assert_eq!(served.nar().nar_hash, sha256_nix32(&raw));
        assert_eq!(served.size, raw.len() as u64);
    }

    #[tokio::test]
    async fn the_compressed_bytes_wait_for_the_grant() {
        struct SignalsItsEnd(Vec<u8>, Arc<tokio::sync::Notify>);
        struct EndOfNar<'a>(&'a [u8], &'a tokio::sync::Notify);

        impl NarReader for SignalsItsEnd {
            fn open(&self) -> Result<Box<dyn std::io::Read + Send + '_>> {
                Ok(Box::new(EndOfNar(&self.0, &self.1)))
            }
        }
        impl std::io::Read for EndOfNar<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let read = self.0.read(buf)?;
                if read == 0 {
                    self.1.notify_one();
                }
                Ok(read)
            }
        }

        let raw = noise(3 * 1024 * 1024);
        let nar_read = Arc::new(tokio::sync::Notify::new());
        let server = MockProtoServer::bind().await;
        let url = server.url().to_owned();
        let script = tokio::spawn({
            let nar_read = Arc::clone(&nar_read);
            async move {
                let mut sc = server.accept().await;
                tokio::time::timeout(Duration::from_secs(20), nar_read.notified())
                    .await
                    .expect("the NAR is compressed before the grant");
                sc.serve_upload(GrantTarget::Passthrough { resume_offset: 0 })
                    .await
                    .unwrap()
            }
        });
        let (uploads, pump) = client(&url).await;
        let source = NarSource::Stream {
            nar_size: raw.len() as u64,
            nar_hash: sha256_nix32(&raw),
            nar: Arc::new(SignalsItsEnd(raw.clone(), nar_read)),
            references: vec![],
            deriver: None,
            ca: None,
        };

        let uploaded = upload_nar(
            &uploads,
            &upload_job("job"),
            &store_path("early"),
            &source,
            &mut |_| {},
        )
        .await
        .unwrap();
        pump.abort();
        let served = script.await.unwrap();

        assert_eq!(uploaded.nar_size, raw.len() as u64);
        assert_eq!(zstd::decode_all(&served.passed_through()[..]).unwrap(), raw);
    }

    struct TimeoutOnceNarSource {
        nar: Vec<u8>,
        opened: std::sync::atomic::AtomicU32,
        waited_for_download: std::sync::atomic::AtomicU32,
    }

    #[async_trait::async_trait]
    impl NarReader for TimeoutOnceNarSource {
        fn open(&self) -> Result<Box<dyn std::io::Read + Send + '_>> {
            struct TimedOut;
            impl std::io::Read for TimedOut {
                fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                    Err(std::io::ErrorKind::TimedOut.into())
                }
            }
            if self.opened.fetch_add(1, Ordering::SeqCst) == 0 {
                let stored = &self.nar[..self.nar.len() / 2];
                return Ok(Box::new(std::io::Read::chain(stored, TimedOut)));
            }
            Ok(Box::new(self.nar.as_slice()))
        }

        async fn wait_for_download(&self) -> Result<()> {
            self.waited_for_download.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn an_upload_that_waits_too_long_is_cancelled_and_repeated_after_the_download() {
        let nar = Arc::new(TimeoutOnceNarSource {
            nar: noise(3 * 1024 * 1024),
            opened: Default::default(),
            waited_for_download: Default::default(),
        });
        let server = MockProtoServer::bind().await;
        let url = server.url().to_owned();
        let script = tokio::spawn(async move {
            let mut sc = server.accept().await;
            let first = sc
                .recv_until(|msg| match msg {
                    ClientMessage::UploadRequest { request_id, .. } => Some(request_id),
                    _ => None,
                })
                .await
                .unwrap();
            sc.send(gradient_wire::messages::ServerMessage::UploadGrant {
                request_id: first,
                target: GrantTarget::Passthrough { resume_offset: 0 },
            })
            .await
            .unwrap();
            let cancelled = sc
                .recv_until(|msg| match msg {
                    ClientMessage::UploadCancel { request_id } => Some(request_id),
                    ClientMessage::UploadFinished { .. } => panic!("half a NAR is finished"),
                    _ => None,
                })
                .await
                .unwrap();
            assert_eq!(cancelled, first);
            sc.serve_upload(GrantTarget::Passthrough { resume_offset: 0 })
                .await
                .unwrap()
        });
        let (uploads, pump) = client(&url).await;
        let source = NarSource::Stream {
            nar: nar.clone(),
            nar_size: nar.nar.len() as u64,
            nar_hash: sha256_nix32(&nar.nar),
            references: vec![],
            deriver: None,
            ca: None,
        };

        upload_nar(
            &uploads,
            &upload_job("job"),
            &store_path("slow"),
            &source,
            &mut |_| {},
        )
        .await
        .unwrap();
        pump.abort();

        let served = script.await.unwrap();
        assert!(zstd::decode_all(&served.passed_through()[..]).unwrap() == nar.nar);
        assert_eq!(nar.waited_for_download.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_nar_that_differs_from_its_narinfo_is_not_compressed_to_its_end() {
        let raw = noise(3 * 1024 * 1024);
        let size = raw.len() as u64;
        let hash = sha256_nix32(&raw);
        let hex_hash = format!("sha256:{}", hex(&Sha256::digest(&raw)));
        for (nar_hash, nar_size, valid) in [
            (hash.clone(), size, true),
            (hex_hash, size, true),
            (sha256_nix32(b"other"), size, false),
            (hash.clone(), size - 1, false),
            (hash, size + 1, false),
        ] {
            let source = NarSource::Stream {
                nar: Arc::new(raw.clone()),
                nar_size,
                nar_hash,
                references: vec![],
                deriver: None,
                ca: None,
            };
            let packed = read_compress_nar(&CompressionSemaphores::default(), "p", &source).await;
            match packed {
                Ok(nar) => assert!(valid, "{:?}", nar.metadata),
                Err(e) => {
                    assert!(!valid, "{e:#}");
                    assert!(e.is::<NarSourceError>());
                    assert!(
                        e.chain()
                            .any(|c| c.is::<crate::nar_send_compressed::NarSizeOrHashMismatch>())
                    );
                }
            }
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[tokio::test]
    async fn an_upload_reports_the_sizes_it_confirmed() {
        let raw = b"verbatim upstream nar payload".to_vec();
        let server = MockProtoServer::bind().await;
        let url = server.url().to_owned();
        let script = tokio::spawn(async move {
            let mut sc = server.accept().await;
            sc.serve_upload(GrantTarget::Passthrough { resume_offset: 0 })
                .await
                .unwrap()
        });
        let (uploads, pump) = client(&url).await;
        let source = NarSource::Raw {
            nar: raw.clone(),
            references: vec![],
            deriver: None,
            ca: None,
        };

        let uploaded = upload_nar(
            &uploads,
            &upload_job("job-sizes"),
            &store_path("sizes"),
            &source,
            &mut |_| {},
        )
        .await
        .unwrap();
        pump.abort();
        let served = script.await.unwrap();

        assert_eq!(uploaded.nar_size, raw.len() as u64);
        assert_eq!(uploaded.file_size, served.nar().file_size);
        assert!(uploaded.file_size > 0);
    }

    #[tokio::test]
    async fn raw_source_threads_content_address() {
        let ca = "fixed:r:sha256:1b8m03r63zqhnjf7l5wnldhh7c134ap5vpj0850ymkq1iyzicy5s";
        let (http_url, _http_task) = one_shot_http_server().await;

        let served = served(
            GrantTarget::Put {
                url: http_url.into(),
            },
            async |uploads| {
                let source = NarSource::Raw {
                    nar: b"abc".to_vec(),
                    references: vec![],
                    deriver: None,
                    ca: Some(ca.to_owned()),
                };
                upload_nar(
                    uploads,
                    &upload_job("job-ca"),
                    &store_path("hello-2.12"),
                    &source,
                    &mut |_| {},
                )
                .await
            },
        )
        .await;

        assert_eq!(served.nar().ca.as_deref(), Some(ca));
    }

    #[tokio::test]
    async fn raw_presigned_puts_and_confirms() {
        let raw = b"verbatim upstream nar payload".to_vec();
        let (http_url, http_task) = one_shot_http_server().await;

        let served = served(
            GrantTarget::Put {
                url: http_url.into(),
            },
            async |uploads| {
                let source = NarSource::Raw {
                    nar: raw.clone(),
                    references: vec![],
                    deriver: None,
                    ca: None,
                };
                upload_nar(
                    uploads,
                    &upload_job("job-verbatim"),
                    &store_path("verbatim"),
                    &source,
                    &mut |_| {},
                )
                .await
            },
        )
        .await;

        assert_eq!(served.nar().nar_hash, sha256_nix32(&raw));
        assert_eq!(served.nar().nar_size, raw.len() as u64);
        assert!(
            !http_task.await.unwrap().is_empty(),
            "the PUT reached the URL"
        );
    }
}
