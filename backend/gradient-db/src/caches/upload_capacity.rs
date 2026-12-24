/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gradient_types::MCache;
use gradient_types::ids::{CacheId, ProjectId, UserId};
use sea_orm::ConnectionTrait;

use crate::Wakeups;

use super::capacity::{
    FREE_BYTES_SNAPSHOT_MAX_AGE, STORAGE_HEADROOM_BYTES, UPLOAD_STORAGE_LIMIT_ERROR,
    build_upload_refusal_message_for_full_caches, instance_used_bytes, limit_to_bytes,
    project_writable_caches, sum_file_sizes_for_cache, sum_user_file_bytes,
};

const FREE_BYTES_MIN_AGE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
pub struct StorageLimits {
    pub instance_gb: u32,
    pub user_gb: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UploadRefusalReason {
    #[error("{UPLOAD_STORAGE_LIMIT_ERROR}")]
    UserLimitReached,
    #[error("{0}")]
    CachesFull(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LimitTarget {
    Instance,
    Cache(CacheId),
    User(UserId),
}

#[derive(Debug, Default, Clone, Copy)]
struct UploadBytes {
    unfinished: i64,
    stored: i64,
}

type UploadBytesByLimit = HashMap<LimitTarget, UploadBytes>;

#[derive(Debug, Clone, Copy)]
struct StorageUsageSnapshot {
    read_at: Instant,
    bytes: i64,
    stored_uploads_before: i64,
}

#[derive(Debug, Clone, Copy)]
struct CheckedLimit {
    target: LimitTarget,
    limit: i64,
    required: i64,
}

impl CheckedLimit {
    fn has_room(&self, usage: StorageUsageSnapshot, uploads: &UploadBytesByLimit) -> bool {
        let UploadBytes { unfinished, stored } =
            uploads.get(&self.target).copied().unwrap_or_default();
        let since_read = unfinished
            .saturating_add(stored)
            .saturating_sub(usage.stored_uploads_before);
        let free = self
            .limit
            .saturating_sub(usage.bytes)
            .saturating_sub(since_read);
        free >= self.required
    }
}

#[derive(Debug, Default)]
pub struct UploadCapacity {
    usage: Mutex<HashMap<LimitTarget, Arc<tokio::sync::Mutex<Option<StorageUsageSnapshot>>>>>,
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
        let mut uploads = lock(&self.upload_bytes);
        for target in &self.targets {
            let bytes = uploads.entry(*target).or_default();
            bytes.unfinished -= self.declared;
            if self.is_stored {
                bytes.stored = bytes.stored.saturating_add(self.declared);
            }
        }
    }
}

impl UploadCapacity {
    pub async fn reserve_project_upload<C: ConnectionTrait>(
        &self,
        db: &C,
        wake: &Wakeups,
        limits: StorageLimits,
        project: ProjectId,
        user: Option<UserId>,
        declared: u64,
    ) -> Result<Result<UploadReservation, UploadRefusalReason>, sea_orm::DbErr> {
        let caches = project_writable_caches(db, project).await?;
        self.reserve_upload(db, wake, limits, &caches, user, declared)
            .await
    }

    pub async fn reserve_upload<C: ConnectionTrait>(
        &self,
        db: &C,
        wake: &Wakeups,
        limits: StorageLimits,
        caches: &[MCache],
        user: Option<UserId>,
        declared: u64,
    ) -> Result<Result<UploadReservation, UploadRefusalReason>, sea_orm::DbErr> {
        let caches_full = || {
            let names: Vec<String> = caches.iter().map(|cache| cache.name.clone()).collect();
            UploadRefusalReason::CachesFull(build_upload_refusal_message_for_full_caches(
                &names, declared,
            ))
        };
        let Some((bytes, with_headroom)) = i64::try_from(declared)
            .ok()
            .and_then(|bytes| Some((bytes, bytes.checked_add(STORAGE_HEADROOM_BYTES)?)))
        else {
            return Ok(Err(caches_full()));
        };

        let user_target = user.map(LimitTarget::User);
        let user_usage = match user_target {
            Some(target) => {
                let limit_gb = i64::from(limits.user_gb);
                self.read_usage(db, target, limit_gb, bytes.max(1)).await?
            }
            None => None,
        };
        let instance_gb = i64::from(limits.instance_gb);
        let instance_usage = self
            .read_usage(db, LimitTarget::Instance, instance_gb, with_headroom)
            .await?;
        if let Some((checked, usage)) = instance_usage {
            wake.start_cleanup_if_storage_low(
                checked.limit.saturating_sub(usage.bytes),
                limits.instance_gb,
            );
        }
        let mut cache_usages = Vec::with_capacity(caches.len());
        for cache in caches {
            let target = LimitTarget::Cache(cache.id);
            let limit_gb = i64::from(cache.max_storage_gb);
            cache_usages.push(self.read_usage(db, target, limit_gb, with_headroom).await?);
        }

        let mut uploads = lock(&self.upload_bytes);
        let has_room = |usage: &Option<(CheckedLimit, StorageUsageSnapshot)>| {
            usage.is_none_or(|(checked, usage)| checked.has_room(usage, &uploads))
        };
        if !has_room(&user_usage) {
            return Ok(Err(UploadRefusalReason::UserLimitReached));
        }
        let any_cache_has_room = caches.is_empty() || cache_usages.iter().any(has_room);
        if !has_room(&instance_usage) || !any_cache_has_room {
            return Ok(Err(caches_full()));
        }

        let targets: Vec<LimitTarget> = user_target
            .into_iter()
            .chain([LimitTarget::Instance])
            .chain(caches.iter().map(|cache| LimitTarget::Cache(cache.id)))
            .collect();
        for target in &targets {
            let reserved = uploads.entry(*target).or_default();
            reserved.unfinished = reserved.unfinished.saturating_add(bytes);
        }
        Ok(Ok(UploadReservation {
            upload_bytes: Arc::clone(&self.upload_bytes),
            targets,
            declared: bytes,
            is_stored: false,
        }))
    }

    async fn read_usage<C: ConnectionTrait>(
        &self,
        db: &C,
        target: LimitTarget,
        limit_gb: i64,
        required: i64,
    ) -> Result<Option<(CheckedLimit, StorageUsageSnapshot)>, sea_orm::DbErr> {
        let Some(limit) = limit_to_bytes(limit_gb) else {
            return Ok(None);
        };
        let checked = CheckedLimit {
            target,
            limit,
            required,
        };
        let last_read = Arc::clone(lock(&self.usage).entry(target).or_default());
        let mut last_read = last_read.lock().await;
        if let Some(usage) = *last_read {
            let max_age = if checked.has_room(usage, &lock(&self.upload_bytes)) {
                FREE_BYTES_SNAPSHOT_MAX_AGE
            } else {
                FREE_BYTES_MIN_AGE
            };
            if usage.read_at.elapsed() < max_age {
                return Ok(Some((checked, usage)));
            }
        }

        let read_at = Instant::now();
        let stored_uploads_before = lock(&self.upload_bytes)
            .get(&target)
            .map_or(0, |uploads| uploads.stored);
        let bytes = match target {
            LimitTarget::Instance => instance_used_bytes(db).await?,
            LimitTarget::Cache(cache) => sum_file_sizes_for_cache(db, cache).await?,
            LimitTarget::User(user) => sum_user_file_bytes(db, user).await?,
        };
        let usage = last_read.insert(StorageUsageSnapshot {
            read_at,
            bytes,
            stored_uploads_before,
        });
        Ok(Some((checked, *usage)))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::rows;
    use sea_orm::DatabaseConnection;

    const MIB: u64 = 1024 * 1024;
    const NO_LIMITS: StorageLimits = StorageLimits {
        instance_gb: 0,
        user_gb: 0,
    };

    fn one_gb_cache() -> MCache {
        MCache {
            max_storage_gb: 1,
            ..rows::cache_with_id(CacheId::now_v7(), "c", rows::user().id)
        }
    }

    struct Uploads {
        db: DatabaseConnection,
        wake: Wakeups,
        capacity: UploadCapacity,
    }

    impl Uploads {
        fn new(db: DatabaseConnection) -> Self {
            Self {
                db,
                wake: Wakeups::default(),
                capacity: UploadCapacity::default(),
            }
        }

        async fn reserve(
            &self,
            limits: StorageLimits,
            caches: &[MCache],
            bytes: u64,
        ) -> Result<UploadReservation, UploadRefusalReason> {
            let user = Some(rows::user().id);
            self.capacity
                .reserve_upload(&self.db, &self.wake, limits, caches, user, bytes)
                .await
                .unwrap()
        }

        async fn change_usage(
            &self,
            target: LimitTarget,
            change: impl FnOnce(&mut StorageUsageSnapshot),
        ) -> StorageUsageSnapshot {
            let usage = Arc::clone(&lock(&self.capacity.usage)[&target]);
            let mut usage = usage.lock().await;
            let usage = usage.as_mut().unwrap();
            change(usage);
            *usage
        }
    }

    #[tokio::test]
    async fn unfinished_uploads_share_the_limit_of_one_cache() {
        let db = TestDatabase::create().await;
        let uploads = Uploads::new(db.connection());
        let (cache, elsewhere) = (one_gb_cache(), one_gb_cache());

        let first = uploads.reserve(NO_LIMITS, std::slice::from_ref(&cache), 600 * MIB);
        let first = first.await.unwrap();
        assert!(matches!(
            uploads
                .reserve(NO_LIMITS, std::slice::from_ref(&cache), 600 * MIB)
                .await,
            Err(UploadRefusalReason::CachesFull(_))
        ));
        let both = [cache.clone(), elsewhere];
        assert!(uploads.reserve(NO_LIMITS, &both, 600 * MIB).await.is_ok());

        drop(first);
        assert!(
            uploads
                .reserve(NO_LIMITS, &[cache], 600 * MIB)
                .await
                .is_ok()
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn uploads_of_one_user_share_the_limit_per_user() {
        let db = TestDatabase::create().await;
        let uploads = Uploads::new(db.connection());
        let limits = StorageLimits {
            instance_gb: 0,
            user_gb: 1,
        };

        let _first = uploads.reserve(limits, &[], 600 * MIB).await.unwrap();
        assert_eq!(
            uploads.reserve(limits, &[], 600 * MIB).await.unwrap_err(),
            UploadRefusalReason::UserLimitReached
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn an_impossible_size_is_refused_without_any_limit() {
        let uploads = Uploads::new(gradient_fixtures::mock::mock_db().into_connection());
        for impossible in [u64::MAX, i64::MAX as u64] {
            assert!(uploads.reserve(NO_LIMITS, &[], impossible).await.is_err());
        }
        assert!(uploads.reserve(NO_LIMITS, &[], 60 * MIB).await.is_ok());
    }

    #[tokio::test]
    async fn a_stored_upload_is_counted_once_after_the_next_database_read() {
        let db = TestDatabase::create().await;
        let uploads = Uploads::new(db.connection());
        let caches = [one_gb_cache()];
        let target = LimitTarget::Cache(caches[0].id);
        let expired = |max_age: Duration| {
            Instant::now()
                .checked_sub(max_age + Duration::from_secs(1))
                .unwrap()
        };

        let first = uploads.reserve(NO_LIMITS, &caches, 600 * MIB).await;
        first.unwrap().mark_stored();
        assert!(
            uploads
                .reserve(NO_LIMITS, &caches, 600 * MIB)
                .await
                .is_err()
        );

        let read_at = expired(FREE_BYTES_MIN_AGE);
        uploads
            .change_usage(target, |usage| usage.read_at = read_at)
            .await;
        assert!(uploads.reserve(NO_LIMITS, &caches, 100 * MIB).await.is_ok());
        assert_eq!(uploads.change_usage(target, |_| ()).await.read_at, read_at);

        assert!(uploads.reserve(NO_LIMITS, &caches, 600 * MIB).await.is_ok());
        assert!(uploads.change_usage(target, |_| ()).await.read_at > read_at);
        db.finish().await;
    }
}
