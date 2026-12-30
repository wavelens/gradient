/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::super::tests::{sbom_files, sbom_signature_file_names, signed_sbom_files};
use super::super::{SbomUploadError, sha256_hex};
use crate::client::http_client_allow_loopback;
use crate::reporter::CiReporter;
use crate::reporter::gitea::GiteaReporter;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const RELEASE: &str = "/git/api/v1/repos/acme/infra/releases";

#[derive(Default)]
struct FakeGiteaState {
    attachments: Vec<(i64, String, Vec<u8>)>,
    last_id: i64,
    calls: Vec<String>,
    refuse_upload: Option<ResponseTemplate>,
    other_upload: Option<(String, Vec<u8>)>,
    has_no_release: bool,
    repository_not_found: bool,
    draft: bool,
    hides_digests: bool,
}

#[derive(Clone, Default)]
struct FakeGitea(Arc<Mutex<FakeGiteaState>>);

fn multipart_content(request: &Request) -> Vec<u8> {
    let body = String::from_utf8(request.body.clone()).expect("a text body");
    assert!(body.contains("name=\"attachment\""), "{body}");
    let (_, content) = body.split_once("\r\n\r\n").expect("a multipart header");
    let (content, _) = content.split_once("\r\n--").expect("a multipart end");
    content.as_bytes().to_vec()
}

impl FakeGiteaState {
    fn add(&mut self, name: String, content: Vec<u8>) -> i64 {
        self.last_id += 1;
        self.attachments.push((self.last_id, name, content));
        self.last_id
    }

    fn answer(&mut self, request: &Request) -> ResponseTemplate {
        let (method, path) = (request.method.as_str(), request.url.path());
        self.calls.push(format!("{method} {path}"));
        assert_eq!(request.headers["authorization"], "token s3cret");
        let assets = format!("{RELEASE}/7/assets");
        match method {
            "GET" if path == format!("{RELEASE}/tags/release%2Fv1.0") => {
                if self.has_no_release {
                    return ResponseTemplate::new(404);
                }
                ResponseTemplate::new(200).set_body_json(json!({
                    "id": 7,
                    "draft": self.draft,
                    "html_url": "https://example.com/git/acme/infra/releases/tag/v1.0",
                }))
            }
            "GET" if path == RELEASE.trim_end_matches("/releases") => {
                let status = if self.repository_not_found { 404 } else { 200 };
                ResponseTemplate::new(status).set_body_json(json!({ "id": 1 }))
            }
            "GET" if path == assets => {
                let attachments: Vec<Value> = (self.attachments.iter())
                    .map(|(id, name, content)| {
                        let mut attachment = json!({ "id": id, "name": name });
                        if !self.hides_digests {
                            attachment["digest"] = format!("sha256:{}", sha256_hex(content)).into();
                        }
                        attachment
                    })
                    .collect();
                ResponseTemplate::new(200).set_body_json(attachments)
            }
            "POST" if path == assets => {
                if let Some(answer) = &self.refuse_upload {
                    return answer.clone();
                }
                let name = request.url.query_pairs().find(|(key, _)| key == "name");
                let name = name.expect("a file name").1.into_owned();
                let id = self.add(name, multipart_content(request));
                if let Some((name, content)) = self.other_upload.take() {
                    self.add(name, content);
                }
                ResponseTemplate::new(201).set_body_json(json!({ "id": id }))
            }
            "DELETE" => {
                let id = path.strip_prefix(&format!("{assets}/")).expect("an id");
                self.attachments.retain(|(kept, ..)| kept.to_string() != id);
                ResponseTemplate::new(204)
            }
            _ => panic!("unexpected request {method} {path}"),
        }
    }
}

impl Respond for FakeGitea {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        self.0.lock().unwrap().answer(request)
    }
}

