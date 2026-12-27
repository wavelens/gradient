/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::fs::{File, OpenOptions, Permissions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use tempfile::TempDir;
use tracing::warn;

const MAX_FOLDER_AGE: Duration = Duration::from_secs(10 * 60);

const DERIVATION_FOLDER_PREFIX: &str = "gradient-derivations-";

/// RAM folder for `.drv` files of evaluator processes. All items that must exist while these files
/// exist belong in this struct. Other workers use the file lock to see that this folder is in use.
/// Fields drop in declaration order. Folder deletion and lock release occur in that order.
#[derive(Debug)]
pub struct PendingDerivationFolder {
    temp_dir: TempDir,
    _lock_file: File,
    pub(super) created_at: Instant,
}

impl PendingDerivationFolder {
    pub(super) fn create_locked([ram, temporary]: &[PathBuf; 2]) -> Result<Self> {
        Self::create_locked_folder(ram).or_else(|error| {
            warn!(
                folder = %ram.display(),
                %error,
                "Cannot create a folder for derivation files in RAM. Evaluators use the temporary folder instead."
            );
            Self::create_locked_folder(temporary).with_context(|| {
                format!(
                    "create a folder for derivation files in {}",
                    temporary.display()
                )
            })
        })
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
                        temp_dir,
                        _lock_file: lock_file,
                        created_at: Instant::now(),
                    });
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }

    pub fn path(&self) -> &Path {
        self.temp_dir.path()
    }

    pub(super) fn is_too_old(&self) -> bool {
        self.created_at.elapsed() >= MAX_FOLDER_AGE
    }
}

pub(super) fn new_folder_directories() -> [PathBuf; 2] {
    [PathBuf::from("/dev/shm"), std::env::temp_dir()]
}

pub(super) fn remove_unused_folders() {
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
        if let Ok(Some(_lock_file)) = try_lock_folder(&folder)
            && let Err(error) = std::fs::remove_dir_all(&folder)
            && error.kind() != ErrorKind::NotFound
        {
            warn!(
                folder = %folder.display(),
                %error,
                "Cannot delete the derivation files that a killed worker left behind."
            );
        }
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
mod tests {
    use super::*;
    use std::sync::Arc;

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
            PendingDerivationFolder::create_locked(&[missing.clone(), parent.path().to_owned()])
                .unwrap();
        assert_eq!(folder.path().parent(), Some(parent.path()));

        let error = PendingDerivationFolder::create_locked(&[missing.clone(), missing.clone()])
            .unwrap_err();
        assert!(error.to_string().contains(missing.to_str().unwrap()));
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
