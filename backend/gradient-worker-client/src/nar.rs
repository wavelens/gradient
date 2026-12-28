/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::io::{Read as _, Write as _};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use futures::StreamExt;
use gradient_util::nix_hash::nix32_encode;
use gradient_wire::messages::{ClientMessage, NAR_ZSTD_LEVEL};
use sha2::{Digest, Sha256};
use tracing::debug;

use gradient_util::store_path::nix_store_path;

use crate::connection::reconnecting::ReconnectingWriter;
use crate::nar_multipart::{PartSink, PartUploader};
use crate::upload::{Upload, UploadClient};
use gradient_wire::types::{
    CompletedMultipart, GrantTarget, JobPhase, NarUploadMetadata, UploadMetadata, UploadObject,
};

pub fn sha256_nix32(data: &[u8]) -> String {
    sha256_digest_nix32(&Sha256::digest(data))
}

pub fn sha256_digest_nix32(digest: &[u8]) -> String {
    format!("sha256:{}", nix32_encode(digest))
}

fn finalize_nix32(hasher: Sha256) -> String {
    sha256_digest_nix32(&hasher.finalize())
}

fn max_compression_threads() -> u32 {
    std::thread::available_parallelism()
        .map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX))
        .min(4)
}

const MT_MIN_BYTES: u64 = 8 * 1024 * 1024;

fn compression_threads(size_hint: Option<u64>) -> u32 {
    match size_hint {
        Some(size) if size < MT_MIN_BYTES => 1,
        _ => max_compression_threads(),
    }
}

