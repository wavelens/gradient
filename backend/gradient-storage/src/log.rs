/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use futures::future::BoxFuture;
use gradient_types::ids::BuildAttemptId;
use object_store::{ObjectStore, ObjectStoreExt as _, PutPayload, path::Path as ObjectPath};
use std::collections::BTreeSet;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

#[derive(Debug, PartialEq, Eq)]
pub struct LogRead {
    pub bytes: Vec<u8>,
    pub total_bytes: u64,
}

pub trait LogStorage: Send + Sync + std::fmt::Debug {
    fn append<'a>(&'a self, attempt_id: BuildAttemptId, text: &'a str)
    -> BoxFuture<'a, Result<()>>;

    fn read<'a>(&'a self, attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<String>>;

    fn read_inline<'a>(&'a self, attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<String>> {
        self.read(attempt_id)
    }

    fn read_inline_from<'a>(
        &'a self,
        attempt_id: BuildAttemptId,
        offset: u64,
    ) -> BoxFuture<'a, Result<Option<Vec<u8>>>> {
        Box::pin(async move {
            let read = self.read_local_file(attempt_id, offset, u64::MAX).await?;
            Ok(read.map(|read| read.bytes))
        })
    }

    fn read_local_file<'a>(
        &'a self,
        attempt_id: BuildAttemptId,
        offset: u64,
        max_bytes: u64,
    ) -> BoxFuture<'a, Result<Option<LogRead>>> {
        Box::pin(async move {
            let inline = self.read_inline(attempt_id).await?.into_bytes();
            if inline.is_empty() {
                return Ok(None);
            }

            let start = usize::try_from(offset).unwrap_or(usize::MAX);
            let count = usize::try_from(max_bytes).unwrap_or(usize::MAX);
            Ok(Some(LogRead {
                bytes: inline.iter().skip(start).take(count).copied().collect(),
                total_bytes: inline.len() as u64,
            }))
        })
    }

    fn delete<'a>(&'a self, attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<()>>;

    fn list_shard<'a>(&'a self, shard: &'a str) -> BoxFuture<'a, Result<Vec<BuildAttemptId>>>;

    fn write_chunk<'a>(
        &'a self,
        attempt_id: BuildAttemptId,
        index: u32,
        bytes: &'a [u8],
    ) -> BoxFuture<'a, Result<()>>;

    fn read_chunk<'a>(
        &'a self,
        attempt_id: BuildAttemptId,
        index: u32,
    ) -> BoxFuture<'a, Result<Vec<u8>>>;

    fn delete_chunks<'a>(&'a self, attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<()>>;

    fn delete_inline_log<'a>(&'a self, _attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn list_local_attempt_ids(&self) -> BoxFuture<'_, Result<Vec<BuildAttemptId>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn reassemble_chunks<'a>(
        &'a self,
        attempt_id: BuildAttemptId,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let mut out = String::new();
            for batch_start in (0u32..).step_by(MAX_CONCURRENT_CHUNK_READS) {
                let batch = futures::future::join_all(
                    (batch_start..)
                        .take(MAX_CONCURRENT_CHUNK_READS)
                        .map(|index| self.read_chunk(attempt_id, index)),
                )
                .await;
                for raw in batch {
                    match raw {
                        Ok(raw) => out.push_str(&String::from_utf8_lossy(
                            &zstd::stream::decode_all(&raw[..])?,
                        )),
                        Err(e) if is_not_found(&e) => return Ok(out),
                        Err(e) => return Err(e),
                    }
                }
            }
            Ok(out)
        })
    }
}

pub const MAX_CONCURRENT_CHUNK_READS: usize = 16;

pub async fn read_stored_log_with_local_tail(
    storage: &dyn LogStorage,
    attempt_id: BuildAttemptId,
) -> Result<String> {
    let stored = storage.reassemble_chunks(attempt_id).await?;
    let local = storage.read_inline(attempt_id).await?;
    Ok(if local.starts_with(&stored) {
        local
    } else {
        stored
    })
}

pub fn log_shards() -> Vec<String> {
    (0..=u8::MAX).map(|b| format!("{b:02x}")).collect()
}

pub fn log_shard(attempt_id: BuildAttemptId) -> String {
    layout::shard(attempt_id)
}

pub fn is_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            || matches!(
                cause.downcast_ref::<object_store::Error>(),
                Some(object_store::Error::NotFound { .. })
            )
    })
}

