/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result};
use gradient_db::DbContext;
use gradient_db::chunked::fetch_in_chunks;
use gradient_types::events::gc::Pass;
use gradient_types::*;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use std::collections::HashSet;
use tracing::warn;

pub async fn cleanup_unused_build_request_blobs(db: &DbContext) -> Result<()> {
    let ttl_hours = db.config.gc.nar_ttl_hours;
    if ttl_hours == 0 {
        return Ok(());
    }

    let cutoff = now() - chrono::Duration::hours(ttl_hours as i64);
    let deleted_blobs = EBuildRequestBlob::delete_many()
        .filter(CBuildRequestBlob::LastUsedAt.lt(cutoff))
        .exec_with_returning(&db.worker_db)
        .await
        .context("delete stale build_request_blob rows")?;
    let removed = deleted_blobs.len() as u64;

    let mut payloads_to_delete: HashSet<(ProjectId, [u8; 32])> = deleted_blobs
        .iter()
        .filter_map(|blob| match <[u8; 32]>::try_from(blob.hash.as_slice()) {
            Ok(hash) => Some((blob.project, hash)),
            Err(_) => {
                warn!(blob_id = %blob.id, "skipping build_request_blob with malformed hash");
                None
            }
        })
        .collect();

    let projects: HashSet<ProjectId> = payloads_to_delete
        .iter()
        .map(|(project, _)| *project)
        .collect();
    let hashes: Vec<Vec<u8>> = payloads_to_delete
        .iter()
        .map(|(_, hash)| hash.to_vec())
        .collect();
    let blob_rows_to_keep = fetch_in_chunks(&hashes, |hashes| {
        EBuildRequestBlob::find()
            .filter(CBuildRequestBlob::Project.is_in(projects.iter().copied()))
            .filter(CBuildRequestBlob::Hash.is_in(hashes))
            .all(&db.worker_db)
    })
    .await
    .context("query build_request_blob rows uploaded again")?;
    for row in blob_rows_to_keep {
        if let Ok(hash) = <[u8; 32]>::try_from(row.hash.as_slice()) {
            payloads_to_delete.remove(&(row.project, hash));
        }
    }

    for (project_id, hash) in payloads_to_delete {
        if let Err(e) = db
            .storage
            .nar_storage
            .delete_blob(project_id.into_inner(), &hash)
            .await
        {
            warn!(error = %e, %project_id, "failed to delete build-request blob payload");
        }
    }

    db.record_swept_if_removed(Pass::BuildRequestBlobs, removed)
        .await;
    Ok(())
}

pub(crate) async fn cleanup_expired_upload_sessions(db: &DbContext) -> Result<()> {
    let res = EUploadSession::delete_many()
        .filter(CUploadSession::ExpiresAt.lt(now()))
        .filter(CUploadSession::DispatchedAt.is_null())
        .exec(&db.worker_db)
        .await
        .context("delete expired upload_session rows")?;

    db.record_swept_if_removed(Pass::UploadSessions, res.rows_affected)
        .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_server_state;
    use gradient_core::ServerState;
    use gradient_fixtures::mock::{empty_db, mock_db};
    use gradient_storage::NarStore;
    use std::path::Path;
    use std::sync::Arc;

    fn state_with_worker_db(base: &Path, db: sea_orm::DatabaseConnection) -> Arc<ServerState> {
        let nar_storage = NarStore::local(base).unwrap();
        test_server_state(nar_storage, db, |config| {
            config.gc.nar_ttl_hours = 24;
        })
    }

    #[tokio::test]
    async fn build_request_blob_sweep_evicts_stale() {
        use gradient_entity::ids::{BuildRequestBlobId, ProjectId};

        let tmp = tempfile::tempdir().unwrap();
        let project = ProjectId::now_v7();
        let hash = [0xABu8; 32];
        let stale = gradient_entity::build_request_blob::Model {
            id: BuildRequestBlobId::now_v7(),
            project,
            hash: hash.to_vec(),
            size: 1,
            created_at: now() - chrono::Duration::days(30),
            last_used_at: now() - chrono::Duration::days(30),
        };

        let db = mock_db()
            .append_query_results([vec![stale.clone()]])
            .append_query_results([Vec::<gradient_entity::build_request_blob::Model>::new()])
            .into_connection();
        let state = state_with_worker_db(tmp.path(), db);

        state
            .nar_storage
            .put_blob(project.into_inner(), &hash, b"payload".to_vec())
            .await
            .unwrap();

        cleanup_unused_build_request_blobs(&state.db())
            .await
            .unwrap();

        assert!(
            state
                .nar_storage
                .get_blob(project.into_inner(), &hash)
                .await
                .unwrap()
                .is_none(),
            "stale blob payload must be removed from storage"
        );
    }

    #[tokio::test]
    async fn a_blob_uploaded_again_during_the_sweep_keeps_its_payload() {
        use gradient_entity::ids::{BuildRequestBlobId, ProjectId};

        let tmp = tempfile::tempdir().unwrap();
        let project = ProjectId::now_v7();
        let hash = [0xCDu8; 32];
        let stale = gradient_entity::build_request_blob::Model {
            id: BuildRequestBlobId::now_v7(),
            project,
            hash: hash.to_vec(),
            size: 1,
            created_at: now() - chrono::Duration::days(30),
            last_used_at: now() - chrono::Duration::days(30),
        };
        let fresh = gradient_entity::build_request_blob::Model {
            id: BuildRequestBlobId::now_v7(),
            last_used_at: now(),
            ..stale.clone()
        };
        let db = mock_db()
            .append_query_results([vec![stale]])
            .append_query_results([vec![fresh]])
            .into_connection();
        let state = state_with_worker_db(tmp.path(), db);
        state
            .nar_storage
            .put_blob(project.into_inner(), &hash, b"payload".to_vec())
            .await
            .unwrap();

        cleanup_unused_build_request_blobs(&state.db())
            .await
            .unwrap();

        assert!(
            state
                .nar_storage
                .get_blob(project.into_inner(), &hash)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn build_request_blob_sweep_disabled_when_ttl_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let nar_storage = NarStore::local(tmp.path()).unwrap();
        let db = empty_db();
        let state = test_server_state(nar_storage, db, |config| {
            config.gc.nar_ttl_hours = 0;
        });

        cleanup_unused_build_request_blobs(&state.db())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn build_request_blob_sweep_skips_malformed_hash() {
        use gradient_entity::ids::{BuildRequestBlobId, ProjectId};

        let tmp = tempfile::tempdir().unwrap();
        let bad = gradient_entity::build_request_blob::Model {
            id: BuildRequestBlobId::now_v7(),
            project: ProjectId::now_v7(),
            hash: vec![1, 2, 3],
            size: 1,
            created_at: now() - chrono::Duration::days(30),
            last_used_at: now() - chrono::Duration::days(30),
        };
        let db = mock_db()
            .append_query_results([vec![bad]])
            .into_connection();
        let state = state_with_worker_db(tmp.path(), db);

        cleanup_unused_build_request_blobs(&state.db())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn upload_session_sweep_deletes_expired_undispatched() {
        let tmp = tempfile::tempdir().unwrap();
        let db = mock_db()
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 3,
            }])
            .into_connection();
        let state = state_with_worker_db(tmp.path(), db);

        cleanup_expired_upload_sessions(&state.db()).await.unwrap();
    }
}
