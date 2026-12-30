/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result, ensure};
use gradient_util::sync::Mutex;
use std::collections::{HashMap, HashSet};
use std::fs::Permissions;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::process::Command;
use tokio::sync::RwLock;
use tracing::warn;

/// The Nix daemon can mount a folder only when every user can enter the parent folder.
const PARENT_MODE: u32 = 0o711;
const PRIVATE_MODE: u32 = 0o700;
const MOUNTED_MODE: u32 = 0o777;
const MAX_UNUSED_TIME: Duration = Duration::from_secs(14 * 24 * 60 * 60);

#[derive(Clone, Debug)]
pub struct RustOutputFolder {
    root: PathBuf,
    max_size_mb: u64,
    package_locks: Arc<Mutex<HashMap<String, Arc<RwLock<()>>>>>,
}

#[derive(Debug)]
pub struct CompilerOutputCopy {
    output_folder: RustOutputFolder,
    folder: TemporaryOutputFolder,
    first_size_bytes: Option<u64>,
    save_to: Option<String>,
}

#[derive(Debug)]
struct TemporaryOutputFolder {
    path: PathBuf,
    leftover: PathBuf,
}

struct SavedVersionSizes {
    first_bytes: u64,
    current_bytes: u64,
}

impl RustOutputFolder {
    pub fn open(root: PathBuf, max_size_mb: u64) -> std::io::Result<Self> {
        let building = root.join("building");
        let leftover = root.join("leftover");
        for (folder, mode) in [
            (&root, PARENT_MODE),
            (&root.join("saved"), PRIVATE_MODE),
            (&building, PARENT_MODE),
            (&leftover, PRIVATE_MODE),
        ] {
            std::fs::create_dir_all(folder)?;
            std::fs::set_permissions(folder, Permissions::from_mode(mode))?;
        }
        for entry in std::fs::read_dir(&building)? {
            drop(TemporaryOutputFolder {
                path: entry?.path(),
                leftover: leftover.clone(),
            });
        }
        Ok(Self {
            root,
            max_size_mb,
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

    fn package_folder(&self, package: &str) -> PathBuf {
        self.root.join("saved").join(package)
    }

    pub async fn copy_latest_saved_output(
        &self,
        start_from: &[String],
        save_to: Option<&str>,
    ) -> Result<CompilerOutputCopy> {
        let mut copy = CompilerOutputCopy {
            output_folder: self.clone(),
            folder: TemporaryOutputFolder::create(&self.root)?,
            first_size_bytes: None,
            save_to: save_to.map(str::to_owned),
        };
        let mounted_folder = copy.mounted_folder();

        for package in start_from {
            let lock = self.package_lock(package);
            let _running_copy = lock.read().await;
            let package_folder = self.package_folder(package);
            let versions = list_saved_versions(&package_folder).await?;
            let Some(newest) = versions.into_iter().max() else {
                continue;
            };
            let version = package_folder.join(newest.to_string());
            let sizes = SavedVersionSizes::read(&version)
                .filter(|sizes| sizes.current_bytes > 0)
                .filter(|sizes| sizes.current_bytes / 2 <= sizes.first_bytes);
            if let Some(sizes) = sizes {
                copy_folder(&version.join("files"), &mounted_folder).await?;
                std::fs::File::open(&package_folder)?.set_modified(SystemTime::now())?;
                copy.first_size_bytes = Some(sizes.first_bytes);
            }
            break;
        }

        tokio::fs::create_dir_all(&mounted_folder).await?;
        tokio::fs::set_permissions(&mounted_folder, Permissions::from_mode(MOUNTED_MODE)).await?;
        Ok(copy)
    }

    pub async fn delete_saved_output(&self, package: &str) -> Result<()> {
        let lock = self.package_lock(package);
        let no_running_copy = lock.write().await;
        let deleted = self.take_saved_files(package)?;
        drop(no_running_copy);
        deleted.delete().await;
        Ok(())
    }

    pub async fn trim_unused_files(&self) -> Result<()> {
        let mut packages = Vec::new();
        for entry in std::fs::read_dir(self.root.join("saved"))? {
            let entry = entry?;
            let mut size = 0;
            for version in list_saved_versions(&entry.path()).await? {
                size += SavedVersionSizes::read(&entry.path().join(version.to_string()))
                    .map_or(0, |sizes| sizes.current_bytes);
            }
            if let Ok(package) = entry.file_name().into_string() {
                packages.push((entry.metadata()?.modified()?, package, size));
            }
        }
        packages.sort();

        let max_size_bytes = match self.max_size_mb {
            0 => u64::MAX,
            max_size_mb => max_size_mb.saturating_mul(1024 * 1024),
        };
        let mut total: u64 = packages.iter().map(|(_, _, size)| size).sum();
        for (last_use, package, size) in packages {
            let is_expired = last_use
                .elapsed()
                .is_ok_and(|unused| unused > MAX_UNUSED_TIME);
            if !is_expired && total <= max_size_bytes {
                break;
            }
            let lock = self.package_lock(&package);
            let Ok(no_running_copy) = lock.try_write() else {
                continue;
            };
            let deleted = self.take_saved_files(&package)?;
            drop(no_running_copy);
            deleted.delete().await;
            total -= size;
        }
        Ok(())
    }

    fn take_saved_files(&self, package: &str) -> Result<TemporaryOutputFolder> {
        let taken = TemporaryOutputFolder::create(&self.root)?;
        match std::fs::rename(self.package_folder(package), taken.path.join("files")) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(taken),
        }
    }
}

impl CompilerOutputCopy {
    pub fn mounted_folder(&self) -> PathBuf {
        self.folder.path.join("files")
    }

    pub fn was_restored_from_saved_build(&self) -> bool {
        self.first_size_bytes.is_some()
    }

    pub async fn save(self) -> Result<()> {
        let Some(package) = &self.save_to else {
            self.discard_private_copy().await;
            return Ok(());
        };
        let mounted_folder = self.mounted_folder();
        let current_bytes =
            tokio::task::spawn_blocking(move || folder_size_bytes(&mounted_folder)).await??;
        SavedVersionSizes {
            first_bytes: self.first_size_bytes.unwrap_or(current_bytes),
            current_bytes,
        }
        .write(&self.folder.path)?;

        let replaced = TemporaryOutputFolder::create(&self.output_folder.root)?;
        let package_folder = self.output_folder.package_folder(package);
        let lock = self.output_folder.package_lock(package);
        let no_running_copy = lock.write().await;
        tokio::fs::create_dir_all(&package_folder).await?;
        let older = list_saved_versions(&package_folder).await?;
        let next = older.iter().max().map_or(1, |newest| newest + 1);
        tokio::fs::rename(&self.folder.path, package_folder.join(next.to_string())).await?;
        for number in older {
            let number = number.to_string();
            tokio::fs::rename(package_folder.join(&number), replaced.path.join(&number)).await?;
        }
        drop(no_running_copy);
        replaced.delete().await;
        self.output_folder.trim_unused_files().await
    }

    pub async fn discard_private_copy(self) {
        self.folder.delete().await;
    }
}

impl TemporaryOutputFolder {
    fn create(root: &Path) -> std::io::Result<Self> {
        let path = tempfile::Builder::new()
            .prefix("")
            .rand_bytes(16)
            .tempdir_in(root.join("building"))?
            .keep();
        let folder = Self {
            path,
            leftover: root.join("leftover"),
        };
        std::fs::set_permissions(&folder.path, Permissions::from_mode(PARENT_MODE))?;
        Ok(folder)
    }

    async fn delete(self) {
        if let Err(error) = tokio::task::spawn_blocking(move || drop(self)).await {
            warn!(%error, "failed to delete compiler files");
        }
    }
}

impl Drop for TemporaryOutputFolder {
    fn drop(&mut self) {
        let Err(error) = std::fs::remove_dir_all(&self.path) else {
            return;
        };
        if !self.path.exists() {
            return;
        }
        let name = self.path.file_name().unwrap_or_default();
        if let Err(move_error) = std::fs::rename(&self.path, self.leftover.join(name)) {
            warn!(path = %self.path.display(), %error, %move_error, "failed to delete compiler files");
        }
    }
}

impl SavedVersionSizes {
    fn read(version: &Path) -> Option<Self> {
        let content = std::fs::read_to_string(version.join("size")).ok()?;
        let (first, current) = content.trim_end().split_once(' ')?;
        Some(Self {
            first_bytes: first.parse().ok()?,
            current_bytes: current.parse().ok()?,
        })
    }

    fn write(&self, version: &Path) -> std::io::Result<()> {
        let content = format!("{} {}\n", self.first_bytes, self.current_bytes);
        std::fs::write(version.join("size"), content)
    }
}

async fn copy_folder(from: &Path, to: &Path) -> Result<()> {
    let status = Command::new("cp")
        .args(["--archive", "--reflink=auto", "--"])
        .args([from, to])
        .kill_on_drop(true)
        .status()
        .await
        .context("failed to start cp")?;
    ensure!(
        status.success(),
        "failed to copy the saved compiler files from {}: {status}",
        from.display()
    );
    Ok(())
}

fn folder_size_bytes(folder: &Path) -> std::io::Result<u64> {
    let mut total = 0;
    let mut counted_links = HashSet::new();
    let mut folders = vec![folder.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                folders.push(entry.path());
            } else if metadata.nlink() == 1
                || counted_links.insert((metadata.dev(), metadata.ino()))
            {
                total += metadata.len();
            }
        }
    }
    Ok(total)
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

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn open() -> (tempfile::TempDir, RustOutputFolder) {
        let dir = tempfile::tempdir().unwrap();
        let files = RustOutputFolder::open(dir.path().join("cache"), 0).unwrap();
        (dir, files)
    }

