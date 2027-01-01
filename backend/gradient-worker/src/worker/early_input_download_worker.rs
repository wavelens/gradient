/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use gradient_storage::{DiskSpace, disk_space_of_dir};
use gradient_wire::messages::{BuildSpec, ClientMessage};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;

use crate::nix::gcroots::{GcRootHandle, GcRootKeeper};
use crate::nix::store::LocalNixStore;
use crate::proto::job::JobUpdater;
use crate::proto::prefetch::prefetch_pending_inputs;

const MAX_DISK_SPACE_BYTES: u64 = 20 << 30;
const EARLY_DOWNLOAD_FREE_SPACE: u64 = 20 << 30;

struct EarlyDownloadDiskSpace {
    dirs: [PathBuf; 2],
    free_mib: Arc<Semaphore>,
}

impl EarlyDownloadDiskSpace {
    fn new(dirs: [PathBuf; 2]) -> Self {
        Self {
            dirs,
            free_mib: Arc::new(Semaphore::new((MAX_DISK_SPACE_BYTES >> 20) as usize)),
        }
    }

    async fn reserve_disk_space(&self, bytes: u64) -> Result<Option<OwnedSemaphorePermit>> {
        if bytes > MAX_DISK_SPACE_BYTES {
            return Ok(None);
        }
        let mib = u32::try_from(bytes.div_ceil(1 << 20))?;
        let reserved = Arc::clone(&self.free_mib).acquire_many_owned(mib).await?;
        let dirs = self.dirs.clone();
        let has_space = tokio::task::spawn_blocking(move || -> Result<bool> {
            for dir in &dirs {
                if !leaves_free_space(disk_space_of_dir(dir)?, bytes) {
                    return Ok(false);
                }
            }
            Ok(true)
        })
        .await??;
        Ok(has_space.then_some(reserved))
    }
}

fn leaves_free_space(disk: DiskSpace, bytes: u64) -> bool {
    let kept_free = EARLY_DOWNLOAD_FREE_SPACE.min(disk.total_bytes / 10);
    disk.free_bytes >= bytes.saturating_add(kept_free)
}

struct ProtectedInputs {
    _gc_roots: Vec<GcRootHandle>,
    _disk_space: OwnedSemaphorePermit,
}

/// The worker can download the inputs of builds that wait for other builds, one by one in order.
/// Inputs stay protected from garbage collection until a stop from the server or an end to the
/// connection.
pub(super) struct EarlyInputDownloadWorker {
    downloads: HashMap<String, AbortOnDropHandle<()>>,
    download_turn: Arc<tokio::sync::Mutex<()>>,
    disk_space: Arc<EarlyDownloadDiskSpace>,
}

impl EarlyInputDownloadWorker {
    pub(super) fn new(dirs: [PathBuf; 2]) -> Self {
        Self {
            downloads: HashMap::new(),
            download_turn: Arc::default(),
            disk_space: Arc::new(EarlyDownloadDiskSpace::new(dirs)),
        }
    }

    pub(super) fn start(
        &mut self,
        updater: JobUpdater,
        store: Arc<LocalNixStore>,
        gc_roots: GcRootKeeper,
        build: BuildSpec,
        pending_input_paths: Vec<String>,
    ) {
        let download_id = updater.job_id.clone();
        let download_turn = Arc::clone(&self.download_turn);
        let disk_space = Arc::clone(&self.disk_space);
        #[expect(
            clippy::disallowed_methods,
            reason = "aborted together with its handle"
        )]
        let download = tokio::spawn(async move {
            let turn = download_turn.lock().await;
            let protected = download_and_protect_inputs(
                &updater,
                &store,
                &gc_roots,
                &disk_space,
                &build,
                &pending_input_paths,
            )
            .await;
            drop(turn);
            match protected {
                Ok(Some(_inputs)) => std::future::pending().await,
                Ok(None) => {
                    debug!(build_id = %build.build_id, "too little disk space for an early input download");
                }
                Err(e) => {
                    debug!(build_id = %build.build_id, error = format!("{e:#}"), "early input download failed; the build downloads its inputs itself");
                }
            }
        });
        self.downloads
            .insert(download_id, AbortOnDropHandle::new(download));
    }

    pub(super) fn stop(&mut self, download_id: &str) -> bool {
        self.downloads.remove(download_id).is_some()
    }

    pub(super) fn stop_all(&mut self) {
        self.downloads.clear();
    }
}

async fn download_and_protect_inputs(
    updater: &JobUpdater,
    store: &LocalNixStore,
    gc_roots: &GcRootKeeper,
    disk_space: &EarlyDownloadDiskSpace,
    build: &BuildSpec,
    pending_input_paths: &[String],
) -> Result<Option<ProtectedInputs>> {
    let listed: Vec<String> = build
        .missing_input_paths
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    let present = store.query_valid_paths(&listed).await?;
    let missing_bytes = build
        .missing_input_paths
        .iter()
        .filter(|entry| !present.contains(&entry.path))
        .filter_map(|entry| entry.nar_size)
        .sum();
    let Some(reserved) = disk_space.reserve_disk_space(missing_bytes).await? else {
        return Ok(None);
    };

    let inputs = prefetch_pending_inputs(store, build, updater, pending_input_paths).await?;
    let mut handles = Vec::with_capacity(inputs.len());
    for path in &inputs {
        handles.push(gc_roots.add(path).await);
    }
    let download_id = updater.job_id.clone();
    updater
        .writer
        .send_now(ClientMessage::EarlyInputsDownloaded { download_id })
        .await
        .context("report the early input download")?;
    Ok(Some(ProtectedInputs {
        _gc_roots: handles,
        _disk_space: reserved,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn disk(total_gib: u64, free_gib: u64) -> DiskSpace {
        DiskSpace {
            total_bytes: total_gib * GIB,
            free_bytes: free_gib * GIB,
        }
    }

    #[test]
    fn early_downloads_leave_free_space() {
        assert!(leaves_free_space(disk(1000, 30), 10 * GIB));
        assert!(!leaves_free_space(disk(1000, 29), 10 * GIB));
        assert!(leaves_free_space(disk(50, 15), 10 * GIB));
        assert!(!leaves_free_space(disk(50, 14), 10 * GIB));
    }

    #[tokio::test(start_paused = true)]
    async fn early_downloads_share_one_limit() {
        let dir = std::env::temp_dir();
        let space = EarlyDownloadDiskSpace::new([dir.clone(), dir]);
        let over_limit = space.reserve_disk_space(MAX_DISK_SPACE_BYTES + 1).await;
        assert!(over_limit.unwrap().is_none());

        let all = Arc::clone(&space.free_mib)
            .try_acquire_many_owned(u32::try_from(MAX_DISK_SPACE_BYTES >> 20).unwrap())
            .unwrap();
        let waiting = space.reserve_disk_space(1);
        tokio::pin!(waiting);
        let second = std::time::Duration::from_secs(1);
        assert!(tokio::time::timeout(second, &mut waiting).await.is_err());
        drop(all);
        waiting.await.unwrap();
    }
}
