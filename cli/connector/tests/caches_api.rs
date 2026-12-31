// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use connector::Client;
use connector::api::UpstreamTestResponse;
use std::time::Duration;
use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn ok<T: serde::Serialize>(m: T) -> serde_json::Value {
    serde_json::json!({ "error": false, "message": m })
}

#[tokio::test]
async fn list_caches_decodes_paginated() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/caches"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({
                "items": [{
                    "id": "00000000-0000-0000-0000-000000000001",
                    "name": "krauterOS",
                    "display_name": "krauterOS",
                    "description": "",
                    "active": true,
                    "priority": 50,
                    "local_priority": 10,
                    "max_storage_gb": 0,
                    "public_key": "4OAlLNfJx4uizm5zOrRrN4DwT6Af+Om7U0gvzRI8YDU=",
                    "public": false,
                    "pull_through": false,
                    "created_by": "00000000-0000-0000-0000-000000000003",
                    "created_at": "2026-05-21T08:53:21.140900",
                    "managed": true
                }],
                "total": 1, "page": 1, "per_page": 50
            }))),
        )
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let res = client.caches().list().await.unwrap();
    assert_eq!(res.items.len(), 1);
    assert_eq!(res.items[0].name, "krauterOS");
}

#[tokio::test]
async fn a_busy_chunk_upload_is_retried_after_the_servers_delay() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/api/v1/caches/mycache/nars/abc/chunk"))
        .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/api/v1/caches/mycache/nars/abc/chunk"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({
                "received": 3
            }))),
        )
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let received = client
        .caches()
        .nar_upload_chunk(
            "mycache",
            "abc",
            None,
            0,
            bytes::Bytes::from_static(&[1, 2, 3]),
        )
        .await
        .expect("retried past the 503");
    assert_eq!(received, 3);
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

fn client_with_token(server_url: &str) -> Client {
    Client::builder()
        .base_url(server_url)
        .token("t")
        .build()
        .expect("a valid server URL")
}

async fn upload_chunk_with_one_second_timeout(
    server_url: String,
) -> Result<u64, connector::ConnectorError> {
    let client = Client::builder()
        .base_url(server_url)
        .token("t")
        .timeout(Duration::from_secs(1))
        .build()
        .map_err(|e| connector::ConnectorError::Io(std::io::Error::other(e)))?;
    let chunk = bytes::Bytes::from_static(&[1, 2, 3]);
    client
        .caches()
        .nar_upload_chunk("mycache", "abc", None, 0, chunk)
        .await
}

async fn answer_requests(server: &MockServer, verb: &str, answers: Vec<ResponseTemplate>) {
    let last = answers.len() - 1;
    for (number, answer) in answers.into_iter().enumerate() {
        let mock = Mock::given(method(verb)).respond_with(answer);
        let mock = if number == last {
            mock
        } else {
            mock.up_to_n_times(1)
        };
        mock.mount(server).await;
    }
}

fn chunk_received() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({ "received": 3 })))
}

#[tokio::test]
async fn a_chunk_waits_longer_than_the_timeout_for_a_busy_server_without_other_requests() {
    let server = MockServer::start().await;
    let slow = chunk_received().set_delay(Duration::from_millis(2500));
    answer_requests(&server, "PUT", vec![slow]).await;

    let received = upload_chunk_with_one_second_timeout(server.uri()).await;

    assert_eq!(received.expect("the server only needs more time"), 3);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].headers["prefer"], "wait=600");
}

