/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::HotNarCache;
use crate::admission::ObjectKey;
use crate::digest::{
    ClientClaimedNarUploadHashesAndSizes, ServerComputedNarAndCompressedFileHashesAndSizes,
    VerifyError, finish_sha256_context_to_nix32_string,
    verify_zstd_nar_stream_sha256_and_sizes_against_claims,
};
use crate::eval_cache_segment::{CheckedEvalCacheFingerprint, eval_cache_segment_prefix};
use crate::nar_reader::nar_reader_from_stream;
use crate::nix_store::{
    GcRootSymlinkDirectory, HostNixStore, NarObjectLocation, NixDaemonStore, store_path_nar_reader,
};
use crate::slow_disk::warn_when_saving_is_slow;
use crate::timed::{OpGuard, TimedStore, watch_stream};
use anyhow::{Context, Result};
use bytes::{Bytes, BytesMut};
use futures::stream::BoxStream;
use futures::{StreamExt as _, TryStreamExt as _};
use gradient_types::NarStoreKind;
use gradient_types::ids::{CacheId, ProjectId};
use gradient_util::nix_hash::normalize_nar_hash;
use gradient_util::sync::Mutex;
use gradient_util::telemetry::{GAUGES, STATS};
use gradient_wire::constants::{BULK_CHUNK_SIZE, PRESIGN_TTL, WRITE_STALL_TIMEOUT};
use harmonia_store_path::StorePath;
use harmonia_utils_hash::{Algorithm, Context as HashContext};
pub use object_store::MultipartUpload;
use object_store::{ClientOptions, ObjectStore, ObjectStoreExt as _, PutPayload, path::Path};
use std::collections::{BTreeSet, HashSet};
use std::io::SeekFrom;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncRead, AsyncReadExt as _, AsyncSeekExt as _, BufReader};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug)]
pub struct S3Timeouts {
    pub no_progress_timeout: std::time::Duration,
    pub max_retries: usize,
    pub retry_timeout: std::time::Duration,
}

impl Default for S3Timeouts {
    fn default() -> Self {
        Self {
            no_progress_timeout: std::time::Duration::from_secs(60),
            max_retries: 3,
            retry_timeout: std::time::Duration::from_secs(250),
        }
    }
}

const OBJECT_STORAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const TEMPORARY_NAR_UPLOADS: &str = "nar-uploads";
const S3_COPY_OBJECT_MAX_SIZE_BYTES: u64 = 5 * 1024 * 1024 * 1024;
pub const MAX_IN_MEMORY_COMPRESSED_NAR_BYTES: u64 = 8 * 1024 * 1024;
const UPLOAD_PART_SIZE: usize = 8 * 1024 * 1024;
const CONCURRENT_PART_UPLOADS: usize = 4;
const CONCURRENT_BATCH_WRITES: usize = 32;
/// Batches with a small number of files flush each file individually. A filesystem-wide flush would
/// also wait for unrelated writes.
const SYNC_FILESYSTEM_FROM_FILE_COUNT: usize = 128;
const MULTIPART_UPLOAD_THRESHOLD_BYTES: u64 = 16 * 1024 * 1024;
const S3_HTTP2_STREAM_WINDOW_BYTES: u32 = 16 * 1024 * 1024;
const S3_HTTP2_CONNECTION_WINDOW_BYTES: u32 = 1024 * 1024 * 1024;

/// A temporary NAR object that the client can no longer modify: either the server alone wrote it, or
/// the client's multipart upload finished. The server can validate the bytes at that location and
/// then move them to the final key.
#[derive(Debug)]
pub struct ServerWrittenTemporaryNarKey(Path);

impl ServerWrittenTemporaryNarKey {
    pub fn as_str(&self) -> &str {
        self.0.as_ref()
    }
}

#[derive(Debug)]
pub(crate) struct SharedHttpConnector {
    pub(crate) no_progress_timeout: std::time::Duration,
    pub(crate) allow_http: bool,
}

impl object_store::client::HttpConnector for SharedHttpConnector {
    fn connect(&self, _: &ClientOptions) -> object_store::Result<object_store::client::HttpClient> {
        let client = gradient_util::http::untimed_client_builder()
            .http2_adaptive_window(false)
            .http2_initial_stream_window_size(S3_HTTP2_STREAM_WINDOW_BYTES)
            .http2_initial_connection_window_size(S3_HTTP2_CONNECTION_WINDOW_BYTES)
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .https_only(!self.allow_http)
            .build()
            .map_err(|e| object_store::Error::Generic {
                store: "S3",
                source: Box::new(e),
            })?;

        Ok(object_store::client::HttpClient::new(
            crate::s3_http_transport_with_stall_failure::NoProgressTimeoutHttpService {
                client,
                no_progress_timeout: self.no_progress_timeout,
            },
        ))
    }
}

fn create_local_store(base_path: &std::path::Path) -> Result<Arc<dyn ObjectStore>> {
    std::fs::create_dir_all(base_path)
        .with_context(|| format!("create NAR storage directory: {}", base_path.display()))?;
    let store = object_store::local::LocalFileSystem::new_with_prefix(base_path)
        .context("create local NAR storage")?
        .with_fsync(true);
    Ok(Arc::new(TimedStore::new(Arc::new(store), &STATS, &GAUGES)))
}

#[cfg(test)]
thread_local! {
    static TEST_FLUSH_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

async fn sync_directory(directory: &std::path::Path) -> Result<()> {
    #[cfg(test)]
    TEST_FLUSH_COUNT.with(|count| count.set(count.get() + 1));
    let directory = tokio::fs::File::open(directory)
        .await
        .context("Sync the object directory")?;
    directory
        .sync_all()
        .await
        .context("Sync the object directory")
}

async fn read_verified_small_zstd_nar_upload(
    compressed: impl AsyncRead + Unpin,
    claimed: &ClientClaimedNarUploadHashesAndSizes<'_>,
) -> std::result::Result<(Vec<u8>, ServerComputedNarAndCompressedFileHashesAndSizes), VerifyError> {
    let mut bytes = Vec::new();
    compressed
        .take(claimed.file_size + 1)
        .read_to_end(&mut bytes)
        .await
        .context("read the uploaded NAR")?;
    let verified =
        verify_zstd_nar_stream_sha256_and_sizes_against_claims(bytes.as_slice(), claimed).await?;
    Ok((bytes, verified))
}

const MAX_SYNCED_PARENT_DIRS: usize = 65_536;

#[derive(Clone, Default)]
struct SyncedParentDirs(Arc<Mutex<HashSet<PathBuf>>>);

impl SyncedParentDirs {
    async fn sync_dirs_for_renamed(
        &self,
        base: &std::path::Path,
        files: impl IntoIterator<Item = &std::path::Path>,
    ) -> Result<()> {
        let mut directories = BTreeSet::new();
        for file in files {
            for directory in file.ancestors().skip(1) {
                directories.insert(directory);
                if directory == base || self.0.lock().contains(directory) {
                    break;
                }
            }
        }
        futures::future::try_join_all(directories.iter().copied().map(sync_directory)).await?;
        let mut synced = self.0.lock();
        if synced.len() > MAX_SYNCED_PARENT_DIRS {
            synced.clear();
        }
        synced.extend(directories.into_iter().map(PathBuf::from));
        Ok(())
    }
}

async fn sync_filesystem_of(directory: Arc<std::fs::File>) -> Result<()> {
    #[cfg(test)]
    TEST_FLUSH_COUNT.with(|count| count.set(count.get() + 1));
    tokio::task::spawn_blocking(move || -> nix::Result<()> {
        #[cfg(target_os = "linux")]
        nix::unistd::syncfs(&*directory)?;
        #[cfg(not(target_os = "linux"))]
        {
            drop(directory);
            nix::unistd::sync();
        }
        Ok(())
    })
    .await
    .context("Sync the storage filesystem")?
    .context("Sync the storage filesystem")
}

fn unique_partial_path(temporary_upload_dir: &std::path::Path, dest: &std::path::Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.partial", uuid::Uuid::now_v7()));
    temporary_upload_dir.join(name)
}

async fn write_temp_files_sync_and_rename(
    temporary_upload_dir: &std::path::Path,
    files: &[(PathBuf, Bytes)],
) -> Result<()> {
    let temporaries: Vec<PathBuf> = files
        .iter()
        .map(|(dest, _)| unique_partial_path(temporary_upload_dir, dest))
        .collect();
    let written = async {
        let directory = tokio::fs::File::open(temporary_upload_dir).await?;
        let directory = Arc::new(directory.into_std().await);
        for ((dest, data), temporary) in files.iter().zip(&temporaries) {
            if let Some(parent) = dest.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .with_context(|| format!("create the directory for {}", dest.display()))?;
            }
            tokio::fs::write(temporary, data)
                .await
                .with_context(|| format!("write {}", temporary.display()))?;
        }
        sync_filesystem_of(Arc::clone(&directory)).await?;
        for ((dest, _), temporary) in files.iter().zip(&temporaries) {
            tokio::fs::rename(temporary, dest)
                .await
                .with_context(|| format!("rename the temporary file to {}", dest.display()))?;
        }
        sync_filesystem_of(directory).await
    }
    .await;
    if written.is_err() {
        for temporary in &temporaries {
            let _ = tokio::fs::remove_file(temporary).await;
        }
    }
    written.context("write the object files")
}

async fn write_temp_file_sync_and_rename(
    temporary_upload_dir: &std::path::Path,
    dest: &std::path::Path,
    data: &[u8],
) -> Result<()> {
    use tokio::io::AsyncWriteExt as _;

    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .context("create the object directory")?;
    }
    let temporary = unique_partial_path(temporary_upload_dir, dest);
    let written = async {
        let mut file = tokio::fs::File::create(&temporary).await?;
        file.write_all(data).await?;
        #[cfg(test)]
        TEST_FLUSH_COUNT.with(|count| count.set(count.get() + 1));
        file.sync_data().await?;
        tokio::fs::rename(&temporary, dest).await
    }
    .await;
    if written.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    written.context("write the object file")
}

async fn read_upload_part<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Bytes> {
    let mut part = Vec::with_capacity(UPLOAD_PART_SIZE);
    reader
        .take(UPLOAD_PART_SIZE as u64)
        .read_to_end(&mut part)
        .await
        .context("read the object while streaming to storage")?;
    Ok(part.into())
}

async fn upload_reader_parts<R: AsyncRead + Unpin>(
    upload: &mut dyn MultipartUpload,
    first_part: Bytes,
    mut reader: R,
    parts_to_check: Option<mpsc::Sender<Bytes>>,
) -> Result<u64> {
    let mut written = 0;
    let mut part = first_part;
    let mut parts = tokio::task::JoinSet::new();
    loop {
        let last = part.len() < UPLOAD_PART_SIZE;
        if !part.is_empty() {
            written += part.len() as u64;
            parts.spawn(upload.put_part(part.clone().into()));
            if let Some(parts_to_check) = &parts_to_check
                && parts_to_check.send(part).await.is_err()
            {
                return Ok(written);
            }
        }
        let max_open = if last { 0 } else { CONCURRENT_PART_UPLOADS };
        while parts.len() > max_open {
            let finished = tokio::time::timeout(WRITE_STALL_TIMEOUT, parts.join_next())
                .await
                .context("multipart upload made no progress")?;
            if let Some(part) = finished {
                part.context("multipart upload task")?
                    .context("upload a part")?;
            }
        }
        if last {
            return Ok(written);
        }
        part = read_upload_part(&mut reader).await?;
    }
}

async fn complete_multipart_with_timeout(upload: &mut dyn MultipartUpload) -> Result<()> {
    bounded(
        upload.complete(),
        WRITE_STALL_TIMEOUT,
        "finish multipart upload",
    )
    .await
    .map(drop)
}

async fn abort_multipart_log_failure(upload: &mut dyn MultipartUpload, object: &Path) {
    let aborted = bounded(
        upload.abort(),
        OBJECT_STORAGE_TIMEOUT,
        "abort multipart upload",
    )
    .await;
    if let Err(e) = aborted {
        tracing::debug!(error = format!("{e:#}"), object = %object, "multipart upload not aborted");
    }
}

#[derive(Clone)]
enum ObjectOrHostStore {
    Object {
        inner: Arc<dyn ObjectStore>,
        local_base: Option<PathBuf>,
        s3_signer: Option<Arc<object_store::aws::AmazonS3>>,
    },
    Host {
        local: Arc<dyn ObjectStore>,
        local_base: PathBuf,
        host: HostNixStore,
    },
}

impl ObjectOrHostStore {
    fn file_store(&self) -> &Arc<dyn ObjectStore> {
        match self {
            Self::Object { inner, .. } => inner,
            Self::Host { local, .. } => local,
        }
    }

    fn local_base(&self) -> Option<&std::path::Path> {
        match self {
            Self::Object { local_base, .. } => local_base.as_deref(),
            Self::Host { local_base, .. } => Some(local_base),
        }
    }

    fn s3_signer(&self) -> Option<&Arc<object_store::aws::AmazonS3>> {
        match self {
            Self::Object { s3_signer, .. } => s3_signer.as_ref(),
            Self::Host { .. } => None,
        }
    }
}

#[derive(Clone)]
pub struct NarStore {
    object_or_host: ObjectOrHostStore,
    prefix: String,
    hot: Arc<HotNarCache>,
    synced_parents: SyncedParentDirs,
}

pub(crate) const MIN_WRITE_THROUGHPUT_BYTES_PER_SEC: u64 = 256 * 1024;

pub(crate) fn single_write_budget(len: usize) -> std::time::Duration {
    WRITE_STALL_TIMEOUT
        + std::time::Duration::from_secs(len as u64 / MIN_WRITE_THROUGHPUT_BYTES_PER_SEC)
}

pub(crate) async fn bounded<T, E>(
    op: impl std::future::Future<Output = std::result::Result<T, E>>,
    budget: std::time::Duration,
    what: &'static str,
) -> Result<T>
where
    E: std::error::Error + Send + Sync + 'static,
{
    match tokio::time::timeout(budget, op).await {
        Ok(r) => r.context(what),
        Err(_) => anyhow::bail!("{what} made no progress within {}s", budget.as_secs()),
    }
}

impl NarStore {
    pub fn inner(&self) -> Arc<dyn ObjectStore> {
        Arc::clone(self.object_or_host.file_store())
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }
}

