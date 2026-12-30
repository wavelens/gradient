/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::super::tests::{
    CYCLONEDX_NAME, SPDX_NAME, content_of, sbom_files, sbom_signature_file_names, signed_sbom_files,
};
use super::super::{SbomUploadError, sha256_hex};
use super::*;
use crate::client::http_client_allow_loopback;
use crate::reporter::CiReporter;
use crate::reporter::github::GithubReporter;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const RELEASE: &str = "/api/v3/repos/acme/infra/releases";
const UPLOADS: &str = "/api/uploads/repos/acme/infra/releases/7/assets";

#[derive(Clone, Debug)]
struct StoredAsset {
    id: i64,
    name: String,
    state: &'static str,
    content: Vec<u8>,
}

#[derive(Default)]
struct FakeGithubState {
    assets: Vec<StoredAsset>,
    last_id: i64,
    calls: Vec<String>,
    refuse: Option<(&'static str, ResponseTemplate)>,
    has_no_release: bool,
    repository_not_found: bool,
    immutable: bool,
    hides_digests: bool,
}

#[derive(Clone, Default)]
struct FakeGithub(Arc<Mutex<FakeGithubState>>);

impl FakeGithubState {
    fn add(&mut self, name: &str, state: &'static str, content: &[u8]) -> Value {
        self.last_id += 1;
        let id = self.last_id;
        self.assets.push(StoredAsset {
            id,
            name: name.to_owned(),
            state,
            content: content.to_vec(),
        });
        json!({ "id": id, "name": name, "state": state })
    }

    fn is_name_taken(&self, name: &str, except: i64) -> bool {
        (self.assets.iter()).any(|asset| asset.name == name && asset.id != except)
    }

    fn answer(&mut self, request: &Request) -> ResponseTemplate {
        let (method, path) = (request.method.as_str(), request.url.path());
        self.calls.push(format!("{method} {path}"));
        assert_eq!(request.headers["authorization"], "Bearer s3cret");
        if let Some((refused, answer)) = &self.refuse
            && *refused == method
        {
            return answer.clone();
        }
        let id = path.rsplit('/').next().and_then(|id| id.parse().ok());
        let conflict = || {
            let error = json!({ "errors": [{ "code": "already_exists", "field": "name" }] });
            ResponseTemplate::new(422).set_body_json(error)
        };
        match (method, id) {
            ("GET", _) if path == format!("{RELEASE}/tags/release%2Fv1.0") => {
                if self.has_no_release {
                    return ResponseTemplate::new(404);
                }
                ResponseTemplate::new(200).set_body_json(json!({
                    "id": 7,
                    "html_url": "https://github.example.com/acme/infra/releases/tag/v1.0",
                    "upload_url": "https://attacker.example.com/upload{?name,label}",
                    "immutable": self.immutable,
                }))
            }
            ("GET", _) if path == RELEASE.trim_end_matches("/releases") => {
                let status = if self.repository_not_found { 404 } else { 200 };
                ResponseTemplate::new(status).set_body_json(json!({ "id": 1 }))
            }
            ("GET", _) if path == format!("{RELEASE}/7/assets") => {
                let digest = |asset: &StoredAsset| {
                    (!self.hides_digests).then(|| format!("sha256:{}", sha256_hex(&asset.content)))
                };
                let assets: Vec<Value> = (self.assets.iter())
                    .map(|asset| {
                        json!({ "id": asset.id, "name": asset.name, "state": asset.state, "digest": digest(asset) })
                    })
                    .collect();
                ResponseTemplate::new(200).set_body_json(assets)
            }
            ("POST", _) if path == UPLOADS => {
                let name = request.url.query_pairs().find(|(key, _)| key == "name");
                let name = name.expect("a file name").1.replace(['+', '~'], ".");
                if self.is_name_taken(&name, 0) {
                    return conflict();
                }
                let asset = self.add(&name, "uploaded", &request.body);
                ResponseTemplate::new(201).set_body_json(asset)
            }
            ("PATCH", Some(id)) => {
                let body: Value = request.body_json().expect("a JSON body");
                let name = body["name"].as_str().expect("a new name");
                let name = name.replace(['+', '~'], ".");
                if self.is_name_taken(&name, id) {
                    return conflict();
                }
                let asset = self.assets.iter_mut().find(|asset| asset.id == id);
                asset.expect("the renamed asset").name = name;
                ResponseTemplate::new(200).set_body_json(json!({}))
            }
            ("DELETE", Some(id)) => {
                self.assets.retain(|asset| asset.id != id);
                ResponseTemplate::new(204)
            }
            _ => panic!("unexpected request {method} {path}"),
        }
    }
}

impl Respond for FakeGithub {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        self.0.lock().unwrap().answer(request)
    }
}

