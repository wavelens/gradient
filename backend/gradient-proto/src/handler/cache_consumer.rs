/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::{Duration, Instant};

use gradient_core::upstream::{SampleKind, breakers, inbound_cached_path};
use gradient_db::caches::upstream::GradientProtoUpstream;
use gradient_types::{NixPathInfo, StorePath, StorePathMapper};
use gradient_util::http_base_url::ValidatedHttpBaseUrl;
use gradient_util::http_validation::UserUrlDestinationAllowlist;
use gradient_util::nix_hash::normalize_nar_hash;
use gradient_wire::session::frame::ProtoSocket;
use gradient_wire::types::{CachedPath, GradientCapabilities, QueryMode, UrlWithSecretQuery};
use tracing::warn;

use gradient_wire::messages::{ClientMessage, ServerMessage};

const SEND_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn proto_ws_url(base_url: &ValidatedHttpBaseUrl, remote_cache: &str) -> String {
    let base = base_url.as_str();
    let ws = match base.strip_prefix("http://") {
        Some(rest) => format!("ws://{rest}"),
        None => format!("wss://{}", base.trim_start_matches("https://")),
    };
    format!("{ws}/cache/{remote_cache}/proto")
}

fn consumer_capabilities() -> GradientCapabilities {
    GradientCapabilities {
        core: true,
        build: false,
        eval: false,
        network: false,
        secrets: false,
        exec: false,
        cache: true,
        federate: false,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UpstreamConnectError {
    #[error("the URL is not an allowed destination: {0}")]
    DestinationNotAllowed(String),
    #[error("{0:#}")]
    Dial(anyhow::Error),
    #[error("the connection closed before the handshake finished")]
    Closed,
    #[error("the server did not finish the handshake within {}s", HANDSHAKE_TIMEOUT.as_secs())]
    TimedOut,
    #[error("Server refused the connection: {0}")]
    Refused(String),
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const UPSTREAM_CACHE_TIMEOUT: Duration = Duration::from_secs(10);

async fn connect_upstream_cache(
    base_url: &ValidatedHttpBaseUrl,
    remote_cache: &str,
    api_key: Option<&str>,
    allowlist: &UserUrlDestinationAllowlist,
) -> Result<ProtoSocket, UpstreamConnectError> {
    let handshake = async {
        let addrs = allowlist
            .allowed_socket_addresses_for_url(base_url)
            .await
            .map_err(|e| UpstreamConnectError::DestinationNotAllowed(e.to_string()))?;
        let url = proto_ws_url(base_url, remote_cache);
        let mut socket =
            gradient_wire::client::dial_with_prechecked_socket_addrs(&url, &addrs, api_key)
                .await
                .map_err(UpstreamConnectError::Dial)?;

        let init = ClientMessage::InitConnection {
            capabilities: consumer_capabilities(),
            id: uuid::Uuid::now_v7().to_string(),
        };
        socket
            .send_client_msg(&init)
            .await
            .map_err(|_| UpstreamConnectError::Closed)?;

        match socket.recv_server_msg().await {
            None => Err(UpstreamConnectError::Closed),
            Some(ServerMessage::InitAck { .. }) => Ok(socket),
            Some(
                ServerMessage::Reject { reason, .. }
                | ServerMessage::Error {
                    message: reason, ..
                },
            ) => Err(UpstreamConnectError::Refused(reason)),
            Some(other) => Err(UpstreamConnectError::Refused(format!(
                "unexpected {} message",
                other.variant_name()
            ))),
        }
    };
    tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
        .await
        .map_err(|_| UpstreamConnectError::TimedOut)?
}

pub async fn check_upstream_cache_reachable(
    base_url: &ValidatedHttpBaseUrl,
    remote_cache: &str,
    api_key: Option<&str>,
    allowlist: &UserUrlDestinationAllowlist,
) -> Result<(), UpstreamConnectError> {
    connect_upstream_cache(base_url, remote_cache, api_key, allowlist)
        .await
        .map(drop)
}

#[derive(Debug, thiserror::Error)]
enum UpstreamAnswerError {
    #[error(transparent)]
    Connect(#[from] UpstreamConnectError),
    #[error("the connection closed before the answer")]
    Closed,
    #[error("no answer within {}s", UPSTREAM_CACHE_TIMEOUT.as_secs())]
    TimedOut,
    #[error("the other server refused the query: {0}")]
    Refused(String),
}

pub(crate) async fn pull_paths(
    upstream: &GradientProtoUpstream,
    api_key: Option<&str>,
    allowlist: &UserUrlDestinationAllowlist,
    mapper: &StorePathMapper,
    paths: &[StorePath],
) -> Vec<CachedPath> {
    let Some(public_key) = upstream.public_key.as_deref() else {
        warn!(upstream = %upstream.id, "Skip the upstream cache. A public key is missing.");
        return vec![];
    };
    if !breakers().allows(upstream.id) {
        return vec![];
    }

    let asked: Vec<String> = paths.iter().map(|p| mapper.outbound(p).full()).collect();
    let sent_at = Instant::now();
    let answer = tokio::time::timeout(
        UPSTREAM_CACHE_TIMEOUT,
        ask_upstream_cache(upstream, api_key, allowlist, asked.clone()),
    )
    .await
    .unwrap_or(Err(UpstreamAnswerError::TimedOut));
    let entries = match answer {
        Ok(entries) => entries,
        Err(error) => {
            breakers().record(upstream.id, SampleKind::Error, sent_at);
            warn!(upstream = %upstream.id, %error, "The upstream cache on another Gradient server gave no answer.");
            return vec![];
        }
    };
    let found: Vec<CachedPath> = entries
        .into_iter()
        .filter(|entry| entry.cached)
        .filter(|entry| {
            let accepted = accept_matching_signed_entry(public_key, &asked, entry);
            if !accepted {
                warn!(upstream = %upstream.id, path = %entry.path, "Drop an entry of the upstream cache. The path was not requested or the signature is not from the configured public key.");
            }
            accepted
        })
        .filter_map(|mut entry| {
            if entry.url.is_none() && api_key.is_none() {
                entry.url = public_nar_url(upstream, &entry.path);
            }
            inbound_cached_path(mapper, entry).ok()
        })
        .collect();
    let kind = if found.is_empty() {
        SampleKind::Miss
    } else {
        SampleKind::Hit
    };
    breakers().record(upstream.id, kind, sent_at);
    found
}

async fn ask_upstream_cache(
    upstream: &GradientProtoUpstream,
    api_key: Option<&str>,
    allowlist: &UserUrlDestinationAllowlist,
    paths: Vec<String>,
) -> Result<Vec<CachedPath>, UpstreamAnswerError> {
    let socket =
        connect_upstream_cache(&upstream.url, &upstream.remote_cache, api_key, allowlist).await?;
    let (mut reader, writer, _writer_task) = socket.split_peer(SEND_TIMEOUT);
    let asked_query_id = uuid::Uuid::now_v7().to_string();
    let query = ClientMessage::CacheQuery {
        job_id: uuid::Uuid::now_v7().to_string(),
        query_id: asked_query_id.clone(),
        paths,
        mode: QueryMode::Pull,
        nar_sizes: Vec::new(),
        external: false,
    };
    writer
        .send_msg(&query)
        .await
        .map_err(|_| UpstreamAnswerError::Closed)?;

    loop {
        match reader.recv().await {
            None => return Err(UpstreamAnswerError::Closed),
            Some(ServerMessage::CacheStatus { query_id, cached }) if query_id == asked_query_id => {
                return Ok(cached);
            }
            Some(
                ServerMessage::CacheError { message, .. }
                | ServerMessage::Reject {
                    reason: message, ..
                }
                | ServerMessage::Error { message, .. },
            ) => return Err(UpstreamAnswerError::Refused(message)),
            Some(_) => {}
        }
    }
}

fn accept_matching_signed_entry(public_key: &str, asked: &[String], entry: &CachedPath) -> bool {
    let (Some(nar_hash), Some(nar_size)) = (&entry.nar_hash, entry.nar_size) else {
        return false;
    };
    let signed = NixPathInfo {
        store_path: entry.path.clone(),
        url: String::new(),
        compression: String::new(),
        file_hash: None,
        file_size: None,
        nar_hash: normalize_nar_hash(nar_hash),
        nar_size,
        references: entry.references.clone().unwrap_or_default(),
        signature_lines: entry.signatures.clone().unwrap_or_default(),
        deriver: None,
        ca: None,
    };
    asked.contains(&entry.path) && gradient_sources::verify_narinfo_signature(public_key, &signed)
}

fn public_nar_url(upstream: &GradientProtoUpstream, path: &str) -> Option<UrlWithSecretQuery> {
    let path = StorePath::parse_stored(path).ok()?;
    let base = upstream.url.as_str().trim_end_matches('/');
    let url = format!(
        "{base}/cache/{}/nar/{}.nar.zst",
        upstream.remote_cache,
        path.hash()
    );
    Some(url.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::IdentityMapping;
    use gradient_types::ids::CacheId;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[allow(
        clippy::disallowed_methods,
        reason = "test listener for counting accepted connections"
    )]
    async fn loopback_listener_with_accept_counter() -> (u16, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("local addr").port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });
        (port, accepted)
    }

    fn identity_mapper() -> StorePathMapper {
        StorePathMapper::for_cache(Arc::new(IdentityMapping), CacheId::nil())
    }

    async fn pull_from_loopback_upstream(
        allowlist: &UserUrlDestinationAllowlist,
        upstream_host_names_or_ip_literals: &[&str],
    ) -> usize {
        let (port, accepted) = loopback_listener_with_accept_counter().await;
        for host in upstream_host_names_or_ip_literals {
            let mut upstream = upstream(port, Some("prod:key".into()));
            upstream.url = format!("http://{host}:{port}").parse().expect("base url");
            let found =
                pull_paths(&upstream, Some("key"), allowlist, &identity_mapper(), &[]).await;
            assert!(found.is_empty());
        }
        accepted.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn empty_allow_list_opens_no_connection_to_a_loopback_upstream() {
        let accepted = pull_from_loopback_upstream(
            &UserUrlDestinationAllowlist::default(),
            &["localhost.", "127.0.0.1"],
        )
        .await;
        assert_eq!(accepted, 0);
    }

    #[tokio::test]
    async fn control_case_allow_list_with_loopback_range_connects_to_loopback_ip_literal_upstream_with_one_accepted_connection()
     {
        let allowlist =
            UserUrlDestinationAllowlist::parse(&["127.0.0.0/8".to_owned()]).expect("allowlist");
        assert_eq!(
            pull_from_loopback_upstream(&allowlist, &["127.0.0.1"]).await,
            1
        );
    }

    #[tokio::test]
    async fn control_case_allow_list_with_loopback_range_connects_to_upstream_named_localhost_resolving_to_loopback()
     {
        let allowlist =
            UserUrlDestinationAllowlist::parse(&["127.0.0.0/8".to_owned()]).expect("allowlist");
        assert_eq!(
            pull_from_loopback_upstream(&allowlist, &["localhost."]).await,
            1
        );
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "test listener that accepts and never answers"
    )]
    #[tokio::test(start_paused = true)]
    async fn check_upstream_cache_reachable_times_out_when_server_does_not_reply() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("local addr").port();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        let allowlist =
            UserUrlDestinationAllowlist::parse(&["127.0.0.0/8".to_owned()]).expect("allowlist");
        let base: ValidatedHttpBaseUrl = format!("http://127.0.0.1:{port}")
            .parse()
            .expect("base url");

        let result = check_upstream_cache_reachable(&base, "prod", None, &allowlist).await;

        assert!(
            matches!(result, Err(UpstreamConnectError::TimedOut)),
            "{result:?}"
        );
    }

    #[test]
    fn ws_url_from_https() {
        let ws_url = |base: &str, cache: &str| proto_ws_url(&base.parse().expect("base"), cache);
        assert_eq!(
            ws_url("https://remote.example", "prod"),
            "wss://remote.example/cache/prod/proto"
        );
        assert_eq!(
            ws_url("http://localhost:8080/", "dev"),
            "ws://localhost:8080/cache/dev/proto"
        );
    }

    const PATH: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-hello";
    const NAR_HASH: &str = "sha256:1b8m03r63zqhnjf7l5wnldhh7c134ap5vpj0850ymkq1iyzicy5s";

    fn signed_entry() -> (String, CachedPath) {
        let pair = ed25519_compact::KeyPair::from_seed(ed25519_compact::Seed::new([7; 32]));
        let encode = |bytes: &[u8]| {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(bytes)
        };
        let reference = "/nix/store/1123456789abcdfghijklmnpqrsvwxyz-dep".to_owned();
        let fingerprint = format!("1;{PATH};{NAR_HASH};42;{reference}");
        let signature = pair.sk.sign(fingerprint.as_bytes(), None);
        let entry = CachedPath {
            path: PATH.into(),
            cached: true,
            nar_size: Some(42),
            nar_hash: Some(NAR_HASH.into()),
            references: Some(vec![reference]),
            signatures: Some(vec![format!("prod:{}", encode(signature.as_ref()))]),
            ..Default::default()
        };
        (format!("prod:{}", encode(pair.pk.as_ref())), entry)
    }

    fn upstream(port: u16, public_key: Option<String>) -> GradientProtoUpstream {
        GradientProtoUpstream {
            id: gradient_types::ids::CacheUpstreamId::now_v7(),
            url: format!("http://127.0.0.1:{port}")
                .parse()
                .expect("base url"),
            remote_cache: "prod".into(),
            public_key,
            encrypted_credential: None,
        }
    }

    #[test]
    fn only_requested_entries_signed_by_the_configured_key_are_accepted() {
        let (public_key, entry) = signed_entry();
        let asked = [PATH.to_owned()];
        let accepts = |entry: &CachedPath| accept_matching_signed_entry(&public_key, &asked, entry);

        assert!(accepts(&entry));
        assert!(!accept_matching_signed_entry(&public_key, &[], &entry));
        for changed in [
            CachedPath {
                nar_size: Some(43),
                ..entry.clone()
            },
            CachedPath {
                references: None,
                ..entry.clone()
            },
            CachedPath {
                signatures: None,
                ..entry.clone()
            },
            CachedPath {
                nar_hash: Some(NAR_HASH.replace("1b8", "1b9")),
                ..entry
            },
        ] {
            assert!(!accepts(&changed), "{changed:?}");
        }
    }

    #[allow(clippy::disallowed_methods, reason = "test upstream cache")]
    async fn upstream_cache_with_answer(entry: CachedPath) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let stream = tokio_tungstenite::MaybeTlsStream::Plain(stream);
            let stream = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut socket = ProtoSocket::tungstenite(stream);
            socket.recv_msg().await.unwrap();
            socket
                .send_msg(&ServerMessage::InitAck {
                    capabilities: consumer_capabilities(),
                    authorized_peers: vec![],
                    failed_peers: vec![],
                    user_url_destination_allowlist: vec![],
                })
                .await
                .unwrap();
            let Some(ClientMessage::CacheQuery { query_id, .. }) = socket.recv_msg().await else {
                panic!("expected a CacheQuery");
            };
            for query_id in ["another query".to_owned(), query_id] {
                let mut entry = entry.clone();
                if query_id == "another query" {
                    entry.url = Some("https://wrong.example/x".into());
                }
                let answer = ServerMessage::CacheStatus {
                    query_id,
                    cached: vec![entry],
                };
                socket.send_msg(&answer).await.unwrap();
            }
        });
        port
    }

    #[tokio::test]
    async fn an_entry_without_url_gets_the_public_download_url_of_the_other_cache() {
        let (public_key, entry) = signed_entry();
        let port = upstream_cache_with_answer(entry).await;
        let allowlist = UserUrlDestinationAllowlist::parse(&["127.0.0.0/8".to_owned()]).unwrap();
        let found = pull_paths(
            &upstream(port, Some(public_key)),
            None,
            &allowlist,
            &identity_mapper(),
            &[StorePath::parse_stored(PATH).unwrap()],
        )
        .await;

        let url = found[0].url.as_ref().unwrap();
        assert_eq!(
            url.as_full_url_with_access_credential_query(),
            format!(
                "http://127.0.0.1:{port}/cache/prod/nar/0123456789abcdfghijklmnpqrsvwxyz.nar.zst"
            )
        );
    }

    #[tokio::test]
    async fn an_upstream_cache_without_public_key_is_not_asked() {
        let (port, accepted) = loopback_listener_with_accept_counter().await;
        let allowlist = UserUrlDestinationAllowlist::parse(&["127.0.0.0/8".to_owned()]).unwrap();
        let found = pull_paths(
            &upstream(port, None),
            None,
            &allowlist,
            &identity_mapper(),
            &[StorePath::parse_stored(PATH).unwrap()],
        )
        .await;

        assert!(found.is_empty());
        assert_eq!(accepted.load(Ordering::SeqCst), 0);
    }
}
