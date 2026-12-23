// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use connector::{Client, ConnectorError};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CHUNK_PATH: &str = "/api/v1/build-requests/source/abc/chunk";

fn client(server: &MockServer) -> Client {
    Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .expect("client")
}

async fn upload_chunk(server: &MockServer) -> Result<u64, ConnectorError> {
    client(server)
        .build_requests()
        .upload_source_chunk("abc", "p", 0, bytes::Bytes::from_static(&[1, 2, 3]))
        .await
}

#[tokio::test]
async fn a_rate_limited_source_chunk_is_sent_again() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path(CHUNK_PATH))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(CHUNK_PATH))
        .and(query_param("project", "p"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "error": false, "message": { "received": 3 }
        })))
        .mount(&server)
        .await;

    assert_eq!(upload_chunk(&server).await.unwrap(), 3);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].body, [1, 2, 3]);
}

#[tokio::test]
async fn a_server_that_asks_for_a_long_wait_ends_the_upload() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path(CHUNK_PATH))
        .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "3600"))
        .mount(&server)
        .await;

    let error = upload_chunk(&server).await.unwrap_err();
    assert!(
        matches!(error, ConnectorError::Api { status, .. } if status.as_u16() == 503),
        "{error}"
    );
}
