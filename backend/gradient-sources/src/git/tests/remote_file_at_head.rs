/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::super::git_credentials::GitOperationCredentials;
use super::super::remote_file_at_head::{FileAtHead, read_remote_head_file_blocking};
use crate::SourceError;
use gradient_types::RepositoryUrl;

fn commit_tree_entry(repo: &git2::Repository, name: &str, contents: &str, mode: i32) -> git2::Oid {
    let signature = git2::Signature::now("Ada", "ada@example.com").unwrap();
    let mut tree = repo.treebuilder(None).unwrap();
    tree.insert(name, repo.blob(contents.as_bytes()).unwrap(), mode)
        .unwrap();
    let tree = repo.find_tree(tree.write().unwrap()).unwrap();
    repo.commit(
        Some("refs/heads/trunk"),
        &signature,
        &signature,
        "config",
        &tree,
        &[],
    )
    .unwrap()
}

fn read_from_repository_with(
    name: &str,
    contents: &str,
    mode: i32,
) -> (git2::Oid, Result<FileAtHead, SourceError>) {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(dir.path()).unwrap();
    repo.set_head("refs/heads/trunk").unwrap();
    let commit = commit_tree_entry(&repo, name, contents, mode);
    let read = read_remote_head_file_blocking(
        &RepositoryUrl::local_test_repository(dir.path()),
        &GitOperationCredentials::default(),
        "trunk".to_owned(),
        "gradient.toml",
        16,
    );
    (commit, read)
}

#[test]
fn reads_the_file_from_the_given_branch() {
    let (commit, read) = read_from_repository_with("gradient.toml", "[tasks.main]", 0o100_644);

    let file = read.unwrap();
    assert_eq!(file.branch, "trunk");
    assert_eq!(file.commit, commit.as_bytes());
    assert_eq!(file.contents.unwrap().unwrap(), b"[tasks.main]");
}

#[test]
fn a_repository_without_the_file_has_no_contents() {
    let (_, read) = read_from_repository_with("flake.nix", "{ }", 0o100_644);

    assert_eq!(read.unwrap().contents.unwrap(), None);
}

#[test]
fn a_symbolic_link_is_refused_with_its_commit() {
    let (commit, read) = read_from_repository_with("gradient.toml", "/etc/passwd", 0o120_000);

    let file = read.unwrap();
    assert_eq!(file.commit, commit.as_bytes());
    assert!(
        matches!(file.contents, Err(SourceError::NotRegularFile { path }) if path == "gradient.toml")
    );
}

#[test]
fn a_file_above_the_size_limit_is_refused_with_its_commit() {
    let (commit, read) = read_from_repository_with("gradient.toml", "[tasks.long-name]", 0o100_644);

    let file = read.unwrap();
    assert_eq!(file.commit, commit.as_bytes());
    assert!(matches!(
        file.contents,
        Err(SourceError::FileTooLarge { max_bytes: 16, .. })
    ));
}
