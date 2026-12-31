/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::io::{Read as _, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;

use anyhow::{Context, Result};
use bytes::Bytes;
use futures::StreamExt as _;
use gradient_util::nix_hash::normalize_nar_hash;
use sha2::{Digest as _, Sha256};
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinSet;

use crate::nar::{CompressedNarMeta, NarReader, ZSTD_JOB_SIZE, finalize_nix32, nar_encoder};

const MIN_CHUNK_CHANNEL_CAPACITY: usize = 32;
pub const LARGE_NAR_MIN_UNCOMPRESSED_BYTES: u64 = 8 * 1024 * 1024;
const SMALL_NAR_COMPRESSED_MAX_BYTES: usize = 9 * 1024 * 1024;
const MIN_THREADS_PER_NAR: u32 = 2;
const MAX_THREADS_PER_NAR: u32 = 8;
const RAW_CHUNK_BYTES: usize = 1 << 20;
const CHUNKS_BETWEEN_THREADS: usize = 4;

#[derive(Clone)]
pub struct CompressionSemaphores {
    small_nar_compress_slots: Arc<Semaphore>,
    zstd_thread_limit: Arc<Semaphore>,
}

impl Default for CompressionSemaphores {
    fn default() -> Self {
        let available_cores = std::thread::available_parallelism().map_or(1, usize::from);
        Self {
            small_nar_compress_slots: Arc::new(Semaphore::new(available_cores.div_ceil(2))),
            zstd_thread_limit: Arc::new(Semaphore::new(available_cores)),
        }
    }
}

#[derive(Clone)]
pub(crate) enum UncompressedNarSource {
    Path(String),
    Reader {
        nar: Arc<dyn NarReader>,
        expected: Option<ExpectedUploadedNar>,
    },
}

#[derive(Debug, Clone)]
pub struct ExpectedUploadedNar {
    pub store_path: String,
    pub nar_hash: String,
    pub nar_size: u64,
}

#[derive(Debug)]
pub struct NarSizeOrHashMismatch {
    pub expected: ExpectedUploadedNar,
    pub measured_size: u64,
    pub measured_hash: Option<String>,
}

impl std::fmt::Display for NarSizeOrHashMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ExpectedUploadedNar {
            store_path,
            nar_hash,
            nar_size,
        } = &self.expected;
        let measured_size = self.measured_size;
        match &self.measured_hash {
            Some(measured_hash) => write!(
                f,
                "The narinfo reports hash {nar_hash} and size {nar_size} bytes, but the NAR for {store_path} has hash {measured_hash} and size {measured_size} bytes"
            ),
            None => write!(
                f,
                "The narinfo reports a size of {nar_size} bytes, but the NAR for {store_path} is larger"
            ),
        }
    }
}

impl std::error::Error for NarSizeOrHashMismatch {}

#[derive(Debug)]
pub(crate) struct NarSourceError;

impl std::fmt::Display for NarSourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Failed to read, verify, or compress the NAR for upload")
    }
}

impl UncompressedNarSource {
    fn check_announced_size_hash(&self, nar_size: u64, nar_hash: Option<&str>) -> Result<()> {
        let Self::Reader {
            expected: Some(expected),
            ..
        } = self
        else {
            return Ok(());
        };
        let matches = match nar_hash {
            Some(nar_hash) => {
                nar_size == expected.nar_size && nar_hash == normalize_nar_hash(&expected.nar_hash)
            }
            None => nar_size <= expected.nar_size,
        };
        if matches {
            return Ok(());
        }
        Err(NarSizeOrHashMismatch {
            expected: expected.clone(),
            measured_size: nar_size,
            measured_hash: nar_hash.map(str::to_owned),
        }
        .into())
    }

