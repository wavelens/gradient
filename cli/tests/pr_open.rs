/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use assert_cmd::Command;
use git2::{IndexAddOption, Repository, Signature};
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn gradient(home: &Path, args: &[&str]) -> Command {
    let mut command = gradient_pr(home);
    command
        .args(["open", "--title", "update s3cret-value"])
        .args(args);
    command
}

fn gradient_pr(home: &Path) -> Command {
    let mut command = Command::cargo_bin("gradient").expect("the gradient binary");
    command
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env_remove("GRADIENT_JOB")
        .env_remove("GRADIENT_COMMIT")
        .env_remove("GRADIENT_AGENT_HTTP_SOCKET")
        .arg("pr");
    command
}

fn home_with_changed_repository(server: &MockServer, token: &str) -> (TempDir, String) {
    let home = TempDir::new().expect("a temporary home directory");
    let config = home.path().join("gradient");
    std::fs::create_dir_all(&config).expect("the config directory");
    std::fs::write(
        config.join("config.toml"),
        format!(
            "Server = '{}'\nAuthToken = '{token}'\nSelectedProject = 'web'\nSelectedTask = 'web/site'\n",
            server.uri()
        ),
    )
    .expect("the config file");
    std::fs::write(home.path().join(".gitignore"), "/gradient\n").expect("the ignore file");

    let repo = Repository::init(home.path()).expect("a repository");
    let mut index = repo.index().expect("the index");
    index
        .add_all(["*"], IndexAddOption::DEFAULT, None)
        .expect("the files in the index");
    let tree = repo
        .find_tree(index.write_tree().expect("the tree id"))
        .expect("the tree");
    let author = Signature::now("t", "t@example.com").expect("an author");
    let commit = repo
        .commit(Some("HEAD"), &author, &author, "init", &tree, &[])
        .expect("the first commit");
    std::fs::write(home.path().join("notes.txt"), "s3cret-value\n").expect("an untracked file");
    std::fs::write(home.path().join("body.md"), "log: s3cret-value").expect("the body file");
    (home, commit.to_string())
}

async fn server_that_opens_pull_requests(expected_requests: u64) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/tasks/web/site/pull-requests"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "error": false,
                "message": {"number": 7, "url": "https://git.example.com/pulls/7", "branch": "b", "commit": "c"}
            })),
        )
        .expect(expected_requests)
        .mount(&server)
        .await;
    server
}

async fn sent_body(server: &MockServer) -> serde_json::Value {
    server
        .received_requests()
        .await
        .expect("recorded requests")
        .last()
        .expect("a pull request call")
        .body_json()
        .expect("a JSON body")
}

fn mask_secrets_on(socket: UnixListener) {
    std::thread::spawn(move || {
        for connection in socket.incoming() {
            let mut connection = connection.expect("a connection");
            let mut received = Vec::new();
            let mut chunk = [0; 4096];
            let body = loop {
                let count = connection.read(&mut chunk).expect("request bytes");
                received.extend_from_slice(&chunk[..count]);
                let text = String::from_utf8_lossy(&received).into_owned();
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                let length: usize = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .map(str::to_owned)
                    })
                    .expect("a content length")
                    .parse()
                    .expect("a number");
                if body.len() >= length {
                    break body.replace("s3cret-value", "***");
                }
            };
            write!(
                connection,
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .expect("an answer");
        }
    });
}

#[test]
fn pr_open_without_a_selected_task_fails_with_a_hint() {
    let home = TempDir::new().unwrap();

    gradient(home.path(), &[])
        .assert()
        .failure()
        .stderr(predicates::str::contains("gradient task select"));
}

#[tokio::test]
async fn pr_open_lists_the_files_and_uploads_nothing_without_a_confirmation() {
    let server = server_that_opens_pull_requests(0).await;
    let (home, commit) = home_with_changed_repository(&server, "GRAD-user");

    gradient(home.path(), &[])
        .env("GRADIENT_COMMIT", commit)
        .assert()
        .failure()
        .stderr(predicates::str::contains("notes.txt (13 B)"))
        .stderr(predicates::str::contains("--yes"));
}

#[tokio::test]
async fn pr_open_with_yes_uploads_the_changes() {
    let server = server_that_opens_pull_requests(1).await;
    let (home, commit) = home_with_changed_repository(&server, "GRAD-user");

    gradient(home.path(), &["--yes", "notes.txt"])
        .env("GRADIENT_COMMIT", &commit)
        .assert()
        .success();

    let body = sent_body(&server).await;
    assert_eq!(body["commit"], commit.as_str());
    assert_eq!(body["title"], "update s3cret-value");
}

#[tokio::test]
async fn a_job_token_alone_masks_title_body_branch_and_patch_through_the_socket_of_the_job() {
    let server = server_that_opens_pull_requests(1).await;
    let (home, commit) = home_with_changed_repository(&server, "GRJ_job");
    let sockets = TempDir::new().unwrap();
    let socket = sockets.path().join("agent.sock");
    mask_secrets_on(UnixListener::bind(&socket).unwrap());

    let texts = ["--body", "body.md", "--branch", "fix/s3cret-value"];
    gradient(home.path(), &[&texts[..], &["notes.txt"]].concat())
        .env("GRADIENT_COMMIT", commit)
        .env("GRADIENT_AGENT_HTTP_SOCKET", &socket)
        .assert()
        .success();

    let body = sent_body(&server).await;
    assert_eq!(body["title"], "update ***");
    assert_eq!(body["body"], "log: ***");
    assert_eq!(body["branch"], "fix/***");
    assert!(body["patch"].as_str().unwrap().contains("+***"), "{body}");
    assert!(!body.to_string().contains("s3cret-value"), "{body}");
}

async fn server_that_saves_comments(expected_requests: u64) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/api/v1/exec/job1/comment"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "error": false, "message": "Success" })),
        )
        .expect(expected_requests)
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn pr_set_comment_sends_the_masked_text_from_the_argument_or_standard_input() {
    let server = server_that_saves_comments(2).await;
    let (home, _) = home_with_changed_repository(&server, "GRJ_job");
    let sockets = TempDir::new().unwrap();
    let socket = sockets.path().join("agent.sock");
    mask_secrets_on(UnixListener::bind(&socket).unwrap());
    let in_job = || {
        let mut command = gradient_pr(home.path());
        command
            .arg("set-comment")
            .env("GRADIENT_JOB", "job1")
            .env("GRADIENT_AGENT_HTTP_SOCKET", &socket);
        command
    };

    in_job().arg("step 1: s3cret-value").assert().success();
    assert_eq!(sent_body(&server).await["text"], "step 1: ***");

    in_job()
        .write_stdin("step 2\ns3cret-value\n")
        .assert()
        .success();
    assert_eq!(sent_body(&server).await["text"], "step 2\n***\n");
}

#[tokio::test]
async fn pr_set_comment_outside_an_exec_job_sends_nothing() {
    let server = server_that_saves_comments(0).await;
    let (home, _) = home_with_changed_repository(&server, "GRAD-user");

    gradient_pr(home.path())
        .args(["set-comment", "text"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("inside an exec job"));
}
