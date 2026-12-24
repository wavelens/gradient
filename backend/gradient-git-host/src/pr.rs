/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::client::{HostClient, HostError};
use anyhow::Result;
use base64::Engine as _;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitFile {
    pub path: String,
    pub contents: Vec<u8>,
    pub executable: bool,
}

impl CommitFile {
    pub fn file_mode(&self) -> git2::FileMode {
        if self.executable {
            git2::FileMode::BlobExecutable
        } else {
            git2::FileMode::Blob
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitIdent {
    pub name: String,
    pub email: String,
}

impl CommitIdent {
    pub fn gradient_bot(base_url: &str) -> Self {
        Self {
            name: "Gradient".to_owned(),
            email: format!("gradient@users.noreply.{}", host_of(base_url)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchCommit {
    pub message: String,
    pub author: Option<CommitIdent>,
    pub files: Vec<CommitFile>,
    pub parent_commit: String,
}

fn host_of(base_url: &str) -> &str {
    let after_scheme = base_url.split_once("://").map_or(base_url, |(_, r)| r);
    let host = after_scheme.split('/').next().unwrap_or(after_scheme);
    host.split(':').next().unwrap_or(host)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrRef {
    pub number: i64,
    pub url: Option<String>,
}

#[derive(Deserialize)]
struct PullHead {
    r#ref: String,
    repo: Option<PullHeadRepository>,
}

#[derive(Deserialize)]
struct PullHeadRepository {
    full_name: String,
}

impl PullHead {
    fn is_branch_of(&self, owner: &str, repo: &str, branch: &str) -> bool {
        self.r#ref == branch
            && self.repo.as_ref().is_some_and(|head| {
                head.full_name
                    .eq_ignore_ascii_case(&format!("{owner}/{repo}"))
            })
    }
}

fn percent_encode_branch_name_path_segments(branch: &str) -> String {
    branch
        .split('/')
        .map(|segment| url::form_urlencoded::byte_serialize(segment.as_bytes()).collect())
        .collect::<Vec<String>>()
        .join("/")
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod ident_tests {
    use super::CommitIdent;

    #[test]
    fn gradient_bot_strips_scheme_port_and_path() {
        let id = CommitIdent::gradient_bot("https://git.example.com:3000/sub");
        assert_eq!(id.email, "gradient@users.noreply.git.example.com");
    }
}

#[cfg(test)]
mod create_refused_tests {
    use super::{PrRef, Result, gitea, github, gitlab};
    use crate::client::{HostClient, http_client_allow_loopback};
    use wiremock::http::Method;
    use wiremock::matchers::{any, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const HOSTS: [&str; 3] = ["github", "gitea", "gitlab"];

    async fn open_or_update_pr(host: &str, server: &MockServer) -> Result<PrRef> {
        let http = http_client_allow_loopback();
        let url = server.uri().parse().expect("base url");
        let (owner, repo, head, base) = ("acme", "infra", "gradient/update", "main");
        match host {
            "github" => {
                let client = HostClient::github(http, url, "tok");
                github::open_or_update_pr(&client, owner, repo, head, base, "title", "body").await
            }
            "gitea" => {
                let client = HostClient::gitea(http, url, "tok");
                gitea::open_or_update_pr(&client, owner, repo, head, base, "title", "body").await
            }
            _ => {
                let client = HostClient::gitlab(http, url, "tok");
                gitlab::open_or_update_pr(&client, owner, repo, head, base, "title", "body").await
            }
        }
    }

    async fn server_that_refuses_create(status: u16) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn concurrent_create_conflict_updates_pr() {
        for host in HOSTS {
            for status in [409, 422] {
                let server = server_that_refuses_create(status).await;
                Mock::given(method("GET"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                            "number": 7,
                            "iid": 7,
                            "source_project_id": 1,
                            "target_project_id": 1,
                            "head": {
                                "ref": "gradient/update",
                                "repo": { "full_name": "acme/infra" },
                            },
                        }])),
                    )
                    .mount(&server)
                    .await;
                Mock::given(any())
                    .respond_with(ResponseTemplate::new(200))
                    .mount(&server)
                    .await;

                let updated = open_or_update_pr(host, &server)
                    .await
                    .unwrap_or_else(|e| panic!("{host} {status}: {e:#}"));

                assert_eq!(updated.number, 7, "{host} {status}");
                let requests = server.received_requests().await.expect("recorded requests");
                let edited = requests.last().expect("edit request");
                assert!(
                    matches!(edited.method, Method::PATCH | Method::PUT),
                    "{host} {status}"
                );
                assert!(edited.url.path().ends_with("/7"), "{host} {status}");
                let body: serde_json::Value = edited.body_json().expect("json body");
                assert_eq!(body["title"], "title", "{host} {status}");
            }
        }
    }

    #[tokio::test]
    async fn create_error_when_pr_missing() {
        for host in HOSTS {
            let server = server_that_refuses_create(422).await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
                .mount(&server)
                .await;

            let error = open_or_update_pr(host, &server)
                .await
                .expect_err("create refused");

            let status = error
                .downcast_ref::<crate::client::HostError>()
                .and_then(crate::client::HostError::status);
            assert_eq!(status.map(|s| s.as_u16()), Some(422), "{host}");
        }
    }
}

pub(crate) mod github {
    use super::*;

    pub async fn upsert_branch(
        client: &HostClient,
        owner: &str,
        repo: &str,
        branch: &str,
        commit: &super::BranchCommit,
    ) -> Result<String> {
        let gh = client.with_user_agent("gradient");

        let parent: CommitObject = gh
            .get_json(&format!(
                "/repos/{owner}/{repo}/git/commits/{}",
                commit.parent_commit
            ))
            .await?;

        let mut tree = Vec::with_capacity(commit.files.len());
        for file in &commit.files {
            let blob: Sha = gh
                .post_json(
                    &format!("/repos/{owner}/{repo}/git/blobs"),
                    &BlobReq {
                        content: b64(&file.contents),
                        encoding: "base64",
                    },
                )
                .await?;
            tree.push(TreeEntry {
                path: file.path.clone(),
                mode: format!("{:o}", i32::from(file.file_mode())),
                r#type: "blob",
                sha: blob.sha,
            });
        }

        let new_tree: Sha = gh
            .post_json(
                &format!("/repos/{owner}/{repo}/git/trees"),
                &TreeReq {
                    base_tree: parent.tree.sha,
                    tree,
                },
            )
            .await?;

        // An omitted author is letting GitHub attribute the commit to the App bot and sign it
        // verified.
        let ident = commit.author.as_ref().map(|a| Ident {
            name: &a.name,
            email: &a.email,
        });
        let new_commit: Sha = gh
            .post_json(
                &format!("/repos/{owner}/{repo}/git/commits"),
                &CommitReq {
                    message: &commit.message,
                    tree: new_tree.sha,
                    parents: vec![commit.parent_commit.clone()],
                    author: ident,
                    committer: ident,
                },
            )
            .await?;

        let updated = gh
            .patch(
                &format!(
                    "/repos/{owner}/{repo}/git/refs/heads/{}",
                    percent_encode_branch_name_path_segments(branch)
                ),
                &UpdateRefReq {
                    sha: &new_commit.sha,
                    force: true,
                },
            )
            .await;
        match updated {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.status(),
                    Some(
                        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::UNPROCESSABLE_ENTITY
                    )
                ) =>
            {
                gh.post(
                    &format!("/repos/{owner}/{repo}/git/refs"),
                    &CreateRefReq {
                        r#ref: format!("refs/heads/{branch}"),
                        sha: &new_commit.sha,
                    },
                )
                .await?;
            }
            Err(e) => return Err(e.into()),
        }

        Ok(new_commit.sha)
    }

    pub async fn find_open_pr_for_branch(
        client: &HostClient,
        owner: &str,
        repo: &str,
        head: &str,
    ) -> Result<Option<super::PrRef>> {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("state", "open")
            .append_pair("head", &format!("{owner}:{head}"))
            .finish();
        let open: Vec<PullObject> = client
            .with_user_agent("gradient")
            .get_json(&format!("/repos/{owner}/{repo}/pulls?{query}"))
            .await?;
        Ok(open
            .into_iter()
            .find(|pr| {
                pr.head
                    .as_ref()
                    .is_some_and(|pr_head| pr_head.is_branch_of(owner, repo, head))
            })
            .map(|pr| super::PrRef {
                number: pr.number,
                url: pr.html_url,
            }))
    }

    pub async fn open_or_update_pr(
        client: &HostClient,
        owner: &str,
        repo: &str,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<super::PrRef> {
        let gh = client.with_user_agent("gradient");
        let open = match find_open_pr_for_branch(client, owner, repo, head).await? {
            Some(open) => open,
            None => {
                let created: Result<PullObject, HostError> = gh
                    .post_json(
                        &format!("/repos/{owner}/{repo}/pulls"),
                        &CreatePullReq {
                            title,
                            head,
                            base,
                            body,
                        },
                    )
                    .await;
                match created {
                    Ok(created) => {
                        return Ok(super::PrRef {
                            number: created.number,
                            url: created.html_url,
                        });
                    }
                    Err(e) if e.pull_request_may_exist() => {
                        find_open_pr_for_branch(client, owner, repo, head)
                            .await?
                            .ok_or(e)?
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        };
        gh.patch(
            &format!("/repos/{owner}/{repo}/pulls/{}", open.number),
            &UpdatePullReq { title, body },
        )
        .await?;

        Ok(open)
    }

    pub async fn default_branch(client: &HostClient, owner: &str, repo: &str) -> Result<String> {
        let repo_info: RepoInfo = client
            .with_user_agent("gradient")
            .get_json(&format!("/repos/{owner}/{repo}"))
            .await?;

        Ok(repo_info.default_branch)
    }

    #[derive(Deserialize)]
    struct RepoInfo {
        default_branch: String,
    }
    #[derive(Deserialize)]
    struct CommitObject {
        tree: Sha,
    }
    #[derive(Deserialize)]
    struct Sha {
        sha: String,
    }
    #[derive(Deserialize)]
    struct PullObject {
        number: i64,
        html_url: Option<String>,
        head: Option<PullHead>,
    }
    #[derive(Serialize)]
    struct BlobReq {
        content: String,
        encoding: &'static str,
    }
    #[derive(Serialize)]
    struct TreeEntry {
        path: String,
        mode: String,
        r#type: &'static str,
        sha: String,
    }
    #[derive(Serialize)]
    struct TreeReq {
        base_tree: String,
        tree: Vec<TreeEntry>,
    }
    #[derive(Serialize, Clone, Copy)]
    struct Ident<'a> {
        name: &'a str,
        email: &'a str,
    }
    #[derive(Serialize)]
    struct CommitReq<'a> {
        message: &'a str,
        tree: String,
        parents: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        author: Option<Ident<'a>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        committer: Option<Ident<'a>>,
    }
    #[derive(Serialize)]
    struct UpdateRefReq<'a> {
        sha: &'a str,
        force: bool,
    }
    #[derive(Serialize)]
    struct CreateRefReq<'a> {
        r#ref: String,
        sha: &'a str,
    }
    #[derive(Serialize)]
    struct CreatePullReq<'a> {
        title: &'a str,
        head: &'a str,
        base: &'a str,
        body: &'a str,
    }
    #[derive(Serialize)]
    struct UpdatePullReq<'a> {
        title: &'a str,
        body: &'a str,
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::client::http_client_allow_loopback;
        use wiremock::matchers::{any, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        #[tokio::test]
        async fn upsert_branch_commits_on_the_given_parent_and_keeps_executable_files() {
            let server = MockServer::start().await;
            Mock::given(any())
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "tree": { "sha": "tree" },
                    "sha": "new",
                })))
                .mount(&server)
                .await;
            let client = HostClient::github(
                http_client_allow_loopback(),
                server.uri().parse().expect("base url"),
                "tok",
            );
            let file = |path: &str, executable| crate::CommitFile {
                path: path.into(),
                contents: Vec::new(),
                executable,
            };
            let commit = super::super::BranchCommit {
                message: "update".into(),
                author: None,
                files: vec![file("run.sh", true), file("README", false)],
                parent_commit: "parent".into(),
            };

            upsert_branch(&client, "acme", "infra", "gradient/update", &commit)
                .await
                .expect("branch updated");

            let requests = server.received_requests().await.expect("recorded requests");
            let body = |path: &str| {
                requests
                    .iter()
                    .find(|request| request.url.path() == format!("/repos/acme/infra/git/{path}"))
                    .map(|request| request.body_json::<serde_json::Value>().expect("json body"))
                    .expect("request")
            };
            assert_eq!(
                requests[0].url.path(),
                "/repos/acme/infra/git/commits/parent"
            );
            assert_eq!(body("trees")["tree"][0]["mode"], "100755");
            assert_eq!(body("trees")["tree"][1]["mode"], "100644");
            assert_eq!(body("commits")["parents"], serde_json::json!(["parent"]));
        }

        #[tokio::test]
        async fn a_pull_request_from_a_fork_with_the_same_branch_name_is_not_found() {
            let pull = |number: i64, repository: &str| {
                serde_json::json!({
                    "number": number,
                    "head": { "ref": "gradient/update", "repo": { "full_name": repository } },
                })
            };
            for (listed, expected) in [
                (vec![pull(1, "acme/infra-fork")], None),
                (
                    vec![pull(1, "acme/infra-fork"), pull(2, "Acme/Infra")],
                    Some(2),
                ),
            ] {
                let server = MockServer::start().await;
                Mock::given(method("GET"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(listed))
                    .mount(&server)
                    .await;
                let client = HostClient::github(
                    http_client_allow_loopback(),
                    server.uri().parse().expect("base url"),
                    "tok",
                );

                let found = find_open_pr_for_branch(&client, "acme", "infra", "gradient/update")
                    .await
                    .expect("pull requests listed");

                assert_eq!(found.map(|pr| pr.number), expected);
            }
        }

        #[tokio::test]
        async fn upsert_branch_percent_encodes_each_head_branch_path_segment_in_ref_patch_and_returns_new_commit_sha()
         {
            for (branch, ref_path) in [
                ("fix#12", "/repos/acme/infra/git/refs/heads/fix%2312"),
                (
                    "update/nixpkgs",
                    "/repos/acme/infra/git/refs/heads/update/nixpkgs",
                ),
            ] {
                let server = MockServer::start().await;
                Mock::given(any())
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "tree": { "sha": "tree" },
                        "sha": "new",
                    })))
                    .mount(&server)
                    .await;
                let client = HostClient::github(
                    http_client_allow_loopback(),
                    server.uri().parse().expect("base url"),
                    "tok",
                );
                let commit = super::super::BranchCommit {
                    message: "update".into(),
                    author: None,
                    files: Vec::new(),
                    parent_commit: "parent".into(),
                };

                let head = upsert_branch(&client, "acme", "infra", branch, &commit)
                    .await
                    .expect("branch updated");

                assert_eq!(head, "new", "{branch}");
                let requests = server.received_requests().await.expect("recorded requests");
                let patched: Vec<&str> = requests
                    .iter()
                    .filter(|request| request.method == wiremock::http::Method::PATCH)
                    .map(|request| request.url.path())
                    .collect();
                assert_eq!(patched, [ref_path], "{branch}");
            }
        }

        #[tokio::test]
        async fn open_or_update_pr_lists_open_pull_requests_with_form_urlencoded_owner_branch_head_query()
         {
            for (head, query) in [
                ("a&b", "state=open&head=acme%3Aa%26b"),
                ("update/nixpkgs", "state=open&head=acme%3Aupdate%2Fnixpkgs"),
            ] {
                let server = MockServer::start().await;
                Mock::given(method("GET"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
                    .mount(&server)
                    .await;
                Mock::given(method("POST"))
                    .respond_with(
                        ResponseTemplate::new(201)
                            .set_body_json(serde_json::json!({ "number": 1 })),
                    )
                    .mount(&server)
                    .await;
                let client = HostClient::github(
                    http_client_allow_loopback(),
                    server.uri().parse().expect("base url"),
                    "tok",
                );

                let opened =
                    open_or_update_pr(&client, "acme", "infra", head, "main", "title", "body")
                        .await
                        .expect("pull request opened");

                assert_eq!(opened.number, 1, "{head}");
                let requests = server.received_requests().await.expect("recorded requests");
                assert_eq!(requests[0].url.path(), "/repos/acme/infra/pulls", "{head}");
                assert_eq!(requests[0].url.query(), Some(query), "{head}");
            }
        }
    }
}

