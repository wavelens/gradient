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
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use git2::{Repository, Signature};
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use wiremock::matchers::{body_json, body_partial_json, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const PRODUCT: &str = "61955c95-079f-4446-982e-d18b4ef6d79c";
const RELEASE: &str = "fa5761e1-c425-4017-ac74-d2d61f3863fd";
const OLD_RELEASE: &str = "f94e3842-47d2-4ec0-9992-fbbe44b990e3";
const EVALUATION: &str = "de208a6e-0055-4df5-88c0-87aad2b312c2";
const NEWER_EVALUATION: &str = "2264f7b1-872b-43d1-8a32-5988272fa7fa";
const BUILD: &str = "e5832fa0-843d-44bc-af02-5ad562ee0fdb";
const OTHER_COMMIT: &str = "1111111111111111111111111111111111111111";
const MANUFACTURER_MISSING: &str =
    "Set the name and the contact of the manufacturer before you publish an SBOM.";

const WAIT_ONE_SECOND: [&str; 3] = ["--wait", "--timeout", "1"];

struct Checkout {
    dir: TempDir,
    head: String,
}

impl Checkout {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let tree = repo
            .find_tree(repo.index().unwrap().write_tree().unwrap())
            .unwrap();
        let author = Signature::now("t", "t@example.com").unwrap();
        let head = repo
            .commit(Some("HEAD"), &author, &author, "init", &tree, &[])
            .unwrap()
            .to_string();
        drop(tree);
        Self { dir, head }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Run {
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("{e}: {} {}", self.stdout, self.stderr))
    }

    fn message(&self) -> Value {
        self.json()["message"].clone()
    }

    #[track_caller]
    fn assert_exit(self, code: i32) -> Self {
        assert_eq!(self.code, code, "{} {}", self.stdout, self.stderr);
        self
    }

    #[track_caller]
    fn assert_error_names(self, parts: &[&str]) -> Self {
        for part in parts {
            assert!(self.stderr.contains(part), "no {part:?} in {}", self.stderr);
        }
        self
    }
}

fn gradient(server: &MockServer, dir: &Path, args: &[&str]) -> Run {
    run_gradient_with_url_text_and_env(&server.uri(), dir, args, &[])
}