#[cfg(any(test, feature = "testing"))]
impl NarStore {
    pub fn over(inner: Arc<dyn ObjectStore>) -> Self {
        Self {
            object_or_host: ObjectOrHostStore::Object {
                inner,
                local_base: None,
                s3_signer: None,
            },
            prefix: String::new(),
            hot: Arc::new(HotNarCache::disabled()),
            synced_parents: SyncedParentDirs::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSpace {
    pub total_bytes: u64,
    pub free_bytes: u64,
}

pub fn disk_space_of_dir(dir: &std::path::Path) -> Result<DiskSpace> {
    let stats = nix::sys::statvfs::statvfs(dir)
        .with_context(|| format!("read the free space of {}", dir.display()))?;
    let block = stats.fragment_size() as u64;
    Ok(DiskSpace {
        total_bytes: (stats.blocks() as u64).saturating_mul(block),
        free_bytes: (stats.blocks_available() as u64).saturating_mul(block),
    })
}

impl NarStore {
    pub fn local(base_path: &std::path::Path) -> Result<Self> {
        Ok(Self {
            object_or_host: ObjectOrHostStore::Object {
                inner: create_local_store(base_path)?,
                local_base: Some(base_path.to_path_buf()),
                s3_signer: None,
            },
            prefix: String::new(),
            hot: Arc::new(HotNarCache::disabled()),
            synced_parents: SyncedParentDirs::default(),
        })
    }

    pub fn nix_store(
        base_dir: &std::path::Path,
        daemon: NixDaemonStore,
        roots: GcRootSymlinkDirectory,
        store_dir: &std::path::Path,
        zstd_level: i32,
    ) -> Result<Self> {
        Ok(Self {
            object_or_host: ObjectOrHostStore::Host {
                local: create_local_store(base_dir)?,
                local_base: base_dir.to_path_buf(),
                host: HostNixStore {
                    daemon,
                    roots,
                    store_dir: store_dir.to_path_buf(),
                    zstd_level,
                },
            },
            prefix: String::new(),
            hot: Arc::new(HotNarCache::disabled()),
            synced_parents: SyncedParentDirs::default(),
        })
    }

    pub fn kind(&self) -> NarStoreKind {
        match &self.object_or_host {
            ObjectOrHostStore::Object {
                s3_signer: Some(_), ..
            } => NarStoreKind::S3,
            ObjectOrHostStore::Object { .. } => NarStoreKind::File,
            ObjectOrHostStore::Host { .. } => NarStoreKind::NixStore,
        }
    }

    pub fn host_store(&self) -> Option<&HostNixStore> {
        match &self.object_or_host {
            ObjectOrHostStore::Host { host, .. } => Some(host),
            ObjectOrHostStore::Object { .. } => None,
        }
    }

    fn host_store_and_path_for_key(&self, key: &str) -> Option<(&HostNixStore, StorePath)> {
        let host = self.host_store()?;
        match NarObjectLocation::parse(key) {
            NarObjectLocation::StorePath(path) => Some((host, path)),
            NarObjectLocation::ZstdFile(_) => None,
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "arg-heavy; refactor tracked in #503"
    )]
    pub fn s3(
        bucket: &str,
        region: &str,
        endpoint: Option<&str>,
        access_key_id: Option<&str>,
        secret_access_key: Option<&str>,
        prefix: &str,
        virtual_hosted_style: bool,
        timeouts: S3Timeouts,
    ) -> Result<Self> {
        let retry_config = object_store::RetryConfig {
            max_retries: timeouts.max_retries,
            retry_timeout: timeouts.retry_timeout,
            ..Default::default()
        };

        // object_store had a default total timeout of 30 seconds. That timeout canceled every
        // larger NAR. Requests now fail when there's no progress for a configured duration.
        // Examples include an upload with zero bytes sent, response headers that don't arrive and
        // a response body with no data.
        let mut builder = object_store::aws::AmazonS3Builder::new()
            .with_bucket_name(bucket)
            .with_region(region)
            .with_retry(retry_config)
            .with_http_connector(SharedHttpConnector {
                no_progress_timeout: timeouts.no_progress_timeout,
                allow_http: endpoint.is_some(),
            });

        if let Some(ep) = endpoint {
            builder = builder
                .with_endpoint(ep)
                .with_virtual_hosted_style_request(virtual_hosted_style)
                .with_allow_http(true);
        }
        if let Some(key) = access_key_id {
            builder = builder.with_access_key_id(key);
        }
        if let Some(secret) = secret_access_key {
            builder = builder.with_secret_access_key(secret);
        }

        let store = builder.build().context("create S3 NAR storage")?;
        let store = Arc::new(store);

        Ok(Self {
            object_or_host: ObjectOrHostStore::Object {
                inner: Arc::new(TimedStore::new(
                    Arc::clone(&store) as Arc<dyn ObjectStore>,
                    &STATS,
                    &GAUGES,
                )),
                local_base: None,
                s3_signer: Some(store),
            },
            prefix: crate::layout::normalize_prefix(prefix),
            hot: Arc::new(HotNarCache::disabled()),
            synced_parents: SyncedParentDirs::default(),
        })
    }

    fn object_path(&self, hash: &str) -> Path {
        let (shard, stem) = if hash.len() >= 2 {
            (&hash[..2], &hash[2..])
        } else {
            ("__", hash)
        };
        Path::from(format!("{}nars/{}/{}.nar.zst", self.prefix, shard, stem,))
    }

    async fn head_object(&self, path: &Path) -> Result<Option<object_store::ObjectMeta>> {
        let head = async {
            match self.object_or_host.file_store().head(path).await {
                Ok(meta) => Ok(Some(meta)),
                Err(object_store::Error::NotFound { .. }) => Ok(None),
                Err(e) => Err(e),
            }
        };
        bounded(head, OBJECT_STORAGE_TIMEOUT, "head object").await
    }

    pub(crate) async fn put_object(&self, path: Path, data: impl Into<PutPayload>) -> Result<()> {
        let data = data.into();
        let budget = single_write_budget(data.content_length());
        bounded(
            self.object_or_host.file_store().put(&path, data),
            budget,
            "Failed to upload object",
        )
        .await?;
        Ok(())
    }

    async fn get_object(&self, path: &Path) -> Result<Option<Vec<u8>>> {
        match self.object_or_host.file_store().get(path).await {
            Ok(result) => {
                let bytes = result.bytes().await.context("read object bytes")?;
                Ok(Some(bytes.to_vec()))
            }
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(e).context("get object"),
        }
    }

    pub(crate) async fn delete_object(&self, path: &Path) -> Result<()> {
        let delete = async {
            match self.object_or_host.file_store().delete(path).await {
                Err(object_store::Error::NotFound { .. }) => Ok(()),
                deleted => deleted,
            }
        };
        bounded(delete, OBJECT_STORAGE_TIMEOUT, "delete object").await
    }

    pub(crate) async fn get_stream_object(
        &self,
        path: &Path,
        offset: Option<u64>,
    ) -> Result<Option<(u64, BoxStream<'static, Result<Bytes>>)>> {
        use object_store::{GetOptions, GetRange};

        if let Some(base) = self.object_or_host.local_base() {
            let guard = OpGuard::start(&STATS, "get");
            let opened = local_stream(base.join(path.as_ref()), offset.unwrap_or(0)).await;

            guard.finish_with(opened.is_ok());
            return opened
                .map(|found| found.map(|(size, s)| (size, watch_stream(s, &STATS, &GAUGES))));
        }

        let Some(offset) = offset else {
            return match self.object_or_host.file_store().get(path).await {
                Ok(result) => {
                    let size = result.meta.size;
                    let stream = result
                        .into_stream()
                        .map(|chunk| chunk.context("read the object stream chunk"))
                        .boxed();
                    Ok(Some((size, stream)))
                }
                Err(object_store::Error::NotFound { .. }) => Ok(None),
                Err(e) => Err(e).context("open object stream"),
            };
        };

        let size = match self.head_object(path).await? {
            Some(meta) => meta.size,
            None => return Ok(None),
        };

        if offset >= size {
            let empty: BoxStream<'static, Result<Bytes>> = futures::stream::empty().boxed();
            return Ok(Some((size, empty)));
        }

        let opts = GetOptions {
            range: Some(GetRange::Offset(offset)),
            ..Default::default()
        };
        match self.object_or_host.file_store().get_opts(path, opts).await {
            Ok(result) => {
                let stream = result
                    .into_stream()
                    .map(|chunk| chunk.context("read the object range stream chunk"))
                    .boxed();
                Ok(Some((size, stream)))
            }
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(e).context("open object range stream"),
        }
    }

    async fn presign_object(
        &self,
        method: reqwest::Method,
        path: &Path,
        expires_in: std::time::Duration,
    ) -> Result<Option<gradient_wire::types::UrlWithSecretQuery>> {
        use object_store::signer::Signer as _;

        let Some(signer) = self.object_or_host.s3_signer() else {
            return Ok(None);
        };

        let url = signer
            .signed_url(method, path, expires_in)
            .await
            .context("generate presigned URL")?;

        Ok(Some(url.to_string().into()))
    }

    pub async fn ping(&self) -> Result<()> {
        let probe = Path::from(format!("{}__gradient_ping__", self.prefix));
        match self.object_or_host.file_store().head(&probe).await {
            Ok(_)
            | Err(object_store::Error::NotFound { .. })
            | Err(object_store::Error::PermissionDenied { .. }) => Ok(()),
            Err(e) => Err(e).context("storage backend unreachable"),
        }
    }

    /// The path of the id file, relative to the base directory or to the bucket.
    pub fn id_file_path(&self) -> Path {
        Path::from(format!("{}nars/storage-id", self.prefix))
    }

    pub async fn read_id_file(&self) -> Result<Option<uuid::Uuid>> {
        let Some(content) = self.get_object(&self.id_file_path()).await? else {
            return Ok(None);
        };
        let text = std::str::from_utf8(&content).context("read the NAR storage id file")?;
        text.trim()
            .parse()
            .map(Some)
            .context("read the NAR storage id file")
    }

    pub async fn write_id_file(&self, id: uuid::Uuid) -> Result<()> {
        self.put_object(self.id_file_path(), format!("{id}\n").into_bytes())
            .await
    }

    pub async fn put(&self, hash: &str, data: Vec<u8>) -> Result<()> {
        self.put_object(self.object_path(hash), data).await
    }

    pub async fn has_object_of_size(&self, hash: &str, size: u64) -> Result<bool> {
        if self.host_store_and_path_for_key(hash).is_some() {
            return self.exists(hash).await;
        }
        let stored = self.head_object(&self.object_path(hash)).await?;
        Ok(stored.is_some_and(|object| object.size == size))
    }

    pub async fn exists(&self, hash: &str) -> Result<bool> {
        if let Some((host, path)) = self.host_store_and_path_for_key(hash) {
            return host.store_path_has_gc_root_and_is_valid(&path).await;
        }
        Ok(self.head_object(&self.object_path(hash)).await?.is_some())
    }

    pub async fn verify_stored_object(&self, key: &str, file_hash: &str) -> Result<bool> {
        if self.host_store_and_path_for_key(key).is_some() {
            return self.exists(key).await;
        }
        let Some((_, mut stream)) = self.get_stream_object(&self.object_path(key), None).await?
        else {
            return Ok(false);
        };
        let mut hash = HashContext::new(Algorithm::SHA256);
        while let Some(chunk) = stream.next().await {
            hash.update(&chunk?);
        }
        Ok(finish_sha256_context_to_nix32_string(hash)? == normalize_nar_hash(file_hash))
    }

    pub async fn read_uploaded_nar_at_temporary_key_and_check_client_hash_and_sizes(
        &self,
        temporary: &ServerWrittenTemporaryNarKey,
        claimed: &ClientClaimedNarUploadHashesAndSizes<'_>,
    ) -> std::result::Result<ServerComputedNarAndCompressedFileHashesAndSizes, VerifyError> {
        let (size, stream) = self
            .get_stream_object(&temporary.0, None)
            .await?
            .ok_or(VerifyError::Missing)?;
        if size > claimed.file_size {
            return Err(VerifyError::CompressedUploadExceedsClaimedFileSize {
                limit: claimed.file_size,
            });
        }
        let reader = tokio_util::io::StreamReader::new(
            stream.map(|chunk| chunk.map_err(std::io::Error::other)),
        );
        verify_zstd_nar_stream_sha256_and_sizes_against_claims(reader, claimed).await
    }

    pub async fn put_reader<R: AsyncRead + Unpin + Send>(
        &self,
        hash: &str,
        reader: R,
    ) -> Result<()> {
        let object = self.object_path(hash);
        self.put_reader_at(object.clone(), reader).await?;
        self.sync_dirs_for_written_object(&object).await?;
        self.hot.invalidate(hash);
        Ok(())
    }

    pub(crate) async fn put_reader_at<R: AsyncRead + Unpin + Send>(
        &self,
        object: Path,
        mut reader: R,
    ) -> Result<u64> {
        let first_part = read_upload_part(&mut reader).await?;
        let mut next_byte = Vec::with_capacity(1);
        (&mut reader)
            .take(1)
            .read_to_end(&mut next_byte)
            .await
            .context("read the object while streaming to storage")?;
        if next_byte.is_empty() {
            let size = first_part.len() as u64;
            self.put_object(object, first_part).await?;
            return Ok(size);
        }
        let mut upload = self.start_multipart_upload(&object).await?;
        let rest = std::io::Cursor::new(next_byte).chain(reader);
        let uploaded = async {
            let size = upload_reader_parts(upload.as_mut(), first_part, rest, None).await?;
            complete_multipart_with_timeout(upload.as_mut()).await?;
            Ok(size)
        }
        .await;
        if uploaded.is_err() {
            abort_multipart_log_failure(upload.as_mut(), &object).await;
        }
        uploaded
    }

    async fn start_multipart_upload(&self, object: &Path) -> Result<Box<dyn MultipartUpload>> {
        bounded(
            self.object_or_host.file_store().put_multipart(object),
            OBJECT_STORAGE_TIMEOUT,
            "initiate multipart upload",
        )
        .await
    }

    pub async fn store_verified_zstd_nar<R: AsyncRead + Unpin + Send>(
        &self,
        hash: &str,
        compressed: R,
        claimed: &ClientClaimedNarUploadHashesAndSizes<'_>,
    ) -> std::result::Result<ServerComputedNarAndCompressedFileHashesAndSizes, VerifyError> {
        let key = claimed.object_storage_key_from_claimed_sha256(hash)?;
        let object = self.object_path(&key);
        let verified = if claimed.file_size <= MAX_IN_MEMORY_COMPRESSED_NAR_BYTES {
            let (bytes, verified) =
                read_verified_small_zstd_nar_upload(compressed, claimed).await?;
            self.put_object(object.clone(), bytes).await?;
            verified
        } else {
            self.upload_checked_multipart(&object, compressed, claimed)
                .await?
        };
        self.sync_dirs_for_written_object(&object).await?;
        self.hot.invalidate(&key);
        Ok(verified)
    }

    async fn upload_checked_multipart<R: AsyncRead + Unpin + Send>(
        &self,
        object: &Path,
        mut compressed: R,
        claimed: &ClientClaimedNarUploadHashesAndSizes<'_>,
    ) -> std::result::Result<ServerComputedNarAndCompressedFileHashesAndSizes, VerifyError> {
        let first_part = read_upload_part(&mut compressed).await?;
        let mut upload = self.start_multipart_upload(object).await?;
        let (parts_to_check, mut parts) = mpsc::channel(1);
        let parts = futures::stream::poll_fn(move |cx| parts.poll_recv(cx));
        let (uploaded, checked) = tokio::join!(
            upload_reader_parts(
                upload.as_mut(),
                first_part,
                compressed,
                Some(parts_to_check)
            ),
            verify_zstd_nar_stream_sha256_and_sizes_against_claims(
                tokio_util::io::StreamReader::new(parts.map(Ok::<Bytes, std::io::Error>)),
                claimed,
            ),
        );
        let stored = async {
            uploaded?;
            let verified = checked?;
            complete_multipart_with_timeout(upload.as_mut()).await?;
            Ok(verified)
        }
        .await;
        if stored.is_err() {
            abort_multipart_log_failure(upload.as_mut(), object).await;
        }
        stored
    }

    pub async fn get(&self, hash: &str) -> Result<Option<Vec<u8>>> {
        self.get_object(&self.object_path(hash)).await
    }

    pub async fn adopt_file(&self, hash: &str, path: &std::path::Path) -> Result<()> {
        self.adopt_into(self.object_path(hash), path).await
    }

    async fn adopt_into(&self, object: Path, staged: &std::path::Path) -> Result<()> {
        let moved = self.move_staged_file(object, staged);
        match self.object_or_host.local_base() {
            Some(_) => warn_when_saving_is_slow(moved).await,
            None => moved.await,
        }
    }

    async fn sync_dirs_for_written_object(&self, object: &Path) -> Result<()> {
        let Some(base) = self.object_or_host.local_base() else {
            return Ok(());
        };
        let file = base.join(object.as_ref());
        if file
            .parent()
            .is_some_and(|directory| self.synced_parents.0.lock().contains(directory))
        {
            return Ok(());
        }
        self.synced_parents
            .sync_dirs_for_renamed(base, [file.as_path()])
            .await
    }

    pub async fn sync_dirs_for_stored_object(&self, key: &str) -> Result<()> {
        let Some(base) = self.object_or_host.local_base() else {
            return Ok(());
        };
        let file = base.join(self.object_path(key).as_ref());
        self.synced_parents
            .sync_dirs_for_renamed(base, [file.as_path()])
            .await
    }

    async fn move_staged_file(&self, object: Path, staged: &std::path::Path) -> Result<()> {
        if let Some(base) = self.object_or_host.local_base() {
            let dest = base.join(object.as_ref());
            if let Some(parent) = dest.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .context("create the object directory")?;
            }
            match tokio::fs::rename(staged, &dest).await {
                Ok(()) => {
                    return self
                        .synced_parents
                        .sync_dirs_for_renamed(base, [dest.as_path()])
                        .await;
                }
                Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
                Err(e) => return Err(e).context("rename the staged file into the store"),
            }
        }

        let file = tokio::fs::File::open(staged)
            .await
            .context("open the staged file")?;
        self.put_reader_at(object, file).await?;
        tokio::fs::remove_file(staged)
            .await
            .context("remove the staged file after upload")
    }

    pub async fn write_batch_and_sync(&self, objects: Vec<(String, Bytes)>) -> Result<()> {
        let Some(base) = self.object_or_host.local_base() else {
            return futures::stream::iter(objects)
                .map(|(key, data)| self.put_object(self.object_path(&key), data))
                .buffer_unordered(CONCURRENT_BATCH_WRITES)
                .try_collect()
                .await;
        };
        let destinations: Vec<(PathBuf, Bytes)> = objects
            .into_iter()
            .map(|(key, data)| (base.join(self.object_path(&key).as_ref()), data))
            .collect();
        warn_when_saving_is_slow(self.write_files_and_sync(base, destinations)).await
    }

    async fn write_files_and_sync(
        &self,
        base: &std::path::Path,
        destinations: Vec<(PathBuf, Bytes)>,
    ) -> Result<()> {
        let temporary_upload_dir = base.join(format!("{}{TEMPORARY_NAR_UPLOADS}", self.prefix));
        tokio::fs::create_dir_all(&temporary_upload_dir)
            .await
            .context("create the temporary upload directory")?;
        if destinations.len() >= SYNC_FILESYSTEM_FROM_FILE_COUNT {
            return write_temp_files_sync_and_rename(&temporary_upload_dir, &destinations).await;
        }
        futures::future::try_join_all(destinations.iter().map(|(dest, data)| {
            write_temp_file_sync_and_rename(&temporary_upload_dir, dest, data)
        }))
        .await?;
        let files = destinations.iter().map(|(dest, _)| dest.as_path());
        self.synced_parents.sync_dirs_for_renamed(base, files).await
    }

    async fn get_stream_from(
        &self,
        hash: &str,
        offset: u64,
    ) -> Result<Option<(u64, BoxStream<'static, Result<Bytes>>)>> {
        self.get_stream_object(&self.object_path(hash), (offset > 0).then_some(offset))
            .await
    }

    pub async fn delete(&self, hash: &str) -> Result<()> {
        self.hot.invalidate(hash);
        if let Some((host, path)) = self.host_store_and_path_for_key(hash) {
            let roots = host.roots.clone();
            return tokio::task::spawn_blocking(move || roots.remove(&path))
                .await
                .context("Remove the gc root")?
                .map(drop);
        }
        self.delete_object(&self.object_path(hash)).await
    }

    pub fn local_base(&self) -> Option<&std::path::Path> {
        self.object_or_host.local_base()
    }

    pub fn local_disk_total_and_free_bytes(&self) -> Result<Option<DiskSpace>> {
        let directories = match &self.object_or_host {
            ObjectOrHostStore::Host {
                host, local_base, ..
            } => vec![host.store_dir.as_path(), local_base.as_path()],
            ObjectOrHostStore::Object {
                local_base: Some(base),
                ..
            } => vec![base.as_path()],
            ObjectOrHostStore::Object {
                local_base: None, ..
            } => return Ok(None),
        };
        let spaces = directories
            .into_iter()
            .map(disk_space_of_dir)
            .collect::<Result<Vec<_>>>()?;
        Ok(spaces.into_iter().min_by_key(|space| space.free_bytes))
    }

    pub fn presigner_available(&self) -> bool {
        self.object_or_host.s3_signer().is_some()
    }

    pub fn with_hot_cache(mut self, hot: HotNarCache) -> Self {
        self.hot = Arc::new(hot);
        self
    }

    pub fn hot(&self) -> &HotNarCache {
        &self.hot
    }

    pub async fn presigned_get_url(
        &self,
        hash: &str,
        expires_in: std::time::Duration,
    ) -> Result<Option<gradient_wire::types::UrlWithSecretQuery>> {
        self.presign_object(reqwest::Method::GET, &self.object_path(hash), expires_in)
            .await
    }

    fn temporary_upload_object_path_for_store_path_hash(&self, hash: &str) -> Path {
        Path::from(format!(
            "{}{TEMPORARY_NAR_UPLOADS}/{hash}-{}.nar.zst",
            self.prefix,
            uuid::Uuid::now_v7()
        ))
    }

    pub async fn stream_reader_to_temporary_upload<R: AsyncRead + Unpin + Send>(
        &self,
        hash: &str,
        reader: R,
    ) -> Result<(ServerWrittenTemporaryNarKey, u64)> {
        let upload = self.temporary_upload_object_path_for_store_path_hash(hash);
        let size = self.put_reader_at(upload.clone(), reader).await?;
        Ok((ServerWrittenTemporaryNarKey(upload), size))
    }

    async fn move_storage_object_to_key(&self, from: &Path, to: &Path, size: u64) -> Result<()> {
        // An S3 copy request can copy objects up to 5 GiB. Larger objects move through a stream.
        if self.object_or_host.s3_signer().is_some() && size > S3_COPY_OBJECT_MAX_SIZE_BYTES {
            let (_, stream) = self
                .get_stream_object(from, None)
                .await?
                .context("Move object in storage")?;
            let reader = tokio_util::io::StreamReader::new(
                stream.map(|chunk| chunk.map_err(std::io::Error::other)),
            );
            self.put_reader_at(to.clone(), reader).await?;
            self.delete_object(from).await
        } else {
            self.object_or_host
                .file_store()
                .rename(from, to)
                .await
                .context("Move object in storage")
        }
    }

    async fn presigned_temporary_nar_upload(
        &self,
        hash: &str,
        nar_size: u64,
    ) -> Result<Option<StorageTarget>> {
        let upload = self.temporary_upload_object_path_for_store_path_hash(hash);
        Ok(self
            .presign_object(
                reqwest::Method::PUT,
                &upload,
                crate::multipart::presigned_nar_upload_and_lease_duration(nar_size),
            )
            .await?
            .map(|url| StorageTarget::PresignedPutToTemporaryUploadObject {
                url,
                temporary_nar_storage_key: upload.to_string(),
            }))
    }

    pub async fn move_verified_upload_to_final_storage_key(
        &self,
        hash: &str,
        temporary: &ServerWrittenTemporaryNarKey,
        verified: &ServerComputedNarAndCompressedFileHashesAndSizes,
    ) -> Result<()> {
        let key = verified.object_storage_key_for_store_path_hash_and_compressed_file_sha256(hash);
        let object = self.object_path(&key);
        self.move_storage_object_to_key(&temporary.0, &object, verified.file_size())
            .await
            .context("Move the verified upload to the final storage key")?;
        self.sync_dirs_for_written_object(&object).await?;
        self.hot.invalidate(&key);
        Ok(())
    }

    pub async fn commit_client_upload_to_final_storage_key(
        &self,
        hash: &str,
        client_temporary_nar_storage_key: &str,
        claimed: &ClientClaimedNarUploadHashesAndSizes<'_>,
    ) -> std::result::Result<ServerComputedNarAndCompressedFileHashesAndSizes, VerifyError> {
        let client_object = Path::from(client_temporary_nar_storage_key);
        let stored = async {
            if claimed.file_size > MAX_IN_MEMORY_COMPRESSED_NAR_BYTES {
                let temporary = ServerWrittenTemporaryNarKey(
                    self.temporary_upload_object_path_for_store_path_hash(hash),
                );
                self.move_storage_object_to_key(&client_object, &temporary.0, claimed.file_size)
                    .await
                    .map_err(|error| match error.downcast_ref() {
                        Some(object_store::Error::NotFound { .. }) => VerifyError::Missing,
                        _ => error.into(),
                    })?;
                return self
                    .verify_temp_nar_and_move_to_final_storage_key(hash, &temporary, claimed)
                    .await;
            }
            let (size, stream) = self
                .get_stream_object(&client_object, None)
                .await?
                .ok_or(VerifyError::Missing)?;
            if size > claimed.file_size {
                return Err(VerifyError::CompressedUploadExceedsClaimedFileSize {
                    limit: claimed.file_size,
                });
            }
            let reader = tokio_util::io::StreamReader::new(stream.map_err(std::io::Error::other));
            let (bytes, verified) = read_verified_small_zstd_nar_upload(reader, claimed).await?;
            let key =
                verified.object_storage_key_for_store_path_hash_and_compressed_file_sha256(hash);
            let (saved, ()) = tokio::join!(
                self.put_object(self.object_path(&key), bytes),
                self.delete_temporary_upload_ignoring_failure(
                    hash,
                    client_temporary_nar_storage_key
                ),
            );
            saved?;
            self.hot.invalidate(&key);
            Ok(verified)
        }
        .await;
        if stored.is_err() {
            self.delete_temporary_upload_ignoring_failure(hash, client_temporary_nar_storage_key)
                .await;
        }
        stored
    }

    pub async fn verify_temp_nar_and_move_to_final_storage_key(
        &self,
        hash: &str,
        temporary: &ServerWrittenTemporaryNarKey,
        claimed: &ClientClaimedNarUploadHashesAndSizes<'_>,
    ) -> std::result::Result<ServerComputedNarAndCompressedFileHashesAndSizes, VerifyError> {
        let stored = async {
            let verified = self
                .read_uploaded_nar_at_temporary_key_and_check_client_hash_and_sizes(
                    temporary, claimed,
                )
                .await?;
            self.move_verified_upload_to_final_storage_key(hash, temporary, &verified)
                .await?;
            Ok(verified)
        }
        .await;
        if stored.is_err() {
            self.delete_temporary_upload_ignoring_failure(hash, temporary.as_str())
                .await;
        }
        stored
    }

    async fn delete_temporary_upload_ignoring_failure(
        &self,
        hash: &str,
        temporary_nar_storage_key: &str,
    ) {
        if let Err(e) = self
            .delete_temporary_nar_upload(temporary_nar_storage_key)
            .await
        {
            tracing::warn!(%hash, error = %e, "Failed to delete temporary NAR upload");
        }
    }

    pub async fn delete_temporary_nar_upload(&self, temporary_nar_storage_key: &str) -> Result<()> {
        self.delete_object(&Path::from(temporary_nar_storage_key))
            .await
    }

    pub async fn delete_expired_temporary_nar_uploads(&self) -> Result<u64> {
        let now = std::time::SystemTime::now();
        let prefix = Path::from(format!("{}{TEMPORARY_NAR_UPLOADS}", self.prefix));
        let mut listing = self.object_or_host.file_store().list(Some(&prefix));
        let mut removed = 0;
        while let Some(item) = listing.next().await {
            let meta = item.context("list temporary NAR uploads")?;
            if crate::multipart::is_temporary_nar_upload_old_enough_to_delete(
                meta.last_modified.into(),
                now,
            ) {
                self.delete_object(&meta.location).await?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    async fn presigned_multipart(
        &self,
        hash: &str,
        nar_size: u64,
    ) -> Result<Option<StorageTarget>> {
        let Some(s3) = self.object_or_host.s3_signer() else {
            return Ok(None);
        };
        let upload = self.temporary_upload_object_path_for_store_path_hash(hash);
        let grant = crate::multipart::presign(s3, &STATS, &upload, nar_size).await?;
        Ok(Some(StorageTarget::Multipart {
            grant,
            temporary_nar_storage_key: upload.to_string(),
        }))
    }

    pub async fn complete_multipart(
        &self,
        temporary_nar_storage_key: &str,
        receipt: &gradient_wire::types::CompletedMultipart,
    ) -> Result<ServerWrittenTemporaryNarKey> {
        let completed = Path::from(temporary_nar_storage_key);
        let s3 = self
            .object_or_host
            .s3_signer()
            .context("multipart upload reported to a store without S3")?;
        crate::multipart::complete(s3, &STATS, &completed, receipt).await?;
        Ok(ServerWrittenTemporaryNarKey(completed))
    }

    pub async fn abort_multipart(
        &self,
        temporary_nar_storage_key: &str,
        upload_id: &str,
    ) -> Result<()> {
        match self.object_or_host.s3_signer() {
            Some(s3) => {
                crate::multipart::abort(s3, &Path::from(temporary_nar_storage_key), upload_id).await
            }
            None => Ok(()),
        }
    }

    fn eval_cache_path(&self, key: &str) -> Path {
        Path::from(format!("{}{}", self.prefix, key))
    }

    pub async fn put_eval_cache(&self, key: &str, data: Vec<u8>) -> Result<()> {
        self.put_object(self.eval_cache_path(key), data).await
    }

    pub async fn get_eval_cache(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.get_object(&self.eval_cache_path(key)).await
    }

    pub async fn get_eval_cache_stream(
        &self,
        key: &str,
    ) -> Result<Option<(u64, BoxStream<'static, Result<Bytes>>)>> {
        self.get_stream_object(&self.eval_cache_path(key), None)
            .await
    }

    pub async fn presigned_eval_cache_get_url(
        &self,
        key: &str,
        expires_in: std::time::Duration,
    ) -> Result<Option<gradient_wire::types::UrlWithSecretQuery>> {
        self.presign_object(reqwest::Method::GET, &self.eval_cache_path(key), expires_in)
            .await
    }

    pub async fn presigned_eval_cache_put_url(
        &self,
        key: &str,
        expires_in: std::time::Duration,
    ) -> Result<Option<gradient_wire::types::UrlWithSecretQuery>> {
        self.presign_object(reqwest::Method::PUT, &self.eval_cache_path(key), expires_in)
            .await
    }

    pub async fn copy_eval_cache(&self, from_key: &str, to_key: &str) -> Result<()> {
        self.object_or_host
            .file_store()
            .copy(
                &self.eval_cache_path(from_key),
                &self.eval_cache_path(to_key),
            )
            .await
            .with_context(|| format!("copy eval-cache object {from_key} to {to_key}"))
    }

    pub async fn delete_eval_cache(&self, key: &str) -> Result<()> {
        self.delete_object(&self.eval_cache_path(key)).await
    }

    fn blob_path(&self, project: uuid::Uuid, hash: &[u8; 32]) -> Path {
        let hex = hex::encode(hash);
        let shard = &hex[..2];
        Path::from(format!(
            "{}build-request-blobs/{}/{}/{}",
            self.prefix, project, shard, hex,
        ))
    }

    pub async fn put_blob(
        &self,
        project: uuid::Uuid,
        hash: &[u8; 32],
        data: Vec<u8>,
    ) -> Result<()> {
        self.put_object(self.blob_path(project, hash), data).await
    }

    pub async fn get_blob(&self, project: uuid::Uuid, hash: &[u8; 32]) -> Result<Option<Vec<u8>>> {
        self.get_object(&self.blob_path(project, hash)).await
    }

    pub async fn delete_blob(&self, project: uuid::Uuid, hash: &[u8; 32]) -> Result<()> {
        self.delete_object(&self.blob_path(project, hash)).await
    }

    fn exec_output_path(&self, job: uuid::Uuid, path: &str) -> Path {
        Path::from(format!("{}{}", self.prefix, exec_output_key(job, path)))
    }

    pub async fn adopt_exec_output(
        &self,
        job: uuid::Uuid,
        path: &str,
        staged: &std::path::Path,
    ) -> Result<()> {
        self.adopt_into(self.exec_output_path(job, path), staged)
            .await
    }

    pub async fn open_exec_output(
        &self,
        job: uuid::Uuid,
        path: &str,
        offset: u64,
    ) -> Result<Option<(u64, BoxStream<'static, Result<Bytes>>)>> {
        self.get_stream_object(&self.exec_output_path(job, path), Some(offset))
            .await
    }

    pub async fn get_exec_output(
        &self,
        job: uuid::Uuid,
        path: &str,
        max: usize,
    ) -> Result<Option<Vec<u8>>> {
        let object = self.exec_output_path(job, path);
        match self.head_object(&object).await? {
            None => Ok(None),
            Some(meta) if meta.size > max as u64 => {
                anyhow::bail!(
                    "exec output {path} is {} bytes, the limit is {max}",
                    meta.size
                )
            }
            Some(_) => self.get_object(&object).await,
        }
    }

    pub async fn delete_exec_outputs(&self, job: uuid::Uuid) -> Result<()> {
        let listed = Path::from(format!("{}{EXEC_OUTPUTS_DIR}/{job}", self.prefix));
        let mut stream = self.object_or_host.file_store().list(Some(&listed));
        while let Some(item) = stream.next().await {
            let meta = item.context("list exec outputs")?;
            self.delete_object(&meta.location).await?;
        }
        Ok(())
    }

    pub async fn list_exec_output_jobs(&self) -> Result<Vec<uuid::Uuid>> {
        let listed = Path::from(format!("{}{EXEC_OUTPUTS_DIR}", self.prefix));
        let mut stream = self.object_or_host.file_store().list(Some(&listed));
        let mut jobs = std::collections::BTreeSet::new();
        while let Some(item) = stream.next().await {
            let location = item.context("list exec outputs")?.location.to_string();
            let job = location
                .strip_prefix(self.prefix.as_str())
                .and_then(|key| key.strip_prefix(EXEC_OUTPUTS_DIR))
                .and_then(|rest| rest.split('/').nth(1))
                .and_then(|job| uuid::Uuid::parse_str(job).ok());
            jobs.extend(job);
        }
        Ok(jobs.into_iter().collect())
    }

    pub async fn upload_tarball(&self, key: &str, staged: &std::path::Path) -> Result<()> {
        self.adopt_into(Path::from(format!("{}{key}", self.prefix)), staged)
            .await
    }

    pub async fn open_channel_tarball_stream(
        &self,
        key: &str,
    ) -> Result<Option<(u64, BoxStream<'static, Result<Bytes>>)>> {
        self.get_stream_object(&Path::from(format!("{}{key}", self.prefix)), None)
            .await
    }

    pub async fn delete_channel_tarball(&self, key: &str) -> Result<()> {
        self.delete_object(&Path::from(format!("{}{key}", self.prefix)))
            .await
    }

    pub async fn list_channel_tarballs(&self) -> Result<Vec<(String, i64)>> {
        let listed = Path::from(format!("{}{CHANNEL_TARBALLS_DIR}", self.prefix));
        let mut stream = self.object_or_host.file_store().list(Some(&listed));
        let mut tarballs = Vec::new();
        while let Some(item) = stream.next().await {
            let meta = item.context("list channel tarballs")?;
            let location = meta.location.to_string();
            if let Some(key) = location.strip_prefix(self.prefix.as_str()) {
                tarballs.push((key.to_owned(), meta.last_modified.timestamp()));
            }
        }
        Ok(tarballs)
    }

    pub fn shards() -> Vec<String> {
        let chars = gradient_util::nix_hash::NIX32_CHARS;
        chars
            .iter()
            .flat_map(|&a| {
                chars
                    .iter()
                    .map(move |&b| format!("{}{}", a as char, b as char))
            })
            .collect()
    }

    /// The orphan sweep is using the last-modified time to spare fresh NARs. An upload is landing
    /// before the eval is committing its rows, and reclaiming it would strand a zombie
    /// `cached_path`.
    pub async fn list_shard(&self, shard: &str) -> Result<Vec<(String, i64)>> {
        let prefix = Path::from(format!("{}nars/{shard}", self.prefix));
        let mut stream = self.object_or_host.file_store().list(Some(&prefix));
        let mut hashes = Vec::new();
        while let Some(item) = stream.next().await {
            let meta = item.context("list NAR store")?;
            if let Some(stem) = meta
                .location
                .filename()
                .and_then(|name| name.strip_suffix(".nar.zst"))
            {
                hashes.push((format!("{shard}{stem}"), meta.last_modified.timestamp()));
            }
        }
        if let Some(host) = self.host_store() {
            hashes.extend(host.list_gc_roots_in_prefix(shard).await?);
        }
        Ok(hashes)
    }

    pub async fn list_eval_cache_segments(
        &self,
        cache: CacheId,
        project: ProjectId,
        fingerprint: &CheckedEvalCacheFingerprint,
    ) -> Result<Vec<(String, u64)>> {
        self.list_eval_cache_segment_object_keys_and_sizes_under_prefix(&eval_cache_segment_prefix(
            cache,
            project,
            fingerprint,
        ))
        .await
    }

    async fn list_eval_cache_segment_object_keys_and_sizes_under_prefix(
        &self,
        prefix: &str,
    ) -> Result<Vec<(String, u64)>> {
        let listed = self.eval_cache_path(prefix);
        let mut stream = self.object_or_host.file_store().list(Some(&listed));
        let mut segments = Vec::new();
        while let Some(item) = stream.next().await {
            let meta = item.context("list eval cache segments")?;
            let location = meta.location.to_string();
            if let Some(key) = location.strip_prefix(self.prefix.as_str()) {
                segments.push((key.to_owned(), meta.size));
            }
        }

        segments.sort_unstable();
        Ok(segments)
    }

    pub async fn list_eval_cache_segment_keys_with_last_modified_unix_seconds(
        &self,
    ) -> Result<Vec<(String, i64)>> {
        let listed = self.eval_cache_path("eval-cache-segments");
        let mut stream = self.object_or_host.file_store().list(Some(&listed));
        let mut segments = Vec::new();
        while let Some(item) = stream.next().await {
            let meta = item.context("list eval cache segments")?;
            let location = meta.location.to_string();
            if let Some(key) = location.strip_prefix(self.prefix.as_str()) {
                segments.push((key.to_owned(), meta.last_modified.timestamp()));
            }
        }

        Ok(segments)
    }

    pub async fn delete_eval_cache_segments(
        &self,
        cache: CacheId,
        project: ProjectId,
        fingerprint: &CheckedEvalCacheFingerprint,
    ) -> Result<()> {
        let prefix = eval_cache_segment_prefix(cache, project, fingerprint);
        for (key, _) in self
            .list_eval_cache_segment_object_keys_and_sizes_under_prefix(&prefix)
            .await?
        {
            self.delete_eval_cache(&key).await?;
        }

        Ok(())
    }

    pub async fn list_blobs(&self) -> Result<Vec<(uuid::Uuid, [u8; 32], i64)>> {
        let prefix = Path::from(format!("{}build-request-blobs", self.prefix));
        let mut stream = self.object_or_host.file_store().list(Some(&prefix));
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            let meta = item.context("list build-request-blobs")?;
            let p = meta.location.to_string();
            let parts: Vec<&str> = p.split('/').collect();
            if parts.len() < 3 {
                continue;
            }
            let hash_hex = parts[parts.len() - 1];
            let project_part = parts[parts.len() - 3];
            let Ok(project) = uuid::Uuid::parse_str(project_part) else {
                tracing::debug!(path = %p, "skipping blob with non-uuid project dir");
                continue;
            };
            let Ok(hash_vec) = hex::decode(hash_hex) else {
                tracing::debug!(path = %p, "skipping blob with non-hex name");
                continue;
            };
            if hash_vec.len() != 32 {
                tracing::debug!(path = %p, "skipping blob with non-32-byte hash");
                continue;
            }
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&hash_vec);
            out.push((project, hash, meta.last_modified.timestamp()));
        }
        Ok(out)
    }
}

const EXEC_OUTPUTS_DIR: &str = "exec-outputs";

pub fn exec_output_key(job: uuid::Uuid, path: &str) -> String {
    format!("{EXEC_OUTPUTS_DIR}/{job}/{path}")
}

/// The object key for the channel tarball is `channel-tarballs/{task}/{update}.tar.zst`. `task` is the ID of the channel task. `update` is the ID of the `channel_update` row. The key is in `channel_update.tarball`.
pub fn channel_tarball_key(task: uuid::Uuid, update: uuid::Uuid) -> String {
    format!("{CHANNEL_TARBALLS_DIR}/{task}/{update}.tar.zst")
}

const CHANNEL_TARBALLS_DIR: &str = "channel-tarballs";

async fn local_stream(
    path: PathBuf,
    offset: u64,
) -> Result<Option<(u64, BoxStream<'static, Result<Bytes>>)>> {
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("open local NAR"),
    };

    let size = file.metadata().await.context("stat local NAR")?.len();
    if offset >= size {
        return Ok(Some((size, futures::stream::empty().boxed())));
    }

    file.seek(SeekFrom::Start(offset))
        .await
        .context("seek local NAR")?;
    let stream = tokio_util::io::ReaderStream::with_capacity(file, BULK_CHUNK_SIZE)
        .map(|c| c.context("read local NAR"))
        .boxed();
    Ok(Some((size, stream)))
}

impl std::fmt::Debug for NarStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NarStore")
            .field("kind", &self.kind())
            .finish()
    }
}

