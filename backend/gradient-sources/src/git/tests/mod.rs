/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod changed_paths;
mod commit_pack_fetch;
pub(crate) mod fixtures;
mod git_listing_and_fetch_refuse_loopback_and_private_addresses_without_tcp_connections_tests;
mod git_smart_http_subtransport_and_admin_allowlist_tests;
mod refs_with_prefixes;
mod remote_file_at_head;
mod repository_cache;
mod submodules;

use super::checkout::Origin;
use super::checkout::{
    SubmoduleFetch, checkout_commit, checkout_commit_into,
    fetch_commit_into_new_bare_temporary_repository,
};
use super::commit_info::{fetch_commit, head_refspec};
use super::git_credentials::{
    GitOperationCredentials, run_blocking_libgit2_operation_with_git_credentials,
};
use super::git_network_limits::{
    BlockingGitFetchOperationLimits, CURRENT_THREAD_BLOCKING_LIBGIT2_FETCH_LIMITS,
    GitNetworkStreamReadDeadlineAndByteLimitChecker, RefAdvertisementEnd,
    current_thread_blocking_libgit2_fetch_time_and_byte_limits_or_ordinary_fetch_limits,
};
use super::guarded_git_network_connections::set_guarded_git_client_to_allow_loopback_for_tests;
use super::remote::{
    AdvertisedRef, branch_head, fetch_branch_head, list_remote_refs, ref_commit, tag_commit,
};
use super::url::parse_git_protocol_url;
use crate::SourceError;
use fixtures::{
    build_git_comment_pkt_lines_with_min_byte_len,
    build_protocol_v0_ref_advertisement_pkt_lines_over_64_mib_listing_limit_with_flush_packet,
    build_v0_ref_advertisement_for_main_with_multi_ack,
};
use gradient_types::RepositoryUrl;
use std::io::{Read, Write};

fn advertised(name: &str, oid: u8, symref_target: Option<&str>) -> AdvertisedRef {
    AdvertisedRef {
        name: name.to_owned(),
        oid: vec![oid; 20],
        symref_target: symref_target.map(str::to_owned),
    }
}

fn head_of(refs: &[AdvertisedRef], branch: Option<&str>) -> (String, Vec<u8>) {
    let head = branch_head(refs, branch).unwrap();
    (head.branch, head.commit)
}

#[test]
fn the_default_branch_key_is_the_branch_named_by_head() {
    let refs = [
        advertised("HEAD", 2, Some("refs/heads/develop")),
        advertised("refs/heads/develop", 2, None),
        advertised("refs/heads/main", 1, None),
    ];
    assert_eq!(
        head_of(&refs, None),
        ("refs/heads/develop".to_owned(), vec![2; 20])
    );
    assert_eq!(
        head_of(&refs, Some("main")),
        ("refs/heads/main".to_owned(), vec![1; 20])
    );
}

#[test]
fn without_a_symref_the_default_branch_is_the_branch_at_the_head_commit() {
    let refs = [
        advertised("HEAD", 2, None),
        advertised("refs/heads/feature", 1, None),
        advertised("refs/heads/main", 2, None),
    ];
    assert_eq!(head_of(&refs, None).0, "refs/heads/main");
}

#[test]
fn a_head_commit_without_a_branch_has_no_default_branch() {
    let refs = [
        advertised("HEAD", 2, None),
        advertised("refs/heads/main", 1, None),
    ];
    assert!(matches!(
        branch_head(&refs, None),
        Err(SourceError::HeadWithoutBranch)
    ));
    assert_eq!(ref_commit(&refs, None).unwrap(), vec![2; 20]);
}

#[test]
fn a_missing_branch_is_an_error() {
    let refs = [advertised("HEAD", 2, Some("refs/heads/main"))];
    assert!(matches!(
        branch_head(&refs, Some("feature")),
        Err(SourceError::BranchNotFound { branch }) if branch == "feature"
    ));
}

#[test]
fn a_lightweight_tag_resolves_to_the_commit_it_names() {
    let refs = [
        advertised("refs/heads/main", 1, None),
        advertised("refs/tags/v1.0", 2, None),
    ];
    assert_eq!(tag_commit(&refs, "v1.0").unwrap(), vec![2; 20]);
}