#[tokio::test]
async fn a_chunk_is_sent_again_when_the_server_behind_a_proxy_restarts() {
    let server = MockServer::start().await;
    let bad_gateway = ResponseTemplate::new(502).set_body_string("<h1>502 Bad Gateway</h1>");
    answer_requests(&server, "PUT", vec![bad_gateway, chunk_received()]).await;

    let received = upload_chunk_with_one_second_timeout(server.uri()).await;

    assert_eq!(received.unwrap(), 3);
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_chunk_is_sent_again_after_the_server_was_away() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let client = client_with_token(&format!("http://{address}"));
    let caches = client.caches();
    let chunk = || bytes::Bytes::from_static(&[1, 2, 3]);
    let server = MockServer::builder().listener(listener).start().await;
    answer_requests(&server, "PUT", vec![chunk_received()]).await;
    let first = caches.nar_upload_chunk("mycache", "abc", None, 0, chunk());
    assert_eq!(first.await.unwrap(), 3);
    drop(server);

    let restart = async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let listener = std::net::TcpListener::bind(address).unwrap();
        let server = MockServer::builder().listener(listener).start().await;
        answer_requests(&server, "PUT", vec![chunk_received()]).await;
        server
    };
    let second = caches.nar_upload_chunk("mycache", "abc", None, 3, chunk());
    let (received, _server) = tokio::join!(second, restart);

    assert_eq!(received.unwrap(), 3);
}

#[tokio::test]
async fn a_server_that_was_never_reached_ends_the_upload_at_once() {
    let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let refused = format!("http://{}", unused.local_addr().unwrap());
    drop(unused);
    let without_tls = MockServer::start().await;
    let wrong_protocol = without_tls.uri().replace("http://", "https://");

    for (url, reason) in [(refused, "refused"), (wrong_protocol, "InvalidContentType")] {
        let started = std::time::Instant::now();
        let error = upload_chunk_with_one_second_timeout(url).await.unwrap_err();
        assert!(started.elapsed() < Duration::from_millis(900));
        assert!(error.to_string().contains(reason), "{error}");
    }
}

fn narinfo_part() -> connector::api::NarinfoPart {
    connector::api::NarinfoPart {
        store_path: format!("/nix/store/{}-x", "a".repeat(32)),
        file_hash: "sha256:a".into(),
        file_size: 3,
        nar_size: 3,
        nar_hash: "sha256:b".into(),
        references: vec![],
        deriver: None,
        ca: None,
    }
}

const UPLOADED_NAR_HASH: &str = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
const UPLOADED_NAR_HASH_ON_SERVER: &str =
    "sha256:0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73";
const OTHER_NAR_HASH: &str = "sha256:1b8m03r63zqhnjf7l5wnldhh7c134ap5vpj0850ymkq1iyzicy5s";

fn server_error(status: u16) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(serde_json::json!({
        "error": true, "code": "input_validation", "message": "refused"
    }))
}

fn nar_with_hash(nar_hash: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({ "nar_hash": nar_hash })))
}

async fn finalize_with_lost_first_answer(
    next_finalize_statuses: &[u16],
    cached_nar: ResponseTemplate,
) -> (Result<(), String>, Vec<String>) {
    let server = MockServer::start().await;
    let mut answers = vec![ResponseTemplate::new(502)];
    answers.extend(next_finalize_statuses.iter().map(|status| match status {
        201 => ResponseTemplate::new(201).set_body_json(ok(serde_json::json!({}))),
        status => server_error(*status),
    }));
    answer_requests(&server, "POST", answers).await;
    answer_requests(&server, "GET", vec![cached_nar]).await;

    let narinfo = connector::api::NarinfoPart {
        nar_hash: UPLOADED_NAR_HASH.into(),
        ..narinfo_part()
    };
    let finalized = client_with_token(&server.uri())
        .caches()
        .nar_upload_finalize("mycache", "abc", None, &narinfo)
        .await;
    let requests = server
        .received_requests()
        .await
        .expect("the server records requests");
    let last_segments = requests.iter().map(|request| {
        let path = request.url.path();
        path.rsplit('/').next().unwrap_or_default().to_owned()
    });
    (
        finalized.map_err(|error| error.to_string()),
        last_segments.collect(),
    )
}

#[tokio::test]
async fn a_finalize_without_an_answer_is_sent_again() {
    let (finalized, requests) =
        finalize_with_lost_first_answer(&[201], nar_with_hash(OTHER_NAR_HASH)).await;

    assert_eq!(finalized, Ok(()));
    assert_eq!(requests, ["finalize", "finalize"]);
}

