// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use connector::Client;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn ok<T: serde::Serialize>(m: T) -> serde_json::Value {
    serde_json::json!({ "error": false, "message": m })
}

#[tokio::test]
async fn list_workers_returns_vec() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/projects/my-project/workers"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ok(serde_json::json!([]))))
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let workers = client.workers().list("my-project").await.unwrap();
    assert!(workers.is_empty());
}

#[tokio::test]
async fn list_workers_decodes_entries_of_an_older_server() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/projects/my-project/workers"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!([{
                "worker_id": "w1", "display_name": "builder",
                "registered_at": "2026-11-01T00:00:00", "active": true,
                "gradient_ci": false, "enable_network": true, "enable_secrets": true,
                "enable_exec": false, "enable_eval": true, "enable_build": true,
                "connected": false
            }]))),
        )
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let workers = client.workers().list("my-project").await.unwrap();
    assert!(!workers[0].can_manage_workers);
    assert_eq!(workers[0].max_added_workers, 0);
    assert!(!workers[0].requested_by_admin);
}

#[tokio::test]
async fn create_worker_returns_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/projects/my-project/workers"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({
                "id": "00000000-0000-0000-0000-000000000002", "name": "My Worker",
                "url": "https://gradient.example/projects/my-project/workers",
                "peer_id": "00000000-0000-0000-0000-000000000001", "token": "tok123",
                "nixos_configuration": "services.gradient.worker = { };"
            }))),
        )
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let res = client
        .workers()
        .create(
            "my-project",
            connector::api::RegisterWorkerRequest {
                display_name: "My Worker".into(),
                url: None,
                enable_build: true,
                enable_eval: true,
                enable_exec: false,
                enable_network: true,
                enable_secrets: true,
                can_manage_workers: false,
                max_added_workers: 50,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        res.peer_id.to_string(),
        "00000000-0000-0000-0000-000000000001"
    );
}

#[tokio::test]
async fn worker_metrics_decode() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/projects/my-project/workers/w1/metrics"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({
                "worker_id": "w1",
                "display_name": "Worker 1",
                "jobs_dispatched": 7,
                "samples": [{
                    "at": "2026-11-09T00:00:00",
                    "assigned_jobs": 1,
                    "max_concurrent_builds": 4,
                    "state": 0,
                    "cpu_usage_pct": 12.5
                }],
                "connections": [{"connected_at": "2026-11-09T00:00:00"}]
            }))),
        )
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let metrics = client
        .workers()
        .get_worker_metrics("my-project", "w1")
        .await
        .unwrap();
    assert_eq!(metrics.jobs_dispatched, 7);
    assert_eq!(metrics.samples[0].max_concurrent_builds, 4);
    assert!(metrics.connections[0].disconnected_at.is_none());
}

#[tokio::test]
async fn test_worker_check_posts_to_test_and_decodes_result() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/projects/my-project/workers/w1/test"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({
                "ok": false,
                "connected": true,
                "authorized_for_project": false,
                "message": "not authorized"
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
        .workers()
        .test_worker_connection_and_authorization("my-project", "w1")
        .await
        .unwrap();
    assert!(result.connected);
    assert!(!result.authorized_for_project);
}
