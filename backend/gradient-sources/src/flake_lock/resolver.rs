/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use gradient_types::RepositoryUrl;
use gradient_util::http::HttpProtocolSelection;
use gradient_wire::traits::InputProgressSink;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

use crate::{SourceError, SubmoduleFetch, rate_limit_error_from_response};

use super::lock::{GITHUB_HOST, GITLAB_HOST, LockedRef};
use super::narhash::{nar_hash_of_dir, tarball_source_nar_hash};

const USER_AGENT: &str = "gradient-flake-lock";
const GITHUB_API: &str = "https://api.github.com";
const MAX_RATE_LIMIT_RESET_WAIT: Duration = Duration::from_secs(5 * 60);
const MAX_COMMIT_JSON_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRev {
    pub rev: String,
    pub ref_: Option<String>,
    pub nar_hash: String,
    pub last_modified: i64,
}

#[async_trait]
pub trait RevisionResolver: Send + Sync {
    async fn resolve(
        &self,
        reference: &LockedRef,
        progress: Arc<dyn InputProgressSink>,
    ) -> Result<ResolvedRev>;
}

pub struct HttpRevisionResolver {
    github_api_base_url: Url,
    git_credentials: crate::git::GitOperationCredentials,
}

impl std::fmt::Debug for HttpRevisionResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRevisionResolver")
            .field("github_api_base_url", &self.github_api_base_url.as_str())
            .field("git_credentials", &self.git_credentials)
            .finish_non_exhaustive()
    }
}

impl HttpRevisionResolver {
    pub fn new(git_credentials: crate::git::GitOperationCredentials) -> Self {
        Self {
            github_api_base_url: Url::parse(GITHUB_API).expect("the GitHub API URL is valid"),
            git_credentials,
        }
    }

    pub fn with_api_base_url(mut self, github_api_base_url: Url) -> Self {
        self.github_api_base_url = github_api_base_url;
        self
    }

    async fn resolve_github(
        &self,
        owner: &str,
        repo: &str,
        ref_: &Option<String>,
        progress: &dyn InputProgressSink,
    ) -> Result<ResolvedRev> {
        let r = ref_.clone().unwrap_or_else(|| "HEAD".to_owned());
        let github = &self.github_api_base_url;
        let token = self.github_token_for_repo(owner, repo).await?;
        let url =
            url_with_percent_encoded_path_segments(github, &["repos", owner, repo, "commits", &r])?;
        let commit = self
            .get_with_rate_limit_wait(GITHUB_HOST, || self.github_get(url.clone(), token))
            .await
            .context("look up the github commit")?;
        let commit: GithubCommit = read_reply_json(commit)
            .await
            .context("parse github commit")?;

        let last_modified = parse_rfc3339(&commit.commit.committer.date)?;
        let tarball = url_with_percent_encoded_path_segments(
            github,
            &["repos", owner, repo, "tarball", &commit.sha],
        )?;
        let tarball = self
            .get_with_rate_limit_wait(GITHUB_HOST, || self.github_get(tarball.clone(), token))
            .await
            .context("request the source tarball")?;
        let nar_hash = tarball_source_nar_hash(tarball, progress).await?;

        Ok(ResolvedRev {
            rev: commit.sha,
            ref_: ref_.clone(),
            nar_hash,
            last_modified,
        })
    }

    async fn resolve_gitlab(
        &self,
        host: &str,
        owner: &str,
        repo: &str,
        ref_: &Option<String>,
        progress: &dyn InputProgressSink,
    ) -> Result<ResolvedRev> {
        let project_api = gitlab_project_api(host, owner, repo)?;
        let r = ref_.clone().unwrap_or_else(|| "HEAD".to_owned());
        let url =
            url_with_percent_encoded_path_segments(&project_api, &["repository", "commits", &r])?;
        let commit = self
            .get_with_rate_limit_wait(host, || self.gitlab_get(url.clone()))
            .await
            .context("look up the gitlab commit")?;
        let commit: GitlabCommit = read_reply_json(commit)
            .await
            .context("parse gitlab commit")?;

        let last_modified = parse_rfc3339(&commit.committed_date)?;
        let mut tarball = url_with_percent_encoded_path_segments(
            &project_api,
            &["repository", "archive.tar.gz"],
        )?;
        tarball.query_pairs_mut().append_pair("sha", &commit.id);
        let tarball = self
            .get_with_rate_limit_wait(host, || self.gitlab_get(tarball.clone()))
            .await
            .context("request the source tarball")?;
        let nar_hash = tarball_source_nar_hash(tarball, progress).await?;

        Ok(ResolvedRev {
            rev: commit.id,
            ref_: ref_.clone(),
            nar_hash,
            last_modified,
        })
    }

