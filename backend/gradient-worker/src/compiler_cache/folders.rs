/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result, ensure};
use gradient_util::sync::Mutex;
use std::collections::HashMap;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::process::Command;
use tokio::sync::RwLock;
use tracing::warn;

/// The Nix daemon can mount a folder only when every user can enter the parent folder.
const PARENT_MODE: u32 = 0o711;
const MOUNTED_MODE: u32 = 0o777;

#[derive(Clone, Debug)]
pub struct RustOutputFolder {
    root: PathBuf,
    package_locks: Arc<Mutex<HashMap<String, Arc<RwLock<()>>>>>,
}

#[derive(Debug)]
pub struct CompilerOutputCopy {
    folder: TempDir,
    mounted_folder: PathBuf,
    package_folder: PathBuf,
    package_lock: Arc<RwLock<()>>,
}

impl RustOutputFolder {
    pub fn open(root: PathBuf) -> std::io::Result<Self> {
        let building = root.join("building");
        for folder in [&root, &root.join("saved"), &building] {
            std::fs::create_dir_all(folder)?;
            std::fs::set_permissions(folder, Permissions::from_mode(PARENT_MODE))?;
        }
        for entry in std::fs::read_dir(&building)? {
            let path = entry?.path();
            if let Err(error) = std::fs::remove_dir_all(&path) {
                warn!(path = %path.display(), %error, "failed to delete the compiler files of an earlier build");
            }
        }
        Ok(Self {
            root,
            package_locks: Arc::default(),
        })
    }

    fn package_lock(&self, package: &str) -> Arc<RwLock<()>> {
        self.package_locks
            .lock()
            .entry(package.to_owned())
            .or_default()
            .clone()
    }

    pub async fn copy_latest_saved_output(&self, package: &str) -> Result<CompilerOutputCopy> {
        let folder = tempfile::Builder::new()
            .prefix("")
            .rand_bytes(16)
            .tempdir_in(self.root.join("building"))?;
        tokio::fs::set_permissions(folder.path(), Permissions::from_mode(PARENT_MODE)).await?;
        let copy = CompilerOutputCopy {
            mounted_folder: folder.path().join("files"),
            folder,
            package_folder: self.root.join("saved").join(package),
            package_lock: self.package_lock(package),
        };

        let running_copy = copy.package_lock.read().await;
        match list_saved_versions(&copy.package_folder)
            .await?
            .into_iter()
            .max()
        {
            Some(newest) => {
                let saved = copy.package_folder.join(newest.to_string()).join("files");
                let status = Command::new("cp")
                    .args(["--archive", "--reflink=auto", "--"])
                    .args([&saved, &copy.mounted_folder])
                    .kill_on_drop(true)
                    .status()
                    .await
                    .context("failed to start cp")?;
                ensure!(
                    status.success(),
                    "failed to copy the saved compiler files from {}: {status}",
                    saved.display()
                );
            }
            None => tokio::fs::create_dir(&copy.mounted_folder).await?,
        }
        drop(running_copy);
        tokio::fs::set_permissions(&copy.mounted_folder, Permissions::from_mode(MOUNTED_MODE))
            .await?;
        Ok(copy)
    }
}

impl CompilerOutputCopy {
    pub fn mounted_folder(&self) -> &Path {
        &self.mounted_folder
    }

    pub async fn save(self) -> Result<()> {
        let no_running_copy = self.package_lock.write().await;
        tokio::fs::create_dir_all(&self.package_folder).await?;
        let older = list_saved_versions(&self.package_folder).await?;
        let next = older.iter().max().map_or(1, |newest| newest + 1);
        tokio::fs::rename(
            self.folder.path(),
            self.package_folder.join(next.to_string()),
        )
        .await?;
        let replaced = self.folder.keep();
        tokio::fs::create_dir(&replaced).await?;
        for number in older {
            tokio::fs::rename(
                self.package_folder.join(number.to_string()),
                replaced.join(number.to_string()),
            )
            .await?;
        }
        drop(no_running_copy);

        if let Err(error) = tokio::fs::remove_dir_all(&replaced).await {
            warn!(path = %replaced.display(), %error, "failed to delete the replaced compiler files");
        }
        Ok(())
    }
}