pub enum NarSource {
    Hot(Bytes),
    Stream {
        size: Option<u64>,
        stream: BoxStream<'static, Result<Bytes>>,
    },
}

impl NarSource {
    pub fn size(&self) -> Option<u64> {
        match self {
            NarSource::Hot(bytes) => Some(bytes.len() as u64),
            NarSource::Stream { size, .. } => *size,
        }
    }
}

async fn collect(mut stream: BoxStream<'static, Result<Bytes>>, size: u64) -> Result<Bytes> {
    let mut buf = BytesMut::with_capacity(usize::try_from(size).unwrap_or(0));
    while let Some(chunk) = stream.next().await {
        buf.extend_from_slice(&chunk?);
    }

    Ok(buf.freeze())
}

impl NarStore {
    pub async fn open(&self, hash: &str, offset: u64) -> Result<Option<NarSource>> {
        if let Some((host, path)) = self.host_store_and_path_for_key(hash) {
            return Ok(host.path_exists(&path).await?.then(|| NarSource::Stream {
                size: None,
                stream: host.zstd_nar_stream(&path),
            }));
        }

        if let Some(bytes) = self.hot.get(hash) {
            return Ok(Some(NarSource::Hot(bytes)));
        }

        let Some((size, stream)) = self.get_stream_from(hash, offset).await? else {
            return Ok(None);
        };

        if offset == 0 && self.hot.admits(size) {
            let bytes = self.hot.get_or_load(hash, collect(stream, size)).await?;
            return Ok(Some(NarSource::Hot(bytes)));
        }

        Ok(Some(NarSource::Stream {
            size: Some(size),
            stream,
        }))
    }