#[test]
fn an_annotated_tag_resolves_to_its_peeled_commit_not_the_tag_object() {
    let refs = [
        advertised("refs/tags/v1.0", 3, None),
        advertised("refs/tags/v1.0^{}", 2, None),
        advertised("refs/tags/v1.0.1", 4, None),
    ];
    assert_eq!(tag_commit(&refs, "v1.0").unwrap(), vec![2; 20]);
}

#[test]
fn a_missing_tag_is_an_error() {
    let refs = [
        advertised("refs/heads/v1.0", 1, None),
        advertised("refs/tags/v1.0.1", 2, None),
    ];
    assert!(matches!(
        tag_commit(&refs, "v1.0"),
        Err(SourceError::TagNotFound { tag }) if tag == "v1.0"
    ));
}

#[test]
fn a_flake_ref_prefers_the_branch_over_a_tag_of_the_same_name() {
    let refs = [
        advertised("HEAD", 1, Some("refs/heads/main")),
        advertised("refs/heads/release", 2, None),
        advertised("refs/tags/release", 3, None),
    ];
    assert_eq!(ref_commit(&refs, Some("release")).unwrap(), vec![2; 20]);
    assert_eq!(ref_commit(&refs, None).unwrap(), vec![1; 20]);
}

#[test]
fn a_flake_ref_falls_back_to_the_peeled_tag_commit() {
    let refs = [
        advertised("refs/heads/main", 1, None),
        advertised("refs/tags/v1.0", 3, None),
        advertised("refs/tags/v1.0^{}", 2, None),
    ];
    assert_eq!(ref_commit(&refs, Some("v1.0")).unwrap(), vec![2; 20]);
}

#[test]
fn a_flake_ref_accepts_a_full_ref_name() {
    let refs = [
        advertised("refs/heads/main", 1, None),
        advertised("refs/heads/staging", 2, None),
    ];
    assert_eq!(
        ref_commit(&refs, Some("refs/heads/staging")).unwrap(),
        vec![2; 20]
    );
    assert!(ref_commit(&refs, Some("missing")).is_err());
}

#[test]
fn parse_git_protocol_url_default_port() {
    let url = parse_git_protocol_url("git://server.example.com/repo.git").unwrap();
    assert_eq!(
        (
            url.git_server_host_name(),
            url.git_server_port(),
            url.repository_path(),
        ),
        ("server.example.com", None, "repo.git")
    );
}

#[test]
fn parse_git_protocol_url_explicit_port() {
    let url = parse_git_protocol_url("git://server.example.com:9419/foo/bar.git").unwrap();
    assert_eq!(
        (
            url.git_server_host_name(),
            url.git_server_port(),
            url.repository_path(),
        ),
        ("server.example.com", Some(9419), "foo/bar.git")
    );
}

#[test]
fn an_endless_ref_advertisement_stops_at_the_byte_limit() {
    set_guarded_git_client_to_allow_loopback_for_tests();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut connection, _) = listener.accept().unwrap();
        let _ = connection.read(&mut [0; 512]);
        let _ = connection.write_all(
            &build_protocol_v0_ref_advertisement_pkt_lines_over_64_mib_listing_limit_with_flush_packet(),
        );
        let _ = connection.read_to_end(&mut Vec::new());
    });
    let url: RepositoryUrl = format!("git://127.0.0.1:{port}/repo").parse().unwrap();

    let listed = list_remote_refs(&url, &GitOperationCredentials::default()).map(drop);

    match listed {
        Err(SourceError::GitCommandFailed { stderr }) => {
            assert!(
                stderr.contains("ref advertisement larger than 64 MiB"),
                "{stderr}"
            );
        }
        result => panic!(
            "Expected the ref listing to stop at the byte limit of the ref advertisement, but got {result:?}."
        ),
    }
}