async fn list_saved_versions(package_folder: &Path) -> std::io::Result<Vec<u64>> {
    let mut entries = match tokio::fs::read_dir(package_folder).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut numbers = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        numbers.extend(
            entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u64>().ok()),
        );
    }
    Ok(numbers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn open() -> (tempfile::TempDir, RustOutputFolder) {
        let dir = tempfile::tempdir().unwrap();
        let files = RustOutputFolder::open(dir.path().join("cache")).unwrap();
        (dir, files)
    }

    async fn save(files: &RustOutputFolder, package: &str, content: &str) {
        let copy = files.copy_latest_saved_output(package).await.unwrap();
        std::fs::write(copy.mounted_folder().join("x"), content).unwrap();
        copy.save().await.unwrap();
    }

    async fn content(files: &RustOutputFolder, package: &str) -> Option<String> {
        let copy = files.copy_latest_saved_output(package).await.unwrap();
        std::fs::read_to_string(copy.mounted_folder().join("x")).ok()
    }

    fn names(folder: &Path) -> Vec<String> {
        std::fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn first_build_starts_empty() {
        let (_dir, files) = open();
        let copy = files.copy_latest_saved_output("p").await.unwrap();
        assert!(names(copy.mounted_folder()).is_empty());
    }

    #[tokio::test]
    async fn next_build_starts_from_saved_files() {
        let (_dir, files) = open();
        let copy = files.copy_latest_saved_output("p").await.unwrap();
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        std::fs::create_dir(copy.mounted_folder().join("target")).unwrap();
        let mut file = std::fs::File::create(copy.mounted_folder().join("target/x")).unwrap();
        std::io::Write::write_all(&mut file, b"compiled").unwrap();
        file.set_modified(time).unwrap();
        copy.save().await.unwrap();

        let next = files.copy_latest_saved_output("p").await.unwrap();
        let file = next.mounted_folder().join("target/x");
        assert_eq!(std::fs::read(&file).unwrap(), b"compiled");
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), time);
    }

    #[tokio::test]
    async fn dropped_copy_changes_nothing() {
        let (dir, files) = open();
        save(&files, "p", "first").await;
        let copy = files.copy_latest_saved_output("p").await.unwrap();
        std::fs::write(copy.mounted_folder().join("x"), "second").unwrap();
        drop(copy);
        assert!(names(&dir.path().join("cache/building")).is_empty());
        assert_eq!(content(&files, "p").await.as_deref(), Some("first"));
    }

    #[tokio::test]
    async fn last_save_wins() {
        let (dir, files) = open();
        save(&files, "p", "start").await;
        let first = files.copy_latest_saved_output("p").await.unwrap();
        let second = files.copy_latest_saved_output("p").await.unwrap();
        for (copy, text) in [(first, "first"), (second, "second")] {
            std::fs::write(copy.mounted_folder().join("x"), text).unwrap();
            copy.save().await.unwrap();
        }
        assert_eq!(content(&files, "p").await.as_deref(), Some("second"));
        assert_eq!(names(&dir.path().join("cache/saved/p")), ["3"]);
    }

    #[tokio::test]
    async fn save_waits_for_running_copy_of_the_same_package() {
        let (_dir, files) = open();
        let copy = files.copy_latest_saved_output("p").await.unwrap();
        let other = files.copy_latest_saved_output("q").await.unwrap();
        let lock = files.package_lock("p");
        let running_copy = lock.read().await;
        tokio::time::timeout(Duration::from_secs(10), other.save())
            .await
            .unwrap()
            .unwrap();
        let mut save = std::pin::pin!(copy.save());
        let early = tokio::time::timeout(Duration::from_millis(100), &mut save).await;
        assert!(early.is_err());
        drop(running_copy);
        save.await.unwrap();
    }

    #[tokio::test]
    async fn packages_are_separate() {
        let (_dir, files) = open();
        save(&files, "p", "first").await;
        assert_eq!(content(&files, "q").await, None);
    }

    #[tokio::test]
    async fn open_removes_abandoned_copies() {
        let (dir, files) = open();
        save(&files, "p", "first").await;
        let root = dir.path().join("cache");
        std::fs::create_dir_all(root.join("building/abandoned/files/target")).unwrap();
        let files = RustOutputFolder::open(root.clone()).unwrap();
        assert!(names(&root.join("building")).is_empty());
        assert_eq!(content(&files, "p").await.as_deref(), Some("first"));
    }

    #[tokio::test]
    async fn folder_modes() {
        let (dir, files) = open();
        let root = dir.path().join("cache");
        let copy = files.copy_latest_saved_output("p").await.unwrap();
        for folder in [
            root.as_path(),
            &root.join("saved"),
            &root.join("building"),
            copy.mounted_folder().parent().unwrap(),
        ] {
            assert_eq!(mode(folder), 0o711, "{}", folder.display());
        }
        assert_eq!(mode(copy.mounted_folder()), 0o777);
    }
}