impl FakeGithub {
    async fn start(change: impl FnOnce(&mut FakeGithubState)) -> (Self, MockServer) {
        let host = Self::default();
        change(&mut host.0.lock().unwrap());
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(host.clone())
            .mount(&server)
            .await;
        (host, server)
    }

    fn names_and_contents(&self) -> Vec<(String, Vec<u8>)> {
        let state = self.0.lock().unwrap();
        let mut files: Vec<_> = (state.assets.iter())
            .map(|asset| (asset.name.clone(), asset.content.clone()))
            .collect();
        files.sort();
        files
    }

    fn changes(&self) -> Vec<String> {
        let state = self.0.lock().unwrap();
        (state.calls.iter())
            .filter(|call| !call.starts_with("GET"))
            .cloned()
            .collect()
    }

    fn accept_all(&self) {
        self.0.lock().unwrap().refuse = None;
    }
}

fn reporter(server: &MockServer) -> GithubReporter {
    let base_url = format!("{}/api/v3", server.uri());
    GithubReporter::new(http_client_allow_loopback(), base_url, "s3cret").unwrap()
}

async fn attach(
    server: &MockServer,
    files: &[(String, Vec<u8>)],
) -> anyhow::Result<Option<url::Url>> {
    attach_and_delete_files(server, files, &[]).await
}

async fn attach_and_delete_files(
    server: &MockServer,
    files: &[(String, Vec<u8>)],
    files_to_delete: &[String],
) -> anyhow::Result<Option<url::Url>> {
    reporter(server)
        .attach_sbom_to_release("acme", "infra", "release/v1.0", files, files_to_delete)
        .await
}

fn upload_error(error: &anyhow::Error) -> String {
    let error = error.downcast_ref::<SbomUploadError>();
    error.expect("an SbomUploadError").to_string()
}

#[tokio::test]
async fn uploads_both_files_to_the_release_of_the_tag() {
    let (host, server) = FakeGithub::start(|_| {}).await;
    let files = signed_sbom_files("one");

    let page = attach(&server, &files).await.unwrap().unwrap();

    assert_eq!(
        page.as_str(),
        "https://github.example.com/acme/infra/releases/tag/v1.0"
    );
    assert_eq!(host.names_and_contents(), files);
    attach(&server, &files).await.unwrap();
    assert_eq!(host.changes().len(), 4, "equal files are not sent again");
}

#[tokio::test]
async fn replaces_files_of_the_same_name() {
    for hides_digests in [false, true] {
        let (host, server) = FakeGithub::start(|state| {
            state.hides_digests = hides_digests;
            state.add("notes.txt", "uploaded", b"kept");
        })
        .await;
        attach(&server, &sbom_files("one")).await.unwrap();
        attach(&server, &sbom_files("two")).await.unwrap();

        let mut expected = sbom_files("two");
        expected.push(("notes.txt".into(), b"kept".to_vec()));
        assert_eq!(host.names_and_contents(), expected);
        let changes = host.changes();
        let steps: Vec<&str> = changes[2..5]
            .iter()
            .map(|call| call.split(' ').next().unwrap())
            .collect();
        assert_eq!(steps, ["POST", "DELETE", "PATCH"]);
    }
}

#[tokio::test]
async fn a_failed_upload_keeps_the_old_file() {
    for refused in ["POST", "DELETE", "PATCH"] {
        let (host, server) = FakeGithub::start(|_| {}).await;
        attach(&server, &sbom_files("one")).await.unwrap();
        host.0.lock().unwrap().refuse = Some((refused, ResponseTemplate::new(502)));

        attach(&server, &sbom_files("two")).await.unwrap_err();
        if refused != "PATCH" {
            let content = content_of(&host.names_and_contents(), CYCLONEDX_NAME);
            assert_eq!(content, content_of(&sbom_files("one"), CYCLONEDX_NAME));
        }
        host.accept_all();

        attach(&server, &sbom_files("two")).await.unwrap();
        assert_eq!(host.names_and_contents(), sbom_files("two"), "{refused}");
    }
}

