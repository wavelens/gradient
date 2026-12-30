/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::io::Read as _;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use bytes::{Bytes, BytesMut};
use futures::TryStreamExt as _;
use gradient_sources::StoreDaemonError;
use gradient_wire::messages::CachedPath;
use gradient_wire::nar_content_address::ContentAddressHasher;
use harmonia_file_nar::{NarWriteError, parse_nar, restore};
use harmonia_protocol::valid_path_info::ValidPathInfo;
use harmonia_store_content_address::{ContentAddress, ContentAddressMethodAlgorithm};
use harmonia_store_path::StorePath;
use sha2::{Digest as _, Sha256};
use tokio::io::{BufReader, DuplexStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::io::StreamReader;
use tracing::debug;

use crate::nix::store::LocalNixStore;
use crate::proto::compression::build_unkeyed_path_info;
use crate::proto::prefetch::CorruptCachedNar;
use gradient_worker_client::compression::{
    SNIFF_BYTES, decoder, parse_nar_hash_to_bytes, resolve_compression,
};
use gradient_worker_client::download_reader::RunningDownload;
use gradient_worker_client::nar::NarReader;
use gradient_worker_client::nar_recv::NarPayload;
use gradient_worker_client::nar_send_compressed::MULTI_THREAD_MIN_UNCOMPRESSED_BYTES;

struct NarImporter<'a> {
    store: &'a LocalNixStore,
    store_path: &'a str,
    meta: &'a CachedPath,
}

impl<'a> NarImporter<'a> {
    fn new(store: &'a LocalNixStore, store_path: &'a str, meta: &'a CachedPath) -> Self {
        Self {
            store,
            store_path,
            meta,
        }
    }

    fn build_path_info(&self, meta: &CachedPath, nar_size: u64) -> Result<ValidPathInfo> {
        let path_base = self
            .store_path
            .strip_prefix("/nix/store/")
            .unwrap_or(self.store_path);

        let path = StorePath::from_base_path(path_base).map_err(|cause| {
            StoreDaemonError::InvalidStorePath {
                path: self.store_path.to_owned(),
                cause,
            }
        })?;

        let info = build_unkeyed_path_info(self.store_path, meta, nar_size)?;
        Ok(ValidPathInfo { path, info })
    }

    async fn import(&self, payload: NarPayload) -> Result<()> {
        let compressed_len = payload.byte_len().await;
        let nar = Arc::new(FetchedNar::from_cached_path(payload, self.meta));
        let claimed_nar_hash = self.meta.nar_hash.as_deref().with_context(|| {
            format!(
                "cache response for {} has no NAR hash, so there's no way to check the NAR before import",
                self.store_path
            )
        })?;
        let nar_size = match self.meta.nar_size {
            Some(size) => size,
            None => {
                nar.verify_size_and_hash(self.store_path, self.meta)
                    .await?
                    .size
            }
        };
        if let Err(failed) = self
            .import_and_verify(&nar, nar_size, claimed_nar_hash)
            .await
        {
            nar.verify_size_and_hash(self.store_path, self.meta).await?;
            return Err(failed);
        }
        debug!(%self.store_path, bytes = compressed_len, "imported NAR into local store");
        Ok(())
    }

    async fn import_and_verify(
        &self,
        nar: &Arc<FetchedNar>,
        nar_size: u64,
        claimed_nar_hash: &str,
    ) -> Result<()> {
        let valid_info = self.build_path_info(self.meta, nar_size)?;
        let (chunk_sender, mut chunks) = mpsc::channel(DECOMPRESSED_CHUNK_QUEUE_CAPACITY);
        let source = Arc::clone(nar);
        let store_path = self.store_path.to_owned();
        let claimed_nar_hash = claimed_nar_hash.to_owned();
        let hashing = tokio::task::spawn_blocking(move || {
            source.decompress_and_hash_nar(&store_path, nar_size, &claimed_nar_hash, &chunk_sender)
        });
        let imported = self
            .store
            .import_nar(
                &valid_info,
                StreamReader::new(futures::stream::poll_fn(move |cx| chunks.poll_recv(cx))),
            )
            .await;
        let hashed = hashing.await.context("decompress task panicked")?;
        imported.and(hashed)
    }
}