#[test]
fn ref_advertisement_flush_packet_stops_byte_count_before_pack_data_on_one_byte_reads() {
    let payload = format!("{} refs/heads/main\n", "1".repeat(40));
    let mut transfer = format!("{:04x}{payload}0000", payload.len() + 4).into_bytes();
    let advertisement_length = transfer.len();
    transfer.extend(std::iter::repeat_n(b'P', advertisement_length * 100));

    let mut stream = GitNetworkStreamReadDeadlineAndByteLimitChecker::with_byte_limit(
        transfer.as_slice(),
        RefAdvertisementEnd::AdvertisementEndsAtFirstFlushPacket,
        advertisement_length,
    );
    let mut read = Vec::new();
    let mut byte = [0; 1];
    while stream.read(&mut byte).unwrap() == 1 {
        read.push(byte[0]);
    }

    assert_eq!(read, transfer);
}

#[test]
fn fetch_stops_at_byte_limit_when_git_server_sends_comment_packets_after_wants() {
    set_guarded_git_client_to_allow_loopback_for_tests();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut connection, _) = listener.accept().unwrap();
        let _ = connection.read(&mut [0; 512]);
        let _ = connection.write_all(&build_v0_ref_advertisement_for_main_with_multi_ack(
            &"1".repeat(40),
        ));
        let _ = connection.read(&mut [0; 512]);
        let _ = connection.write_all(&build_git_comment_pkt_lines_with_min_byte_len(8 << 20));
    });
    let url = format!("git://127.0.0.1:{port}/repo");
    let target = tempfile::TempDir::new().unwrap();
    let limits = BlockingGitFetchOperationLimits {
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(60),
        byte_limit: 1 << 20,
        shared_received_bytes: Default::default(),
        cancellation_token: Default::default(),
    };

    let fetched = run_blocking_libgit2_operation_with_git_credentials(
        &GitOperationCredentials::default(),
        limits,
        || -> anyhow::Result<()> {
            let target = git2::Repository::init_bare(target.path())?;
            Origin::new(&target, &url)?.fetch("refs/heads/main", false)?;
            Ok(())
        },
    );

    let refusal = "The received byte count went past the fetch limit.";
    let error = fetched.as_ref().map_err(|error| format!("{error:#}"));
    assert!(
        matches!(&error, Err(text) if text.contains(refusal)),
        "Expected the fetch to stop at the limit on bytes per fetch, but got {fetched:?}."
    );
}

#[test]
fn test_read_with_passed_fetch_deadline_returns_existing_deadline_refusal_text() {
    let expired = BlockingGitFetchOperationLimits {
        deadline: std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap(),
        byte_limit: usize::MAX,
        shared_received_bytes: Default::default(),
        cancellation_token: Default::default(),
    };
    let previous = CURRENT_THREAD_BLOCKING_LIBGIT2_FETCH_LIMITS.replace(Some(expired));
    let mut stream = GitNetworkStreamReadDeadlineAndByteLimitChecker::new(
        std::io::repeat(b'0'),
        RefAdvertisementEnd::NoRefAdvertisementInStream,
    );
    CURRENT_THREAD_BLOCKING_LIBGIT2_FETCH_LIMITS.set(previous);

    let read = stream.read(&mut [0; 64]).map_err(|error| error.to_string());

    assert!(
        matches!(&read, Err(text) if text == "fetch deadline exceeded"),
        "Expected the read to stop because the fetch deadline already passed, but got {read:?}."
    );
}

#[test]
fn parse_git_protocol_url_rejects_non_numeric_port_https_url_no_path_and_line_break() {
    for url in [
        "git://server.example.com:not-a-port/repo",
        "https://server/repo",
        "git://server.example.com",
        "git://server.example.com/repo\r\nx",
    ] {
        assert!(
            matches!(parse_git_protocol_url(url), Err(SourceError::InvalidUrl(_))),
            "{url:?}"
        );
    }
}

fn commit_on(repo: &git2::Repository, branch: &str, message: &str) -> git2::Oid {
    let sig = git2::Signature::now("Ada", "ada@example.com").unwrap();
    let tree = repo
        .find_tree(repo.index().unwrap().write_tree().unwrap())
        .unwrap();
    let parent = repo
        .find_reference(&format!("refs/heads/{branch}"))
        .ok()
        .and_then(|r| r.peel_to_commit().ok());
    let parents: Vec<&git2::Commit> = parent.iter().collect();
    repo.commit(
        Some(&format!("refs/heads/{branch}")),
        &sig,
        &sig,
        message,
        &tree,
        &parents,
    )
    .unwrap()
}

