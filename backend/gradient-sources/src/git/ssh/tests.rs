/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![allow(clippy::disallowed_methods, reason = "test SSH server")]

use super::{SshGitPrivateKeyKnownHostsAndObservations, fetch_ssh_host_key, is_ssh_address};
use crate::SourceError;
use crate::git::commit_info::{fetch_commit, head_refspec};
use crate::git::git_credentials::GitOperationCredentials;
use crate::git::guarded_git_network_connections::{
    clone_git_http_client_or_public_client, set_guarded_git_client_to_allow_loopback_for_tests,
};
use crate::git::remote::fetch_branch_head;
use crate::git::tests::fixtures::spawn_loopback_tcp_listener_counting_accepted_connections;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_util::http_validation::{
    UserUrlDestinationAllowlist, parse_and_check_allowed_outbound_url,
};
use gradient_wire::messages::{GitServerSshHostKey, GitSshHostKeyObservation};
use russh::keys::{Algorithm, EcdsaCurve, PrivateKey, PublicKey};
use russh::server::{Auth, ChannelOpenHandle, Handle, Msg, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId, MethodKind, MethodSet};
use ssh_key::LineEnding;
use ssh_key::private::Ed25519Keypair;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

pub(crate) fn ed25519_pem() -> String {
    let pair = ed25519_compact::KeyPair::generate();
    ssh_key::PrivateKey::from(Ed25519Keypair::from_seed(&pair.sk.seed()))
        .to_openssh(LineEnding::LF)
        .unwrap()
        .to_string()
}

pub(crate) fn decode(pem: &str) -> PrivateKey {
    russh::keys::decode_secret_key(pem, None).unwrap()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SshServerEnvironment {
    PassedToGit,
    OverriddenToVersionOne,
    Ignored,
    RejectedWithMessage,
    ConnectionClosed,
}

struct GitServer {
    client_key: PublicKey,
    environment: SshServerEnvironment,
    git_protocol: String,
    finished_commands: mpsc::UnboundedSender<(String, i32)>,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl russh::server::Handler for GitServer {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if ["git", "deploy"].contains(&user)
            && key.public_key.key_data() == self.client_key.key_data()
        {
            return Ok(Auth::Accept);
        }

        Ok(Auth::reject())
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn env_request(
        &mut self,
        id: ChannelId,
        name: &str,
        value: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        assert_eq!(name, "GIT_PROTOCOL");
        match self.environment {
            SshServerEnvironment::PassedToGit => self.git_protocol = value.to_owned(),
            SshServerEnvironment::OverriddenToVersionOne => {
                self.git_protocol = "version=1".to_owned();
            }
            SshServerEnvironment::Ignored => {}
            SshServerEnvironment::RejectedWithMessage => session.channel_failure(id)?,
            SshServerEnvironment::ConnectionClosed => return Err(russh::Error::Disconnect),
        }
        Ok(())
    }

    async fn exec_request(
        &mut self,
        id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(channel) = self.channels.remove(&id) else {
            return session.channel_failure(id);
        };

        session.channel_success(id)?;
        let command = String::from_utf8_lossy(data).into_owned();
        tokio::spawn(run_in_shell(
            channel,
            session.handle(),
            command,
            self.git_protocol.clone(),
            self.finished_commands.clone(),
        ));
        Ok(())
    }
}

async fn run_in_shell(
    channel: Channel<Msg>,
    handle: Handle,
    command: String,
    git_protocol: String,
    finished_commands: mpsc::UnboundedSender<(String, i32)>,
) {
    let id = channel.id();
    let mut child = tokio::process::Command::new("sh")
        .args(["-c", &command])
        .env("GIT_PROTOCOL", &git_protocol)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (mut from_client, mut to_client) = tokio::io::split(channel.into_stream());
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let input = tokio::spawn(async move { tokio::io::copy(&mut from_client, &mut stdin).await });

    let _ = tokio::io::copy(&mut stdout, &mut to_client).await;
    let _ = to_client.flush().await;
    let code = child.wait().await.ok().and_then(|s| s.code()).unwrap_or(1);
    let _ = finished_commands.send((git_protocol, code));
    input.abort();
    let _ = handle
        .exit_status_request(id, u32::try_from(code).unwrap_or(1))
        .await;
    let _ = handle.eof(id).await;
    let _ = handle.close(id).await;
}

pub(crate) async fn serve_git_over_ssh(client_key: PublicKey, host_keys: Vec<PrivateKey>) -> u16 {
    serve_git_over_ssh_with_environment(client_key, host_keys, SshServerEnvironment::PassedToGit)
        .await
        .0
}

pub(crate) async fn serve_git_over_ssh_with_environment(
    client_key: PublicKey,
    host_keys: Vec<PrivateKey>,
    environment: SshServerEnvironment,
) -> (u16, mpsc::UnboundedReceiver<(String, i32)>) {
    set_guarded_git_client_to_allow_loopback_for_tests();
    let config = Arc::new(russh::server::Config {
        methods: MethodSet::from(&[MethodKind::PublicKey][..]),
        keys: host_keys,
        preferred: gradient_util::ssh::ALGORITHMS,
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (sender, finished_commands) = mpsc::unbounded_channel();

    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let handler = GitServer {
                client_key: client_key.clone(),
                environment,
                git_protocol: String::new(),
                finished_commands: sender.clone(),
                channels: HashMap::new(),
            };
            let config = config.clone();
            tokio::spawn(async move {
                if let Ok(session) = russh::server::run_stream(config, socket, handler).await {
                    let _ = session.await;
                }
            });
        }
    });

    (port, finished_commands)
}

#[test]
fn addresses_without_a_scheme_are_ssh_only_with_a_user_and_a_host() {
    for address in [
        "ssh://git.example.com/org/repo.git",
        "ssh+git://git@git.example.com/org/repo.git",
        "git+ssh://git@git.example.com/org/repo.git",
        "git@git.example.com:org/repo.git",
        "deploy@git.example.com:/srv/repo",
        "git@[::1]:org/repo.git",
    ] {
        assert!(is_ssh_address(address), "{address}");
    }
    for address in [
        "https://git@git.example.com/org/repo.git",
        "git://git.example.com/org/repo.git",
        "file:///srv/git@host:repo",
        "/srv/git@host:repo",
        "./git@host:repo",
        "/srv/repo:main",
        "/srv/repo",
        "repo",
        "",
    ] {
        assert!(!is_ssh_address(address), "{address}");
    }
}

pub(crate) fn generate_random_ssh_host_private_key(algorithm: Algorithm) -> PrivateKey {
    PrivateKey::random(&mut rand::rng(), algorithm).unwrap()
}

fn make_saved_git_server_ssh_host_key_for_local_test_server(
    port: u16,
    key: &PrivateKey,
) -> GitServerSshHostKey {
    GitServerSshHostKey {
        host: "127.0.0.1".into(),
        port,
        public_key: key.public_key().to_openssh().unwrap(),
    }
}

fn commit(repo: &git2::Repository, message: &str) -> git2::Oid {
    let sig = git2::Signature::now("Ada", "ada@example.com").unwrap();
    let tree = repo
        .find_tree(repo.index().unwrap().write_tree().unwrap())
        .unwrap();
    let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
    let parents: Vec<&git2::Commit> = parent.iter().collect();
    repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parents)
        .unwrap()
}

