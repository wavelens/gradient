/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::{
    CiReport, CiReporter, CiStatus, CommitStatusId, CreatedComment, GitHostCommentPayload,
    PullRequestSnapshot, ReactionKind, ReactionTarget, author_or_bot, comment_exists,
    parse_user_git_host_base_url_and_check_allowlist, sbom_release_upload,
};
use crate::client::HostClient;
use crate::pr::gitlab::project_path;
use crate::pr::{BranchCommit, PrRef};
use anyhow::Result;
use async_trait::async_trait;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use url::Url;

const MEMBERS_PER_PAGE: usize = 100;
const MEMBER_PAGES: usize = 20;

/// GitLab answers 400 with this text to a repost of the same status. The commit already has that status.
const STATUS_ALREADY_SET: &str = "Cannot transition status";

#[derive(Debug)]
pub struct GitlabReporter {
    client: HostClient,
}

impl GitlabReporter {
    pub fn new(
        client: HttpClientForUserSuppliedUrls,
        base_url: impl Into<String>,
        token: impl Into<String>,
    ) -> Result<Self> {
        let base_url = parse_user_git_host_base_url_and_check_allowlist(&client, &base_url.into())
            .map_err(|e| anyhow::anyhow!("Rejected GitLab base_url: {}", e))?;
        Ok(Self {
            client: HostClient::gitlab(client, base_url, token),
        })
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum GitlabState {
    Pending,
    Running,
    Success,
    Failed,
}

impl From<&CiStatus> for GitlabState {
    fn from(s: &CiStatus) -> Self {
        match s {
            CiStatus::Pending | CiStatus::ActionRequired => GitlabState::Pending,
            CiStatus::Running => GitlabState::Running,
            CiStatus::Success => GitlabState::Success,
            CiStatus::Failure => GitlabState::Failed,
            CiStatus::Error => GitlabState::Failed,
        }
    }
}

#[derive(Debug, Serialize)]
struct GitlabStatusPayload<'a> {
    state: GitlabState,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pipeline_id: Option<i64>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    git_ref: Option<&'a str>,
}

#[derive(Deserialize)]
struct GitlabStatusResponse {
    #[serde(default)]
    pipeline_id: Option<i64>,
}

#[derive(Serialize)]
struct NameReactionPayload<'a> {
    name: &'a str,
}

#[derive(Deserialize)]
struct Member {
    username: String,
    access_level: i32,
}

#[derive(Deserialize)]
struct MrResponse {
    sha: String,
    #[serde(default)]
    target_branch: Option<String>,
    #[serde(default)]
    source_project_id: Option<u64>,
    #[serde(default)]
    target_project_id: Option<u64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    state: Option<String>,
}

impl From<MrResponse> for PullRequestSnapshot {
    fn from(mr: MrResponse) -> Self {
        let is_fork = match (mr.source_project_id, mr.target_project_id) {
            (Some(s), Some(t)) => Some(s != t),
            _ => None,
        };
        Self {
            head_sha: mr.sha,
            base_branch: mr.target_branch,
            head_clone_url: None,
            is_fork,
            title: mr.title,
            is_open: super::is_open_state(mr.state.as_deref()),
        }
    }
}

fn gitlab_comment_path(owner: &str, repo: &str, pr_number: u64) -> String {
    format!(
        "{}/merge_requests/{}/notes",
        project_path(owner, repo),
        pr_number
    )
}

#[async_trait]
impl CiReporter for GitlabReporter {
    async fn report(&self, report: &CiReport) -> Result<Option<CommitStatusId>> {
        let path = format!(
            "{}/statuses/{}",
            project_path(&report.owner, &report.repo),
            report.sha
        );
        let mut payload = GitlabStatusPayload {
            state: GitlabState::from(&report.status),
            name: &report.context,
            description: report.description.as_deref(),
            target_url: report.details_url.as_deref(),
            pipeline_id: report.gitlab_pipeline_id,
            git_ref: None,
        };
        let mut answer = self.client.post_json(&path, &payload).await;
        if let Err(error) = &answer
            && error.status() == Some(StatusCode::NOT_FOUND)
            && report.gitlab_ref.is_some()
        {
            payload.git_ref = report.gitlab_ref.as_deref();
            answer = self.client.post_json(&path, &payload).await;
        }
        let created: GitlabStatusResponse = match answer {
            Err(error) if error.body_start().contains(STATUS_ALREADY_SET) => return Ok(None),
            answer => answer?,
        };

        Ok(created
            .pipeline_id
            .filter(|_| report.gitlab_pipeline_id.is_none())
            .map(CommitStatusId::AllStatusesPipelineId))
    }