fn run_gradient_with_url_text_and_env(
    url: &str,
    dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> Run {
    let home = dir.join("home");
    fs::create_dir_all(home.join("gradient")).unwrap();
    fs::write(
        home.join("gradient/config.toml"),
        format!("Server = '{url}'\nAuthToken = 'test-token'\n"),
    )
    .unwrap();
    let output = Command::cargo_bin("gradient")
        .unwrap()
        .current_dir(dir)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .envs(env.iter().copied())
        .args(["--project", "acme", "--task", "web"])
        .args(args)
        .output()
        .unwrap();
    Run {
        code: output.status.code().unwrap(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

#[track_caller]
fn gradient_in_both_modes(server: &MockServer, dir: &Path, args: &[&str], code: i32) -> (Run, Run) {
    let with_json: Vec<&str> = ["--json"].iter().chain(args).copied().collect();
    let json = gradient(server, dir, &with_json).assert_exit(code);
    json.json();
    (gradient(server, dir, args).assert_exit(code), json)
}

fn ready(open_questions: u32) -> Value {
    json!({"type": "ready", "open_questions": open_questions, "open_questions_can_change": false, "has_unread_lock_files": false, "all_packages_known": true})
}

fn reading() -> Value {
    json!({"type": "reading", "done": 3, "total": 10})
}

fn failed(message: &str) -> Value {
    json!({"type": "failed", "message": message, "failure": "NotBuilt"})
}

fn release(version: Option<&str>, commit: &str, state: Value) -> Value {
    json!({
        "id": RELEASE,
        "product": PRODUCT,
        "version": version,
        "evaluation": EVALUATION,
        "packages": ["packages.x86_64-linux.gateway"],
        "reading_newer_build": false,
        "failed_newest_commit": null,
        "commit": commit,
        "git_ref": version.map(|version| format!("v{version}")),
        "git_tag_name": version.map(|version| format!("v{version}")),
        "state": state,
        "published": null,
        "changed_since_published": false,
        "unlisted_reason": null,
        "created_by": "alice",
        "created_by_key": null,
        "uses_older_tag_build": false,
    })
}

fn with(mut value: Value, fields: Value) -> Value {
    let fields = fields.as_object().unwrap().clone();
    value.as_object_mut().unwrap().extend(fields);
    value
}

fn published(document_version: u32) -> Value {
    json!({"published": {"document_version": document_version, "published_at": "2026-12-20T10:00:00", "open_questions": 0}})
}

fn product(releases: &[Value]) -> Value {
    json!({
        "id": PRODUCT,
        "name": "gateway",
        "customer_url": "https://ci.example/sbom/gateway",
        "packages": ["packages.x86_64-linux.gateway"],
        "tag_patterns": ["v*"],
        "next_release_branch": "main",
        "publish_only_when_complete": false,
        "attach_to_git_host_release": false,
        "public_page": false,
        "managed": false,
        "builds_tags": true,
        "builds_next_release_branch": true,
        "receives_git_host_events": true,
        "releases": releases,
        "more_releases": false,
        "has_published_sbom": false,
    })
}

fn products_answer(product: Value) -> Value {
    json!({
        "building_tags": [],
        "products": [product],
    })
}

fn success(message: &Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"error": false, "message": message}))
}

fn refusal(status: u16, code: &str, message: &str) -> ResponseTemplate {
    refusal_with(status, code, message, json!({}))
}

fn refusal_with(status: u16, code: &str, message: &str, fields: Value) -> ResponseTemplate {
    let body = json!({"error": true, "code": code, "message": message});
    ResponseTemplate::new(status).set_body_json(with(body, fields))
}

async fn answer(server: &MockServer, verb: &str, route: &str, template: ResponseTemplate) {
    Mock::given(method(verb))
        .and(path(format!("/api/v1{route}")))
        .respond_with(template)
        .mount(server)
        .await;
}

async fn answer_once(server: &MockServer, verb: &str, route: &str, template: ResponseTemplate) {
    Mock::given(method(verb))
        .and(path(format!("/api/v1{route}")))
        .respond_with(template)
        .up_to_n_times(1)
        .with_priority(1)
        .mount(server)
        .await;
}

async fn serve_product(server: &MockServer, product: Value) {
    let answer_with = success(&products_answer(product));
    answer(server, "GET", "/tasks/acme/web/products", answer_with).await;
}

async fn serve_product_once(server: &MockServer, product: Value) {
    let answer_with = success(&products_answer(product));
    answer_once(server, "GET", "/tasks/acme/web/products", answer_with).await;
}

async fn serve_release(server: &MockServer, release: Value) {
    Mock::given(method("GET"))
        .and(path(format!("/api/v1/releases/{RELEASE}/sbom")))
        .respond_with(success(&sbom(release["state"].clone(), &[])))
        .with_priority(10)
        .mount(server)
        .await;
    serve_product(server, product(&[release])).await;
}

fn sbom(state: Value, questions: &[Value]) -> Value {
    let count = json!({"done": 1, "total": 1});
    json!({
        "evaluation": EVALUATION,
        "change_key": "a1-b2",
        "state": state,
        "packages_being_read": false,
        "license_lookup_host": null,
        "product_license": null,
        "totals": {"licenses": count, "creators": count, "contents": count},
        "licenses": [],
        "questions": questions,
        "roots": ["gateway"],
        "packages": [{
            "id": "openssl-1",
            "name": "openssl",
            "version": "3.0.2",
            "license": null,
            "creator": null,
            "depends_on": [],
            "question_count": 1,
            "delivered": true,
            "from_product_settings": false,
            "dependencies_unknown": false,
            "lacks_cpe_and_registry": false,
            "license_lookup_available": false,
        }],
        "unread_lock_files": [],
        "release_scope": { "type": "this_release_only" },
        "releases_by_version": [],
    })
}

fn license_question() -> Value {
    json!({
        "package": "openssl-1",
        "kind": {"type": "missing_license"},
        "field": "license",
        "question": null,
        "file": null,
        "has_lock_file": false,
        "suggestions": [],
        "suggestions_differ": false,
        "other_package_ids": [],
        "same_license_file": [],
        "missing_dependency_names": [],
        "release_scope": { "type": "all_products" },
    })
}

async fn serve_questions(server: &MockServer, state: Value, questions: &[Value]) {
    let route = format!("/releases/{RELEASE}/sbom");
    answer(server, "GET", &route, success(&sbom(state, questions))).await;
}

fn evaluation(id: &str, commit: &str, status: &str, created_at: &str) -> Value {
    json!({
        "id": id,
        "commit": commit,
        "commit_message": null,
        "status": status,
        "wildcard": "packages.*.*",
        "trigger": null,
        "triggered_by": null,
        "started_by_key": null,
        "pr_number": null,
        "git_ref": "main",
        "release_ready": true,
        "total_builds": 1,
        "builds": {
            "completed": 1, "failed": 0, "building": 0, "queued": 0,
            "substituted": 0, "aborted": 0, "dependency_failed": 0,
        },
        "errors": 0,
        "warnings": 0,
        "dispatched_job": null,
        "cluster_job": null,
        "prioritized": false,
        "only_evaluate": false,
        "created_at": created_at,
        "started_at": null,
        "finished_at": null,
        "updated_at": created_at,
        "phase_started_at": {},
    })
}

async fn serve_evaluations(server: &MockServer, commit: &str, evaluations: &[Value]) {
    Mock::given(method("GET"))
        .and(path("/api/v1/tasks/acme/web/evaluations"))
        .and(query_param("commit", commit))
        .and(query_param("release_ready", "true"))
        .respond_with(success(&json!(evaluations)))
        .mount(server)
        .await;
}

fn evaluation_json(id: &str, commit: &str, status: &str, created_at: &str) -> Value {
    json!({
        "id": id, "task": null, "project_name": "acme", "task_name": "web",
        "task_display_name": "Web", "repository": "https://git.example/web", "commit": commit,
        "wildcard": "packages.*.*", "only_evaluate": false, "release_ready": true, "status": status,
        "previous": null, "next": null, "created_at": created_at,
        "updated_at": created_at, "error_count": 0, "warning_count": 0, "error": null,
        "prioritized": false, "entry_points": [], "phase_started_at": {},
    })
}

fn published_sbom(document_version: u32, signature: Option<&str>) -> Value {
    json!({
        "document_version": document_version,
        "published_at": "2026-12-20T10:00:00",
        "published_by": "alice",
        "published_by_key": null,
        "complete": true,
        "open_questions": 0,
        "unknown_dependency_package_count": 0,
        "reason": null,
        "cyclonedx_signature": signature,
        "spdx_signature": signature,
        "public_key": signature.map(|_| "ci.example-main:a2V5"),
        "build_git_tag_name": null,
        "attachment_status": null,
        "attachment_message": null,
        "attachment_url": null,
        "changes": null,
        "previous_release_version": null,
    })
}

fn published_route() -> String {
    format!("/releases/{RELEASE}/published")
}

async fn requests(server: &MockServer, verb: &str, route: &str) -> Vec<Request> {
    let route = format!("/api/v1{route}");
    let received = server.received_requests().await.unwrap();
    received
        .into_iter()
        .filter(|request| request.method.as_str() == verb && request.url.path() == route)
        .collect()
}

#[tokio::test]
async fn builds_sbom_asks_for_build_dependencies_only_with_the_flag() {
    let server = MockServer::start().await;
    let route = format!("/builds/{BUILD}/sbom");
    answer(
        &server,
        "GET",
        &route,
        ResponseTemplate::new(200).set_body_bytes(b"{}".to_vec()),
    )
    .await;
    let dir = TempDir::new().unwrap();

    let sbom = ["builds", "sbom", BUILD, "--output-file", "a.json"];
    gradient(&server, dir.path(), &sbom).assert_exit(0);
    let with_flag: Vec<&str> = sbom
        .iter()
        .copied()
        .chain(["--build-dependencies"])
        .collect();
    gradient(&server, dir.path(), &with_flag).assert_exit(0);

    let queries: Vec<Option<String>> = requests(&server, "GET", &route)
        .await
        .iter()
        .map(|request| request.url.query().map(str::to_owned))
        .collect();
    assert_eq!(queries, [None, Some("build_dependencies=true".to_owned())]);
}

#[tokio::test]
async fn status_exits_6_and_lists_open_questions() {
    let server = MockServer::start().await;
    serve_release(&server, release(Some("2.5.0"), OTHER_COMMIT, ready(1))).await;
    serve_questions(&server, ready(1), &[license_question()]).await;
    let dir = TempDir::new().unwrap();

    let (text, json) = gradient_in_both_modes(
        &server,
        dir.path(),
        &["sbom", "status", "gateway", "2.5.0"],
        6,
    );
    for part in ["openssl 3.0.2", "license"] {
        assert!(text.stdout.contains(part), "{}", text.stdout);
    }
    assert_eq!(json.message()["questions"], json!([license_question()]));
}

#[tokio::test]
async fn status_names_the_packages_suggestions_and_unread_libraries_of_a_question() {
    let suggestion = |value: &str, found_in: &str| json!({"value": value, "found_in": found_in, "confidence": null, "invalid_spdx_expression": false});
    let mut license = license_question();
    license["other_package_ids"] = json!(["openssl-2", "openssl-1"]);
    license["suggestions"] = json!([
        suggestion("Apache-2.0", "src/LICENSE"),
        suggestion("MIT", "nixpkgs")
    ]);
    let mut libraries = license_question();
    libraries["field"] = "contents".into();
    libraries["kind"] = json!({
        "type": "static_libraries_linked",
        "libraries": ["bzip2", "zlib"],
        "unreadable_libraries": ["zlib"]
    });
    let packages: Vec<Value> = (1..=12)
        .map(|number| json!({"name": format!("part-{number}"), "version": "1.0"}))
        .collect();
    let mut questions = vec![license];
    questions.extend(
        [
            r#"{"libraries":["bzip2"]}"#,
            r#"{"libraries":[]}"#,
            "no_other_packages",
            r#"{"package":"zlib 1.3"}"#,
            &json!({ "packages": packages }).to_string(),
            "null",
            "{not json",
        ]
        .map(|value| {
            libraries["suggestions"] = json!([suggestion(value, "earlier answer")]);
            libraries.clone()
        }),
    );
    let server = MockServer::start().await;
    serve_release(&server, release(Some("2.5.0"), OTHER_COMMIT, ready(8))).await;
    serve_questions(&server, ready(8), &questions).await;
    let dir = TempDir::new().unwrap();

    let arguments = ["sbom", "status", "gateway", "2.5.0"];
    let (text, _) = gradient_in_both_modes(&server, dir.path(), &arguments, 6);
    let lines: Vec<&str> = text.stdout.lines().map(str::trim).collect();
    for line in [
        "openssl 3.0.2, openssl-2: license missing",
        "suggested: Apache-2.0 (src/LICENSE), MIT (nixpkgs)",
        "openssl 3.0.2: static libraries that the build had available: bzip2, zlib (could not be read)",
        "suggested: bzip2 (earlier answer)",
        "suggested: none of these libraries (earlier answer)",
        "suggested: no other packages (earlier answer)",
        "suggested: the packages of zlib 1.3 (earlier answer)",
        "suggested: part-1 1.0, part-2 1.0, part-3 1.0, part-4 1.0, part-5 1.0, part-6 1.0, part-7 1.0, part-8 1.0, part-9 1.0, part-10 1.0 and 2 more (earlier answer)",
        "suggested: no version (earlier answer)",
        "suggested: {not json (earlier answer)",
    ] {
        assert!(lines.contains(&line), "{line}: {}", text.stdout);
    }
}

#[tokio::test]
async fn status_exits_7_while_reading() {
    for (state, part) in [
        (reading(), "3 of 10"),
        (json!({"type": "waiting", "no_worker": true}), "worker"),
        (json!({"type": "waiting", "no_worker": false}), "start"),
        (json!({"type": "no_finished_build"}), "build"),
    ] {
        let server = MockServer::start().await;
        serve_release(&server, release(None, OTHER_COMMIT, state)).await;
        let dir = TempDir::new().unwrap();

        let (text, _) = gradient_in_both_modes(
            &server,
            dir.path(),
            &["sbom", "status", "gateway", "next"],
            7,
        );
        text.assert_error_names(&["gateway", part]);
    }
}

#[tokio::test]
async fn status_exits_7_while_the_packages_of_a_ready_release_are_read_again() {
    let server = MockServer::start().await;
    serve_release(&server, release(Some("2.5.0"), OTHER_COMMIT, ready(0))).await;
    let reading_again = with(sbom(ready(0), &[]), json!({"packages_being_read": true}));
    let route = format!("/releases/{RELEASE}/sbom");
    answer(&server, "GET", &route, success(&reading_again)).await;
    let dir = TempDir::new().unwrap();

    gradient_in_both_modes(
        &server,
        dir.path(),
        &["sbom", "status", "gateway", "2.5.0"],
        7,
    );
}

#[tokio::test]
async fn status_exits_7_and_names_unread_lock_files() {
    let server = MockServer::start().await;
    serve_release(&server, release(Some("2.5.0"), OTHER_COMMIT, ready(0))).await;
    let unread = json!({"unread_lock_files": ["src/acme.lock", "web/bun.lock"]});
    let route = format!("/releases/{RELEASE}/sbom");
    answer(
        &server,
        "GET",
        &route,
        success(&with(sbom(ready(0), &[]), unread)),
    )
    .await;
    let dir = TempDir::new().unwrap();

    let (text, _) = gradient_in_both_modes(
        &server,
        dir.path(),
        &["sbom", "status", "gateway", "2.5.0"],
        7,
    );
    text.assert_error_names(&["src/acme.lock, web/bun.lock"]);
}

#[tokio::test]
async fn status_of_a_release_published_with_a_reason_exits_0_until_it_changes() {
    for (changed, code) in [(false, 0), (true, 6)] {
        let server = MockServer::start().await;
        let release = with(
            with(release(Some("2.5.0"), OTHER_COMMIT, ready(1)), published(2)),
            json!({"changed_since_published": changed}),
        );
        serve_release(&server, release).await;
        serve_questions(&server, ready(1), &[license_question()]).await;
        let dir = TempDir::new().unwrap();

        gradient_in_both_modes(
            &server,
            dir.path(),
            &["sbom", "status", "gateway", "2.5.0"],
            code,
        );
    }
}

#[tokio::test]
async fn status_of_a_published_release_without_its_build_exits_0() {
    for changed in [false, true] {
        let server = MockServer::start().await;
        let removed = json!({"type": "build_removed"});
        let release = with(
            with(release(Some("2.5.0"), OTHER_COMMIT, removed), published(2)),
            json!({"changed_since_published": changed}),
        );
        serve_release(&server, release).await;
        let dir = TempDir::new().unwrap();

        let status = ["sbom", "status", "gateway", "2.5.0"];
        let (text, json) = gradient_in_both_modes(&server, dir.path(), &status, 0);
        assert!(
            text.stdout.contains("unknown packages is unavailable"),
            "{}",
            text.stdout
        );
        assert_eq!(json.message()["release"]["state"]["type"], "build_removed");
    }
}

#[tokio::test]
async fn wait_ends_when_reading_ends() {
    let server = MockServer::start().await;
    let reading = release(Some("2.5.0"), OTHER_COMMIT, reading());
    serve_product_once(&server, product(&[reading])).await;
    serve_release(&server, release(Some("2.5.0"), OTHER_COMMIT, ready(0))).await;
    serve_questions(&server, ready(0), &[]).await;
    let dir = TempDir::new().unwrap();

    let run = gradient(
        &server,
        dir.path(),
        &["sbom", "status", "gateway", "2.5.0", "--wait"],
    )
    .assert_exit(0);
    assert!(run.stderr.contains("3 of 10"), "{}", run.stderr);
}

#[tokio::test]
async fn wait_also_waits_for_a_release_that_does_not_exist_yet_and_exits_7_after_the_timeout() {
    let server = MockServer::start().await;
    serve_product(&server, product(&[])).await;
    let dir = TempDir::new().unwrap();

    let started = Instant::now();
    let wait = [
        "sbom",
        "status",
        "gateway",
        "2.5.0",
        "--wait",
        "--timeout",
        "1",
    ];
    let (text, _) = gradient_in_both_modes(&server, dir.path(), &wait, 7);
    assert!(started.elapsed() >= Duration::from_secs(2));
    text.assert_error_names(&["gateway", "2.5.0", "1 second"]);

    let created = MockServer::start().await;
    serve_product_once(&created, product(&[])).await;
    serve_release(&created, release(Some("2.5.0"), OTHER_COMMIT, ready(0))).await;
    serve_questions(&created, ready(0), &[]).await;
    gradient(
        &created,
        dir.path(),
        &["sbom", "status", "gateway", "2.5.0", "--wait"],
    )
    .assert_exit(0);
}

#[tokio::test]
async fn a_wait_survives_a_server_restart_and_still_exits_7_after_the_timeout() {
    let server = MockServer::start().await;
    let unavailable = refusal(503, "service_unavailable", "The server starts.");
    answer(&server, "GET", "/tasks/acme/web/products", unavailable).await;
    let dir = TempDir::new().unwrap();

    let status = ["sbom", "status", "gateway", "2.5.0"];
    gradient(&server, dir.path(), &status).assert_exit(1);
    let wait: Vec<&str> = status
        .iter()
        .copied()
        .chain(["--wait", "--timeout", "1"])
        .collect();
    let (text, _) = gradient_in_both_modes(&server, dir.path(), &wait, 7);
    text.assert_error_names(&["The server starts."]);
}

#[tokio::test]
async fn the_tag_v2_5_0_finds_release_2_5_0() {
    let server = MockServer::start().await;
    let tagged = release(Some("2.5.0"), OTHER_COMMIT, ready(0));
    let without_tag = with(
        release(Some("2.4.0"), OTHER_COMMIT, ready(0)),
        json!({"id": OLD_RELEASE, "git_tag_name": null}),
    );
    let gateway = with(
        product(&[tagged, without_tag]),
        json!({"tag_patterns": ["!*-rc*", "gateway-cli-v*", "v*"]}),
    );
    serve_product(&server, gateway).await;
    serve_questions(&server, ready(0), &[]).await;
    let old_sbom = format!("/releases/{OLD_RELEASE}/sbom");
    answer(&server, "GET", &old_sbom, success(&sbom(ready(0), &[]))).await;
    let dir = TempDir::new().unwrap();

    for (name, found) in [
        ("v2.5.0", RELEASE),
        ("refs/tags/v2.5.0", RELEASE),
        ("2.5.0", RELEASE),
        ("v2.4.0", OLD_RELEASE),
        ("gateway-cli-v2.4.0", OLD_RELEASE),
    ] {
        let run = gradient(
            &server,
            dir.path(),
            &["--json", "sbom", "status", "gateway", name],
        )
        .assert_exit(0);
        assert_eq!(run.message()["release"]["id"], found, "{name}");
    }
}

#[tokio::test]
async fn a_release_on_an_older_page_is_found() {
    let server = MockServer::start().await;
    let newest = release(Some("2.5.0"), OTHER_COMMIT, ready(0));
    let gateway = with(
        product(std::slice::from_ref(&newest)),
        json!({"more_releases": true}),
    );
    serve_product(&server, gateway).await;
    let older = with(
        release(Some("1.0.0"), OTHER_COMMIT, ready(0)),
        json!({"id": OLD_RELEASE}),
    );
    Mock::given(method("GET"))
        .and(path(format!("/api/v1/products/{PRODUCT}/releases")))
        .and(query_param("before", RELEASE))
        .respond_with(success(
            &json!({"releases": [older], "more_releases": false}),
        ))
        .with_priority(1)
        .mount(&server)
        .await;
    let first_page = json!({"releases": [newest], "more_releases": true});
    let route = format!("/products/{PRODUCT}/releases");
    answer(&server, "GET", &route, success(&first_page)).await;
    let old_sbom = format!("/releases/{OLD_RELEASE}/sbom");
    answer(&server, "GET", &old_sbom, success(&sbom(ready(0), &[]))).await;
    let dir = TempDir::new().unwrap();

    gradient(
        &server,
        dir.path(),
        &["sbom", "status", "gateway", "v1.0.0"],
    )
    .assert_exit(0);
    gradient(&server, dir.path(), &["sbom", "status", "gateway", "0.9.0"]).assert_exit(7);
}

#[tokio::test]
async fn create_uses_the_evaluation_of_head_and_not_the_newest() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    serve_product(&server, product(&[])).await;
    let of_head = |id, status, created_at| evaluation(id, &checkout.head, status, created_at);
    serve_evaluations(
        &server,
        &checkout.head,
        &[
            with(
                of_head(OLD_RELEASE, "Completed", "2026-12-23T10:00:00"),
                json!({"release_ready": false}),
            ),
            of_head(BUILD, "Aborted", "2026-12-22T10:00:00"),
            of_head(EVALUATION, "Completed", "2026-12-21T10:00:00"),
            of_head(NEWER_EVALUATION, "Completed", "2026-12-20T10:00:00"),
        ],
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/tasks/acme/web/releases"))
        .and(body_json(json!({
            "product": {"existing": PRODUCT},
            "version": "2.5.0",
            "evaluation": EVALUATION,
            "packages": ["packages.x86_64-linux.gateway"],
        })))
        .respond_with(success(&release(Some("2.5.0"), &checkout.head, ready(0))))
        .expect(2)
        .mount(&server)
        .await;

    let create = ["sbom", "create", "gateway", "v2.5.0"];
    gradient(&server, checkout.path(), &create).assert_exit(0);
    let other_directory = TempDir::new().unwrap();
    let with_commit: Vec<&str> = create
        .iter()
        .copied()
        .chain(["--commit", &checkout.head])
        .collect();
    gradient(&server, other_directory.path(), &with_commit).assert_exit(0);
}

#[tokio::test]
async fn create_exits_7_without_a_finished_evaluation_at_once_or_after_the_timeout() {
    let checkout = Checkout::new();
    let running = evaluation(
        EVALUATION,
        &checkout.head,
        "Building",
        "2026-12-22T10:00:00",
    );
    let older = evaluation(
        NEWER_EVALUATION,
        &checkout.head,
        "Completed",
        "2026-12-21T10:00:00",
    );
    let pull_request = with(
        evaluation(
            EVALUATION,
            &checkout.head,
            "Completed",
            "2026-12-22T10:00:00",
        ),
        json!({"release_ready": false}),
    );
    for (evaluations, part) in [
        (vec![], "No evaluation"),
        (vec![running, older], "Building"),
        (vec![pull_request], "pull request"),
    ] {
        let server = MockServer::start().await;
        serve_product(&server, product(&[])).await;
        serve_evaluations(&server, &checkout.head, &evaluations).await;

        let create = ["sbom", "create", "gateway", "2.5.0"];
        let (text, _) = gradient_in_both_modes(&server, checkout.path(), &create, 7);
        text.assert_error_names(&[part, &checkout.head]);

        let started = Instant::now();
        let wait: Vec<&str> = create
            .iter()
            .copied()
            .chain(["--wait", "--timeout", "1"])
            .collect();
        gradient(&server, checkout.path(), &wait).assert_exit(7);
        assert!(started.elapsed() >= Duration::from_secs(1));
    }
}

#[tokio::test]
async fn create_exits_0_while_the_release_is_being_read() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    serve_product(&server, product(&[])).await;
    let finished = evaluation(EVALUATION, &checkout.head, "Failed", "2026-12-22T10:00:00");
    serve_evaluations(&server, &checkout.head, &[finished]).await;
    let created = release(Some("2.5.0"), &checkout.head, reading());
    let route = "/tasks/acme/web/releases";
    answer(&server, "POST", route, success(&created)).await;

    let (text, json) = gradient_in_both_modes(
        &server,
        checkout.path(),
        &["sbom", "create", "gateway", "2.5.0"],
        0,
    );
    assert_eq!(json.message(), created);
    for part in ["Created", "gradient sbom status gateway 2.5.0"] {
        assert!(text.stdout.contains(part), "{}", text.stdout);
    }
}