mod layout {
    use gradient_types::ids::BuildAttemptId;

    pub fn shard(attempt_id: BuildAttemptId) -> String {
        format!("{:02x}", attempt_id.into_inner().as_bytes()[15])
    }

    pub fn inline_key(attempt_id: BuildAttemptId) -> String {
        format!("{}/{attempt_id}.log", shard(attempt_id))
    }

    pub fn chunk_dir_key(attempt_id: BuildAttemptId) -> String {
        format!("{}/{attempt_id}", shard(attempt_id))
    }

    pub fn chunk_key(attempt_id: BuildAttemptId, index: u32) -> String {
        format!("{}/chunk_{index:08}.zst", chunk_dir_key(attempt_id))
    }

    pub fn attempt_of(entry: &str) -> Option<BuildAttemptId> {
        let stem = entry.strip_suffix(".log").unwrap_or(entry);
        stem.parse::<uuid::Uuid>().ok().map(BuildAttemptId::new)
    }
}

#[derive(Debug)]
pub struct FileLogStorage {
    logs_dir: PathBuf,
}

impl FileLogStorage {
    pub async fn new(base_path: &Path) -> Result<Self> {
        let logs_dir = base_path.join("logs");
        fs::create_dir_all(&logs_dir).await?;
        Ok(Self { logs_dir })
    }

    pub fn log_path(&self, attempt_id: BuildAttemptId) -> PathBuf {
        self.logs_dir.join(layout::inline_key(attempt_id))
    }

    fn chunk_dir(&self, attempt_id: BuildAttemptId) -> PathBuf {
        self.logs_dir.join(layout::chunk_dir_key(attempt_id))
    }

    fn chunk_path(&self, attempt_id: BuildAttemptId, index: u32) -> PathBuf {
        self.logs_dir.join(layout::chunk_key(attempt_id, index))
    }
}

async fn remove_file_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

impl LogStorage for FileLogStorage {
    fn append<'a>(
        &'a self,
        attempt_id: BuildAttemptId,
        text: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let path = self.log_path(attempt_id);
            fs::create_dir_all(self.logs_dir.join(layout::shard(attempt_id))).await?;
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .await?;
            file.write_all(text.as_bytes()).await?;
            // Tokio is submitting buffered writes to a blocking task. An unflushed write is
            // detached on drop, and a read-after-write would observe an empty file.
            file.flush().await?;
            Ok(())
        })
    }

    fn read<'a>(&'a self, attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<String>> {
        Box::pin(read_stored_log_with_local_tail(self, attempt_id))
    }

    fn list_local_attempt_ids(&self) -> BoxFuture<'_, Result<Vec<BuildAttemptId>>> {
        Box::pin(async move {
            let mut out = Vec::new();
            for shard in log_shards() {
                let mut entries = match fs::read_dir(self.logs_dir.join(shard)).await {
                    Ok(entries) => entries,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                };
                while let Some(entry) = entries.next_entry().await? {
                    let name = entry.file_name();
                    if let Some(id) = name
                        .to_str()
                        .and_then(|name| name.strip_suffix(".log"))
                        .and_then(layout::attempt_of)
                    {
                        out.push(id);
                    }
                }
            }
            Ok(out)
        })
    }

    fn read_inline<'a>(&'a self, attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            match fs::read_to_string(self.log_path(attempt_id)).await {
                Ok(content) => Ok(content),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
                Err(e) => Err(e.into()),
            }
        })
    }

    fn read_local_file<'a>(
        &'a self,
        attempt_id: BuildAttemptId,
        offset: u64,
        max_bytes: u64,
    ) -> BoxFuture<'a, Result<Option<LogRead>>> {
        Box::pin(async move {
            let mut file = match fs::File::open(self.log_path(attempt_id)).await {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.into()),
            };

            let size = file.metadata().await?.len();
            if size == 0 {
                return Ok(None);
            }

            let mut bytes = Vec::new();
            file.seek(SeekFrom::Start(offset)).await?;
            file.take(max_bytes).read_to_end(&mut bytes).await?;

            let total_bytes = if bytes.is_empty() {
                size
            } else {
                size.max(offset + bytes.len() as u64)
            };
            Ok(Some(LogRead { bytes, total_bytes }))
        })
    }

    fn delete<'a>(&'a self, attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let chunks = self.delete_chunks(attempt_id).await;
            let inline = remove_file_if_present(&self.log_path(attempt_id)).await;
            chunks.and(inline)
        })
    }

    fn list_shard<'a>(&'a self, shard: &'a str) -> BoxFuture<'a, Result<Vec<BuildAttemptId>>> {
        Box::pin(async move {
            let mut out = BTreeSet::new();
            let mut entries = match fs::read_dir(self.logs_dir.join(shard)).await {
                Ok(e) => e,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(e.into()),
            };
            while let Some(entry) = entries.next_entry().await? {
                if let Some(id) = entry.file_name().to_str().and_then(layout::attempt_of) {
                    out.insert(id);
                }
            }
            Ok(out.into_iter().collect())
        })
    }

    fn write_chunk<'a>(
        &'a self,
        attempt_id: BuildAttemptId,
        index: u32,
        bytes: &'a [u8],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            fs::create_dir_all(self.chunk_dir(attempt_id)).await?;
            fs::write(self.chunk_path(attempt_id, index), bytes).await?;
            Ok(())
        })
    }

    fn read_chunk<'a>(
        &'a self,
        attempt_id: BuildAttemptId,
        index: u32,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move { Ok(fs::read(self.chunk_path(attempt_id, index)).await?) })
    }

    fn delete_chunks<'a>(&'a self, attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            match fs::remove_dir_all(self.chunk_dir(attempt_id)).await {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.into()),
            }
        })
    }

    fn delete_inline_log<'a>(&'a self, attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { remove_file_if_present(&self.log_path(attempt_id)).await })
    }
}

