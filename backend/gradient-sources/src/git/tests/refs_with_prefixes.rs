/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::commit_file;
use super::commit_pack_fetch::encode_packet;
use super::fixtures::spawn_loopback_tcp_listener_counting_accepted_connections;
use super::git_smart_http_subtransport_and_admin_allowlist_tests::{
    StartedGitHttpTestServer, TestGitHttpServerResponse,
    git_operation_credentials_with_admin_allowlist_from_entries,
    start_git_http_test_server_with_header_recording,
};
use crate::SourceError;
use crate::git::git_credentials::{
    GitOperationCredentials, run_blocking_libgit2_operation_with_git_credentials,
};
use crate::git::git_network_limits::BlockingGitFetchOperationLimits;
use crate::git::remote::{
    AdvertisedRef, branch_head, fetch_branch_head, fetch_ref_commit, fetch_tag_commit,
    list_refs_libgit2, list_remote_refs, ref_commit, tag_commit,
};
use crate::git::ssh::SshGitPrivateKeyKnownHostsAndObservations;
use crate::git::ssh::tests::{
    SshServerEnvironment, decode, ed25519_pem, generate_random_ssh_host_private_key,
    serve_git_over_ssh, serve_git_over_ssh_with_environment,
};
use futures::future::BoxFuture;
use git2::{Oid, Repository};
use gradient_types::RepositoryUrl;
use gradient_types::flake_url::repository_url_is_allowed;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_util::http_validation::UserUrlDestinationAllowlist;
use gradient_wire::types::CredentialScope;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use tempfile::TempDir;

type Response = fn(std::path::PathBuf) -> TestGitHttpServerResponse;

const BRANCHES: [Option<&str>; 9] = [
    None,
    Some("main"),
    Some("main-2"),
    Some("feature/x"),
    Some("mai"),
    Some("feature"),
    Some("feature/*"),
    Some("*"),
    Some("mai?"),
];
const TAGS: [&str; 5] = ["v1.0", "v1.0.1", "light", "v1", "v*"];
const REF_NAMES: [Option<&str>; 16] = [
    None,
    Some("main"),
    Some("v1.0"),
    Some("v1.0^{}"),
    Some("light"),
    Some("both"),
    Some("HEAD"),
    Some("refs/heads/feature/x"),
    Some("refs/tags/v1.0"),
    Some("refs/pull/1/head"),
    Some("refs/pull/1"),
    Some("refs/heads/*"),
    Some("refs/pull/*/head"),
    Some("*"),
    Some("missing"),
    Some(""),
];

fn repository_with_many_kinds_of_refs() -> (TempDir, Repository) {
    let directory = TempDir::new().unwrap();
    let repository = Repository::init_bare(directory.path()).unwrap();
    repository.set_head("refs/heads/main").unwrap();
    let main = commit_file(&repository, "refs/heads/main", "main");
    commit_file(&repository, "refs/heads/main-2", "main-2");
    commit_file(&repository, "refs/heads/feature/x", "feature");
    commit_file(&repository, "refs/heads/both", "branch");
    commit_file(&repository, "refs/tags/both", "tag");
    commit_file(&repository, "refs/tags/light", "light");
    commit_file(&repository, "refs/pull/1/head", "pull request");
    for tag in ["v1.0", "v1.0.1"] {
        annotate(&repository, tag, main);
    }
    (directory, repository)
}

fn annotate(repository: &Repository, tag: &str, commit: Oid) {
    let signature = git2::Signature::now("Ada", "ada@example.com").unwrap();
    let commit = repository.find_object(commit, None).unwrap();
    repository
        .tag(tag, &commit, &signature, tag, false)
        .unwrap();
}

fn loopback_credentials() -> GitOperationCredentials {
    git_operation_credentials_with_admin_allowlist_from_entries(&["127.0.0.0/8"])
}

fn serve(response: TestGitHttpServerResponse) -> (StartedGitHttpTestServer, RepositoryUrl) {
    let server = start_git_http_test_server_with_header_recording(response);
    let url = format!("http://127.0.0.1:{}/r.git", server.port)
        .parse()
        .unwrap();
    (server, url)
}

fn full_list(
    url: &RepositoryUrl,
    credentials: &GitOperationCredentials,
) -> Result<Vec<AdvertisedRef>, SourceError> {
    run_blocking_libgit2_operation_with_git_credentials(
        credentials,
        BlockingGitFetchOperationLimits::server_operation_limits(),
        || list_refs_libgit2(url.git_connection_url()),
    )
}

