/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

use assert_cmd::Command;
use std::fs;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const STORE_PATH: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x";
const STORE_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CHUNK_SIZE: usize = 8 * 1024 * 1024;

#[tokio::test]
async fn upload_nar_file_with_narinfo_succeeds() {
    let server = MockServer::start().await;
    mount_one_request_upload_mock(&server, 1).await;

    run_cache_upload_with_optional_narinfo_compression(&server, None).success();
    server.verify().await;
}

fn run_cache_upload_with_optional_narinfo_compression(
    server: &MockServer,
    compression: Option<&str>,
) -> assert_cmd::assert::Assert {
    run_cache_upload_with_nar_and_narinfo_metadata(&server.uri(), b"abc", compression, None)
}

fn run_cache_upload_with_nar_and_narinfo_metadata(
    server_url: &str,
    nar_bytes: &[u8],
    compression: Option<&str>,
    ca: Option<&str>,
) -> assert_cmd::assert::Assert {
    let home = TempDir::new().unwrap();
    let cfg_dir = home.path().join("gradient");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(
        cfg_dir.join("config.toml"),
        format!("Server = '{server_url}'\nAuthToken = 'test-token'\n"),
    )
    .unwrap();

    let work = TempDir::new().unwrap();
    let nar = work.path().join("x.nar");
    let narinfo = work.path().join("x.narinfo");
    fs::write(&nar, nar_bytes).unwrap();
    let compression_line = compression
        .map(|value| format!("Compression: {value}\n"))
        .unwrap_or_default();
    let ca_line = ca.map(|value| format!("CA: {value}\n")).unwrap_or_default();
    fs::write(
        &narinfo,
        format!("StorePath: {STORE_PATH}\n{compression_line}{ca_line}FileHash: sha256:a\nFileSize: 3\nNarHash: sha256:b\nNarSize: 3\nReferences: \n"),
    )
    .unwrap();

    Command::cargo_bin("gradient")
        .unwrap()
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .args([
            "cache",
            "upload",
            "--nar-file",
            nar.to_str().unwrap(),
            "--narinfo",
            narinfo.to_str().unwrap(),
            "mycache",
        ])
        .assert()
}

async fn mount_one_request_upload_mock(server: &MockServer, expected_requests: u64) {
    Mock::given(method("POST"))
        .and(path("/api/v1/caches/mycache/nars"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "error": false, "message": {"store_path": STORE_PATH, "created": true}
        })))
        .expect(expected_requests)
        .mount(server)
        .await;
}

async fn upload_nar_larger_than_two_chunks(accepts_parallel_chunks: bool) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/caches/mycache/nars/missing"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "error": false,
            "message": {
                "missing": [STORE_HASH],
                "accepts_parallel_chunks": accepts_parallel_chunks,
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!(
            "/api/v1/caches/mycache/nars/{STORE_HASH}/chunk"
        )))
        .respond_with(|request: &wiremock::Request| {
            let received = query_value(request, "offset")
                .unwrap()
                .parse::<usize>()
                .unwrap()
                + request.body.len();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "error": false, "message": {"received": received}
            }))
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/api/v1/caches/mycache/nars/{STORE_HASH}/verify"
        )))
        .respond_with(ResponseTemplate::new(204))
        .expect(u64::from(accepts_parallel_chunks))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/api/v1/caches/mycache/nars/{STORE_HASH}/finalize"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "error": false, "message": {"store_path": STORE_PATH, "created": true}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let nar = vec![7; 2 * CHUNK_SIZE + 1];
    run_cache_upload_with_nar_and_narinfo_metadata(&server.uri(), &nar, None, None).success();
    server.verify().await;
    server
}

