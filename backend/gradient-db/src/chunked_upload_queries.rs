/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::time::Duration;

use sea_orm::{ConnectionTrait, DbErr, QueryResult, Value};
use uuid::Uuid;

#[repr(i16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadKind {
    Nar = 1,
    Source = 2,
}

#[derive(Debug, Clone, Copy)]
pub struct ChunkedUploadKey<'a> {
    pub kind: UploadKind,
    pub owner: Uuid,
    pub name: &'a str,
}

impl ChunkedUploadKey<'_> {
    fn values(&self) -> [Value; 3] {
        [
            (self.kind as i16).into(),
            self.owner.into(),
            self.name.to_owned().into(),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkedUploadRow {
    pub upload_try_id: Uuid,
    pub received_bytes: u64,
    pub chunk_ids: Vec<Uuid>,
    pub chunk_offsets: Vec<i64>,
    pub verified_narinfo: Option<serde_json::Value>,
}

impl ChunkedUploadRow {
    pub fn ordered_chunks_with_sizes(&self) -> Vec<(Uuid, u64)> {
        let mut chunks: Vec<_> = self.chunk_offsets.iter().zip(&self.chunk_ids).collect();
        chunks.sort_unstable();
        let ends = chunks
            .iter()
            .skip(1)
            .map(|(offset, _)| byte_count(**offset))
            .chain([self.received_bytes]);
        chunks
            .iter()
            .zip(ends)
            .map(|((offset, id), end)| (**id, end.saturating_sub(byte_count(**offset))))
            .collect()
    }
}

crate::sql! {
    INSERT_OR_RESET_UPLOAD =
        "INSERT INTO chunked_uploads AS upload \
             (kind, owner, name, upload_try_id, received_bytes, chunk_ids, chunk_offsets, \
             updated_at) \
         VALUES ($1::int2, $2::uuid, $3::text, $4::uuid, $5::int8, ARRAY[$6::uuid], ARRAY[0::int8], \
             now() AT TIME ZONE 'UTC') \
         ON CONFLICT (kind, owner, name) DO UPDATE SET upload_try_id = excluded.upload_try_id, \
             received_bytes = excluded.received_bytes, chunk_ids = excluded.chunk_ids, \
             chunk_offsets = excluded.chunk_offsets, verified_narinfo = NULL, \
             updated_at = excluded.updated_at \
         RETURNING old.upload_try_id AS replaced_try_id",
        params = [Int(1), NewUuid, Text("upload"), NewUuid, Int(1), NewUuid];

    INSERT_OR_GET_UPLOAD =
        "INSERT INTO chunked_uploads \
             (kind, owner, name, upload_try_id, received_bytes, chunk_ids, chunk_offsets, \
             updated_at) \
         VALUES ($1::int2, $2::uuid, $3::text, $4::uuid, 0, '{}', '{}', \
             now() AT TIME ZONE 'UTC') \
         ON CONFLICT (kind, owner, name) DO UPDATE SET updated_at = excluded.updated_at \
         RETURNING upload_try_id, received_bytes, chunk_ids, chunk_offsets, verified_narinfo",
        params = [Int(1), NewUuid, Text("upload"), NewUuid];

    APPEND_CHUNK_AT_OFFSET =
        "UPDATE chunked_uploads SET received_bytes = $6::int8, \
             chunk_ids = array_append(chunk_ids, $7::uuid), \
             chunk_offsets = array_append(chunk_offsets, $5::int8), verified_narinfo = NULL, \
             updated_at = now() AT TIME ZONE 'UTC' \
         WHERE kind = $1::int2 AND owner = $2::uuid AND name = $3::text \
           AND upload_try_id = $4::uuid AND received_bytes = $5::int8 \
         RETURNING received_bytes",
        params = [Int(1), NewUuid, Text("upload"), NewUuid, Int(1), Int(2), NewUuid];

    INSERT_CHUNK_AT_OFFSET =
        "UPDATE chunked_uploads SET received_bytes = received_bytes + $6::int8, \
             chunk_ids = array_append(chunk_ids, $7::uuid), \
             chunk_offsets = array_append(chunk_offsets, $5::int8), verified_narinfo = NULL, \
             updated_at = now() AT TIME ZONE 'UTC' \
         WHERE kind = $1::int2 AND owner = $2::uuid AND name = $3::text \
           AND upload_try_id = $4::uuid AND $5::int8 <> ALL(chunk_offsets) \
         RETURNING received_bytes",
        params = [Int(1), NewUuid, Text("upload"), NewUuid, Int(1), Int(2), NewUuid];

    FIND_CHUNKED_UPLOAD =
        "SELECT upload_try_id, received_bytes, chunk_ids, chunk_offsets, verified_narinfo \
         FROM chunked_uploads \
         WHERE kind = $1::int2 AND owner = $2::uuid AND name = $3::text",
        params = [Int(1), NewUuid, Text("upload")];

    SAVE_VERIFIED_NARINFO =
        "UPDATE chunked_uploads SET verified_narinfo = $6::text::jsonb, \
             updated_at = now() AT TIME ZONE 'UTC' \
         WHERE kind = $1::int2 AND owner = $2::uuid AND name = $3::text \
           AND upload_try_id = $4::uuid AND received_bytes = $5::int8",
        params = [Int(1), NewUuid, Text("upload"), NewUuid, Int(1), Text("{}")];

    SUM_RECEIVED_BYTES =
        "SELECT coalesce(sum(received_bytes), 0)::int8 AS received_bytes FROM chunked_uploads \
         WHERE kind = $1::int2 AND owner = $2::uuid",
        params = [Int(1), NewUuid];

    DELETE_CHUNKED_UPLOAD_IF_TRY_ID_MATCHES =
        "DELETE FROM chunked_uploads WHERE kind = $1::int2 AND owner = $2::uuid \
           AND name = $3::text AND upload_try_id = $4::uuid",
        params = [Int(1), NewUuid, Text("upload"), NewUuid];

    REINSERT_UPLOAD_AFTER_FAILED_FINALIZE =
        "INSERT INTO chunked_uploads \
             (kind, owner, name, upload_try_id, received_bytes, chunk_ids, chunk_offsets, \
             verified_narinfo, updated_at) \
         VALUES ($1::int2, $2::uuid, $3::text, $4::uuid, $5::int8, $6::uuid[], $7::int8[], \
             $8::text::jsonb, now() AT TIME ZONE 'UTC') \
         ON CONFLICT (kind, owner, name) DO NOTHING",
        params = [Int(1), NewUuid, Text("upload"), NewUuid, Int(1), NewUuids(4), Ints(1, 4),
            Text("{}")];

    DELETE_STALE_UPLOADS =
        "DELETE FROM chunked_uploads \
         WHERE updated_at < (now() AT TIME ZONE 'UTC') - make_interval(secs => $1::int8) \
         RETURNING upload_try_id",
        params = [Int(86400)];

    GET_CHUNKED_UPLOAD_TRY_IDS = "SELECT upload_try_id FROM chunked_uploads",
        params = [];
}

fn byte_count(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn signed(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

pub async fn insert_or_reset_upload<C: ConnectionTrait>(
    db: &C,
    key: ChunkedUploadKey<'_>,
    upload_try_id: Uuid,
    first_chunk_id: Uuid,
    received_bytes: u64,
) -> Result<Option<Uuid>, DbErr> {
    let [kind, owner, name] = key.values();
    let row = db
        .query_one_raw(INSERT_OR_RESET_UPLOAD.bind([
            kind,
            owner,
            name,
            upload_try_id.into(),
            signed(received_bytes).into(),
            first_chunk_id.into(),
        ]))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("chunked_uploads".into()))?;
    row.try_get::<Option<Uuid>>("", "replaced_try_id")
}

pub async fn append_chunk_at_offset<C: ConnectionTrait>(
    db: &C,
    key: ChunkedUploadKey<'_>,
    upload_try_id: Uuid,
    offset: u64,
    chunk_id: Uuid,
    end: u64,
) -> Result<bool, DbErr> {
    let [kind, owner, name] = key.values();
    Ok(db
        .query_one_raw(APPEND_CHUNK_AT_OFFSET.bind([
            kind,
            owner,
            name,
            upload_try_id.into(),
            signed(offset).into(),
            signed(end).into(),
            chunk_id.into(),
        ]))
        .await?
        .is_some())
}

pub async fn insert_or_get_upload<C: ConnectionTrait>(
    db: &C,
    key: ChunkedUploadKey<'_>,
    new_upload_try_id: Uuid,
) -> Result<ChunkedUploadRow, DbErr> {
    let [kind, owner, name] = key.values();
    let row = db
        .query_one_raw(INSERT_OR_GET_UPLOAD.bind([kind, owner, name, new_upload_try_id.into()]))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("chunked_uploads".into()))?;
    chunked_upload_row(&row)
}

pub async fn insert_chunk_at_offset<C: ConnectionTrait>(
    db: &C,
    key: ChunkedUploadKey<'_>,
    upload_try_id: Uuid,
    offset: u64,
    chunk_id: Uuid,
    size: u64,
) -> Result<Option<u64>, DbErr> {
    let [kind, owner, name] = key.values();
    db.query_one_raw(INSERT_CHUNK_AT_OFFSET.bind([
        kind,
        owner,
        name,
        upload_try_id.into(),
        signed(offset).into(),
        signed(size).into(),
        chunk_id.into(),
    ]))
    .await?
    .map(|row| row.try_get("", "received_bytes").map(byte_count))
    .transpose()
}

fn chunked_upload_row(row: &QueryResult) -> Result<ChunkedUploadRow, DbErr> {
    Ok(ChunkedUploadRow {
        upload_try_id: row.try_get("", "upload_try_id")?,
        received_bytes: byte_count(row.try_get("", "received_bytes")?),
        chunk_ids: row.try_get("", "chunk_ids")?,
        chunk_offsets: row.try_get("", "chunk_offsets")?,
        verified_narinfo: row.try_get("", "verified_narinfo")?,
    })
}

pub async fn find_chunked_upload<C: ConnectionTrait>(
    db: &C,
    key: ChunkedUploadKey<'_>,
) -> Result<Option<ChunkedUploadRow>, DbErr> {
    db.query_one_raw(FIND_CHUNKED_UPLOAD.bind(key.values()))
        .await?
        .as_ref()
        .map(chunked_upload_row)
        .transpose()
}

pub async fn save_verification_result_if_try_matches_and_no_new_chunk<C: ConnectionTrait>(
    db: &C,
    key: ChunkedUploadKey<'_>,
    upload: &ChunkedUploadRow,
    verified_narinfo: &serde_json::Value,
) -> Result<bool, DbErr> {
    let [kind, owner, name] = key.values();
    Ok(db
        .execute_raw(SAVE_VERIFIED_NARINFO.bind([
            kind,
            owner,
            name,
            upload.upload_try_id.into(),
            signed(upload.received_bytes).into(),
            verified_narinfo.to_string().into(),
        ]))
        .await?
        .rows_affected()
        > 0)
}

pub async fn sum_received_bytes<C: ConnectionTrait>(
    db: &C,
    kind: UploadKind,
    owner: Uuid,
) -> Result<u64, DbErr> {
    SUM_RECEIVED_BYTES
        .scalar::<_, _, i64>(db, [(kind as i16).into(), owner.into()], "received_bytes")
        .await
        .map(byte_count)
}

pub async fn delete_chunked_upload_if_try_id_matches<C: ConnectionTrait>(
    db: &C,
    key: ChunkedUploadKey<'_>,
    upload_try_id: Uuid,
) -> Result<bool, DbErr> {
    let [kind, owner, name] = key.values();
    Ok(db
        .execute_raw(DELETE_CHUNKED_UPLOAD_IF_TRY_ID_MATCHES.bind([
            kind,
            owner,
            name,
            upload_try_id.into(),
        ]))
        .await?
        .rows_affected()
        > 0)
}

pub async fn reinsert_upload_after_failed_finalize<C: ConnectionTrait>(
    db: &C,
    key: ChunkedUploadKey<'_>,
    upload: &ChunkedUploadRow,
) -> Result<bool, DbErr> {
    let [kind, owner, name] = key.values();
    Ok(db
        .execute_raw(
            REINSERT_UPLOAD_AFTER_FAILED_FINALIZE.bind([
                kind,
                owner,
                name,
                upload.upload_try_id.into(),
                signed(upload.received_bytes).into(),
                upload.chunk_ids.clone().into(),
                upload.chunk_offsets.clone().into(),
                upload
                    .verified_narinfo
                    .as_ref()
                    .map(ToString::to_string)
                    .into(),
            ]),
        )
        .await?
        .rows_affected()
        > 0)
}

pub async fn delete_stale_uploads<C: ConnectionTrait>(
    db: &C,
    older_than: Duration,
) -> Result<Vec<Uuid>, DbErr> {
    let secs = i64::try_from(older_than.as_secs()).unwrap_or(i64::MAX);
    db.query_all_raw(DELETE_STALE_UPLOADS.bind([secs.into()]))
        .await?
        .iter()
        .map(|row| row.try_get("", "upload_try_id"))
        .collect()
}

pub async fn get_chunked_upload_try_ids<C: ConnectionTrait>(
    db: &C,
) -> Result<HashSet<Uuid>, DbErr> {
    db.query_all_raw(GET_CHUNKED_UPLOAD_TRY_IDS.stmt())
        .await?
        .iter()
        .map(|row| row.try_get("", "upload_try_id"))
        .collect()
}