    async fn private_copy(files: &RustOutputFolder, package: &str) -> CompilerOutputCopy {
        files
            .copy_latest_saved_output(&[package.to_owned()], Some(package))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_empty_saved_folder_does_not_count_as_a_saved_build() {
        let (_dir, files) = open();
        for (content, restored) in [("", false), ("x", false), ("", true)] {
            let copy = private_copy(&files, "main").await;
            assert_eq!(copy.was_restored_from_saved_build(), restored);
            std::fs::write(copy.mounted_folder().join("file"), content).unwrap();
            copy.save().await.unwrap();
        }
    }

    async fn save_mebibytes(files: &RustOutputFolder, package: &str, mebibytes: usize) {
        save(files, package, &"x".repeat(mebibytes * 1024 * 1024)).await;
    }

    fn set_last_use(files: &RustOutputFolder, package: &str, days_ago: u32) {
        std::fs::File::open(files.package_folder(package))
            .unwrap()
            .set_modified(SystemTime::now() - DAY * days_ago)
            .unwrap();
    }

    fn write_undeletable_file(folder: &Path) {
        let locked = folder.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("x"), "x").unwrap();
        std::fs::set_permissions(&locked, Permissions::from_mode(0o500)).unwrap();
    }

    fn open_permissions(folder: &Path) {
        for name in names(folder) {
            let locked = folder.join(name).join("files/locked");
            std::fs::set_permissions(locked, Permissions::from_mode(0o700)).unwrap();
        }
    }

