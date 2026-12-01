/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::NarStore;
use crate::digest::{ClientClaimedNarUploadHashesAndSizes, file_hash_sri};
use async_trait::async_trait;
use futures::stream::BoxStream;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt as _, PutMultipartOptions, PutOptions, PutPayload, PutResult, RenameOptions,
    Result,
};
use std::fmt;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

const DISK_PIECE_BYTES: u64 = 64 * 1024;

#[derive(Debug)]
pub struct DiskSpeedLimitedStore {
    inner: InMemory,
    bytes_per_sec: f64,
    delay_per_call: Duration,
    disk_busy_until: Mutex<Instant>,
}

impl DiskSpeedLimitedStore {
    pub fn new(bytes_per_sec: f64, delay_per_call: Duration) -> Self {
        Self {
            inner: InMemory::new(),
            bytes_per_sec,
            delay_per_call,
            disk_busy_until: Mutex::new(Instant::now()),
        }
    }

    async fn wait_for_disk(&self, bytes: u64) {
        tokio::time::sleep(self.delay_per_call).await;
        let mut left = bytes;
        while left > 0 {
            let piece = left.min(DISK_PIECE_BYTES);
            left -= piece;
            let done = {
                let mut busy_until = self.disk_busy_until.lock().expect("disk lock");
                let start = (*busy_until).max(Instant::now());
                *busy_until = start + Duration::from_secs_f64(piece as f64 / self.bytes_per_sec);
                *busy_until
            };
            tokio::time::sleep_until(done).await;
        }
    }

    async fn size_of(&self, location: &Path) -> Result<u64> {
        Ok(self.inner.head(location).await?.size)
    }
}

impl fmt::Display for DiskSpeedLimitedStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DiskSpeedLimitedStore({} B/s)", self.bytes_per_sec)
    }
}

#[async_trait]
impl ObjectStore for DiskSpeedLimitedStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> Result<PutResult> {
        self.wait_for_disk(payload.content_length() as u64).await;
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(&self, location: &Path, options: GetOptions) -> Result<GetResult> {
        let read_bytes = if options.head {
            0
        } else {
            self.size_of(location).await?
        };
        self.wait_for_disk(read_bytes).await;
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.wait_for_disk(2 * self.size_of(from).await?).await;
        self.inner.copy_opts(from, to, options).await
    }

    async fn rename_opts(&self, from: &Path, to: &Path, options: RenameOptions) -> Result<()> {
        self.wait_for_disk(2 * self.size_of(from).await?).await;
        self.inner.rename_opts(from, to, options).await
    }
}

pub fn half_compressible_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|index| {
            if index % 4096 >= 2048 {
                return 0;
            }
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect()
}

pub async fn time_worker_upload_commit(
    store: &NarStore,
    store_path_hash: &str,
    nar: &[u8],
) -> (Duration, u64) {
    let started = Instant::now();
    let compressed = zstd::encode_all(nar, 1).expect("zstd compression of an in-memory NAR");
    let client_upload = Path::from(format!("client-uploads/{store_path_hash}.nar.zst"));
    store
        .inner()
        .put(&client_upload, PutPayload::from(compressed.clone()))
        .await
        .expect("worker upload to the temporary key");
    let file_hash = file_hash_sri(&compressed);
    let nar_hash = file_hash_sri(nar);
    store
        .commit_client_upload_to_final_storage_key(
            store_path_hash,
            client_upload.as_ref(),
            &ClientClaimedNarUploadHashesAndSizes {
                file_hash: &file_hash,
                file_size: compressed.len() as u64,
                nar_hash: &nar_hash,
                nar_size: nar.len() as u64,
                claimed_store_path_references: &[],
                uploaded_nar_with_stated_content_address_to_check: None,
            },
            std::future::ready(()),
        )
        .await
        .expect("commit the worker upload");
    (started.elapsed(), compressed.len() as u64)
}

pub async fn store_zstd_nar(store: &NarStore, store_path_hash: &str, nar: &[u8]) {
    let compressed = zstd::encode_all(nar, 1).expect("zstd compression of an in-memory NAR");
    store
        .put(store_path_hash, compressed)
        .await
        .expect("store the compressed NAR");
}

pub async fn time_worker_download(store: &NarStore, store_path_hash: &str) -> (Duration, u64) {
    let started = Instant::now();
    let stored = store
        .get(store_path_hash)
        .await
        .expect("read the stored NAR")
        .expect("the stored NAR exists");
    (started.elapsed(), stored.len() as u64)
}