pub fn nar_encoder<W: std::io::Write>(
    sink: W,
    threads: u32,
) -> Result<zstd::stream::Encoder<'static, W>> {
    let mut encoder =
        zstd::stream::Encoder::new(sink, NAR_ZSTD_LEVEL).context("create zstd encoder")?;
    if threads > 1 {
        encoder
            .multithread(threads)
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

fn part_to_send(part: Vec<u8>, produced: u64, resume_from: u64) -> Option<(u64, Vec<u8>)> {
    let (offset, range) = trim_for_resume(part.len(), produced, resume_from)?;
    if range.start == 0 && range.end == part.len() {
        Some((offset, part))
    } else {
        Some((offset, part[range].to_vec()))
    }
}

pub trait NarReader: Send + Sync {
    fn open(&self) -> Result<Box<dyn std::io::Read + Send + '_>>;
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

const RAW_CHUNK_BYTES: usize = 1 << 20;

enum NarChunks {
    Path(Box<harmonia_file_nar::NarByteStream>),
    Reader {
        chunks: tokio::sync::mpsc::Receiver<Result<Vec<u8>>>,
        reading: Option<tokio::task::JoinHandle<()>>,
    },
}

impl NarChunks {
    fn of_path(store_path: &str) -> Self {
        Self::Path(Box::new(harmonia_file_nar::NarByteStream::new(
            store_path.to_owned().into(),
        )))
    }

    fn of_reader(nar: std::sync::Arc<dyn NarReader>) -> Self {
        let (tx, chunks) = tokio::sync::mpsc::channel(2);
        let reading = tokio::task::spawn_blocking(move || {
            let mut reader = match nar.open() {
                Ok(reader) => reader,
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    return;
                }
            };
            loop {
                let mut chunk = Vec::with_capacity(RAW_CHUNK_BYTES);
                let read = (&mut reader)
                    .take(RAW_CHUNK_BYTES as u64)
                    .read_to_end(&mut chunk)
                    .context("read raw NAR");
                let last = !matches!(read, Ok(n) if n > 0);
                let sent = match read {
                    Ok(0) => return,
                    Ok(_) => tx.blocking_send(Ok(chunk)),
                    Err(e) => tx.blocking_send(Err(e)),
                };
                if last || sent.is_err() {
                    return;
                }
            }
        });
        Self::Reader {
            chunks,
            reading: Some(reading),
        }
    }

    async fn next(&mut self) -> Option<Result<Bytes>> {
        match self {
            Self::Path(nar) => nar
                .next()
                .await
                .map(|chunk| chunk.context("NAR stream error")),
            Self::Reader { chunks, reading } => match chunks.recv().await {
                Some(chunk) => Some(chunk.map(Bytes::from)),
                None => reading
                    .take()?
                    .await
                    .err()
                    .map(|e| Err(anyhow::anyhow!("reading the NAR ended early: {e}"))),
            },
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
}

pub async fn upload_nar(
    uploads: &UploadClient,
    job_id: &str,
    store_path: &str,
    source: NarSource<'_>,
    events: &mut (dyn FnMut(UploadEvent) + Send),
) -> Result<UploadedNar> {
    let store_path = nix_store_path(store_path);
    let object = UploadObject::Nar {
        store_path: store_path.clone(),
    };
    match source {
        NarSource::Path { meta } => {
            let path_meta = resolve_path_meta(meta, &store_path).await?;
            let nar_size = match path_meta.nar_size {
                Some(size) => size,
                None => measure_nar(&store_path).await?,
            };
            let threads = compression_threads(Some(nar_size));
            let mut upload = uploads.start(job_id, object, nar_size).await?;
            while let Some((request_id, target)) = upload.next_grant().await? {
                events(UploadEvent::Granted);
                let sent = send_nar(
                    uploads,
                    request_id,
                    &store_path,
                    NarChunks::of_path(&store_path),
                    threads,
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
        NarSource::Raw {
            nar,
            references,
            deriver,
            ca,
        } => {
            let source = NarSource::Stream {
                nar_size: nar.len() as u64,
                nar: std::sync::Arc::new(nar),
                references,
                deriver,
                ca,
            };
            Box::pin(upload_nar(uploads, job_id, &store_path, source, events)).await
        }
        NarSource::Stream {
            nar,
            nar_size,
            references,
            deriver,
            ca,
        } => {
            let path_meta = PathMeta {
                nar_size: Some(nar_size),
                references,
                deriver,
                ca,
            };
            let threads = compression_threads(Some(nar_size));
            let mut upload = uploads.start(job_id, object, nar_size).await?;
            while let Some((request_id, target)) = upload.next_grant().await? {
                events(UploadEvent::Granted);
                let sent = send_nar(
                    uploads,
                    request_id,
                    &store_path,
                    NarChunks::of_reader(std::sync::Arc::clone(&nar)),
                    threads,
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
    }
}

async fn send_nar(
    uploads: &UploadClient,
    request_id: u64,
    store_path: &str,
    nar: NarChunks,
    threads: u32,
    target: GrantTarget,
    events: &mut (dyn FnMut(UploadEvent) + Send),
) -> Result<(CompressedNarMeta, Option<CompletedMultipart>)> {
    let sent = match target {
        GrantTarget::Passthrough { resume_offset } => {
            debug!(store_path, resume_offset, "passthrough NAR upload");
            let mut passthrough =
                PassthroughStream::new(request_id, uploads.writer(), resume_offset);
            let meta = pack_in_parts(
                nar,
                threads,
                uploads.chunk_bytes(),
                &mut passthrough,
                events,
            )
            .await?;
            passthrough.finish().await?;
            (meta, None)
        }
        GrantTarget::Put { url } => {
            debug!(store_path, "presigned NAR upload");
            let (compressed, meta) = pack_compress(nar, threads, events).await?;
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
            let part_size = uploader.part_size();
            let meta = pack_in_parts(nar, threads, part_size, &mut uploader, events).await?;
            (meta, Some(uploader.finish().await?))
        }
        GrantTarget::Skip => bail!("a skipped upload has no transfer"),
    };
    events(UploadEvent::PartEnded(JobPhase::SendingNarBytes));
    Ok(sent)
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
    store_path: &str,
    source: &NarSource<'_>,
) -> Result<gradient_wire::types::UploadedNar> {
    let store_path = nix_store_path(store_path);
    let (chunks, path_meta) = match source {
        NarSource::Path { meta } => (
            NarChunks::of_path(&store_path),
            resolve_path_meta(*meta, &store_path).await?,
        ),
        NarSource::Raw {
            nar,
            references,
            deriver,
            ca,
        } => (
            NarChunks::of_reader(std::sync::Arc::new(nar.clone())),
            PathMeta {
                nar_size: Some(nar.len() as u64),
                references: references.clone(),
                deriver: deriver.clone(),
                ca: ca.clone(),
            },
        ),
        NarSource::Stream {
            nar,
            nar_size,
            references,
            deriver,
            ca,
        } => (
            NarChunks::of_reader(std::sync::Arc::clone(nar)),
            PathMeta {
                nar_size: Some(*nar_size),
                references: references.clone(),
                deriver: deriver.clone(),
                ca: ca.clone(),
            },
        ),
    };
    let threads = compression_threads(path_meta.nar_size);
    let (compressed, meta) = pack_compress(chunks, threads, &mut |_| {}).await?;
    Ok(gradient_wire::types::UploadedNar {
        store_path,
        data: Bytes::from(compressed),
        metadata: nar_metadata(meta, &path_meta, None),
    })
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

impl PartSink for PassthroughStream<'_> {
    async fn send_part(&mut self, part: Vec<u8>) -> Result<()> {
        let part_len = part.len() as u64;
        if let Some((offset, data)) = part_to_send(part, self.produced, self.resume_from) {
            self.writer
                .send_now(ClientMessage::UploadChunk {
                    request_id: self.request_id,
                    data: Bytes::from(data),
                    offset,
                    is_final: false,
                })
                .await?;
        }
        self.produced += part_len;
        Ok(())
    }
}

/// A multithreaded encoder is holding whole jobs back until `finish`, and that tail can grow to
/// tens of MiB. One passthrough frame over `MAX_PROTO_MESSAGE_SIZE` would close the session and
/// fail the job.
async fn pack_in_parts(
    mut nar: NarChunks,
    threads: u32,
    part_size: usize,
    sink: &mut impl PartSink,
    events: &mut (dyn FnMut(UploadEvent) + Send),
) -> Result<CompressedNarMeta> {
    events(UploadEvent::PartStarted(JobPhase::NarCompress));
    let mut encoder = nar_encoder(Vec::with_capacity(part_size * 2), threads)?;
    let mut file_hasher = Sha256::new();
    let mut nar_hasher = Sha256::new();
    let mut nar_size: u64 = 0;
    let mut file_size: u64 = 0;

    while let Some(chunk) = nar.next().await {
        let chunk = chunk?;
        nar_hasher.update(&chunk);
        nar_size += chunk.len() as u64;
        encoder.write_all(&chunk).context("compress with zstd")?;

        let buf = encoder.get_mut();
        while buf.len() >= part_size {
            let part: Vec<u8> = buf.drain(..part_size).collect();
            file_hasher.update(&part);
            file_size += part.len() as u64;
            events(UploadEvent::PartStarted(JobPhase::SendingNarBytes));
            sink.send_part(part).await?;
        }
        events(UploadEvent::Read(nar_size));
    }

    let remaining = encoder.finish().context("finish zstd encoder")?;
    events(UploadEvent::PartEnded(JobPhase::NarCompress));
    events(UploadEvent::PartStarted(JobPhase::SendingNarBytes));
    for part in remaining.chunks(part_size) {
        file_hasher.update(part);
        file_size += part.len() as u64;
        sink.send_part(part.to_vec()).await?;
    }

    Ok(CompressedNarMeta {
        file_hash: finalize_nix32(file_hasher),
        file_size,
        nar_hash: finalize_nix32(nar_hasher),
        nar_size,
    })
}

async fn pack_compress(
    mut nar: NarChunks,
    threads: u32,
    events: &mut (dyn FnMut(UploadEvent) + Send),
) -> Result<(Vec<u8>, CompressedNarMeta)> {
    events(UploadEvent::PartStarted(JobPhase::NarCompress));
    let mut encoder = nar_encoder(Vec::new(), threads)?;
    let mut nar_hasher = Sha256::new();
    let mut nar_size: u64 = 0;

    while let Some(chunk) = nar.next().await {
        let chunk = chunk?;
        nar_hasher.update(&chunk);
        nar_size += chunk.len() as u64;
        encoder.write_all(&chunk).context("compress with zstd")?;
        events(UploadEvent::Read(nar_size));
    }

    let compressed = encoder.finish().context("finish zstd encoder")?;
    let meta = CompressedNarMeta {
        file_hash: sha256_nix32(&compressed),
        file_size: compressed.len() as u64,
        nar_hash: finalize_nix32(nar_hasher),
        nar_size,
    };
    events(UploadEvent::PartEnded(JobPhase::NarCompress));
    Ok((compressed, meta))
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

    fn compress_nar(raw_nar: &[u8]) -> Result<(Vec<u8>, CompressedNarMeta)> {
        let nar_size = raw_nar.len() as u64;
        let nar_hash = sha256_nix32(raw_nar);

        let mut encoder = nar_encoder(
            Vec::with_capacity(raw_nar.len() / 2),
            compression_threads(Some(nar_size)),
        )?;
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
    use gradient_wire::session::frame::BULK_CHUNK_SIZE;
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
                    "job-small-chunks",
                    &path,
                    NarSource::Path { meta: None },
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
                    "job-123",
                    &path,
                    NarSource::Path { meta: Some(&meta) },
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
                upload_nar(uploads, "job-read", &path, source, &mut |e| events.push(e)).await
            },
        )
        .await;

        assert_eq!(events.first(), Some(&UploadEvent::Granted));
        let read: Vec<u64> = events[1..]
            .iter()
            .filter_map(|e| match e {
                UploadEvent::Read(n) => Some(*n),
                UploadEvent::Granted => panic!("a second grant: {events:?}"),
                UploadEvent::PartStarted(_) | UploadEvent::PartEnded(_) => None,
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
                    "job-123",
                    &path,
                    NarSource::Path { meta: None },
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
                    "job-tail",
                    &path,
                    NarSource::Path { meta: None },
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
                upload_nar(uploads, "job-resume", &store_path("r"), source, &mut |_| {}).await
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

    #[test]
    fn small_nars_compress_single_threaded() {
        assert_eq!(super::compression_threads(Some(1024)), 1);
        assert_eq!(
            super::compression_threads(Some(super::MT_MIN_BYTES)),
            super::max_compression_threads()
        );
        assert_eq!(
            super::compression_threads(None),
            super::max_compression_threads()
        );
    }

    #[test]
    fn part_to_send_moves_an_untrimmed_part() {
        let part = vec![7u8; 100];
        let src = part.as_ptr();
        let (offset, sent) = super::part_to_send(part, 200, 150).expect("part is past the resume");
        assert_eq!(offset, 200);
        assert_eq!(sent.as_ptr(), src, "an untrimmed part must not be copied");

        let (offset, sent) =
            super::part_to_send(vec![7u8; 100], 100, 150).expect("part straddles the resume");
        assert_eq!((offset, sent.len()), (150, 50));

        assert!(super::part_to_send(vec![7u8; 100], 0, 150).is_none());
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
                    "job-xyz",
                    &path,
                    NarSource::Path { meta: None },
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
                "job-multipart",
                &path,
                NarSource::Path { meta: None },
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
            "job-meta",
            &path,
            NarSource::Path {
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
                upload_nar(uploads, "job-raw", &store_path("raw"), source, &mut |_| {}).await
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
            "job-sizes",
            &store_path("sizes"),
            source,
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
                    "job-ca",
                    &store_path("hello-2.12"),
                    source,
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
                    "job-verbatim",
                    &store_path("verbatim"),
                    source,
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