impl FakeGitea {
    async fn start(change: impl FnOnce(&mut FakeGiteaState)) -> (Self, MockServer) {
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
        let mut files: Vec<_> = (state.attachments.iter())
            .map(|(_, name, content)| (name.clone(), content.clone()))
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
    let base_url = format!("{}/git/", server.uri());
    GiteaReporter::new(http_client_allow_loopback(), base_url, "s3cret")
        .unwrap()
        .attach_sbom_to_release("acme", "infra", "release/v1.0", files, files_to_delete)
        .await
}

fn upload_error(error: &anyhow::Error) -> String {
    let error = error.downcast_ref::<SbomUploadError>();
    error.expect("an SbomUploadError").to_string()
}

#[tokio::test]
async fn uploads_both_files_to_the_release_of_the_tag() {
    let (host, server) = FakeGitea::start(|_| {}).await;
    let files = signed_sbom_files("one");

    let page = attach(&server, &files).await.unwrap().unwrap();

    assert_eq!(
        page.as_str(),
        "https://example.com/git/acme/infra/releases/tag/v1.0"
    );
    assert_eq!(host.names_and_contents(), files);
    attach(&server, &files).await.unwrap();
    assert_eq!(host.changes().len(), 4, "equal files are not sent again");
}

#[tokio::test]
async fn replaces_files_of_the_same_name() {
    for hides_digests in [false, true] {
        let (host, server) = FakeGitea::start(|state| {
            state.hides_digests = hides_digests;
            state.add("notes.txt".into(), b"kept".to_vec());
        })
        .await;
        attach(&server, &signed_sbom_files("one")).await.unwrap();
        let names = sbom_signature_file_names();
        let attached = attach_and_delete_files(&server, &sbom_files("two"), &names).await;
        attached.unwrap();

        let mut expected = sbom_files("two");
        expected.push(("notes.txt".into(), b"kept".to_vec()));
        assert_eq!(host.names_and_contents(), expected);
        assert!(host.changes()[4].starts_with("POST"), "upload comes first");
    }
}

#[tokio::test]
async fn signatures_stay_without_an_order_to_delete_them() {
    let (host, server) = FakeGitea::start(|_| {}).await;
    attach(&server, &signed_sbom_files("one")).await.unwrap();
    attach(&server, &sbom_files("one")).await.unwrap();
    assert_eq!(host.names_and_contents(), signed_sbom_files("one"));
}

#[tokio::test]
async fn a_failed_upload_keeps_the_old_file() {
    let (host, server) = FakeGitea::start(|_| {}).await;
    attach(&server, &sbom_files("one")).await.unwrap();
    host.0.lock().unwrap().refuse_upload = Some(ResponseTemplate::new(502));
    attach(&server, &sbom_files("two")).await.unwrap_err();
    assert_eq!(host.names_and_contents(), sbom_files("one"));
}

#[tokio::test]
async fn a_newer_upload_at_the_same_time_leaves_one_file() {
    let [first, second] = <[_; 2]>::try_from(sbom_files("one")).unwrap();
    let newer = (first.0.clone(), b"newer".to_vec());
    let other_upload = Some(newer.clone());
    let (host, server) = FakeGitea::start(|state| state.other_upload = other_upload).await;
    attach(&server, &[first, second.clone()]).await.unwrap();
    assert_eq!(host.names_and_contents(), [newer, second]);
}

#[tokio::test]
async fn creates_no_release_when_the_tag_has_none() {
    for draft in [false, true] {
        let (host, server) = FakeGitea::start(|state| {
            state.draft = draft;
            state.has_no_release = !draft;
        })
        .await;
        assert_eq!(attach(&server, &sbom_files("one")).await.unwrap(), None);
        assert!(host.changes().is_empty());
    }
}

#[tokio::test]
async fn a_repository_without_access_is_an_error() {
    let (_, server) = FakeGitea::start(|state| {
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
        (answer(403, "token scope"), "write:repository"),
        (answer(401, "token is required"), "token"),
        (answer(413, "too large"), "too large"),
        (answer(400, "This file cannot be uploaded"), "file type"),
        (answer(404, "attachment is not enabled"), "turned off"),
    ] {
        let (_, server) = FakeGitea::start(|state| state.refuse_upload = Some(answer)).await;
        let error = attach(&server, &sbom_files("one")).await.unwrap_err();
        assert!(upload_error(&error).contains(expected), "{error}");
        assert!(!format!("{error:#}").contains("token s3cret"), "{error:#}");
    }
}