    pub async fn open_uncompressed(
        &self,
        hash: &str,
    ) -> Result<Option<Pin<Box<dyn AsyncBufRead + Send>>>> {
        if let Some((host, path)) = self.host_store_and_path_for_key(hash) {
            return Ok(host.path_exists(&path).await?.then(|| {
                Box::pin(store_path_nar_reader(&host.store_dir, &path))
                    as Pin<Box<dyn AsyncBufRead + Send>>
            }));
        }

        let stream = match self.hot.get(hash) {
            Some(bytes) => futures::stream::once(async move { Ok(bytes) }).boxed(),
            None => match self
                .get_stream_object(&self.object_path(hash), None)
                .await?
            {
                Some((_, stream)) => stream,
                None => return Ok(None),
            },
        };
        Ok(Some(Box::pin(BufReader::new(nar_reader_from_stream(
            stream,
        )))))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum StorageTarget {
    Passthrough,
    Put {
        url: gradient_wire::types::UrlWithSecretQuery,
    },
    PresignedPutToTemporaryUploadObject {
        url: gradient_wire::types::UrlWithSecretQuery,
        temporary_nar_storage_key: String,
    },
    Multipart {
        grant: gradient_wire::types::PresignedMultipart,
        temporary_nar_storage_key: String,
    },
}

pub fn upload_lease(target: &StorageTarget, size: u64) -> Option<std::time::Duration> {
    match target {
        StorageTarget::Passthrough => None,
        StorageTarget::Put { .. } => Some(PRESIGN_TTL),
        StorageTarget::PresignedPutToTemporaryUploadObject { .. }
        | StorageTarget::Multipart { .. } => Some(
            crate::multipart::presigned_nar_upload_and_lease_duration(size),
        ),
    }
}

impl NarStore {
    pub async fn upload_target(&self, object: &ObjectKey, size: u64) -> Result<StorageTarget> {
        if !self.presigner_available() {
            return Ok(StorageTarget::Passthrough);
        }
        let missing = || anyhow::anyhow!("the S3 store could not presign an upload for {object:?}");
        match object {
            ObjectKey::Rest(_) => Ok(StorageTarget::Passthrough),
            ObjectKey::Nar(_) if size <= MAX_IN_MEMORY_COMPRESSED_NAR_BYTES => {
                Ok(StorageTarget::Passthrough)
            }
            ObjectKey::Nar(hash) if size > MULTIPART_UPLOAD_THRESHOLD_BYTES => self
                .presigned_multipart(hash, size)
                .await?
                .ok_or_else(missing),
            ObjectKey::Nar(hash) => self
                .presigned_temporary_nar_upload(hash, size)
                .await?
                .ok_or_else(missing),
            ObjectKey::EvalCache(key) => self
                .presigned_eval_cache_put_url(key, PRESIGN_TTL)
                .await?
                .map(|url| StorageTarget::Put { url })
                .ok_or_else(missing),
        }
    }

    pub async fn verify_eval_cache(&self, key: &str, size: u64) -> Result<()> {
        let meta = self
            .head_object(&self.eval_cache_path(key))
            .await?
            .with_context(|| format!("eval-cache object {key} is missing"))?;
        anyhow::ensure!(
            meta.size == size,
            "eval-cache object {key} is {} bytes, expected {size}",
            meta.size
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval_cache_segment::{eval_cache_segment_key, parse_new_layout_cache_segment_key};
    use tempfile::TempDir;

    fn files_in(directory: &std::path::Path) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect()
    }

    #[tokio::test]
    async fn a_small_batch_is_written_with_one_flush_per_file_and_directory() {
        let dir = TempDir::new().unwrap();
        let store = NarStore::local(dir.path()).unwrap();
        let (key_a, key_b) = (
            format!("0a{}", "b".repeat(30)),
            format!("0a{}", "c".repeat(30)),
        );
        let (a, b) = (Bytes::from_static(b"nar a"), Bytes::from_static(b"nar b"));
        store
            .write_batch_and_sync(vec![("0a".repeat(16), a.clone())])
            .await
            .unwrap();
        let before = TEST_FLUSH_COUNT.get();

        store
            .write_batch_and_sync(vec![(key_a.clone(), a.clone()), (key_b.clone(), b.clone())])
            .await
            .unwrap();

        assert_eq!(store.get(&key_a).await.unwrap(), Some(a.to_vec()));
        assert_eq!(store.get(&key_b).await.unwrap(), Some(b.to_vec()));
        assert_eq!(TEST_FLUSH_COUNT.get() - before, 3);
        assert_eq!(files_in(&dir.path().join("nars/0a")).len(), 3);
        assert!(files_in(&dir.path().join(TEMPORARY_NAR_UPLOADS)).is_empty());
    }

    #[tokio::test]
    async fn a_small_batch_flushes_all_parents_of_a_directory_another_upload_created() {
        let dir = TempDir::new().unwrap();
        let store = NarStore::local(dir.path()).unwrap();
        std::fs::create_dir_all(dir.path().join("nars/0a")).unwrap();
        let before = TEST_FLUSH_COUNT.get();

        store
            .write_batch_and_sync(vec![("0a".repeat(16), Bytes::from_static(b"nar"))])
            .await
            .unwrap();

        assert_eq!(TEST_FLUSH_COUNT.get() - before, 4);
    }

    #[tokio::test]
    async fn a_moved_file_flushes_all_parents_of_a_directory_another_upload_created() {
        let dir = TempDir::new().unwrap();
        let store = NarStore::local(dir.path()).unwrap();
        std::fs::create_dir_all(dir.path().join("nars/0a")).unwrap();
        let received = dir.path().join("received");
        for (key, flushes) in [
            ("0a".repeat(16), 3),
            (format!("0a{}", "b".repeat(30)), 1),
            (format!("0b{}", "b".repeat(30)), 2),
        ] {
            std::fs::write(&received, b"nar").unwrap();
            let before = TEST_FLUSH_COUNT.get();

            store.adopt_file(&key, &received).await.unwrap();

            assert_eq!(TEST_FLUSH_COUNT.get() - before, flushes, "{key}");
            assert_eq!(store.get(&key).await.unwrap(), Some(b"nar".to_vec()));
        }
    }

    #[tokio::test]
    async fn a_directory_that_failed_to_sync_is_synced_again() {
        let dir = TempDir::new().unwrap();
        let nar = dir.path().join("nars/0a/a.nar.zst");
        let synced = SyncedParentDirs::default();
        let missing = synced
            .sync_dirs_for_renamed(dir.path(), [nar.as_path()])
            .await;
        assert!(missing.is_err());
        std::fs::create_dir_all(nar.parent().unwrap()).unwrap();
        let before = TEST_FLUSH_COUNT.get();

        synced
            .sync_dirs_for_renamed(dir.path(), [nar.as_path()])
            .await
            .unwrap();

        assert_eq!(TEST_FLUSH_COUNT.get() - before, 3);
    }

    #[tokio::test]
    async fn a_nar_written_by_the_server_flushes_the_parents_of_its_directory_once() {
        let dir = TempDir::new().unwrap();
        let store = NarStore::local(dir.path()).unwrap();
        std::fs::create_dir_all(dir.path().join("nars/0a")).unwrap();
        for (content, flushes) in [(b"a", 3), (b"b", 0)] {
            let nar = CompressedNar::of(content.to_vec());
            let before = TEST_FLUSH_COUNT.get();

            store
                .store_verified_zstd_nar(&"0a".repeat(16), &nar.compressed[..], &nar.claimed())
                .await
                .unwrap();

            assert_eq!(TEST_FLUSH_COUNT.get() - before, flushes);
        }
    }

    #[tokio::test]
    async fn a_large_batch_is_written_with_two_flushes() {
        let dir = TempDir::new().unwrap();
        let store = NarStore::local(dir.path()).unwrap();
        let objects: Vec<(String, Bytes)> = (0..300)
            .map(|n| {
                (
                    format!("{n:032}").chars().rev().collect(),
                    Bytes::from(format!("nar {n}")),
                )
            })
            .collect();
        let before = TEST_FLUSH_COUNT.get();

        store.write_batch_and_sync(objects.clone()).await.unwrap();

        assert_eq!(TEST_FLUSH_COUNT.get() - before, 2);
        for (key, data) in objects {
            assert_eq!(store.get(&key).await.unwrap(), Some(data.to_vec()), "{key}");
        }
        assert!(files_in(&dir.path().join(TEMPORARY_NAR_UPLOADS)).is_empty());
    }

    #[tokio::test]
    async fn a_large_batch_that_fails_to_write_or_rename_leaves_no_temporary_files() {
        let objects: Vec<(String, Bytes)> = (0..300)
            .map(|n| {
                (
                    format!("{n:032}").chars().rev().collect(),
                    Bytes::from_static(b"nar"),
                )
            })
            .collect();
        let last_key = &objects[299].0;
        let blocked_rename = format!("nars/99/{}.nar.zst/entry", &last_key[2..]);

        for blocking_file in ["nars/99", &blocked_rename] {
            let dir = TempDir::new().unwrap();
            let store = NarStore::local(dir.path()).unwrap();
            let blocking_file = dir.path().join(blocking_file);
            std::fs::create_dir_all(blocking_file.parent().unwrap()).unwrap();
            std::fs::write(&blocking_file, b"").unwrap();

            let error = store
                .write_batch_and_sync(objects.clone())
                .await
                .unwrap_err();

            assert!(format!("{error:#}").contains("nars/99/"), "{error:#}");
            assert!(files_in(&dir.path().join(TEMPORARY_NAR_UPLOADS)).is_empty());
        }
    }

    #[tokio::test]
    async fn a_batch_file_left_by_a_crash_is_removed_by_the_temporary_upload_sweep() {
        let dir = TempDir::new().unwrap();
        let store = NarStore::local(dir.path()).unwrap();
        let uploads = dir.path().join(TEMPORARY_NAR_UPLOADS);
        std::fs::create_dir_all(&uploads).unwrap();
        let left =
            std::fs::File::create(uploads.join("b.nar.zst.0190-partial-id.partial")).unwrap();
        let old_enough =
            crate::multipart::MINIMUM_TEMPORARY_NAR_UPLOAD_OBJECT_AGE_BEFORE_GARBAGE_COLLECTION
                + std::time::Duration::from_secs(60);
        left.set_modified(std::time::SystemTime::now() - old_enough)
            .unwrap();

        assert_eq!(
            store.delete_expired_temporary_nar_uploads().await.unwrap(),
            1
        );
        assert_eq!(std::fs::read_dir(&uploads).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_batch_on_an_object_store_uses_its_normal_put() {
        let store = NarStore::over(Arc::new(object_store::memory::InMemory::new()));
        let key = format!("0a{}", "b".repeat(30));

        store
            .write_batch_and_sync(vec![(key.clone(), Bytes::from_static(b"nar"))])
            .await
            .unwrap();

        assert_eq!(store.get(&key).await.unwrap(), Some(b"nar".to_vec()));
    }

    #[test]
    fn a_local_store_reports_its_disk_and_s3_reports_none() {
        let dir = TempDir::new().unwrap();
        let disk = NarStore::local(dir.path())
            .unwrap()
            .local_disk_total_and_free_bytes()
            .unwrap()
            .expect("a local disk");
        assert!(disk.total_bytes > 0 && disk.free_bytes <= disk.total_bytes);
        assert_eq!(
            NarStore::over(Arc::new(object_store::memory::InMemory::new()))
                .local_disk_total_and_free_bytes()
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_shard_lists_only_its_own_nars_by_full_hash() {
        let dir = TempDir::new().unwrap();
        let store = NarStore::local(dir.path()).unwrap();
        let mine = format!("0a{}", "b".repeat(30));
        let other = format!("0b{}", "a".repeat(30));
        store.put(&mine, b"x".to_vec()).await.unwrap();
        store.put(&other, b"y".to_vec()).await.unwrap();

        let listed: Vec<String> = store
            .list_shard("0a")
            .await
            .unwrap()
            .into_iter()
            .map(|(hash, _)| hash)
            .collect();
        assert_eq!(listed, vec![mine]);
        assert!(store.list_shard("zz").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_local_store_passes_through_every_upload() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = NarStore::local(dir.path()).unwrap();
        for object in [
            ObjectKey::Nar("a".repeat(32)),
            ObjectKey::EvalCache("eval-cache/c/fp".into()),
        ] {
            assert_eq!(
                store
                    .upload_target(&object, 10 * 1024 * 1024 * 1024)
                    .await
                    .unwrap(),
                StorageTarget::Passthrough
            );
        }
    }

    #[tokio::test]
    async fn presigned_multipart_upload_is_created_at_temporary_upload_key_not_final_store_path_key()
     {
        use wiremock::matchers::{method, path_regex, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(query_param("uploads", ""))
            .and(path_regex(format!(
                "^/bucket/{TEMPORARY_NAR_UPLOADS}/{}-[^/]+\\.nar\\.zst$",
                "a".repeat(32)
            )))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                "<InitiateMultipartUploadResult><UploadId>up-1</UploadId></InitiateMultipartUploadResult>",
            ))
            .expect(1)
            .mount(&server)
            .await;
        let store = NarStore::s3(
            "bucket",
            "us-east-1",
            Some(&server.uri()),
            Some("key"),
            Some("secret"),
            "",
            false,
            S3Timeouts::default(),
        )
        .unwrap();

        let target = store
            .upload_target(&ObjectKey::Nar("a".repeat(32)), 17 * 1024 * 1024)
            .await
            .unwrap_or_else(|e| panic!("{e:#}"));

        let StorageTarget::Multipart { grant, .. } = target else {
            panic!("{target:?}")
        };
        assert!(
            grant.part_urls.iter().all(|url| !url
                .as_full_url_with_access_credential_query()
                .contains("/nars/")),
            "{:?}",
            grant.part_urls.first()
        );
    }

    #[tokio::test]
    async fn an_s3_store_presigns_large_nars_and_eval_cache_blobs() {
        let store = NarStore::s3(
            "bucket",
            "us-east-1",
            Some("http://127.0.0.1:1"),
            Some("key"),
            Some("secret"),
            "",
            false,
            S3Timeouts::default(),
        )
        .unwrap();
        let largest_through_server = MAX_IN_MEMORY_COMPRESSED_NAR_BYTES;
        assert_eq!(
            store
                .upload_target(&ObjectKey::Nar("a".repeat(32)), largest_through_server)
                .await
                .unwrap(),
            StorageTarget::Passthrough
        );
        let nar = store
            .upload_target(&ObjectKey::Nar("a".repeat(32)), largest_through_server + 1)
            .await
            .unwrap();
        let StorageTarget::PresignedPutToTemporaryUploadObject {
            url,
            temporary_nar_storage_key,
        } = nar
        else {
            panic!("{nar:?}")
        };
        assert!(
            temporary_nar_storage_key.starts_with(&format!("nar-uploads/{}-", "a".repeat(32))),
            "{temporary_nar_storage_key}"
        );
        assert!(
            !url.as_full_url_with_access_credential_query()
                .contains("/nars/"),
            "{url:?}"
        );
        let blob = store
            .upload_target(&ObjectKey::EvalCache("eval-cache/c/fp".into()), 1024)
            .await
            .unwrap();
        assert!(matches!(blob, StorageTarget::Put { .. }), "{blob:?}");
        assert_eq!(
            store
                .upload_target(&ObjectKey::Rest("r".into()), 1)
                .await
                .unwrap(),
            StorageTarget::Passthrough
        );
    }

    #[tokio::test]
    async fn presigned_put_storage_target_debug_output_does_not_contain_amz_credential_or_amz_signature()
     {
        let store = NarStore::s3(
            "bucket",
            "us-east-1",
            Some("http://127.0.0.1:1"),
            Some("key"),
            Some("secret"),
            "",
            false,
            S3Timeouts::default(),
        )
        .unwrap();
        for key in [
            ObjectKey::Nar("a".repeat(32)),
            ObjectKey::EvalCache("eval-cache/c/fp".into()),
        ] {
            let target = store
                .upload_target(&key, MAX_IN_MEMORY_COMPRESSED_NAR_BYTES + 1)
                .await
                .unwrap();
            let (StorageTarget::Put { url }
            | StorageTarget::PresignedPutToTemporaryUploadObject { url, .. }) = &target
            else {
                panic!("{target:?}")
            };
            assert!(
                url.as_full_url_with_access_credential_query()
                    .contains("X-Amz-Signature=")
            );
            let printed = format!("{target:?}");
            assert!(!printed.contains("X-Amz-Credential"), "{printed}");
            assert!(!printed.contains("X-Amz-Signature"), "{printed}");
        }
    }

    async fn request_nar_upload_target_for_single_presigned_put_and_return_lease_and_expiry_durations(
        nar_size: u64,
    ) -> (std::time::Duration, std::time::Duration) {
        let store = NarStore::s3(
            "bucket",
            "us-east-1",
            Some("http://127.0.0.1:1"),
            Some("key"),
            Some("secret"),
            "",
            false,
            S3Timeouts::default(),
        )
        .unwrap();
        let target = store
            .upload_target(&ObjectKey::Nar("a".repeat(32)), nar_size)
            .await
            .unwrap();
        let StorageTarget::PresignedPutToTemporaryUploadObject { url, .. } = &target else {
            panic!("{target:?}")
        };
        let expires = reqwest::Url::parse(url.as_full_url_with_access_credential_query())
            .unwrap()
            .query_pairs()
            .find(|(name, _)| name == "X-Amz-Expires")
            .and_then(|(_, seconds)| seconds.parse().ok())
            .map(std::time::Duration::from_secs)
            .unwrap_or_else(|| panic!("{url:?}"));
        (upload_lease(&target, nar_size).unwrap(), expires)
    }

    #[tokio::test]
    async fn nar_upload_at_multipart_threshold_minimum_write_throughput_fits_inside_lease_and_presigned_url_expiry()
     {
        let transfer = std::time::Duration::from_secs(
            MULTIPART_UPLOAD_THRESHOLD_BYTES / MIN_WRITE_THROUGHPUT_BYTES_PER_SEC,
        );
        let (lease, expires) =
            request_nar_upload_target_for_single_presigned_put_and_return_lease_and_expiry_durations(
                MULTIPART_UPLOAD_THRESHOLD_BYTES,
            )
            .await;
        assert!(lease >= transfer, "{lease:?} < {transfer:?}");
        assert!(expires >= transfer, "{expires:?} < {transfer:?}");
    }

    #[tokio::test]
    async fn nar_single_presigned_put_upload_lease_and_presigned_url_expire_after_presign_ttl() {
        let about_presign_ttl = PRESIGN_TTL..=PRESIGN_TTL + std::time::Duration::from_secs(60);
        let (lease, expires) =
            request_nar_upload_target_for_single_presigned_put_and_return_lease_and_expiry_durations(
                MAX_IN_MEMORY_COMPRESSED_NAR_BYTES + 1,
            )
            .await;
        assert!(about_presign_ttl.contains(&lease), "{lease:?}");
        assert!(about_presign_ttl.contains(&expires), "{expires:?}");
    }

    fn local_store() -> (TempDir, NarStore) {
        let dir = TempDir::new().expect("tempdir");
        let store = NarStore::local(dir.path()).expect("local store");
        (dir, store)
    }

    fn tiered_store(threshold: u64) -> (TempDir, NarStore) {
        let dir = TempDir::new().expect("tempdir");
        let store = NarStore::local(dir.path())
            .expect("local store")
            .with_hot_cache(HotNarCache::new(4 * 1024 * 1024, threshold));
        (dir, store)
    }

    async fn collect_source(source: NarSource) -> Vec<u8> {
        match source {
            NarSource::Hot(bytes) => bytes.to_vec(),
            NarSource::Stream { mut stream, .. } => {
                let mut out = Vec::new();
                while let Some(chunk) = stream.next().await {
                    out.extend_from_slice(&chunk.expect("chunk"));
                }

                out
            }
        }
    }

    #[tokio::test]
    async fn open_answers_a_small_object_from_ram_on_the_second_call() {
        let (_d, store) = tiered_store(64 * 1024);
        let payload = vec![7u8; 1000];
        store.put("small", payload.clone()).await.expect("put");

        let first = store
            .open("small", 0)
            .await
            .expect("open")
            .expect("present");
        assert!(matches!(first, NarSource::Hot(_)), "read through into RAM");
        assert_eq!(collect_source(first).await, payload);
        let stats = store.hot().stats();
        assert_eq!((stats.entries, stats.hits, stats.misses), (1, 0, 1));

        let second = store
            .open("small", 0)
            .await
            .expect("open")
            .expect("present");
        assert!(matches!(second, NarSource::Hot(_)));
        assert_eq!(store.hot().stats().hits, 1);
    }

    #[tokio::test]
    async fn open_streams_a_large_object_and_never_caches_it() {
        let (_d, store) = tiered_store(64 * 1024);
        let payload: Vec<u8> = (0..=u8::MAX).cycle().take(128 * 1024).collect();
        store.put("large", payload.clone()).await.expect("put");

        let source = store
            .open("large", 0)
            .await
            .expect("open")
            .expect("present");
        assert!(
            matches!(source, NarSource::Stream { size, .. } if size == Some(payload.len() as u64))
        );
        assert_eq!(collect_source(source).await, payload);
        assert_eq!(store.hot().stats().entries, 0);
    }

    #[tokio::test]
    async fn open_at_an_offset_streams_the_tail_of_a_large_object() {
        let (_d, store) = tiered_store(64 * 1024);
        let payload: Vec<u8> = (0..=u8::MAX).cycle().take(128 * 1024).collect();
        store.put("large", payload.clone()).await.expect("put");

        let source = store
            .open("large", 100)
            .await
            .expect("open")
            .expect("present");
        assert_eq!(source.size(), Some(payload.len() as u64));
        assert_eq!(collect_source(source).await, payload[100..]);
    }

    #[tokio::test]
    async fn failed_part_aborts_multipart_upload() {
        use wiremock::matchers::{method, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        for (request, status, body) in [
            (
                Mock::given(method("POST")).and(query_param("uploads", "")),
                200,
                "<InitiateMultipartUploadResult><UploadId>up-1</UploadId></InitiateMultipartUploadResult>",
            ),
            (
                Mock::given(method("PUT")).and(query_param("uploadId", "up-1")),
                403,
                "",
            ),
            (
                Mock::given(method("DELETE")).and(query_param("uploadId", "up-1")),
                204,
                "",
            ),
        ] {
            request
                .respond_with(ResponseTemplate::new(status).set_body_string(body))
                .expect(1..=2)
                .mount(&server)
                .await;
        }
        let store = s3_store(&server.uri());

        let two_parts = vec![0; UPLOAD_PART_SIZE + 1];
        let error = store
            .put_reader("streamed", &two_parts[..])
            .await
            .unwrap_err();

        assert!(format!("{error:#}").contains("upload a part"), "{error:#}");
    }

    #[tokio::test]
    async fn multipart_upload_with_swapped_part_etags_fails() {
        use wiremock::matchers::{method, query_param};
        use wiremock::{Mock, MockServer, Request, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(query_param("uploadId", "up-1"))
            .respond_with(|request: &Request| {
                let body = String::from_utf8_lossy(&request.body);
                let etags: Vec<_> = body.match_indices("part-").map(|(at, _)| &body[at..][..6]).collect();
                match etags[..] {
                    ["part-1", "part-2"] => ResponseTemplate::new(200).set_body_string(
                        "<CompleteMultipartUploadResult><ETag>\"all\"</ETag></CompleteMultipartUploadResult>",
                    ),
                    _ => ResponseTemplate::new(400)
                        .set_body_string("<Error><Code>InvalidPart</Code></Error>"),
                }
            })
            .mount(&server)
            .await;
        let store = s3_store(&server.uri());

        for (etags, accepted) in [(["part-1", "part-2"], true), (["part-2", "part-1"], false)] {
            let receipt = gradient_wire::types::CompletedMultipart {
                upload_id: "up-1".into(),
                etags: etags.map(|etag| format!("\"{etag}\"")).into(),
            };
            let completed = store
                .complete_multipart("nar-uploads/ab-1.nar.zst", &receipt)
                .await;
            assert_eq!(completed.is_ok(), accepted, "{etags:?}");
        }
    }

    #[tokio::test]
    async fn open_is_none_for_an_unknown_hash() {
        let (_d, store) = tiered_store(64 * 1024);
        assert!(store.open("nothing", 0).await.expect("open").is_none());
    }

    #[tokio::test]
    async fn open_returns_full_payload_in_order() {
        let (_d, store) = local_store();
        let mut payload = Vec::with_capacity(9 * 1024 * 1024);
        for i in 0..(9 * 1024 * 1024 / 4) {
            payload.extend_from_slice(&(i as u32).to_le_bytes());
        }
        store.put("abc123", payload.clone()).await.expect("put");

        let source = store.open("abc123", 0).await.expect("open").expect("Some");
        assert_eq!(source.size(), Some(payload.len() as u64));
        assert_eq!(collect_source(source).await, payload);
    }

    #[tokio::test]
    async fn put_reader_round_trips_multipart_payload() {
        let (_d, store) = local_store();
        let mut payload = Vec::with_capacity(20 * 1024 * 1024);
        for i in 0..(20 * 1024 * 1024 / 4) {
            payload.extend_from_slice(&(i as u32).to_le_bytes());
        }
        store
            .put_reader("streamed", &payload[..])
            .await
            .expect("put_reader");
        let got = store.get("streamed").await.expect("get").expect("present");
        assert_eq!(got, payload);
    }

    #[tokio::test]
    async fn a_copied_eval_cache_blob_reads_back_under_its_new_key() {
        let (_d, store) = local_store();
        store
            .put_eval_cache("eval-cache/a/fp", b"blob".to_vec())
            .await
            .expect("put");
        store
            .copy_eval_cache("eval-cache/a/fp", "eval-cache/b/fp")
            .await
            .expect("copy");
        assert_eq!(
            store.get_eval_cache("eval-cache/b/fp").await.expect("get"),
            Some(b"blob".to_vec())
        );
    }

    fn fingerprint(digit: char) -> CheckedEvalCacheFingerprint {
        CheckedEvalCacheFingerprint::parse(&digit.to_string().repeat(64))
            .expect("a valid fingerprint")
    }

    async fn put_segment(
        store: &NarStore,
        cache: CacheId,
        project: ProjectId,
        fingerprint: &CheckedEvalCacheFingerprint,
        len: usize,
    ) -> String {
        let key = eval_cache_segment_key(cache, project, fingerprint, uuid::Uuid::now_v7());
        store
            .put_eval_cache(&key, vec![0; len])
            .await
            .expect("put segment");
        key
    }

    async fn write_eval_cache_segment_without_project_in_key(
        store: &NarStore,
        cache: CacheId,
        fingerprint: &str,
    ) -> String {
        let key = format!(
            "eval-cache-segments/{cache}/{fingerprint}/{}",
            uuid::Uuid::now_v7()
        );
        store
            .put_eval_cache(&key, vec![0; 4])
            .await
            .expect("put segment");
        key
    }

    #[tokio::test]
    async fn segments_list_in_key_order_with_sizes() {
        let (_d, store) = local_store();
        let (cache, project, fp) = (CacheId::now_v7(), ProjectId::now_v7(), fingerprint('a'));
        let keys = [
            eval_cache_segment_key(cache, project, &fp, uuid::Uuid::now_v7()),
            eval_cache_segment_key(cache, project, &fp, uuid::Uuid::now_v7()),
            eval_cache_segment_key(cache, project, &fp, uuid::Uuid::now_v7()),
        ];
        for (index, len) in [(2, 30), (0, 10), (1, 20)] {
            store
                .put_eval_cache(&keys[index], vec![0; len])
                .await
                .expect("put segment");
        }

        assert_eq!(
            store
                .list_eval_cache_segments(cache, project, &fp)
                .await
                .expect("list"),
            vec![
                (keys[0].clone(), 10),
                (keys[1].clone(), 20),
                (keys[2].clone(), 30),
            ]
        );
    }

    #[tokio::test]
    async fn segments_of_other_fingerprints_caches_and_projects_are_not_listed() {
        let (_d, store) = local_store();
        let (cache, project, fp) = (CacheId::now_v7(), ProjectId::now_v7(), fingerprint('a'));
        let mine = put_segment(&store, cache, project, &fp, 4).await;
        put_segment(&store, cache, project, &fingerprint('b'), 4).await;
        put_segment(&store, CacheId::now_v7(), project, &fp, 4).await;
        put_segment(&store, cache, ProjectId::now_v7(), &fp, 4).await;
        write_eval_cache_segment_without_project_in_key(&store, cache, fp.as_str()).await;

        assert_eq!(
            store
                .list_eval_cache_segments(cache, project, &fp)
                .await
                .expect("list"),
            vec![(mine, 4)]
        );
    }

    #[tokio::test]
    async fn deleting_segments_removes_only_that_cache_project_and_fingerprint() {
        let (_d, store) = local_store();
        let (cache, project, fp) = (CacheId::now_v7(), ProjectId::now_v7(), fingerprint('a'));
        let deleted = [
            put_segment(&store, cache, project, &fp, 4).await,
            put_segment(&store, cache, project, &fp, 4).await,
        ];
        let kept = [
            put_segment(&store, cache, project, &fingerprint('b'), 4).await,
            put_segment(&store, cache, ProjectId::now_v7(), &fp, 4).await,
            put_segment(&store, CacheId::now_v7(), project, &fp, 4).await,
            write_eval_cache_segment_without_project_in_key(&store, cache, fp.as_str()).await,
        ];

        store
            .delete_eval_cache_segments(cache, project, &fp)
            .await
            .expect("delete");

        for key in &deleted {
            assert!(store.get_eval_cache(key).await.expect("read").is_none());
        }
        for key in &kept {
            assert!(
                store.get_eval_cache(key).await.expect("read").is_some(),
                "{key}"
            );
        }
    }

    #[tokio::test]
    async fn every_segment_is_listed_and_only_new_layout_keys_parse() {
        let (_d, store) = local_store();
        let (cache, project, fp) = (CacheId::now_v7(), ProjectId::now_v7(), fingerprint('a'));
        let new_layout = put_segment(&store, cache, project, &fp, 4).await;
        let old_layout =
            write_eval_cache_segment_without_project_in_key(&store, cache, fp.as_str()).await;

        let mut listed: Vec<String> = store
            .list_eval_cache_segment_keys_with_last_modified_unix_seconds()
            .await
            .expect("list")
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        listed.sort_unstable();
        let mut expected = vec![new_layout.clone(), old_layout.clone()];
        expected.sort_unstable();
        assert_eq!(listed, expected);

        assert_eq!(
            parse_new_layout_cache_segment_key(&new_layout),
            Some((cache, project, fp))
        );
        assert_eq!(parse_new_layout_cache_segment_key(&old_layout), None);
        assert_eq!(
            parse_new_layout_cache_segment_key(&format!("{new_layout}/extra")),
            None
        );
    }

    #[tokio::test]
    async fn exists_reflects_presence() {
        let (_d, store) = local_store();
        assert!(!store.exists("ab12cd").await.expect("head"));
        store.put("ab12cd", b"data".to_vec()).await.expect("put");
        assert!(store.exists("ab12cd").await.expect("head"));
    }

    #[tokio::test]
    async fn a_local_read_records_get_latency() {
        use gradient_util::telemetry::metric;

        let gets = || -> i64 {
            STATS
                .snapshot()
                .iter()
                .filter(|(k, _)| k.metric == metric::STORAGE_OP_MS && k.label == "get")
                .map(|(_, a)| a.count)
                .sum()
        };

        let (_d, store) = local_store();
        store.put("ab12cd", b"data".to_vec()).await.expect("put");
        let before = gets();
        let _found = store.open("ab12cd", 0).await.expect("read").expect("found");

        assert!(gets() > before);
    }

    #[tokio::test]
    async fn open_reports_object_len() {
        let (_d, store) = local_store();
        store.put("ab12cd", vec![7u8; 1234]).await.expect("put");
        let source = store.open("ab12cd", 0).await.expect("open").expect("found");
        assert_eq!(source.size(), Some(1234));
    }

    #[tokio::test]
    async fn open_uncompressed_returns_none_for_missing() {
        let (_d, store) = local_store();
        let r = store.open_uncompressed("does-not-exist").await.expect("Ok");
        assert!(r.is_none());
    }

    #[tokio::test]
    async fn reading_missing_temporary_upload_returns_missing_error() {
        let (_d, store) = local_store();
        for nar in [
            CompressedNar::of(b"never uploaded".to_vec()),
            CompressedNar::with_compressed_size_above_one_part(),
        ] {
            let err = store
                .commit_client_upload_to_final_storage_key(
                    "ab12cd",
                    "nar-uploads/absent.nar.zst",
                    &nar.claimed(),
                )
                .await
                .unwrap_err();
            assert!(matches!(err, VerifyError::Missing), "{err:?}");
        }
    }

    struct CompressedNar {
        nar: Vec<u8>,
        compressed: Vec<u8>,
        file_hash: String,
        nar_hash: String,
    }

    impl CompressedNar {
        fn of(nar: Vec<u8>) -> Self {
            let compressed = zstd::encode_all(&nar[..], 1).unwrap();
            Self {
                file_hash: crate::digest::file_hash_sri(&compressed),
                nar_hash: crate::digest::file_hash_sri(&nar),
                nar,
                compressed,
            }
        }

        fn with_compressed_size_above_one_part() -> Self {
            let blocks = (0_u32..(20 * 1024 * 1024 / 32)).flat_map(|block| {
                harmonia_utils_hash::Sha256::digest(block.to_le_bytes())
                    .digest_bytes()
                    .to_vec()
            });
            let nar = Self::of(blocks.collect());
            assert!(nar.compressed.len() > 2 * UPLOAD_PART_SIZE);
            nar
        }

        fn claimed(&self) -> ClientClaimedNarUploadHashesAndSizes<'_> {
            ClientClaimedNarUploadHashesAndSizes {
                file_hash: &self.file_hash,
                file_size: self.compressed.len() as u64,
                nar_hash: &self.nar_hash,
                nar_size: self.nar.len() as u64,
                claimed_store_path_references: &[],
                uploaded_nar_with_stated_content_address_to_check: None,
            }
        }
    }

    #[tokio::test]
    async fn a_verified_nar_of_any_size_is_stored_under_its_final_key() {
        let (_d, store) = local_store();
        for nar in [
            CompressedNar::of(b"small".to_vec()),
            CompressedNar::with_compressed_size_above_one_part(),
        ] {
            for _ in 0..2 {
                let verified = store
                    .store_verified_zstd_nar("ab12cd", &nar.compressed[..], &nar.claimed())
                    .await
                    .unwrap();

                let key = verified
                    .object_storage_key_for_store_path_hash_and_compressed_file_sha256("ab12cd");
                assert!(store.get(&key).await.unwrap().unwrap() == nar.compressed);
            }
        }
    }

    #[tokio::test]
    async fn a_nar_that_differs_from_its_claims_is_not_stored() {
        for nar in [
            CompressedNar::of(b"small".to_vec()),
            CompressedNar::with_compressed_size_above_one_part(),
        ] {
            let (_d, store) = local_store();
            let mut longer = nar.compressed.clone();
            longer.push(0);
            let shorter = &nar.compressed[..nar.compressed.len() - 1];
            let wrong_nar_hash = ClientClaimedNarUploadHashesAndSizes {
                nar_hash: &nar.file_hash,
                ..nar.claimed()
            };
            for (upload, claimed) in [
                (&longer[..], nar.claimed()),
                (shorter, nar.claimed()),
                (&nar.compressed[..], wrong_nar_hash),
            ] {
                let error = store
                    .store_verified_zstd_nar("ab12cd", upload, &claimed)
                    .await
                    .unwrap_err();
                assert!(error.is_caused_by_uploader(), "{error:?}");
            }
            assert_eq!(store.list_shard("ab").await.unwrap(), Vec::new());
        }
    }

    #[tokio::test]
    async fn a_failed_read_of_an_upload_is_not_the_fault_of_the_uploader() {
        let (_d, store) = local_store();
        for nar in [
            CompressedNar::of(b"small".to_vec()),
            CompressedNar::with_compressed_size_above_one_part(),
        ] {
            let half = Bytes::copy_from_slice(&nar.compressed[..nar.compressed.len() / 2]);
            let interrupted = futures::stream::iter([
                Ok(half),
                Err(std::io::Error::other("the storage connection ended")),
            ]);

            let error = store
                .store_verified_zstd_nar(
                    "ab12cd",
                    tokio_util::io::StreamReader::new(interrupted),
                    &nar.claimed(),
                )
                .await
                .unwrap_err();

            assert!(!error.is_caused_by_uploader(), "{error:?}");
            assert_eq!(store.list_shard("ab").await.unwrap(), Vec::new());
        }
    }

    #[tokio::test]
    async fn a_completed_multipart_upload_of_a_client_is_verified_and_moved() {
        let (_d, store) = local_store();
        let nar = CompressedNar::of(b"multipart".to_vec());
        let upload = Path::from("nar-uploads/ab12cd-1.nar.zst");
        store
            .put_object(upload.clone(), nar.compressed.clone())
            .await
            .unwrap();

        let verified = store
            .verify_temp_nar_and_move_to_final_storage_key(
                "ab12cd",
                &ServerWrittenTemporaryNarKey(upload.clone()),
                &nar.claimed(),
            )
            .await
            .unwrap();

        let key =
            verified.object_storage_key_for_store_path_hash_and_compressed_file_sha256("ab12cd");
        assert_eq!(store.get(&key).await.unwrap().unwrap(), nar.compressed);
        assert!(store.get_object(&upload).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_cut_off_longer_or_swapped_client_upload_is_refused_and_removed() {
        let (dir, store) = local_store();
        let upload = Path::from("nar-uploads/ab12cd-1.nar.zst");
        for nar in [
            CompressedNar::of(b"small".to_vec()),
            CompressedNar::with_compressed_size_above_one_part(),
        ] {
            let cut_off = nar.compressed[..nar.compressed.len() - 1].to_vec();
            let longer = [&nar.compressed[..], b"0"].concat();
            let mut same_size = nar.nar.clone();
            same_size[0] ^= 1;
            let swapped = CompressedNar::of(same_size).compressed;
            for damaged in [cut_off, longer, swapped] {
                for multipart in [false, true] {
                    store
                        .put_object(upload.clone(), damaged.clone())
                        .await
                        .unwrap();
                    let claimed = nar.claimed();
                    let stored = if multipart {
                        let completed = ServerWrittenTemporaryNarKey(upload.clone());
                        store
                            .verify_temp_nar_and_move_to_final_storage_key(
                                "ab12cd", &completed, &claimed,
                            )
                            .await
                    } else {
                        store
                            .commit_client_upload_to_final_storage_key(
                                "ab12cd",
                                upload.as_ref(),
                                &claimed,
                            )
                            .await
                    };

                    assert!(stored.unwrap_err().is_caused_by_uploader());
                    assert_eq!(store.list_shard("ab").await.unwrap(), Vec::new());
                    let left: Vec<_> = std::fs::read_dir(dir.path().join("nar-uploads"))
                        .unwrap()
                        .collect();
                    assert!(left.is_empty(), "{left:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_worker_nar_of_any_size_moves_from_the_presigned_link_to_its_final_key() {
        for nar in [
            CompressedNar::of(b"small".to_vec()),
            CompressedNar::with_compressed_size_above_one_part(),
        ] {
            let (dir, store) = local_store();
            let upload = Path::from("nar-uploads/ab12cd-1.nar.zst");
            store
                .put_object(upload.clone(), nar.compressed.clone())
                .await
                .unwrap();

            let verified = store
                .commit_client_upload_to_final_storage_key(
                    "ab12cd",
                    upload.as_ref(),
                    &nar.claimed(),
                )
                .await
                .unwrap();

            let key = verified
                .object_storage_key_for_store_path_hash_and_compressed_file_sha256("ab12cd");
            assert!(store.get(&key).await.unwrap().unwrap() == nar.compressed);
            let left: Vec<_> = std::fs::read_dir(dir.path().join("nar-uploads"))
                .unwrap()
                .collect();
            assert!(left.is_empty(), "{left:?}");
        }
    }

    async fn s3_server_with_worker_upload(
        nar: &CompressedNar,
        put: wiremock::ResponseTemplate,
    ) -> wiremock::MockServer {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let deleted = "<DeleteResult><Deleted><Key>nar</Key></Deleted></DeleteResult>";
        for (verb, response) in [
            ("PUT", put),
            ("POST", ResponseTemplate::new(200).set_body_string(deleted)),
            (
                "GET",
                ResponseTemplate::new(200)
                    .insert_header("ETag", "\"1\"")
                    .insert_header("Last-Modified", "Thu, 01 Jan 2026 00:00:00 GMT")
                    .set_body_bytes(nar.compressed.clone()),
            ),
        ] {
            Mock::given(method(verb))
                .respond_with(response)
                .mount(&server)
                .await;
        }
        server
    }

    #[tokio::test]
    async fn a_small_worker_nar_that_s3_refuses_to_store_is_not_committed() {
        let nar = CompressedNar::of(vec![0; 9 << 20]);
        assert!(nar.compressed.len() as u64 <= MAX_IN_MEMORY_COMPRESSED_NAR_BYTES);
        let server = s3_server_with_worker_upload(&nar, wiremock::ResponseTemplate::new(403)).await;

        let stored = s3_store(&server.uri())
            .commit_client_upload_to_final_storage_key(
                "ab12cd",
                "nar-uploads/ab12cd-1.nar.zst",
                &nar.claimed(),
            )
            .await;

        let error = stored.expect_err("the final write failed");
        assert!(!error.is_caused_by_uploader(), "{error}");
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.iter().any(|request| request.method == "PUT"
                && request.url.path().starts_with("/bucket/nars/ab/"))
        );
    }

    #[tokio::test]
    async fn a_large_worker_nar_reaches_its_final_key_without_an_upload_by_the_server() {
        let nar = CompressedNar::with_compressed_size_above_one_part();
        let copied = "<CopyObjectResult><ETag>\"1\"</ETag></CopyObjectResult>";
        let copied = wiremock::ResponseTemplate::new(200).set_body_string(copied);
        let server = s3_server_with_worker_upload(&nar, copied).await;

        s3_store(&server.uri())
            .commit_client_upload_to_final_storage_key(
                "ab12cd",
                "nar-uploads/ab12cd-1.nar.zst",
                &nar.claimed(),
            )
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let uploads = requests.iter().filter(|request| request.method == "PUT");
        assert_eq!(
            uploads.map(|copy| copy.body.len()).collect::<Vec<_>>(),
            [0, 0]
        );
        assert_eq!(requests.len(), 5);
    }

    #[tokio::test]
    async fn a_small_worker_nar_is_removed_from_its_temporary_key_during_the_write() {
        let nar = CompressedNar::of(b"small".to_vec());
        let slow =
            wiremock::ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(60));
        let server = s3_server_with_worker_upload(&nar, slow).await;
        let store = s3_store(&server.uri());
        let claimed = nar.claimed();
        let commit = store.commit_client_upload_to_final_storage_key(
            "ab12cd",
            "nar-uploads/ab12cd-1.nar.zst",
            &claimed,
        );
        let put_and_delete_arrived = async {
            loop {
                let requests = server.received_requests().await.unwrap();
                if ["PUT", "POST"]
                    .iter()
                    .all(|verb| requests.iter().any(|request| request.method == *verb))
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };

        tokio::select! {
            stored = commit => panic!("the commit ended before the write: {:?}", stored.err()),
            () = put_and_delete_arrived => {}
            () = tokio::time::sleep(std::time::Duration::from_secs(10)) => {
                panic!("no delete request during the write")
            }
        }
    }

    #[tokio::test]
    async fn a_small_nar_needs_one_request_to_s3() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"1\""))
            .mount(&server)
            .await;
        let store = s3_store(&server.uri());
        let nar = CompressedNar::of(b"small".to_vec());

        store
            .store_verified_zstd_nar("ab12cd", &nar.compressed[..], &nar.claimed())
            .await
            .unwrap();

        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    fn s3_store(endpoint: &str) -> NarStore {
        NarStore::s3(
            "bucket",
            "us-east-1",
            Some(endpoint),
            Some("key"),
            Some("secret"),
            "",
            false,
            S3Timeouts::default(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn temporary_upload_is_read_back_verified_moved_to_store_key_and_removed() {
        let (_d, store) = local_store();
        let nar = b"read back me".to_vec();
        let compressed = zstd::encode_all(&nar[..], 3).unwrap();
        let file_hash = crate::digest::file_hash_sri(&compressed);
        let nar_hash = crate::digest::file_hash_sri(&nar);
        let (temporary, _) = store
            .stream_reader_to_temporary_upload("ab12cd", &compressed[..])
            .await
            .unwrap();
        let verified = store
            .read_uploaded_nar_at_temporary_key_and_check_client_hash_and_sizes(
                &temporary,
                &ClientClaimedNarUploadHashesAndSizes {
                    file_hash: &file_hash,
                    file_size: compressed.len() as u64,
                    nar_hash: &nar_hash,
                    nar_size: nar.len() as u64,
                    claimed_store_path_references: &[],
                    uploaded_nar_with_stated_content_address_to_check: None,
                },
            )
            .await
            .unwrap();
        store
            .move_verified_upload_to_final_storage_key("ab12cd", &temporary, &verified)
            .await
            .unwrap();

        let key =
            verified.object_storage_key_for_store_path_hash_and_compressed_file_sha256("ab12cd");
        assert!(key.starts_with("ab12cd-") && !key.contains(':'), "{key}");
        assert_eq!(store.get(&key).await.unwrap().unwrap(), compressed);
        assert!(store.get("ab12cd").await.unwrap().is_none());
        assert!(store.get_object(&temporary.0).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn get_stream_from_returns_suffix() {
        let (_d, store) = local_store();
        let payload: Vec<u8> = (0u32..1024).flat_map(|i| i.to_le_bytes()).collect();
        store.put("def456", payload.clone()).await.expect("put");

        let (size, mut stream) = store
            .get_stream_from("def456", 100)
            .await
            .expect("get_stream_from")
            .expect("Some");
        assert_eq!(
            usize::try_from(size).expect("size fits"),
            payload.len(),
            "size is the FULL object size"
        );

        let mut assembled = Vec::new();
        while let Some(chunk) = stream.next().await {
            assembled.extend_from_slice(&chunk.expect("chunk"));
        }
        assert_eq!(assembled, payload[100..]);
    }

    #[tokio::test]
    async fn get_stream_from_zero_equals_full() {
        let (_d, store) = local_store();
        store.put("ghi789", b"abcdef".to_vec()).await.unwrap();
        let (_size, mut stream) = store.get_stream_from("ghi789", 0).await.unwrap().unwrap();
        let mut buf = Vec::new();
        while let Some(c) = stream.next().await {
            buf.extend_from_slice(&c.unwrap());
        }
        assert_eq!(buf, b"abcdef");
    }

    #[tokio::test]
    async fn channel_tarball_is_uploaded_streamed_and_deleted_by_key() {
        let (dir, store) = local_store();
        let key = channel_tarball_key(uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        let staged = dir.path().join("tarball.partial");
        tokio::fs::write(&staged, b"tarball").await.unwrap();

        store.upload_tarball(&key, &staged).await.unwrap();
        let (size, mut stream) = store
            .open_channel_tarball_stream(&key)
            .await
            .unwrap()
            .unwrap();
        let mut read = Vec::new();
        while let Some(chunk) = stream.next().await {
            read.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!((size, read.as_slice()), (7, b"tarball".as_slice()));
        let listed = store.list_channel_tarballs().await.unwrap();
        assert_eq!(
            listed.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            [key.as_str()]
        );

        store.delete_channel_tarball(&key).await.unwrap();
        assert!(store.list_channel_tarballs().await.unwrap().is_empty());
        store.delete_channel_tarball(&key).await.unwrap();
        assert!(
            store
                .open_channel_tarball_stream(&key)
                .await
                .unwrap()
                .is_none()
        );
    }

    async fn adopt_output(dir: &TempDir, store: &NarStore, job: uuid::Uuid, path: &str) {
        let staged = dir.path().join("staged.partial");
        tokio::fs::write(&staged, b"abcdef").await.unwrap();
        store.adopt_exec_output(job, path, &staged).await.unwrap();
    }

    #[tokio::test]
    async fn an_adopted_output_reads_back_from_an_offset() {
        let (dir, store) = local_store();
        let job = uuid::Uuid::now_v7();
        adopt_output(&dir, &store, job, "model/weights.bin").await;
        let (size, stream) = store
            .open_exec_output(job, "model/weights.bin", 2)
            .await
            .unwrap()
            .expect("the output exists");
        assert_eq!(size, 6);
        assert_eq!(&collect(stream, size - 2).await.unwrap()[..], b"cdef");
        assert!(
            store
                .open_exec_output(job, "missing", 0)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn deleting_a_jobs_outputs_leaves_other_jobs() {
        let (dir, store) = local_store();
        let (gone, kept) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        adopt_output(&dir, &store, gone, "a.txt").await;
        adopt_output(&dir, &store, gone, "nested/b.txt").await;
        adopt_output(&dir, &store, kept, "a.txt").await;
        store.delete_exec_outputs(gone).await.unwrap();
        assert_eq!(store.list_exec_output_jobs().await.unwrap(), vec![kept]);
        assert!(
            store
                .get_exec_output(gone, "a.txt", 64)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_output_above_the_read_cap_is_an_error() {
        let (dir, store) = local_store();
        let job = uuid::Uuid::now_v7();
        adopt_output(&dir, &store, job, "gradient/continue.json").await;
        assert!(
            store
                .get_exec_output(job, "gradient/continue.json", 5)
                .await
                .is_err()
        );
        assert_eq!(
            store
                .get_exec_output(job, "gradient/continue.json", 6)
                .await
                .unwrap()
                .unwrap(),
            b"abcdef"
        );
    }

    #[tokio::test]
    async fn adopt_file_renames_into_a_local_store() {
        let (dir, store) = local_store();
        let staged = dir.path().join("staged.partial");
        tokio::fs::write(&staged, b"zstd bytes").await.unwrap();
        store.adopt_file(&"a".repeat(32), &staged).await.unwrap();
        assert!(!staged.exists());
        assert_eq!(
            store.get(&"a".repeat(32)).await.unwrap().unwrap(),
            b"zstd bytes"
        );
    }

    #[tokio::test]
    async fn local_stream_from_reads_in_bulk_chunks_and_honours_offset() {
        let (_d, store) = local_store();
        let payload: Vec<u8> = (0..=u8::MAX)
            .cycle()
            .take(BULK_CHUNK_SIZE * 2 + 17)
            .collect();
        store.put(&"b".repeat(32), payload.clone()).await.unwrap();
        let (size, stream) = store
            .get_stream_from(&"b".repeat(32), 5)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(usize::try_from(size).expect("size fits"), payload.len());
        let chunks: Vec<Bytes> = stream.try_collect().await.unwrap();
        assert!(chunks.iter().all(|c| c.len() <= BULK_CHUNK_SIZE));
        assert_eq!(
            chunks[0].len(),
            BULK_CHUNK_SIZE,
            "reads are chunk-sized, not 8 KiB"
        );
        assert_eq!(chunks.concat(), &payload[5..]);
    }

    #[tokio::test]
    async fn get_stream_from_past_end_is_empty() {
        let (_d, store) = local_store();
        store.put("jkl012", b"abc".to_vec()).await.unwrap();
        let (size, mut stream) = store.get_stream_from("jkl012", 99).await.unwrap().unwrap();
        assert_eq!(size, 3);
        assert!(stream.next().await.is_none());
    }

    #[test]
    fn single_write_budget_scales_with_the_payload() {
        assert_eq!(single_write_budget(0), WRITE_STALL_TIMEOUT);
        assert_eq!(single_write_budget(2 * 1024), WRITE_STALL_TIMEOUT);
        let big = single_write_budget(256 * 1024 * 1024);
        assert!(big > WRITE_STALL_TIMEOUT * 8, "big blob budget: {big:?}");
        assert!(single_write_budget(16 * 1024 * 1024) > single_write_budget(1024));
    }

    #[tokio::test]
    async fn bounded_reports_the_operation_that_ran_out_of_time() {
        let err = bounded(
            std::future::pending::<std::result::Result<(), std::io::Error>>(),
            std::time::Duration::from_millis(1),
            "wedged write",
        )
        .await
        .expect_err("a future that never resolves must not hang the caller");
        assert!(
            format!("{err:#}").contains("wedged write"),
            "error must name the operation: {err:#}"
        );
    }

    mod host {
        use super::*;
        use crate::nix_store::{
            add_single_file_nar_to_host_store_with_gc_root, make_single_file_nar_with_metadata,
            start_mock_nix_daemon_store, store_path_from_hash_char,
        };

        fn store_path_storage_key(path: &harmonia_store_path::StorePath) -> String {
            format!("/nix/store/{path}")
        }

        async fn read_uncompressed_nar(store: &NarStore, key: &str) -> Option<Vec<u8>> {
            let mut reader = store.open_uncompressed(key).await.expect("open")?;
            let mut out = Vec::new();
            reader.read_to_end(&mut out).await.expect("read");
            Some(out)
        }

        #[tokio::test]
        async fn host_open_serves_zstd_file_unchanged() {
            let tmp = TempDir::new().unwrap();
            let (store, _server) = start_mock_nix_daemon_store(&tmp).await;
            let key = format!("11{}", "a".repeat(30));
            let payload: Vec<u8> = (0..=u8::MAX).cycle().take(4096).collect();
            store.put(&key, payload.clone()).await.unwrap();

            let source = store.open(&key, 0).await.unwrap().expect("present");

            assert_eq!(source.size(), Some(payload.len() as u64));
            assert_eq!(collect_source(source).await, payload);
        }

        #[tokio::test]
        async fn host_open_streams_store_path_without_size() {
            let tmp = TempDir::new().unwrap();
            let (store, _server) = start_mock_nix_daemon_store(&tmp).await;
            let (metadata, nar) = add_single_file_nar_to_host_store_with_gc_root(&store, '1').await;

            let source = store
                .open(&store_path_storage_key(&metadata.path), 0)
                .await
                .unwrap()
                .expect("present");

            assert_eq!(source.size(), None);
            let compressed = collect_source(source).await;
            assert_eq!(zstd::decode_all(compressed.as_slice()).unwrap(), nar);
            let missing = store_path_from_hash_char('2', "missing");
            assert!(
                store
                    .open(&store_path_storage_key(&missing), 0)
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        #[tokio::test]
        async fn host_exists_requires_symlink_and_valid_path() {
            let tmp = TempDir::new().unwrap();
            let (store, _server) = start_mock_nix_daemon_store(&tmp).await;
            let host = store.host_store().expect("host store");
            let (metadata, nar) =
                make_single_file_nar_with_metadata(store_path_from_hash_char('1', "a"), vec![]);
            let key = store_path_storage_key(&metadata.path);

            host.roots.add(&metadata.path).unwrap();
            assert!(!store.exists(&key).await.unwrap());

            let mut connection = host.daemon.connection().await.unwrap();
            connection.add_nar(&metadata, &nar[..]).await.unwrap();
            drop(connection);
            assert!(store.exists(&key).await.unwrap());

            host.roots.remove(&metadata.path).unwrap();
            assert!(!store.exists(&key).await.unwrap());
        }

        #[tokio::test]
        async fn host_delete_store_key_removes_only_symlink() {
            let tmp = TempDir::new().unwrap();
            let (store, _server) = start_mock_nix_daemon_store(&tmp).await;
            let host = store.host_store().expect("host store");
            let (metadata, _) = add_single_file_nar_to_host_store_with_gc_root(&store, '1').await;
            let file_key = format!("11{}", "b".repeat(30));
            store.put(&file_key, b"zstd".to_vec()).await.unwrap();

            store
                .delete(&store_path_storage_key(&metadata.path))
                .await
                .unwrap();

            assert!(!host.roots.contains(&metadata.path));
            assert!(
                host.daemon
                    .valid_paths(std::slice::from_ref(&metadata.path))
                    .await
                    .unwrap()
                    .contains(&metadata.path)
            );
            assert!(host.store_dir.join(metadata.path.to_string()).exists());
            assert!(store.exists(&file_key).await.unwrap());

            store.delete(&file_key).await.unwrap();
            assert!(!store.exists(&file_key).await.unwrap());
        }

        #[tokio::test]
        async fn host_upload_target_is_passthrough() {
            let tmp = TempDir::new().unwrap();
            let (store, _server) = start_mock_nix_daemon_store(&tmp).await;

            assert_eq!(store.kind(), NarStoreKind::NixStore);
            assert!(!store.presigner_available());
            for object in [
                ObjectKey::Nar("a".repeat(32)),
                ObjectKey::EvalCache("eval-cache/c/fp".into()),
            ] {
                assert_eq!(
                    store
                        .upload_target(&object, 10 * 1024 * 1024 * 1024)
                        .await
                        .unwrap(),
                    StorageTarget::Passthrough
                );
            }
            assert!(store.local_disk_total_and_free_bytes().unwrap().is_some());
        }

        #[tokio::test]
        async fn host_list_shard_merges_zstd_files_and_root_symlinks() {
            let tmp = TempDir::new().unwrap();
            let (store, _server) = start_mock_nix_daemon_store(&tmp).await;
            let (metadata, _) = add_single_file_nar_to_host_store_with_gc_root(&store, '1').await;
            let file_key = format!("11{}", "b".repeat(30));
            store.put(&file_key, b"zstd".to_vec()).await.unwrap();

            let mut listed: Vec<String> = store
                .list_shard("11")
                .await
                .unwrap()
                .into_iter()
                .map(|(key, _)| key)
                .collect();
            listed.sort();

            assert_eq!(
                listed,
                vec![store_path_storage_key(&metadata.path), file_key]
            );
            assert!(store.list_shard("22").await.unwrap().is_empty());
        }

        #[tokio::test]
        async fn open_uncompressed_matches_for_both_locations() {
            let tmp = TempDir::new().unwrap();
            let (store, _server) = start_mock_nix_daemon_store(&tmp).await;
            let (metadata, nar) = add_single_file_nar_to_host_store_with_gc_root(&store, '1').await;
            let file_key = format!("11{}", "c".repeat(30));
            store
                .put(&file_key, zstd::encode_all(&nar[..], 3).unwrap())
                .await
                .unwrap();
            let (_object_dir, object_store) = local_store();
            object_store
                .put(&file_key, zstd::encode_all(&nar[..], 3).unwrap())
                .await
                .unwrap();

            for (store, key) in [
                (&store, store_path_storage_key(&metadata.path)),
                (&store, file_key.clone()),
                (&object_store, file_key.clone()),
            ] {
                assert_eq!(
                    read_uncompressed_nar(store, &key).await.as_deref(),
                    Some(&nar[..])
                );
            }
            let missing = store_path_storage_key(&store_path_from_hash_char('2', "missing"));
            assert!(read_uncompressed_nar(&store, &missing).await.is_none());
            assert!(
                read_uncompressed_nar(&object_store, "nothing")
                    .await
                    .is_none()
            );
        }

        #[test]
        fn object_location_parses_store_keys_only() {
            let path = store_path_from_hash_char('1', "a");
            assert!(matches!(
                NarObjectLocation::parse(&store_path_storage_key(&path)),
                NarObjectLocation::StorePath(parsed) if parsed == path
            ));
            let file_key = format!("11{}", "a".repeat(30));
            assert!(matches!(
                NarObjectLocation::parse(&file_key),
                NarObjectLocation::ZstdFile(key) if key == file_key
            ));
        }
    }

    #[test]
    fn retry_budget_outlasts_every_attempt_it_should_cover() {
        let t = S3Timeouts::default();
        let attempts = u32::try_from(t.max_retries + 1).expect("retry count fits");
        assert!(
            t.retry_timeout > t.no_progress_timeout * attempts,
            "retry_timeout {:?} must exceed {attempts} attempts of {:?}",
            t.retry_timeout,
            t.no_progress_timeout,
        );
        assert!(t.retry_timeout < std::time::Duration::from_secs(300));
    }
}