pub(crate) mod gitea {
    use super::*;

    const OPEN_PULL_REQUESTS_PER_PAGE: usize = 50;
    const MAX_OPEN_PULL_REQUEST_PAGES: usize = 100;

    pub async fn find_open_pr_for_branch(
        client: &HostClient,
        owner: &str,
        repo: &str,
        head: &str,
    ) -> Result<Option<super::PrRef>> {
        for page in 1..=MAX_OPEN_PULL_REQUEST_PAGES {
            let open: Vec<Pull> = client
                .get_json(&format!(
                    "/repos/{owner}/{repo}/pulls?state=open&page={page}&limit={OPEN_PULL_REQUESTS_PER_PAGE}"
                ))
                .await?;
            if open.is_empty() {
                break;
            }
            let found = open.into_iter().find(|pr| {
                pr.head
                    .as_ref()
                    .is_some_and(|pr_head| pr_head.is_branch_of(owner, repo, head))
            });
            if let Some(pr) = found {
                return Ok(Some(super::PrRef {
                    number: pr.number,
                    url: pr.html_url,
                }));
            }
        }
        Ok(None)
    }

    pub async fn open_or_update_pr(
        client: &HostClient,
        owner: &str,
        repo: &str,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<super::PrRef> {
        let open = match find_open_pr_for_branch(client, owner, repo, head).await? {
            Some(open) => open,
            None => {
                let created: Result<Pull, HostError> = client
                    .post_json(
                        &format!("/repos/{owner}/{repo}/pulls"),
                        &CreatePull {
                            head,
                            base,
                            title,
                            body,
                        },
                    )
                    .await;
                match created {
                    Ok(created) => {
                        return Ok(super::PrRef {
                            number: created.number,
                            url: created.html_url,
                        });
                    }
                    Err(e) if e.pull_request_may_exist() => {
                        find_open_pr_for_branch(client, owner, repo, head)
                            .await?
                            .ok_or(e)?
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        };
        client
            .patch(
                &format!("/repos/{owner}/{repo}/pulls/{}", open.number),
                &EditPull { title, body },
            )
            .await?;

        Ok(open)
    }

    pub async fn default_branch(client: &HostClient, owner: &str, repo: &str) -> Result<String> {
        let info: RepoInfo = client.get_json(&format!("/repos/{owner}/{repo}")).await?;

        Ok(info.default_branch)
    }

    pub async fn authenticated_user(client: &HostClient) -> Result<super::CommitIdent> {
        let user: User = client.get_json("/user").await?;
        let name = Some(user.full_name)
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(user.login.clone());
        let email = user
            .email
            .filter(|e| !e.trim().is_empty())
            .unwrap_or_else(|| {
                format!(
                    "{}@users.noreply.{}",
                    user.login,
                    super::host_of(client.base_url())
                )
            });

        Ok(super::CommitIdent { name, email })
    }

    #[derive(Deserialize)]
    struct RepoInfo {
        default_branch: String,
    }
    #[derive(Deserialize)]
    struct User {
        login: String,
        #[serde(default)]
        full_name: String,
        email: Option<String>,
    }
    #[derive(Deserialize)]
    struct Pull {
        number: i64,
        html_url: Option<String>,
        head: Option<PullHead>,
    }
    #[derive(Serialize)]
    struct CreatePull<'a> {
        head: &'a str,
        base: &'a str,
        title: &'a str,
        body: &'a str,
    }
    #[derive(Serialize)]
    struct EditPull<'a> {
        title: &'a str,
        body: &'a str,
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::client::http_client_allow_loopback;
        use wiremock::matchers::{method, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        #[tokio::test]
        async fn an_own_pull_request_on_a_later_page_is_edited_and_one_from_a_fork_is_not() {
            let server = MockServer::start().await;
            for (page, repository) in [("1", "outsider/infra"), ("2", "acme/infra")] {
                Mock::given(method("GET"))
                    .and(query_param("page", page))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                            "number": page.parse::<i64>().expect("number"),
                            "head": {
                                "ref": "gradient/update",
                                "repo": { "full_name": repository },
                            },
                        }])),
                    )
                    .mount(&server)
                    .await;
            }
            Mock::given(method("PATCH"))
                .respond_with(ResponseTemplate::new(201))
                .mount(&server)
                .await;
            let client = HostClient::gitea(
                http_client_allow_loopback(),
                server.uri().parse().expect("base url"),
                "tok",
            );

