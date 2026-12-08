/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context as _, Result};
use harmonia_store_path::StorePath;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Clone)]
pub struct GcRootSymlinkDirectory {
    dir_path: PathBuf,
    store_dir: PathBuf,
}

impl GcRootSymlinkDirectory {
    pub fn open(dir: &Path, store_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("Create the directory for gc roots {}.", dir.display()))?;
        Ok(Self {
            dir_path: dir.to_path_buf(),
            store_dir: store_dir.to_path_buf(),
        })
    }

    pub fn add(&self, path: &StorePath) -> Result<()> {
        let link = self.store_path_symlink_path(path);
        let target = self.store_path_symlink_target(path);
        let prefix_directory = self.prefix_directory(&path.hash().to_string()[..2]);
        std::fs::create_dir_all(&prefix_directory).with_context(|| {
            format!(
                "Create the directory for gc roots {}.",
                prefix_directory.display()
            )
        })?;
        let temporary = prefix_directory.join(format!(".{path}.{}", Uuid::now_v7()));
        std::os::unix::fs::symlink(&target, &temporary).with_context(|| {
            format!(
                "Create the symlink {} for the GC root.",
                temporary.display()
            )
        })?;
        std::fs::rename(&temporary, &link)
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&temporary);
            })
            .with_context(|| {
                format!(
                    "Move the symlink for the gc root into place at {}.",
                    link.display()
                )
            })
    }

    pub fn remove(&self, path: &StorePath) -> Result<bool> {
        let link = self.store_path_symlink_path(path);
        match std::fs::remove_file(&link) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e)
                .with_context(|| format!("Remove the symlink {} for the GC root.", link.display())),
        }
    }

    pub fn list_shard(&self, shard: &str) -> Result<Vec<(StorePath, i64)>> {
        let Some(entries) = self.open_shard_dir(shard)? else {
            return Ok(Vec::new());
        };
        read_gc_root_symlinks(&self.prefix_directory(shard), entries)
    }

    pub fn delete_old_temp_links(&self, shard: &str, cutoff: i64) -> Result<u64> {
        let Some(entries) = self.open_shard_dir(shard)? else {
            return Ok(0);
        };
        let mut deleted = 0;
        for entry in entries.flatten() {
            if !entry.file_name().as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.mtime() >= cutoff {
                continue;
            }
            match std::fs::remove_file(entry.path()) {
                Ok(()) => deleted += 1,
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "Remove the leftover temporary symlink {} for a GC root.",
                            entry.path().display()
                        )
                    });
                }
            }
        }
        Ok(deleted)
    }

    fn open_shard_dir(&self, shard: &str) -> Result<Option<std::fs::ReadDir>> {
        let prefix_directory = self.prefix_directory(shard);
        match std::fs::read_dir(&prefix_directory) {
            Ok(entries) => Ok(Some(entries)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| {
                format!(
                    "List the directories of GC roots {}",
                    prefix_directory.display()
                )
            }),
        }
    }

    pub fn contains(&self, path: &StorePath) -> bool {
        std::fs::read_link(self.store_path_symlink_path(path))
            .is_ok_and(|target| target == self.store_path_symlink_target(path))
    }

    fn prefix_directory(&self, prefix: &str) -> PathBuf {
        self.dir_path.join(prefix)
    }

    fn store_path_symlink_path(&self, path: &StorePath) -> PathBuf {
        self.prefix_directory(&path.hash().to_string()[..2])
            .join(path.to_string())
    }

    fn store_path_symlink_target(&self, path: &StorePath) -> PathBuf {
        self.store_dir.join(path.to_string())
    }
}