/// The live log is appended to a local file because S3 has no efficient append. Only the finalized
/// chunks are written to S3, and no build log is kept on local disk at rest.
pub struct S3LogStorage {
    local: FileLogStorage,
    object_store: Arc<dyn ObjectStore>,
    prefix: String,
}

impl std::fmt::Debug for S3LogStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3LogStorage")
            .field("prefix", &self.prefix)
            .finish()
    }
}

impl S3LogStorage {
    pub fn new(local: FileLogStorage, object_store: Arc<dyn ObjectStore>, prefix: &str) -> Self {
        Self {
            local,
            object_store,
            prefix: crate::layout::normalize_prefix(prefix),
        }
    }

    fn object_path(&self, key: &str) -> ObjectPath {
        ObjectPath::from(format!("{}logs/{key}", self.prefix))
    }
}

impl LogStorage for S3LogStorage {
    fn append<'a>(
        &'a self,
        attempt_id: BuildAttemptId,
        text: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        self.local.append(attempt_id, text)
    }

    fn read<'a>(&'a self, attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<String>> {
        Box::pin(read_stored_log_with_local_tail(self, attempt_id))
    }

    fn read_inline<'a>(&'a self, attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<String>> {
        self.local.read_inline(attempt_id)
    }

    fn list_local_attempt_ids(&self) -> BoxFuture<'_, Result<Vec<BuildAttemptId>>> {
        self.local.list_local_attempt_ids()
    }

    fn read_local_file<'a>(
        &'a self,
        attempt_id: BuildAttemptId,
        offset: u64,
        max_bytes: u64,
    ) -> BoxFuture<'a, Result<Option<LogRead>>> {
        self.local.read_local_file(attempt_id, offset, max_bytes)
    }

    fn delete<'a>(&'a self, attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let local = self.local.delete(attempt_id).await;
            let remote = self.delete_chunks(attempt_id).await;
            local.and(remote)
        })
    }

    fn list_shard<'a>(&'a self, shard: &'a str) -> BoxFuture<'a, Result<Vec<BuildAttemptId>>> {
        Box::pin(async move {
            use futures::StreamExt as _;
            let mut out: BTreeSet<BuildAttemptId> =
                self.local.list_shard(shard).await?.into_iter().collect();
            let root = self.object_path(shard);
            let mut stream = self.object_store.list(Some(&root));
            while let Some(item) = stream.next().await {
                let location = item?.location;
                let entry = location
                    .prefix_match(&root)
                    .and_then(|mut parts| parts.next());
                if let Some(id) = entry.and_then(|p| layout::attempt_of(p.as_ref())) {
                    out.insert(id);
                }
            }
            Ok(out.into_iter().collect())
        })
    }

    fn write_chunk<'a>(
        &'a self,
        attempt_id: BuildAttemptId,
        index: u32,
        bytes: &'a [u8],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let budget = crate::nar::single_write_budget(bytes.len());
            crate::nar::bounded(
                self.object_store.put(
                    &self.object_path(&layout::chunk_key(attempt_id, index)),
                    PutPayload::from(bytes.to_vec()),
                ),
                budget,
                "upload build-log chunk",
            )
            .await?;
            Ok(())
        })
    }

    fn read_chunk<'a>(
        &'a self,
        attempt_id: BuildAttemptId,
        index: u32,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move {
            let result = self
                .object_store
                .get(&self.object_path(&layout::chunk_key(attempt_id, index)))
                .await?;
            Ok(result.bytes().await?.to_vec())
        })
    }

    fn delete_chunks<'a>(&'a self, attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            use futures::{StreamExt as _, TryStreamExt as _};
            let dir = self.object_path(&layout::chunk_dir_key(attempt_id));
            let locations = self
                .object_store
                .list(Some(&dir))
                .map_ok(|meta| meta.location)
                .boxed();
            let mut deleted = self.object_store.delete_stream(locations);
            while let Some(result) = deleted.next().await {
                match result {
                    Ok(_) | Err(object_store::Error::NotFound { .. }) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            Ok(())
        })
    }

    fn delete_inline_log<'a>(&'a self, attempt_id: BuildAttemptId) -> BoxFuture<'a, Result<()>> {
        self.local.delete_inline_log(attempt_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use object_store::memory::InMemory;

    const SAMPLE: &str = "019e884e-6430-7d83-86a1-3d0e6d8814fe";

    fn sample_id() -> BuildAttemptId {
        BuildAttemptId::new(SAMPLE.parse().unwrap())
    }

    async fn s3_storage(dir: &Path) -> (S3LogStorage, Arc<InMemory>) {
        let store = Arc::new(InMemory::new());
        let local = FileLogStorage::new(dir).await.unwrap();
        (S3LogStorage::new(local, store.clone(), "pre"), store)
    }

    #[tokio::test]
    async fn write_read_delete_chunk_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = FileLogStorage::new(dir.path()).await.unwrap();
        let id = BuildAttemptId::new(uuid::Uuid::now_v7());
        storage.write_chunk(id, 0, b"hello").await.unwrap();
        storage.write_chunk(id, 1, b"world").await.unwrap();
        assert_eq!(storage.read_chunk(id, 0).await.unwrap(), b"hello");
        assert_eq!(storage.read_chunk(id, 1).await.unwrap(), b"world");
        storage.delete_chunks(id).await.unwrap();
        assert!(storage.read_chunk(id, 0).await.is_err());
    }

    #[tokio::test]
    async fn file_log_and_chunks_live_in_the_last_byte_shard() {
        let dir = tempfile::tempdir().unwrap();
        let storage = FileLogStorage::new(dir.path()).await.unwrap();
        let id = sample_id();
        storage.append(id, "hello").await.unwrap();
        storage
            .write_chunk(id, 0, &compressed("hel"))
            .await
            .unwrap();

        let shard = dir.path().join("logs").join("fe");
        assert!(shard.join(format!("{SAMPLE}.log")).exists());
        assert!(shard.join(SAMPLE).join("chunk_00000000.zst").exists());
        assert_eq!(storage.read(id).await.unwrap(), "hello");
        assert_eq!(storage.list_local_attempt_ids().await.unwrap(), vec![id]);
    }

    fn compressed(text: &str) -> Vec<u8> {
        zstd::stream::encode_all(text.as_bytes(), 1).unwrap()
    }

    #[tokio::test]
    async fn read_ignores_a_local_log_that_differs_from_the_stored_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let (s3, _store) = s3_storage(dir.path()).await;
        let id = sample_id();
        s3.append(id, "first\nstale\n").await.unwrap();
        for (index, text) in (0..).zip(["first\n", "second\n"]) {
            s3.write_chunk(id, index, &compressed(text)).await.unwrap();
        }

        assert_eq!(s3.read(id).await.unwrap(), "first\nsecond\n");
    }

    #[tokio::test]
    async fn read_inline_from_returns_only_what_follows_the_offset() {
        let dir = tempfile::tempdir().unwrap();
        let storage = FileLogStorage::new(dir.path()).await.unwrap();
        let id = sample_id();
        assert_eq!(storage.read_inline_from(id, 0).await.unwrap(), None);

        storage.append(id, "first\n").await.unwrap();
        storage.append(id, "second\n").await.unwrap();

        let cases = [(0, "first\nsecond\n"), (6, "second\n"), (13, ""), (99, "")];

        for (offset, expected) in cases {
            assert_eq!(
                storage.read_inline_from(id, offset).await.unwrap(),
                Some(expected.as_bytes().to_vec()),
                "offset {offset}"
            );
        }
    }

    #[tokio::test]
    async fn read_local_file_stops_at_the_limit_and_reports_the_full_size() {
        let dir = tempfile::tempdir().unwrap();
        let (s3, _store) = s3_storage(dir.path()).await;
        let id = sample_id();
        s3.append(id, "first\nsecond\n").await.unwrap();

        let cases = [
            (0, 5, "first"),
            (6, 6, "second"),
            (6, 99, "second\n"),
            (99, 5, ""),
        ];

        for (offset, max_bytes, expected) in cases {
            assert_eq!(
                s3.read_local_file(id, offset, max_bytes).await.unwrap(),
                Some(super::LogRead {
                    bytes: expected.as_bytes().to_vec(),
                    total_bytes: 13,
                }),
                "offset {offset}, limit {max_bytes}"
            );
        }
    }

    async fn list_all(storage: &dyn LogStorage) -> Vec<BuildAttemptId> {
        let mut out = Vec::new();
        for shard in log_shards() {
            out.extend(storage.list_shard(&shard).await.unwrap());
        }
        out.sort();
        out
    }

    #[tokio::test]
    async fn file_list_shard_reports_chunk_only_logs_once() {
        let dir = tempfile::tempdir().unwrap();
        let storage = FileLogStorage::new(dir.path()).await.unwrap();
        let live = BuildAttemptId::new(uuid::Uuid::now_v7());
        let finalized = sample_id();
        storage.append(live, "running").await.unwrap();
        storage.append(finalized, "done").await.unwrap();
        storage.write_chunk(finalized, 0, b"z").await.unwrap();
        storage.delete_inline_log(finalized).await.unwrap();
        storage.write_chunk(live, 0, b"z").await.unwrap();

        let mut expected = vec![live, finalized];
        expected.sort();
        assert_eq!(list_all(&storage).await, expected);

        storage.delete(finalized).await.unwrap();
        assert_eq!(list_all(&storage).await, vec![live]);
    }

    #[tokio::test]
    async fn s3_chunks_are_sharded_and_not_cached_on_local_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (s3, store) = s3_storage(dir.path()).await;
        let id = sample_id();

        s3.write_chunk(id, 0, b"hello").await.unwrap();

        let key = ObjectPath::from(format!("pre/logs/fe/{SAMPLE}/chunk_00000000.zst"));
        assert!(store.head(&key).await.is_ok(), "chunk not at {key}");
        assert_eq!(s3.read_chunk(id, 0).await.unwrap(), b"hello");
        assert!(
            s3.local.read_chunk(id, 0).await.is_err(),
            "S3 backend must not write chunks to local disk"
        );
    }

    #[tokio::test]
    async fn a_missing_chunk_is_not_found_in_both_backends() {
        let dir = tempfile::tempdir().unwrap();
        let file = FileLogStorage::new(dir.path()).await.unwrap();
        let (s3, _store) = s3_storage(dir.path()).await;
        let id = sample_id();

        assert!(is_not_found(&file.read_chunk(id, 0).await.unwrap_err()));
        assert!(is_not_found(&s3.read_chunk(id, 0).await.unwrap_err()));
        assert!(!is_not_found(&anyhow::anyhow!("connection reset")));
    }

    #[tokio::test]
    async fn s3_list_shard_reports_finalized_logs_and_delete_removes_them() {
        let dir = tempfile::tempdir().unwrap();
        let (s3, _store) = s3_storage(dir.path()).await;
        let live = BuildAttemptId::new(uuid::Uuid::now_v7());
        let finalized = sample_id();
        s3.append(live, "running").await.unwrap();
        s3.write_chunk(finalized, 0, b"a").await.unwrap();
        s3.write_chunk(finalized, 1, b"b").await.unwrap();

        let mut expected = vec![live, finalized];
        expected.sort();
        assert_eq!(list_all(&s3).await, expected);

        s3.delete(finalized).await.unwrap();
        assert_eq!(list_all(&s3).await, vec![live]);
    }
}