fn names_and_ids(refs: Vec<AdvertisedRef>) -> Vec<(String, Vec<u8>)> {
    refs.into_iter().map(|r| (r.name, r.oid)).collect()
}

fn assert_same_answers_as_the_full_list(
    case: &str,
    url: &RepositoryUrl,
    credentials: &GitOperationCredentials,
) {
    let all = full_list(url, credentials).unwrap();
    for branch in BRANCHES {
        assert_eq!(
            format!("{:?}", fetch_branch_head(url, credentials, branch)),
            format!("{:?}", branch_head(&all, branch)),
            "{case}: branch {branch:?}"
        );
    }
    for tag in TAGS {
        assert_eq!(
            format!("{:?}", fetch_tag_commit(url, credentials, tag)),
            format!("{:?}", tag_commit(&all, tag)),
            "{case}: tag {tag}"
        );
    }
    for name in REF_NAMES {
        assert_eq!(
            format!("{:?}", fetch_ref_commit(url, credentials, name)),
            format!("{:?}", ref_commit(&all, name)),
            "{case}: ref {name:?}"
        );
    }
    assert_eq!(
        names_and_ids(list_remote_refs(url, credentials).unwrap()),
        names_and_ids(all),
        "{case}: names, ids and order of all refs"
    );
}

fn repositories_with_every_kind_of_head() -> Vec<(&'static str, TempDir)> {
    let (named, _) = repository_with_many_kinds_of_refs();

    let (detached_at_branch, repository) = repository_with_many_kinds_of_refs();
    let main = repository.refname_to_id("refs/heads/main").unwrap();
    repository.set_head_detached(main).unwrap();

    let (detached, repository) = repository_with_many_kinds_of_refs();
    let pull_request = repository.refname_to_id("refs/pull/1/head").unwrap();
    repository.set_head_detached(pull_request).unwrap();

    let (unborn, repository) = repository_with_many_kinds_of_refs();
    repository.set_head("refs/heads/gone").unwrap();

    let empty = TempDir::new().unwrap();
    Repository::init_bare(empty.path()).unwrap();

    vec![
        ("HEAD names a branch", named),
        ("HEAD is detached at a branch", detached_at_branch),
        ("HEAD is detached elsewhere", detached),
        ("HEAD names a missing branch", unborn),
        ("empty repository", empty),
    ]
}

