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
use crate::SourceError;
use crate::git::SubmoduleFetch;
use crate::git::checkout::{
    FetchedCommitInTemporaryBareRepository, fetch_commit_into_new_bare_temporary_repository,
};
use crate::git::commit_info::fetch_commit;
use git2::{Oid, Repository};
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

pub(super) fn encode_packet(contents: &[u8]) -> Vec<u8> {
    [format!("{:04x}", contents.len() + 4).as_bytes(), contents].concat()
}

pub(super) fn v2_shallow_filter_info_refs() -> Vec<u8> {
    [
        encode_packet(b"# service=git-upload-pack\n").as_slice(),
        b"0000",
        &encode_packet(b"version 2\n"),
        &encode_packet(b"fetch=shallow filter\n"),
        b"0000",
    ]
    .concat()
}

pub(super) fn pack_bytes_for_objects(repository: &Repository, objects: &[Oid]) -> Vec<u8> {
    let mut builder = repository.packbuilder().unwrap();
    for object in objects {
        builder.insert_object(*object, None).unwrap();
    }
    let mut pack = git2::Buf::new();
    builder.write_buf(&mut pack).unwrap();
    let mut answer = encode_packet(b"packfile\n");
    for part in pack.chunks(60_000) {
        answer.extend(encode_packet(&[&[1], part].concat()));
    }
    answer.extend(b"0000");
    answer
}

fn fetch_commit_with_lines_before_pack(
    lines: &[Vec<u8>],
) -> anyhow::Result<FetchedCommitInTemporaryBareRepository> {
    let served = ServedRepository::with_two_commits();
    let repository = Repository::open(served.directory.path()).unwrap();
    let tree = repository.find_commit(served.tip).unwrap().tree().unwrap();
    let file = tree.get_name("file").unwrap().id();
    let mut answer: Vec<u8> = lines.iter().flat_map(|line| encode_packet(line)).collect();
    answer.extend(pack_bytes_for_objects(
        &repository,
        &[served.tip, tree.id(), file],
    ));
    let server = start_git_http_test_server_with_header_recording(
        TestGitHttpServerResponse::ServeRefAdvertisementAndUploadPackResponse {
            advertisement: v2_shallow_filter_info_refs(),
            upload_pack_response: answer,
        },
    );
    let url = format!("http://127.0.0.1:{}/r.git", server.port)
        .parse()
        .unwrap();
    fetch(&url, served.tip)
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
fn only_a_server_that_names_the_object_format_is_sent_one() {
    let served = ServedRepository::with_two_commits();
    let repository = Repository::open(served.directory.path()).unwrap();
    let naming = TestGitHttpServerResponse::ServeRepository(served.directory.path().to_owned());
    let silent = TestGitHttpServerResponse::ServeRefAdvertisementAndUploadPackResponse {
        advertisement: v2_shallow_filter_info_refs(),
        upload_pack_response: pack_bytes_for_objects(&repository, &[]),
    };

    for (response, sent) in [(naming, true), (silent, false)] {
        let server = start_git_http_test_server_with_header_recording(response);
        let url = format!("http://127.0.0.1:{}/r.git", server.port)
            .parse()
            .unwrap();
        let _ = fetch(&url, served.tip);

        let bodies = server.recorded_http_request_bodies();
        let request = bodies
            .iter()
            .find(|body| body.contains("command=fetch"))
            .unwrap();
        assert_eq!(request.contains("object-format=sha1"), sent, "{request}");
    }
}

#[test]
fn a_rate_limited_fetch_is_not_repeated_another_way() {
    let served = ServedRepository::with_two_commits();
    let (server, url) = served.serve(TestGitHttpServerResponse::RateLimitsUploadPack);

    let error = fetch(&url, served.tip).err().unwrap();

    assert!(
        matches!(
            error.downcast_ref(),
            Some(SourceError::HostRateLimitRefused { .. })
        ),
        "{error:#}"
    );
    assert_eq!(server.recorded_http_request_heads().len(), 2);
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

#[test]
fn shallow_lines_before_pack_are_counted_and_checked() {
    let correct = format!("shallow {}\n", "a".repeat(40)).into_bytes();
    let accepted = |lines: Vec<Vec<u8>>| fetch_commit_with_lines_before_pack(&lines).is_ok();

    assert!(accepted(vec![correct.clone()]));
    assert!(accepted(vec![correct.clone(); 8]));

    assert!(!accepted(vec![correct; 9]));
    for id in [
        "a".repeat(41),
        "a".repeat(39),
        "g".repeat(40),
        "a".repeat(60_000),
    ] {
        assert!(
            !accepted(vec![format!("shallow {id}\n").into_bytes()]),
            "{id:.50}"
        );
    }
}

#[test]
fn too_many_lines_of_any_kind_before_the_pack_are_refused() {
    let ignored = [b"ignored ".as_slice(), &[0xff; 65_000]].concat();

    assert!(fetch_commit_with_lines_before_pack(&vec![ignored.clone(); 8]).is_ok());
    assert!(fetch_commit_with_lines_before_pack(&vec![ignored; 100]).is_err());
}
