/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

use git2::{IndexAddOption, Repository};
use serde_json::{Value, json};
use std::fs;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const EVALUATION: &str = "00000000-0000-0000-0000-000000000001";
const JOB: &str = "00000000-0000-0000-0000-000000000002";

fn reply(message: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"error": false, "message": message}))
}

async fn server_with_running_job_and_unreadable_log() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path_regex("^/api/v1/build-requests/source/[^/]+/chunk$"))
        .respond_with(|request: &Request| reply(json!({"received": request.body.len()})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path_regex("^/api/v1/build-requests/source/[^/]+/finalize$"))
        .respond_with(reply(json!({
            "evaluation": EVALUATION, "task": EVALUATION, "commit": EVALUATION, "cache": null
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/api/v1/evals/{EVALUATION}/exec")))
        .respond_with(reply(json!([{
            "id": JOB, "entry_point": "apps.x.train", "status": "running", "nodes": 1,
            "labels": [], "devices": [], "keep_vm_running": false
        }])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/api/v1/exec/{JOB}/log")))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/api/v1/exec/{JOB}/abort")))
        .respond_with(reply(json!("aborted")))
        .expect(1)
        .mount(&server)
        .await;
    server
}

fn home_with_flake(server: &MockServer) -> TempDir {
    let home = TempDir::new().unwrap();
    fs::write(home.path().join("flake.nix"), "{ outputs = _: { }; }").unwrap();
    let repo = Repository::init(home.path()).unwrap();
    let mut index = repo.index().unwrap();
    index.add_all(["*"], IndexAddOption::DEFAULT, None).unwrap();
    index.write().unwrap();
    let config = home.path().join("gradient");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        format!(
            "Server = '{}'\nAuthToken = 'token'\nSelectedProject = 'web'\n",
            server.uri()
        ),
    )
    .unwrap();
    home
}

async fn wait_for_request(server: &MockServer, request_path: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|request| request.url.path() == request_path)
    {
        assert!(Instant::now() < deadline, "no request to {request_path}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_aborts_the_job_while_its_log_is_unreadable() {
    let server = server_with_running_job_and_unreadable_log().await;
    let home = home_with_flake(&server);
    let mut run = Command::new(assert_cmd::cargo::cargo_bin("gradient"))
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env_remove("GRADIENT_SERVER")
        .env_remove("GRADIENT_TOKEN")
        .args(["run", ".#train"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for_request(&server, &format!("/api/v1/exec/{JOB}/log")).await;

    let kill = Command::new("sh")
        .args(["-c", &format!("kill -INT {}", run.id())])
        .status()
        .unwrap();
    assert!(kill.success());

    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = run.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            run.kill().unwrap();
            panic!("Ctrl-C did not end the command");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(status.code(), Some(130));
}