#[tokio::test]
async fn create_with_an_evaluation_id_uses_that_evaluation() {
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    serve_product(&server, product(&[])).await;
    let details = |status| {
        evaluation_json(
            NEWER_EVALUATION,
            OTHER_COMMIT,
            status,
            "2026-12-20T10:00:00",
        )
    };
    let route = format!("/evals/{NEWER_EVALUATION}");
    answer_once(&server, "GET", &route, success(&details("Building"))).await;
    answer(&server, "GET", &route, success(&details("Completed"))).await;
    Mock::given(method("POST"))
        .and(path("/api/v1/tasks/acme/web/releases"))
        .and(body_partial_json(json!({"evaluation": NEWER_EVALUATION})))
        .respond_with(success(&release(Some("2.5.0"), OTHER_COMMIT, reading())))
        .expect(1)
        .mount(&server)
        .await;

    let create = [
        "sbom",
        "create",
        "gateway",
        "2.5.0",
        "--evaluation",
        NEWER_EVALUATION,
    ];
    gradient(&server, dir.path(), &create)
        .assert_exit(7)
        .assert_error_names(&["Building"]);
    gradient(&server, dir.path(), &create).assert_exit(0);
}

#[tokio::test]
async fn create_wait_keeps_found_evaluation_when_newer_starts() {
    let running = evaluation(EVALUATION, OTHER_COMMIT, "Building", "2026-12-21T10:00:00");
    let newer = evaluation(
        NEWER_EVALUATION,
        OTHER_COMMIT,
        "Completed",
        "2026-12-22T10:00:00",
    );
    let create = [
        "sbom",
        "create",
        "gateway",
        "2.5.0",
        "--evaluation",
        "acme/web",
    ];
    for (first, part, used) in [
        (vec![], "no evaluation yet", NEWER_EVALUATION),
        (vec![running.clone()], "Building", EVALUATION),
    ] {
        let server = MockServer::start().await;
        serve_product(&server, product(&[])).await;
        let route = "/tasks/acme/web/evaluations";
        let later = json!([newer, running]);
        answer_once(&server, "GET", route, success(&json!(first))).await;
        answer(&server, "GET", route, success(&later)).await;
        let details = |status| evaluation_json(used, OTHER_COMMIT, status, "2026-12-20T10:00:00");
        let route = format!("/evals/{used}");
        if !first.is_empty() {
            answer_once(&server, "GET", &route, success(&details("Building"))).await;
        }
        answer(&server, "GET", &route, success(&details("Completed"))).await;
        Mock::given(method("POST"))
            .and(path("/api/v1/tasks/acme/web/releases"))
            .and(body_partial_json(json!({"evaluation": used})))
            .respond_with(success(&release(Some("2.5.0"), OTHER_COMMIT, reading())))
            .expect(1)
            .mount(&server)
            .await;
        let dir = TempDir::new().unwrap();

        let wait: Vec<&str> = create
            .into_iter()
            .chain(["--wait", "--timeout", "20"])
            .collect();
        gradient(&server, dir.path(), &wait)
            .assert_exit(0)
            .assert_error_names(&[part]);
    }
}

