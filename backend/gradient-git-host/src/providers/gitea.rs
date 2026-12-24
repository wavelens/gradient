/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use anyhow::anyhow;

use crate::github_app::verify_gitea_signature;
use crate::provider::GitHostProvider;
use crate::reporter::{CiReporter, GiteaReporter};
use crate::webhook::{
    ParsedPullRequestEvent, ParsedPushEvent, ParsedReleaseEvent, PushOutcome, ReleaseOutcome,
    WebhookEventKind,
};
use gradient_types::GitHostType;
use gradient_util::http::HttpClientForUserSuppliedUrls;

#[derive(Debug)]
pub struct GiteaProvider {
    git_host: GitHostType,
}

impl GiteaProvider {
    pub fn new(git_host: GitHostType) -> Self {
        Self { git_host }
    }
}

impl GitHostProvider for GiteaProvider {
    fn git_host_type(&self) -> GitHostType {
        self.git_host
    }

    fn build_reporter(
        &self,
        http: HttpClientForUserSuppliedUrls,
        endpoint_url: Option<&str>,
        token: Option<&str>,
    ) -> anyhow::Result<Arc<dyn CiReporter>> {
        let base_url = endpoint_url
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("No `endpoint_url` on Gitea/Forgejo connection"))?;
        let token = token.ok_or_else(|| anyhow!("Gitea/Forgejo connection has no token"))?;

        Ok(Arc::new(GiteaReporter::new(http, base_url, token)?))
    }

    fn signature_headers(&self) -> &'static [&'static str] {
        &["X-Forgejo-Signature", "X-Gitea-Signature"]
    }

    fn verify_signature(&self, secret: &str, signature: &str, body: &[u8]) -> bool {
        verify_gitea_signature(secret, signature, body)
    }

    fn event_headers(&self) -> &'static [&'static str] {
        &["X-Forgejo-Event", "X-Gitea-Event", "X-Gogs-Event"]
    }

    fn classify_event(&self, event: &str) -> WebhookEventKind {
        match event {
            "push" => WebhookEventKind::Push,
            "pull_request" => WebhookEventKind::PullRequest,
            "release" => WebhookEventKind::Release,
            "issue_comment" | "pull_request_comment" => WebhookEventKind::Comment,
            "pull_request_review" | "pull_request_approved" => WebhookEventKind::Review,
            other => WebhookEventKind::Unknown(other.to_string()),
        }
    }

    fn parse_push_event(&self, body: &[u8]) -> Option<PushOutcome> {
        ParsedPushEvent::from_gitea(body)
    }

    fn parse_pull_request_event(&self, body: &[u8]) -> Option<ParsedPullRequestEvent> {
        ParsedPullRequestEvent::from_gitea(body)
    }

    fn parse_release_event(&self, body: &[u8]) -> Option<ReleaseOutcome> {
        ParsedReleaseEvent::from_gitea(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_missing_signature() {
        let p = GiteaProvider::new(GitHostType::Gitea);
        assert!(!p.verify_signature("s3cret", "", b"body"));
    }

    #[test]
    fn classifies_pr_comment_as_comment() {
        let p = GiteaProvider::new(GitHostType::Forgejo);
        assert!(matches!(
            p.classify_event("issue_comment"),
            WebhookEventKind::Comment
        ));
        assert!(matches!(
            p.classify_event("pull_request_comment"),
            WebhookEventKind::Comment
        ));
    }

    #[test]
    fn classifies_both_names_of_an_approving_review_as_review() {
        let p = GiteaProvider::new(GitHostType::Gitea);
        for event in ["pull_request_approved", "pull_request_review"] {
            assert!(matches!(p.classify_event(event), WebhookEventKind::Review));
        }
    }
}