#[test]
fn every_lookup_over_http_gives_the_same_answer_as_the_full_list() {
    let responses: [(&str, Response); 4] = [
        ("version 2", TestGitHttpServerResponse::ServeRepository),
        (
            "version 2 without ref-prefix",
            TestGitHttpServerResponse::IgnoresRefPrefix,
        ),
        (
            "version 1",
            TestGitHttpServerResponse::ServesVersionOneForVersionTwo,
        ),
        ("version 0", TestGitHttpServerResponse::ServesVersionZero),
    ];
    for (case, directory) in repositories_with_every_kind_of_head() {
        for (version, response) in responses {
            let (_server, url) = serve(response(directory.path().to_owned()));
            assert_same_answers_as_the_full_list(
                &format!("{case}, {version}"),
                &url,
                &loopback_credentials(),
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_lookup_over_ssh_gives_the_same_answer_as_the_full_list() {
    let client_pem = ed25519_pem();
    let mut lookups = tokio::task::JoinSet::new();
    for environment in [
        SshServerEnvironment::PassedToGit,
        SshServerEnvironment::OverriddenToVersionOne,
        SshServerEnvironment::Ignored,
        SshServerEnvironment::RejectedWithMessage,
        SshServerEnvironment::ConnectionClosed,
    ] {
        let (port, _) = serve_git_over_ssh_with_environment(
            decode(&client_pem).public_key().clone(),
            vec![generate_random_ssh_host_private_key(
                russh::keys::Algorithm::Ed25519,
            )],
            environment,
        )
        .await;
        let ssh =
            SshGitPrivateKeyKnownHostsAndObservations::new(client_pem.clone().into(), Vec::new());
        for (case, directory) in repositories_with_every_kind_of_head() {
            let ssh = ssh.clone();
            lookups.spawn_blocking(move || {
                let url = format!("ssh://git@127.0.0.1:{port}{}", directory.path().display())
                    .parse()
                    .unwrap();
                assert_same_answers_as_the_full_list(
                    &format!("{case}, {environment:?}"),
                    &url,
                    &GitOperationCredentials::from(Some(ssh)),
                );
            });
        }
    }
    while let Some(finished) = lookups.join_next().await {
        finished.unwrap();
    }
}

fn resolve_host_port_to_loopback(
    host: String,
    _port: u16,
) -> BoxFuture<'static, std::io::Result<Vec<SocketAddr>>> {
    let digits = host
        .trim_start_matches("port-")
        .trim_end_matches(".example");
    let port: u16 = digits.parse().unwrap();
    Box::pin(async move { Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]) })
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ssh_address_without_a_scheme_is_asked_only_for_the_needed_refs() {
    let client_pem = ed25519_pem();
    let (port, mut finished_commands) = serve_git_over_ssh_with_environment(
        decode(&client_pem).public_key().clone(),
        vec![generate_random_ssh_host_private_key(
            russh::keys::Algorithm::Ed25519,
        )],
        SshServerEnvironment::PassedToGit,
    )
    .await;
    let allowlist = UserUrlDestinationAllowlist::parse(&["127.0.0.0/8".to_owned()])
        .unwrap()
        .with_dns_lookup_function(resolve_host_port_to_loopback);
    let ssh = SshGitPrivateKeyKnownHostsAndObservations::new(client_pem.into(), Vec::new());
    let credentials = GitOperationCredentials::from(Some(ssh))
        .with_guarded_http_client(HttpClientForUserSuppliedUrls::new(allowlist).unwrap());

    let (directory, _) = repository_with_many_kinds_of_refs();
    let path = directory.path().display().to_string();
    for user in ["git", "deploy"] {
        let url: RepositoryUrl = format!("{user}@port-{port}.example:{path}")
            .parse()
            .unwrap();
        let credentials = credentials.clone();
        tokio::task::spawn_blocking(move || {
            fetch_branch_head(&url, &credentials, Some("main")).unwrap();
            assert_same_answers_as_the_full_list(user, &url, &credentials);
        })
        .await
        .unwrap();

        let first = finished_commands.recv().await.unwrap();
        assert_eq!(first, ("version=2".to_owned(), 0), "{user}");
        while finished_commands.try_recv().is_ok() {}
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_of_an_allowed_host_does_not_reach_a_second_host() {
    let (port, accepted) = spawn_loopback_tcp_listener_counting_accepted_connections();
    let allowlist = UserUrlDestinationAllowlist::parse(&["127.0.0.0/8".to_owned()])
        .unwrap()
        .with_dns_lookup_function(resolve_host_port_to_loopback);
    let ssh = SshGitPrivateKeyKnownHostsAndObservations::new(ed25519_pem().into(), Vec::new());
    let credentials = GitOperationCredentials::from(Some(ssh))
        .with_guarded_http_client(HttpClientForUserSuppliedUrls::new(allowlist).unwrap());
    let scope = CredentialScope {
        hosts: vec!["allowed.example".to_owned()],
        repositories: Vec::new(),
    };
    let address = format!("git@allowed.example:o@port-{port}.example:r");

    if let Ok(url) = address.parse::<RepositoryUrl>()
        && repository_url_is_allowed(&scope, url.git_connection_url())
    {
        let _ = tokio::task::spawn_blocking(move || {
            fetch_branch_head(&url, &credentials, Some("main"))
        })
        .await
        .unwrap();
    }

    assert_eq!(accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn git_on_an_ssh_server_ends_without_an_error_after_a_lookup() {
    let (directory, _) = repository_with_many_kinds_of_refs();
    for environment in [
        SshServerEnvironment::PassedToGit,
        SshServerEnvironment::OverriddenToVersionOne,
        SshServerEnvironment::Ignored,
        SshServerEnvironment::RejectedWithMessage,
    ] {
        let client_pem = ed25519_pem();
        let (port, mut finished_commands) = serve_git_over_ssh_with_environment(
            decode(&client_pem).public_key().clone(),
            vec![generate_random_ssh_host_private_key(
                russh::keys::Algorithm::Ed25519,
            )],
            environment,
        )
        .await;
        let ssh = SshGitPrivateKeyKnownHostsAndObservations::new(client_pem.into(), Vec::new());
        let url: RepositoryUrl =
            format!("ssh://git@127.0.0.1:{port}{}", directory.path().display())
                .parse()
                .unwrap();

        tokio::task::spawn_blocking(move || {
            fetch_branch_head(
                &url,
                &GitOperationCredentials::from(Some(ssh)),
                Some("main"),
            )
        })
        .await
        .unwrap()
        .unwrap();

        let (_, exit_code) = finished_commands.recv().await.unwrap();
        assert_eq!(exit_code, 0, "{environment:?}");
    }
}

#[test]
fn a_rate_limit_on_the_second_request_is_not_followed_by_the_full_list() {
    let (directory, _) = repository_with_many_kinds_of_refs();
    let (server, url) = serve(TestGitHttpServerResponse::RateLimitsUploadPack(
        directory.path().to_owned(),
    ));

    let head = fetch_branch_head(&url, &loopback_credentials(), Some("main"));

    assert!(
        matches!(
            head,
            Err(SourceError::HostRateLimitRefused {
                rate_limit_reset_at: Some(_),
                ..
            })
        ),
        "{:?}",
        head.map(|head| head.branch)
    );
    assert_eq!(server.recorded_http_request_heads().len(), 2);
}

#[test]
fn only_refs_that_can_answer_the_lookup_are_requested() {
    let (directory, _) = repository_with_many_kinds_of_refs();
    let requested = |lookup: &dyn Fn(&RepositoryUrl, &GitOperationCredentials)| {
        let (server, url) = serve(TestGitHttpServerResponse::ServeRepository(
            directory.path().to_owned(),
        ));
        lookup(&url, &loopback_credentials());
        assert!(server.recorded_http_request_heads().iter().all(|head| {
            head.to_ascii_lowercase()
                .contains("git-protocol: version=2")
        }));
        let bodies = server.recorded_http_request_bodies();
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        bodies[1]
            .lines()
            .filter_map(|line| Some(line.split_once("ref-prefix ")?.1.to_owned()))
            .collect::<Vec<_>>()
    };

    assert_eq!(
        requested(&|url, credentials| {
            fetch_branch_head(url, credentials, Some("main")).unwrap();
        }),
        ["refs/heads/main"]
    );
    assert_eq!(
        requested(&|url, credentials| {
            fetch_branch_head(url, credentials, None).unwrap();
        }),
        ["HEAD", "refs/heads/"]
    );
    assert_eq!(
        requested(&|url, credentials| {
            fetch_tag_commit(url, credentials, "v1.0").unwrap();
        }),
        ["refs/tags/v1.0"]
    );
    assert_eq!(
        requested(&|url, credentials| {
            fetch_ref_commit(url, credentials, Some("v1.0")).unwrap();
        }),
        ["refs/heads/v1.0", "refs/tags/v1.0", "v1.0"]
    );
}

#[test]
fn a_server_without_version_2_is_asked_only_once() {
    let (directory, _) = repository_with_many_kinds_of_refs();
    let (server, url) = serve(TestGitHttpServerResponse::ServesVersionZero(
        directory.path().to_owned(),
    ));

    fetch_branch_head(&url, &loopback_credentials(), Some("main")).unwrap();

    let heads = server.recorded_http_request_heads();
    assert_eq!(heads.len(), 1, "{heads:?}");
    assert!(
        heads[0]
            .to_ascii_lowercase()
            .contains("git-protocol: version=2")
    );
}

fn version_2_answer(capabilities: &[&str]) -> Vec<u8> {
    let mut answer = encode_packet(b"version 2\n");
    for capability in capabilities {
        answer.extend(encode_packet(format!("{capability}\n").as_bytes()));
    }
    answer.extend(b"0000");
    answer
}

#[test]
fn an_unusable_version_2_answer_falls_back_to_the_full_list() {
    let (directory, repository) = repository_with_many_kinds_of_refs();
    let main = repository.refname_to_id("refs/heads/main").unwrap();
    let line = format!("{main} refs/heads/main\n");
    let usable = version_2_answer(&["ls-refs=unborn", "object-format=sha1"]);
    let complete = [encode_packet(line.as_bytes()), b"0000".to_vec()].concat();
    let cases: Vec<(&str, Vec<u8>, Vec<u8>)> = vec![
        (
            "no ls-refs",
            version_2_answer(&["fetch=shallow"]),
            complete.clone(),
        ),
        (
            "other object format",
            version_2_answer(&["ls-refs", "object-format=sha256"]),
            complete.clone(),
        ),
        (
            "endless capabilities",
            version_2_answer(&["ls-refs"; 300]),
            complete.clone(),
        ),
        (
            "capabilities cut off",
            usable[..usable.len() - 4].to_vec(),
            complete,
        ),
        ("empty reply", usable.clone(), Vec::new()),
        (
            "reply cut off after a line",
            usable.clone(),
            encode_packet(line.as_bytes()),
        ),
        (
            "error line",
            usable.clone(),
            encode_packet(b"ERR not today\n"),
        ),
        (
            "short object id",
            usable.clone(),
            [encode_packet(b"abc refs/heads/main\n"), b"0000".to_vec()].concat(),
        ),
        ("no packets", usable, b"<html>busy</html>".to_vec()),
    ];
    for (case, version_2_advertisement, upload_pack_response) in cases {
        let (server, url) = serve(TestGitHttpServerResponse::ServesOnlyVersionZeroCorrectly {
            repository: directory.path().to_owned(),
            version_2_advertisement,
            upload_pack_response,
        });

        let head = fetch_branch_head(&url, &loopback_credentials(), Some("main"));

        assert_eq!(head.unwrap().commit, main.as_bytes(), "{case}");
        let last = server.recorded_http_request_heads().pop().unwrap();
        assert!(
            !last.to_ascii_lowercase().contains("git-protocol"),
            "{case}"
        );
    }
}

#[test]
fn a_server_that_names_no_object_format_is_not_sent_one() {
    let (directory, repository) = repository_with_many_kinds_of_refs();
    let main = repository.refname_to_id("refs/heads/main").unwrap();
    let line = format!("{main} refs/heads/main\n");
    let (server, url) = serve(TestGitHttpServerResponse::ServesOnlyVersionZeroCorrectly {
        repository: directory.path().to_owned(),
        version_2_advertisement: version_2_answer(&["ls-refs"]),
        upload_pack_response: [encode_packet(line.as_bytes()), b"0000".to_vec()].concat(),
    });

    let head = fetch_branch_head(&url, &loopback_credentials(), Some("main")).unwrap();

    assert_eq!(head.commit, main.as_bytes());
    let bodies = server.recorded_http_request_bodies();
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert!(!bodies[1].contains("object-format"), "{bodies:?}");
}

#[test]
fn a_very_long_branch_name_is_reported_as_missing() {
    let (directory, _) = repository_with_many_kinds_of_refs();
    let (_server, url) = serve(TestGitHttpServerResponse::ServeRepository(
        directory.path().to_owned(),
    ));
    let name = "ä".repeat(70_000);

    let head = fetch_branch_head(&url, &loopback_credentials(), Some(&name));

    assert!(matches!(head, Err(SourceError::BranchNotFound { .. })));
}

#[test]
fn a_sha256_repository_fails_with_the_text_of_the_full_list() {
    let directory = TempDir::new().unwrap();
    let created = std::process::Command::new("git")
        .args(["init", "--bare", "--object-format=sha256"])
        .arg(directory.path())
        .output()
        .unwrap();
    assert!(created.status.success());
    let (_server, url) = serve(TestGitHttpServerResponse::ServeRepository(
        directory.path().to_owned(),
    ));
    let credentials = loopback_credentials();

    assert_eq!(
        format!("{:?}", fetch_branch_head(&url, &credentials, None).err()),
        format!(
            "{:?}",
            full_list(&url, &credentials)
                .and_then(|refs| branch_head(&refs, None))
                .err()
        ),
    );
}

#[test]
fn every_request_of_a_lookup_carries_the_login() {
    let (directory, repository) = repository_with_many_kinds_of_refs();
    let main = repository.refname_to_id("refs/heads/main").unwrap();
    let (server, url) = serve(TestGitHttpServerResponse::RequiresAuthorization(
        directory.path().to_owned(),
    ));
    let with_login: RepositoryUrl = format!("http://user:token@127.0.0.1:{}/r.git", server.port)
        .parse()
        .unwrap();
    let credentials = loopback_credentials();

    let head = fetch_branch_head(&with_login, &credentials, Some("main")).unwrap();
    assert_eq!(head.commit, main.as_bytes());
    let heads = server.recorded_http_request_heads();
    assert_eq!(heads.len(), 2);
    assert!(
        heads
            .iter()
            .all(|head| head.to_ascii_lowercase().contains("authorization: basic "))
    );

    assert_eq!(
        format!(
            "{:?}",
            fetch_branch_head(&url, &credentials, Some("main")).err()
        ),
        format!("{:?}", full_list(&url, &credentials).err()),
    );
    assert_eq!(
        server.recorded_http_request_heads().len(),
        4,
        "A refused login is not tried a second time."
    );
}

#[test]
fn the_lookup_goes_on_at_the_address_of_a_redirect() {
    let (directory, repository) = repository_with_many_kinds_of_refs();
    let main = repository.refname_to_id("refs/heads/main").unwrap();
    let (serving, target) = serve(TestGitHttpServerResponse::ServeRepository(
        directory.path().to_owned(),
    ));
    let origin = target.git_connection_url().trim_end_matches("/r.git");
    let (redirecting, url) = serve(TestGitHttpServerResponse::RedirectTo(origin.to_owned()));

    let head = fetch_branch_head(&url, &loopback_credentials(), Some("main")).unwrap();

    assert_eq!(head.commit, main.as_bytes());
    assert_eq!(redirecting.recorded_http_request_heads().len(), 1);
    assert_eq!(serving.recorded_http_request_heads().len(), 2);
}

#[test]
fn a_server_that_ignores_ref_prefix_is_not_asked_for_the_full_list_again() {
    let (directory, _) = repository_with_many_kinds_of_refs();
    let (server, url) = serve(TestGitHttpServerResponse::IgnoresRefPrefix(
        directory.path().to_owned(),
    ));

    fetch_branch_head(&url, &loopback_credentials(), Some("main")).unwrap();

    assert_eq!(server.recorded_http_request_heads().len(), 2);
}

#[test]
fn a_refused_redirect_fails_with_the_text_of_the_full_list() {
    let (other_host_port, accepted) = spawn_loopback_tcp_listener_counting_accepted_connections();
    let (_redirecting, url) = serve(TestGitHttpServerResponse::RedirectTo(format!(
        "http://localhost:{other_host_port}"
    )));
    let credentials =
        git_operation_credentials_with_admin_allowlist_from_entries(&["127.0.0.0/8", "localhost"]);

    let looked_up = fetch_branch_head(&url, &credentials, Some("main")).err();

    assert!(looked_up.is_some());
    assert_eq!(
        format!("{looked_up:?}"),
        format!("{:?}", full_list(&url, &credentials).err())
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_login_over_ssh_fails_with_the_text_of_the_full_list() {
    let (directory, _) = repository_with_many_kinds_of_refs();
    let port = serve_git_over_ssh(
        decode(&ed25519_pem()).public_key().clone(),
        vec![generate_random_ssh_host_private_key(
            russh::keys::Algorithm::Ed25519,
        )],
    )
    .await;
    let url: RepositoryUrl = format!("ssh://git@127.0.0.1:{port}{}", directory.path().display())
        .parse()
        .unwrap();
    let foreign = SshGitPrivateKeyKnownHostsAndObservations::new(ed25519_pem().into(), Vec::new());
    let credentials = GitOperationCredentials::from(Some(foreign));

    let (looked_up, listed) = tokio::task::spawn_blocking(move || {
        (
            fetch_branch_head(&url, &credentials, Some("main")).err(),
            full_list(&url, &credentials).err(),
        )
    })
    .await
    .unwrap();

    assert!(looked_up.is_some());
    assert_eq!(format!("{looked_up:?}"), format!("{listed:?}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_repository_over_ssh_fails_with_the_text_of_the_full_list() {
    let client_pem = ed25519_pem();
    let port = serve_git_over_ssh(
        decode(&client_pem).public_key().clone(),
        vec![generate_random_ssh_host_private_key(
            russh::keys::Algorithm::Ed25519,
        )],
    )
    .await;
    let url: RepositoryUrl = format!("ssh://git@127.0.0.1:{port}/nowhere/r.git")
        .parse()
        .unwrap();
    let ssh = SshGitPrivateKeyKnownHostsAndObservations::new(client_pem.into(), Vec::new());
    let credentials = GitOperationCredentials::from(Some(ssh));

    let (looked_up, listed) = tokio::task::spawn_blocking(move || {
        (
            fetch_branch_head(&url, &credentials, Some("main")).err(),
            full_list(&url, &credentials).err(),
        )
    })
    .await
    .unwrap();

    assert!(looked_up.is_some());
    assert_eq!(format!("{looked_up:?}"), format!("{listed:?}"));
}