pub(crate) fn create_temp_git_repository_with_two_commits_on_main() -> (tempfile::TempDir, git2::Oid)
{
    let dir = tempfile::TempDir::new().unwrap();
    let repo = git2::Repository::init(dir.path()).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    commit(&repo, "first");
    let tip = commit(&repo, "second");
    (dir, tip)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repository_is_listed_and_fetched_over_ssh_with_the_project_key() {
    let (dir, tip) = create_temp_git_repository_with_two_commits_on_main();
    let client_pem = ed25519_pem();
    let host_key = generate_random_ssh_host_private_key(Algorithm::Ed25519);
    let port = serve_git_over_ssh(
        decode(&client_pem).public_key().clone(),
        vec![host_key.clone()],
    )
    .await;
    let ssh_url: gradient_types::RepositoryUrl =
        format!("ssh://git@127.0.0.1:{port}{}", dir.path().display())
            .parse()
            .unwrap();
    let saved = vec![make_saved_git_server_ssh_host_key_for_local_test_server(
        port, &host_key,
    )];
    let ssh = SshGitPrivateKeyKnownHostsAndObservations::new(client_pem.into(), saved.clone());
    let foreign = SshGitPrivateKeyKnownHostsAndObservations::new(ed25519_pem().into(), saved);

    let (head, fetched, wrong_key) = tokio::task::spawn_blocking({
        let ssh = ssh.clone();
        move || {
            (
                fetch_branch_head(
                    &ssh_url,
                    &GitOperationCredentials::from(Some(ssh.clone())),
                    None,
                ),
                fetch_commit(
                    &ssh_url,
                    &GitOperationCredentials::from(Some(ssh.clone())),
                    &head_refspec(None),
                    None,
                ),
                fetch_branch_head(
                    &ssh_url,
                    &GitOperationCredentials::from(Some(foreign.clone())),
                    None,
                ),
            )
        }
    })
    .await
    .unwrap();

    let head = head.unwrap();
    assert_eq!(head.branch, "refs/heads/main");
    assert_eq!(head.commit, tip.as_bytes());
    assert_eq!(fetched.unwrap().hash, tip.as_bytes());
    assert!(wrong_key.is_err());
    assert!(ssh.observations().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_host_is_accepted_and_reported_as_learned() {
    let (dir, _) = create_temp_git_repository_with_two_commits_on_main();
    let client_pem = ed25519_pem();
    let host_key = generate_random_ssh_host_private_key(Algorithm::Ed25519);
    let port = serve_git_over_ssh(
        decode(&client_pem).public_key().clone(),
        vec![host_key.clone()],
    )
    .await;
    let ssh_url: gradient_types::RepositoryUrl =
        format!("ssh://git@127.0.0.1:{port}{}", dir.path().display())
            .parse()
            .unwrap();
    let ssh = SshGitPrivateKeyKnownHostsAndObservations::new(client_pem.into(), Vec::new());

    let head = tokio::task::spawn_blocking({
        let ssh = ssh.clone();
        move || {
            fetch_branch_head(
                &ssh_url,
                &GitOperationCredentials::from(Some(ssh.clone())),
                None,
            )
        }
    })
    .await
    .unwrap();

    assert!(head.is_ok(), "{:?}", head.err());
    assert_eq!(
        ssh.observations(),
        vec![GitSshHostKeyObservation::UnknownHostKeyAcceptedForSaving {
            key: make_saved_git_server_ssh_host_key_for_local_test_server(port, &host_key),
        }]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_host_key_is_accepted_silently() {
    let (dir, tip) = create_temp_git_repository_with_two_commits_on_main();
    let client_pem = ed25519_pem();
    let host_key = generate_random_ssh_host_private_key(Algorithm::Ed25519);
    let port = serve_git_over_ssh(
        decode(&client_pem).public_key().clone(),
        vec![host_key.clone()],
    )
    .await;
    let ssh_url: gradient_types::RepositoryUrl =
        format!("ssh://git@LocalHost:{port}{}", dir.path().display())
            .parse()
            .unwrap();
    let saved = GitServerSshHostKey {
        host: "localhost".into(),
        ..make_saved_git_server_ssh_host_key_for_local_test_server(port, &host_key)
    };
    let ssh = SshGitPrivateKeyKnownHostsAndObservations::new(client_pem.into(), vec![saved]);
    let credentials = GitOperationCredentials::from(Some(ssh.clone())).with_guarded_http_client(
        HttpClientForUserSuppliedUrls::new(
            UserUrlDestinationAllowlist::parse(&["localhost".to_owned()]).unwrap(),
        )
        .unwrap(),
    );

    let (head, fetched) = tokio::task::spawn_blocking(move || {
        (
            fetch_branch_head(&ssh_url, &credentials, None),
            fetch_commit(&ssh_url, &credentials, &head_refspec(None), None),
        )
    })
    .await
    .unwrap();

    assert!(head.is_ok(), "{:?}", head.err());
    assert_eq!(fetched.unwrap().hash, tip.as_bytes());
    assert!(ssh.observations().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_different_host_key_is_refused_and_reported_as_changed() {
    let (dir, _) = create_temp_git_repository_with_two_commits_on_main();
    let client_pem = ed25519_pem();
    let host_key = generate_random_ssh_host_private_key(Algorithm::Ed25519);
    let port = serve_git_over_ssh(
        decode(&client_pem).public_key().clone(),
        vec![host_key.clone()],
    )
    .await;
    let ssh_url: gradient_types::RepositoryUrl =
        format!("ssh://git@127.0.0.1:{port}{}", dir.path().display())
            .parse()
            .unwrap();
    let ssh = SshGitPrivateKeyKnownHostsAndObservations::new(
        client_pem.into(),
        vec![make_saved_git_server_ssh_host_key_for_local_test_server(
            port,
            &generate_random_ssh_host_private_key(Algorithm::Ed25519),
        )],
    );

    let head = tokio::task::spawn_blocking({
        let ssh = ssh.clone();
        move || {
            fetch_branch_head(
                &ssh_url,
                &GitOperationCredentials::from(Some(ssh.clone())),
                None,
            )
        }
    })
    .await
    .unwrap();

    let error = head.err().unwrap().to_string();
    assert!(error.contains("changed"), "{error}");
    assert_eq!(
        ssh.observations(),
        vec![GitSshHostKeyObservation::HostKeyMismatchConnectionRefused {
            host: "127.0.0.1".into(),
            port,
            server_key_fingerprint: host_key
                .public_key()
                .fingerprint(russh::keys::HashAlg::Sha256)
                .to_string(),
        }]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_ecdsa_key_still_matches_when_the_host_also_offers_ed25519() {
    let (dir, _) = create_temp_git_repository_with_two_commits_on_main();
    let client_pem = ed25519_pem();
    let ecdsa = generate_random_ssh_host_private_key(Algorithm::Ecdsa {
        curve: EcdsaCurve::NistP256,
    });
    let port = serve_git_over_ssh(
        decode(&client_pem).public_key().clone(),
        vec![
            generate_random_ssh_host_private_key(Algorithm::Ed25519),
            ecdsa.clone(),
        ],
    )
    .await;
    let ssh_url: gradient_types::RepositoryUrl =
        format!("ssh://git@127.0.0.1:{port}{}", dir.path().display())
            .parse()
            .unwrap();
    let ssh = SshGitPrivateKeyKnownHostsAndObservations::new(
        client_pem.into(),
        vec![make_saved_git_server_ssh_host_key_for_local_test_server(
            port, &ecdsa,
        )],
    );

    let head = tokio::task::spawn_blocking({
        let ssh = ssh.clone();
        move || {
            fetch_branch_head(
                &ssh_url,
                &GitOperationCredentials::from(Some(ssh.clone())),
                None,
            )
        }
    })
    .await
    .unwrap();

    assert!(head.is_ok(), "{:?}", head.err());
    assert!(ssh.observations().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_presented_host_key_can_be_fetched_without_a_saved_one() {
    let host_key = generate_random_ssh_host_private_key(Algorithm::Ed25519);
    let port = serve_git_over_ssh(
        decode(&ed25519_pem()).public_key().clone(),
        vec![host_key.clone()],
    )
    .await;

    let presented =
        fetch_ssh_host_key("127.0.0.1", port, &clone_git_http_client_or_public_client())
            .await
            .unwrap();

    assert_eq!(presented, host_key.public_key().to_openssh().unwrap());
}

#[test]
fn test_ssh_repository_listing_at_loopback_with_public_only_admin_allowlist_fails_with_git_server_address_refused_by_admin_allowlist_and_accepts_no_tcp_connection()
 {
    let (port, accepted) = spawn_loopback_tcp_listener_counting_accepted_connections();
    let url: gradient_types::RepositoryUrl =
        format!("ssh://git@127.0.0.1:{port}/repo").parse().unwrap();
    let allowlist = UserUrlDestinationAllowlist::default();
    let http_reason =
        parse_and_check_allowed_outbound_url(&format!("http://127.0.0.1:{port}/repo"), &allowlist)
            .unwrap_err()
            .to_string();
    let credentials = GitOperationCredentials::from(Some(
        SshGitPrivateKeyKnownHostsAndObservations::new(ed25519_pem().into(), Vec::new()),
    ))
    .with_guarded_http_client(HttpClientForUserSuppliedUrls::new(allowlist).unwrap());

    let listed = fetch_branch_head(&url, &credentials, None);

    match listed {
        Err(SourceError::GitServerAddressRefusedByAdminAllowlist { reason }) => {
            assert_eq!(reason, http_reason);
        }
        result => panic!("Expected rejection from the admin allowlist, but got {result:?}."),
    }
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        0,
        "The listener accepted the connection, but this address is not on the admin allowlist."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn public_only_allowlist_refuses_ssh_host_key_scan_of_loopback_and_faked_internal_host_with_same_refusal_text_as_http_client_and_listener_accepts_no_connection()
 {
    let (port, accepted) = spawn_loopback_tcp_listener_counting_accepted_connections();
    let allowlist = UserUrlDestinationAllowlist::default().with_dns_lookup_function(|_, port| {
        Box::pin(async move { Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]) })
    });
    let http_reason =
        parse_and_check_allowed_outbound_url(&format!("http://127.0.0.1:{port}/"), &allowlist)
            .unwrap_err()
            .to_string();
    let client = HttpClientForUserSuppliedUrls::new(allowlist).unwrap();

    let mut reasons = Vec::new();
    for host in ["127.0.0.1", "internal.example"] {
        match fetch_ssh_host_key(host, port, &client).await {
            Err(SourceError::GitServerAddressRefusedByAdminAllowlist { reason }) => {
                reasons.push(reason);
            }
            result => panic!("Expected rejection from the admin allowlist, but got {result:?}."),
        }
    }

    assert_eq!(reasons[0], http_reason);
    assert!(reasons[1].contains("internal.example"), "{}", reasons[1]);
    assert!(
        !reasons[1].contains("127.0.0.1"),
        "Don't specify the address that the hostname resolved to in a rejection for a hostname: {}",
        reasons[1]
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        0,
        "The listener accepted the connection, but this address is not on the admin allowlist."
    );
}
