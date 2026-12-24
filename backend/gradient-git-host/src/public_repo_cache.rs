/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::client::{HostClient, HostError, validated_public_github_api_base_url};
use gradient_types::{SecretString, is_plain_name_segment, repository_url_key};
use gradient_util::http::HttpClientForUserSuppliedUrls;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

const ANSWER_LIFETIME: Duration = Duration::from_secs(10 * 60);

static CHECKED_REPOSITORIES: LazyLock<RepoVisibilityCheck> =
    LazyLock::new(RepoVisibilityCheck::default);

#[derive(Default)]
struct RepoVisibilityCheck(Mutex<HashMap<String, (bool, Instant)>>);

#[derive(Deserialize)]
struct Repository {
    private: bool,
}

pub async fn repository_is_public(
    client: &HttpClientForUserSuppliedUrls,
    token: &SecretString,
    repository_url: &str,
) -> bool {
    let Some(full_name) = github_repository_name(repository_url) else {
        return false;
    };
    let api = HostClient::github(
        client.clone(),
        validated_public_github_api_base_url(),
        token.expose(),
    );
    CHECKED_REPOSITORIES
        .repository_is_public(&api, &full_name, Instant::now())
        .await
        .inspect_err(|error| {
            tracing::warn!(
                repository = %full_name,
                %error,
                "GitHub doesn't report whether the repository is public. Gradient can read without a GitHub token."
            );
        })
        .unwrap_or(false)
}

fn github_repository_name(url: &str) -> Option<String> {
    let key = repository_url_key(url)?;
    let name = key.strip_prefix("github.com/")?;
    let (owner, repository) = name.split_once('/')?;
    [owner, repository]
        .into_iter()
        .all(is_plain_name_segment)
        .then(|| name.to_owned())
}

impl RepoVisibilityCheck {
    async fn repository_is_public(
        &self,
        api: &HostClient,
        full_name: &str,
        now: Instant,
    ) -> Result<bool, HostError> {
        let is_current = |asked_at: Instant| now.duration_since(asked_at) < ANSWER_LIFETIME;
        let known = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(full_name)
            .filter(|(_, asked_at)| is_current(*asked_at))
            .map(|(is_public, _)| *is_public);
        if let Some(is_public) = known {
            return Ok(is_public);
        }
        let is_public = api
            .get_json_optional::<Repository>(&format!("/repos/{full_name}"))
            .await?
            .is_some_and(|repository| !repository.private);
        let mut answers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        answers.retain(|_, (_, asked_at)| is_current(*asked_at));
        answers.insert(full_name.to_owned(), (is_public, now));
        Ok(is_public)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn github_with(repositories: &[(&str, ResponseTemplate)]) -> (MockServer, HostClient) {
        let server = MockServer::start().await;
        for (full_name, reply) in repositories {
            Mock::given(method("GET"))
                .and(path(format!("/repos/{full_name}")))
                .respond_with(reply.clone())
                .mount(&server)
                .await;
        }
        let api = HostClient::github(
            crate::client::http_client_allow_loopback(),
            server.uri().parse().unwrap(),
            "token",
        );
        (server, api)
    }

    fn repository(private: bool) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({ "private": private }))
    }

    #[tokio::test]
    async fn only_a_repository_that_github_calls_public_is_public() {
        let (_server, api) = github_with(&[
            ("acme/open", repository(false)),
            ("acme/closed", repository(true)),
            ("acme/limited", ResponseTemplate::new(403)),
        ])
        .await;
        let check = RepoVisibilityCheck::default();
        let now = Instant::now();

        assert!(
            check
                .repository_is_public(&api, "acme/open", now)
                .await
                .unwrap()
        );
        for name in ["acme/closed", "acme/missing"] {
            assert!(!check.repository_is_public(&api, name, now).await.unwrap());
        }
        assert!(
            check
                .repository_is_public(&api, "acme/limited", now)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn an_answer_is_kept_for_ten_minutes() {
        let (server, api) = github_with(&[("acme/open", repository(false))]).await;
        let check = RepoVisibilityCheck::default();
        let now = Instant::now();

        for later in [Duration::ZERO, Duration::from_secs(599)] {
            assert!(
                check
                    .repository_is_public(&api, "acme/open", now + later)
                    .await
                    .unwrap()
            );
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        check
            .repository_is_public(&api, "acme/open", now + ANSWER_LIFETIME)
            .await
            .unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[test]
    fn only_an_address_of_one_github_repository_has_a_name() {
        assert_eq!(
            github_repository_name("https://github.com/Acme/app.git").as_deref(),
            Some("acme/app")
        );
        for url in [
            "https://github.com/acme/app/../closed",
            "https://github.com/acme/..",
            "https://github.com/acme/app%2f..%2fclosed",
            "https://github.com/acme",
            "https://github.com:8443/acme/app",
            "https://example.com/acme/app",
        ] {
            assert_eq!(github_repository_name(url), None, "{url}");
        }
    }
}