            let updated = open_or_update_pr(
                &client,
                "acme",
                "infra",
                "gradient/update",
                "main",
                "title",
                "body",
            )
            .await
            .expect("pull request updated");

            assert_eq!(updated.number, 2);
            let requests = server.received_requests().await.expect("recorded requests");
            let edited = requests.last().expect("edit request");
            assert_eq!(edited.url.path(), "/api/v1/repos/acme/infra/pulls/2");
        }
    }
}

pub(crate) mod gitlab {
    use super::*;

    pub fn project_id(owner: &str, repo: &str) -> String {
        format!("{owner}/{repo}").replace('/', "%2F")
    }

    pub fn project_path(owner: &str, repo: &str) -> String {
        format!("/projects/{}", project_id(owner, repo))
    }

    pub async fn find_open_pr_for_branch(
        client: &HostClient,
        owner: &str,
        repo: &str,
        head: &str,
    ) -> Result<Option<super::PrRef>> {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("state", "opened")
            .append_pair("source_branch", head)
            .append_pair("per_page", "100")
            .finish();
        let open: Vec<Mr> = client
            .get_json(&format!(
                "{}/merge_requests?{query}",
                project_path(owner, repo)
            ))
            .await?;
        Ok(open
            .into_iter()
            .find(|mr| {
                mr.source_project_id.is_some() && mr.source_project_id == mr.target_project_id
            })
            .map(|mr| super::PrRef {
                number: mr.iid,
                url: mr.web_url,
            }))
    }

