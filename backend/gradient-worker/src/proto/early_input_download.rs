/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use anyhow::{Context, Result, ensure};
use gradient_storage::{DiskSpace, disk_space_of_dir};
use gradient_util::sync::Mutex;
use gradient_wire::messages::CachedPath;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::nix::gcroots::{GcRootHandle, GcRootKeeper};
use crate::nix::store::LocalNixStore;

const MAX_DISK_SPACE_BYTES: u64 = 20 << 30;
const EARLY_DOWNLOAD_FREE_SPACE: u64 = 20 << 30;

struct CountedBytes {
    total: Arc<AtomicU64>,
    bytes: u64,
}

impl CountedBytes {
    fn new(total: &Arc<AtomicU64>, bytes: u64) -> Self {
        total.fetch_add(bytes, Ordering::SeqCst);
        Self {
            total: Arc::clone(total),
            bytes,
        }
    }
}

impl Drop for CountedBytes {
    fn drop(&mut self) {
        self.total.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

struct PendingImportSpace {
    disk_space: OwnedSemaphorePermit,
    _reserved_bytes: CountedBytes,
}

struct ProtectedStorePath {
    _gc_root: GcRootHandle,
    _disk_space: Option<OwnedSemaphorePermit>,
}

pub(crate) struct EarlyDownloadDiskSpace {
    dirs: [PathBuf; 2],
    free_kib: Arc<Semaphore>,
    reserved_bytes: Arc<AtomicU64>,
    weak_protected_paths_by_store_path: Mutex<HashMap<String, Weak<ProtectedStorePath>>>,
}

impl EarlyDownloadDiskSpace {
    pub(crate) fn new(dirs: [PathBuf; 2]) -> Self {
        Self {
            dirs,
            free_kib: Arc::new(Semaphore::new((MAX_DISK_SPACE_BYTES >> 10) as usize)),
            reserved_bytes: Arc::default(),
            weak_protected_paths_by_store_path: Mutex::default(),
        }
    }

    async fn reserve(&self, bytes: u64) -> Result<PendingImportSpace> {
        let kib = u32::try_from(bytes.div_ceil(1 << 10))?;
        let disk_space = Arc::clone(&self.free_kib).acquire_many_owned(kib).await?;
        let space = PendingImportSpace {
            disk_space,
            _reserved_bytes: CountedBytes::new(&self.reserved_bytes, bytes),
        };
        let reserved_bytes = self.reserved_bytes.load(Ordering::SeqCst);
        let dirs = self.dirs.clone();
        tokio::task::spawn_blocking(move || {
            for dir in &dirs {
                ensure!(
                    leaves_free_space(disk_space_of_dir(dir)?, reserved_bytes),
                    "{} doesn't have enough free space for an early input download.",
                    dir.display()
                );
            }
            Ok(())
        })
        .await??;
        Ok(space)
    }

    async fn protect(
        &self,
        gc_roots: &GcRootKeeper,
        store_path: &str,
        disk_space: Option<OwnedSemaphorePermit>,
    ) -> Arc<ProtectedStorePath> {
        let shared = self
            .weak_protected_paths_by_store_path
            .lock()
            .get(store_path)
            .and_then(Weak::upgrade);
        if let Some(shared) = shared {
            return shared;
        }
        let protected = Arc::new(ProtectedStorePath {
            _gc_root: gc_roots.add(store_path).await,
            _disk_space: disk_space,
        });
        let mut by_store_path = self.weak_protected_paths_by_store_path.lock();
        by_store_path.retain(|_, path| path.strong_count() > 0);
        by_store_path.insert(store_path.to_owned(), Arc::downgrade(&protected));
        protected
    }
}

fn leaves_free_space(disk: DiskSpace, reserved_bytes: u64) -> bool {
    let kept_free = EARLY_DOWNLOAD_FREE_SPACE.min(disk.total_bytes / 10);
    disk.free_bytes >= reserved_bytes.saturating_add(kept_free)
}

#[derive(Default)]
struct DownloadState {
    requested_bytes: u64,
    pending_imports: HashMap<String, PendingImportSpace>,
    protected: HashMap<String, Arc<ProtectedStorePath>>,
}

pub(crate) struct EarlyInputDownload {
    disk_space: Arc<EarlyDownloadDiskSpace>,
    gc_roots: GcRootKeeper,
    state: Mutex<DownloadState>,
}

impl EarlyInputDownload {
    pub(crate) fn new(disk_space: Arc<EarlyDownloadDiskSpace>, gc_roots: GcRootKeeper) -> Self {
        Self {
            disk_space,
            gc_roots,
            state: Mutex::default(),
        }
    }

    pub(super) async fn reserve_download_space(&self, entry: &CachedPath) -> Result<()> {
        let path = &entry.path;
        let bytes = entry
            .nar_size
            .with_context(|| format!("The cache reports no NAR size for {path}."))?;
        {
            let mut state = self.state.lock();
            if state.pending_imports.contains_key(path) {
                return Ok(());
            }
            let requested_bytes = state.requested_bytes.saturating_add(bytes);
            ensure!(
                requested_bytes <= MAX_DISK_SPACE_BYTES,
                "The early input download needs more disk space than the limit for all early downloads."
            );
            state.requested_bytes = requested_bytes;
        }
        let space = self.disk_space.reserve(bytes).await?;
        self.state
            .lock()
            .pending_imports
            .insert(path.clone(), space);
        Ok(())
    }

    pub(super) async fn keep_store_path_as_gc_root(&self, store_path: &str) {
        let Some(space) = self.state.lock().pending_imports.remove(store_path) else {
            return;
        };
        self.protect(store_path, Some(space.disk_space)).await;
    }

    pub(super) async fn root_existing_inputs(
        &self,
        store: &LocalNixStore,
        inputs: HashSet<String>,
    ) -> Result<()> {
        let unprotected: Vec<String> = {
            let state = self.state.lock();
            inputs
                .into_iter()
                .filter(|path| !state.protected.contains_key(path))
                .collect()
        };
        for path in store.query_valid_paths(&unprotected).await? {
            self.protect(&path, None).await;
        }
        Ok(())
    }

    pub(crate) fn drop_unimported_reservations(&self) {
        self.state.lock().pending_imports.clear();
    }

    async fn protect(&self, store_path: &str, disk_space: Option<OwnedSemaphorePermit>) {
        let protected = self
            .disk_space
            .protect(&self.gc_roots, store_path, disk_space)
            .await;
        self.state
            .lock()
            .protected
            .insert(store_path.to_owned(), protected);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use super::*;
    use crate::proto::prefetch::multi_nar_tests::{
        B_OUT, C_OUT, SMALL, drv_file, make_nar_with_cache_metadata, start_fake_daemon_and_updater,
        store_path,
    };
    use crate::proto::prefetch::prefetch_pending_inputs;

    const GIB: u64 = 1 << 30;
    const LIBC: &str = "/nix/store/aaaa-libc";
    const TOOL: &str = "/nix/store/bbbb-tool";

    fn disk(total_gib: u64, free_gib: u64) -> DiskSpace {
        DiskSpace {
            total_bytes: total_gib * GIB,
            free_bytes: free_gib * GIB,
        }
    }

    fn disk_space_of_temp_dir() -> Arc<EarlyDownloadDiskSpace> {
        let dirs = std::array::from_fn(|_| std::env::temp_dir());
        Arc::new(EarlyDownloadDiskSpace::new(dirs))
    }

    fn download(space: &Arc<EarlyDownloadDiskSpace>) -> EarlyInputDownload {
        let store = LocalNixStore::connect_at("/var/empty/gradient-nonexistent.sock", 1).unwrap();
        EarlyInputDownload::new(Arc::clone(space), GcRootKeeper::new("", Arc::new(store)))
    }

    pub(crate) fn download_without_store() -> Arc<EarlyInputDownload> {
        Arc::new(download(&disk_space_of_temp_dir()))
    }

    fn entry(path: &str, nar_size: Option<u64>) -> CachedPath {
        CachedPath {
            path: path.to_owned(),
            cached: true,
            file_size: None,
            nar_size,
            url: None,
            nar_hash: None,
            file_hash: None,
            references: None,
            signatures: None,
            deriver: None,
            ca: None,
        }
    }

    fn free_kib(space: &EarlyDownloadDiskSpace) -> u64 {
        space.free_kib.available_permits() as u64
    }

    #[test]
    fn early_downloads_leave_free_space() {
        assert!(leaves_free_space(disk(1000, 30), 10 * GIB));
        assert!(!leaves_free_space(disk(1000, 29), 10 * GIB));
        assert!(leaves_free_space(disk(50, 15), 10 * GIB));
        assert!(!leaves_free_space(disk(50, 14), 10 * GIB));
    }

    #[tokio::test]
    async fn a_path_over_the_limit_or_of_unknown_size_is_refused() {
        let space = disk_space_of_temp_dir();
        let download = download(&space);
        let too_large = entry(LIBC, Some(MAX_DISK_SPACE_BYTES + 1));
        assert!(download.reserve_download_space(&too_large).await.is_err());
        let unknown = entry(LIBC, None);
        assert!(download.reserve_download_space(&unknown).await.is_err());
        assert_eq!(free_kib(&space), MAX_DISK_SPACE_BYTES >> 10);
    }

    #[tokio::test]
    async fn bytes_of_running_downloads_count_against_the_free_space() {
        let space = EarlyDownloadDiskSpace::new(std::array::from_fn(|_| std::env::temp_dir()));
        let _written_later = CountedBytes::new(&space.reserved_bytes, u64::MAX / 2);
        assert!(space.reserve(1).await.is_err());
        assert_eq!(
            space.reserved_bytes.load(Ordering::SeqCst),
            u64::MAX / 2,
            "a refused reservation counts no longer"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn early_downloads_share_one_limit() {
        let space = disk_space_of_temp_dir();
        let all = Arc::clone(&space.free_kib)
            .try_acquire_many_owned(u32::try_from(MAX_DISK_SPACE_BYTES >> 10).unwrap())
            .unwrap();
        let waiting = space.reserve(1);
        tokio::pin!(waiting);
        let second = Duration::from_secs(1);
        assert!(tokio::time::timeout(second, &mut waiting).await.is_err());
        drop(all);
        waiting.await.unwrap();
    }

    #[tokio::test]
    async fn an_imported_path_keeps_its_space_until_no_download_needs_it() {
        let space = disk_space_of_temp_dir();
        let (first, second) = (download(&space), download(&space));
        let limit = free_kib(&space);

        let libc = entry(LIBC, Some(2048));
        first.reserve_download_space(&libc).await.unwrap();
        first.reserve_download_space(&libc).await.unwrap();
        let tool = entry(TOOL, Some(1024));
        first.reserve_download_space(&tool).await.unwrap();
        assert_eq!(free_kib(&space), limit - 3);

        first.keep_store_path_as_gc_root(LIBC).await;
        assert_eq!(space.reserved_bytes.load(Ordering::SeqCst), 1024);
        first.drop_unimported_reservations();
        assert_eq!(space.reserved_bytes.load(Ordering::SeqCst), 0);
        assert_eq!(free_kib(&space), limit - 2, "only the imported path stays");

        second.protect(LIBC, None).await;
        drop(first);
        assert_eq!(free_kib(&space), limit - 2, "the second download needs it");
        drop(second);
        assert_eq!(free_kib(&space), limit);
    }

    #[tokio::test]
    async fn inputs_are_protected_one_by_one_even_if_a_later_one_fails() {
        let present = store_path('5', "present");
        let first = make_nar_with_cache_metadata(B_OUT, SMALL);
        let (mut broken, nar) = make_nar_with_cache_metadata(C_OUT, SMALL);
        broken.references = Some(vec![B_OUT.to_owned()]);
        broken.nar_hash = first.0.nar_hash.clone();
        broken.nar_size = Some(1);
        let sources = [present.as_str(), B_OUT, C_OUT];
        let target = drv_file("target", &store_path('9', "target"), &[], &sources);
        let task = gradient_wire::messages::BuildSpec {
            build_id: "build-1".to_owned(),
            drv_path: target.path,
            drv_bytes: Some(target.drv_bytes),
            missing_input_paths: vec![first.0.clone(), broken.clone()],
            ..Default::default()
        };
        let entries = vec![first, (broken, nar)];
        let version = *gradient_wire::PROTO_VERSIONS.end();
        let fixture = start_fake_daemon_and_updater(version, entries).await;
        fixture.mark_store_path_valid(&present);
        let space = disk_space_of_temp_dir();
        let limit = free_kib(&space);
        let download = Arc::new(download(&space));
        let updater = fixture
            .updater
            .with_early_input_download(Arc::clone(&download));

        let result = prefetch_pending_inputs(&fixture.store, &task, &updater, &download, &[]).await;
        download.drop_unimported_reservations();

        assert!(result.is_err());
        let protected: HashSet<String> = download.state.lock().protected.keys().cloned().collect();
        assert_eq!(protected, HashSet::from([present, B_OUT.to_owned()]));
        assert!(free_kib(&space) < limit, "the imported input takes space");
        drop((download, updater));
        assert_eq!(free_kib(&space), limit);
    }
}
