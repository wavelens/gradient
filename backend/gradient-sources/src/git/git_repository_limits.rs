/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::git_network_limits::blocking_git_fetch_limit_exceeded_reason_before_connect;
use anyhow::{Context, Result, bail, ensure};
use git2::{ObjectType, Oid, Repository, Tree};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

const GIB: u64 = 1024 * 1024 * 1024;
const MAX_UNPACKED_ENTRIES: u64 = 2_000_000;
const MAX_UNPACKED_BYTES: u64 = 16 * GIB;
const MAX_UNPACKED_FILE_BYTES: u64 = 2 * GIB;
pub(crate) const MAX_DIRECTORY_DEPTH: usize = 256;
const MAX_SUBMODULES: usize = 1000;
const MAX_SUBMODULE_DEPTH: usize = 32;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct RepositoryLimitExceeded(pub String);

#[derive(Debug, Default)]
pub(crate) struct UnpackedRepositoryTotals {
    entries: u64,
    bytes: u64,
    submodules: usize,
}

impl UnpackedRepositoryTotals {
    pub(super) fn add_submodule(&mut self, depth: usize) -> Result<()> {
        self.submodules += 1;
        ensure!(
            self.submodules <= MAX_SUBMODULES,
            RepositoryLimitExceeded(format!(
                "The repository has more than {MAX_SUBMODULES} submodules."
            ))
        );
        ensure!(
            depth <= MAX_SUBMODULE_DEPTH,
            RepositoryLimitExceeded(format!(
                "Repository submodules nest deeper than {MAX_SUBMODULE_DEPTH} levels."
            ))
        );
        Ok(())
    }

    pub(super) fn add_tree_usage(
        &mut self,
        repository: &Repository,
        tree: &Tree<'_>,
        submodule_commits_by_path: &BTreeMap<PathBuf, Oid>,
    ) -> Result<()> {
        let objects = repository.odb().context("open the Git objects")?;
        let mut unvisited = vec![(PathBuf::new(), tree.id(), 1)];
        while let Some((path, tree, depth)) = unvisited.pop() {
            if let Some(reason) = blocking_git_fetch_limit_exceeded_reason_before_connect() {
                bail!(reason);
            }
            ensure!(
                depth <= MAX_DIRECTORY_DEPTH,
                RepositoryLimitExceeded(format!(
                    "Repository directories nest deeper than {MAX_DIRECTORY_DEPTH} levels."
                ))
            );
            for entry in &repository.find_tree(tree)? {
                self.add_entry()?;
                let path = path.join(OsStr::from_bytes(entry.name_bytes()));
                match entry.kind() {
                    Some(ObjectType::Tree) => unvisited.push((path, entry.id(), depth + 1)),
                    Some(ObjectType::Commit) => {
                        if let Some(commit) = submodule_commits_by_path.get(&path) {
                            let tree = repository.find_commit(*commit)?.tree_id();
                            unvisited.push((path, tree, depth + 1));
                        }
                    }
                    _ => self.add_file(objects.read_header(entry.id())?.0 as u64)?,
                }
            }
        }
        Ok(())
    }

    pub(crate) fn add_entry(&mut self) -> Result<()> {
        self.entries += 1;
        ensure!(
            self.entries <= MAX_UNPACKED_ENTRIES,
            RepositoryLimitExceeded(format!(
                "The repository's files and directories exceed {MAX_UNPACKED_ENTRIES} once unpacked."
            ))
        );
        Ok(())
    }

