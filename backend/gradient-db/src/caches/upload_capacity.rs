/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gradient_types::ids::{CacheId, ProjectId};
use sea_orm::ConnectionTrait;

use crate::Wakeups;

use super::capacity::{
    FreeStorageBytesSnapshot, build_upload_refusal_message_for_full_caches,
    read_project_writable_caches_free_bytes,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LimitTarget {
    Instance,
    Cache(CacheId),
}

#[derive(Debug, Default, Clone, Copy)]
struct UploadBytes {
    unfinished: i64,
    stored: i64,
}

#[derive(Debug, Default, Clone)]
struct UploadBytesByLimit(HashMap<LimitTarget, UploadBytes>);

impl UploadBytesByLimit {
    fn of(&self, target: LimitTarget) -> UploadBytes {
        self.0.get(&target).copied().unwrap_or_default()
    }

    fn update(&mut self, targets: &[LimitTarget], change: impl Fn(&mut UploadBytes)) {
        for target in targets {
            change(self.0.entry(*target).or_default());
        }
    }
}

impl FreeStorageBytesSnapshot {
    fn limit_targets(&self) -> Vec<LimitTarget> {
        std::iter::once(LimitTarget::Instance)
            .chain(self.caches.iter().map(|cache| LimitTarget::Cache(cache.id)))
            .collect()
    }

    fn with_free_bytes_changed_by(mut self, change: impl Fn(LimitTarget) -> i64) -> Self {
        self.instance_free = self
            .instance_free
            .saturating_add(change(LimitTarget::Instance));
        for cache in &mut self.caches {
            cache.free = cache
                .free
                .saturating_add(change(LimitTarget::Cache(cache.id)));
        }
        self
    }
}

type ProjectSnapshot = Arc<tokio::sync::Mutex<Option<FreeStorageBytesSnapshot>>>;

#[derive(Debug, Default)]
pub struct UploadCapacity {
    snapshots: Mutex<HashMap<ProjectId, ProjectSnapshot>>,
    upload_bytes: Arc<Mutex<UploadBytesByLimit>>,
}

#[must_use = "the bytes of the upload count as free again after the drop"]
#[derive(Debug)]
pub struct UploadReservation {
    upload_bytes: Arc<Mutex<UploadBytesByLimit>>,
    targets: Vec<LimitTarget>,
    declared: i64,
    is_stored: bool,
}

impl UploadReservation {
    pub fn mark_stored(mut self) {
        self.is_stored = true;
    }
}

impl Drop for UploadReservation {
    fn drop(&mut self) {
        lock(&self.upload_bytes).update(&self.targets, |bytes| {
            bytes.unfinished -= self.declared;
            if self.is_stored {
                bytes.stored = bytes.stored.saturating_add(self.declared);
            }
        });
    }
}

impl UploadCapacity {
    pub async fn reserve_project_upload<C: ConnectionTrait>(
        &self,
        db: &C,
        wake: &Wakeups,
        project: ProjectId,
        instance_limit_gb: u32,
        declared: u64,
    ) -> Result<Result<UploadReservation, String>, sea_orm::DbErr> {
        let snapshot = Arc::clone(lock(&self.snapshots).entry(project).or_default());
        let mut snapshot = snapshot.lock().await;
        let free = match snapshot.take().filter(FreeStorageBytesSnapshot::is_recent) {
            Some(recent) => recent,
            None => {
                let before = lock(&self.upload_bytes).clone();
                let read =
                    read_project_writable_caches_free_bytes(db, project, instance_limit_gb).await?;
                wake.start_cleanup_if_storage_low(read.instance_free, instance_limit_gb);
                read.with_free_bytes_changed_by(|target| before.of(target).stored)
            }
        };
        let free = snapshot.insert(free);
        Ok(self.reserve_from(free, declared).ok_or_else(|| {
            build_upload_refusal_message_for_full_caches(&free.cache_names(), declared)
        }))
    }

    fn reserve_from(
        &self,
        free: &FreeStorageBytesSnapshot,
        declared: u64,
    ) -> Option<UploadReservation> {
        let declared = i64::try_from(declared).ok()?;
        let mut upload_bytes = lock(&self.upload_bytes);
        let has_room = free
            .clone()
            .with_free_bytes_changed_by(|target| {
                let UploadBytes { unfinished, stored } = upload_bytes.of(target);
                -unfinished.saturating_add(stored)
            })
            .has_room_for(declared);
        if !has_room {
            return None;
        }
        let targets = free.limit_targets();
        upload_bytes.update(&targets, |bytes| {
            bytes.unfinished = bytes.unfinished.saturating_add(declared);
        });
        Some(UploadReservation {
            upload_bytes: Arc::clone(&self.upload_bytes),
            targets,
            declared,
            is_stored: false,
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::super::capacity::CacheFreeBytes;
    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn free_bytes_in_cache(id: CacheId, free: u64) -> FreeStorageBytesSnapshot {
        FreeStorageBytesSnapshot {
            taken_at: Instant::now(),
            instance_free: i64::MAX,
            caches: vec![CacheFreeBytes {
                id,
                name: "c".to_owned(),
                free: free as i64,
            }],
        }
    }

    #[test]
    fn uploads_of_two_projects_share_the_limit_of_one_cache() {
        let capacity = UploadCapacity::default();
        let cache = CacheId::now_v7();
        let (one, other) = (
            free_bytes_in_cache(cache, 100 * MIB),
            free_bytes_in_cache(cache, 100 * MIB),
        );
        let _first = capacity.reserve_from(&one, 60 * MIB).unwrap();
        assert!(capacity.reserve_from(&other, 60 * MIB).is_none());
        let elsewhere = free_bytes_in_cache(CacheId::now_v7(), 100 * MIB);
        assert!(capacity.reserve_from(&elsewhere, 60 * MIB).is_some());
    }

    #[test]
    fn only_a_stored_upload_keeps_its_bytes_reserved() {
        let capacity = UploadCapacity::default();
        let free = free_bytes_in_cache(CacheId::now_v7(), 100 * MIB);
        drop(capacity.reserve_from(&free, 60 * MIB).unwrap());
        capacity
            .reserve_from(&free, 60 * MIB)
            .unwrap()
            .mark_stored();
        assert!(capacity.reserve_from(&free, 60 * MIB).is_none());
    }

    #[test]
    fn an_impossible_size_is_refused_without_any_limit() {
        let capacity = UploadCapacity::default();
        let free = free_bytes_in_cache(CacheId::now_v7(), i64::MAX as u64);
        assert!(capacity.reserve_from(&free, u64::MAX).is_none());
        assert!(capacity.reserve_from(&free, i64::MAX as u64).is_none());
        assert!(capacity.reserve_from(&free, 60 * MIB).is_some());
    }

    #[tokio::test]
    async fn a_stored_upload_is_counted_once_after_the_next_database_read() {
        use crate::rows::insert;
        use gradient_entity::ids::ProjectCacheId;
        use gradient_entity::project_cache::CacheSubscriptionMode;
        use gradient_entity::{cache, project, project_cache, user};
        use gradient_fixtures::rows;

        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        insert::<user::Entity, _>(&connection, rows::user())
            .await
            .unwrap();
        let cache = insert::<cache::Entity, _>(
            &connection,
            cache::Model {
                max_storage_gb: 1,
                ..rows::cache_with_id(CacheId::now_v7(), "c", rows::user().id)
            },
        )
        .await
        .unwrap();
        let project = insert::<project::Entity, _>(&connection, rows::project())
            .await
            .unwrap()
            .id;
        insert::<project_cache::Entity, _>(
            &connection,
            rows::project_cache_link(
                ProjectCacheId::now_v7(),
                project,
                cache.id,
                CacheSubscriptionMode::ReadWrite,
            ),
        )
        .await
        .unwrap();
        let capacity = UploadCapacity::default();
        let wake = Wakeups::default();
        let reserve = || capacity.reserve_project_upload(&connection, &wake, project, 0, 600 * MIB);

        reserve().await.unwrap().unwrap().mark_stored();
        assert!(reserve().await.unwrap().is_err());
        lock(&capacity.snapshots).clear();
        assert!(reserve().await.unwrap().is_ok());
        db.finish().await;
    }
}