fn read_gc_root_symlinks(
    prefix_directory: &Path,
    entries: impl Iterator<Item = std::io::Result<std::fs::DirEntry>>,
) -> Result<Vec<(StorePath, i64)>> {
    let listing_context = || {
        format!(
            "List the directories of GC roots {}",
            prefix_directory.display()
        )
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.with_context(listing_context)?;
        let Some(path) = entry
            .file_name()
            .to_str()
            .and_then(|name| StorePath::from_base_path(name).ok())
        else {
            continue;
        };
        match entry.metadata() {
            Ok(metadata) => paths.push((path, metadata.mtime())),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(listing_context),
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "ab0123456789abcdfghijklmnpqrsvwx";

    fn path(name: &str) -> StorePath {
        StorePath::from_base_path(&format!("{HASH}-{name}")).expect("store path")
    }

    #[test]
    fn gc_roots_add_is_idempotent_and_sharded() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path().join("gcroots");
        let store_dir = tmp.path().join("store");
        let roots = GcRootSymlinkDirectory::open(&dir, &store_dir).expect("open");
        let hello = path("hello");

        roots.add(&hello).expect("first add");
        roots.add(&hello).expect("second add");

        let shard: Vec<_> = std::fs::read_dir(dir.join("ab"))
            .expect("shard")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(
            shard,
            vec![std::ffi::OsString::from(format!("{HASH}-hello"))]
        );
        assert_eq!(
            std::fs::read_link(dir.join("ab").join(format!("{HASH}-hello"))).expect("link"),
            store_dir.join(format!("{HASH}-hello"))
        );
        assert!(roots.contains(&hello));
    }

    #[test]
    fn gc_roots_add_refreshes_the_modification_time_of_an_existing_link() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path().join("gcroots");
        let roots = GcRootSymlinkDirectory::open(&dir, tmp.path()).expect("open");
        let hello = path("hello");
        let link = dir.join("ab").join(format!("{HASH}-hello"));
        let modified = || {
            std::fs::symlink_metadata(&link)
                .and_then(|metadata| metadata.modified())
                .expect("link mtime")
        };

        roots.add(&hello).expect("first add");
        let first = modified();
        std::thread::sleep(std::time::Duration::from_millis(20));
        roots.add(&hello).expect("second add");

        assert!(modified() > first);
        assert!(roots.contains(&hello));
    }

    #[test]
    fn gc_roots_remove_reports_absence() {
        let tmp = tempfile::tempdir().expect("tmp");
        let roots =
            GcRootSymlinkDirectory::open(&tmp.path().join("gcroots"), tmp.path()).expect("open");
        let hello = path("hello");
        roots.add(&hello).expect("add");

        assert!(roots.remove(&hello).expect("first remove"));
        assert!(!roots.remove(&hello).expect("second remove"));
        assert!(!roots.contains(&hello));
    }

    #[test]
    fn gc_roots_list_shard_ignores_temp_files() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path().join("gcroots");
        let roots = GcRootSymlinkDirectory::open(&dir, tmp.path()).expect("open");
        let hello = path("hello");
        roots.add(&hello).expect("add");
        std::os::unix::fs::symlink(
            tmp.path().join("leftover"),
            dir.join("ab").join(format!(".{HASH}-hello.interrupted")),
        )
        .expect("leftover temp symlink");

        let listed: Vec<StorePath> = roots
            .list_shard("ab")
            .expect("list")
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(listed, vec![hello]);
        assert!(roots.list_shard("zz").expect("missing shard").is_empty());
    }

    #[test]
    fn gc_roots_delete_old_temp_links_keeps_roots_and_young_temp_links() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path().join("gcroots");
        let roots = GcRootSymlinkDirectory::open(&dir, tmp.path()).expect("open");
        let hello = path("hello");
        roots.add(&hello).expect("add");
        let leftover = dir.join("ab").join(format!(".{HASH}-hello.interrupted"));
        std::os::unix::fs::symlink(tmp.path().join("leftover"), &leftover)
            .expect("leftover temp symlink");

        assert_eq!(roots.delete_old_temp_links("ab", 0).expect("young"), 0);
        assert!(std::fs::symlink_metadata(&leftover).is_ok());

        assert_eq!(roots.delete_old_temp_links("ab", i64::MAX).expect("old"), 1);
        assert!(std::fs::symlink_metadata(&leftover).is_err());
        assert!(roots.contains(&hello));
        assert_eq!(
            roots.delete_old_temp_links("zz", i64::MAX).expect("none"),
            0
        );
    }

    #[test]
    fn gc_roots_listing_skips_symlinks_removed_while_listing() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path().join("gcroots");
        let roots = GcRootSymlinkDirectory::open(&dir, tmp.path()).expect("open");
        let paths: Vec<StorePath> = (0..20)
            .map(|i| StorePath::from_base_path(&format!("ab{i:030}-hello")).expect("store path"))
            .collect();
        for path in &paths {
            roots.add(path).expect("add");
        }

        let mut entries = std::fs::read_dir(dir.join("ab")).expect("shard");
        let first = entries.next().expect("one entry");
        for path in &paths {
            roots.remove(path).expect("remove");
        }
        let listed = read_gc_root_symlinks(&dir.join("ab"), std::iter::once(first).chain(entries))
            .expect("a removed symlink is skipped");

        assert!(listed.is_empty(), "{listed:?}");
    }

    #[test]
    fn gc_roots_contains_only_links_to_the_store_path() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path().join("gcroots");
        let roots = GcRootSymlinkDirectory::open(&dir, tmp.path()).expect("open");
        let hello = path("hello");
        std::fs::create_dir_all(dir.join("ab")).expect("shard");
        std::os::unix::fs::symlink(
            tmp.path().join("elsewhere"),
            dir.join("ab").join(format!("{HASH}-hello")),
        )
        .expect("wrong symlink");

        assert!(!roots.contains(&hello));
        roots.add(&hello).expect("add replaces the wrong symlink");
        assert!(roots.contains(&hello));
    }
}
