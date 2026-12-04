/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The tree at the pinned commit is serialised as a NAR exactly like nix's git fetcher.
//! It is added to the store as `<hash>-source` without a nix process.

use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use git2::{ObjectType, Oid, Repository, Tree};
use gradient_wire::traits::WorkerStore;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddedFile {
    pub(crate) path: PathBuf,
    pub(crate) contents: Vec<u8>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExistingNixFiles {
    pub(crate) has_flake_nix: bool,
    pub(crate) has_default: bool,
    pub(crate) has_shell: bool,
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn add_git_tree(
    store: &dyn WorkerStore,
    repo_path: &str,
    commit: &str,
    added: Vec<AddedFile>,
) -> Result<String> {
    let repo_path = repo_path.to_owned();
    let commit = commit.to_owned();
    let nar = tokio::task::spawn_blocking(move || nar_of_commit(&repo_path, &commit, &added))
        .await
        .context("git export panicked")??;

    store.add_nar("source", nar).await
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn add_directory_to_store(
    store: &dyn WorkerStore,
    path: &str,
    added: Vec<AddedFile>,
) -> Result<String> {
    let root = LocalDirectorySource(PathBuf::from(path));
    let nar = tokio::task::spawn_blocking(move || nar_of_directory_with_added_files(&root, &added))
        .await
        .context("directory export panicked")??;

    store.add_nar("source", nar).await
}

pub(crate) fn nar_of_commit(repo_path: &str, commit: &str, added: &[AddedFile]) -> Result<Vec<u8>> {
    let repo = Repository::open(repo_path).with_context(|| format!("open {repo_path}"))?;
    let oid = Oid::from_str(commit).with_context(|| format!("invalid commit SHA: {commit}"))?;
    let tree = repo
        .find_commit(oid)
        .and_then(|c| c.tree())
        .with_context(|| format!("tree of {commit} in {repo_path}"))?;

    nar_of_directory_with_added_files(&RepositoryTree { repo: &repo, tree }, added)
}

fn nar_of_directory_with_added_files<D: NarSerializableDirectory>(
    root: &D,
    added: &[AddedFile],
) -> Result<Vec<u8>> {
    let added = added
        .iter()
        .map(|file| {
            let components = file
                .path
                .components()
                .map(|component| match component {
                    Component::Normal(name) => Ok(name.as_bytes()),
                    _ => anyhow::bail!("added file path {} is not relative", file.path.display()),
                })
                .collect::<Result<Vec<_>>>()?;
            Ok((components, file.contents.as_slice()))
        })
        .collect::<Result<Vec<_>>>()?;
    let added: Vec<NarFileToAdd<'_>> = added
        .iter()
        .map(|(components, contents)| (components.as_slice(), *contents))
        .collect();

    let mut nar = Vec::new();
    string(&mut nar, b"nix-archive-1");
    directory(Some(root), &added, &mut nar)?;

    Ok(nar)
}

pub(crate) fn find_flake_files_in_commit_tree(
    tree: &Tree<'_>,
    flake_dir: Option<&str>,
) -> Result<ExistingNixFiles> {
    let exists = |name: &str| {
        let path = Path::new(flake_dir.unwrap_or("")).join(name);
        match tree.get_path(&path) {
            Ok(_) => Ok(true),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(false),
            Err(e) => Err(e).with_context(|| format!("look up {}", path.display())),
        }
    };
    Ok(ExistingNixFiles {
        has_flake_nix: exists("flake.nix")?,
        has_default: exists("default.nix")?,
        has_shell: exists("shell.nix")?,
    })
}

pub(crate) fn read_regular_flake_lock_blob_from_commit_tree(
    fetched: &gradient_sources::FetchedCommitInTemporaryBareRepository,
    commit: &str,
    flake_dir: Option<&str>,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>> {
    let repo = fetched.repository();
    let tree = fetched.fetched_commit_tree()?;
    let path = std::path::Path::new(flake_dir.unwrap_or("")).join("flake.lock");
    let entry = match tree.get_path(&path) {
        Ok(entry) => entry,
        Err(e) if e.code() == git2::ErrorCode::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("look up {}", path.display())),
    };
    if !matches!(entry.filemode(), 0o100644 | 0o100755) {
        anyhow::bail!(
            "{} is not a regular file in commit {commit}",
            path.display()
        );
    }
    let (size, _) = repo
        .odb()
        .and_then(|odb| odb.read_header(entry.id()))
        .with_context(|| format!("look up {}", path.display()))?;
    if size as u64 > max_bytes {
        anyhow::bail!(
            "{} in commit {commit} is larger than {max_bytes} bytes",
            path.display()
        );
    }
    let blob = repo
        .find_blob(entry.id())
        .with_context(|| format!("read {}", path.display()))?;
    Ok(Some(blob.content().to_vec()))
}

enum DirectoryEntry<D> {
    Directory(D),
    FileOrSymlink { contents: Vec<u8>, mode: i32 },
    EmptyDirectory,
}

trait NarSerializableDirectory: Sized {
    fn entries(&self) -> Result<Vec<(Vec<u8>, DirectoryEntry<Self>)>>;
}

struct RepositoryTree<'r> {
    repo: &'r Repository,
    tree: Tree<'r>,
}

impl NarSerializableDirectory for RepositoryTree<'_> {
    fn entries(&self) -> Result<Vec<(Vec<u8>, DirectoryEntry<Self>)>> {
        self.tree
            .iter()
            .map(|entry| {
                let node = match entry.kind() {
                    Some(ObjectType::Tree) => DirectoryEntry::Directory(RepositoryTree {
                        repo: self.repo,
                        tree: self.repo.find_tree(entry.id())?,
                    }),
                    Some(ObjectType::Blob) => DirectoryEntry::FileOrSymlink {
                        contents: self.repo.find_blob(entry.id())?.content().to_vec(),
                        mode: entry.filemode(),
                    },
                    Some(ObjectType::Commit) => DirectoryEntry::EmptyDirectory,
                    other => anyhow::bail!(
                        "unexpected tree entry {other:?} at {}",
                        String::from_utf8_lossy(entry.name_bytes())
                    ),
                };
                Ok((entry.name_bytes().to_vec(), node))
            })
            .collect()
    }
}

struct LocalDirectorySource(PathBuf);

impl NarSerializableDirectory for LocalDirectorySource {
    fn entries(&self) -> Result<Vec<(Vec<u8>, DirectoryEntry<Self>)>> {
        use std::os::unix::fs::PermissionsExt as _;

        std::fs::read_dir(&self.0)
            .with_context(|| format!("read directory {}", self.0.display()))?
            .map(|entry| {
                let path = entry?.path();
                let metadata = std::fs::symlink_metadata(&path)
                    .with_context(|| format!("stat {}", path.display()))?;
                let file_type = metadata.file_type();
                let node = if file_type.is_dir() {
                    DirectoryEntry::Directory(LocalDirectorySource(path.clone()))
                } else if file_type.is_symlink() {
                    DirectoryEntry::FileOrSymlink {
                        contents: std::fs::read_link(&path)?.as_os_str().as_bytes().to_vec(),
                        mode: 0o120000,
                    }
                } else if file_type.is_file() {
                    let executable = metadata.permissions().mode() & 0o111 != 0;
                    DirectoryEntry::FileOrSymlink {
                        contents: std::fs::read(&path)
                            .with_context(|| format!("read {}", path.display()))?,
                        mode: if executable { 0o100755 } else { 0o100644 },
                    }
                } else {
                    anyhow::bail!("{} is not a file, directory or symlink", path.display());
                };
                let name = path.file_name().unwrap_or_default().as_bytes().to_vec();
                Ok((name, node))
            })
            .collect()
    }
}

type NarFileToAdd<'a> = (&'a [&'a [u8]], &'a [u8]);

/// NAR entries are in byte order of their names. Git is ordering a subtree as if its
/// name ended in `/`. A submodule is an empty directory, matching nix without
/// `submodules=true`.
fn directory<D: NarSerializableDirectory>(
    dir: Option<&D>,
    added: &[NarFileToAdd<'_>],
    nar: &mut Vec<u8>,
) -> Result<()> {
    let mut entries: BTreeMap<Vec<u8>, DirectoryEntry<D>> = match dir {
        Some(dir) => dir.entries()?.into_iter().collect(),
        None => BTreeMap::new(),
    };
    let mut nested: BTreeMap<&[u8], Vec<NarFileToAdd<'_>>> = BTreeMap::new();
    for (components, contents) in added {
        match components {
            [name] => {
                entries.insert(
                    name.to_vec(),
                    DirectoryEntry::FileOrSymlink {
                        contents: contents.to_vec(),
                        mode: 0o100644,
                    },
                );
            }
            [name, rest @ ..] => {
                entries
                    .entry(name.to_vec())
                    .or_insert(DirectoryEntry::EmptyDirectory);
                nested.entry(*name).or_default().push((rest, *contents));
            }
            [] => {}
        }
    }

    string(nar, b"(");
    string(nar, b"type");
    string(nar, b"directory");
    for (name, node) in entries {
        string(nar, b"entry");
        string(nar, b"(");
        string(nar, b"name");
        string(nar, &name);
        string(nar, b"node");
        let below = nested.remove(name.as_slice()).unwrap_or_default();
        match node {
            DirectoryEntry::Directory(subdirectory) => directory(Some(&subdirectory), &below, nar)?,
            DirectoryEntry::EmptyDirectory => directory::<D>(None, &below, nar)?,
            DirectoryEntry::FileOrSymlink { .. } if !below.is_empty() => anyhow::bail!(
                "{} is a file, so no file can be added below it",
                String::from_utf8_lossy(&name)
            ),
            DirectoryEntry::FileOrSymlink { contents, mode } => blob(&contents, mode, nar),
        }
        string(nar, b")");
    }
    string(nar, b")");

    Ok(())
}

fn blob(content: &[u8], mode: i32, nar: &mut Vec<u8>) {
    string(nar, b"(");
    string(nar, b"type");
    if mode == 0o120000 {
        string(nar, b"symlink");
        string(nar, b"target");
        string(nar, content);
    } else {
        string(nar, b"regular");
        if mode & 0o111 != 0 {
            string(nar, b"executable");
            string(nar, b"");
        }
        string(nar, b"contents");
        string(nar, content);
    }
    string(nar, b")");
}

fn string(nar: &mut Vec<u8>, bytes: &[u8]) {
    nar.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    nar.extend_from_slice(bytes);
    nar.resize(nar.len() + (8 - bytes.len() % 8) % 8, 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest as _, Sha256};
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Command;

    fn git(repo: &std::path::Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn head(repo: &std::path::Path) -> String {
        let out = Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        std::fs::create_dir_all(repo.join("a")).unwrap();
        std::fs::create_dir_all(repo.join("sub/deep")).unwrap();
        std::fs::write(repo.join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        std::fs::write(repo.join("a/file.txt"), "hello\n").unwrap();
        std::fs::write(repo.join("a-b"), "x").unwrap();
        std::fs::write(repo.join("run.sh"), "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(repo.join("run.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        std::os::unix::fs::symlink("a/file.txt", repo.join("link")).unwrap();
        std::fs::write(repo.join("sub/deep/empty"), "").unwrap();
        git(repo, &["init", "-q", "-b", "main"]);
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "init"]);

        dir
    }

    #[test]
    fn the_export_hashes_to_what_nix_fetches_for_the_same_commit() {
        let dir = fixture();
        let nar = nar_of_commit(dir.path().to_str().unwrap(), &head(dir.path()), &[]).unwrap();
        assert_eq!(nar.len(), 1824);
        assert_eq!(
            sha256_hex(&nar),
            "b4bb697e62a8154b2ad81776bf425117d20aa2558b211dcf8044edcbed41bc6e"
        );
    }

    #[test]
    fn a_submodule_is_an_empty_directory() {
        let dir = fixture();
        let first = head(dir.path());
        git(
            dir.path(),
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{first},vendor/lib"),
            ],
        );
        git(dir.path(), &["commit", "-q", "-m", "gitlink"]);
        let nar = nar_of_commit(dir.path().to_str().unwrap(), &head(dir.path()), &[]).unwrap();
        assert_eq!(nar.len(), 2160);
        assert_eq!(
            sha256_hex(&nar),
            "1bac9e1ddfd99cdc279288801613d4ac90a302bcb6877058d4098a5ae1fe8e7d"
        );
    }

    #[test]
    fn a_nar_string_is_length_prefixed_and_padded_to_eight() {
        let mut nar = Vec::new();
        string(&mut nar, b"regular");
        assert_eq!(
            nar,
            [
                7, 0, 0, 0, 0, 0, 0, 0, b'r', b'e', b'g', b'u', b'l', b'a', b'r', 0
            ]
        );
        string(&mut nar, b"");
        assert_eq!(&nar[16..], [0; 8]);
    }

    fn added(path: &str, contents: &str) -> AddedFile {
        AddedFile {
            path: PathBuf::from(path),
            contents: contents.as_bytes().to_vec(),
        }
    }

    #[test]
    fn in_memory_added_files_produce_same_nar_as_real_commit() {
        let dir = fixture();
        let repo = dir.path();
        let before = head(repo);
        let files = [
            added("flake.nix", "{ outputs = _: { generated = true; }; }\n"),
            added("a/flake.lock", "{}\n"),
            added("new/dir/flake.nix", "{}\n"),
        ];

        let in_memory = nar_of_commit(repo.to_str().unwrap(), &before, &files).unwrap();

        for file in &files {
            std::fs::create_dir_all(repo.join(&file.path).parent().unwrap()).unwrap();
            std::fs::write(repo.join(&file.path), &file.contents).unwrap();
        }
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "generated"]);
        let committed = nar_of_commit(repo.to_str().unwrap(), &head(repo), &[]).unwrap();

        assert_eq!(in_memory, committed);
    }

    #[test]
    fn local_checkout_nar_equals_commit_nar() {
        let dir = fixture();
        let repo = dir.path();
        let checkout = tempfile::tempdir().unwrap();
        let mut git_archive_child = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["archive", "--format=tar", "HEAD"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let unpacked = Command::new("tar")
            .arg("-x")
            .arg("-C")
            .arg(checkout.path())
            .stdin(git_archive_child.stdout.take().unwrap())
            .status()
            .unwrap();
        assert!(unpacked.success());
        assert!(git_archive_child.wait().unwrap().success());
        let files = [added("flake.lock", "{}\n")];

        let local = nar_of_directory_with_added_files(
            &LocalDirectorySource(checkout.path().into()),
            &files,
        )
        .unwrap();
        let committed = nar_of_commit(repo.to_str().unwrap(), &head(repo), &files).unwrap();

        assert_eq!(local, committed);
    }

    #[test]
    fn detects_flake_files_in_commit_tree() {
        let dir = fixture();
        let repo = dir.path();
        std::fs::create_dir_all(repo.join("legacy")).unwrap();
        std::fs::write(repo.join("legacy/default.nix"), "{}\n").unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "legacy"]);
        let opened = Repository::open(repo).unwrap();
        let tree = opened.head().unwrap().peel_to_tree().unwrap();

        assert_eq!(
            find_flake_files_in_commit_tree(&tree, None).unwrap(),
            ExistingNixFiles {
                has_flake_nix: true,
                has_default: false,
                has_shell: false,
            }
        );
        assert_eq!(
            find_flake_files_in_commit_tree(&tree, Some("legacy")).unwrap(),
            ExistingNixFiles {
                has_flake_nix: false,
                has_default: true,
                has_shell: false,
            }
        );
    }

    #[test]
    fn add_file_below_regular_file_is_error() {
        let dir = fixture();
        let files = [added("a-b/flake.nix", "{}\n")];
        assert!(nar_of_commit(dir.path().to_str().unwrap(), &head(dir.path()), &files).is_err());
    }
}
