/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::github;
use super::{
    CiReport, CiReporter, CiStatus, CommitStatusId, PullRequestSnapshot, ReactionKind,
    ReactionTarget, RequestedAction, parse_user_git_host_base_url_and_check_allowlist,
    sbom_release_upload,
};
use crate::client::{HostClient, validated_public_github_api_base_url};
use crate::github_app::with_installation_client_retry;
use crate::pr::{BranchCommit, PrRef};
use anyhow::Result;
use async_trait::async_trait;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_util::http_base_url::ValidatedHttpBaseUrl;
use serde::{Deserialize, Serialize};
use url::Url;

pub struct GithubAppReporter {
    api_base_url: ValidatedHttpBaseUrl,
    app_id: u64,
    private_key_pem: String,
    installation_id: i64,
    http: HttpClientForUserSuppliedUrls,
}

impl std::fmt::Debug for GithubAppReporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubAppReporter")
            .field("api_base_url", &self.api_base_url)
            .field("app_id", &self.app_id)
            .field("installation_id", &self.installation_id)
            .finish_non_exhaustive()
    }
}

impl GithubAppReporter {
    pub fn new(
        client: HttpClientForUserSuppliedUrls,
        api_base_url: impl Into<String>,
        app_id: u64,
        private_key_pem: impl Into<String>,
        installation_id: i64,
    ) -> Result<Self> {
        let raw = api_base_url.into();
        let api_base_url = if raw.is_empty() {
            validated_public_github_api_base_url()
        } else {
            parse_user_git_host_base_url_and_check_allowlist(&client, &raw)
                .map_err(|e| anyhow::anyhow!("Rejected GitHub App api_base_url: {}", e))?
        };

        Ok(Self {
            api_base_url,
            app_id,
            private_key_pem: private_key_pem.into(),
            installation_id,
            http: client,
        })
    }

    async fn with_installation_client<T, F>(&self, call: impl Fn(HostClient) -> F) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        with_installation_client_retry(
            &self.http,
            &self.api_base_url,
            self.app_id,
            &self.private_key_pem,
            self.installation_id,
            call,
        )
        .await
    }
}

#[derive(Debug, Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum CheckRunStatus {
    Queued,
    InProgress,
    Completed,
}

#[derive(Debug, Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum CheckRunConclusion {
    Success,
    Failure,
    ActionRequired,
}

fn map_ci_status(status: &CiStatus) -> (CheckRunStatus, Option<CheckRunConclusion>) {
    match status {
        CiStatus::Pending => (CheckRunStatus::Queued, None),
        CiStatus::Running => (CheckRunStatus::InProgress, None),
        CiStatus::Success => (CheckRunStatus::Completed, Some(CheckRunConclusion::Success)),
        CiStatus::Failure => (CheckRunStatus::Completed, Some(CheckRunConclusion::Failure)),
        CiStatus::Error | CiStatus::ActionRequired => (
            CheckRunStatus::Completed,
            Some(CheckRunConclusion::ActionRequired),
        ),
    }
}

#[derive(Debug, Serialize)]
struct CheckRunOutput<'a> {
    title: &'a str,
    summary: &'a str,
}

#[derive(Debug, Serialize)]
struct CreateCheckRunPayload<'a> {
    name: &'a str,
    head_sha: &'a str,
    status: CheckRunStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    conclusion: Option<CheckRunConclusion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    details_url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<CheckRunOutput<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    actions: Vec<&'a RequestedAction>,
}

#[derive(Debug, Serialize)]
struct UpdateCheckRunPayload<'a> {
    status: CheckRunStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    conclusion: Option<CheckRunConclusion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    details_url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<CheckRunOutput<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    actions: Vec<&'a RequestedAction>,
}

#[derive(Debug, Deserialize)]
struct CheckRunCreateResponse {
    id: i64,
}