    async fn is_repo_writer(&self, owner: &str, repo: &str, username: &str) -> Result<bool> {
        let encoded_username: String =
            url::form_urlencoded::byte_serialize(username.as_bytes()).collect();
        for page in 1..=MEMBER_PAGES {
            let members: Vec<Member> = self
                .client
                .get_json(&format!(
                    "{}/members/all?query={encoded_username}&per_page={MEMBERS_PER_PAGE}&page={page}",
                    project_path(owner, repo),
                ))
                .await?;
            if members
                .iter()
                .any(|m| m.username.eq_ignore_ascii_case(username) && m.access_level >= 30)
            {
                return Ok(true);
            }
            if members.len() < MEMBERS_PER_PAGE {
                break;
            }
        }

        Ok(false)
    }

    async fn post_pr_comment(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
        body: &str,
    ) -> Result<Option<i64>> {
        let created: CreatedComment = self
            .client
            .post_json(
                &gitlab_comment_path(owner, repo, pr_number),
                &GitHostCommentPayload { body },
            )
            .await?;

        Ok(Some(created.id))
    }

    async fn edit_pr_comment(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
        comment_id: i64,
        body: &str,
    ) -> Result<bool> {
        comment_exists(
            self.client
                .put(
                    &format!(
                        "{}/{comment_id}",
                        gitlab_comment_path(owner, repo, pr_number)
                    ),
                    &GitHostCommentPayload { body },
                )
                .await,
        )
    }

    async fn add_reaction(&self, target: &ReactionTarget, kind: ReactionKind) -> Result<()> {
        let posted = self
            .client
            .post(
                &format!(
                    "{}/merge_requests/{}/notes/{}/award_emoji",
                    project_path(&target.owner, &target.repo),
                    target.pr_number,
                    target.comment_id
                ),
                &NameReactionPayload {
                    name: kind.gitlab_name(),
                },
            )
            .await;
        match posted {
            Err(e) if e.status() == Some(reqwest::StatusCode::CONFLICT) => Ok(()),
            other => Ok(other?),
        }
    }