const READ_BYTES: usize = 1 << 16;
const PIPE_BYTES: usize = 1 << 20;
const DECOMPRESSED_CHUNK_QUEUE_CAPACITY: usize = 16;

pub(crate) struct FetchedNar {
    compressed: NarPayload,
    url: Option<String>,
}

impl FetchedNar {
    pub(crate) fn new(compressed: NarPayload, url: Option<String>) -> Self {
        Self { compressed, url }
    }

    pub(crate) fn from_cached_path(compressed: NarPayload, meta: &CachedPath) -> Self {
        let url = meta
            .url
            .as_ref()
            .map(|url| url.as_full_url_with_access_credential_query().to_owned());
        Self::new(compressed, url)
    }

    async fn verify_size_and_hash(
        self: &Arc<Self>,
        store_path: &str,
        meta: &CachedPath,
    ) -> Result<NarDigest> {
        let claimed_nar_hash = meta.nar_hash.as_deref().with_context(|| {
            format!(
                "cache response for {store_path} has no NAR hash, so there's no way to check the NAR before import"
            )
        })?;
        let undecodable_path = store_path.to_owned();
        let nar = Arc::clone(self);
        let digest = tokio::task::spawn_blocking(move || {
            nar.digest().map_err(|e| {
                let undecodable = e
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.raw_os_error().is_none());
                let failed = format!("decompress {undecodable_path}: {e:#}");
                if undecodable {
                    anyhow::Error::new(CorruptCachedNar(undecodable_path)).context(failed)
                } else {
                    e.context(failed)
                }
            })
        })
        .await
        .context("decompress task panicked")??;
        verify_nar(store_path, &digest, meta.nar_size, claimed_nar_hash)?;
        Ok(digest)
    }

    fn decompress_in_background(self: &Arc<Self>) -> (DuplexStream, JoinHandle<Result<()>>) {
        let (reader, writer) = tokio::io::duplex(PIPE_BYTES);
        let nar = Arc::clone(self);
        let decompressing = tokio::task::spawn_blocking(move || {
            let mut bridge = tokio_util::io::SyncIoBridge::new(writer);
            std::io::copy(&mut nar.decoder()?, &mut bridge).context("stream verified NAR")?;
            Ok(())
        });
        (reader, decompressing)
    }

    fn decoder(&self) -> Result<Box<dyn std::io::Read + Send + '_>> {
        read_uncompressed_nar(
            self.compressed.reader().context("open staged NAR")?,
            self.url.as_deref(),
        )
    }

    fn digest(&self) -> Result<NarDigest> {
        NarDigest::of(self.decoder()?).context("read compressed NAR")
    }

    /// The daemon can receive the final chunk only after the full NAR size and hash match. A wrong
    /// NAR that is shorter than the claimed size can already be complete before that point. The
    /// daemon hash check then rejects that NAR.
    fn decompress_and_hash_nar(
        &self,
        store_path: &str,
        nar_size: u64,
        claimed_nar_hash: &str,
        chunks: &mpsc::Sender<std::io::Result<Bytes>>,
    ) -> Result<()> {
        let mut hasher = Sha256::new();
        let mut size = 0;
        let mut unsent = Bytes::new();
        let read = self.decoder().and_then(|mut nar| {
            loop {
                let mut chunk = BytesMut::zeroed(READ_BYTES);
                let len = match nar.read(&mut chunk) {
                    Ok(len) => len,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e).context("read compressed NAR"),
                };
                size += len as u64;
                if len == 0 || size > nar_size {
                    break;
                }
                chunk.truncate(len);
                hasher.update(&chunk);
                let previous = std::mem::replace(&mut unsent, chunk.freeze());
                if !previous.is_empty() {
                    chunks.blocking_send(Ok(previous))?;
                }
            }
            let digest = NarDigest {
                size,
                sha256: hasher.finalize().into(),
            };
            verify_nar(store_path, &digest, Some(nar_size), claimed_nar_hash)
        });
        chunks.blocking_send(match &read {
            Ok(()) => Ok(unsent),
            Err(e) => Err(std::io::Error::other(format!("{e:#}"))),
        })?;
        read
    }
}

