/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use git2::Oid;
use gradient_types::RepositoryUrl;
use tempfile::TempDir;

use super::fixtures::run_git_command_in_repository_with_fixed_author_and_return_trimmed_stdout as git;
use crate::git::checkout::{checkout_commit_into, fetch_commit_into_new_bare_temporary_repository};
use crate::git::submodules::parse_gitmodules_text;
use crate::git::{GitOperationCredentials, SubmoduleFetch};

struct Repositories {
    root: TempDir,
    inner: Oid,
    lib: Oid,
    superproject: Oid,
}

impl Repositories {
    fn url(&self, name: &str) -> RepositoryUrl {
        RepositoryUrl::local_test_repository(&self.root.path().join(name))
    }
}

fn commit_repository(dir: &Path, files: &[(&str, &str)], gitlinks: &[(&str, Oid)]) -> Oid {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    for (path, contents) in files {
        std::fs::write(dir.join(path), contents).unwrap();
    }
    git(dir, &["add", "-A"]);
    for (path, commit) in gitlinks {
        git(
            dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{commit},{path}"),
            ],
        );
    }
    git(dir, &["commit", "-q", "-m", "commit"]);
    Oid::from_str(&git(dir, &["rev-parse", "HEAD"])).unwrap()
}

fn repositories_with_nested_submodules(lib_url: &str) -> Repositories {
    let root = TempDir::new().unwrap();
    let inner = commit_repository(&root.path().join("inner"), &[("inner.txt", "inner")], &[]);
    let lib = commit_repository(
        &root.path().join("lib"),
        &[
            ("lib.txt", "lib"),
            (
                ".gitmodules",
                "[submodule \"inner\"]\n\tpath = inner\n\turl = ../inner\n",
            ),
        ],
        &[("inner", inner)],
    );
    let gitmodules = format!("[submodule \"lib\"]\n\tpath = vendor/lib\n\turl = {lib_url}\n");
    let superproject = commit_repository(
        &root.path().join("super"),
        &[("flake.nix", "{ }"), (".gitmodules", &gitmodules)],
        &[("vendor/lib", lib), ("undeclared", inner)],
    );
    Repositories {
        root,
        inner,
        lib,
        superproject,
    }
}

#[test]
fn nested_submodules_are_fetched_into_the_bare_repository() {
    let repositories = repositories_with_nested_submodules("../lib");

    let fetched = fetch_commit_into_new_bare_temporary_repository(
        &repositories.url("super"),
        &repositories.superproject.to_string(),
        SubmoduleFetch::Include,
        &GitOperationCredentials::default(),
    )
    .unwrap();

    assert_eq!(
        fetched.submodule_commits_by_path(),
        &BTreeMap::from([
            (PathBuf::from("vendor/lib"), repositories.lib),
            (PathBuf::from("vendor/lib/inner"), repositories.inner),
        ])
    );
    assert!(fetched.repository().find_commit(repositories.inner).is_ok());
}