    async fn get_pull_request(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<Option<PullRequestSnapshot>> {
        let mr: Option<MrResponse> = self
            .client
            .get_json_optional(&format!(
                "{}/merge_requests/{}",
                project_path(owner, repo),
                pr_number
            ))
            .await?;

        Ok(mr.map(PullRequestSnapshot::from))
    }

    async fn upsert_branch(
        &self,
        owner: &str,
        repo: &str,
        branch: &str,
        base: &str,
        commit: &BranchCommit,
    ) -> Result<String> {
        let mut commit = commit.clone();
        if commit.author.is_none() {
            let resolved = crate::pr::gitlab::authenticated_user(&self.client).await;
            commit.author = Some(author_or_bot(resolved, self.client.base_url()));
        }
        crate::git_push::force_push_lock_commit(
            format!("{}/{}/{}.git", self.client.base_url(), owner, repo),
            "oauth2".to_owned(),
            self.client.token().to_owned(),
            branch.to_owned(),
            base.to_owned(),
            commit,
        )
        .await
    }

    async fn find_open_pr_for_branch(
        &self,
        owner: &str,
        repo: &str,
        head: &str,
    ) -> Result<Option<PrRef>> {
        crate::pr::gitlab::find_open_pr_for_branch(&self.client, owner, repo, head).await
    }

    async fn open_or_update_pr(
        &self,
        owner: &str,
        repo: &str,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<PrRef> {
        crate::pr::gitlab::open_or_update_pr(&self.client, owner, repo, head, base, title, body)
            .await
    }

    async fn default_branch(&self, owner: &str, repo: &str) -> Result<String> {
        crate::pr::gitlab::default_branch(&self.client, owner, repo).await
    }

    async fn attach_sbom_to_release(
        &self,
        owner: &str,
        repo: &str,
        tag: &str,
        files: &[(String, Vec<u8>)],
        files_to_delete: &[String],
    ) -> Result<Option<Url>> {
        let client = &self.client;
        Ok(
            sbom_release_upload::gitlab::attach(client, owner, repo, tag, files, files_to_delete)
                .await?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reporter::test_client;

    #[test]
    fn gitlab_reporter_rejects_aws_metadata_ip() {
        let err = GitlabReporter::new(test_client(), "http://169.254.169.254/", "tok").unwrap_err();
        assert!(format!("{err}").contains("Rejected GitLab base_url"));
    }

    #[test]
    fn gitlab_reporter_rejects_localhost_hostname() {
        assert!(GitlabReporter::new(test_client(), "http://localhost/", "tok").is_err());
    }

    #[test]
    fn gitlab_reporter_rejects_non_http_scheme() {
        assert!(GitlabReporter::new(test_client(), "file:///etc/passwd", "tok").is_err());
    }

    #[test]
    fn gitlab_reporter_trims_trailing_slash() {
        let r = GitlabReporter::new(test_client(), "https://gitlab.example.com/", "tok").unwrap();
        assert_eq!(r.client.base_url(), "https://gitlab.example.com");
    }

    fn pending_report(gitlab_pipeline_id: Option<i64>) -> CiReport {
        CiReport {
            owner: "group".into(),
            repo: "app".into(),
            sha: "abc".into(),
            context: "gradient/app: Evaluation".into(),
            status: CiStatus::Pending,
            description: None,
            details_url: None,
            existing_check_id: None,
            gitlab_pipeline_id,
            gitlab_ref: None,
            requested_actions: Vec::new(),
        }
    }

    async fn post_status_to_gitlab_answering_pipeline_42(
        report: &CiReport,
    ) -> (Option<CommitStatusId>, serde_json::Value) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v4/projects/group%2Fapp/statuses/abc"))
            .respond_with(
                ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({ "id": 7, "pipeline_id": 42 })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let reporter = GitlabReporter::new(
            crate::client::http_client_allow_loopback(),
            server.uri(),
            "tok",
        )
        .expect("reporter");

        let returned = reporter.report(report).await.expect("post status");
        let requests = server.received_requests().await.expect("recorded requests");
        let body = serde_json::from_slice(&requests[0].body).expect("JSON body");
        (returned, body)
    }

    #[tokio::test]
    async fn first_status_returns_the_pipeline_gitlab_chose() {
        let (returned, body) =
            post_status_to_gitlab_answering_pipeline_42(&pending_report(None)).await;

        assert_eq!(returned, Some(CommitStatusId::AllStatusesPipelineId(42)));
        assert!(body.get("pipeline_id").is_none());
    }

    #[tokio::test]
    async fn later_status_targets_the_stored_pipeline() {
        let (returned, body) =
            post_status_to_gitlab_answering_pipeline_42(&pending_report(Some(42))).await;

        assert_eq!(returned, None);
        assert_eq!(body["pipeline_id"], 42);
    }

    #[tokio::test]
    async fn a_commit_on_no_branch_is_posted_with_the_ref_of_its_merge_request() {
        use wiremock::matchers::{body_partial_json, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({ "ref": "refs/merge-requests/7/head" }),
            ))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({ "pipeline_id": 42 })),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(404))
            .with_priority(9)
            .expect(2)
            .mount(&server)
            .await;
        let reporter = GitlabReporter::new(
            crate::client::http_client_allow_loopback(),
            server.uri(),
            "tok",
        )
        .expect("reporter");

        let of_merge_request = CiReport {
            gitlab_ref: Some("refs/merge-requests/7/head".into()),
            ..pending_report(None)
        };
        assert_eq!(
            reporter.report(&of_merge_request).await.expect("post"),
            Some(CommitStatusId::AllStatusesPipelineId(42))
        );
        assert!(reporter.report(&pending_report(None)).await.is_err());
    }

    #[tokio::test]
    async fn only_the_refusal_of_an_equal_status_counts_as_posted() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
        for (message, posted) in [
            (
                "Cannot transition status via :enqueue from :pending (Reason(s): Status cannot transition via \"enqueue\")",
                true,
            ),
            ("name is too long", false),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(400)
                        .set_body_json(serde_json::json!({ "message": message })),
                )
                .mount(&server)
                .await;
            let reporter = GitlabReporter::new(
                crate::client::http_client_allow_loopback(),
                server.uri(),
                "tok",
            )
            .expect("reporter");

            assert_eq!(
                reporter.report(&pending_report(Some(42))).await.is_ok(),
                posted
            );
        }
    }

    #[test]
    fn gitlab_comment_path_url_encodes_owner_repo() {
        let path = gitlab_comment_path("group/subgroup", "demo", 7);
        assert_eq!(
            path,
            "/projects/group%2Fsubgroup%2Fdemo/merge_requests/7/notes"
        );
    }

    fn is_fork_of_merge_request_with_optional_source_and_target_project_ids(
        source_project_id: Option<u64>,
        target_project_id: Option<u64>,
    ) -> Option<bool> {
        PullRequestSnapshot::from(MrResponse {
            sha: "a".into(),
            target_branch: Some("main".into()),
            source_project_id,
            target_project_id,
            title: None,
            state: None,
        })
        .is_fork
    }

    #[test]
    fn merge_request_without_project_id_has_unknown_is_fork() {
        assert_eq!(
            is_fork_of_merge_request_with_optional_source_and_target_project_ids(None, Some(1)),
            None
        );
        assert_eq!(
            is_fork_of_merge_request_with_optional_source_and_target_project_ids(Some(2), None),
            None
        );
        assert_eq!(
            is_fork_of_merge_request_with_optional_source_and_target_project_ids(None, None),
            None
        );
        assert_eq!(
            is_fork_of_merge_request_with_optional_source_and_target_project_ids(Some(1), Some(1)),
            Some(false)
        );
        assert_eq!(
            is_fork_of_merge_request_with_optional_source_and_target_project_ids(Some(2), Some(1)),
            Some(true)
        );
    }
}
