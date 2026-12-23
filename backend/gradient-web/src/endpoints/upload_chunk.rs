/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::error::WebResult;
use crate::refusal::SharedRefusal;
use axum::body::Bytes;
use gradient_db::chunked_upload_queries::{
    ChunkedUploadKey, append_chunk_at_offset, delete_chunked_upload_if_try_id_matches,
    find_chunked_upload, insert_or_reset_upload,
};
use gradient_storage::NarStore;
use sea_orm::ConnectionTrait;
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
    body: Bytes,
) -> WebResult<u64> {
    let end = offset + body.len() as u64;
    if offset == 0 {
        let upload_try_id = Uuid::now_v7();
        let chunk_id = nar_storage.write_upload_chunk(upload_try_id, body).await?;
        let replaced = insert_or_reset_upload(db, key, upload_try_id, chunk_id, end).await?;
        if let Some(replaced) = replaced
            && let Err(e) = nar_storage.delete_all_upload_chunks(replaced).await
        {
            tracing::warn!(error = %e, "Cannot delete chunks of the restarted upload. Later garbage collection runs delete them.");
        }
        return Ok(end);
    }

    let Some(upload) = find_chunked_upload(db, key).await? else {
        return Ok(0);
    };
    if upload.received_bytes != offset || body.is_empty() {
        return Ok(upload.received_bytes);
    }
    if upload.chunk_ids.len() >= MAX_CHUNKS_PER_UPLOAD {
        return Err(SharedRefusal::TooManyUploadChunks {
            max: MAX_CHUNKS_PER_UPLOAD,
        }
        .into());
    }
    let chunk_id = nar_storage
        .write_upload_chunk(upload.upload_try_id, body)
        .await?;
    if append_chunk_at_offset(db, key, upload.upload_try_id, offset, chunk_id, end).await? {
        return Ok(end);
    }
    Ok(find_chunked_upload(db, key)
        .await?
        .map_or(0, |upload| upload.received_bytes))
}

pub(crate) async fn delete_upload_after_finalize<C: ConnectionTrait>(
    db: &C,
    nar_storage: &NarStore,
    key: ChunkedUploadKey<'_>,
    upload_try_id: Uuid,
) {
    let deleted = match delete_chunked_upload_if_try_id_matches(db, key, upload_try_id).await {
        Ok(deleted) => deleted,
        Err(e) => {
            tracing::warn!(error = %e, "A finalized chunked upload can't be deleted. Garbage collection removes it later.");
            return;
        }
    };
    if deleted && let Err(e) = nar_storage.delete_all_upload_chunks(upload_try_id).await {
        tracing::warn!(error = %e, "A finalized chunked upload can't be deleted. Garbage collection removes it later.");
    }
}
