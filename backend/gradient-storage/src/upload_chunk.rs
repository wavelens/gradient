/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::nar::NarStore;
use anyhow::{Context, Result, ensure};

use futures::{StreamExt as _, TryStreamExt as _};
use object_store::ObjectStoreExt as _;
use object_store::path::Path;
use std::collections::HashSet;
use std::time::{Duration, SystemTime};
use tokio::io::AsyncRead;
use uuid::Uuid;

const TEMPORARY_UPLOAD_CHUNKS: &str = "upload-chunks";
const CHUNK_READ_SIZE: usize = 8 * 1024 * 1024;
const CONCURRENT_CHUNK_READS: usize = 6;
const CONCURRENT_CHUNK_DELETIONS: usize = 16;

impl NarStore {
    fn upload_chunks_prefix(&self) -> Path {
        Path::from(format!("{}{TEMPORARY_UPLOAD_CHUNKS}", self.prefix()))
    }

    fn upload_chunk_path(&self, upload_try_id: Uuid, chunk_id: Uuid) -> Path {
        Path::from(format!(
            "{}{TEMPORARY_UPLOAD_CHUNKS}/{upload_try_id}/{chunk_id}",
            self.prefix()
        ))
    }

    pub async fn write_upload_chunk<R: AsyncRead + Unpin + Send>(
        &self,
        upload_try_id: Uuid,
        data: R,
    ) -> Result<(Uuid, u64)> {
        let chunk_id = Uuid::now_v7();
        let size = self
            .put_reader_at(self.upload_chunk_path(upload_try_id, chunk_id), data)
            .await?;
        Ok((chunk_id, size))
    }

    pub fn stream_chunks(
        &self,
        upload_try_id: Uuid,
        chunks_with_sizes: Vec<(Uuid, u64)>,
    ) -> impl AsyncRead + Send + Unpin + 'static {
        let store = self.clone();
        let ranges = chunks_with_sizes.into_iter().flat_map(|(chunk_id, size)| {
            (0..size)
                .step_by(CHUNK_READ_SIZE)
                .map(move |start| (chunk_id, start..size.min(start + CHUNK_READ_SIZE as u64)))
        });
        let chunks = futures::stream::iter(ranges)
            .map(move |(chunk_id, range)| {
                let store = store.clone();
                async move {
                    let path = store.upload_chunk_path(upload_try_id, chunk_id);
                    let expected_size = range.end - range.start;
                    let bytes = store
                        .inner()
                        .get_range(&path, range)
                        .await
                        .with_context(|| format!("read upload chunk {chunk_id}"))?;
                    ensure!(
                        bytes.len() as u64 == expected_size,
                        "upload chunk {chunk_id} is shorter than its recorded size"
                    );
                    Ok(bytes)
                }
            })
            .buffered(CONCURRENT_CHUNK_READS)
            .map_err(std::io::Error::other);
        tokio_util::io::StreamReader::new(Box::pin(chunks))
    }

    pub async fn delete_all_upload_chunks(&self, upload_try_id: Uuid) -> Result<()> {
        let prefix = Path::from(format!(
            "{}{TEMPORARY_UPLOAD_CHUNKS}/{upload_try_id}",
            self.prefix()
        ));
        self.inner()
            .list(Some(&prefix))
            .map(|item| item.context("list upload chunks"))
            .try_for_each_concurrent(CONCURRENT_CHUNK_DELETIONS, async |meta| {
                self.delete_object(&meta.location).await
            })
            .await
    }

    pub async fn delete_upload_chunk(&self, upload_try_id: Uuid, chunk_id: Uuid) -> Result<()> {
        self.delete_object(&self.upload_chunk_path(upload_try_id, chunk_id))
            .await
    }

    pub async fn delete_old_chunks_without_live_try(
        &self,
        older_than: Duration,
        live: &HashSet<Uuid>,
    ) -> Result<u64> {
        let cutoff = SystemTime::now()
            .checked_sub(older_than)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let prefix = self.upload_chunks_prefix();
        let mut listing = self.inner().list(Some(&prefix));
        let mut removed = 0;
        while let Some(item) = listing.next().await {
            let meta = item.context("list upload chunks")?;
            let upload_try_id = meta
                .location
                .prefix_match(&prefix)
                .and_then(|mut parts| parts.next())
                .and_then(|part| Uuid::parse_str(part.as_ref()).ok());
            let kept = upload_try_id.is_some_and(|id| live.contains(&id));
            if !kept && SystemTime::from(meta.last_modified) < cutoff {
                self.delete_object(&meta.location).await?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt as _;

    #[tokio::test]
    async fn chunks_of_one_try_read_back_in_the_given_order_and_delete_together() {
        let dir = tempfile::tempdir().unwrap();
        let store = NarStore::local(dir.path()).unwrap();
        let upload_try_id = Uuid::now_v7();
        let (first, _) = store
            .write_upload_chunk(upload_try_id, &b"hello "[..])
            .await
            .unwrap();
        let (second, _) = store
            .write_upload_chunk(upload_try_id, &b"world"[..])
            .await
            .unwrap();

        let mut read = String::new();
        store
            .stream_chunks(upload_try_id, vec![(first, 6), (second, 5)])
            .read_to_string(&mut read)
            .await
            .unwrap();
        assert_eq!(read, "hello world");

        store.delete_all_upload_chunks(upload_try_id).await.unwrap();
        let mut missing = Vec::new();
        assert!(
            store
                .stream_chunks(upload_try_id, vec![(first, 6)])
                .read_to_end(&mut missing)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn old_chunks_without_a_live_try_are_deleted_and_live_ones_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = NarStore::local(dir.path()).unwrap();
        let (live, abandoned) = (Uuid::now_v7(), Uuid::now_v7());
        let (kept, _) = store.write_upload_chunk(live, &b"kept"[..]).await.unwrap();
        store
            .write_upload_chunk(abandoned, &b"gone"[..])
            .await
            .unwrap();

        let fresh = store
            .delete_old_chunks_without_live_try(Duration::from_secs(3600), &HashSet::from([live]))
            .await
            .unwrap();
        let removed = store
            .delete_old_chunks_without_live_try(Duration::ZERO, &HashSet::from([live]))
            .await
            .unwrap();

        assert_eq!((fresh, removed), (0, 1));
        let mut read = Vec::new();
        store
            .stream_chunks(live, vec![(kept, 4)])
            .read_to_end(&mut read)
            .await
            .unwrap();
        assert_eq!(read, b"kept");
    }
}
