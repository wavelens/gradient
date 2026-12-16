// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use connector::Client;
use wiremock::matchers::{body_json, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn ok<T: serde::Serialize>(m: T) -> serde_json::Value {
    serde_json::json!({ "error": false, "message": m })
}

#[tokio::test]
async fn list_tasks_returns_paginated() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/tasks/my-project"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({
                "items": [{
                    "id": "00000000-0000-0000-0000-000000000001", "name": "proj", "display_name": "Proj", "description": "",
                    "project": "00000000-0000-0000-0000-000000000002", "repository": "r", "wildcard": "*", "active": true,
                    "created_by": "00000000-0000-0000-0000-000000000003", "created_at": "2024-01-01T00:00:00", "managed": false,
                    "can_edit": true, "can_trigger": true, "permissions": ["editTask", "triggerEvaluation"], "concurrency": "skip",
                    "force_evaluation": false, "keep_evaluations": 30, "last_evaluation": null,
                    "last_evaluation_status": null, "recent_evaluations": [], "retry_failed_builds": false, "sign_outputs": true, "multi_node_evaluation": false, "exec_enabled": false, "only_evaluate": false, "restrict_evaluation_fetches": false, "extra_allowed_uri_prefixes": [], "branches": [],
                    "wait_for_workers": false
                }],
                "total": 1, "page": 1, "per_page": 10
            }))),
        )
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let res = client.tasks().list("my-project").await.unwrap();
    assert_eq!(res.items.len(), 1);
}

#[tokio::test]
async fn badge_returns_svg_string() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/tasks/project/proj/badge"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<svg>ok</svg>"))
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let svg = client.tasks().badge("project", "proj").await.unwrap();
    assert!(svg.contains("<svg>"));
}

#[tokio::test]
async fn evaluate_pins_a_commit() {
    let server = MockServer::start().await;
    let commit = "9c1a2b3c4d5e6f708192a3b4c5d6e7f809a1b2c3";
    Mock::given(method("POST"))
        .and(path("/api/v1/tasks/proj/nightly/evaluate"))
        .and(body_json(serde_json::json!({"commit": commit})))
        .respond_with(ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({"id": "eval-9", "name": "proj/nightly", "url": "https://ci.example/project/proj/log/eval-9"}))))
        .expect(1)
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let id = client
        .tasks()
        .evaluate("proj", "nightly", Some(commit))
        .await
        .unwrap();
    assert_eq!(id.id, "eval-9");
    assert_eq!(id.name, "proj/nightly");
}

#[tokio::test]
async fn evaluate_without_a_commit_sends_no_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/tasks/proj/nightly/evaluate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({"id": "eval-9", "name": "proj/nightly", "url": "https://ci.example/project/proj/log/eval-9"}))))
        .expect(1)
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    client
        .tasks()
        .evaluate("proj", "nightly", None)
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert!(requests[0].body.is_empty(), "unexpected body");
}

#[tokio::test]
async fn entry_points_filter_by_evaluation() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/tasks/proj/nightly/entry-points"))
        .and(query_param("evaluation_id", "eval-1"))
        .and(query_param("limit", "500"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({
                "entry_points": [{
                    "id": "00000000-0000-0000-0000-000000000001", "build_id": "00000000-0000-0000-0000-000000000002", "eval": "packages.x86_64-linux.hello",
                    "derivation_path": "abc-hello.drv", "build_status": "Completed",
                    "architecture": "x86_64-linux", "build_started_at": null,
                    "build_time_ms": null, "created_at": "2024-01-01T00:00:00",
                    "deps": {
                        "aborted": 0, "building": 0, "completed": 0, "dependency_failed": 0,
                        "failed": 0, "queued": 0, "substituted": 0
                    },
                    "deps_total": 0, "has_artefacts": false, "ifd": false,
                    "outputs": {}, "prioritized": false
                }],
                "failed_attributes": [],
                "total": 1
            }))),
        )
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let page = client
        .tasks()
        .entry_points("proj", "nightly", Some("eval-1"), Some(500), None)
        .await
        .unwrap();
    assert_eq!(
        page.entry_points[0].build_status,
        connector::api::BuildStatus::Completed
    );
}

#[tokio::test]
async fn moving_task_posts_target_project_name_to_transfer() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/tasks/proj/nightly/transfer"))
        .and(body_json(serde_json::json!({"project": "other"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(ok("moved")))
        .expect(1)
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    client
        .tasks()
        .move_task_to_project("proj", "nightly", "other")
        .await
        .unwrap();
}

#[tokio::test]
async fn test_making_trigger_default_posts_to_default_endpoint_and_decodes_trigger() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/tasks/proj/nightly/triggers/00000000-0000-0000-0000-000000000007/default"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000007", "task": "00000000-0000-0000-0000-000000000008", "type": "time", "config": {"cron": "0 3 * * *"},
            "active": true, "is_default": true, "has_secret": false, "last_fired_at": null,
            "created_at": "2026-01-01T00:00:00", "updated_at": "2026-01-01T00:00:00"
        }))))
        .expect(1)
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let trigger = client
        .tasks()
        .set_default_trigger("proj", "nightly", "00000000-0000-0000-0000-000000000007")
        .await
        .unwrap();
    assert!(trigger.is_default);
}

#[tokio::test]
async fn channel_returns_current_update_and_history() {
    let server = MockServer::start().await;
    let update = serde_json::json!({
        "id": "7e000000-0000-0000-0000-0000000000aa", "evaluation": "550e8400-e29b-41d4-a716-446655440001", "commit": "abc123",
        "advanced_at": "2026-12-01T10:00:00", "has_default_nix": true,
        "tarball_url": "https://ci.example/channel/proj/nightly/updates/7e000000-0000-0000-0000-0000000000aa/nixexprs.tar.zst"
    });
    Mock::given(method("GET"))
        .and(path("/api/v1/tasks/proj/nightly/channel"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(ok(serde_json::json!({
                "url": "https://ci.example/channel/proj/nightly",
                "channel_branch": "channel",
                "current_update": update,
                "latest_evaluation": {
                    "id": "550e8400-e29b-41d4-a716-446655440001", "commit": "abc123", "status": "Completed",
                    "created_at": "2026-12-01T09:00:00", "total_builds": 3, "failed_builds": 1
                },
                "history": [update],
                "last_failure": null
            }))),
        )
        .mount(&server)
        .await;

    let client = Client::builder()
        .base_url(server.uri())
        .token("t")
        .build()
        .unwrap();
    let channel = client.tasks().channel("proj", "nightly").await.unwrap();
    assert_eq!(channel.url, "https://ci.example/channel/proj/nightly");
    assert_eq!(channel.current_update, channel.history.first().cloned());
    assert_eq!(
        channel
            .latest_evaluation
            .map(|evaluation| (evaluation.total_builds, evaluation.failed_builds)),
        Some((3, 1))
    );
    assert!(channel.last_failure.is_none());
}