#[test]
fn the_head_commit_is_the_tip_of_the_ref_asked_for() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(dir.path()).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    commit_on(&repo, "main", "first");
    let main = commit_on(&repo, "main", "second\n\nbody");
    let feature = commit_on(&repo, "feature", "on feature");
    let url = RepositoryUrl::local_test_repository(dir.path());

    let head = fetch_commit(
        &url,
        &GitOperationCredentials::default(),
        &head_refspec(None),
        None,
    )
    .unwrap();
    assert_eq!(head.hash, main.as_bytes());
    assert_eq!(head.message, "second\n\nbody");
    assert_eq!(head.author_name, "Ada");
    assert_eq!(head.author_email.as_deref(), Some("ada@example.com"));

    let branch = fetch_commit(
        &url,
        &GitOperationCredentials::default(),
        &head_refspec(Some("feature")),
        None,
    )
    .unwrap();
    assert_eq!(branch.hash, feature.as_bytes());
}

#[test]
fn the_default_branch_of_a_local_remote_follows_head() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(dir.path()).unwrap();
    let main = commit_on(&repo, "main", "first");
    repo.reference("refs/heads/develop", main, true, "same commit")
        .unwrap();
    repo.set_head("refs/heads/main").unwrap();
    let url = RepositoryUrl::local_test_repository(dir.path());

    let head = fetch_branch_head(&url, &GitOperationCredentials::default(), None).unwrap();
    assert_eq!(head.branch, "refs/heads/main");
    assert_eq!(head.commit, main.as_bytes());
}

#[test]
fn an_annotated_tag_on_a_local_remote_resolves_to_the_tagged_commit() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(dir.path()).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    let tagged = commit_on(&repo, "main", "release");
    commit_on(&repo, "main", "after the release");
    let sig = git2::Signature::now("Ada", "ada@example.com").unwrap();
    let target = repo.find_object(tagged, None).unwrap();
    repo.tag("v1.0", &target, &sig, "v1.0", false).unwrap();
    let url = RepositoryUrl::local_test_repository(dir.path());

    let refs = list_remote_refs(&url, &GitOperationCredentials::default()).unwrap();
    assert_eq!(tag_commit(&refs, "v1.0").unwrap(), tagged.as_bytes());
}

#[test]
fn a_pinned_commit_below_the_tip_is_fetched_by_its_hash() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(dir.path()).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    let pinned = commit_on(&repo, "main", "pinned\n\nbody");
    commit_on(&repo, "main", "tip");
    let url = RepositoryUrl::local_test_repository(dir.path());

    let commit = fetch_commit(
        &url,
        &GitOperationCredentials::default(),
        &pinned.to_string(),
        Some(pinned.as_bytes()),
    )
    .unwrap();
    assert_eq!(commit.hash, pinned.as_bytes());
    assert_eq!(commit.message, "pinned\n\nbody");
}

fn commit_file(repo: &git2::Repository, refname: &str, contents: &str) -> git2::Oid {
    let sig = git2::Signature::now("Ada", "ada@example.com").unwrap();
    let mut tree = repo.treebuilder(None).unwrap();
    tree.insert("file", repo.blob(contents.as_bytes()).unwrap(), 0o100644)
        .unwrap();
    let tree = repo.find_tree(tree.write().unwrap()).unwrap();
    let parent = repo
        .find_reference(refname)
        .ok()
        .and_then(|r| r.peel_to_commit().ok());
    let parents: Vec<&git2::Commit> = parent.iter().collect();
    repo.commit(Some(refname), &sig, &sig, contents, &tree, &parents)
        .unwrap()
}

fn checked_out_file(url: &RepositoryUrl, commit: git2::Oid) -> String {
    let checkout = checkout_commit(
        url,
        &commit.to_string(),
        SubmoduleFetch::Skip,
        &GitOperationCredentials::default(),
    )
    .unwrap();
    std::fs::read_to_string(checkout.path().join("file")).unwrap()
}