#[tokio::test]
async fn publish_wait_after_a_moved_tag_waits_for_the_build_of_head() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    serve_evaluations(&server, &checkout.head, &[]).await;
    let old_build = release(Some("2.5.0"), OTHER_COMMIT, ready(0));
    serve_product_once(&server, product(std::slice::from_ref(&old_build))).await;
    let new_build = with(
        release(Some("2.5.0"), &checkout.head, ready(0)),
        json!({"evaluation": NEWER_EVALUATION}),
    );
    serve_release(&server, new_build).await;
    Mock::given(method("POST"))
        .and(path(format!("/api/v1{}", published_route())))
        .and(body_partial_json(
            json!({"commit": checkout.head, "evaluation": NEWER_EVALUATION}),
        ))
        .respond_with(success(&published_sbom(1, None)))
        .expect(1)
        .mount(&server)
        .await;

    let publish = ["sbom", "publish", "gateway", "2.5.0"];
    let wait: Vec<&str> = publish.iter().copied().chain(["--wait"]).collect();
    gradient(&server, checkout.path(), &wait).assert_exit(0);

    let not_moved = MockServer::start().await;
    serve_release(&not_moved, old_build).await;
    serve_evaluations(&not_moved, &checkout.head, &[]).await;
    let (text, _) = gradient_in_both_modes(&not_moved, checkout.path(), &publish, 7);
    text.assert_error_names(&[OTHER_COMMIT, &checkout.head]);
}

#[tokio::test]
async fn a_moved_tag_of_a_published_release_exits_1_at_once_and_names_the_commit() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    let release = with(release(Some("2.5.0"), OTHER_COMMIT, ready(0)), published(1));
    serve_release(&server, release).await;

    let (text, _) = gradient_in_both_modes(
        &server,
        checkout.path(),
        &["sbom", "publish", "gateway", "2.5.0", "--wait"],
        1,
    );
    text.assert_error_names(&[OTHER_COMMIT, &checkout.head]);
    assert!(
        requests(&server, "POST", &published_route())
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn publish_does_not_wait_for_a_new_build_of_a_release_without_a_tag() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    let release = with(
        release(Some("2.5.0"), OTHER_COMMIT, ready(0)),
        json!({"git_tag_name": null}),
    );
    serve_release(&server, release).await;

    gradient(
        &server,
        checkout.path(),
        &["sbom", "publish", "gateway", "2.5.0", "--wait"],
    )
    .assert_exit(1)
    .assert_error_names(&[OTHER_COMMIT, &checkout.head]);
}

#[tokio::test]
async fn a_build_that_changes_before_the_publish_request_is_looked_at_again() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    let seen_first = release(Some("2.5.0"), &checkout.head, ready(0));
    serve_product_once(&server, product(&[seen_first])).await;
    let seen_second = with(
        release(Some("2.5.0"), &checkout.head, ready(0)),
        json!({"evaluation": NEWER_EVALUATION}),
    );
    serve_release(&server, seen_second).await;
    let seen_first = with(sbom(ready(0), &[]), json!({"change_key": "c3-d4"}));
    let sbom_route = format!("/releases/{RELEASE}/sbom");
    answer_once(&server, "GET", &sbom_route, success(&seen_first)).await;
    let changed = refusal(409, "release_changed_meanwhile", "It changed.");
    answer_once(&server, "POST", &published_route(), changed).await;
    let done = success(&published_sbom(1, None));
    answer(&server, "POST", &published_route(), done).await;

    let publish = ["sbom", "publish", "gateway", "2.5.0"];
    gradient(&server, checkout.path(), &publish).assert_exit(0);
    let sent: Vec<Value> = requests(&server, "POST", &published_route())
        .await
        .iter()
        .map(|request| request.body_json().unwrap())
        .map(|body: Value| json!([body["evaluation"], body["change_key"]]))
        .collect();
    let expected = [
        json!([EVALUATION, "c3-d4"]),
        json!([NEWER_EVALUATION, "a1-b2"]),
    ];
    assert_eq!(sent, expected);

    let restless = MockServer::start().await;
    serve_release(&restless, release(Some("2.5.0"), &checkout.head, ready(0))).await;
    let changed = refusal(409, "release_changed_meanwhile", "It changed.");
    answer(&restless, "POST", &published_route(), changed).await;
    gradient(&restless, checkout.path(), &publish)
        .assert_exit(1)
        .assert_error_names(&["It changed."]);
    let wait: Vec<&str> = publish.into_iter().chain(WAIT_ONE_SECOND).collect();
    gradient(&restless, checkout.path(), &wait)
        .assert_exit(7)
        .assert_error_names(&["It changed.", "1 second"]);
}

#[tokio::test]
async fn a_commit_that_changes_before_the_publish_request_is_never_published() {
    for (fields, code) in [(json!({}), 7), (published(1), 1)] {
        let server = MockServer::start().await;
        let checkout = Checkout::new();
        let seen_first = release(Some("2.5.0"), &checkout.head, ready(0));
        serve_product_once(&server, product(&[seen_first])).await;
        let moved = release(Some("2.5.0"), OTHER_COMMIT, ready(0));
        serve_release(&server, with(moved, fields)).await;
        serve_evaluations(&server, &checkout.head, &[]).await;
        let mismatch = refusal(409, "commit_mismatch", "Another commit built the release.");
        answer(&server, "POST", &published_route(), mismatch).await;

        gradient(
            &server,
            checkout.path(),
            &["sbom", "publish", "gateway", "2.5.0"],
        )
        .assert_exit(code)
        .assert_error_names(&[OTHER_COMMIT, &checkout.head]);
        assert_eq!(requests(&server, "POST", &published_route()).await.len(), 1);
    }
}

