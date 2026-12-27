/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::commit_file;
use super::git_smart_http_subtransport_and_admin_allowlist_tests::{
    StartedGitHttpTestServer, TestGitHttpServerResponse,
    git_operation_credentials_with_admin_allowlist_from_entries,
    start_git_http_test_server_with_header_recording,
};
use crate::git::SubmoduleFetch;
use crate::git::checkout::{
    FetchedCommitInTemporaryBareRepository, fetch_commit_into_new_bare_temporary_repository,
};
use crate::git::commit_info::fetch_commit;
use git2::Oid;
use gradient_types::RepositoryUrl;
use tempfile::TempDir;

pub(super) struct ServedRepository {
    pub(super) directory: TempDir,
    pub(super) first: Oid,
    pub(super) tip: Oid,
}

impl ServedRepository {
    pub(super) fn with_two_commits() -> Self {
        let directory = TempDir::new().unwrap();
        let repository = git2::Repository::init_bare(directory.path()).unwrap();
        repository
            .config()
            .unwrap()
            .set_bool("uploadpack.allowFilter", true)
            .unwrap();
        let first = commit_file(&repository, "refs/heads/main", "first");
        let tip = commit_file(&repository, "refs/heads/main", "tip");
        Self {
            directory,
            first,
            tip,
        }
    }

    pub(super) fn serve(
        &self,
        response: fn(std::path::PathBuf) -> TestGitHttpServerResponse,
    ) -> (StartedGitHttpTestServer, RepositoryUrl) {
        let server = start_git_http_test_server_with_header_recording(response(
            self.directory.path().to_owned(),
        ));
        let url = format!("http://127.0.0.1:{}/r.git", server.port)
            .parse()
            .unwrap();
        (server, url)
    }
}

fn fetch(
    url: &RepositoryUrl,
    commit: Oid,
) -> anyhow::Result<FetchedCommitInTemporaryBareRepository> {
    fetch_commit_into_new_bare_temporary_repository(
        url,
        &commit.to_string(),
        SubmoduleFetch::Skip,
        &git_operation_credentials_with_admin_allowlist_from_entries(&["127.0.0.0/8"]),
    )
}

fn ref_listings(server: &StartedGitHttpTestServer) -> usize {
    server
        .recorded_http_request_heads()
        .iter()
        .map(|head| head.to_ascii_lowercase())
        .filter(|head| head.contains("/info/refs") && !head.contains("git-protocol: version=2"))
        .count()
}

#[test]
fn a_commit_below_the_tip_is_fetched_without_a_ref_listing() {
    let served = ServedRepository::with_two_commits();
    let (server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);

    let fetched = fetch(&url, served.first).unwrap();

    let tree = fetched.fetched_commit_tree().unwrap();
    let file = fetched
        .repository()
        .find_blob(tree.iter().next().unwrap().id())
        .unwrap();
    assert_eq!(file.content(), b"first");
    assert_eq!(server.recorded_http_request_heads().len(), 2);
    assert_eq!(ref_listings(&server), 0);
}

#[test]
fn only_the_wanted_commit_is_in_the_fetched_repository() {
    let served = ServedRepository::with_two_commits();
    let (_server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);

    let fetched = fetch(&url, served.tip).unwrap();

    assert!(fetched.repository().is_shallow());
    assert!(fetched.repository().find_commit(served.first).is_err());
}

#[test]
fn a_server_without_version_2_is_fetched_with_a_ref_listing() {
    let served = ServedRepository::with_two_commits();
    let (server, url) = served.serve(TestGitHttpServerResponse::ServesVersionZero);

    let fetched = fetch(&url, served.tip).unwrap();

    assert!(fetched.fetched_commit_tree().is_ok());
    assert_eq!(ref_listings(&server), 1);
}

#[test]
fn a_commit_missing_on_the_server_fails_the_fetch() {
    let served = ServedRepository::with_two_commits();
    let (_server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);

    let error = fetch(&url, Oid::from_str(&"a".repeat(40)).unwrap())
        .err()
        .unwrap();

    assert!(format!("{error:#}").contains(&"a".repeat(40)), "{error:#}");
}

#[test]
fn message_and_author_of_a_commit_are_read_without_a_download_of_the_files() {
    let served = ServedRepository::with_two_commits();
    let (server, url) = served.serve(TestGitHttpServerResponse::ServeRepository);
    let credentials = git_operation_credentials_with_admin_allowlist_from_entries(&["127.0.0.0/8"]);

    let head = fetch_commit(
        &url,
        &credentials,
        &served.first.to_string(),
        Some(served.first.as_bytes()),
    )
    .unwrap();

    let repository = git2::Repository::open(served.directory.path()).unwrap();
    let commit = repository.find_commit(served.first).unwrap();
    assert_eq!(head.hash, served.first.as_bytes());
    assert_eq!(Ok(head.message.as_str()), commit.message().map(str::trim));
    assert_eq!(Ok(head.author_name.as_str()), commit.author().name());
    assert_eq!(ref_listings(&server), 0);
    assert!(
        server
            .recorded_http_request_bodies()
            .iter()
            .any(|body| body.contains("filter tree:0"))
    );
}
