/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::super::tests::{sbom_files, sbom_signature_file_names, signed_sbom_files};
use super::super::{SbomUploadError, sha256_hex};
use super::*;
use crate::client::http_client_allow_loopback;
use crate::reporter::CiReporter;
use crate::reporter::gitlab::GitlabReporter;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const PROJECT: &str = "/gitlab/api/v4/projects/group%2Facme%2Finfra";
const VERSION: &str = "v1.0";

#[derive(Default)]
struct FakeGitlabState {
    package_files: Vec<(i64, String, Vec<u8>)>,
    links: BTreeMap<i64, (String, String)>,
    last_id: i64,
    calls: Vec<String>,
    refuse_upload: Option<ResponseTemplate>,
    has_no_release: bool,
    repository_not_found: bool,
}

#[derive(Clone, Default)]
struct FakeGitlab(Arc<Mutex<FakeGitlabState>>);

impl FakeGitlabState {
    fn answer(&mut self, request: &Request) -> ResponseTemplate {
        let (method, path) = (request.method.as_str(), request.url.path());
        self.calls.push(format!("{method} {path}"));
        assert_eq!(request.headers["private-token"], "s3cret");
        let path = path.strip_prefix(PROJECT).expect("a path of the project");
        let links = "/releases/v1.0/assets/links";
        let page = request.url.query_pairs().find(|(key, _)| key == "page");
        let is_first_page = page.is_none_or(|(_, page)| page == "1");
        let list = |entries: Vec<Value>| {
            let entries = if is_first_page { entries } else { Vec::new() };
            ResponseTemplate::new(200).set_body_json(entries)
        };
        if let Some(name) = path.strip_prefix("/packages/generic/sbom/v1.0/") {
            assert_eq!(method, "PUT");
            if let Some(answer) = &self.refuse_upload {
                return answer.clone();
            }
            self.last_id += 1;
            let file = (self.last_id, name.to_owned(), request.body.clone());
            self.package_files.push(file);
            return ResponseTemplate::new(201).set_body_json(json!({ "message": "201 Created" }));
        }
        if let Some(id) = path.strip_prefix(&format!("{links}/")) {
            assert_eq!(method, "DELETE");
            self.links.remove(&id.parse().expect("a link id"));
            return ResponseTemplate::new(200).set_body_json(json!({}));
        }
        match (method, path) {
            ("GET", "/releases/v1.0") => {
                if self.has_no_release {
                    return ResponseTemplate::new(404);
                }
                let page = "https://example.com/gitlab/group/acme/infra/-/releases/v1.0";
                ResponseTemplate::new(200).set_body_json(json!({ "_links": { "self": page } }))
            }
            ("GET", "") => {
                let status = if self.repository_not_found { 404 } else { 200 };
                ResponseTemplate::new(status).set_body_json(json!({ "id": 1 }))
            }
            ("GET", "/packages") if self.package_files.is_empty() => list(Vec::new()),
            ("GET", "/packages") => list(vec![
                json!({ "id": 1, "name": "sbom-old", "version": VERSION }),
                json!({ "id": 2, "name": "sbom", "version": VERSION }),
            ]),
            ("GET", "/packages/2/package_files") => list(
                (self.package_files.iter())
                    .map(|(id, name, content)| {
                        json!({ "id": id, "file_name": name, "file_sha256": sha256_hex(content) })
                    })
                    .collect(),
            ),
            ("GET", path) if path == links => list(
                (self.links.iter())
                    .map(|(id, (name, url))| json!({ "id": id, "name": name, "url": url }))
                    .collect(),
            ),
            ("POST", path) if path == links => {
                let body: Value = request.body_json().expect("a JSON body");
                let text = |key: &str| body[key].as_str().expect("a text").to_owned();
                self.last_id += 1;
                self.links
                    .insert(self.last_id, (text("name"), text("url")));
                ResponseTemplate::new(201).set_body_json(json!({ "id": self.last_id }))
            }
            _ => panic!("unexpected request {method} {path}"),
        }
    }
}

impl Respond for FakeGitlab {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        self.0.lock().unwrap().answer(request)
    }
}

impl FakeGitlab {
    async fn start(change: impl FnOnce(&mut FakeGitlabState)) -> (Self, MockServer) {
        let host = Self::default();
        change(&mut host.0.lock().unwrap());
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(host.clone())
            .mount(&server)
            .await;
        (host, server)
    }