#[tokio::test]
async fn an_interrupted_upload_gets_replaced() {
    let (host, server) = FakeGithub::start(|state| {
        state.add(SPDX_NAME, "starter", b"");
        state.add(&format!("uploading-{SPDX_NAME}"), "starter", b"");
    })
    .await;
    attach(&server, &sbom_files("one")).await.unwrap();
    assert_eq!(host.names_and_contents(), sbom_files("one"));
}

#[tokio::test]
async fn a_name_changed_by_github_is_found_again() {
    let (host, server) = FakeGithub::start(|_| {}).await;
    let file = |content: &[u8]| vec![("app-1.0+2~3.cdx.json".to_owned(), content.to_vec())];
    attach(&server, &file(b"one")).await.unwrap();
    attach(&server, &file(b"two")).await.unwrap();
    assert_eq!(
        host.names_and_contents(),
        [("app-1.0.2.3.cdx.json".to_owned(), b"two".to_vec())]
    );
}

#[tokio::test]
async fn only_the_named_signatures_are_deleted() {
    let (host, server) = FakeGithub::start(|_| {}).await;
    attach(&server, &signed_sbom_files("one")).await.unwrap();
    attach(&server, &sbom_files("one")).await.unwrap();
    assert_eq!(host.names_and_contents(), signed_sbom_files("one"));

    let names = sbom_signature_file_names();
    let attached = attach_and_delete_files(&server, &sbom_files("two"), &names).await;
    attached.unwrap();
    assert_eq!(host.names_and_contents(), sbom_files("two"));
}

#[tokio::test]
async fn creates_no_release_when_the_tag_has_none() {
    let (host, server) = FakeGithub::start(|state| state.has_no_release = true).await;
    assert_eq!(attach(&server, &sbom_files("one")).await.unwrap(), None);
    assert!(host.changes().is_empty());
}

#[tokio::test]
async fn a_repository_without_access_is_an_error() {
    let (host, server) = FakeGithub::start(|state| {
        state.has_no_release = true;
        state.repository_not_found = true;
    })
    .await;
    let error = attach(&server, &sbom_files("one")).await.unwrap_err();
    assert!(upload_error(&error).contains("repository"), "{error}");
    assert!(host.changes().is_empty());
}

#[tokio::test]
async fn missing_permission_names_the_permission() {
    for status in [403, 404] {
        let body = json!({ "message": "Resource not accessible by integration" });
        let answer = ResponseTemplate::new(status).set_body_json(body);
        let (_, server) = FakeGithub::start(|state| state.refuse = Some(("POST", answer))).await;
        let error = attach(&server, &sbom_files("one")).await.unwrap_err();
        let text = upload_error(&error);
        assert!(text.contains("Contents: write"), "{text}");
        let names_a_deleted_release = text.contains("release was deleted");
        assert_eq!(names_a_deleted_release, status == 404, "{text}");
        assert!(!format!("{error:#}").contains("s3cret"), "{error:#}");
        let host_error = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<HostError>());
        let answer = host_error.expect("the answer of the host").status();
        assert_eq!(answer.map(|answer| answer.as_u16()), Some(status));
    }
}

#[tokio::test]
async fn an_immutable_release_stays_unchanged() {
    let (host, server) = FakeGithub::start(|state| state.immutable = true).await;
    let error = attach(&server, &sbom_files("one")).await.unwrap_err();
    assert!(upload_error(&error).contains("immutable"), "{error}");
    assert!(host.changes().is_empty());
}

#[test]
fn uploads_go_to_the_upload_address_of_the_configured_host() {
    for (api, uploads) in [
        ("https://api.github.com", "https://uploads.github.com"),
        ("https://api.acme.ghe.com", "https://uploads.acme.ghe.com"),
        (
            "https://git.example.com/api/v3",
            "https://git.example.com/api/uploads",
        ),
        (
            "https://example.com/github/api/v3",
            "https://example.com/github/api/uploads",
        ),
        ("https://api.example.com", "https://api.example.com"),
    ] {
        let api = api.parse().unwrap();
        assert_eq!(uploads_base_url(&api).as_str(), uploads);
    }
}