    async fn save(files: &RustOutputFolder, package: &str, content: &str) {
        let copy = private_copy(files, package).await;
        std::fs::write(copy.mounted_folder().join("x"), content).unwrap();
        copy.save().await.unwrap();
    }

    async fn content(files: &RustOutputFolder, package: &str) -> Option<String> {
        let copy = private_copy(files, package).await;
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
        let copy = private_copy(&files, "p").await;
        assert!(names(&copy.mounted_folder()).is_empty());
    }

    #[tokio::test]
    async fn next_build_starts_from_saved_files() {
        let (_dir, files) = open();
        let copy = private_copy(&files, "p").await;
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        std::fs::create_dir(copy.mounted_folder().join("target")).unwrap();
        let mut file = std::fs::File::create(copy.mounted_folder().join("target/x")).unwrap();
        std::io::Write::write_all(&mut file, b"compiled").unwrap();
        file.set_modified(time).unwrap();
        copy.save().await.unwrap();

        let next = private_copy(&files, "p").await;
        let file = next.mounted_folder().join("target/x");
        assert_eq!(std::fs::read(&file).unwrap(), b"compiled");
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), time);
    }

    #[tokio::test]
    async fn dropped_copy_changes_nothing() {
        let (dir, files) = open();
        save(&files, "p", "first").await;
        let copy = private_copy(&files, "p").await;
        std::fs::write(copy.mounted_folder().join("x"), "second").unwrap();
        drop(copy);
        assert!(names(&dir.path().join("cache/building")).is_empty());
        assert_eq!(content(&files, "p").await.as_deref(), Some("first"));
    }

    #[tokio::test]
    async fn last_save_wins() {
        let (dir, files) = open();
        save(&files, "p", "start").await;
        let first = private_copy(&files, "p").await;
        let second = private_copy(&files, "p").await;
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
        let copy = private_copy(&files, "p").await;
        let other = private_copy(&files, "q").await;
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
        let files = RustOutputFolder::open(root.clone(), 0).unwrap();
        assert!(names(&root.join("building")).is_empty());
        assert_eq!(content(&files, "p").await.as_deref(), Some("first"));
    }

    #[tokio::test]
    async fn folder_modes() {
        let (dir, files) = open();
        let root = dir.path().join("cache");
        let copy = private_copy(&files, "p").await;
        for folder in [
            root.as_path(),
            &root.join("building"),
            copy.mounted_folder().parent().unwrap(),
        ] {
            assert_eq!(mode(folder), 0o711, "{}", folder.display());
        }
        assert_eq!(mode(&copy.mounted_folder()), 0o777);
    }

    #[tokio::test]
    async fn saved_folder_is_private() {
        let (dir, _files) = open();
        assert_eq!(mode(&dir.path().join("cache/saved")), 0o700);
        assert_eq!(mode(&dir.path().join("cache/leftover")), 0o700);
    }

    #[tokio::test]
    async fn copy_starts_from_the_first_folder_with_files() {
        let (_dir, files) = open();
        let start = async || {
            let names = ["branch", "main"].map(str::to_owned);
            let copy = files.copy_latest_saved_output(&names, None).await.unwrap();
            std::fs::read_to_string(copy.mounted_folder().join("x")).ok()
        };
        assert_eq!(start().await, None);
        save(&files, "main", "from main").await;
        assert_eq!(start().await.as_deref(), Some("from main"));
        save(&files, "branch", "from branch").await;
        assert_eq!(start().await.as_deref(), Some("from branch"));
    }

    #[tokio::test]
    async fn copy_without_save_folder_saves_nothing() {
        let (dir, files) = open();
        save(&files, "main", "first").await;
        let copy = files
            .copy_latest_saved_output(&["main".to_owned()], None)
            .await
            .unwrap();
        std::fs::write(copy.mounted_folder().join("x"), "second").unwrap();
        copy.save().await.unwrap();
        assert_eq!(names(&dir.path().join("cache/saved")), ["main"]);
        assert_eq!(content(&files, "main").await.as_deref(), Some("first"));
        assert!(names(&dir.path().join("cache/building")).is_empty());
    }

    #[tokio::test]
    async fn deleted_output_starts_empty() {
        let (dir, files) = open();
        save(&files, "p", "first").await;
        save(&files, "q", "other").await;
        files.delete_saved_output("p").await.unwrap();
        files.delete_saved_output("never saved").await.unwrap();
        assert_eq!(content(&files, "p").await, None);
        assert_eq!(content(&files, "q").await.as_deref(), Some("other"));
        assert!(names(&dir.path().join("cache/building")).is_empty());
    }

    #[tokio::test]
    async fn files_that_cannot_be_deleted_move_to_leftover() {
        let (dir, files) = open();
        let copy = private_copy(&files, "p").await;
        write_undeletable_file(&copy.mounted_folder());
        copy.discard_private_copy().await;
        let leftover = dir.path().join("cache/leftover");
        assert!(names(&dir.path().join("cache/building")).is_empty());
        assert_eq!(names(&leftover).len(), 1);
        open_permissions(&leftover);
    }

    #[tokio::test]
    async fn open_moves_undeletable_copies_to_leftover() {
        let (dir, _files) = open();
        let root = dir.path().join("cache");
        let abandoned = root.join("building/abandoned/files");
        std::fs::create_dir_all(&abandoned).unwrap();
        write_undeletable_file(&abandoned);
        RustOutputFolder::open(root.clone(), 0).unwrap();
        assert!(names(&root.join("building")).is_empty());
        assert_eq!(names(&root.join("leftover")), ["abandoned"]);
        open_permissions(&root.join("leftover"));
    }

    #[tokio::test]
    async fn trim_deletes_the_longest_unused_first() {
        let (dir, mut files) = open();
        files.max_size_mb = 2;
        save_mebibytes(&files, "a", 1).await;
        save_mebibytes(&files, "b", 1).await;
        set_last_use(&files, "a", 3);
        set_last_use(&files, "b", 2);
        drop(private_copy(&files, "a").await);
        save_mebibytes(&files, "c", 1).await;
        let mut saved = names(&dir.path().join("cache/saved"));
        saved.sort();
        assert_eq!(saved, ["a", "c"]);
    }

    #[tokio::test]
    async fn trim_deletes_files_unused_for_14_days() {
        let (dir, files) = open();
        save(&files, "old", "x").await;
        save(&files, "recent", "x").await;
        set_last_use(&files, "old", 15);
        set_last_use(&files, "recent", 13);
        files.trim_unused_files().await.unwrap();
        assert_eq!(names(&dir.path().join("cache/saved")), ["recent"]);
    }

    #[tokio::test]
    async fn trim_keeps_a_package_in_use() {
        let (dir, files) = open();
        save(&files, "p", "x").await;
        set_last_use(&files, "p", 15);
        let lock = files.package_lock("p");
        let running_copy = lock.read().await;
        files.trim_unused_files().await.unwrap();
        assert_eq!(names(&dir.path().join("cache/saved")), ["p"]);
        drop(running_copy);
        files.trim_unused_files().await.unwrap();
        assert!(names(&dir.path().join("cache/saved")).is_empty());
    }

    #[tokio::test]
    async fn a_folder_that_doubled_its_first_size_starts_empty() {
        let (_dir, files) = open();
        save_mebibytes(&files, "p", 1).await;
        save_mebibytes(&files, "p", 2).await;
        assert!(content(&files, "p").await.is_some());
        save_mebibytes(&files, "p", 3).await;
        assert_eq!(content(&files, "p").await, None);
        save_mebibytes(&files, "p", 3).await;
        assert!(content(&files, "p").await.is_some());
    }

    #[test]
    fn hard_links_count_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("deps")).unwrap();
        std::fs::write(dir.path().join("deps/app"), "12345").unwrap();
        std::fs::hard_link(dir.path().join("deps/app"), dir.path().join("app")).unwrap();
        std::fs::write(dir.path().join("other"), "678").unwrap();
        assert_eq!(folder_size_bytes(dir.path()).unwrap(), 8);
    }
}