fn read_uncompressed_nar<'a>(
    mut body: impl std::io::Read + Send + 'a,
    url: Option<&str>,
) -> Result<Box<dyn std::io::Read + Send + 'a>> {
    let mut magic = Vec::with_capacity(SNIFF_BYTES);
    body.by_ref()
        .take(SNIFF_BYTES as u64)
        .read_to_end(&mut magic)
        .context("read staged NAR")?;
    let kind = resolve_compression(&magic, url);
    decoder(std::io::Cursor::new(magic).chain(body), kind)
}

impl NarReader for FetchedNar {
    fn open(&self) -> Result<Box<dyn std::io::Read + Send + '_>> {
        self.decoder()
    }
}

pub(crate) struct StreamingNarReader {
    pub(crate) running_download: RunningDownload,
    pub(crate) upstream: CachedPath,
}

#[async_trait::async_trait]
impl NarReader for StreamingNarReader {
    fn open(&self) -> Result<Box<dyn std::io::Read + Send + '_>> {
        let url = self.upstream.url.as_ref();
        read_uncompressed_nar(
            self.running_download.reader(),
            url.map(|url| url.as_full_url_with_access_credential_query()),
        )
    }

    fn start_count(&self) -> u64 {
        self.running_download.start_count()
    }

    fn reader_blocked(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        Some(self.running_download.reader_blocked())
    }

    async fn wait_until_upload_can_start(&self) -> Result<()> {
        let nar_size = self.upstream.nar_size.unwrap_or_default();
        if nar_size < MULTI_THREAD_MIN_UNCOMPRESSED_BYTES {
            return self.wait_for_download().await;
        }
        self.running_download
            .wait_until_at_most_one_minute_left(self.upstream.file_size.unwrap_or(nar_size))
            .await
    }

    async fn wait_for_download(&self) -> Result<()> {
        self.running_download.wait_for_download().await
    }
}

/// A downloaded file as the NAR of that single regular file.
pub(crate) struct FlatFileNar {
    file: NarPayload,
    len: u64,
    executable: bool,
}

impl FlatFileNar {
    pub(crate) async fn new(file: NarPayload, executable: bool) -> Self {
        Self {
            len: file.byte_len().await,
            file,
            executable,
        }
    }
}

pub(crate) async fn content_address_of(
    nar: Arc<dyn NarReader>,
    method: ContentAddressMethodAlgorithm,
) -> Result<Option<ContentAddress>> {
    tokio::task::spawn_blocking(move || {
        let mut hasher = ContentAddressHasher::new(method);
        read_all(nar.open()?, |bytes| hasher.feed(bytes)).context("read NAR")?;
        Ok(hasher.finish())
    })
    .await
    .context("digest task panicked")?
}

impl NarReader for FlatFileNar {
    fn open(&self) -> Result<Box<dyn std::io::Read + Send + '_>> {
        let (head, tail) = gradient_util::nar::single_file_nar_frame(self.len, self.executable);
        Ok(Box::new(
            std::io::Cursor::new(head)
                .chain(self.file.reader()?)
                .chain(std::io::Cursor::new(tail)),
        ))
    }
}

pub(crate) async fn digest_of(nar: Arc<dyn NarReader>) -> Result<NarDigest> {
    tokio::task::spawn_blocking(move || NarDigest::of(nar.open()?).context("read NAR"))
        .await
        .context("digest task panicked")?
}

pub(crate) async fn holds_claimed_nar(compressed: &NarPayload, cp: &CachedPath) -> bool {
    let nar = FetchedNar::from_cached_path(compressed.clone(), cp);
    let nar_size = cp.nar_size;
    let claimed = cp
        .nar_hash
        .as_deref()
        .and_then(|hash| parse_nar_hash_to_bytes(hash).ok());
    tokio::task::spawn_blocking(move || {
        nar.digest().is_ok_and(|digest| {
            nar_size.is_none_or(|size| size == digest.size) && claimed == Some(digest.sha256)
        })
    })
    .await
    .unwrap_or(false)
}