    fn read_whole_blocking(&self, mut take: impl FnMut(Bytes) -> Result<()>) -> Result<()> {
        match self {
            Self::Path(store_path) => {
                let runtime = Handle::current();
                let mut nar = harmonia_file_nar::NarByteStream::new(store_path.into());
                while let Some(chunk) = runtime.block_on(nar.next()) {
                    take(chunk.context("NAR stream error")?)?;
                }
            }
            Self::Reader { nar, .. } => {
                let mut reader = nar.open()?;
                loop {
                    let mut chunk = Vec::with_capacity(RAW_CHUNK_BYTES);
                    (&mut reader)
                        .take(RAW_CHUNK_BYTES as u64)
                        .read_to_end(&mut chunk)
                        .context("read raw NAR")?;
                    if chunk.is_empty() {
                        break;
                    }
                    take(chunk.into())?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) struct NarCompression {
    chunks: mpsc::Receiver<Bytes>,
    reader_blocked: Option<watch::Receiver<bool>>,
    uncompressed_bytes_read: Arc<AtomicU64>,
    packing: JoinSet<Result<CompressedNarMeta>>,
}

impl NarCompression {
    pub(crate) async fn next(&mut self) -> Option<Bytes> {
        self.chunks.recv().await
    }

    pub(crate) async fn next_with_reader_state(
        &mut self,
        part_task_sender: Option<&watch::Sender<()>>,
        report_blocked: &mut (dyn FnMut(bool) + Send),
    ) -> Option<Bytes> {
        let mut blocked = false;
        let chunk = loop {
            tokio::select! {
                biased;
                chunk = self.chunks.recv() => break chunk,
                () = wait_for_reader_state(&mut self.reader_blocked, part_task_sender, !blocked) => {
                    blocked = !blocked;
                    report_blocked(blocked);
                }
            }
        };
        if blocked {
            report_blocked(false);
        }
        chunk
    }

    pub(crate) fn uncompressed_bytes_read(&self) -> u64 {
        self.uncompressed_bytes_read.load(Ordering::Relaxed)
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.chunks.is_closed()
    }

    pub(crate) async fn finish(mut self) -> Result<CompressedNarMeta> {
        self.packing
            .join_next()
            .await
            .context("the NAR compression ended early")?
            .context("the NAR compression ended early")?
            .context(NarSourceError)
    }
}

async fn wait_for_reader_state(
    reader_blocked: &mut Option<watch::Receiver<bool>>,
    part_task_sender: Option<&watch::Sender<()>>,
    wanted: bool,
) {
    while let Some(states) = reader_blocked
        && states.wait_for(|blocked| *blocked == wanted).await.is_ok()
    {
        if wanted && let Some(sender) = part_task_sender {
            sender.closed().await;
        }
        if *states.borrow() == wanted {
            return;
        }
    }
    std::future::pending().await
}

pub(crate) fn spawn_nar_packing(
    semaphores: &CompressionSemaphores,
    chunk_bytes: usize,
    nar: UncompressedNarSource,
    nar_size: Option<u64>,
) -> NarCompression {
    let chunk_bytes = chunk_bytes.max(1);
    let (sender, chunks) = mpsc::channel(compressed_chunk_capacity(chunk_bytes));
    let uncompressed_bytes_read = Arc::new(AtomicU64::new(0));
    let bytes_read = Arc::clone(&uncompressed_bytes_read);
    let semaphores = semaphores.clone();
    let reader_blocked = match &nar {
        UncompressedNarSource::Path(_) => None,
        UncompressedNarSource::Reader { nar, .. } => nar.reader_blocked(),
    };
    let mut packing = JoinSet::new();
    packing.spawn(async move {
        let (threads, permits) = acquire_compression_threads(&semaphores, nar_size).await?;
        let compressed = CompressedChunkSender::new(sender, chunk_bytes);
        tokio::task::spawn_blocking(move || {
            let _permits = permits;
            hash_and_compress_nar(&nar, threads, compressed, &bytes_read)
        })
        .await
        .context("the NAR compression ended early")?
    });
    NarCompression {
        chunks,
        reader_blocked,
        uncompressed_bytes_read,
        packing,
    }
}

fn compressed_chunk_capacity(chunk_bytes: usize) -> usize {
    SMALL_NAR_COMPRESSED_MAX_BYTES
        .div_ceil(chunk_bytes)
        .max(MIN_CHUNK_CHANNEL_CAPACITY)
}

async fn acquire_compression_threads(
    semaphores: &CompressionSemaphores,
    nar_size: Option<u64>,
) -> Result<(u32, Vec<OwnedSemaphorePermit>)> {
    let nar_size = nar_size.unwrap_or(u64::MAX);
    let is_small = nar_size < LARGE_NAR_MIN_UNCOMPRESSED_BYTES;
    let mut permits = Vec::new();
    if is_small {
        permits.push(
            Arc::clone(&semaphores.small_nar_compress_slots)
                .acquire_owned()
                .await?,
        );
    }
    let jobs = nar_size.div_ceil(ZSTD_JOB_SIZE.into());
    if jobs <= 1 {
        return Ok((0, permits));
    }
    let most_threads =
        u32::try_from(jobs).map_or(MAX_THREADS_PER_NAR, |jobs| jobs.min(MAX_THREADS_PER_NAR));
    for threads in (MIN_THREADS_PER_NAR..=most_threads).rev() {
        if let Ok(free) = Arc::clone(&semaphores.zstd_thread_limit).try_acquire_many_owned(threads)
        {
            permits.push(free);
            return Ok((threads, permits));
        }
    }
    Ok((if is_small { 1 } else { MIN_THREADS_PER_NAR }, permits))
}

fn hash_and_compress_nar(
    nar: &UncompressedNarSource,
    threads: u32,
    compressed: CompressedChunkSender,
    bytes_read: &AtomicU64,
) -> Result<CompressedNarMeta> {
    let mut encoder = nar_encoder(compressed, threads)?;
    let mut nar_size = 0u64;
    let mut read_and_compress = |hash: &mut dyn FnMut(Bytes) -> Result<()>| {
        nar.read_whole_blocking(|chunk| {
            nar.check_announced_size_hash(nar_size + chunk.len() as u64, None)?;
            hash(chunk.clone())?;
            encoder.write_all(&chunk).context("compress with zstd")?;
            nar_size += chunk.len() as u64;
            bytes_read.store(nar_size, Ordering::Relaxed);
            Ok(())
        })
    };
    let nar_hash = if threads == 0 {
        let mut hash = Sha256::new();
        read_and_compress(&mut |chunk| {
            hash.update(&chunk);
            Ok(())
        })?;
        hash
    } else {
        std::thread::scope(|scope| {
            let (chunks, received) = sync_channel::<Bytes>(CHUNKS_BETWEEN_THREADS);
            let nar_hash = scope.spawn(move || {
                received
                    .iter()
                    .fold(Sha256::new(), |hash, chunk| hash.chain_update(chunk))
            });
            read_and_compress(&mut |chunk| Ok(chunks.send(chunk)?))?;
            drop(chunks);
            nar_hash
                .join()
                .map_err(|_| anyhow::anyhow!("the NAR compression ended early"))
        })?
    };
    let nar_hash = finalize_nix32(nar_hash);
    nar.check_announced_size_hash(nar_size, Some(&nar_hash))?;
    let mut compressed = encoder.finish().context("finish zstd encoder")?;
    compressed.write_chunk()?;

    Ok(CompressedNarMeta {
        file_hash: finalize_nix32(compressed.hasher),
        file_size: compressed.size,
        nar_hash,
        nar_size,
    })
}

struct CompressedChunkSender {
    sender: mpsc::Sender<Bytes>,
    chunk_bytes: usize,
    pending_compressed_bytes: Vec<u8>,
    hasher: Sha256,
    size: u64,
}

impl CompressedChunkSender {
    fn new(sender: mpsc::Sender<Bytes>, chunk_bytes: usize) -> Self {
        Self {
            sender,
            chunk_bytes,
            pending_compressed_bytes: Vec::new(),
            hasher: Sha256::new(),
            size: 0,
        }
    }

    fn write_chunk(&mut self) -> std::io::Result<()> {
        if self.pending_compressed_bytes.is_empty() {
            return Ok(());
        }
        let chunk = Bytes::from(std::mem::take(&mut self.pending_compressed_bytes));
        self.hasher.update(&chunk);
        self.size += chunk.len() as u64;
        self.sender
            .blocking_send(chunk)
            .map_err(|_| std::io::ErrorKind::BrokenPipe.into())
    }
}

impl Write for CompressedChunkSender {
    fn write(&mut self, compressed: &[u8]) -> std::io::Result<usize> {
        let taken = compressed
            .len()
            .min(self.chunk_bytes - self.pending_compressed_bytes.len());
        self.pending_compressed_bytes
            .extend_from_slice(&compressed[..taken]);
        if self.pending_compressed_bytes.len() == self.chunk_bytes {
            self.write_chunk()?;
        }
        Ok(taken)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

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

    fn semaphores(small: usize, threads: usize) -> CompressionSemaphores {
        CompressionSemaphores {
            small_nar_compress_slots: Arc::new(Semaphore::new(small)),
            zstd_thread_limit: Arc::new(Semaphore::new(threads)),
        }
    }

    fn pack(semaphores: &CompressionSemaphores, chunk_bytes: usize, raw: &[u8]) -> NarCompression {
        spawn_nar_packing(
            semaphores,
            chunk_bytes,
            UncompressedNarSource::Reader {
                nar: Arc::new(raw.to_vec()),
                expected: None,
            },
            Some(raw.len() as u64),
        )
    }

    async fn compressed(mut packing: NarCompression) -> (Vec<u8>, CompressedNarMeta) {
        let mut bytes = Vec::new();
        while let Some(chunk) = packing.next().await {
            bytes.extend_from_slice(&chunk);
        }
        (bytes, packing.finish().await.unwrap())
    }

    async fn until_the_channel_is_full(packing: &NarCompression) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while packing.chunks.capacity() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("compression fills the channel");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn an_unsent_nar_keeps_only_a_fixed_number_of_chunks_in_memory() {
        const CHUNK: usize = 16 * 1024;
        let raw = noise(16 * 1024 * 1024);
        let packing = spawn_nar_packing(
            &semaphores(1, 1),
            CHUNK,
            UncompressedNarSource::Reader {
                nar: Arc::new(raw.clone()),
                expected: None,
            },
            Some(1),
        );

        until_the_channel_is_full(&packing).await;

        let read = packing.uncompressed_bytes_read();
        let limit = (compressed_chunk_capacity(CHUNK) * CHUNK + 2 * RAW_CHUNK_BYTES) as u64;
        assert!(read <= limit, "{read} bytes read, limit {limit}");
        let (bytes, meta) = compressed(packing).await;
        assert_eq!(meta.nar_size, raw.len() as u64);
        assert_eq!(meta.file_size, bytes.len() as u64);
        assert_eq!(meta.nar_hash, crate::nar::sha256_nix32(&raw));
        assert_eq!(meta.file_hash, crate::nar::sha256_nix32(&bytes));
        assert_eq!(zstd::decode_all(&bytes[..]).unwrap(), raw);
    }

    #[tokio::test]
    async fn a_blocked_reader_is_reported_only_while_no_part_is_sent() {
        let (chunk_sender, chunks) = mpsc::channel(1);
        let blocked = watch::Sender::new(true);
        let mut packing = NarCompression {
            chunks,
            reader_blocked: Some(blocked.subscribe()),
            uncompressed_bytes_read: Arc::default(),
            packing: JoinSet::new(),
        };
        let part_task_sender = watch::Sender::new(());
        let part_task = part_task_sender.subscribe();
        let (report_sender, reports) = std::sync::mpsc::channel();
        let mut report = |blocked| report_sender.send(blocked).unwrap();
        let mut next =
            std::pin::pin!(packing.next_with_reader_state(Some(&part_task_sender), &mut report));
        let short = Duration::from_millis(100);

        assert!(tokio::time::timeout(short, &mut next).await.is_err());
        assert!(reports.try_recv().is_err());

        drop(part_task);
        assert!(tokio::time::timeout(short, &mut next).await.is_err());
        assert_eq!(reports.try_iter().collect::<Vec<_>>(), [true]);

        chunk_sender.send(Bytes::from_static(b"a")).await.unwrap();
        assert_eq!(next.await.unwrap(), "a");
        assert_eq!(reports.try_iter().collect::<Vec<_>>(), [false]);
    }

    #[tokio::test]
    async fn a_cancelled_upload_ends_its_compression_and_frees_the_slot() {
        let semaphores = semaphores(1, 2);
        let slot = semaphores.small_nar_compress_slots.acquire().await.unwrap();
        let waiting = pack(&semaphores, 1024, &noise(1024));
        let running = pack(&semaphores, 1024, &noise(32 * 1024 * 1024));
        until_the_channel_is_full(&running).await;
        assert_eq!(semaphores.zstd_thread_limit.available_permits(), 0);

        drop(waiting);
        drop(running);
        drop(slot);

        tokio::time::timeout(Duration::from_secs(10), async {
            let _slot = semaphores.small_nar_compress_slots.acquire().await.unwrap();
            let _threads = semaphores.zstd_thread_limit.acquire_many(2).await.unwrap();
        })
        .await
        .expect("the slot and the threads come back");
    }

    #[tokio::test]
    async fn every_chunk_size_lets_a_granted_nar_finish_compression_and_free_the_slot() {
        let raw = noise((8 << 20) - 1);
        for chunk_bytes in [4 << 10, 64 << 10, 255 << 10, 512 << 10, 4 << 20] {
            let semaphores = semaphores(1, 1);
            let _waits_for_its_grant = pack(&semaphores, chunk_bytes, &raw);
            let granted = compressed(pack(&semaphores, chunk_bytes, &raw));
            let (_, meta) = tokio::time::timeout(Duration::from_secs(20), granted)
                .await
                .unwrap_or_else(|_| panic!("stalled with chunks of {chunk_bytes} bytes"));
            assert_eq!(meta.nar_size, raw.len() as u64);
        }
    }

    #[tokio::test]
    async fn small_nars_wait_for_a_slot_and_large_ones_take_the_threads_that_are_free() {
        let semaphores = semaphores(1, 10);
        let large = Some(LARGE_NAR_MIN_UNCOMPRESSED_BYTES);
        let small = Some(LARGE_NAR_MIN_UNCOMPRESSED_BYTES - 1);

        let first = acquire_compression_threads(&semaphores, large)
            .await
            .unwrap();
        let second = acquire_compression_threads(&semaphores, large)
            .await
            .unwrap();
        let third = acquire_compression_threads(&semaphores, None)
            .await
            .unwrap();
        assert_eq!((first.0, second.0, third.0), (8, 2, 2));
        assert!(third.1.is_empty());

        let slot = acquire_compression_threads(&semaphores, small)
            .await
            .unwrap();
        assert_eq!(slot.0, 1);
        let waits = tokio::time::timeout(
            Duration::from_millis(50),
            acquire_compression_threads(&semaphores, small),
        )
        .await;
        assert!(waits.is_err(), "the only slot is taken");
    }

    #[tokio::test]
    async fn a_resumed_upload_finds_the_same_bytes_with_fewer_threads() {
        for repeats in [12, 48] {
            let raw: Vec<u8> = noise(256 * 1024).repeat(repeats);
            let many = compressed(pack(&semaphores(1, 8), 512 * 1024, &raw))
                .await
                .0;
            let one = compressed(pack(&semaphores(1, 0), 512 * 1024, &raw))
                .await
                .0;
            assert!(many == one, "{} and {} bytes", many.len(), one.len());
        }
    }

    #[tokio::test]
    async fn a_nar_of_three_mib_waits_for_a_slot_and_takes_one_free_thread_per_mib() {
        let semaphores = semaphores(2, 4);
        let nar_size = Some(3 << 20);

        let first = acquire_compression_threads(&semaphores, nar_size)
            .await
            .unwrap();
        let second = acquire_compression_threads(&semaphores, nar_size)
            .await
            .unwrap();
        assert_eq!((first.0, second.0), (3, 1));

        let waits = tokio::time::timeout(
            Duration::from_millis(50),
            acquire_compression_threads(&semaphores, nar_size),
        )
        .await;
        assert!(waits.is_err(), "both slots are taken");
    }
}