#[tokio::test]
async fn a_refusal_after_a_lost_finalize_answer_ends_the_upload_at_once() {
    let refusals = [401, 403, 409].map(|status| async move {
        let same_path = nar_with_hash(UPLOADED_NAR_HASH_ON_SERVER);
        finalize_with_lost_first_answer(&[status], same_path).await
    });
    for (finalized, requests) in futures::future::join_all(refusals).await {
        let error = finalized.expect_err("the server refused the upload");
        assert!(error.contains("refused"), "{error}");
        assert_eq!(requests, ["finalize", "finalize"]);
    }
}

#[tokio::test]
async fn an_upload_without_staged_chunks_is_complete_only_when_the_cache_has_the_same_nar_hash() {
    let (same, other, missing) = tokio::join!(
        finalize_with_lost_first_answer(&[400], nar_with_hash(UPLOADED_NAR_HASH_ON_SERVER)),
        finalize_with_lost_first_answer(&[400, 409], nar_with_hash(OTHER_NAR_HASH)),
        finalize_with_lost_first_answer(&[400, 201], server_error(404)),
    );

    assert_eq!(same.0, Ok(()));
    assert_eq!(same.1, ["finalize", "finalize", "abc"]);
    let error = other.0.expect_err("the cache has other content");
    assert!(error.contains("409"), "{error}");
    assert_eq!(other.1, ["finalize", "finalize", "abc", "finalize"]);
    assert_eq!(missing.0, Ok(()));
    assert_eq!(missing.1, ["finalize", "finalize", "abc", "finalize"]);
}

#[tokio::test]
async fn an_upload_ends_at_once_when_the_server_refuses_to_show_the_cached_nar() {
    for status in [401, 403] {
        let (finalized, requests) =
            finalize_with_lost_first_answer(&[400], server_error(status)).await;

        let error = finalized.expect_err("nothing confirms the content");
        assert!(error.contains("refused"), "{error}");
        assert_eq!(requests, ["finalize", "finalize", "abc"]);
    }
}

#[tokio::test]
async fn a_source_finalize_without_an_answer_is_never_sent_again() {
    let server = MockServer::start().await;
    answer_requests(&server, "POST", vec![ResponseTemplate::new(502)]).await;
    let body = connector::api::SourceFinalize::default();

    let finalized = client_with_token(&server.uri())
        .build_requests()
        .finalize_source("id", "project", body)
        .await;

    assert!(finalized.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_connection_stays_open_while_the_server_reads_nothing() {
    use std::os::fd::BorrowedFd;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let client = client_with_token(&format!("http://{address}"));
    let caches = client.caches();
    let mut upload =
        std::pin::pin!(caches.nar_upload_chunk("mycache", "abc", None, 0, "abc".into()));

    let _accepted = tokio::select! {
        _ = &mut upload => panic!("the server sends no answer"),
        accepted = listener.accept() => accepted.unwrap(),
    };

    let end_of_unread_connections: Vec<_> = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|file| file.unwrap().file_name().to_str()?.parse().ok())
        .filter_map(|file| {
            let file = unsafe { BorrowedFd::borrow_raw(file) };
            let socket = socket2::SockRef::from(&file);
            let peer = socket.peer_addr().ok()?.as_socket()?;
            (peer == address).then(|| socket.tcp_user_timeout().unwrap())
        })
        .collect();
    assert_eq!(end_of_unread_connections, [None]);
}

#[tokio::test]
async fn a_request_over_the_connection_limit_of_a_proxy_is_sent_again() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({ "received": 3 }))),
        )
        .mount(&server)
        .await;

    let received = upload_chunk_with_one_second_timeout(server.uri()).await;

    assert_eq!(received.unwrap(), 3);
}