fn query_value(request: &wiremock::Request, name: &str) -> Option<String> {
    request
        .url
        .query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

#[tokio::test]
async fn parallel_chunks_cover_the_nar_and_share_the_upload_id_of_the_finalize_request() {
    let server = upload_nar_larger_than_two_chunks(true).await;

    let requests = server.received_requests().await.unwrap();
    let mut chunks: Vec<(usize, usize)> = requests
        .iter()
        .filter(|request| request.method.as_str() == "PUT")
        .map(|request| {
            let offset = query_value(request, "offset").unwrap();
            (offset.parse().unwrap(), request.body.len())
        })
        .collect();
    chunks.sort_unstable();
    assert_eq!(
        chunks,
        [
            (0, CHUNK_SIZE),
            (CHUNK_SIZE, CHUNK_SIZE),
            (2 * CHUNK_SIZE, 1)
        ]
    );
    let upload_ids: std::collections::HashSet<Option<String>> = requests
        .iter()
        .filter(|request| !request.url.path().ends_with("/missing"))
        .map(|request| query_value(request, "client_upload_id"))
        .collect();
    assert_eq!(upload_ids.len(), 1);
    assert!(!upload_ids.contains(&None));
}

#[tokio::test]
async fn a_server_without_parallel_chunks_gets_them_in_order_without_an_upload_id() {
    let server = upload_nar_larger_than_two_chunks(false).await;

    let requests = server.received_requests().await.unwrap();
    let offsets: Vec<String> = requests
        .iter()
        .filter_map(|request| query_value(request, "offset"))
        .collect();
    assert_eq!(
        offsets,
        [0, CHUNK_SIZE, 2 * CHUNK_SIZE].map(|offset| offset.to_string())
    );
    assert!(
        requests
            .iter()
            .all(|request| query_value(request, "client_upload_id").is_none())
    );
}

#[tokio::test]
async fn an_unreachable_server_ends_the_upload_at_once() {
    let server = MockServer::builder().start().await;
    let url = server.uri();
    drop(server);
    let started = std::time::Instant::now();

    run_cache_upload_with_nar_and_narinfo_metadata(&url, b"abc", None, None)
        .failure()
        .stderr(predicates::str::contains("Connection refused"));

    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[tokio::test]
async fn upload_nar_file_preserves_content_address() {
    let server = MockServer::start().await;
    mount_one_request_upload_mock(&server, 1).await;
    let ca = "fixed:r:sha256:1v325hxans78yb91f0iihz667gscdvszlgjkbddkrlncsa2m7m7d";

    run_cache_upload_with_nar_and_narinfo_metadata(&server.uri(), b"abc", Some("zstd"), Some(ca))
        .success();

    let requests = server.received_requests().await.unwrap();
    let form = String::from_utf8_lossy(&requests[0].body);
    assert!(form.contains(&format!("\"ca\":\"{ca}\"")), "{form}");
    server.verify().await;
}

#[tokio::test]
async fn upload_nar_file_with_compression_none_narinfo_is_refused_without_server_request() {
    let server = MockServer::start().await;
    mount_one_request_upload_mock(&server, 0).await;

    run_cache_upload_with_optional_narinfo_compression(&server, Some("none"))
        .failure()
        .stderr(predicates::str::contains(
            "The narinfo has `Compression: none`. The cache upload command accepts only NAR files compressed with zstd.",
        ));
    server.verify().await;
}

#[tokio::test]
async fn upload_nar_file_with_xz_compression_narinfo_is_refused_without_server_request() {
    let server = MockServer::start().await;
    mount_one_request_upload_mock(&server, 0).await;

    run_cache_upload_with_optional_narinfo_compression(&server, Some("xz"))
        .failure()
        .stderr(predicates::str::contains(
            "The narinfo has `Compression: xz`. The cache upload command accepts only NAR files compressed with zstd.",
        ));
    server.verify().await;
}

#[tokio::test]
async fn upload_nar_file_with_zstd_compression_succeeds() {
    let server = MockServer::start().await;
    mount_one_request_upload_mock(&server, 1).await;

    run_cache_upload_with_optional_narinfo_compression(&server, Some("zstd")).success();
    server.verify().await;
}

#[tokio::test]
async fn upload_nar_file_without_narinfo_errors() {
    let home = TempDir::new().unwrap();
    let cfg_dir = home.path().join("gradient");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(
        cfg_dir.join("config.toml"),
        "Server = 'http://localhost:1'\nAuthToken = 't'\n",
    )
    .unwrap();

    let work = TempDir::new().unwrap();
    let nar = work.path().join("x.nar");
    fs::write(&nar, b"abc").unwrap();

    Command::cargo_bin("gradient")
        .unwrap()
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .args([
            "cache",
            "upload",
            "--nar-file",
            nar.to_str().unwrap(),
            "mycache",
        ])
        .assert()
        .failure();
}