#[tokio::test]
async fn publish_exits_7_when_the_server_reads_the_release_again() {
    for (code, message) in [
        ("release_still_reading", "The packages still load."),
        ("lock_files_not_read", "Not read yet: src/acme.lock."),
    ] {
        let server = MockServer::start().await;
        let checkout = Checkout::new();
        serve_release(&server, release(Some("2.5.0"), &checkout.head, ready(0))).await;
        let refused = refusal(409, code, message);
        answer(&server, "POST", &published_route(), refused).await;

        let (text, _) = gradient_in_both_modes(
            &server,
            checkout.path(),
            &["sbom", "publish", "gateway", "2.5.0"],
            7,
        );
        text.assert_error_names(&[message]);
    }
}

#[tokio::test]
async fn a_key_without_edit_products_names_the_permission() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    let forbidden = || {
        let fields = json!({"missing_permissions": ["editProducts"]});
        refusal_with(403, "forbidden", "No permission for this action.", fields)
    };
    let current = release(Some("2.5.0"), &checkout.head, ready(0));
    serve_release(&server, current).await;
    answer(&server, "POST", &published_route(), forbidden()).await;
    let route = "/tasks/acme/web/releases";
    answer(&server, "POST", route, forbidden()).await;
    let finished = evaluation(
        EVALUATION,
        &checkout.head,
        "Completed",
        "2026-12-22T10:00:00",
    );
    serve_evaluations(&server, &checkout.head, &[finished]).await;

    for (command, version) in [("publish", "2.5.0"), ("create", "2.6.0")] {
        let args = ["sbom", command, "gateway", version];
        let (text, json) = gradient_in_both_modes(&server, checkout.path(), &args, 1);
        text.assert_error_names(&["editProducts", "API key"]);
        assert!(json.stdout.contains("editProducts"));
    }
}

#[tokio::test]
async fn publish_without_checkout_and_commit_asks_for_commit() {
    let server = MockServer::start().await;
    serve_release(&server, release(Some("2.5.0"), OTHER_COMMIT, ready(0))).await;
    answer(
        &server,
        "POST",
        &published_route(),
        success(&published_sbom(1, None)),
    )
    .await;
    let dir = TempDir::new().unwrap();

    for command in ["publish", "create"] {
        let args = ["sbom", command, "gateway", "2.5.0"];
        let (text, _) = gradient_in_both_modes(&server, dir.path(), &args, 2);
        text.assert_error_names(&["--commit"]);
        let short = ["sbom", command, "gateway", "2.5.0", "--commit", "1111111"];
        gradient(&server, dir.path(), &short)
            .assert_exit(2)
            .assert_error_names(&["1111111"]);
    }
    let with_commit = [
        "sbom",
        "publish",
        "gateway",
        "2.5.0",
        "--commit",
        OTHER_COMMIT,
    ];
    gradient(&server, dir.path(), &with_commit).assert_exit(0);
}

#[tokio::test]
async fn a_short_commit_hash_is_looked_up_in_the_checkout() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    serve_release(&server, release(Some("2.5.0"), &checkout.head, ready(0))).await;
    Mock::given(method("POST"))
        .and(path(format!("/api/v1{}", published_route())))
        .and(body_partial_json(json!({"commit": checkout.head})))
        .respond_with(success(&published_sbom(1, None)))
        .mount(&server)
        .await;

    let short = &checkout.head[..10];
    gradient(
        &server,
        checkout.path(),
        &["sbom", "publish", "gateway", "2.5.0", "--commit", short],
    )
    .assert_exit(0);
}

#[tokio::test]
async fn an_unknown_product_exits_1_at_once() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    serve_product(&server, product(&[])).await;

    let started = Instant::now();
    for args in [
        &["sbom", "status", "getaway", "2.5.0", "--wait"][..],
        &["sbom", "create", "getaway", "2.5.0", "--wait"],
        &["sbom", "publish", "getaway", "2.5.0", "--wait"],
        &["sbom", "download", "getaway", "2.5.0", "--format", "spdx"],
    ] {
        let (text, _) = gradient_in_both_modes(&server, checkout.path(), args, 1);
        text.assert_error_names(&["getaway", "gateway"]);
    }
    assert!(started.elapsed() < Duration::from_secs(60));
}

#[tokio::test]
async fn create_twice_for_one_commit_exits_0_and_for_another_commit_exits_1() {
    let checkout = Checkout::new();
    for (commit, code) in [(checkout.head.as_str(), 0), (OTHER_COMMIT, 1)] {
        let server = MockServer::start().await;
        serve_release(&server, release(Some("2.5.0"), commit, ready(3))).await;

        let create = ["sbom", "create", "gateway", "2.5.0"];
        let (text, json) = gradient_in_both_modes(&server, checkout.path(), &create, code);
        if code == 1 {
            text.assert_error_names(&[OTHER_COMMIT, &checkout.head]);
        } else {
            assert_eq!(json.message()["id"], RELEASE);
            for part in ["already", "gradient sbom status gateway 2.5.0"] {
                assert!(text.stdout.contains(part), "{}", text.stdout);
            }
        }
        assert!(
            requests(&server, "POST", "/tasks/acme/web/releases")
                .await
                .is_empty()
        );
    }
}

#[tokio::test]
async fn create_compares_the_commit_when_another_job_was_faster() {
    let checkout = Checkout::new();
    for (commit, code) in [(checkout.head.as_str(), 0), (OTHER_COMMIT, 1)] {
        let server = MockServer::start().await;
        serve_product(&server, product(&[])).await;
        let finished = evaluation(
            EVALUATION,
            &checkout.head,
            "Completed",
            "2026-12-22T10:00:00",
        );
        serve_evaluations(&server, &checkout.head, &[finished]).await;
        let fields = json!({"existing_release": RELEASE});
        let exists = refusal_with(409, "already_exists", "The version exists.", fields);
        answer(&server, "POST", "/tasks/acme/web/releases", exists).await;
        let route = format!("/releases/{RELEASE}");
        let existing = release(Some("2.5.0"), commit, reading());
        answer(&server, "GET", &route, success(&existing)).await;

        gradient(
            &server,
            checkout.path(),
            &["sbom", "create", "gateway", "2.5.0"],
        )
        .assert_exit(code);
    }
}

#[tokio::test]
async fn download_without_a_published_sbom_names_draft() {
    let server = MockServer::start().await;
    let releases = [
        release(Some("2.5.0"), OTHER_COMMIT, ready(0)),
        with(
            release(None, OTHER_COMMIT, ready(0)),
            json!({"id": OLD_RELEASE}),
        ),
    ];
    serve_product(&server, product(&releases)).await;
    let dir = TempDir::new().unwrap();

    for version in ["2.5.0", "next"] {
        let args = [
            "sbom",
            "download",
            "gateway",
            version,
            "--format",
            "cyclonedx",
        ];
        let (text, _) = gradient_in_both_modes(&server, dir.path(), &args, 1);
        text.assert_error_names(&["--draft"]);
    }
}

#[tokio::test]
async fn publish_with_gaps_exits_6_without_the_flag() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    serve_release(&server, release(Some("2.5.0"), &checkout.head, ready(1))).await;
    serve_questions(&server, ready(1), &[license_question()]).await;
    Mock::given(method("POST"))
        .and(path(format!("/api/v1{}", published_route())))
        .and(body_partial_json(json!({"reason": "Release of a fix"})))
        .respond_with(success(&published_sbom(1, None)))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/api/v1{}", published_route())))
        .respond_with(refusal(409, "publish_reason_required", "Incomplete."))
        .with_priority(9)
        .mount(&server)
        .await;

    let publish = ["sbom", "publish", "gateway", "2.5.0"];
    let (text, _) = gradient_in_both_modes(&server, checkout.path(), &publish, 6);
    text.assert_error_names(&["openssl 3.0.2", "license", "--allow-missing"]);
    let allowed: Vec<&str> = publish
        .iter()
        .copied()
        .chain(["--allow-missing", "Release of a fix"])
        .collect();
    gradient(&server, checkout.path(), &allowed).assert_exit(0);
    let blank: Vec<&str> = publish
        .iter()
        .copied()
        .chain(["--allow-missing", " "])
        .collect();
    gradient(&server, checkout.path(), &blank).assert_exit(2);
}

#[tokio::test]
async fn publish_without_changes_exits_0() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    let release = with(
        release(Some("2.5.0"), &checkout.head, ready(1)),
        published(2),
    );
    serve_release(&server, release).await;
    let unchanged = refusal(409, "nothing_changed", "Nothing changed.");
    answer(&server, "POST", &published_route(), unchanged).await;
    let documents = json!([published_sbom(2, None), published_sbom(1, None)]);
    answer(&server, "GET", &published_route(), success(&documents)).await;

    let (_, json) = gradient_in_both_modes(
        &server,
        checkout.path(),
        &["sbom", "publish", "gateway", "2.5.0"],
        0,
    );
    assert_eq!(json.message(), published_sbom(2, None));
}