#[tokio::test]
async fn a_rate_limited_finalize_is_retried_after_the_servers_delay() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/caches/mycache/nars/abc/finalize"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/caches/mycache/nars/abc/finalize"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({}))))
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let info = connector::api::NarinfoPart {
        store_path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x".into(),
        file_hash: "sha256:a".into(),
        file_size: 3,
        nar_size: 3,
        nar_hash: "sha256:b".into(),
        references: vec![],
        deriver: None,
        ca: None,
    };
    client
        .caches()
        .nar_upload_finalize("mycache", "abc", None, &info)
        .await
        .expect("retried past the 429");
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn list_cache_members_decodes_member_list() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/caches/mycache/members"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!([
                {"id": "u1", "name": "alice", "user_display_name": "Alice"}
            ]))),
        )
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let members = client.caches().list_members("mycache").await.unwrap();
    assert_eq!(members[0].name, "alice");
    assert_eq!(members[0].user_display_name.as_deref(), Some("Alice"));
}

#[tokio::test]
async fn invite_cache_member_posts_user_and_role_as_json() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/caches/mycache/members"))
        .and(body_json(
            serde_json::json!({"user": "bob", "role": "View", "add_as_member_immediately": false}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(ok("invited")))
        .expect(1)
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    client
        .caches()
        .invite_cache_member(
            "mycache",
            connector::api::AddMemberRequest {
                user: "bob".into(),
                role: "View".into(),
                add_as_member_immediately: false,
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_enable_uses_post_and_disable_uses_delete_on_cache_active() {
    let server = MockServer::start().await;
    for verb in ["POST", "DELETE"] {
        Mock::given(method(verb))
            .and(path("/api/v1/caches/mycache/active"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ok("done")))
            .expect(1)
            .mount(&server)
            .await;
    }

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    client.caches().activate_cache("mycache").await.unwrap();
    client.caches().deactivate_cache("mycache").await.unwrap();
}

#[tokio::test]
async fn creating_custom_role_returns_role() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/caches/mycache/roles"))
        .and(body_json(
            serde_json::json!({"name": "pusher", "permissions": ["writeCache"]}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({
                "id": "00000000-0000-0000-0000-000000000001",
                "name": "pusher",
                "builtin": false,
                "managed": false,
                "permissions": ["writeCache"],
                "cache": null
            }))),
        )
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let role = client
        .caches()
        .create_custom_role(
            "mycache",
            connector::api::CreateRoleRequest {
                name: connector::api::IndexName::try_from("pusher".to_owned()).expect("valid name"),
                permissions: vec!["writeCache".into()],
            },
        )
        .await
        .unwrap();
    assert_eq!(role.permissions, ["writeCache"]);
}

#[tokio::test]
async fn test_change_team_grant_patches_cache_team_with_role() {
    let server = MockServer::start().await;
    Mock::given(method("PATCH"))
        .and(path("/api/v1/caches/mycache/teams/ops"))
        .and(body_json(serde_json::json!({"role": "Write"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(ok("updated")))
        .expect(1)
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    client
        .caches()
        .update_cache_team_grant_role(
            "mycache",
            "ops",
            connector::api::PatchCacheGrantRequest {
                role: "Write".into(),
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn approve_and_deny_subscription_requests_use_post_and_delete_on_project_path() {
    let server = MockServer::start().await;
    for verb in ["POST", "DELETE"] {
        Mock::given(method(verb))
            .and(path("/api/v1/caches/mycache/subscription-requests/proj"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ok("done")))
            .expect(1)
            .mount(&server)
            .await;
    }

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    client
        .caches()
        .approve_subscription_request("mycache", "proj")
        .await
        .unwrap();
    client
        .caches()
        .deny_subscription_request("mycache", "proj")
        .await
        .unwrap();
}

#[tokio::test]
async fn test_connector_upstream_cache_decodes_both_protocol_probes() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/api/v1/caches/mycache/upstream-caches/00000000-0000-0000-0000-000000000002/test",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({
                "kind": "http",
                "ok": false,
                "message": "HTTP/2 failed",
                "http1": {"ok": true, "status": 200, "latency_ms": 12, "error": null},
                "http2": {"ok": false, "status": null, "latency_ms": 30, "error": "reset"}
            }))),
        )
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let result = client
        .caches()
        .test_upstream_cache("mycache", "00000000-0000-0000-0000-000000000002")
        .await
        .unwrap();
    let UpstreamTestResponse::Http { http1, http2, .. } = result else {
        panic!("expected an HTTP test result, got {result:?}");
    };
    assert!(http1.ok);
    assert_eq!(http2.error.as_deref(), Some("reset"));
}

#[tokio::test]
async fn test_connector_upstream_cache_decodes_gradient_proto_handshake() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/api/v1/caches/mycache/upstream-caches/00000000-0000-0000-0000-000000000003/test",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({
                "kind": "gradient_proto",
                "ok": false,
                "message": "Unreachable over the Gradient protocol.",
                "websocket_handshake": {"ok": false, "status": null, "latency_ms": 9, "error": "Server refused the connection: unknown cache"}
            }))),
        )
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let result = client
        .caches()
        .test_upstream_cache("mycache", "00000000-0000-0000-0000-000000000003")
        .await
        .unwrap();
    assert!(!result.ok());
    let UpstreamTestResponse::GradientProto {
        websocket_handshake,
        ..
    } = result
    else {
        panic!("expected a gradient-proto test result, got {result:?}");
    };
    assert_eq!(
        websocket_handshake.error.as_deref(),
        Some("Server refused the connection: unknown cache")
    );
}

