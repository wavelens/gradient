/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::fs::{File, OpenOptions, Permissions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tracing::warn;

const MAX_FOLDER_AGE: Duration = Duration::from_secs(10 * 60);

const DERIVATION_FOLDER_PREFIX: &str = "gradient-derivations-";

#[async_trait]
pub trait FolderGcRootHolder: std::fmt::Debug + Send + Sync {
    async fn create_gc_roots_for_new_derivations(&self, folder: &Path);
}

/// An in-RAM folder for `.drv` files of the evaluation process. Other workers recognize the folder
/// as in use through a file lock. Deleting many files can take a long time. The deletion can run on
/// a thread for blocking work.
#[derive(Debug)]
pub struct PendingDerivationFolder {
    locked_folder: Option<LockedFolder>,
    pub(super) created_at: Instant,
    closed_to_new_evaluations: AtomicBool,
    gc_roots: OnceLock<Arc<dyn FolderGcRootHolder>>,
}

#[derive(Debug)]
struct LockedFolder {
    path: PathBuf,
    _lock_file: File,
}

impl PendingDerivationFolder {
    pub fn create_locked([ram, temporary]: &[PathBuf; 2]) -> Option<Self> {
        Self::create_locked_folder(ram)
            .or_else(|error| {
                warn!(
                    folder = %ram.display(),
                    %error,
                    "Cannot create a folder for derivation files in RAM. Evaluators use the temporary folder instead."
                );
                Self::create_locked_folder(temporary)
            })
            .inspect_err(|error| {
                warn!(
                    folder = %temporary.display(),
                    %error,
                    "Cannot create a folder for derivation files. The evaluator can write them to the Nix store instead."
                );
            })
            .ok()
    }

    fn create_locked_folder(parent: &Path) -> std::io::Result<Self> {
        // Another worker can start and delete the new folder before the lock. Retry with another
        // folder in that case.
        loop {
            let temp_dir = tempfile::Builder::new()
                .prefix(DERIVATION_FOLDER_PREFIX)
                .permissions(Permissions::from_mode(0o700))
                .tempdir_in(parent)?;
            match try_lock_folder(temp_dir.path()) {
                Ok(Some(lock_file)) if temp_dir.path().exists() => {
                    return Ok(Self {
                        locked_folder: Some(LockedFolder {
                            path: temp_dir.keep(),
                            _lock_file: lock_file,
                        }),
                        created_at: Instant::now(),
                        closed_to_new_evaluations: AtomicBool::new(false),
                        gc_roots: OnceLock::new(),
                    });
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self
            .locked_folder
            .as_ref()
            .expect("the folder is taken only by Drop")
            .path
    }

    pub fn set_gc_roots_source(&self, gc_roots: Arc<dyn FolderGcRootHolder>) {
        let _ = self.gc_roots.set(gc_roots);
    }

    pub async fn create_gc_roots(&self) {
        if let Some(gc_roots) = self.gc_roots.get() {
            gc_roots
                .create_gc_roots_for_new_derivations(self.path())
                .await;
        }
    }

    pub fn close_to_new_evaluations(&self) {
        self.closed_to_new_evaluations
            .store(true, Ordering::Relaxed);
    }

    pub fn needs_replacement(&self) -> bool {
        self.closed_to_new_evaluations.load(Ordering::Relaxed)
            || self.created_at.elapsed() >= MAX_FOLDER_AGE
    }
}

impl Drop for PendingDerivationFolder {
    fn drop(&mut self) {
        let locked_folder = self.locked_folder.take();
        let gc_roots = self.gc_roots.take();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(move || {
                drop(locked_folder);
                drop(gc_roots);
            });
        }
    }
}

#[derive(Debug)]
pub(super) struct EvaluatorDerivationFolder(pub(super) Arc<PendingDerivationFolder>);

impl Drop for EvaluatorDerivationFolder {
    fn drop(&mut self) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let folder = Arc::clone(&self.0);
            runtime.spawn(async move { folder.create_gc_roots().await });
        }
    }
}

impl Drop for LockedFolder {
    fn drop(&mut self) {
        remove_folder_retry(&self.path);
    }
}

pub(super) fn new_folder_directories() -> [PathBuf; 2] {
    [PathBuf::from("/dev/shm"), std::env::temp_dir()]
}

pub fn remove_unused_folders() {
    new_folder_directories()
        .iter()
        .for_each(|parent| delete_killed_worker_dirs(parent));
}

fn delete_killed_worker_dirs(parent: &Path) {
    let folders = std::fs::read_dir(parent)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(DERIVATION_FOLDER_PREFIX.as_bytes())
        });
    for folder in folders.map(|entry| entry.path()) {
        if let Ok(Some(_lock_file)) = try_lock_folder(&folder) {
            remove_folder_retry(&folder);
        }
    }
}

fn remove_folder_retry(folder: &Path) {
    let removed = std::fs::remove_dir_all(folder).or_else(|_| std::fs::remove_dir_all(folder));
    if let Err(error) = removed
        && error.kind() != ErrorKind::NotFound
    {
        warn!(
            folder = %folder.display(),
            %error,
            "Cannot delete a folder with derivation files. The worker can retry on its next start."
        );
    }
}