#[tokio::test]
async fn publish_shows_the_number_from_the_answer_and_not_the_number_before() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    let before = with(
        with(
            release(Some("2.5.0"), &checkout.head, ready(0)),
            published(2),
        ),
        json!({"changed_since_published": true}),
    );
    serve_release(&server, before).await;
    let done = published_sbom(4, None);
    answer(&server, "POST", &published_route(), success(&done)).await;

    let publish = ["sbom", "publish", "gateway", "2.5.0"];
    let (text, json) = gradient_in_both_modes(&server, checkout.path(), &publish, 0);
    assert!(text.stdout.contains("number 4"), "{}", text.stdout);
    assert_eq!(json.message(), done);
}

#[tokio::test]
async fn a_failed_release_and_a_missing_manufacturer_exit_1_with_the_reason() {
    let checkout = Checkout::new();
    let publish = ["sbom", "publish", "gateway", "2.5.0", "--wait"];
    for (state, part) in [
        (failed("gateway was not built"), "gateway was not built"),
        (json!({"type": "build_removed"}), "build"),
    ] {
        let server = MockServer::start().await;
        serve_release(&server, release(Some("2.5.0"), &checkout.head, state)).await;
        let status = ["sbom", "status", "gateway", "2.5.0", "--wait"];
        for args in [publish, status] {
            let (text, json) = gradient_in_both_modes(&server, checkout.path(), &args, 1);
            text.assert_error_names(&[part]);
            assert!(json.stdout.contains(part));
        }
    }

    let server = MockServer::start().await;
    serve_release(&server, release(Some("2.5.0"), &checkout.head, ready(0))).await;
    let missing = refusal(409, "manufacturer_missing", MANUFACTURER_MISSING);
    answer(&server, "POST", &published_route(), missing).await;
    let (text, _) = gradient_in_both_modes(&server, checkout.path(), &publish, 1);
    text.assert_error_names(&[MANUFACTURER_MISSING]);
}

#[tokio::test]
async fn allow_missing_on_a_product_that_forbids_gaps_exits_6() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    serve_release(&server, release(Some("2.5.0"), &checkout.head, ready(1))).await;
    serve_questions(&server, ready(1), &[license_question()]).await;
    let forbidden = refusal(409, "publish_only_complete", "Complete SBOMs only.");
    answer(&server, "POST", &published_route(), forbidden).await;

    let (text, _) = gradient_in_both_modes(
        &server,
        checkout.path(),
        &[
            "sbom",
            "publish",
            "gateway",
            "2.5.0",
            "--allow-missing",
            "Release of a fix",
        ],
        6,
    );
    let text = text.assert_error_names(&["openssl 3.0.2", "Complete SBOMs only."]);
    assert!(!text.stderr.contains("--allow-missing"), "{}", text.stderr);
}

#[tokio::test]
async fn deleting_a_task_with_published_sboms_names_the_flag() {
    for (command, route) in [("task", "/tasks/acme/web"), ("project", "/projects/acme")] {
        let server = MockServer::start().await;
        for count in [2, 3] {
            Mock::given(method("DELETE"))
                .and(path(format!("/api/v1{route}")))
                .and(query_param("delete_published_sboms", count.to_string()))
                .respond_with(if count == 3 {
                    success(&json!("deleted"))
                } else {
                    let fields = json!({"published_sboms": 3});
                    refusal_with(409, "conflict", "3 published SBOMs.", fields)
                })
                .with_priority(1)
                .mount(&server)
                .await;
        }
        let fields = json!({"published_sboms": 2});
        let refused = refusal_with(409, "conflict", "2 published SBOMs.", fields);
        answer(&server, "DELETE", route, refused).await;
        let dir = TempDir::new().unwrap();

        let delete = [command, "delete", "--yes"];
        let (text, _) = gradient_in_both_modes(&server, dir.path(), &delete, 1);
        text.assert_error_names(&["--delete-published-sboms", "2"]);
        assert_eq!(requests(&server, "DELETE", route).await.len(), 2);

        gradient(
            &server,
            dir.path(),
            &[command, "delete", "--yes", "--delete-published-sboms"],
        )
        .assert_exit(0);
        assert_eq!(requests(&server, "DELETE", route).await.len(), 5);
    }
}

async fn serve_published_file(server: &MockServer, signature: Option<&str>) {
    let release = with(release(Some("2.5.0"), OTHER_COMMIT, ready(0)), published(2));
    serve_release(server, release).await;
    let documents = json!([published_sbom(2, signature), published_sbom(1, None)]);
    answer(server, "GET", &published_route(), success(&documents)).await;
    let file = |name: &str, bytes: &[u8]| {
        ResponseTemplate::new(200)
            .insert_header(
                "Content-Disposition",
                format!("attachment; filename=\"{name}\"").as_str(),
            )
            .set_body_bytes(bytes.to_vec())
    };
    let route = format!("{}/2/cyclonedx", published_route());
    let document = file("gateway-2.5.0.cdx.json", b"{\"a\": \r\n\xc3\xa4}\n");
    answer(server, "GET", &route, document).await;
    if let Some(signature) = signature {
        let route = format!("{route}.sig");
        let document = file("gateway-2.5.0.cdx.json.sig", signature.as_bytes());
        answer(server, "GET", &route, document).await;
    }
    let draft = file("gateway-2.5.0-draft.cdx.json", b"draft");
    let route = format!("/releases/{RELEASE}/sbom/cyclonedx");
    answer(server, "GET", &route, draft).await;
}

const DOWNLOAD: [&str; 6] = [
    "sbom",
    "download",
    "gateway",
    "2.5.0",
    "--format",
    "cyclonedx",
];

#[tokio::test]
async fn download_writes_the_exact_bytes_and_the_signature() {
    let server = MockServer::start().await;
    serve_published_file(&server, Some("ci.example-main:c2ln")).await;
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("gateway-2.5.0.cdx.json");
    let signature_file = dir.path().join("gateway-2.5.0.cdx.json.sig");

    let args: Vec<&str> = ["--json"].iter().chain(&DOWNLOAD).copied().collect();
    let run = gradient(&server, dir.path(), &args).assert_exit(0);
    assert_eq!(fs::read(&file).unwrap(), b"{\"a\": \r\n\xc3\xa4}\n");
    assert_eq!(fs::read(&signature_file).unwrap(), b"ci.example-main:c2ln");
    assert_eq!(run.message()["path"], "gateway-2.5.0.cdx.json");
    assert_eq!(
        run.message()["signature_path"],
        "gateway-2.5.0.cdx.json.sig"
    );

    fs::write(&file, "mine").unwrap();
    gradient(&server, dir.path(), &DOWNLOAD)
        .assert_exit(2)
        .assert_error_names(&["--replace-existing"]);
    assert_eq!(fs::read(&file).unwrap(), b"mine");
    let replace: Vec<&str> = DOWNLOAD
        .iter()
        .copied()
        .chain(["--replace-existing"])
        .collect();
    gradient(&server, dir.path(), &replace).assert_exit(0);
    assert_ne!(fs::read(&file).unwrap(), b"mine");
}

#[tokio::test]
async fn download_writes_neither_file_when_only_the_signature_file_exists() {
    let server = MockServer::start().await;
    serve_published_file(&server, Some("ci.example-main:c2ln")).await;
    let dir = TempDir::new().unwrap();
    let signature_file = dir.path().join("gateway-2.5.0.cdx.json.sig");
    fs::write(&signature_file, "mine").unwrap();

    gradient(&server, dir.path(), &DOWNLOAD).assert_exit(2);
    assert_eq!(fs::read(&signature_file).unwrap(), b"mine");
    assert!(!dir.path().join("gateway-2.5.0.cdx.json").exists());
}

#[tokio::test]
async fn download_of_an_unsigned_sbom_says_that_no_signature_exists() {
    let server = MockServer::start().await;
    serve_published_file(&server, None).await;
    let dir = TempDir::new().unwrap();

    let run = gradient(&server, dir.path(), &DOWNLOAD).assert_exit(0);
    assert!(run.stderr.contains("signature"), "{}", run.stderr);
    assert!(dir.path().join("gateway-2.5.0.cdx.json").exists());
    assert!(!dir.path().join("gateway-2.5.0.cdx.json.sig").exists());
}

#[tokio::test]
async fn a_draft_has_its_own_file_name_and_needs_a_complete_reading() {
    let server = MockServer::start().await;
    serve_published_file(&server, None).await;
    let dir = TempDir::new().unwrap();
    let draft: Vec<&str> = DOWNLOAD.iter().copied().chain(["--draft"]).collect();

    gradient(&server, dir.path(), &draft).assert_exit(0);
    let file = dir.path().join("gateway-2.5.0-draft.cdx.json");
    assert_eq!(fs::read(&file).unwrap(), b"draft");
    assert!(!dir.path().join("gateway-2.5.0.cdx.json").exists());

    for (state, code, part) in [
        (reading(), 7, "3 of 10"),
        (failed("gateway was not built"), 1, "gateway was not built"),
    ] {
        let server = MockServer::start().await;
        serve_release(&server, release(Some("2.5.0"), OTHER_COMMIT, state)).await;
        let (text, _) = gradient_in_both_modes(&server, dir.path(), &draft, code);
        text.assert_error_names(&[part]);
    }
}

struct SignedFile {
    dir: TempDir,
    key: String,
}