#[test]
fn a_commit_below_the_tip_is_checked_out_at_its_own_tree() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(dir.path()).unwrap();
    let pinned = commit_file(&repo, "refs/heads/main", "pinned");
    commit_file(&repo, "refs/heads/main", "tip");
    let url = RepositoryUrl::local_test_repository(dir.path());

    assert_eq!(checked_out_file(&url, pinned), "pinned");
}

#[test]
fn a_commit_is_fetched_into_a_bare_repository_without_a_working_tree() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(dir.path()).unwrap();
    let pinned = commit_file(&repo, "refs/heads/main", "pinned");
    commit_file(&repo, "refs/heads/main", "tip");
    let url = RepositoryUrl::local_test_repository(dir.path());

    let fetched = fetch_commit_into_new_bare_temporary_repository(
        &url,
        &pinned.to_string(),
        SubmoduleFetch::Skip,
        &GitOperationCredentials::default(),
    )
    .unwrap();

    assert!(fetched.repository().is_bare());
    assert!(fetched.repository().workdir().is_none());
    let tree = fetched.fetched_commit_tree().unwrap();
    let entry = tree.get(0).unwrap();
    let blob = fetched.repository().find_blob(entry.id()).unwrap();
    assert_eq!(blob.content(), b"pinned");
}

#[test]
fn a_commit_only_on_a_pull_request_ref_is_checked_out() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(dir.path()).unwrap();
    commit_file(&repo, "refs/heads/main", "main");
    let pull = commit_file(&repo, "refs/pull/1/head", "fork");
    let url = RepositoryUrl::local_test_repository(dir.path());

    assert_eq!(checked_out_file(&url, pull), "fork");
}

#[test]
fn a_pull_request_commit_missing_in_the_repository_is_an_error_naming_the_commit() {
    let base = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(base.path().join("repo")).unwrap();
    commit_file(&repo, "refs/heads/main", "main");
    let (_daemon, url) = start_git_daemon(base.path());
    let missing = "abcdef0123456789abcdef0123456789abcdef01";

    let error = checkout_commit(
        &url,
        missing,
        SubmoduleFetch::Skip,
        &GitOperationCredentials::default(),
    )
    .unwrap_err();

    assert!(format!("{error:#}").contains(missing), "{error:#}");
}

#[test]
fn a_commit_lands_in_the_given_directory() {
    let origin = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(origin.path()).unwrap();
    let sig = git2::Signature::now("Ada", "ada@example.com").unwrap();
    let mut tree = repo.treebuilder(None).unwrap();
    tree.insert("flake.nix", repo.blob(b"{ }").unwrap(), 0o100644)
        .unwrap();
    let tree = repo.find_tree(tree.write().unwrap()).unwrap();
    let sha = repo
        .commit(Some("refs/heads/main"), &sig, &sig, "flake", &tree, &[])
        .unwrap();
    let work = tempfile::TempDir::new().unwrap();
    let url = RepositoryUrl::local_test_repository(origin.path());

    checkout_commit_into(
        work.path(),
        &url,
        &sha.to_string(),
        SubmoduleFetch::Skip,
        &GitOperationCredentials::default(),
    )
    .unwrap();

    assert_eq!(
        std::fs::read_to_string(work.path().join("flake.nix")).unwrap(),
        "{ }"
    );
    let checkout = git2::Repository::open(work.path()).unwrap();
    assert_eq!(checkout.head().unwrap().peel_to_commit().unwrap().id(), sha);
}

fn commit_files_in(dir: &std::path::Path, message: &str) -> anyhow::Result<String> {
    super::commit_working_tree(&super::open_or_init_repo(dir)?, message)
}

#[test]
fn a_working_tree_without_repository_becomes_a_root_commit() {
    let work = tempfile::TempDir::new().unwrap();
    std::fs::write(work.path().join("flake.nix"), "{ }").unwrap();
    std::fs::write(work.path().join(".gitignore"), "flake.nix\n").unwrap();

    let commit = commit_files_in(work.path(), "upload").unwrap();

    let repo = git2::Repository::open(work.path()).unwrap();
    let head = repo.head().unwrap().peel_to_commit().unwrap();
    assert_eq!(head.id().to_string(), commit);
    assert_eq!(head.parent_count(), 0);
    assert!(head.tree().unwrap().get_name("flake.nix").is_some());
}

