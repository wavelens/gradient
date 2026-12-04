/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use gradient_entity::ids::WorkerConnectionId;
use sea_orm::{ConnectionTrait, DbErr, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbandonedMultipartUpload {
    pub temporary_nar_storage_key: String,
    pub upload_id: String,
}

crate::sql! {
    RECORD_NAR_UPLOAD_GRANT =
        "INSERT INTO multipart_upload \
             (temporary_nar_storage_key, upload_id, worker_connection, lease_expires_at, created_at) \
         VALUES ($1::text, $2::text, $3::uuid, $4::timestamp, now() AT TIME ZONE 'UTC') \
         ON CONFLICT (temporary_nar_storage_key) DO NOTHING",
        params = [Text("key"), Text("upload"), NewUuid, Now];

    DELETE_MULTIPART_UPLOAD_RECORD =
        "DELETE FROM multipart_upload WHERE temporary_nar_storage_key = $1::text",
        params = [Text("key")];

    LIST_ABANDONED_MULTIPART_UPLOADS =
        "SELECT upload.temporary_nar_storage_key, upload.upload_id \
         FROM multipart_upload AS upload \
         LEFT JOIN worker_connection AS connection ON connection.id = upload.worker_connection \
         WHERE CASE WHEN upload.worker_connection IS NULL \
             THEN upload.lease_expires_at < now() AT TIME ZONE 'UTC' \
             ELSE connection.id IS NULL OR (connection.disconnected_at IS NOT NULL \
                 AND coalesce(connection.jobs_held_until, connection.disconnected_at) \
                     < now() AT TIME ZONE 'UTC') END \
         ORDER BY upload.created_at \
         LIMIT $1::int8",
        params = [Int(100)];
}

pub async fn record_nar_upload_grant<C: ConnectionTrait>(
    db: &C,
    temporary_nar_storage_key: &str,
    upload_id: &str,
    worker_connection: Option<WorkerConnectionId>,
    lease_expires_at: NaiveDateTime,
) -> Result<(), DbErr> {
    db.execute_raw(RECORD_NAR_UPLOAD_GRANT.bind([
        temporary_nar_storage_key.to_owned().into(),
        upload_id.to_owned().into(),
        Value::Uuid(worker_connection.map(|id| id.into_inner())),
        lease_expires_at.into(),
    ]))
    .await
    .map(drop)
}

pub async fn delete_multipart_upload_record<C: ConnectionTrait>(
    db: &C,
    temporary_nar_storage_key: &str,
) -> Result<(), DbErr> {
    db.execute_raw(
        DELETE_MULTIPART_UPLOAD_RECORD.bind([temporary_nar_storage_key.to_owned().into()]),
    )
    .await
    .map(drop)
}

pub async fn list_abandoned_multipart_uploads<C: ConnectionTrait>(
    db: &C,
    limit: u64,
) -> Result<Vec<AbandonedMultipartUpload>, DbErr> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    db.query_all_raw(LIST_ABANDONED_MULTIPART_UPLOADS.bind([limit.into()]))
        .await?
        .iter()
        .map(|row| {
            Ok(AbandonedMultipartUpload {
                temporary_nar_storage_key: row.try_get("", "temporary_nar_storage_key")?,
                upload_id: row.try_get("", "upload_id")?,
            })
        })
        .collect()
}