    async fn resolve_git(
        &self,
        url: &str,
        ref_: &Option<String>,
        submodules: SubmoduleFetch,
    ) -> Result<ResolvedRev> {
        let url = url
            .parse::<RepositoryUrl>()
            .with_context(|| format!("Invalid URL `{url}` for the git input in flake.lock"))?;
        let ref_owned = ref_.clone();
        let git_credentials = self.git_credentials.clone();
        let (rev, last_modified, tmp) = crate::git::run_cancellable_git_operation(move || {
            git_checkout(&url, ref_owned.as_deref(), submodules, &git_credentials)
        })
        .await
        .context("git checkout task panicked")??;
        let nar_hash = nar_hash_of_dir(tmp.path()).await?;

        Ok(ResolvedRev {
            rev,
            ref_: ref_.clone(),
            nar_hash,
            last_modified,
        })
    }

    async fn get_with_rate_limit_wait(
        &self,
        host: &str,
        request: impl Fn() -> Result<reqwest::RequestBuilder>,
    ) -> Result<reqwest::Response> {
        let mut waited = false;
        loop {
            let response = request()?.send().await.context("send the request")?;
            let Some(refusal) =
                rate_limit_error_from_response(host, response.status(), response.headers())
            else {
                return Ok(response.error_for_status()?);
            };
            let wait = match &refusal {
                SourceError::HostRateLimitRefused {
                    rate_limit_reset_at: Some(reset_at),
                    ..
                } => (*reset_at - chrono::Utc::now())
                    .to_std()
                    .unwrap_or_default(),
                _ => return Err(refusal.into()),
            };
            if waited
                || wait > MAX_RATE_LIMIT_RESET_WAIT
                || !self.can_wait_for_rate_limit_reset(host)
            {
                return Err(refusal.into());
            }
            tracing::debug!(%host, wait_secs = wait.as_secs(), "waiting for the rate limit to reset");
            tokio::time::sleep(wait).await;
            waited = true;
        }
    }

    fn can_wait_for_rate_limit_reset(&self, host: &str) -> bool {
        [GITHUB_HOST, GITLAB_HOST].contains(&host)
            || self
                .git_credentials
                .https_git_credentials
                .iter()
                .any(|credential| credential.host == host)
    }

    fn github_token(&self) -> Option<&str> {
        self.git_credentials
            .https_git_credentials
            .iter()
            .find(|credential| credential.host == GITHUB_HOST)
            .map(|credential| credential.password.expose())
    }

    async fn github_token_for_repo(&self, owner: &str, repo: &str) -> Result<Option<&str>> {
        let Some(token) = self.github_token() else {
            return Ok(None);
        };
        let url = format!("https://{GITHUB_HOST}/{owner}/{repo}");
        if self.git_credentials.allows_url(&url) {
            return Ok(Some(token));
        }
        let repository = url_with_percent_encoded_path_segments(
            &self.github_api_base_url,
            &["repos", owner, repo],
        )?;
        let reply = self.github_get(repository, Some(token))?.send().await;
        let visibility = match reply.and_then(reqwest::Response::error_for_status) {
            Ok(reply) => read_reply_json::<GithubRepositoryVisibility>(reply).await,
            Err(error) => Err(error.into()),
        };
        match visibility {
            Ok(GithubRepositoryVisibility { private: false }) => Ok(Some(token)),
            Ok(GithubRepositoryVisibility { private: true }) => {
                Err(SourceError::RepositoryNotInProjectTasksOrAllowedHosts { url }.into())
            }
            Err(error) => {
                tracing::debug!(%error, "GitHub did not report the visibility of an input");
                Ok(None)
            }
        }
    }

    fn github_get(&self, url: Url, token: Option<&str>) -> Result<reqwest::RequestBuilder> {
        let req = self
            .gitlab_get(url)?
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        Ok(match token {
            Some(token) => req.bearer_auth(token),
            None => req,
        })
    }

    fn gitlab_get(&self, url: Url) -> Result<reqwest::RequestBuilder> {
        let request = self
            .git_credentials
            .http_client()
            .download_get_request_builder(url.as_str(), HttpProtocolSelection::Negotiated, None)?;
        Ok(request.header("User-Agent", USER_AGENT))
    }
}