#[test]
fn a_changed_working_tree_is_committed_on_top_of_its_head() {
    let work = tempfile::TempDir::new().unwrap();
    std::fs::write(work.path().join("kept"), "a").unwrap();
    std::fs::write(work.path().join("deleted"), "a").unwrap();
    let base = commit_files_in(work.path(), "base").unwrap();
    std::fs::remove_file(work.path().join("deleted")).unwrap();
    std::fs::write(work.path().join("kept"), "b").unwrap();

    let commit = commit_files_in(work.path(), "upload").unwrap();

    let repo = git2::Repository::open(work.path()).unwrap();
    let head = repo.head().unwrap().peel_to_commit().unwrap();
    assert_eq!(head.id().to_string(), commit);
    assert_eq!(head.parent_id(0).unwrap().to_string(), base);
    assert!(head.tree().unwrap().get_name("deleted").is_none());
    assert!(repo.statuses(None).unwrap().is_empty());
}

#[test]
fn an_unchanged_working_tree_starts_from_its_head() {
    let work = tempfile::TempDir::new().unwrap();
    std::fs::write(work.path().join("flake.nix"), "{ }").unwrap();
    let base = commit_files_in(work.path(), "base").unwrap();

    assert_eq!(commit_files_in(work.path(), "upload").unwrap(), base);
}

struct GitDaemon(std::process::Child);

impl Drop for GitDaemon {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

fn start_git_daemon(base: &std::path::Path) -> (GitDaemon, RepositoryUrl) {
    set_guarded_git_client_to_allow_loopback_for_tests();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let exec_path = std::process::Command::new("git")
        .arg("--exec-path")
        .output()
        .unwrap()
        .stdout;
    let exec_path = std::path::PathBuf::from(String::from_utf8(exec_path).unwrap().trim());
    let daemon = std::process::Command::new(exec_path.join("git-daemon"))
        .args(["--export-all", "--reuseaddr", "--listen=127.0.0.1"])
        .arg(format!("--port={port}"))
        .arg(format!("--base-path={}", base.display()))
        .spawn()
        .unwrap();
    let daemon = GitDaemon(daemon);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            std::time::Instant::now() < deadline,
            "git daemon did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    (
        daemon,
        format!("git://127.0.0.1:{port}/repo").parse().unwrap(),
    )
}

#[test]
fn a_branch_tip_is_fetched_shallow_from_a_server_refusing_fetches_by_hash() {
    let base = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(base.path().join("repo")).unwrap();
    commit_file(&repo, "refs/heads/main", "first");
    let tip = commit_file(&repo, "refs/heads/main", "tip");
    let (_daemon, url) = start_git_daemon(base.path());

    let checkout = checkout_commit(
        &url,
        &tip.to_string(),
        SubmoduleFetch::Skip,
        &GitOperationCredentials::default(),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(checkout.path().join("file")).unwrap(),
        "tip"
    );
    assert!(
        git2::Repository::open(checkout.path())
            .unwrap()
            .is_shallow()
    );
}

#[test]
fn a_commit_below_the_tip_is_checked_out_from_a_server_refusing_fetches_by_hash() {
    let base = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(base.path().join("repo")).unwrap();
    let pinned = commit_file(&repo, "refs/heads/main", "pinned");
    commit_file(&repo, "refs/heads/main", "tip");
    let (_daemon, url) = start_git_daemon(base.path());

    assert_eq!(checked_out_file(&url, pinned), "pinned");
}

#[test]
fn fetch_commit_by_hash_fails_after_operation_deadline_and_fetch_all_branches_fallback_also_fails()
{
    let base = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(base.path().join("repo")).unwrap();
    let pinned = commit_file(&repo, "refs/heads/main", "pinned");
    commit_file(&repo, "refs/heads/main", "tip");
    let (_daemon, url) = start_git_daemon(base.path());
    let target = tempfile::TempDir::new().unwrap();
    let expired = BlockingGitFetchOperationLimits {
        deadline: std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap(),
        byte_limit: usize::MAX,
        shared_received_bytes: Default::default(),
        cancellation_token: Default::default(),
    };

    let fetched = run_blocking_libgit2_operation_with_git_credentials(
        &GitOperationCredentials::default(),
        expired,
        || {
            let target = git2::Repository::init_bare(target.path())?;
            Origin::new(&target, url.git_connection_url())?
                .fetch_commit(pinned)
                .map_err(anyhow::Error::from)
        },
    );

    assert!(fetched.is_err(), "{fetched:?}");
}

