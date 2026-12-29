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
use super::git_smart_http_subtransport_and_admin_allowlist_tests::git_operation_credentials_with_admin_allowlist_from_entries;
use crate::git::checkout::{checkout_commit_into, fetch_commit_into_new_bare_temporary_repository};
use crate::git::remote::fetch_branch_head;
use crate::git::ssh::SshGitPrivateKeyKnownHostsAndObservations;
use crate::git::ssh::tests::{
    SshServerEnvironment, decode, ed25519_pem, generate_random_ssh_host_private_key,
    serve_git_over_ssh_with_environment,
};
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

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_looked_up_over_ssh_is_fetched_with_its_submodules() {
    for environment in [
        SshServerEnvironment::PassedToGit,
        SshServerEnvironment::Ignored,
    ] {
        let client_pem = ed25519_pem();
        let (port, _) = serve_git_over_ssh_with_environment(
            decode(&client_pem).public_key().clone(),
            vec![generate_random_ssh_host_private_key(
                russh::keys::Algorithm::Ed25519,
            )],
            environment,
        )
        .await;
        let ssh = SshGitPrivateKeyKnownHostsAndObservations::new(client_pem.into(), Vec::new());
        tokio::task::spawn_blocking(move || {
            let credentials = GitOperationCredentials::from(Some(ssh));
            let repositories = repositories_with_nested_submodules("../lib");
            let url: RepositoryUrl = format!(
                "ssh://git@127.0.0.1:{port}{}",
                repositories.root.path().join("super").display()
            )
            .parse()
            .unwrap();

            let head = fetch_branch_head(&url, &credentials, None).unwrap();
            let fetched = fetch_commit_into_new_bare_temporary_repository(
                &url,
                &Oid::from_bytes(&head.commit).unwrap().to_string(),
                SubmoduleFetch::Include,
                &credentials,
            )
            .unwrap();

            assert_eq!(head.commit, repositories.superproject.as_bytes());
            assert_eq!(
                fetched.submodule_commits_by_path(),
                &BTreeMap::from([
                    (PathBuf::from("vendor/lib"), repositories.lib),
                    (PathBuf::from("vendor/lib/inner"), repositories.inner),
                ]),
                "{environment:?}"
            );
        })
        .await
        .unwrap();
    }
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
fn submodules_are_fetched_concurrently() {
    let root = TempDir::new().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let names = ["a", "b", "c"];
    let gitmodules: String = names
        .iter()
        .map(|name| {
            format!("[submodule \"{name}\"]\npath = {name}\nurl = http://127.0.0.1:{port}/{name}\n")
        })
        .collect();
    let gitlinks = names.map(|name| (name, Oid::from_str(&name.repeat(40)).unwrap()));
    let superproject = commit_repository(
        &root.path().join("super"),
        &[(".gitmodules", &gitmodules)],
        &gitlinks,
    );
    let url = RepositoryUrl::local_test_repository(&root.path().join("super"));

    let fetch = std::thread::spawn(move || {
        fetch_commit_into_new_bare_temporary_repository(
            &url,
            &superproject.to_string(),
            SubmoduleFetch::Include,
            &git_operation_credentials_with_admin_allowlist_from_entries(&["127.0.0.0/8"]),
        )
        .map(drop)
    });
    let (all_connected, connected) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let waiting = names.map(|_| listener.accept().unwrap());
        all_connected.send(waiting.len()).unwrap();
    });

    assert_eq!(
        connected.recv_timeout(std::time::Duration::from_secs(10)),
        Ok(names.len())
    );
    let error = fetch.join().unwrap().unwrap_err();
    assert!(
        format!("{error:#}").contains("fetch submodule"),
        "{error:#}"
    );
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
