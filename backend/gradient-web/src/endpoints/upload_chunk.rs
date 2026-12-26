/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::error::{WebError, WebResult};
use crate::refusal::SharedRefusal;
use crate::upload_body::into_async_read;
use anyhow::Context as _;
use axum::body::Body;
use gradient_db::chunked_upload_queries::{
    ChunkedUploadKey, ChunkedUploadRow, append_chunk_at_offset, find_chunked_upload,
    insert_chunk_at_offset, insert_or_get_upload, insert_or_reset_upload,
    reinsert_upload_after_failed_finalize,
};
use gradient_storage::NarStore;
use gradient_util::shutdown::Shutdown;
use http_body_util::{BodyExt as _, Limited};
use sea_orm::ConnectionTrait;
use tokio::io::AsyncBufReadExt as _;
use uuid::Uuid;

const MAX_CHUNKS_PER_UPLOAD: usize = 10_000;

/// Return the authoritative `received` count. Save nothing for a chunk at an offset that differs
/// from the byte count already received. Only one request can count for the same offset, even when
/// multiple requests reach different server instances.
pub(crate) async fn write_chunk_at_offset<C: ConnectionTrait>(
    db: &C,
    nar_storage: &NarStore,
    key: ChunkedUploadKey<'_>,
    offset: u64,
    body: Body,
    max_end: u64,
) -> WebResult<u64> {
    let max_size = usize::try_from(max_end.saturating_sub(offset)).unwrap_or(usize::MAX);
    let mut data = into_async_read(Limited::new(body, max_size).into_data_stream());
    if offset == 0 {
        let upload_try_id = Uuid::now_v7();
        let (chunk_id, end) = nar_storage.write_upload_chunk(upload_try_id, data).await?;
        let replaced = insert_or_reset_upload(db, key, upload_try_id, chunk_id, end).await?;
        if let Some(replaced) = replaced {
            delete_stored_chunks(nar_storage, replaced).await;
        }
        return Ok(end);
    }

    let upload = match find_chunked_upload(db, key).await? {
        Some(upload) if upload.received_bytes == offset => upload,
        other => {
            tokio::io::copy_buf(&mut data, &mut tokio::io::sink())
                .await
                .context("read a chunk at a wrong offset")?;
            return Ok(other.map_or(0, |upload| upload.received_bytes));
        }
    };
    refuse_upload_with_max_chunks(&upload)?;
    let is_empty = data
        .fill_buf()
        .await
        .context("read the upload chunk")?
        .is_empty();
    if is_empty {
        return Ok(offset);
    }
    let (chunk_id, size) = nar_storage
        .write_upload_chunk(upload.upload_try_id, data)
        .await?;
    let end = offset + size;
    if append_chunk_at_offset(db, key, upload.upload_try_id, offset, chunk_id, end).await? {
        return Ok(end);
    }
    Ok(find_chunked_upload(db, key)
        .await?
        .map_or(0, |upload| upload.received_bytes))
}

pub(crate) async fn write_chunk_at_any_offset<C: ConnectionTrait>(
    db: &C,
    nar_storage: &NarStore,
    key: ChunkedUploadKey<'_>,
    offset: u64,
    body: Body,
    max_end: u64,
) -> WebResult<u64> {
    let upload = insert_or_get_upload(db, key, Uuid::now_v7()).await?;
    let is_stored = i64::try_from(offset).is_ok_and(|o| upload.chunk_offsets.contains(&o));
    if is_stored {
        let mut data = into_async_read(body.into_data_stream());
        tokio::io::copy_buf(&mut data, &mut tokio::io::sink())
            .await
            .context("read a chunk that is already stored")?;
        return Ok(upload.received_bytes);
    }
    refuse_upload_with_max_chunks(&upload)?;

    let max_size = max_end.saturating_sub(offset.max(upload.received_bytes));
    let max_size = usize::try_from(max_size).unwrap_or(usize::MAX);
    let data = into_async_read(Limited::new(body, max_size).into_data_stream());
    let (chunk_id, size) = nar_storage
        .write_upload_chunk(upload.upload_try_id, data)
        .await?;
    let received = match size {
        0 => None,
        _ => insert_chunk_at_offset(db, key, upload.upload_try_id, offset, chunk_id, size).await?,
    };
    if let Some(received) = received {
        return Ok(received);
    }
    nar_storage
        .delete_upload_chunk(upload.upload_try_id, chunk_id)
        .await?;
    Ok(find_chunked_upload(db, key)
        .await?
        .map_or(0, |upload| upload.received_bytes))
}

fn refuse_upload_with_max_chunks(upload: &ChunkedUploadRow) -> WebResult<()> {
    if upload.chunk_ids.len() >= MAX_CHUNKS_PER_UPLOAD {
        return Err(SharedRefusal::TooManyUploadChunks {
            max: MAX_CHUNKS_PER_UPLOAD,
        }
        .into());
    }
    Ok(())
}

pub(crate) async fn delete_stored_chunks(nar_storage: &NarStore, upload_try_id: Uuid) {
    if let Err(e) = nar_storage.delete_all_upload_chunks(upload_try_id).await {
        tracing::warn!(error = %e, "Cannot delete chunks of a finished or restarted upload. Later garbage collection runs delete them.");
    }
}

pub(crate) async fn delete_chunks_or_restore_upload<C: ConnectionTrait, T>(
    db: &C,
    nar_storage: &NarStore,
    shutdown: &Shutdown,
    key: ChunkedUploadKey<'_>,
    upload: &ChunkedUploadRow,
    result: &WebResult<T>,
) {
    let can_repeat = !matches!(result, Ok(_) | Err(WebError::BadRequest(..)));
    let is_restored = can_repeat
        && reinsert_upload_after_failed_finalize(db, key, upload)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "Cannot restore the record of an upload after its finalize request failed. The client has to upload the file again.");
                false
            });
    if !is_restored {
        let (nar_storage, upload_try_id) = (nar_storage.clone(), upload.upload_try_id);
        shutdown.spawn(async move { delete_stored_chunks(&nar_storage, upload_try_id).await });
    }
}

pub(crate) async fn spawn_detached<T: Send + 'static>(
    shutdown: &Shutdown,
    work: impl Future<Output = WebResult<T>> + Send + 'static,
) -> WebResult<T> {
    shutdown
        .spawn(work)
        .await
        .context("The request task ended before it returned a result")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use gradient_db::chunked_upload_queries::UploadKind;

    #[tokio::test]
    async fn a_body_without_a_stated_size_ends_at_the_limit_and_leaves_no_chunk() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = NarStore::local(dir.path()).unwrap();
        let key = ChunkedUploadKey {
            kind: UploadKind::Nar,
            owner: Uuid::nil(),
            name: "upload",
        };
        let pieces =
            futures::stream::repeat_with(|| Ok::<_, axum::Error>(Bytes::from_static(b"nar")));

        let refused = write_chunk_at_offset(
            &gradient_fixtures::mock::empty_db(),
            &storage,
            key,
            0,
            Body::from_stream(pieces),
            10,
        )
        .await;

        assert!(matches!(refused, Err(WebError::PayloadTooLarge(..))));
        let left = std::fs::read_dir(dir.path().join("upload-chunks"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|folder| std::fs::read_dir(folder.path()).ok())
            .flatten()
            .count();
        assert_eq!(left, 0);
    }
}