impl SignedFile {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let signing_key = SigningKey::from_bytes(&[7; 32]);
        let document = b"{\"bomFormat\": \"CycloneDX\"}\n";
        let signature = STANDARD.encode(signing_key.sign(document).to_bytes());
        fs::write(dir.path().join("a.json"), document).unwrap();
        fs::write(
            dir.path().join("a.json.sig"),
            format!("ci.example-main:{signature}"),
        )
        .unwrap();
        let public_key = STANDARD.encode(signing_key.verifying_key().as_bytes());
        Self {
            dir,
            key: format!("ci.example-main:{public_key}"),
        }
    }

    fn verify(&self, key: &str) -> Run {
        let output = Command::cargo_bin("gradient")
            .unwrap()
            .current_dir(self.dir.path())
            .env("HOME", self.dir.path())
            .env("XDG_CONFIG_HOME", self.dir.path())
            .args(["sbom", "verify", "a.json", "a.json.sig", "--key", key])
            .output()
            .unwrap();
        Run {
            code: output.status.code().unwrap(),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }
}

#[test]
fn verify_refuses_a_changed_file() {
    let signed = SignedFile::new();
    signed.verify(&signed.key).assert_exit(0);

    let document = signed.dir.path().join("a.json");
    fs::write(&document, "{\"bomFormat\": \"CycloneDX\"}").unwrap();
    signed
        .verify(&signed.key)
        .assert_exit(1)
        .assert_error_names(&["does not match"]);
}

#[test]
fn verify_tells_a_wrong_key_a_damaged_signature_and_a_changed_file_apart() {
    let signed = SignedFile::new();
    let other_name = signed.key.replace("ci.example-main", "ci.example-old");
    let wrong_key = signed
        .verify(&other_name)
        .assert_exit(1)
        .assert_error_names(&["ci.example-main", "ci.example-old"]);
    let no_key = signed.verify("ci.example-main:a2V5").assert_exit(2);

    let signature_file = signed.dir.path().join("a.json.sig");
    let signature = fs::read_to_string(&signature_file).unwrap();
    fs::write(&signature_file, &signature[..40]).unwrap();
    let damaged = signed.verify(&signed.key).assert_exit(1);
    fs::write(&signature_file, signature).unwrap();
    fs::write(signed.dir.path().join("a.json"), "changed").unwrap();
    let changed = signed.verify(&signed.key).assert_exit(1);

    let messages = [wrong_key, no_key, damaged, changed].map(|run| run.stderr);
    let different: std::collections::BTreeSet<&String> = messages.iter().collect();
    assert_eq!(different.len(), 4, "{messages:#?}");
}

#[tokio::test]
async fn json_output_matches_the_api() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    let current = release(Some("2.5.0"), &checkout.head, ready(1));
    serve_release(&server, current.clone()).await;
    serve_questions(&server, ready(1), &[license_question()]).await;
    let done = published_sbom(1, Some("ci.example-main:c2ln"));
    answer(&server, "POST", &published_route(), success(&done)).await;
    let json = |args: &[&str]| {
        let args: Vec<&str> = ["--json", "sbom"].iter().chain(args).copied().collect();
        gradient(&server, checkout.path(), &args).json()
    };

    assert_eq!(
        json(&["list"]),
        json!({"error": false, "message": products_answer(product(std::slice::from_ref(&current)))})
    );
    assert_eq!(
        json(&["status", "gateway", "2.5.0"]),
        json!({"error": false, "message": {"release": current, "questions": [license_question()]}})
    );
    assert_eq!(
        json(&["publish", "gateway", "2.5.0"]),
        json!({"error": false, "message": done})
    );
    assert_eq!(json(&["status", "getaway", "2.5.0"])["error"], json!(true));
}

#[tokio::test]
async fn list_prints_every_release_with_its_state() {
    let server = MockServer::start().await;
    let not_final = |unread_lock_files: bool| {
        let fields =
            json!({"open_questions_can_change": true, "has_unread_lock_files": unread_lock_files});
        with(ready_with_unknown_package(0), fields)
    };
    let releases = [
        with(
            release(None, OTHER_COMMIT, reading()),
            json!({"id": OLD_RELEASE}),
        ),
        with(release(Some("2.5.0"), OTHER_COMMIT, ready(2)), published(3)),
        release(Some("2.4.0"), OTHER_COMMIT, ready(0)),
        release(Some("2.3.0"), OTHER_COMMIT, ready_with_unknown_package(0)),
        release(Some("2.2.0"), OTHER_COMMIT, ready_with_unknown_package(1)),
        release(Some("2.1.0"), OTHER_COMMIT, not_final(false)),
        release(Some("2.0.0"), OTHER_COMMIT, not_final(true)),
        release(
            Some("1.9.0"),
            OTHER_COMMIT,
            with(not_final(false), json!({"open_questions": 4})),
        ),
    ];
    serve_product(&server, product(&releases)).await;
    let dir = TempDir::new().unwrap();

    let run = gradient(&server, dir.path(), &["sbom", "list"]).assert_exit(0);
    for part in ["gateway", "next", "3 of 10", "2.5.0", "2 open questions"] {
        assert!(run.stdout.contains(part), "no {part:?} in {}", run.stdout);
    }
    for (version, state) in [
        ("2.4.0", " no open questions"),
        ("2.3.0", " incomplete, no open questions"),
        ("2.2.0", " 1 open question"),
        ("2.1.0", " incomplete, no open questions"),
        ("2.0.0", " no open questions so far"),
        ("1.9.0", " 4 open questions so far"),
    ] {
        let mut lines = run.stdout.lines();
        let line = lines.find(|line| line.contains(version)).unwrap();
        assert!(line.ends_with(state), "{line}");
        let incomplete = ["2.3.0", "2.1.0"].contains(&version);
        assert_eq!(line.contains("incomplete"), incomplete, "{line}");
    }
}

fn ready_with_unknown_package(open_questions: u32) -> Value {
    with(ready(open_questions), json!({"all_packages_known": false}))
}

async fn serve_unknown_packages(server: &MockServer, questions: &[Value]) {
    let state = ready_with_unknown_package(u32::try_from(questions.len()).unwrap());
    serve_questions(server, state, questions).await;
}

#[tokio::test]
async fn status_exits_6_when_packages_are_unknown_until_the_release_is_published() {
    let unpublished = release(Some("2.5.0"), OTHER_COMMIT, ready(0));
    let published = with(unpublished.clone(), published(2));
    let changed = with(published.clone(), json!({"changed_since_published": true}));
    for (release, code) in [(unpublished.clone(), 6), (published, 0), (changed, 6)] {
        let server = MockServer::start().await;
        serve_release(&server, release).await;
        serve_unknown_packages(&server, &[]).await;
        let dir = TempDir::new().unwrap();

        let status = ["sbom", "status", "gateway", "2.5.0"];
        let (text, json) = gradient_in_both_modes(&server, dir.path(), &status, code);
        assert!(text.stdout.contains("store path"), "{}", text.stdout);
        assert!(!text.stdout.contains(": complete"), "{}", text.stdout);
        assert_eq!(
            json.message()["release"]["state"]["all_packages_known"],
            json!(false)
        );
    }

    let server = MockServer::start().await;
    serve_release(&server, with(unpublished, json!({"state": ready(1)}))).await;
    serve_unknown_packages(&server, &[license_question()]).await;
    let dir = TempDir::new().unwrap();
    let run = gradient(&server, dir.path(), &["sbom", "status", "gateway", "2.5.0"]).assert_exit(6);
    for part in ["openssl 3.0.2", "is incomplete"] {
        assert!(run.stdout.contains(part), "{}", run.stdout);
    }
}

#[tokio::test]
async fn publish_with_unknown_packages_exits_6_with_the_reason_instead_of_questions() {
    let checkout = Checkout::new();
    let publish = ["sbom", "publish", "gateway", "2.5.0"];
    for (code, only_complete) in [
        ("publish_reason_required", false),
        ("publish_only_complete", true),
    ] {
        let server = MockServer::start().await;
        let gateway = with(
            product(&[release(Some("2.5.0"), &checkout.head, ready(0))]),
            json!({"publish_only_when_complete": only_complete}),
        );
        serve_product(&server, gateway).await;
        serve_unknown_packages(&server, &[]).await;
        let refused = refusal(409, code, "Open questions: 0.");
        answer(&server, "POST", &published_route(), refused).await;
        if !only_complete {
            Mock::given(method("POST"))
                .and(path(format!("/api/v1{}", published_route())))
                .and(body_partial_json(json!({"reason": "Release of a fix"})))
                .respond_with(success(&published_sbom(1, None)))
                .with_priority(1)
                .mount(&server)
                .await;
        }

        let (text, json) = gradient_in_both_modes(&server, checkout.path(), &publish, 6);
        let text = text.assert_error_names(&["store path"]);
        assert!(json.stdout.contains("store path"), "{}", json.stdout);
        for part in ["Open questions: 0", "Answer the open questions"] {
            assert!(!text.stderr.contains(part), "{}", text.stderr);
        }
        assert_eq!(text.stderr.contains("--allow-missing"), !only_complete);

        let allow: Vec<&str> = publish
            .into_iter()
            .chain(["--allow-missing", "Release of a fix"])
            .collect();
        let exit_code = if only_complete { 6 } else { 0 };
        gradient(&server, checkout.path(), &allow).assert_exit(exit_code);
    }
}