#[async_trait]
impl RevisionResolver for HttpRevisionResolver {
    async fn resolve(
        &self,
        reference: &LockedRef,
        progress: Arc<dyn InputProgressSink>,
    ) -> Result<ResolvedRev> {
        match reference {
            LockedRef::Github {
                owner, repo, ref_, ..
            } => self.resolve_github(owner, repo, ref_, &*progress).await,
            LockedRef::Gitlab {
                owner,
                repo,
                host,
                ref_,
            } => {
                let host = host.as_deref().unwrap_or(GITLAB_HOST);
                self.resolve_gitlab(host, owner, repo, ref_, &*progress)
                    .await
            }
            LockedRef::Git {
                url,
                ref_,
                submodules,
            } => {
                let submodules = SubmoduleFetch::from_fetch_submodules(*submodules);
                self.resolve_git(url, ref_, submodules).await
            }
            LockedRef::Sourcehut { .. } => bail!("sourcehut inputs are not yet supported"),
        }
    }
}

async fn read_reply_json<Commit: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<Commit> {
    let body =
        gradient_util::http::read_response_body_with_limit(response, MAX_COMMIT_JSON_BYTES).await?;
    Ok(serde_json::from_slice(&body)?)
}

fn gitlab_project_api(host: &str, owner: &str, repo: &str) -> Result<Url> {
    let project = format!("{}/{repo}", owner.replace("%2F", "/"));
    url_with_percent_encoded_path_segments(
        &gitlab_server_https_base_url_from_flake_lock(host)?,
        &["api", "v4", "projects", &project],
    )
}

fn gitlab_server_https_base_url_from_flake_lock(host: &str) -> Result<Url> {
    let mut url = Url::parse("https://gitlab.com").context("Parse a GitLab URL")?;
    url.set_host(Some(host))
        .with_context(|| format!("Invalid GitLab host `{host}`"))?;
    Ok(url)
}

fn url_with_percent_encoded_path_segments(base: &Url, segments: &[&str]) -> Result<Url> {
    let mut url = base.clone();
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("{base} cannot have a path."))?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}

pub(crate) fn git_checkout(
    url: &RepositoryUrl,
    ref_: Option<&str>,
    submodules: SubmoduleFetch,
    git_credentials: &crate::git::GitOperationCredentials,
) -> Result<(String, i64, tempfile::TempDir)> {
    let commit = crate::git::remote_ref_commit(url, ref_, git_credentials)
        .with_context(|| format!("Resolve git ref `{}` for {url}", ref_.unwrap_or("HEAD")))?;
    let rev = gradient_types::input::vec_to_hex(&commit);
    let tmp = crate::git::checkout_commit(url, &rev, submodules, git_credentials)?;
    let last_modified = commit_time(tmp.path(), &rev)?;
    remove_git_dirs(tmp.path()).context("Clean the checkout")?;

    Ok((rev, last_modified, tmp))
}

fn remove_git_dirs(checkout: &std::path::Path) -> std::io::Result<()> {
    let mut unvisited = vec![checkout.to_path_buf()];
    while let Some(directory) = unvisited.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            match entry.file_name() == ".git" {
                true => std::fs::remove_dir_all(entry.path())?,
                false => unvisited.push(entry.path()),
            }
        }
    }
    Ok(())
}

fn commit_time(checkout: &std::path::Path, rev: &str) -> Result<i64> {
    let repo = git2::Repository::open(checkout).context("open the checkout")?;
    let commit = repo.find_commit(git2::Oid::from_str(rev)?)?;
    Ok(commit.time().seconds())
}

fn parse_rfc3339(s: &str) -> Result<i64> {
    Ok(chrono::DateTime::parse_from_rfc3339(s)
        .with_context(|| format!("parse commit date `{s}`"))?
        .timestamp())
}

#[derive(Deserialize)]
struct GithubRepositoryVisibility {
    private: bool,
}

#[derive(Deserialize)]
struct GithubCommit {
    sha: String,
    commit: GithubCommitInner,
}

#[derive(Deserialize)]
struct GithubCommitInner {
    committer: GithubGitUser,
}

#[derive(Deserialize)]
struct GithubGitUser {
    date: String,
}

#[derive(Deserialize)]
struct GitlabCommit {
    id: String,
    committed_date: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::fixtures::run_git_command_in_repository_with_fixed_author_and_return_trimmed_stdout;
    use std::path::Path;

