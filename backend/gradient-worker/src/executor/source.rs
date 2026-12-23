/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The tree at the pinned commit is serialised as a NAR exactly like nix's git fetcher.
//! It is added to the store as `<hash>-source` without a nix process.

use std::collections::BTreeMap;
use std::io::{self, BufWriter, Read as _, Seek as _, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, PathBuf};

use anyhow::{Context, Result};
use git2::{ObjectType, Oid, Repository, Tree};
use gradient_sources::legacy_flake::ExistingNixFiles;
use gradient_sources::{check_caller_waiting, run_cancellable_git_operation};
use gradient_wire::traits::{FinishedNarArchive, WorkerStore};
use sha2::{Digest as _, Sha256};

use super::failure::BuildError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddedFile {
    pub(crate) path: PathBuf,
    pub(crate) contents: Vec<u8>,
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn add_git_tree(
    store: &dyn WorkerStore,
    repo_path: &str,
    commit: &str,
    submodule_commits_by_path: BTreeMap<PathBuf, Oid>,
    added: Vec<AddedFile>,
) -> Result<String> {
    let repo_path = repo_path.to_owned();
    let commit = commit.to_owned();
    let nar = run_cancellable_git_operation(move || {
        HashingNarWriter::write_to_temporary_file(|nar| {
            write_nar_of_commit(&repo_path, &commit, &submodule_commits_by_path, &added, nar)
        })
    })
    .await
    .context("git export panicked")??;

    Ok(store
        .add_nar("source", nar)
        .await
        .map_err(BuildError::transient)?)
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn add_directory_to_store(
    store: &dyn WorkerStore,
    path: &str,
    added: Vec<AddedFile>,
) -> Result<String> {
    let metadata = tokio::fs::symlink_metadata(path)
        .await
        .with_context(|| format!("open {path}"))?;
    anyhow::ensure!(
        metadata.is_dir(),
        "The uploaded source {path} is not a directory."
    );
    let root = LocalDirectorySource(PathBuf::from(path));
    let nar = run_cancellable_git_operation(move || {
        HashingNarWriter::write_to_temporary_file(|nar| {
            write_nar_of_directory_with_added_files(&root, &added, nar)
        })
    })
    .await
    .context("directory export panicked")??;

    Ok(store
        .add_nar("source", nar)
        .await
        .map_err(BuildError::transient)?)
}

struct HashingNarWriter {
    file: BufWriter<std::fs::File>,
    hasher: Sha256,
    size: u64,
}

impl HashingNarWriter {
    fn write_to_temporary_file(
        write: impl FnOnce(&mut dyn Write) -> Result<()>,
    ) -> Result<FinishedNarArchive> {
        let file = tempfile::tempfile().context("create the temporary NAR file")?;
        let mut nar = Self {
            file: BufWriter::with_capacity(1024 * 1024, file),
            hasher: Sha256::new(),
            size: 0,
        };
        write(&mut nar)?;
        let mut file = nar
            .file
            .into_inner()
            .context("write the temporary NAR file")?;
        file.rewind().context("read the temporary NAR file")?;
        Ok(FinishedNarArchive {
            file,
            sha256: nar.hasher.finalize().into(),
            size: nar.size,
        })
    }
}

impl Write for HashingNarWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        check_caller_waiting()?;
        let written = self.file.write(bytes)?;
        self.hasher.update(&bytes[..written]);
        self.size += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn write_nar_of_commit(
    repo_path: &str,
    commit: &str,
    submodule_commits_by_path: &BTreeMap<PathBuf, Oid>,
    added: &[AddedFile],
    nar: &mut dyn Write,
) -> Result<()> {
    let repo = Repository::open(repo_path).with_context(|| format!("open {repo_path}"))?;
    let oid = Oid::from_str(commit).with_context(|| format!("invalid commit SHA: {commit}"))?;
    let tree = repo
        .find_commit(oid)
        .and_then(|c| c.tree())
        .with_context(|| format!("tree of {commit} in {repo_path}"))?;
    let root = RepositoryTree {
        repo: &repo,
        tree,
        path: PathBuf::new(),
        submodule_commits_by_path,
    };

    write_nar_of_directory_with_added_files(&root, added, nar)
}

fn write_nar_of_directory_with_added_files<D: NarSerializableDirectory>(
    root: &D,
    added: &[AddedFile],
    nar: &mut dyn Write,
) -> Result<()> {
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

    string(nar, b"nix-archive-1")?;
    directory(Some(root), &added, nar)
}

pub(crate) fn find_flake_files_in_tree(tree: Option<&Tree<'_>>) -> ExistingNixFiles {
    let exists = |name: &str| tree.is_some_and(|tree| tree.get_name(name).is_some());
    ExistingNixFiles {
        has_flake_nix: exists("flake.nix"),
        has_default_nix: exists("default.nix"),
        has_shell_nix: exists("shell.nix"),
        has_release_nix: exists("release.nix"),
    }
}

pub(crate) fn read_flake_lock_blob(
    repo: &Repository,
    tree: Option<&Tree<'_>>,
    commit: &str,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>> {
    let Some(entry) = tree.and_then(|tree| tree.get_name("flake.lock")) else {
        return Ok(None);
    };
    if !matches!(entry.filemode(), 0o100644 | 0o100755) {
        anyhow::bail!("flake.lock is not a regular file in commit {commit}");
    }
    let (size, _) = repo
        .odb()
        .and_then(|odb| odb.read_header(entry.id()))
        .context("look up flake.lock")?;
    if size as u64 > max_bytes {
        anyhow::bail!("flake.lock in commit {commit} is larger than {max_bytes} bytes");
    }
    let blob = repo.find_blob(entry.id()).context("read flake.lock")?;
    Ok(Some(blob.content().to_vec()))
}

enum DirectoryEntry<D: NarSerializableDirectory> {
    Directory(D),
    File { file: D::File, mode: i32 },
    AddedFile(Vec<u8>),
    EmptyDirectory,
}

trait NarSerializableDirectory: Sized {
    type File;

    fn entries(&self) -> Result<Vec<(Vec<u8>, DirectoryEntry<Self>)>>;

    fn write_file_contents(&self, file: &Self::File, nar: &mut dyn Write) -> Result<()>;
}

struct RepositoryTree<'r> {
    repo: &'r Repository,
    tree: Tree<'r>,
    path: PathBuf,
    submodule_commits_by_path: &'r BTreeMap<PathBuf, Oid>,
}

impl<'r> RepositoryTree<'r> {
    fn below(&self, name: &[u8], tree: Tree<'r>) -> Self {
        RepositoryTree {
            repo: self.repo,
            tree,
            path: self.path.join(std::ffi::OsStr::from_bytes(name)),
            submodule_commits_by_path: self.submodule_commits_by_path,
        }
    }
}

impl NarSerializableDirectory for RepositoryTree<'_> {
    type File = Oid;

    fn write_file_contents(&self, blob: &Oid, nar: &mut dyn Write) -> Result<()> {
        string(nar, self.repo.find_blob(*blob)?.content())
    }

    fn entries(&self) -> Result<Vec<(Vec<u8>, DirectoryEntry<Self>)>> {
        self.tree
            .iter()
            .map(|entry| {
                let name = entry.name_bytes();
                let node = match entry.kind() {
                    Some(ObjectType::Tree) => DirectoryEntry::Directory(
                        self.below(name, self.repo.find_tree(entry.id())?),
                    ),
                    Some(ObjectType::Blob) => DirectoryEntry::File {
                        file: entry.id(),
                        mode: entry.filemode(),
                    },
                    Some(ObjectType::Commit) => {
                        let path = self.path.join(std::ffi::OsStr::from_bytes(name));
                        match self.submodule_commits_by_path.get(&path) {
                            Some(commit) => DirectoryEntry::Directory(
                                self.below(name, self.repo.find_commit(*commit)?.tree()?),
                            ),
                            None => DirectoryEntry::EmptyDirectory,
                        }
                    }
                    other => anyhow::bail!(
                        "unexpected tree entry {other:?} at {}",
                        String::from_utf8_lossy(entry.name_bytes())
                    ),
                };
                Ok((name.to_vec(), node))
            })
            .collect()
    }
}

struct LocalDirectorySource(PathBuf);

impl NarSerializableDirectory for LocalDirectorySource {
    type File = PathBuf;

    fn write_file_contents(&self, path: &PathBuf, nar: &mut dyn Write) -> Result<()> {
        let reading = || format!("read {}", path.display());
        if std::fs::symlink_metadata(path)
            .with_context(reading)?
            .is_symlink()
        {
            let target = std::fs::read_link(path).with_context(reading)?;
            return string(nar, target.as_os_str().as_bytes());
        }
        let file = std::fs::File::open(path).with_context(reading)?;
        let size = file.metadata().with_context(reading)?.len();
        nar.write_all(&size.to_le_bytes())?;
        let copied = io::copy(&mut file.take(size), nar).with_context(reading)?;
        anyhow::ensure!(copied == size, "{} shrank during the read", path.display());
        padding(nar, size)
    }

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
                    DirectoryEntry::File {
                        file: path.clone(),
                        mode: 0o120000,
                    }
                } else if file_type.is_file() {
                    let executable = metadata.permissions().mode() & 0o111 != 0;
                    DirectoryEntry::File {
                        file: path.clone(),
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

/// NAR entries sort by the byte order of their names. Subtrees sort as if their name ended
/// in `/`. Submodules hold the tree of the commit that was fetched. Without a fetch they
/// become an empty directory. The results agree with nix both with and without
/// `submodules=1`.
fn directory<D: NarSerializableDirectory>(
    dir: Option<&D>,
    added: &[NarFileToAdd<'_>],
    nar: &mut dyn Write,
) -> Result<()> {
    let mut entries: BTreeMap<Vec<u8>, DirectoryEntry<D>> = match dir {
        Some(dir) => dir.entries()?.into_iter().collect(),
        None => BTreeMap::new(),
    };
    let mut nested: BTreeMap<&[u8], Vec<NarFileToAdd<'_>>> = BTreeMap::new();
    for (components, contents) in added {
        match components {
            [name] => {
                entries.insert(name.to_vec(), DirectoryEntry::AddedFile(contents.to_vec()));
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

    for token in ["(", "type", "directory"] {
        string(nar, token.as_bytes())?;
    }
    for (name, node) in entries {
        for token in ["entry", "(", "name"] {
            string(nar, token.as_bytes())?;
        }
        string(nar, &name)?;
        string(nar, b"node")?;
        let below = nested.remove(name.as_slice()).unwrap_or_default();
        match (node, dir) {
            (DirectoryEntry::Directory(subdirectory), _) => {
                directory(Some(&subdirectory), &below, nar)?;
            }
            (DirectoryEntry::EmptyDirectory, _) => directory::<D>(None, &below, nar)?,
            _ if !below.is_empty() => anyhow::bail!(
                "{} is a file, so no file can be added below it",
                String::from_utf8_lossy(&name)
            ),
            (DirectoryEntry::File { file, mode }, Some(dir)) => {
                blob(mode, nar, |nar| dir.write_file_contents(&file, nar))?;
            }
            (DirectoryEntry::File { .. }, None) => {}
            (DirectoryEntry::AddedFile(contents), _) => {
                blob(0o100644, nar, |nar| string(nar, &contents))?;
            }
        }
        string(nar, b")")?;
    }
    string(nar, b")")
}

fn blob(
    mode: i32,
    nar: &mut dyn Write,
    write_contents: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    let tokens: &[&str] = match mode {
        0o120000 => &["(", "type", "symlink", "target"],
        mode if mode & 0o111 != 0 => &["(", "type", "regular", "executable", "", "contents"],
        _ => &["(", "type", "regular", "contents"],
    };
    for token in tokens {
        string(nar, token.as_bytes())?;
    }
    write_contents(nar)?;
    string(nar, b")")
}

fn string(nar: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    nar.write_all(&(bytes.len() as u64).to_le_bytes())?;
    nar.write_all(bytes)?;
    padding(nar, bytes.len() as u64)
}

fn padding(nar: &mut dyn Write, written: u64) -> Result<()> {
    let missing = (8 - written % 8) % 8;
    Ok(nar.write_all(&[0; 8][..missing as usize])?)
}

#[cfg(test)]
pub(crate) fn nar_of_commit(
    repo_path: &str,
    commit: &str,
    submodule_commits_by_path: &BTreeMap<PathBuf, Oid>,
    added: &[AddedFile],
) -> Result<Vec<u8>> {
    let mut nar = Vec::new();
    write_nar_of_commit(
        repo_path,
        commit,
        submodule_commits_by_path,
        added,
        &mut nar,
    )?;
    Ok(nar)
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[tokio::test]
    async fn only_a_directory_is_added_as_an_uploaded_source() {
        let dir = fixture();
        let link = dir.path().join("root-link");
        std::os::unix::fs::symlink("/etc", &link).unwrap();
        let store = gradient_test_support::fakes::worker_store::FakeWorkerStore::new();

        let error = add_directory_to_store(&store, link.to_str().unwrap(), Vec::new())
            .await
            .unwrap_err();
        assert!(
            error.to_string().ends_with("is not a directory."),
            "{error}"
        );

        add_directory_to_store(&store, dir.path().join("a").to_str().unwrap(), Vec::new())
            .await
            .unwrap();
    }

    #[test]
    fn the_export_hashes_to_what_nix_fetches_for_the_same_commit() {
        let dir = fixture();
        let nar = nar_of_commit(
            dir.path().to_str().unwrap(),
            &head(dir.path()),
            &BTreeMap::new(),
            &[],
        )
        .unwrap();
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
        let nar = nar_of_commit(
            dir.path().to_str().unwrap(),
            &head(dir.path()),
            &BTreeMap::new(),
            &[],
        )
        .unwrap();
        assert_eq!(nar.len(), 2160);
        assert_eq!(
            sha256_hex(&nar),
            "1bac9e1ddfd99cdc279288801613d4ac90a302bcb6877058d4098a5ae1fe8e7d"
        );
    }

    #[test]
    fn a_fetched_submodule_has_the_files_of_its_commit() {
        let dir = fixture();
        let repo = dir.path();
        let first = head(repo);
        git(
            repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{first},vendor/lib"),
            ],
        );
        git(repo, &["commit", "-q", "-m", "gitlink"]);
        let with_gitlink = head(repo);
        git(repo, &["rm", "-q", "--cached", "vendor/lib"]);
        git(repo, &["read-tree", "--prefix=vendor/lib/", &first]);
        git(repo, &["commit", "-q", "-m", "vendored"]);
        let submodule_commits_by_path =
            BTreeMap::from([(PathBuf::from("vendor/lib"), Oid::from_str(&first).unwrap())]);

        let fetched = nar_of_commit(
            repo.to_str().unwrap(),
            &with_gitlink,
            &submodule_commits_by_path,
            &[],
        )
        .unwrap();
        let vendored =
            nar_of_commit(repo.to_str().unwrap(), &head(repo), &BTreeMap::new(), &[]).unwrap();

        assert_eq!(fetched, vendored);
    }

    #[test]
    fn a_nar_string_is_length_prefixed_and_padded_to_eight() {
        let mut nar = Vec::new();
        string(&mut nar, b"regular").unwrap();
        assert_eq!(
            nar,
            [
                7, 0, 0, 0, 0, 0, 0, 0, b'r', b'e', b'g', b'u', b'l', b'a', b'r', 0
            ]
        );
        string(&mut nar, b"").unwrap();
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

        let in_memory =
            nar_of_commit(repo.to_str().unwrap(), &before, &BTreeMap::new(), &files).unwrap();

        for file in &files {
            std::fs::create_dir_all(repo.join(&file.path).parent().unwrap()).unwrap();
            std::fs::write(repo.join(&file.path), &file.contents).unwrap();
        }
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "generated"]);
        let committed =
            nar_of_commit(repo.to_str().unwrap(), &head(repo), &BTreeMap::new(), &[]).unwrap();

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

        let archive = HashingNarWriter::write_to_temporary_file(|nar| {
            write_nar_of_directory_with_added_files(
                &LocalDirectorySource(checkout.path().into()),
                &files,
                nar,
            )
        })
        .unwrap();
        let mut local = Vec::new();
        (&archive.file).read_to_end(&mut local).unwrap();
        let committed = nar_of_commit(
            repo.to_str().unwrap(),
            &head(repo),
            &BTreeMap::new(),
            &files,
        )
        .unwrap();

        assert_eq!(local, committed);
        assert_eq!(archive.size, local.len() as u64);
        assert_eq!(archive.sha256[..], Sha256::digest(&local)[..]);
    }

    #[test]
    fn detects_flake_files_in_commit_tree() {
        let dir = fixture();
        let repo = dir.path();
        std::fs::create_dir_all(repo.join("legacy")).unwrap();
        std::fs::write(repo.join("legacy/default.nix"), "{}\n").unwrap();
        std::fs::write(repo.join("legacy/release.nix"), "{}\n").unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "legacy"]);
        let opened = Repository::open(repo).unwrap();
        let tree = opened.head().unwrap().peel_to_tree().unwrap();

        assert_eq!(
            find_flake_files_in_tree(Some(&tree)),
            ExistingNixFiles {
                has_flake_nix: true,
                ..ExistingNixFiles::default()
            }
        );
        assert_eq!(
            find_flake_files_in_tree(Some(
                &opened
                    .find_tree(tree.get_name("legacy").unwrap().id())
                    .unwrap()
            )),
            ExistingNixFiles {
                has_default_nix: true,
                has_release_nix: true,
                ..ExistingNixFiles::default()
            }
        );
    }

    #[test]
    fn add_file_below_regular_file_is_error() {
        let dir = fixture();
        let files = [added("a-b/flake.nix", "{}\n")];
        assert!(
            nar_of_commit(
                dir.path().to_str().unwrap(),
                &head(dir.path()),
                &BTreeMap::new(),
                &files
            )
            .is_err()
        );
    }
}