#[tokio::test]
async fn create_cache_webhook_returns_secret() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/caches/mycache/webhooks"))
        .and(body_json(serde_json::json!({
            "name": "hook",
            "url": "https://example.com/hook",
            "events": ["cache.*"],
            "active": true
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({
                "secret": "whsec",
                "webhook": {
                    "id": "1d26900e-b063-4624-9111-d3659538d1cb",
                    "scope": "cache",
                    "name": "hook",
                    "url": "https://example.com/hook",
                    "events": ["cache.*"],
                    "active": true,
                    "created_by": "00000000-0000-0000-0000-000000000003",
                    "created_at": "2026-11-09T00:00:00",
                    "updated_at": "2026-11-09T00:00:00"
                }
            }))),
        )
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let created = client
        .webhooks()
        .create(
            &connector::webhooks::WebhookResource::Cache("mycache".into()),
            connector::api::CreateWebhookRequest {
                name: "hook".into(),
                url: "https://example.com/hook".into(),
                events: vec!["cache.*".into()],
                active: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(created.secret, "whsec");
    assert_eq!(created.webhook.name, "hook");
}

#[tokio::test]
async fn missing_nars_are_asked_for_in_requests_of_at_most_1000_hashes() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/caches/my-cache/nars/missing"))
        .respond_with(|request: &wiremock::Request| {
            let body: serde_json::Value = request.body_json().expect("a JSON body");
            let hashes = body["hashes"].as_array().expect("hashes");
            assert!(hashes.len() <= 1000);
            ResponseTemplate::new(200)
                .set_body_json(ok(serde_json::json!({ "missing": [hashes[0]] })))
        })
        .expect(3)
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let hashes: Vec<String> = (0..2001).map(|n| n.to_string()).collect();
    let missing = client
        .caches()
        .find_missing_nars("my-cache", &hashes)
        .await
        .unwrap();
    assert_eq!(missing.missing, ["0", "1000", "2000"]);
    assert!(!missing.accepts_parallel_chunks);
}

#[tokio::test]
async fn rotate_cache_signing_key_posts_and_returns_the_new_public_key() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/caches/my-cache/key/rotate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ok("host-my-cache:bmV3LWtleQ==")))
        .expect(1)
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let key = client
        .caches()
        .rotate_cache_signing_key("my-cache")
        .await
        .unwrap();
    assert_eq!(key, "host-my-cache:bmV3LWtleQ==");
}