fn start_unanswered_post_server(server: &MockServer) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mock_server = *server.address();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.unwrap();
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") && client.read(&mut byte).unwrap() == 1 {
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap().to_lowercase();
            let Some((request_line, _)) = head.split_once("\r\n") else {
                continue;
            };
            let length = head
                .split_once("content-length: ")
                .and_then(|(_, rest)| rest.split_once("\r\n"))
                .map_or(0, |(length, _)| length.parse().unwrap());
            let mut body = vec![0; length];
            client.read_exact(&mut body).unwrap();
            let is_post = request_line.starts_with("post");
            let request_line = request_line
                .replacen("post", "POST", 1)
                .replacen("get", "GET", 1)
                .replace("http/", "HTTP/");
            let headers = head.split_once("\r\n").unwrap().1;

            let mut forwarded = TcpStream::connect(mock_server).unwrap();
            forwarded
                .write_all(format!("{request_line}\r\nconnection: close\r\n{headers}").as_bytes())
                .unwrap();
            forwarded.write_all(&body).unwrap();
            let mut answer = Vec::new();
            forwarded.read_to_end(&mut answer).unwrap();
            if !is_post {
                client.write_all(&answer).unwrap();
            }
        }
    });
    url
}

#[tokio::test]
async fn publish_reads_the_release_again_after_the_connection_ended() {
    let checkout = Checkout::new();
    let before = release(Some("2.5.0"), &checkout.head, ready(0));
    let changed = json!({"changed_since_published": true});
    let first = with(before.clone(), published(1));
    let first_changed = with(first.clone(), changed);
    let of_newer_build = with(first.clone(), json!({"evaluation": NEWER_EVALUATION}));
    let second = with(before.clone(), published(2));
    let publish = ["--json", "sbom", "publish", "gateway", "2.5.0"];
    for (before, after, number) in [
        (&before, &first, Some(1)),
        (&first_changed, &second, Some(2)),
        (&before, &before, None),
        (&before, &of_newer_build, None),
        (&first_changed, &first_changed, None),
    ] {
        let server = MockServer::start().await;
        serve_release(&server, before.clone()).await;
        let route = format!("/releases/{RELEASE}");
        answer(&server, "GET", &route, success(after)).await;
        let newest = published_sbom(number.unwrap_or(1), None);
        let documents = success(&json!([newest]));
        answer(&server, "GET", &published_route(), documents).await;
        let timeout = ResponseTemplate::new(504).set_body_string("<html>Gateway Time-out</html>");
        answer(&server, "POST", &published_route(), timeout).await;

        for url in [server.uri(), start_unanswered_post_server(&server)] {
            let run = run_gradient_with_url_text_and_env(&url, checkout.path(), &publish, &[]);
            if number.is_some() {
                assert_eq!(run.assert_exit(0).message(), newest);
            } else {
                let run = run.assert_exit(1);
                assert!(
                    run.stdout.contains("Run the same command again"),
                    "{}",
                    run.stdout
                );
            }
        }
        assert_eq!(requests(&server, "POST", &published_route()).await.len(), 2);
    }
}

#[tokio::test]
async fn an_error_of_the_server_itself_is_not_taken_for_a_lost_connection() {
    let server = MockServer::start().await;
    let checkout = Checkout::new();
    serve_release(&server, release(Some("2.5.0"), &checkout.head, ready(0))).await;
    let failed = refusal(500, "internal_error", "The signing key is damaged.");
    answer(&server, "POST", &published_route(), failed).await;

    let publish = ["sbom", "publish", "gateway", "2.5.0"];
    let run = gradient(&server, checkout.path(), &publish)
        .assert_exit(1)
        .assert_error_names(&["The signing key is damaged."]);
    assert!(!run.stderr.contains("connection"), "{}", run.stderr);
}

#[tokio::test]
async fn wait_ends_at_once_when_the_answer_is_not_tls() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.unwrap();
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            let _ = client.read(&mut [0; 4096]);
        }
    });
    let checkout = Checkout::new();
    for command in ["status", "create", "publish"] {
        let args: Vec<&str> = ["sbom", command, "gateway", "2.5.0"]
            .into_iter()
            .chain(WAIT_ONE_SECOND)
            .collect();
        run_gradient_with_url_text_and_env(&url, checkout.path(), &args, &[])
            .assert_exit(1)
            .assert_error_names(&["InvalidContentType"]);
    }
}

#[tokio::test]
async fn wait_for_next_ends_at_once_only_without_a_branch() {
    for (branch, code, part) in [(None, 1, "branch"), (Some("main"), 7, "gateway")] {
        let server = MockServer::start().await;
        let gateway = with(product(&[]), json!({"next_release_branch": branch}));
        serve_product(&server, gateway).await;
        let dir = TempDir::new().unwrap();

        let args: Vec<&str> = ["sbom", "status", "gateway", "next"]
            .into_iter()
            .chain(WAIT_ONE_SECOND)
            .collect();
        let (text, _) = gradient_in_both_modes(&server, dir.path(), &args, code);
        text.assert_error_names(&[part]);
    }
}

#[tokio::test]
async fn publish_wait_ends_at_once_when_a_newer_tag_build_replaced_the_commit() {
    let checkout = Checkout::new();
    let of_head = |id, git_ref, created_at| {
        with(
            evaluation(id, &checkout.head, "Completed", created_at),
            json!({"git_ref": git_ref}),
        )
    };
    for (evaluations, code) in [
        (vec![of_head(BUILD, "v2.5.0", "2026-12-21T10:00:00")], 1),
        (
            vec![
                of_head(BUILD, "v2.5.0", "2026-12-21T10:00:00"),
                of_head(NEWER_EVALUATION, "v2.5.0", "2026-12-23T10:00:00"),
            ],
            7,
        ),
        (vec![of_head(BUILD, "main", "2026-12-21T10:00:00")], 7),
    ] {
        let server = MockServer::start().await;
        serve_release(&server, release(Some("2.5.0"), OTHER_COMMIT, ready(0))).await;
        let of_release =
            evaluation_json(EVALUATION, OTHER_COMMIT, "Completed", "2026-12-22T10:00:00");
        let route = format!("/evals/{EVALUATION}");
        answer(&server, "GET", &route, success(&of_release)).await;
        serve_evaluations(&server, &checkout.head, &evaluations).await;

        let publish: Vec<&str> = ["sbom", "publish", "gateway", "2.5.0"]
            .into_iter()
            .chain(WAIT_ONE_SECOND)
            .collect();
        let (text, _) = gradient_in_both_modes(&server, checkout.path(), &publish, code);
        text.assert_error_names(&[OTHER_COMMIT, &checkout.head]);
    }
}

#[tokio::test]
async fn the_environment_can_shorten_the_wait_for_the_mcp_server() {
    let server = MockServer::start().await;
    serve_product(&server, product(&[])).await;
    let dir = TempDir::new().unwrap();
    let status = [
        "--json",
        "sbom",
        "status",
        "gateway",
        "2.5.0",
        "--wait",
        "--timeout",
        "8",
    ];
    let longest_wait = [("GRADIENT_WAIT_MAX_SECONDS", "1")];

    let started = Instant::now();
    let run = run_gradient_with_url_text_and_env(&server.uri(), dir.path(), &status, &longest_wait)
        .assert_exit(7);
    assert!(started.elapsed() < Duration::from_secs(8));
    for part in ["after 1 second", "Run the same command again"] {
        assert!(run.stdout.contains(part), "{}", run.stdout);
    }
}

#[tokio::test]
async fn download_keeps_the_old_sbom_when_the_signature_cannot_be_written() {
    let server = MockServer::start().await;
    serve_published_file(&server, Some("ci.example-main:c2ln")).await;
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("gateway-2.5.0.cdx.json");
    let signature_file = dir.path().join("gateway-2.5.0.cdx.json.sig");
    fs::write(&file, "old").unwrap();
    fs::create_dir(&signature_file).unwrap();

    let replace: Vec<&str> = DOWNLOAD.into_iter().chain(["--replace-existing"]).collect();
    gradient(&server, dir.path(), &replace)
        .assert_exit(1)
        .assert_error_names(&["gateway-2.5.0.cdx.json.sig"]);
    assert_eq!(fs::read(&file).unwrap(), b"old");
    let mut names: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    let expected = [
        "gateway-2.5.0.cdx.json",
        "gateway-2.5.0.cdx.json.sig",
        "home",
    ];
    assert_eq!(names, expected);
}

#[tokio::test]
async fn an_unreadable_checkout_shows_the_error_of_git() {
    let server = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    Repository::init(dir.path()).unwrap();
    let publish = ["sbom", "publish", "gateway", "2.5.0"];
    let assert_git_error = |args: &[&str], part: &str| {
        let run = gradient(&server, dir.path(), args)
            .assert_exit(2)
            .assert_error_names(&[part, "--commit"]);
        for wrong in ["No Git checkout found", "is not a commit"] {
            assert!(!run.stderr.contains(wrong), "{}", run.stderr);
        }
    };
    assert_git_error(&publish, "'HEAD' not found");

    fs::write(dir.path().join(".git/config"), "[core\n").unwrap();
    assert_git_error(&publish, "config");
    let with_commit: Vec<&str> = publish.into_iter().chain(["--commit", "1111111"]).collect();
    assert_git_error(&with_commit, "config");
}