    fn linked_files(&self, server: &MockServer) -> Vec<(String, Vec<u8>)> {
        let state = self.0.lock().unwrap();
        let package = format!("{}{PROJECT}/packages/generic/sbom/v1.0", server.uri());
        let mut files: Vec<_> = (state.links.values())
            .map(|(name, url)| {
                assert_eq!(url, &format!("{package}/{name}"));
                let newest = state.package_files.iter().rfind(|file| file.1 == *name);
                (name.clone(), newest.expect("a package file").2.clone())
            })
            .collect();
        files.sort();
        files
    }

    fn changes(&self) -> usize {
        let state = self.0.lock().unwrap();
        let is_change = |call: &&String| !call.starts_with("GET");
        state.calls.iter().filter(is_change).count()
    }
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
    let base_url = format!("{}/gitlab", server.uri());
    GitlabReporter::new(http_client_allow_loopback(), base_url, "s3cret")
        .unwrap()
        .attach_sbom_to_release("group/acme", "infra", VERSION, files, files_to_delete)
        .await
}

fn upload_error(error: &anyhow::Error) -> String {
    let error = error.downcast_ref::<SbomUploadError>();
    error.expect("an SbomUploadError").to_string()
}

#[tokio::test]
async fn uploads_both_files_to_the_release_of_the_tag() {
    let (host, server) = FakeGitlab::start(|_| {}).await;
    let files = signed_sbom_files("one");

    let page = attach(&server, &files).await.unwrap().unwrap();

    assert_eq!(
        page.as_str(),
        "https://example.com/gitlab/group/acme/infra/-/releases/v1.0"
    );
    assert_eq!(host.linked_files(&server), files);
    attach(&server, &files).await.unwrap();
    assert_eq!(host.changes(), 8, "equal files are not sent again");
}

#[tokio::test]
async fn replaces_files_of_the_same_name() {
    let (host, server) = FakeGitlab::start(|_| {}).await;
    attach(&server, &signed_sbom_files("one")).await.unwrap();
    attach(&server, &sbom_files("one")).await.unwrap();
    assert_eq!(host.linked_files(&server), signed_sbom_files("one"));
    let names = sbom_signature_file_names();
    let attached = attach_and_delete_files(&server, &sbom_files("two"), &names).await;
    attached.unwrap();
    assert_eq!(host.linked_files(&server), sbom_files("two"));
}

#[tokio::test]
async fn a_failed_upload_keeps_the_old_file() {
    let (host, server) = FakeGitlab::start(|_| {}).await;
    attach(&server, &sbom_files("one")).await.unwrap();
    host.0.lock().unwrap().refuse_upload = Some(ResponseTemplate::new(502));
    attach(&server, &sbom_files("two")).await.unwrap_err();
    assert_eq!(host.linked_files(&server), sbom_files("one"));
}

#[tokio::test]
async fn creates_no_release_when_the_tag_has_none() {
    let (host, server) = FakeGitlab::start(|state| state.has_no_release = true).await;
    assert_eq!(attach(&server, &sbom_files("one")).await.unwrap(), None);
    assert_eq!(host.changes(), 0);
}

#[tokio::test]
async fn a_repository_without_access_is_an_error() {
    let (_, server) = FakeGitlab::start(|state| {
        state.has_no_release = true;
        state.repository_not_found = true;
    })
    .await;
    let error = attach(&server, &sbom_files("one")).await.unwrap_err();
    assert!(upload_error(&error).contains("repository"), "{error}");
}

#[tokio::test]
async fn missing_permission_names_the_permission() {
    let answer = |status: u16, message: &str| {
        ResponseTemplate::new(status).set_body_json(json!({ "message": message }))
    };
    for (answer, expected) in [
        (answer(403, "403 Forbidden"), "Developer"),
        (answer(401, "401 Unauthorized"), "token"),
        (answer(404, "404 Not found"), "package registry"),
        (answer(400, "400 Bad request - File is too large"), "large"),
        (
            answer(400, "400 Bad request - Duplicate package is not allowed"),
            "Allow duplicates",
        ),
    ] {
        let (_, server) = FakeGitlab::start(|state| state.refuse_upload = Some(answer)).await;
        let error = attach(&server, &sbom_files("one")).await.unwrap_err();
        assert!(upload_error(&error).contains(expected), "{error}");
    }
}

#[test]
fn different_tags_never_share_a_package_version() {
    assert_eq!(package_version_from_tag("v1.0+2_rc-1"), "v1.0+2_rc-1");
    let versions: Vec<String> = ["app/v1.0", "app-v1.0", "app@v1.0", "app..v1.0", "app.v1.0"]
        .map(package_version_from_tag)
        .to_vec();
    for (index, version) in versions.iter().enumerate() {
        assert!(!versions[..index].contains(version), "{version}");
        assert!(!version.contains(['/', '@']) && !version.contains(".."));
    }
}
