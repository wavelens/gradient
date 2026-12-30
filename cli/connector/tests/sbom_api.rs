// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use connector::api::{PublishSbomRequest, PublishedSbom};
use connector::{Client, ConnectorError};
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const RELEASE: &str = "fa5761e1-c425-4017-ac74-d2d61f3863fd";

async fn publish(url: String, timeout: Duration) -> Result<PublishedSbom, ConnectorError> {
    let client = Client::builder()
        .base_url(url)
        .token("t")
        .timeout(timeout)
        .build()
        .expect("a client");
    let request = PublishSbomRequest {
        reason: None,
        commit: None,
        evaluation: None,
        change_key: None,
    };
    client.sbom().publish_release(RELEASE, &request).await
}

#[tokio::test]
async fn publish_may_take_longer_than_the_request_timeout() {
    let server = MockServer::start().await;
    let published = json!({
        "document_version": 1, "published_at": "2026-12-20T10:00:00", "published_by": null,
        "complete": true, "open_questions": 0, "unknown_dependency_package_count": 0, "reason": null, "cyclonedx_signature": null,
        "spdx_signature": null, "public_key": null, "attachment_status": null,
        "attachment_message": null, "attachment_url": null, "changes": null,
    });
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"error": false, "message": published}))
                .set_delay(Duration::from_millis(600)),
        )
        .mount(&server)
        .await;

    let published = publish(server.uri(), Duration::from_millis(200)).await;
    assert_eq!(published.unwrap().document_version, 1);
}

#[tokio::test]
async fn only_an_answer_from_a_proxy_means_that_the_server_may_still_work() {
    for (body, may_still_run) in [
        ("<html>Gateway Time-out</html>", true),
        (
            r#"{"error": true, "code": "internal_error", "message": "x"}"#,
            false,
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(504).set_body_string(body))
            .mount(&server)
            .await;
        let error = publish(server.uri(), Duration::from_secs(5)).await;
        assert_eq!(error.unwrap_err().may_still_run_on_server(), may_still_run);
    }
}

#[tokio::test]
async fn a_server_without_tls_is_a_tls_failure_and_the_message_names_the_reason() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        client
            .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
            .unwrap();
        let _ = client.read(&mut [0; 4096]);
    });

    let error = publish(url, Duration::from_secs(5)).await.unwrap_err();
    assert!(error.is_tls_failure());
    assert!(!error.is_host_not_found() && !error.may_still_run_on_server());
    assert!(error.to_string().contains("InvalidContentType"), "{error}");
}
