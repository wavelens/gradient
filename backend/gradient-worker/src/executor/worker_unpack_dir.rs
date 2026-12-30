/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;

use tempfile::TempDir;
use tracing::warn;

pub(crate) struct WorkerUnpackDir {
    folder: TempDir,
    _lock: File,
}

impl WorkerUnpackDir {
    pub(crate) fn clear_and_lock_process_folder(parent: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(parent)?;
        // The lock on the parent folder means other workers can't delete the new subfolder before its worker locks it.
        let parent_lock = File::open(parent)?;
        parent_lock.lock()?;
        for entry in std::fs::read_dir(parent)? {
            if let Err(e) = remove_if_unlocked(&entry?.path()) {
                warn!(error = %e, "Failed to remove unpacked build outputs left behind by a worker that exited.");
            }
        }
        let folder = tempfile::tempdir_in(parent)?;
        let lock = File::open(folder.path())?;
        lock.try_lock()?;
        Ok(Self {
            folder,
            _lock: lock,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        self.folder.path()
    }
}

fn remove_if_unlocked(path: &Path) -> io::Result<()> {
    match File::open(path)?.try_lock() {
        Ok(()) => std::fs::remove_dir_all(path),
        Err(TryLockError::WouldBlock) => Ok(()),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_folders_without_a_held_lock_are_deleted() {
        let base = tempfile::tempdir().unwrap();
        let parent = base.path().join("unpacked");
        let [used, left_over] = ["used", "left-over"].map(|name| parent.join(name));
        for folder in [&used, &left_over] {
            std::fs::create_dir_all(folder.join("lib")).unwrap();
        }
        let lock = File::open(&used).unwrap();
        lock.try_lock().unwrap();

        WorkerUnpackDir::clear_and_lock_process_folder(&parent).unwrap();

        assert!(used.join("lib").exists());
        assert!(!left_over.exists());
    }

    #[test]
    fn a_second_worker_keeps_the_folder_of_the_first() {
        let parent = tempfile::tempdir().unwrap();
        let first = WorkerUnpackDir::clear_and_lock_process_folder(parent.path()).unwrap();

        let second = WorkerUnpackDir::clear_and_lock_process_folder(parent.path()).unwrap();

        assert!(first.path().exists());
        assert_ne!(first.path(), second.path());
    }
}