    pub async fn open_or_update_pr(
        client: &HostClient,
        owner: &str,
        repo: &str,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<super::PrRef> {
        let project = project_path(owner, repo);
        let open = match find_open_pr_for_branch(client, owner, repo, head).await? {
            Some(open) => open,
            None => {
                let created: Result<Mr, HostError> = client
                    .post_json(
                        &format!("{project}/merge_requests"),
                        &CreateMr {
                            source_branch: head,
                            target_branch: base,
                            title,
                            description: body,
                        },
                    )
                    .await;
                match created {
                    Ok(created) => {
                        return Ok(super::PrRef {
                            number: created.iid,
                            url: created.web_url,
                        });
                    }
                    Err(e) if e.pull_request_may_exist() => {
                        find_open_pr_for_branch(client, owner, repo, head)
                            .await?
                            .ok_or(e)?
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        };
        client
            .put(
                &format!("{project}/merge_requests/{}", open.number),
                &EditMr {
                    title,
                    description: body,
                },
            )
            .await?;

        Ok(open)
    }

    pub async fn default_branch(client: &HostClient, owner: &str, repo: &str) -> Result<String> {
        let info: ProjectInfo = client.get_json(&project_path(owner, repo)).await?;

        Ok(info.default_branch)
    }

    pub async fn authenticated_user(client: &HostClient) -> Result<super::CommitIdent> {
        let user: User = client.get_json("/user").await?;
        let name = Some(user.name)
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(user.username.clone());
        let email = user
            .email
            .filter(|e| !e.trim().is_empty())
            .unwrap_or_else(|| {
                format!(
                    "{}@users.noreply.{}",
                    user.username,
                    super::host_of(client.base_url())
                )
            });

        Ok(super::CommitIdent { name, email })
    }

    #[derive(Deserialize)]
    struct ProjectInfo {
        default_branch: String,
    }
    #[derive(Deserialize)]
    struct User {
        username: String,
        #[serde(default)]
        name: String,
        email: Option<String>,
    }
    #[derive(Deserialize)]
    struct Mr {
        iid: i64,
        web_url: Option<String>,
        source_project_id: Option<i64>,
        target_project_id: Option<i64>,
    }
    #[derive(Serialize)]
    struct CreateMr<'a> {
        source_branch: &'a str,
        target_branch: &'a str,
        title: &'a str,
        description: &'a str,
    }
    #[derive(Serialize)]
    struct EditMr<'a> {
        title: &'a str,
        description: &'a str,
    }

    #[cfg(test)]
    mod tests {
        use super::{find_open_pr_for_branch, open_or_update_pr, project_id, project_path};
        use crate::client::{HostClient, http_client_allow_loopback};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        #[tokio::test]
        async fn open_or_update_pr_lists_open_merge_requests_with_form_urlencoded_source_branch_query_parameter()
         {
            for (head, query) in [
                ("a&b", "state=opened&source_branch=a%26b&per_page=100"),
                (
                    "update/nixpkgs",
                    "state=opened&source_branch=update%2Fnixpkgs&per_page=100",
                ),
            ] {
                let server = MockServer::start().await;
                Mock::given(method("GET"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
                    .mount(&server)
                    .await;
                Mock::given(method("POST"))
                    .respond_with(
                        ResponseTemplate::new(201).set_body_json(serde_json::json!({ "iid": 1 })),
                    )
                    .mount(&server)
                    .await;
                let client = HostClient::gitlab(
                    http_client_allow_loopback(),
                    server.uri().parse().expect("base url"),
                    "tok",
                );

                let opened =
                    open_or_update_pr(&client, "acme", "infra", head, "main", "title", "body")
                        .await
                        .expect("merge request opened");

                assert_eq!(opened.number, 1, "{head}");
                let requests = server.received_requests().await.expect("recorded requests");
                assert_eq!(
                    requests[0].url.path(),
                    "/api/v4/projects/acme%2Finfra/merge_requests",
                    "{head}"
                );
                assert_eq!(requests[0].url.query(), Some(query), "{head}");
            }
        }

        #[tokio::test]
        async fn a_merge_request_from_a_fork_with_the_same_branch_name_is_not_found() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    { "iid": 1, "source_project_id": 9, "target_project_id": 5 },
                    { "iid": 2, "source_project_id": 5, "target_project_id": 5 },
                ])))
                .mount(&server)
                .await;
            let client = HostClient::gitlab(
                http_client_allow_loopback(),
                server.uri().parse().expect("base url"),
                "tok",
            );

            let found = find_open_pr_for_branch(&client, "acme", "infra", "gradient/update")
                .await
                .expect("merge requests listed");

            assert_eq!(found.map(|mr| mr.number), Some(2));
        }

        #[test]
        fn project_path_addresses_the_projects_endpoint_by_encoded_path() {
            assert_eq!(
                project_path("group/sub", "repo"),
                "/projects/group%2Fsub%2Frepo"
            );
        }

        #[test]
        fn project_id_flat_path() {
            assert_eq!(project_id("acme", "widgets"), "acme%2Fwidgets");
        }

        #[test]
        fn project_id_nested_groups() {
            assert_eq!(project_id("group", "sub/repo"), "group%2Fsub%2Frepo");
        }
    }
}