fn try_lock_folder(folder: &Path) -> std::io::Result<Option<File>> {
    let lock_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(folder)?;
    match lock_file.try_lock() {
        Ok(()) => Ok(Some(lock_file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::sync::mpsc;
    use tokio::runtime::{Builder, Runtime};

    pub(in crate::pool) async fn wait_until_folder_gone(folder: &Path) {
        for _ in 0..500 {
            if !folder.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{} still exists", folder.display());
    }

    fn busy_blocking_runtime() -> (Runtime, mpsc::Sender<()>) {
        let runtime = Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (release, released) = mpsc::channel::<()>();
        runtime.spawn_blocking(move || released.recv());
        (runtime, release)
    }

    fn one_file_derivation_folder(parent: &Path) -> (PendingDerivationFolder, PathBuf) {
        let parents = [parent.to_owned(), parent.to_owned()];
        let folder = PendingDerivationFolder::create_locked(&parents).unwrap();
        let path = folder.path().to_owned();
        std::fs::write(path.join("a.drv"), "Derive()").unwrap();
        (folder, path)
    }

    #[test]
    fn drop_deletes_on_blocking_thread() {
        let parent = tempfile::tempdir().unwrap();
        let (folder, path) = one_file_derivation_folder(parent.path());
        let (runtime, release) = busy_blocking_runtime();

        runtime.block_on(async move { drop(folder) });
        assert!(path.exists());
        delete_killed_worker_dirs(parent.path());
        assert!(path.exists(), "the folder is locked until its deletion");

        release.send(()).unwrap();
        drop(runtime);
        assert!(!path.exists());
    }

    #[test]
    fn folder_deleted_after_runtime_shutdown() {
        let parent = tempfile::tempdir().unwrap();
        let (queued, queued_path) = one_file_derivation_folder(parent.path());
        let (late, late_path) = one_file_derivation_folder(parent.path());
        let (runtime, release) = busy_blocking_runtime();
        let handle = runtime.handle().clone();

        runtime.block_on(async move { drop(queued) });
        runtime.shutdown_background();
        let _runtime = handle.enter();
        drop(late);
        assert!(!late_path.exists());

        release.send(()).unwrap();
        Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(wait_until_folder_gone(&queued_path));
    }

    #[test]
    fn test_no_folder_without_error_when_parents_missing() {
        let parent = tempfile::tempdir().unwrap();
        let missing = parent.path().join("missing");

        let folder = PendingDerivationFolder::create_locked(&[missing.clone(), missing]);

        assert!(folder.is_none());
    }

    #[derive(Debug)]
    pub(in crate::pool) struct RecordingGcRoots(pub(in crate::pool) mpsc::Sender<PathBuf>);

    #[async_trait]
    impl FolderGcRootHolder for RecordingGcRoots {
        async fn create_gc_roots_for_new_derivations(&self, folder: &Path) {
            self.0.send(folder.to_owned()).unwrap();
        }
    }

    #[test]
    fn gc_roots_outlive_the_files_of_the_folder() {
        #[derive(Debug)]
        struct ReportsFolderOnDrop(PathBuf, mpsc::Sender<bool>);

        #[async_trait]
        impl FolderGcRootHolder for ReportsFolderOnDrop {
            async fn create_gc_roots_for_new_derivations(&self, _folder: &Path) {}
        }

        impl Drop for ReportsFolderOnDrop {
            fn drop(&mut self) {
                self.1.send(self.0.exists()).unwrap();
            }
        }

        let parent = tempfile::tempdir().unwrap();
        let (folder, path) = one_file_derivation_folder(parent.path());
        let (dropped, folder_exists) = mpsc::channel();
        folder.set_gc_roots_source(Arc::new(ReportsFolderOnDrop(path, dropped)));
        let (runtime, release) = busy_blocking_runtime();

        runtime.block_on(async move { drop(folder) });
        assert!(folder_exists.try_recv().is_err());

        release.send(()).unwrap();
        drop(runtime);
        assert_eq!(folder_exists.recv(), Ok(false));
    }

    fn mode_of(folder: &Path) -> u32 {
        folder.metadata().unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn folder_private_until_last_holder_dropped() {
        let parent = tempfile::tempdir().unwrap();
        let parents = [parent.path().to_owned(), std::env::temp_dir()];
        let process = Arc::new(PendingDerivationFolder::create_locked(&parents).unwrap());
        let evaluation = Arc::clone(&process);
        let folder = process.path().to_owned();
        std::fs::write(folder.join("a.drv"), "Derive()").unwrap();
        assert_eq!(folder.parent(), Some(parent.path()));
        assert_eq!(mode_of(&folder), 0o700);

        drop(process);
        assert!(folder.join("a.drv").exists());

        drop(evaluation);
        assert!(!folder.exists());
    }

    #[test]
    fn creates_folder_in_second_parent_when_first_missing() {
        let parent = tempfile::tempdir().unwrap();
        let missing = parent.path().join("missing");

        let folder =
            PendingDerivationFolder::create_locked(&[missing, parent.path().to_owned()]).unwrap();
        assert_eq!(folder.path().parent(), Some(parent.path()));
    }

    #[test]
    fn start_deletes_only_killed_worker_folder() {
        let parent = tempfile::tempdir().unwrap();
        let parents = [parent.path().to_owned(), parent.path().to_owned()];
        let killed = parent
            .path()
            .join(format!("{DERIVATION_FOLDER_PREFIX}killed"));
        std::fs::create_dir(&killed).unwrap();
        std::fs::write(killed.join("a.drv"), "Derive()").unwrap();
        let other = parent.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let link = parent
            .path()
            .join(format!("{DERIVATION_FOLDER_PREFIX}link"));
        std::os::unix::fs::symlink(&other, &link).unwrap();
        let used = PendingDerivationFolder::create_locked(&parents).unwrap();

        delete_killed_worker_dirs(parent.path());

        assert!(!killed.exists());
        assert!(other.exists());
        assert!(link.exists());
        assert!(used.path().exists());
    }
}