    pub(crate) fn add_file(&mut self, bytes: u64) -> Result<()> {
        ensure!(
            bytes <= MAX_UNPACKED_FILE_BYTES,
            RepositoryLimitExceeded(format!(
                "The repository has a file larger than {} GiB.",
                MAX_UNPACKED_FILE_BYTES / GIB
            ))
        );
        self.bytes += bytes;
        ensure!(
            self.bytes <= MAX_UNPACKED_BYTES,
            RepositoryLimitExceeded(format!(
                "Files in this repository unpack to more than {} GiB.",
                MAX_UNPACKED_BYTES / GIB
            ))
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::submodules::fetch_submodules_into_repository;
    use gradient_types::RepositoryUrl;

    fn nested_directories(repository: &Repository, names: &[&str], levels: usize) -> Oid {
        let blob = repository.blob(b"x").unwrap();
        let mut id = blob;
        for level in 0..levels {
            let mode = if level == 0 { 0o100644 } else { 0o040000 };
            let mut tree = repository.treebuilder(None).unwrap();
            for name in names {
                tree.insert(name, id, mode).unwrap();
            }
            id = tree.write().unwrap();
        }
        id
    }

    fn usage_error(names: &[&str], levels: usize) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        let repository = Repository::init_bare(dir.path()).unwrap();
        let tree = nested_directories(&repository, names, levels);
        UnpackedRepositoryTotals::default()
            .add_tree_usage(
                &repository,
                &repository.find_tree(tree).unwrap(),
                &BTreeMap::new(),
            )
            .err()
            .map(|error| error.downcast::<RepositoryLimitExceeded>().unwrap().0)
    }

    #[test]
    fn a_small_repository_with_billions_of_files_or_deep_directories_is_refused() {
        let ten = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
        assert!(usage_error(&ten, 9).unwrap().contains("once unpacked"));
        assert!(usage_error(&["d"], 300).unwrap().contains("nest deeper"));
        assert_eq!(usage_error(&ten, 4), None);
    }

    #[test]
    fn files_above_the_size_limits_are_refused() {
        let mut totals = UnpackedRepositoryTotals::default();
        assert!(totals.add_file(MAX_UNPACKED_FILE_BYTES + 1).is_err());
        for _ in 0..8 {
            totals.add_file(MAX_UNPACKED_FILE_BYTES).unwrap();
        }
        assert!(totals.add_file(1).is_err());
    }

    #[test]
    fn submodules_that_double_on_every_level_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let repository = Repository::init_bare(dir.path()).unwrap();
        let author = git2::Signature::now("Ada", "ada@example.com").unwrap();
        let name = dir.path().file_name().unwrap().to_str().unwrap();
        let gitmodules = ["a", "b"]
            .map(|path| format!("[submodule \"{path}\"]\npath = {path}\nurl = ../{name}\n"))
            .concat();
        let gitmodules = repository.blob(gitmodules.as_bytes()).unwrap();
        let mut commit = None;
        for level in 0..20 {
            let mut tree = repository.treebuilder(None).unwrap();
            if let Some(commit) = commit {
                tree.insert(".gitmodules", gitmodules, 0o100644).unwrap();
                tree.insert("a", commit, 0o160000).unwrap();
                tree.insert("b", commit, 0o160000).unwrap();
            }
            let tree = repository.find_tree(tree.write().unwrap()).unwrap();
            commit = Some(
                repository
                    .commit(
                        Some(&format!("refs/heads/{level}")),
                        &author,
                        &author,
                        "c",
                        &tree,
                        &[],
                    )
                    .unwrap(),
            );
        }
        let tree = repository
            .find_commit(commit.unwrap())
            .unwrap()
            .tree()
            .unwrap();
        let fetched = tempfile::tempdir().unwrap();
        let fetched = Repository::init_bare(fetched.path()).unwrap();
        fetched
            .odb()
            .unwrap()
            .add_disk_alternate(repository.path().join("objects").to_str().unwrap())
            .unwrap();
        let error = fetch_submodules_into_repository(
            &fetched,
            &fetched.find_tree(tree.id()).unwrap(),
            &RepositoryUrl::local_test_repository(dir.path()),
            None,
            &mut UnpackedRepositoryTotals::default(),
            &mut BTreeMap::new(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("submodules"), "{error:#}");
    }
}