    fn commit_file(repo: &Path, name: &str) {
        std::fs::write(repo.join(name), name).unwrap();
        run_git_command_in_repository_with_fixed_author_and_return_trimmed_stdout(
            repo,
            &["add", "."],
        );
        run_git_command_in_repository_with_fixed_author_and_return_trimmed_stdout(
            repo,
            &["commit", "-m", name],
        );
    }

    fn make_git_repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("r");
        std::fs::create_dir(&repo).unwrap();
        run_git_command_in_repository_with_fixed_author_and_return_trimmed_stdout(
            &repo,
            &["init", "-b", "main"],
        );
        commit_file(&repo, "f");
        (tmp, repo)
    }

    // `git_checkout` is called directly because a reqwest client cannot be built in the sandboxed
    // CI without system CA certificates.
    #[test]
    fn a_gitlab_input_is_resolved_through_the_projects_api_of_its_host() {
        assert_eq!(
            gitlab_project_api("gitlab.example.com", "group%2Fsub", "tool")
                .unwrap()
                .as_str(),
            "https://gitlab.example.com/api/v4/projects/group%2Fsub%2Ftool"
        );
    }

    #[test]
    fn flake_lock_values_stay_inside_their_url_path_segment() {
        let github = Url::parse(GITHUB_API).unwrap();
        let url = url_with_percent_encoded_path_segments(
            &github,
            &["repos", "owner", "repo", "commits", "feature/x?y#z"],
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "https://api.github.com/repos/owner/repo/commits/feature%2Fx%3Fy%23z"
        );
    }

    fn resolver_with_github_credential_against(
        server: &wiremock::MockServer,
    ) -> HttpRevisionResolver {
        let credential = crate::git::HttpsGitCredential {
            host: GITHUB_HOST.to_owned(),
            username: "x-access-token".to_owned(),
            password: "ghp_project".into(),
        };
        let loopback = gradient_util::http_validation::UserUrlDestinationAllowlist::parse(&[
            "127.0.0.0/8".to_owned(),
        ])
        .unwrap();
        let credentials =
            crate::git::GitOperationCredentials::from_ssh_key_known_hosts_and_https_credentials(
                None,
                vec![credential],
            )
            .with_guarded_http_client(
                gradient_util::http::HttpClientForUserSuppliedUrls::new(loopback).unwrap(),
            );
        HttpRevisionResolver::new(credentials).with_api_base_url(server.uri().parse().unwrap())
    }

    #[test]
    fn an_input_on_a_private_address_is_refused_before_any_request() {
        let resolver = HttpRevisionResolver::new(
            crate::git::GitOperationCredentials::default().with_guarded_http_client(
                gradient_util::http::HttpClientForUserSuppliedUrls::shared_public_only().clone(),
            ),
        );

        let error = resolver
            .gitlab_get(Url::parse("https://10.0.0.5/api/v4/projects/o%2Fr").unwrap())
            .unwrap_err();

        assert!(
            format!("{error:#}").contains("private address"),
            "{error:#}"
        );
    }

    async fn get_commit_through(server: &wiremock::MockServer) -> Result<reqwest::Response> {
        let resolver = resolver_with_github_credential_against(server);
        let url = Url::parse(&format!("{}/repos/o/r/commits/HEAD", server.uri())).unwrap();
        resolver
            .get_with_rate_limit_wait(GITHUB_HOST, || {
                resolver.github_get(url.clone(), resolver.github_token())
            })
            .await
    }

    #[tokio::test]
    async fn the_token_reads_listed_or_public_repositories_only() {
        let server = wiremock::MockServer::start().await;
        for (repository, private) in [("open", false), ("closed", true)] {
            wiremock::Mock::given(wiremock::matchers::path(format!(
                "/repos/acme/{repository}"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "private": private })),
            )
            .mount(&server)
            .await;
        }
        let mut resolver = resolver_with_github_credential_against(&server);
        resolver.git_credentials = resolver.git_credentials.restrict_to_allowed_urls(Some(
            gradient_wire::types::CredentialScope {
                hosts: Vec::new(),
                repositories: vec!["github.com/acme/app".into()],
            },
        ));

        for (repository, token) in [
            ("app", Some("ghp_project")),
            ("open", Some("ghp_project")),
            ("missing", None),
        ] {
            assert_eq!(
                resolver
                    .github_token_for_repo("acme", repository)
                    .await
                    .unwrap(),
                token,
                "{repository}"
            );
        }
        assert!(matches!(
            resolver
                .github_token_for_repo("acme", "closed")
                .await
                .unwrap_err()
                .downcast_ref(),
            Some(SourceError::RepositoryNotInProjectTasksOrAllowedHosts { .. })
        ));
    }

    fn rate_limit_reply(status: u16) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(status).insert_header("retry-after", "1")
    }

    #[tokio::test]
    async fn a_short_rate_limit_is_waited_out_and_the_request_is_sent_again_with_the_github_token()
    {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(rate_limit_reply(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::header(
            "authorization",
            "Bearer ghp_project",
        ))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .mount(&server)
        .await;

        let response = get_commit_through(&server).await.unwrap();

        assert_eq!(response.status(), 200);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_rate_limit_that_resets_later_than_five_minutes_fails_at_once_with_host_and_token_hint()
     {
        let server = wiremock::MockServer::start().await;
        let reset = chrono::Utc::now().timestamp() + 3000;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(403)
                    .insert_header("x-ratelimit-remaining", "0")
                    .insert_header("x-ratelimit-reset", reset.to_string()),
            )
            .mount(&server)
            .await;

        let error = get_commit_through(&server).await.unwrap_err().to_string();

        assert!(
            error.starts_with(
                "github.com rejected the request due to rate limiting. Limits reset at "
            ),
            "{error}"
        );
        assert!(error.contains("server-wide GitHub token"), "{error}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_rate_limit_is_waited_out_only_once() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(rate_limit_reply(429))
            .mount(&server)
            .await;

        let error = get_commit_through(&server).await.unwrap_err();

        assert!(matches!(
            error.downcast_ref(),
            Some(SourceError::HostRateLimitRefused { host, .. }) if host == GITHUB_HOST
        ));
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[test]
    fn a_gitlab_host_with_a_path_is_rejected() {
        assert!(gitlab_project_api("evil.example.com/x", "group", "tool").is_err());
    }

    #[test]
    fn git_checkout_fetches_file_url() {
        let (_tmp, repo) = make_git_repo();
        let url = RepositoryUrl::local_test_repository(&repo);
        let (rev, _, checkout) = git_checkout(
            &url,
            None,
            SubmoduleFetch::Skip,
            &crate::git::GitOperationCredentials::default(),
        )
        .unwrap();
        assert_eq!(
            rev,
            run_git_command_in_repository_with_fixed_author_and_return_trimmed_stdout(
                &repo,
                &["rev-parse", "main"]
            )
        );
        assert!(checkout.path().join("f").exists());
        assert!(!checkout.path().join(".git").exists());
    }

    #[test]
    fn git_checkout_resolves_a_branch_other_than_the_default() {
        let (_tmp, repo) = make_git_repo();
        run_git_command_in_repository_with_fixed_author_and_return_trimmed_stdout(
            &repo,
            &["checkout", "-b", "feature"],
        );
        commit_file(&repo, "g");
        run_git_command_in_repository_with_fixed_author_and_return_trimmed_stdout(
            &repo,
            &["checkout", "main"],
        );
        let url = RepositoryUrl::local_test_repository(&repo);

        let (rev, last_modified, checkout) = git_checkout(
            &url,
            Some("feature"),
            SubmoduleFetch::Skip,
            &crate::git::GitOperationCredentials::default(),
        )
        .unwrap();

        assert_eq!(
            rev,
            run_git_command_in_repository_with_fixed_author_and_return_trimmed_stdout(
                &repo,
                &["rev-parse", "feature"]
            )
        );
        assert_eq!(
            last_modified.to_string(),
            run_git_command_in_repository_with_fixed_author_and_return_trimmed_stdout(
                &repo,
                &["log", "-1", "--format=%ct", "feature"]
            )
        );
        assert!(checkout.path().join("g").exists());
    }

    #[test]
    fn git_checkout_with_ssh_key_still_clones_file_url() {
        let (_tmp, repo) = make_git_repo();
        let url = RepositoryUrl::local_test_repository(&repo);
        let ssh = crate::git::SshGitPrivateKeyKnownHostsAndObservations::new(
            "-----BEGIN OPENSSH PRIVATE KEY-----\n".into(),
            Vec::new(),
        );
        let out = git_checkout(
            &url,
            None,
            SubmoduleFetch::Skip,
            &crate::git::GitOperationCredentials::from(Some(ssh)),
        );
        assert!(
            out.is_ok(),
            "file:// clone with an ssh key failed: {:?}",
            out.err()
        );
    }
}
