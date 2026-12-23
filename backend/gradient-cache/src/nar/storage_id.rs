/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result, bail};
use gradient_db::DbContext;
use gradient_entity::nar_storage_id::{ActiveModel, Entity as ENarStorageId, ROW_ID};
use gradient_storage::NarStore;
use gradient_types::*;
use sea_orm::{
    ActiveValue::Set, EntityTrait, QueryOrder, QuerySelect, TransactionTrait, TryInsertResult,
};
use uuid::Uuid;

const NEWEST_FILES_CHECKED_BEFORE_CLEANUP: u64 = 100;

pub(crate) async fn ensure_storage_id(db: &DbContext) -> Result<()> {
    let nar_storage = &db.storage.nar_storage;
    let file = nar_storage.id_file_path();
    let found = nar_storage.read_id_file().await?;
    let recorded = ENarStorageId::find_by_id(ROW_ID)
        .one(&db.worker_db)
        .await
        .context("read the recorded NAR storage id")?;

    match (recorded, found) {
        (Some(recorded), Some(found)) if recorded.storage_id == found => Ok(()),
        (Some(recorded), Some(found)) => {
            let expected = recorded.storage_id;
            bail!(
                "The NAR storage id is {found}, but this database recorded the id {expected}. The settings can point at the storage of a different server. Cleanup deletes nothing. When storage and database belong together, write {expected} to the file {file}."
            )
        }
        (Some(recorded), None) => {
            let expected = recorded.storage_id;
            bail!(
                "The NAR storage has no id file, but this database recorded the id {expected}. Mount the storage volume or fix the storage settings. Cleanup deletes nothing until then. Write {expected} to the file {file} if the stored files are lost for good."
            )
        }
        (None, found) => {
            let id = choose_unrecorded_storage_id(db, nar_storage, found).await?;
            write_id(db, id, found.is_none()).await
        }
    }
}

async fn choose_unrecorded_storage_id(
    db: &DbContext,
    nar_storage: &NarStore,
    found: Option<Uuid>,
) -> Result<Uuid> {
    let file = nar_storage.id_file_path();
    let stored_paths = ECachedPath::find()
        .order_by_desc(CCachedPath::Id)
        .limit(NEWEST_FILES_CHECKED_BEFORE_CLEANUP)
        .all(&db.worker_db)
        .await
        .context("read the newest cached_path rows")?;
    match found {
        Some(found) if stored_paths.is_empty() => bail!(
            "The NAR storage id is {found}, but this database lists no stored files. The storage probably belongs to another server. Cleanup deletes nothing. Delete the file {file} if this server takes over the storage."
        ),
        Some(found) => Ok(found),
        None => {
            for path in &stored_paths {
                if nar_storage.exists(&path.nar_object_storage_key).await? {
                    return Ok(Uuid::now_v7());
                }
            }
            if !stored_paths.is_empty() {
                let checked = stored_paths.len();
                bail!(
                    "The database lists stored NAR files, but none of the {checked} checked files exist in the NAR storage. Mount the storage volume or fix the storage settings. Cleanup deletes nothing until then. Write any UUID to the file {file} if the stored files are lost for good."
                );
            }
            Ok(Uuid::now_v7())
        }
    }
}

async fn write_id(db: &DbContext, id: Uuid, write_file: bool) -> Result<()> {
    let tx = db.worker_db.begin().await?;
    let inserted = ENarStorageId::insert(ActiveModel {
        id: Set(ROW_ID),
        storage_id: Set(id),
    })
    .on_conflict_do_nothing()
    .exec_without_returning(&tx)
    .await
    .context("record the NAR storage id")?;
    if write_file && matches!(inserted, TryInsertResult::Inserted(1)) {
        db.storage.nar_storage.write_id_file(id).await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_server_state;
    use gradient_core::ServerState;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::shape;
    use std::path::Path;
    use std::sync::Arc;

    const HASH: &str = "a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0";

    fn state(base: &Path, db: &TestDatabase) -> Arc<ServerState> {
        test_server_state(NarStore::local(base).unwrap(), db.connection(), |_| {})
    }

    async fn database_with_stored_path() -> TestDatabase {
        shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path(HASH, "hello")
            .into_database()
            .await
    }

    #[tokio::test]
    async fn an_unmounted_storage_volume_stops_cleanup() {
        let db = database_with_stored_path().await;
        let mounted = tempfile::tempdir().unwrap();
        let state_with_volume = state(mounted.path(), &db);
        state_with_volume
            .nar_storage
            .put(&format!("{HASH}-abc"), b"nar".to_vec())
            .await
            .unwrap();

        ensure_storage_id(&state_with_volume.db()).await.unwrap();
        ensure_storage_id(&state_with_volume.db()).await.unwrap();

        let empty = tempfile::tempdir().unwrap();
        let error = ensure_storage_id(&state(empty.path(), &db).db())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no id file"), "{error}");
        drop(state_with_volume);
        db.finish().await;
    }

    #[tokio::test]
    async fn the_first_cleanup_needs_one_of_the_stored_files() {
        let db = database_with_stored_path().await;
        let empty = tempfile::tempdir().unwrap();

        let error = ensure_storage_id(&state(empty.path(), &db).db())
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("none of the 1 checked"),
            "{error}"
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn the_storage_of_another_server_stops_cleanup() {
        let volume = tempfile::tempdir().unwrap();
        let owner = TestDatabase::create().await;
        ensure_storage_id(&state(volume.path(), &owner).db())
            .await
            .unwrap();

        let empty_database = TestDatabase::create().await;
        let error = ensure_storage_id(&state(volume.path(), &empty_database).db())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("another server"), "{error}");

        let other_volume = tempfile::tempdir().unwrap();
        ensure_storage_id(&state(other_volume.path(), &empty_database).db())
            .await
            .unwrap();
        let error = ensure_storage_id(&state(volume.path(), &empty_database).db())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("different server"), "{error}");
        owner.finish().await;
        empty_database.finish().await;
    }
}