#[test]
fn a_directory_inside_a_fetched_submodule_has_the_tree_of_the_submodule() {
    let repositories = repositories_with_nested_submodules("../lib");
    let fetch = |submodules| {
        fetch_commit_into_new_bare_temporary_repository(
            &repositories.url("super"),
            &repositories.superproject.to_string(),
            submodules,
            &GitOperationCredentials::default(),
        )
        .unwrap()
    };
    let fetched = fetch(SubmoduleFetch::Include);

    let tree = fetched
        .directory_tree_at_path(Path::new("vendor/lib/inner"))
        .unwrap()
        .unwrap();
    assert!(tree.get_name("inner.txt").is_some());
    assert!(
        fetched
            .directory_tree_at_path(Path::new("vendor/missing"))
            .unwrap()
            .is_none()
    );
    assert!(
        fetch(SubmoduleFetch::Skip)
            .directory_tree_at_path(Path::new("vendor/lib"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn gitmodules_are_parsed_without_following_includes() {
    let declared = parse_gitmodules_text(concat!(
        "[include]\n\tpath = /etc/gitconfig\n",
        "[includeIf \"gitdir:/\"]\n\tpath = /etc/passwd\n",
        "# comment\n",
        "[submodule \"a \\\"b\\\"\"]\n",
        "\tPath = \"dir with space\" ; comment\n",
        "\turl = ../a.git   # comment\n",
        "[submodule.Legacy] url = https://h/legacy\n",
        "\tpath = legacy\n",
    ));

    assert_eq!(
        declared,
        BTreeMap::from([
            (
                "a \"b\"".to_owned(),
                (
                    Some("dir with space".to_owned()),
                    Some("../a.git".to_owned())
                )
            ),
            (
                "legacy".to_owned(),
                (
                    Some("legacy".to_owned()),
                    Some("https://h/legacy".to_owned())
                )
            ),
        ])
    );
}

#[test]
fn an_updated_git_input_has_the_files_of_its_submodules_without_git_directories() {
    let repositories = repositories_with_nested_submodules("../lib");
    let checkout = |submodules| {
        crate::flake_lock::resolver::git_checkout(
            &repositories.url("super"),
            None,
            submodules,
            &GitOperationCredentials::default(),
        )
        .unwrap()
        .2
    };

    let included = checkout(SubmoduleFetch::Include);
    assert!(included.path().join("vendor/lib/inner/inner.txt").is_file());
    for directory in ["", "vendor/lib", "vendor/lib/inner"] {
        assert!(!included.path().join(directory).join(".git").exists());
    }
    assert!(
        !checkout(SubmoduleFetch::Skip)
            .path()
            .join("vendor/lib/lib.txt")
            .exists()
    );
}

#[test]
fn skipped_submodules_are_not_fetched() {
    let repositories = repositories_with_nested_submodules("../lib");

    let fetched = fetch_commit_into_new_bare_temporary_repository(
        &repositories.url("super"),
        &repositories.superproject.to_string(),
        SubmoduleFetch::Skip,
        &GitOperationCredentials::default(),
    )
    .unwrap();

    assert!(fetched.submodule_commits_by_path().is_empty());
    assert!(fetched.repository().find_commit(repositories.lib).is_err());
}

#[test]
fn nested_submodules_are_checked_out_into_the_working_tree() {
    let repositories = repositories_with_nested_submodules("../lib");
    let work = TempDir::new().unwrap();

    checkout_commit_into(
        work.path(),
        &repositories.url("super"),
        &repositories.superproject.to_string(),
        SubmoduleFetch::Include,
        &GitOperationCredentials::default(),
    )
    .unwrap();

    let read = |path: &str| std::fs::read_to_string(work.path().join(path)).unwrap();
    assert_eq!(read("vendor/lib/lib.txt"), "lib");
    assert_eq!(read("vendor/lib/inner/inner.txt"), "inner");
    assert!(!work.path().join("undeclared/inner.txt").exists());
    let lib = git2::Repository::open(work.path().join("vendor/lib")).unwrap();
    assert_eq!(lib.head().unwrap().target(), Some(repositories.lib));
}

#[test]
fn a_skipped_submodule_stays_empty_in_the_working_tree() {
    let repositories = repositories_with_nested_submodules("../lib");
    let work = TempDir::new().unwrap();

    checkout_commit_into(
        work.path(),
        &repositories.url("super"),
        &repositories.superproject.to_string(),
        SubmoduleFetch::Skip,
        &GitOperationCredentials::default(),
    )
    .unwrap();

    assert!(!work.path().join("vendor/lib/lib.txt").exists());
}

#[test]
fn a_submodule_that_cannot_be_fetched_fails_the_fetch() {
    let repositories = repositories_with_nested_submodules("../missing");

    let error = fetch_commit_into_new_bare_temporary_repository(
        &repositories.url("super"),
        &repositories.superproject.to_string(),
        SubmoduleFetch::Include,
        &GitOperationCredentials::default(),
    )
    .err()
    .unwrap();

    assert!(
        format!("{error:#}").contains("fetch submodule vendor/lib"),
        "{error:#}"
    );
}