fn read_all(
    mut reader: impl std::io::Read,
    mut consume: impl FnMut(&[u8]),
) -> std::io::Result<u64> {
    let mut size = 0u64;
    let mut buf = vec![0u8; READ_BYTES];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(size),
            Ok(n) => {
                consume(&buf[..n]);
                size += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

pub(crate) struct NarDigest {
    pub(crate) size: u64,
    pub(crate) sha256: [u8; 32],
}

impl NarDigest {
    fn of(nar: impl std::io::Read) -> std::io::Result<Self> {
        let mut hasher = Sha256::new();
        let size = read_all(nar, |bytes| hasher.update(bytes))?;
        Ok(Self {
            size,
            sha256: hasher.finalize().into(),
        })
    }

    pub(crate) fn nix32(&self) -> String {
        gradient_worker_client::nar::sha256_digest_nix32(&self.sha256)
    }
}

/// A mismatch is a typed [`CorruptCachedNar`]. The executor is routing it into demote-and-refetch
/// instead of a retry loop.
fn verify_nar(
    store_path: &str,
    nar: &NarDigest,
    expected_size: Option<u64>,
    claimed_nar_hash: &str,
) -> Result<()> {
    if let Some(expected) = expected_size
        && nar.size != expected
    {
        return Err(
            anyhow::Error::new(CorruptCachedNar(store_path.to_owned())).context(format!(
                "NAR size mismatch for {}: expected {}, got {}",
                store_path, expected, nar.size
            )),
        );
    }

    let claimed = parse_nar_hash_to_bytes(claimed_nar_hash)
        .with_context(|| format!("invalid nar_hash for {store_path}"))?;

    if nar.sha256 != claimed {
        return Err(
            anyhow::Error::new(CorruptCachedNar(store_path.to_owned())).context(format!(
                "NAR hash mismatch for {}: server said {}, computed {}",
                store_path,
                claimed_nar_hash,
                nar.nix32()
            )),
        );
    }

    Ok(())
}

pub async fn import_received_nar(
    store: &LocalNixStore,
    store_path: &str,
    payload: NarPayload,
    meta: &CachedPath,
) -> Result<()> {
    NarImporter::new(store, store_path, meta)
        .import(payload)
        .await
}

pub(crate) async fn extract_nar_to_folder(
    store_path: &str,
    payload: NarPayload,
    meta: &CachedPath,
    target: PathBuf,
) -> Result<()> {
    let nar = Arc::new(FetchedNar::from_cached_path(payload, meta));
    nar.verify_size_and_hash(store_path, meta).await?;
    let (reader, decompressing) = nar.decompress_in_background();
    let events = parse_nar(BufReader::new(reader))
        .map_err(|e| NarWriteError::create_file_error(PathBuf::from(store_path), e));
    let extracted = restore(events, target)
        .await
        .with_context(|| format!("unpack the NAR of {store_path} into a temporary folder"));
    let decompressed = decompressing.await.context("decompress task panicked")?;
    extracted.and(decompressed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAW_NAR: &[u8] = b"nix-archive-1 body";

    async fn import_into_unreachable_store(nar_hash: Option<String>) -> anyhow::Error {
        let store = LocalNixStore::connect_at("/var/empty/gradient-nonexistent.sock", 1).unwrap();
        let meta = CachedPath {
            path: "/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-hello".into(),
            nar_size: Some(RAW_NAR.len() as u64),
            nar_hash,
            ..CachedPath::default()
        };
        let payload = NarPayload::from(zstd::encode_all(RAW_NAR, 0).unwrap());
        import_received_nar(&store, &meta.path, payload, &meta)
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn import_nar_without_nar_hash_is_refused_before_nix_daemon_contact() {
        let refused = import_into_unreachable_store(None).await;
        assert!(
            format!("{refused:#}").contains("has no NAR hash"),
            "{refused:#}"
        );
    }

    #[tokio::test]
    async fn import_with_mismatched_nar_hash_is_refused_as_corrupt_cached_nar() {
        let other = gradient_worker_client::nar::sha256_nix32(b"other");
        let refused = import_into_unreachable_store(Some(other)).await;
        assert!(refused.is::<CorruptCachedNar>(), "{refused:#}");
    }

    #[tokio::test]
    async fn a_nar_that_cannot_be_decompressed_is_refused_as_corrupt_cached_nar() {
        let store = LocalNixStore::connect_at("/var/empty/gradient-nonexistent.sock", 1).unwrap();
        let meta = CachedPath {
            path: "/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-hello".into(),
            nar_size: Some(RAW_NAR.len() as u64),
            nar_hash: Some(gradient_worker_client::nar::sha256_nix32(RAW_NAR)),
            ..CachedPath::default()
        };
        let mut cut = zstd::encode_all(RAW_NAR, 0).unwrap();
        cut.truncate(cut.len() - 4);
        let refused = import_received_nar(&store, &meta.path, NarPayload::from(cut), &meta)
            .await
            .unwrap_err();
        assert!(refused.is::<CorruptCachedNar>(), "{refused:#}");
    }

    fn fetched(raw: &[u8]) -> (FetchedNar, NarDigest) {
        let nar = FetchedNar::new(NarPayload::from(zstd::encode_all(raw, 0).unwrap()), None);
        let digest = nar.digest().unwrap();
        (nar, digest)
    }

    #[tokio::test]
    async fn a_flat_file_reads_as_the_nar_of_that_file() {
        for (contents, executable) in [
            (&b"hi\n"[..], false),
            (&b"12345678"[..], true),
            (&b""[..], false),
        ] {
            let flat = FlatFileNar::new(NarPayload::from(contents.to_vec()), executable).await;
            let mut nar = Vec::new();
            flat.open().unwrap().read_to_end(&mut nar).unwrap();
            assert_eq!(
                nar,
                gradient_util::nar::single_file_nar(contents, executable)
            );
        }
    }

    #[tokio::test]
    async fn a_body_is_vouched_for_by_the_claimed_hash_and_size_of_its_nar() {
        let raw = b"nix-archive-1 body".to_vec();
        let body = || NarPayload::from(zstd::encode_all(raw.as_slice(), 0).unwrap());
        let claimed = CachedPath {
            nar_size: Some(raw.len() as u64),
            nar_hash: Some(gradient_worker_client::nar::sha256_nix32(&raw)),
            ..CachedPath::default()
        };
        assert!(holds_claimed_nar(&body(), &claimed).await);

        let other = CachedPath {
            nar_hash: Some(gradient_worker_client::nar::sha256_nix32(b"other")),
            ..claimed.clone()
        };
        assert!(!holds_claimed_nar(&body(), &other).await);

        let unclaimed = CachedPath {
            nar_hash: None,
            ..claimed
        };
        assert!(!holds_claimed_nar(&body(), &unclaimed).await);
    }

    #[test]
    fn a_compressed_nar_is_verified_against_the_size_and_hash_of_its_content() {
        let raw = vec![7u8; 3 * READ_BYTES + 5];
        let (_, digest) = fetched(&raw);
        let claimed = gradient_worker_client::nar::sha256_nix32(&raw);

        verify_nar(
            "/nix/store/aaaa-hello",
            &digest,
            Some(raw.len() as u64),
            &claimed,
        )
        .unwrap();

        let short = verify_nar("/nix/store/aaaa-hello", &digest, Some(1), &claimed);
        assert!(short.unwrap_err().is::<CorruptCachedNar>());

        let other = gradient_worker_client::nar::sha256_nix32(b"other");
        let swapped = verify_nar("/nix/store/aaaa-hello", &digest, None, &other);
        assert!(swapped.unwrap_err().is::<CorruptCachedNar>());
    }

    #[test]
    fn a_fetched_nar_decompresses_to_the_same_content_on_every_pass() {
        let raw: Vec<u8> = (0..200_000u32).flat_map(u32::to_le_bytes).collect();
        let (nar, digest) = fetched(&raw);

        let mut streamed = Vec::new();
        nar.decoder().unwrap().read_to_end(&mut streamed).unwrap();
        assert_eq!(streamed, raw);
        assert_eq!(digest.size, raw.len() as u64);
        assert_eq!(nar.digest().unwrap().sha256, digest.sha256);
    }
}