async fn send_check_run(client: &HostClient, report: &CiReport) -> Result<Option<CommitStatusId>> {
    let (gh_status, conclusion) = map_ci_status(&report.status);
    let output = report.description.as_deref().map(|s| CheckRunOutput {
        title: report.context.as_str(),
        summary: s,
    });

    if let Some(check_id) = report.existing_check_id {
        let payload = UpdateCheckRunPayload {
            status: gh_status,
            conclusion,
            details_url: report.details_url.as_deref(),
            output,
            actions: report.requested_actions.iter().collect(),
        };
        client
            .patch(
                &format!(
                    "/repos/{}/{}/check-runs/{}",
                    report.owner, report.repo, check_id
                ),
                &payload,
            )
            .await?;

        Ok(None)
    } else {
        let payload = CreateCheckRunPayload {
            name: &report.context,
            head_sha: &report.sha,
            status: gh_status,
            conclusion,
            details_url: report.details_url.as_deref(),
            output,
            actions: report.requested_actions.iter().collect(),
        };
        let created: CheckRunCreateResponse = client
            .post_json(
                &format!("/repos/{}/{}/check-runs", report.owner, report.repo),
                &payload,
            )
            .await?;

        Ok(Some(CommitStatusId::CheckRunId(created.id)))
    }
}

#[async_trait]
impl CiReporter for GithubAppReporter {
    async fn report(&self, report: &CiReport) -> Result<Option<CommitStatusId>> {
        self.with_installation_client(|client| async move { send_check_run(&client, report).await })
            .await
    }

    async fn is_repo_writer(&self, owner: &str, repo: &str, username: &str) -> Result<bool> {
        self.with_installation_client(|client| async move {
            github::is_repo_writer(&client, owner, repo, username).await
        })
        .await
    }

    async fn post_pr_comment(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
        body: &str,
    ) -> Result<Option<i64>> {
        self.with_installation_client(|client| async move {
            github::post_pr_comment(&client, owner, repo, pr_number, body).await
        })
        .await
    }

    async fn edit_pr_comment(
        &self,
        owner: &str,
        repo: &str,
        _pr_number: u64,
        comment_id: i64,
        body: &str,
    ) -> Result<bool> {
        self.with_installation_client(|client| async move {
            github::edit_pr_comment(&client, owner, repo, comment_id, body).await
        })
        .await
    }

    async fn get_pull_request(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<Option<PullRequestSnapshot>> {
        self.with_installation_client(|client| async move {
            github::get_pull_request(&client, owner, repo, pr_number).await
        })
        .await
    }

    async fn add_reaction(&self, target: &ReactionTarget, kind: ReactionKind) -> Result<()> {
        self.with_installation_client(|client| async move {
            github::add_reaction(&client, target, kind).await
        })
        .await
    }

    async fn upsert_branch(
        &self,
        owner: &str,
        repo: &str,
        branch: &str,
        _base: &str,
        commit: &BranchCommit,
    ) -> Result<String> {
        self.with_installation_client(|client| async move {
            crate::pr::github::upsert_branch(&client, owner, repo, branch, commit).await
        })
        .await
    }

    async fn find_open_pr_for_branch(
        &self,
        owner: &str,
        repo: &str,
        head: &str,
    ) -> Result<Option<PrRef>> {
        self.with_installation_client(|client| async move {
            crate::pr::github::find_open_pr_for_branch(&client, owner, repo, head).await
        })
        .await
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
        self.with_installation_client(|client| async move {
            crate::pr::github::open_or_update_pr(&client, owner, repo, head, base, title, body)
                .await
        })
        .await
    }

    async fn default_branch(&self, owner: &str, repo: &str) -> Result<String> {
        self.with_installation_client(|client| async move {
            crate::pr::github::default_branch(&client, owner, repo).await
        })
        .await
    }

    async fn attach_sbom_to_release(
        &self,
        owner: &str,
        repo: &str,
        tag: &str,
        files: &[(String, Vec<u8>)],
        files_to_delete: &[String],
    ) -> Result<Option<Url>> {
        self.with_installation_client(|client| async move {
            Ok(sbom_release_upload::github::attach(
                &client,
                owner,
                repo,
                tag,
                files,
                files_to_delete,
            )
            .await?)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reporter::test_client;

    #[test]
    fn github_app_reporter_rejects_aws_metadata_ip() {
        let err = GithubAppReporter::new(test_client(), "http://169.254.169.254/", 1, "pem", 1)
            .unwrap_err();
        assert!(format!("{err}").contains("Rejected GitHub App api_base_url"));
    }

    #[test]
    fn github_app_reporter_empty_url_still_uses_default() {
        let r = GithubAppReporter::new(test_client(), "", 1, "pem", 1).unwrap();
        assert_eq!(r.api_base_url.as_str(), crate::client::GITHUB_API_URL);
    }
}