#[test]
fn fetch_outside_thread_local_limit_wrapper_uses_16_gib_byte_limit_and_30_minute_deadline() {
    let limits =
        current_thread_blocking_libgit2_fetch_time_and_byte_limits_or_ordinary_fetch_limits();

    assert_eq!(limits.byte_limit, 16 * 1024 * 1024 * 1024);
    let remaining_time_until_fetch_deadline = limits.deadline - std::time::Instant::now();
    assert!(
        remaining_time_until_fetch_deadline > std::time::Duration::from_secs(29 * 60)
            && remaining_time_until_fetch_deadline <= std::time::Duration::from_secs(30 * 60),
        "{remaining_time_until_fetch_deadline:?}"
    );
}

#[test]
fn test_byte_limit_counts_bytes_across_all_fetches_of_one_operation() {
    let base = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(base.path().join("repo")).unwrap();
    let first = commit_file(&repo, "refs/heads/main", "first");
    let (_daemon, url) = start_git_daemon(base.path());
    let target = tempfile::TempDir::new().unwrap();

    let second_fetch = run_blocking_libgit2_operation_with_git_credentials(
        &GitOperationCredentials::default(),
        BlockingGitFetchOperationLimits::ordinary_fetch_operation_limits(),
        || {
            let target = git2::Repository::init_bare(target.path()).unwrap();
            let mut origin = Origin::new(&target, url.git_connection_url()).unwrap();
            origin.fetch_commit(first).unwrap();
            CURRENT_THREAD_BLOCKING_LIBGIT2_FETCH_LIMITS.with_borrow_mut(|limits| {
                let limits = limits.as_mut().unwrap();
                let received = limits
                    .shared_received_bytes
                    .load(std::sync::atomic::Ordering::Relaxed);
                assert!(received > 0);
                limits.byte_limit = received + 1;
            });
            let second = commit_file(&repo, "refs/heads/main", "second");
            origin.fetch_commit(second).map_err(anyhow::Error::from)
        },
    );

    assert!(second_fetch.is_err(), "{second_fetch:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn resolve_remote_ref_saves_the_key_of_an_unknown_host() {
    use super::ssh::SshGitPrivateKeyKnownHostsAndObservations;
    use super::ssh::tests::{
        create_temp_git_repository_with_two_commits_on_main, decode, ed25519_pem,
        generate_random_ssh_host_private_key, serve_git_over_ssh,
    };

    let (dir, tip) = create_temp_git_repository_with_two_commits_on_main();
    let client_pem = ed25519_pem();
    let port = serve_git_over_ssh(
        decode(&client_pem).public_key().clone(),
        vec![generate_random_ssh_host_private_key(
            russh::keys::Algorithm::Ed25519,
        )],
    )
    .await;
    let url: gradient_types::RepositoryUrl =
        format!("ssh://git@127.0.0.1:{port}{}", dir.path().display())
            .parse()
            .unwrap();
    let db = gradient_fixtures::mock::mock_db()
        .append_exec_results([gradient_fixtures::mock::exec_ok()])
        .into_connection();
    let ssh = SshGitPrivateKeyKnownHostsAndObservations::new(client_pem.into(), Vec::new());

    let head = super::query_remote_ref_commit_and_save_host_keys(
        &db,
        gradient_types::ids::ProjectId::now_v7(),
        &url,
        GitOperationCredentials::from(Some(ssh)),
        Some("refs/heads/main"),
    )
    .await
    .unwrap();

    assert_eq!(head, tip.as_bytes());
    let statements = gradient_fixtures::mock::all_statements(db.into_transaction_log());
    assert!(
        statements.iter().any(|statement| statement
            .sql
            .starts_with(r#"INSERT INTO "project_ssh_host_key""#)),
        "{statements:?}"
    );
}
