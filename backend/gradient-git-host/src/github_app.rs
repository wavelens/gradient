/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::client::{HostClient, HostError, validated_public_github_api_base_url};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use gradient_types::SecretString;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_util::http_base_url::ValidatedHttpBaseUrl;
use hmac::{Hmac, KeyInit, Mac};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;
use tracing::{debug, warn};

type HmacSha256 = Hmac<Sha256>;

#[derive(Serialize, Deserialize)]
struct AppClaims {
    iat: u64,
    exp: u64,
    iss: String,
}

/// GitHub App manifests return PKCS#1 keys; PKCS#8 keys are accepted as well.
pub fn generate_jwt(app_id: u64, private_key_pem: &str) -> Result<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system time before epoch")?
        .as_secs();
    let claims = AppClaims {
        iat: now - 60,
        exp: now + 600,
        iss: app_id.to_string(),
    };
    let key = EncodingKey::from_rsa_pem(private_key_pem.as_bytes())
        .context("parse GitHub App private key PEM")?;
    encode(&Header::new(Algorithm::RS256), &claims, &key).context("sign GitHub App JWT")
}

#[derive(Deserialize)]
struct InstallationTokenResponse {
    token: String,
    expires_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct InstallationTokenRequest<'a> {
    repositories: [&'a str; 1],
    permissions: HashMap<&'static str, &'static str>,
}

const INSTALLATION_TOKEN_EXPIRY_MARGIN: chrono::TimeDelta = chrono::TimeDelta::minutes(10);

static INSTALLATION_TOKEN_CACHE: LazyLock<GitHubAppTokenCache> =
    LazyLock::new(GitHubAppTokenCache::default);

struct InstallationTokenCacheEntry {
    token: SecretString,
    refresh_at: DateTime<Utc>,
}

type InstallationTokenKey = (u64, i64, Option<String>);

type LockedInstallationToken = Arc<tokio::sync::Mutex<Option<InstallationTokenCacheEntry>>>;

#[derive(Default)]
struct GitHubAppTokenCache(Mutex<HashMap<InstallationTokenKey, LockedInstallationToken>>);

impl GitHubAppTokenCache {
    fn entry(&self, key: &InstallationTokenKey) -> LockedInstallationToken {
        Arc::clone(
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(key.clone())
                .or_default(),
        )
    }

    async fn get_or_fetch_token<F>(
        &self,
        key: &InstallationTokenKey,
        fetch: impl FnOnce() -> F,
    ) -> Result<(SecretString, bool)>
    where
        F: Future<Output = Result<(SecretString, DateTime<Utc>)>>,
    {
        let entry = self.entry(key);
        let mut entry = entry.lock().await;
        if let Some(cached) = entry
            .as_ref()
            .filter(|cached| Utc::now() < cached.refresh_at)
        {
            return Ok((cached.token.clone(), true));
        }
        let (token, expires_at) = fetch().await?;
        *entry = Some(InstallationTokenCacheEntry {
            token: token.clone(),
            refresh_at: expires_at - INSTALLATION_TOKEN_EXPIRY_MARGIN,
        });
        Ok((token, false))
    }

    async fn remove_refused_token(&self, key: &InstallationTokenKey, refused: &SecretString) {
        let entry = self.entry(key);
        let mut entry = entry.lock().await;
        if entry
            .as_ref()
            .is_some_and(|cached| cached.token.expose() == refused.expose())
        {
            *entry = None;
        }
    }

    async fn call_with_token_refresh<T, FetchFuture, CallFuture>(
        &self,
        key: &InstallationTokenKey,
        fetch: impl Fn() -> FetchFuture,
        call: impl Fn(SecretString) -> CallFuture,
    ) -> Result<T>
    where
        FetchFuture: Future<Output = Result<(SecretString, DateTime<Utc>)>>,
        CallFuture: Future<Output = Result<T>>,
    {
        let (token, was_cached) = self.get_or_fetch_token(key, &fetch).await?;
        let result = call(token.clone()).await;
        let refused = result.as_ref().is_err_and(|error| {
            error
                .chain()
                .find_map(|cause| cause.downcast_ref::<HostError>())
                .is_some_and(HostError::is_token_access_refused)
        });
        if !refused {
            return result;
        }
        self.remove_refused_token(key, &token).await;
        if !was_cached {
            return result;
        }
        let (token, _) = self.get_or_fetch_token(key, &fetch).await?;
        call(token).await
    }
}

pub async fn get_repository_read_token(
    client: &HttpClientForUserSuppliedUrls,
    app_id: u64,
    private_key_file: &str,
    installation_id: i64,
    repository_name: &str,
) -> Result<SecretString> {
    let key = (
        app_id,
        installation_id,
        Some(repository_name.to_lowercase()),
    );
    let (token, _) = INSTALLATION_TOKEN_CACHE
        .get_or_fetch_token(&key, || async {
            let private_key_pem = tokio::fs::read_to_string(private_key_file)
                .await
                .context("read GitHub App private key")?;
            let app_api = app_api(client, app_id, &private_key_pem)?;
            request_repository_read_token(&app_api, installation_id, repository_name).await
        })
        .await?;
    Ok(token)
}

pub(crate) async fn with_installation_client_retry<T, F>(
    client: &HttpClientForUserSuppliedUrls,
    api_base_url: &ValidatedHttpBaseUrl,
    app_id: u64,
    private_key_pem: &str,
    installation_id: i64,
    call: impl Fn(HostClient) -> F,
) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    INSTALLATION_TOKEN_CACHE
        .call_with_token_refresh(
            &(app_id, installation_id, None),
            || async {
                let token =
                    get_installation_token(client, app_id, private_key_pem, installation_id)
                        .await
                        .context("mint GitHub App installation token")?;
                Ok((token.token.into(), token.expires_at))
            },
            |token| {
                call(HostClient::github(
                    client.clone(),
                    api_base_url.clone(),
                    token.expose(),
                ))
            },
        )
        .await
}

async fn request_repository_read_token(
    app_api: &HostClient,
    installation_id: i64,
    repository_name: &str,
) -> Result<(SecretString, DateTime<Utc>)> {
    debug!(
        installation_id,
        "requesting GitHub App read token for one repository"
    );
    let response: InstallationTokenResponse = app_api
        .post_json(
            &format!("/app/installations/{installation_id}/access_tokens"),
            &InstallationTokenRequest {
                repositories: [repository_name],
                permissions: HashMap::from([("contents", "read")]),
            },
        )
        .await?;
    Ok((response.token.into(), response.expires_at))
}

async fn get_installation_token(
    client: &HttpClientForUserSuppliedUrls,
    app_id: u64,
    private_key_pem: &str,
    installation_id: i64,
) -> Result<InstallationTokenResponse> {
    let jwt = generate_jwt(app_id, private_key_pem)?;

    debug!(installation_id, "requesting GitHub App installation token");

    Ok(
        HostClient::github(client.clone(), validated_public_github_api_base_url(), jwt)
            .post_json_empty(&format!(
                "/app/installations/{installation_id}/access_tokens"
            ))
            .await?,
    )
}

#[derive(Deserialize)]
struct InstallationResponse {
    account: InstallationAccount,
}

#[derive(Deserialize)]
struct InstallationAccount {
    login: String,
}

#[derive(Deserialize)]
struct AppResponse {
    html_url: String,
}

pub async fn get_installation(
    client: &HttpClientForUserSuppliedUrls,
    app_id: u64,
    private_key_pem: &str,
    installation_id: i64,
) -> Result<String> {
    let installation: InstallationResponse = app_get(
        client,
        app_id,
        private_key_pem,
        &format!("app/installations/{installation_id}"),
    )
    .await?;
    Ok(installation.account.login)
}

#[derive(Deserialize)]
struct RepositoryInstallation {
    id: i64,
    account: InstallationAccount,
}

/// The installation id and account login of the App on `owner/repo`, or `None` when the App has no access to it.
pub async fn get_repository_installation(
    client: &HttpClientForUserSuppliedUrls,
    app_id: u64,
    private_key_pem: &str,
    full_name: &str,
) -> Result<Option<(i64, String)>> {
    let installation =
        fetch_repository_installation(&app_api(client, app_id, private_key_pem)?, full_name)
            .await?;
    Ok(installation.map(|i| (i.id, i.account.login)))
}

fn app_api(
    client: &HttpClientForUserSuppliedUrls,
    app_id: u64,
    private_key_pem: &str,
) -> Result<HostClient> {
    Ok(HostClient::github(
        client.clone(),
        validated_public_github_api_base_url(),
        generate_jwt(app_id, private_key_pem)?,
    )
    .with_user_agent("gradient"))
}

async fn fetch_repository_installation(
    app_api: &HostClient,
    full_name: &str,
) -> Result<Option<RepositoryInstallation>> {
    Ok(app_api
        .get_json_optional(&format!("/repos/{full_name}/installation"))
        .await?)
}

async fn installation_can_access_repo(
    app_api: &HostClient,
    installation_id: i64,
    owner: &str,
    repo: &str,
) -> Result<bool> {
    Ok(
        fetch_repository_installation(app_api, &format!("{owner}/{repo}"))
            .await?
            .is_some_and(|installation| installation.id == installation_id),
    )
}

#[derive(Deserialize)]
struct GitHubUser {
    login: String,
}

#[derive(Deserialize)]
struct CollaboratorPermission {
    permission: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserPushAccess {
    CanPush,
    NoPushAccess,
    RepositoryNotInInstallation,
}

fn permission_allows_push(permission: &str) -> bool {
    matches!(permission, "admin" | "write")
}

pub async fn user_can_push(
    client: &HttpClientForUserSuppliedUrls,
    app_id: u64,
    private_key_pem: &str,
    installation_id: i64,
    github_user_id: u64,
    owner: &str,
    repo: &str,
) -> Result<UserPushAccess> {
    let app_api = app_api(client, app_id, private_key_pem)?;
    if !installation_can_access_repo(&app_api, installation_id, owner, repo).await? {
        return Ok(UserPushAccess::RepositoryNotInInstallation);
    }
    with_installation_client_retry(
        client,
        &validated_public_github_api_base_url(),
        app_id,
        private_key_pem,
        installation_id,
        |api| async move {
            let api = api.with_user_agent("gradient");
            check_collaborator_access(&api, github_user_id, owner, repo).await
        },
    )
    .await
}

async fn check_collaborator_access(
    api: &HostClient,
    github_user_id: u64,
    owner: &str,
    repo: &str,
) -> Result<UserPushAccess> {
    let Some(user) = api
        .get_json_optional::<GitHubUser>(&format!("/user/{github_user_id}"))
        .await?
    else {
        return Ok(UserPushAccess::NoPushAccess);
    };
    let permission: Option<CollaboratorPermission> = api
        .get_json_optional(&format!(
            "/repos/{owner}/{repo}/collaborators/{}/permission",
            user.login
        ))
        .await?;
    Ok(
        if permission.is_some_and(|permission| permission_allows_push(&permission.permission)) {
            UserPushAccess::CanPush
        } else {
            UserPushAccess::NoPushAccess
        },
    )
}

#[derive(Clone)]
pub struct InstallationTokenClient {
    api: HostClient,
}

impl InstallationTokenClient {
    pub async fn new_for_installation(
        client: &HttpClientForUserSuppliedUrls,
        app_id: u64,
        private_key_pem: &str,
        installation_id: i64,
    ) -> Result<Self> {
        let token =
            get_installation_token(client, app_id, private_key_pem, installation_id).await?;
        Ok(Self {
            api: HostClient::github(
                client.clone(),
                validated_public_github_api_base_url(),
                token.token,
            )
            .with_user_agent("gradient"),
        })
    }

    pub async fn has_flake_nix(&self, full_name: &str, git_ref: Option<&str>) -> Result<bool> {
        check_flake_nix_exists(&self.api, full_name, git_ref).await
    }

    pub async fn list_installation_repositories(&self) -> Result<Vec<InstallationRepository>> {
        #[derive(Deserialize)]
        struct Page {
            repositories: Vec<InstallationRepository>,
        }
        let mut repositories = Vec::new();
        for page in 1.. {
            let Page {
                repositories: found,
            } = self
                .api
                .get_json(&format!(
                    "/installation/repositories?per_page={REPOSITORIES_PER_PAGE}&page={page}"
                ))
                .await?;
            let last_page = found.len() < REPOSITORIES_PER_PAGE;
            repositories.extend(found);
            if last_page {
                break;
            }
        }
        Ok(repositories)
    }
}

const REPOSITORIES_PER_PAGE: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct InstallationRepository {
    pub full_name: String,
    #[serde(default)]
    pub archived: bool,
}

async fn check_flake_nix_exists(
    api: &HostClient,
    full_name: &str,
    git_ref: Option<&str>,
) -> Result<bool> {
    let path = match git_ref {
        Some(git_ref) => format!("/repos/{full_name}/contents/flake.nix?ref={git_ref}"),
        None => format!("/repos/{full_name}/contents/flake.nix"),
    };
    Ok(api
        .get_json_optional::<serde_json::Value>(&path)
        .await?
        .is_some())
}

pub async fn get_app_page_url(
    client: &HttpClientForUserSuppliedUrls,
    app_id: u64,
    private_key_pem: &str,
) -> Result<String> {
    let app: AppResponse = app_get(client, app_id, private_key_pem, "app").await?;
    Ok(app.html_url.trim_end_matches('/').to_owned())
}

pub fn install_url(app_page_url: &str) -> String {
    format!("{}/installations/new", app_page_url.trim_end_matches('/'))
}

const GITHUB_APP_PAGE_URL_LOOKUP_RETRY_DELAY_AFTER_FAILURE: Duration = Duration::from_secs(300);
const GITHUB_APP_PAGE_URL_LOOKUP_INTERVAL_AFTER_FOUND: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Default)]
struct GitHubAppPageUrlLookupState {
    page_url: Option<String>,
    last_page_url_lookup_finished_at: Option<tokio::time::Instant>,
    page_url_lookup_task_is_running: bool,
}

#[derive(Debug, Default)]
pub struct GitHubAppPageUrlCache(Mutex<GitHubAppPageUrlLookupState>);

impl GitHubAppPageUrlCache {
    pub fn get_cached_page_url_and_start_background_lookup_when_stale_or_missing<F>(
        self: &Arc<Self>,
        shutdown: &gradient_util::shutdown::Shutdown,
        look_up: impl FnOnce() -> F,
    ) -> Option<String>
    where
        F: Future<Output = Result<String>> + Send + 'static,
    {
        let mut state = self.lock_page_url_lookup_state();
        let delay = if state.page_url.is_some() {
            GITHUB_APP_PAGE_URL_LOOKUP_INTERVAL_AFTER_FOUND
        } else {
            GITHUB_APP_PAGE_URL_LOOKUP_RETRY_DELAY_AFTER_FAILURE
        };
        let lookup_due = state
            .last_page_url_lookup_finished_at
            .is_none_or(|at| at.elapsed() >= delay);
        if lookup_due && !state.page_url_lookup_task_is_running {
            state.page_url_lookup_task_is_running = true;
            let finish = PageUrlLookupFinishOnDrop(Arc::clone(self));
            let lookup = look_up();
            shutdown.spawn(async move {
                let result = lookup.await;
                finish.store_page_url(result);
            });
        }
        state.page_url.clone()
    }

    fn lock_page_url_lookup_state(&self) -> MutexGuard<'_, GitHubAppPageUrlLookupState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct PageUrlLookupFinishOnDrop(Arc<GitHubAppPageUrlCache>);

impl PageUrlLookupFinishOnDrop {
    fn store_page_url(self, result: Result<String>) {
        match result {
            Ok(url) => {
                self.0.lock_page_url_lookup_state().page_url =
                    Some(url.trim_end_matches('/').to_owned());
            }
            Err(e) => warn!(error = %e, "Failed to look up the page for the GitHub App."),
        }
    }
}

impl Drop for PageUrlLookupFinishOnDrop {
    fn drop(&mut self) {
        let mut state = self.0.lock_page_url_lookup_state();
        state.last_page_url_lookup_finished_at = Some(tokio::time::Instant::now());
        state.page_url_lookup_task_is_running = false;
    }
}

async fn app_get<T: serde::de::DeserializeOwned>(
    client: &HttpClientForUserSuppliedUrls,
    app_id: u64,
    private_key_pem: &str,
    path: &str,
) -> Result<T> {
    Ok(app_api(client, app_id, private_key_pem)?
        .get_json(&format!("/{path}"))
        .await?)
}

pub fn verify_github_signature(secret: &str, signature_header: &str, body: &[u8]) -> bool {
    let expected_hex = match signature_header.strip_prefix("sha256=") {
        Some(h) => h,
        None => return false,
    };

    let Ok(expected_bytes) = hex::decode(expected_hex) else {
        return false;
    };

    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected_bytes).is_ok()
}

pub fn verify_gitea_signature(secret: &str, signature_header: &str, body: &[u8]) -> bool {
    let Ok(expected_bytes) = hex::decode(signature_header.trim()) else {
        return false;
    };

    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected_bytes).is_ok()
}

pub fn verify_request_against_plaintext_secret(
    secret: &str,
    headers: &http::HeaderMap,
    body: &[u8],
) -> bool {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let token_matches = |token: &str| bool::from(token.as_bytes().ct_eq(secret.as_bytes()));
    let gitea_signature_matches = |signature: &str| verify_gitea_signature(secret, signature, body);

    !secret.is_empty()
        && (header("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .is_some_and(token_matches)
            || header("x-hub-signature-256")
                .is_some_and(|signature| verify_github_signature(secret, signature, body))
            || header("x-forgejo-signature").is_some_and(gitea_signature_matches)
            || header("x-gitea-signature").is_some_and(gitea_signature_matches)
            || header("x-gitlab-token").is_some_and(token_matches))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const EXAMPLE_GITHUB_APP_PAGE_URL: &str = "https://github.com/apps/gradient";

    fn get_cached_page_url_and_count_started_background_lookups(
        cache: &Arc<GitHubAppPageUrlCache>,
        lookups: &Arc<AtomicUsize>,
        lookup: impl Future<Output = Result<String>> + Send + 'static,
    ) -> Option<String> {
        let lookups = Arc::clone(lookups);
        cache.get_cached_page_url_and_start_background_lookup_when_stale_or_missing(
            &gradient_util::shutdown::Shutdown::new(),
            move || {
                lookups.fetch_add(1, Ordering::SeqCst);
                lookup
            },
        )
    }

    async fn lookup_page_url_with_trailing_slash_succeeds() -> Result<String> {
        Ok(format!("{EXAMPLE_GITHUB_APP_PAGE_URL}/"))
    }

    async fn page_url_lookup_fails_when_github_is_unreachable() -> Result<String> {
        anyhow::bail!("GitHub is unreachable")
    }

    async fn wait_until_cache_lookup_task_finishes(cache: &GitHubAppPageUrlCache) {
        while cache
            .lock_page_url_lookup_state()
            .page_url_lookup_task_is_running
        {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn github_app_page_url_cache_returns_none_while_pending_starts_one_lookup_and_returns_url_without_new_lookup()
     {
        let cache = Arc::new(GitHubAppPageUrlCache::default());
        let lookups = Arc::new(AtomicUsize::new(0));
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let pending = async move {
            released.await?;
            lookup_page_url_with_trailing_slash_succeeds().await
        };

        assert_eq!(
            get_cached_page_url_and_count_started_background_lookups(&cache, &lookups, pending),
            None
        );
        assert_eq!(
            get_cached_page_url_and_count_started_background_lookups(
                &cache,
                &lookups,
                lookup_page_url_with_trailing_slash_succeeds()
            ),
            None
        );
        assert_eq!(lookups.load(Ordering::SeqCst), 1);

        release.send(()).unwrap();
        wait_until_cache_lookup_task_finishes(&cache).await;
        let cached = get_cached_page_url_and_count_started_background_lookups(
            &cache,
            &lookups,
            page_url_lookup_fails_when_github_is_unreachable(),
        );
        assert_eq!(cached.as_deref(), Some(EXAMPLE_GITHUB_APP_PAGE_URL));
        assert_eq!(lookups.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_lookup_waits_for_refresh_interval_before_next_lookup() {
        let cache = Arc::new(GitHubAppPageUrlCache::default());
        let lookups = Arc::new(AtomicUsize::new(0));

        assert_eq!(
            get_cached_page_url_and_count_started_background_lookups(
                &cache,
                &lookups,
                page_url_lookup_fails_when_github_is_unreachable()
            ),
            None
        );
        wait_until_cache_lookup_task_finishes(&cache).await;
        assert_eq!(
            get_cached_page_url_and_count_started_background_lookups(
                &cache,
                &lookups,
                lookup_page_url_with_trailing_slash_succeeds()
            ),
            None
        );
        assert_eq!(lookups.load(Ordering::SeqCst), 1);

        tokio::time::advance(GITHUB_APP_PAGE_URL_LOOKUP_RETRY_DELAY_AFTER_FAILURE).await;
        assert_eq!(
            get_cached_page_url_and_count_started_background_lookups(
                &cache,
                &lookups,
                lookup_page_url_with_trailing_slash_succeeds()
            ),
            None
        );
        assert_eq!(lookups.load(Ordering::SeqCst), 2);
        wait_until_cache_lookup_task_finishes(&cache).await;
        let cached = get_cached_page_url_and_count_started_background_lookups(
            &cache,
            &lookups,
            page_url_lookup_fails_when_github_is_unreachable(),
        );
        assert_eq!(cached.as_deref(), Some(EXAMPLE_GITHUB_APP_PAGE_URL));
    }

    #[tokio::test(start_paused = true)]
    async fn found_page_url_is_refreshed_after_one_day_and_last_found_url_is_returned_until_renamed_app_url_refresh_succeeds()
     {
        let cache = Arc::new(GitHubAppPageUrlCache::default());
        let lookups = Arc::new(AtomicUsize::new(0));
        let renamed = "https://github.com/apps/gradient-renamed";

        get_cached_page_url_and_count_started_background_lookups(
            &cache,
            &lookups,
            lookup_page_url_with_trailing_slash_succeeds(),
        );
        wait_until_cache_lookup_task_finishes(&cache).await;
        tokio::time::advance(GITHUB_APP_PAGE_URL_LOOKUP_RETRY_DELAY_AFTER_FAILURE).await;
        let cached = get_cached_page_url_and_count_started_background_lookups(
            &cache,
            &lookups,
            page_url_lookup_fails_when_github_is_unreachable(),
        );
        assert_eq!(cached.as_deref(), Some(EXAMPLE_GITHUB_APP_PAGE_URL));
        assert_eq!(lookups.load(Ordering::SeqCst), 1);

        tokio::time::advance(GITHUB_APP_PAGE_URL_LOOKUP_INTERVAL_AFTER_FOUND).await;
        let cached = get_cached_page_url_and_count_started_background_lookups(
            &cache,
            &lookups,
            page_url_lookup_fails_when_github_is_unreachable(),
        );
        assert_eq!(cached.as_deref(), Some(EXAMPLE_GITHUB_APP_PAGE_URL));
        assert_eq!(lookups.load(Ordering::SeqCst), 2);
        wait_until_cache_lookup_task_finishes(&cache).await;

        tokio::time::advance(GITHUB_APP_PAGE_URL_LOOKUP_INTERVAL_AFTER_FOUND).await;
        let cached = get_cached_page_url_and_count_started_background_lookups(
            &cache,
            &lookups,
            async move { Ok(renamed.to_owned()) },
        );
        assert_eq!(cached.as_deref(), Some(EXAMPLE_GITHUB_APP_PAGE_URL));
        assert_eq!(lookups.load(Ordering::SeqCst), 3);
        wait_until_cache_lookup_task_finishes(&cache).await;
        let cached = get_cached_page_url_and_count_started_background_lookups(
            &cache,
            &lookups,
            page_url_lookup_fails_when_github_is_unreachable(),
        );
        assert_eq!(cached.as_deref(), Some(renamed));
        assert_eq!(lookups.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn panicking_lookup_clears_lookup_running_flag() {
        let cache = Arc::new(GitHubAppPageUrlCache::default());
        let lookups = Arc::new(AtomicUsize::new(0));

        get_cached_page_url_and_count_started_background_lookups(&cache, &lookups, async {
            panic!("lookup panicked")
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            wait_until_cache_lookup_task_finishes(&cache),
        )
        .await
        .expect("the running flag stays set after the lookup panicked");
        assert!(
            cache
                .lock_page_url_lookup_state()
                .last_page_url_lookup_finished_at
                .is_some()
        );
    }

    const TEST_RSA_PEM_PKCS1: &str = "-----BEGIN RSA PRIVATE KEY-----\n\
MIIEpAIBAAKCAQEAvGqpmY6nUPo1IQU0QWdpgD+9mJ6w0MqGk6ldyOLNlfieQust\n\
Q7A+ttid4QSZdLM2my7w9+hGIvl0NtZgLh+zu5oebjurJaXBLZJFDv+daTCi5OfG\n\
5LWue63ucWUezmRI8ulV/JdJlDZuftVPulpn44bZUvX86A4pxGF59gFcvdFOe+1q\n\
y9Mn+J1nmt06jMT2s27FfRX63aMCK4HwNmAeve7wAJmgcOPFaSS/rypo2dNwr02R\n\
0iJ4p4kzeCK3W0h1reqkQOBu7yMZ+tzzA+XXaNCotJhCvWOCJPjgX0tp/5QfV7Wc\n\
hUittbY/8a5mYqEkq86kaN+cTmzWq4orVrAiAwIDAQABAoIBAAT3ywEBgefgsQXt\n\
3TLcRyvagmVDyeW3cVTzYkWptUH/DC03hjoCq6SmkYMdW+53yzjMRA5FUZQaf7Xy\n\
cRbGPzbzGVpOuHSFqlJJSQjcNIpRffoLInNlVvRr4Z2bzPQkMMg23s2KL6Z4yPEP\n\
Lsr7F0IojBJj6gc0WGWVLGIQJyHaF1r4fwGnsTuzd+9CRCUzzkrs2OzlAau/r7DW\n\
u/+lxN7lsUGEoXX6AEEoRaQQpCJMfWfF+4qMYSNKOTbjXzCfVJlgKuUntofkZp28\n\
E60MGcKgNLJSnwsACDuQlLdV1CRVoDniEe3NDBC8Jmd5Z+6Pk8V4CsbLlkeTw19J\n\
6lNTvgECgYEA7B/Esq++e2D9Z+kOLkRPCtiLfnPxE+gMaT5SRLSi2kTxrhcHHQo1\n\
mebRfDhxmSWTy6UzkFNXJErkBdt0NvehMBW9W8RkjeMTITIRGcfj67Psw1KeRg0w\n\
2l8ZcV3n+FK03ksEqKrfabpM8ZIzk6yQvQYhrYY16uj/w325AQHSnK8CgYEAzEbZ\n\
BNP6LBbtrrKq/PRR2RR/JscUhamJDP8ygkPZCuR2H6izQdRjw+4ZXhSbJvjlnUv4\n\
VGEtJ1+z6xO0tlDo3mDzwvT8hKlB+HfOAoyiGO6sSu8dVx1fNqXAk8IyVhh2SDvC\n\
KmQLXAOs/T5SnWH9GK1oL/JQDV8ykFtBhNBpLO0CgYEAvrheQVIQkkliBTdKW/aS\n\
vZjw+z+c3s5UkAFlo9cfnxuG9m3lMgCYEOpOFH7myqN+gEO8pXubbFYNXenHMcrM\n\
aDF3FJNKAQ0D25E8HM3G/BAFUjL+YmivKAMeYuJNxtbO/qorZi02bYisM4c6n7IH\n\
6pX0R9ua21Y9l+KJtxWIz0MCgYBrLhkb8WTn0TfwW4pfool3TsvQOtBHuUZRbWzA\n\
8HxmvKxFvCwhtCCMYtcoh8NIVXuUZpHrI/mfGRW7l+FPb3BfjZsYhZYgvPYCOkn7\n\
CHLchg4cWw2X8a9NavZ6EIB8r+UPzVr5Bvj21G7liNesAAfd9M4fqhHakkJjf54G\n\
45rrmQKBgQDg7azTjviSvCHtHoACrp7mxilXiRLZr7uw1nwQqdmoG7XzAOJyP7eq\n\
oCGBlwuA8ua+p+yGr8GB8VpOc+3clnpn7KDtlej4CBqSQrNrB77MgWne6k7HEcD1\n\
5VwGx5Cr2GK8iOkwH9vw2kPrxHYhSosPPCuf6BXjBa+7Mgkikz3kAw==\n\
-----END RSA PRIVATE KEY-----\n";

    const TEST_RSA_PEM: &str = "-----BEGIN PRIVATE KEY-----\n\
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQC8aqmZjqdQ+jUh\n\
BTRBZ2mAP72YnrDQyoaTqV3I4s2V+J5C6y1DsD622J3hBJl0szabLvD36EYi+XQ2\n\
1mAuH7O7mh5uO6slpcEtkkUO/51pMKLk58bkta57re5xZR7OZEjy6VX8l0mUNm5+\n\
1U+6WmfjhtlS9fzoDinEYXn2AVy90U577WrL0yf4nWea3TqMxPazbsV9FfrdowIr\n\
gfA2YB697vAAmaBw48VpJL+vKmjZ03CvTZHSIniniTN4IrdbSHWt6qRA4G7vIxn6\n\
3PMD5ddo0Ki0mEK9Y4Ik+OBfS2n/lB9XtZyFSK21tj/xrmZioSSrzqRo35xObNar\n\
iitWsCIDAgMBAAECggEABPfLAQGB5+CxBe3dMtxHK9qCZUPJ5bdxVPNiRam1Qf8M\n\
LTeGOgKrpKaRgx1b7nfLOMxEDkVRlBp/tfJxFsY/NvMZWk64dIWqUklJCNw0ilF9\n\
+gsic2VW9GvhnZvM9CQwyDbezYovpnjI8Q8uyvsXQiiMEmPqBzRYZZUsYhAnIdoX\n\
Wvh/AaexO7N370JEJTPOSuzY7OUBq7+vsNa7/6XE3uWxQYShdfoAQShFpBCkIkx9\n\
Z8X7ioxhI0o5NuNfMJ9UmWAq5Se2h+RmnbwTrQwZwqA0slKfCwAIO5CUt1XUJFWg\n\
OeIR7c0MELwmZ3ln7o+TxXgKxsuWR5PDX0nqU1O+AQKBgQDsH8Syr757YP1n6Q4u\n\
RE8K2It+c/ET6AxpPlJEtKLaRPGuFwcdCjWZ5tF8OHGZJZPLpTOQU1ckSuQF23Q2\n\
96EwFb1bxGSN4xMhMhEZx+Prs+zDUp5GDTDaXxlxXef4UrTeSwSoqt9pukzxkjOT\n\
rJC9BiGthjXq6P/DfbkBAdKcrwKBgQDMRtkE0/osFu2usqr89FHZFH8mxxSFqYkM\n\
/zKCQ9kK5HYfqLNB1GPD7hleFJsm+OWdS/hUYS0nX7PrE7S2UOjeYPPC9PyEqUH4\n\
d84CjKIY7qxK7x1XHV82pcCTwjJWGHZIO8IqZAtcA6z9PlKdYf0YrWgv8lANXzKQ\n\
W0GE0Gks7QKBgQC+uF5BUhCSSWIFN0pb9pK9mPD7P5zezlSQAWWj1x+fG4b2beUy\n\
AJgQ6k4UfubKo36AQ7yle5tsVg1d6ccxysxoMXcUk0oBDQPbkTwczcb8EAVSMv5i\n\
aK8oAx5i4k3G1s7+qitmLTZtiKwzhzqfsgfqlfRH25rbVj2X4om3FYjPQwKBgGsu\n\
GRvxZOfRN/Bbil+iiXdOy9A60Ee5RlFtbMDwfGa8rEW8LCG0IIxi1yiHw0hVe5Rm\n\
kesj+Z8ZFbuX4U9vcF+NmxiFliC89gI6SfsIctyGDhxbDZfxr01q9noQgHyv5Q/N\n\
WvkG+PbUbuWI16wAB930zh+qEdqSQmN/ngbjmuuZAoGBAODtrNOO+JK8Ie0egAKu\n\
nubGKVeJEtmvu7DWfBCp2agbtfMA4nI/t6qgIYGXC4Dy5r6n7IavwYHxWk5z7dyW\n\
emfsoO2V6PgIGpJCs2sHvsyBad7qTscRwPXlXAbHkKvYYryI6TAf2/DaQ+vEdiFK\n\
iw88K5/oFeMFr7syCSKTPeQD\n\
-----END PRIVATE KEY-----\n";

    #[test]
    fn generate_jwt_rejects_invalid_pem() {
        assert!(
            generate_jwt(1, "not a pem").is_err(),
            "expected Err for invalid PEM"
        );
    }

    const TEST_RSA_PUBLIC_PEM: &str = "-----BEGIN PUBLIC KEY-----\n\
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAvGqpmY6nUPo1IQU0QWdp\n\
gD+9mJ6w0MqGk6ldyOLNlfieQustQ7A+ttid4QSZdLM2my7w9+hGIvl0NtZgLh+z\n\
u5oebjurJaXBLZJFDv+daTCi5OfG5LWue63ucWUezmRI8ulV/JdJlDZuftVPulpn\n\
44bZUvX86A4pxGF59gFcvdFOe+1qy9Mn+J1nmt06jMT2s27FfRX63aMCK4HwNmAe\n\
ve7wAJmgcOPFaSS/rypo2dNwr02R0iJ4p4kzeCK3W0h1reqkQOBu7yMZ+tzzA+XX\n\
aNCotJhCvWOCJPjgX0tp/5QfV7WchUittbY/8a5mYqEkq86kaN+cTmzWq4orVrAi\n\
AwIDAQAB\n\
-----END PUBLIC KEY-----\n";

    #[test]
    fn generate_jwt_signs_pkcs1_and_pkcs8_keys_that_verify() {
        use jsonwebtoken::{DecodingKey, Validation, decode};

        let key = DecodingKey::from_rsa_pem(TEST_RSA_PUBLIC_PEM.as_bytes()).unwrap();
        let validation = Validation::new(Algorithm::RS256);
        for (app_id, pem) in [(7, TEST_RSA_PEM_PKCS1), (42, TEST_RSA_PEM)] {
            let jwt = generate_jwt(app_id, pem).expect("key must be accepted");
            let claims = decode::<AppClaims>(&jwt, &key, &validation)
                .expect("signature must verify")
                .claims;
            assert_eq!(claims.iss, app_id.to_string());
            assert_eq!(claims.exp - claims.iat, 660);
        }
    }

    fn compute_github_sig(secret: &str, body: &[u8]) -> String {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    fn compute_gitea_sig(secret: &str, body: &[u8]) -> String {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    #[test]
    fn verify_github_signature_accepts_only_its_own_hmac() {
        let body = b"hello world";
        let sig = compute_github_sig("my-secret", body);
        assert!(verify_github_signature("my-secret", &sig, body));
        let empty = compute_github_sig("secret", b"");
        assert!(verify_github_signature("secret", &empty, b""));
    }

    #[test]
    fn verify_github_signature_rejects_mismatch_or_malformed_header() {
        let body = b"body";
        let wrong_body = compute_github_sig("my-secret", b"original");
        let wrong_secret = compute_github_sig("correct-secret", body);
        let bare = compute_gitea_sig("secret", body);
        let wrong_prefix = format!("sha1={bare}");
        let cases: [(&str, &str, &[u8]); 6] = [
            ("my-secret", &wrong_body, b"tampered"),
            ("wrong-secret", &wrong_secret, body),
            ("secret", &bare, body),
            ("secret", "sha256=ZZZZ", body),
            ("secret", "", body),
            ("secret", &wrong_prefix, body),
        ];
        for (secret, sig, payload) in cases {
            assert!(!verify_github_signature(secret, sig, payload), "{sig}");
        }
    }

    #[test]
    fn verify_gitea_signature_accepts_its_hmac_and_trims_whitespace() {
        let body = b"payload";
        let sig = compute_gitea_sig("secret", body);
        assert!(verify_gitea_signature("secret", &sig, body));
        assert!(verify_gitea_signature("secret", &format!("{sig}  "), body));
    }

    #[test]
    fn verify_gitea_signature_rejects_mismatch_or_malformed_header() {
        let body = b"body";
        let wrong_secret = compute_gitea_sig("correct", body);
        for (secret, sig) in [
            ("wrong", wrong_secret.as_str()),
            ("secret", "ZZZZ"),
            ("secret", ""),
        ] {
            assert!(!verify_gitea_signature(secret, sig, body), "{sig}");
        }
    }

    fn header_map_from_header_name_value_pairs(pairs: &[(&'static str, &str)]) -> http::HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| {
                (
                    http::HeaderName::from_static(name),
                    http::HeaderValue::from_str(value).unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn test_bearer_header_accepts_matching_plaintext_secret_and_rejects_equal_length_wrong_secret()
    {
        let accepted =
            header_map_from_header_name_value_pairs(&[("authorization", "Bearer s3cret")]);
        let wrong = header_map_from_header_name_value_pairs(&[("authorization", "Bearer s3creT")]);
        let no_prefix = header_map_from_header_name_value_pairs(&[("authorization", "s3cret")]);
        assert!(verify_request_against_plaintext_secret(
            "s3cret", &accepted, b""
        ));
        assert!(!verify_request_against_plaintext_secret(
            "s3cret", &wrong, b""
        ));
        assert!(!verify_request_against_plaintext_secret(
            "s3cret", &no_prefix, b""
        ));
    }

    #[test]
    fn x_hub_signature_256_accepts_right_secret_and_rejects_other_secret() {
        let body = b"{}";
        let sig = compute_github_sig("s3cret", body);
        let headers = header_map_from_header_name_value_pairs(&[("x-hub-signature-256", &sig)]);
        assert!(verify_request_against_plaintext_secret(
            "s3cret", &headers, body
        ));
        assert!(!verify_request_against_plaintext_secret(
            "other", &headers, body
        ));

        let with_wrong_bearer = header_map_from_header_name_value_pairs(&[
            ("authorization", "Bearer x"),
            ("x-hub-signature-256", &sig),
        ]);
        assert!(verify_request_against_plaintext_secret(
            "s3cret",
            &with_wrong_bearer,
            body
        ));
    }

    #[test]
    fn rejects_request_when_every_presented_credential_is_wrong() {
        let body = b"{}";
        let headers = header_map_from_header_name_value_pairs(&[
            ("authorization", "Bearer x"),
            ("x-hub-signature-256", &compute_github_sig("other", body)),
            ("x-gitea-signature", &compute_gitea_sig("other", body)),
            ("x-gitlab-token", "s3creT"),
        ]);
        assert!(!verify_request_against_plaintext_secret(
            "s3cret", &headers, body
        ));
    }

    #[test]
    fn empty_secret_never_authenticates() {
        let headers = header_map_from_header_name_value_pairs(&[
            ("authorization", "Bearer "),
            ("x-gitlab-token", ""),
            ("x-hub-signature-256", &compute_github_sig("", b"")),
        ]);
        assert!(!verify_request_against_plaintext_secret("", &headers, b""));
    }

    #[test]
    fn gitea_and_forgejo_signature_headers_accept_correct_secret_and_reject_wrong_secret() {
        let body = b"{}";
        let sig = compute_gitea_sig("s3cret", body);
        for name in ["x-gitea-signature", "x-forgejo-signature"] {
            let headers = header_map_from_header_name_value_pairs(&[(name, &sig)]);
            assert!(
                verify_request_against_plaintext_secret("s3cret", &headers, body),
                "{name}"
            );
            assert!(
                !verify_request_against_plaintext_secret("other", &headers, body),
                "{name}"
            );
        }
    }

    #[test]
    fn gitlab_token_header_equal_to_secret_is_accepted_and_different_token_is_rejected() {
        let accepted = header_map_from_header_name_value_pairs(&[("x-gitlab-token", "s3cret")]);
        let wrong = header_map_from_header_name_value_pairs(&[("x-gitlab-token", "s3creT")]);
        let mut non_utf8 = http::HeaderMap::new();
        non_utf8.insert(
            "x-gitlab-token",
            http::HeaderValue::from_bytes(b"s3cret\xff").unwrap(),
        );
        assert!(verify_request_against_plaintext_secret(
            "s3cret", &accepted, b""
        ));
        assert!(!verify_request_against_plaintext_secret(
            "s3cret", &wrong, b""
        ));
        assert!(!verify_request_against_plaintext_secret(
            "s3cret", &non_utf8, b""
        ));
    }

    async fn mock_github_with_user_and_collaborator_permission_reply(
        permission_reply: wiremock::ResponseTemplate,
    ) -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/4242"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "id": 4242, "login": "octo" })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/infra/collaborators/octo/permission"))
            .respond_with(permission_reply)
            .mount(&server)
            .await;
        server
    }

    fn api_of_mock_server(server: &wiremock::MockServer) -> HostClient {
        HostClient::github(
            crate::client::http_client_allow_loopback(),
            server.uri().parse().expect("base url"),
            "token",
        )
    }

    async fn check_collaborator_access_on_mock_server(
        server: &wiremock::MockServer,
    ) -> UserPushAccess {
        check_collaborator_access(&api_of_mock_server(server), 4242, "acme", "infra")
            .await
            .expect("GitHub answered")
    }

    #[tokio::test]
    async fn only_the_installation_that_github_names_for_the_repository_can_access_it() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/infra/installation"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "id": 7, "account": { "login": "acme" } })),
            )
            .mount(&server)
            .await;
        let api = api_of_mock_server(&server);

        assert!(
            installation_can_access_repo(&api, 7, "acme", "infra")
                .await
                .unwrap()
        );
        assert!(
            !installation_can_access_repo(&api, 8, "acme", "infra")
                .await
                .unwrap()
        );
        assert!(
            !installation_can_access_repo(&api, 7, "acme", "public-elsewhere")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn only_admin_and_write_permission_of_the_github_user_allow_pushing() {
        for (permission, can_push) in [
            ("admin", UserPushAccess::CanPush),
            ("write", UserPushAccess::CanPush),
            ("read", UserPushAccess::NoPushAccess),
            ("none", UserPushAccess::NoPushAccess),
        ] {
            let server = mock_github_with_user_and_collaborator_permission_reply(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "permission": permission,
                    "user": { "login": "octo" },
                })),
            )
            .await;

            assert_eq!(
                check_collaborator_access_on_mock_server(&server).await,
                can_push,
                "{permission}"
            );
        }
    }

    #[tokio::test]
    async fn a_repository_that_github_does_not_show_the_user_cannot_be_pushed_to() {
        let server = mock_github_with_user_and_collaborator_permission_reply(
            wiremock::ResponseTemplate::new(404),
        )
        .await;

        assert_eq!(
            check_collaborator_access_on_mock_server(&server).await,
            UserPushAccess::NoPushAccess
        );
    }

    #[tokio::test]
    async fn a_failing_github_permission_request_is_an_error_and_not_a_refusal() {
        let server = mock_github_with_user_and_collaborator_permission_reply(
            wiremock::ResponseTemplate::new(502),
        )
        .await;
        let api = api_of_mock_server(&server);

        assert!(
            check_collaborator_access(&api, 4242, "acme", "infra")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn flake_nix_exists_only_when_github_returns_it_at_the_requested_commit() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/infra/contents/flake.nix"))
            .and(query_param("ref", "abc123"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "type": "file", "name": "flake.nix" })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/infra/contents/flake.nix"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let api = api_of_mock_server(&server);

        assert!(
            check_flake_nix_exists(&api, "acme/infra", Some("abc123"))
                .await
                .unwrap()
        );
        assert!(
            !check_flake_nix_exists(&api, "acme/infra", Some("def456"))
                .await
                .unwrap()
        );
        assert!(
            !check_flake_nix_exists(&api, "acme/infra", None)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn installation_repositories_are_read_page_by_page_until_a_short_page() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        let full_page: Vec<_> = (0..REPOSITORIES_PER_PAGE)
            .map(
                |n| serde_json::json!({ "full_name": format!("acme/repo-{n}"), "archived": false }),
            )
            .collect();
        Mock::given(method("GET"))
            .and(path("/installation/repositories"))
            .and(query_param("page", "1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "repositories": full_page })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/installation/repositories"))
            .and(query_param("page", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "repositories": [{ "full_name": "acme/old", "archived": true }]
            })))
            .mount(&server)
            .await;
        let client = InstallationTokenClient {
            api: api_of_mock_server(&server),
        };

        let repositories = client.list_installation_repositories().await.unwrap();

        assert_eq!(repositories.len(), REPOSITORIES_PER_PAGE + 1);
        assert_eq!(
            repositories.last(),
            Some(&InstallationRepository {
                full_name: "acme/old".into(),
                archived: true,
            })
        );
    }

    #[tokio::test]
    async fn a_failing_contents_request_is_an_error_and_not_a_missing_flake() {
        use wiremock::{Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        Mock::given(wiremock::matchers::method("GET"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&server)
            .await;

        assert!(
            check_flake_nix_exists(&api_of_mock_server(&server), "acme/infra", None)
                .await
                .is_err()
        );
    }

    #[test]
    fn rejects_request_without_accepted_credential_headers() {
        let headers = header_map_from_header_name_value_pairs(&[("x-api-key", "s3cret")]);
        assert!(!verify_request_against_plaintext_secret(
            "s3cret", &headers, b""
        ));
        assert!(!verify_request_against_plaintext_secret(
            "s3cret",
            &http::HeaderMap::new(),
            b""
        ));
    }

    fn fetch_token(
        fetches: &std::sync::atomic::AtomicUsize,
        valid_for: chrono::TimeDelta,
    ) -> std::future::Ready<Result<(SecretString, DateTime<Utc>)>> {
        let count = fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        std::future::ready(Ok((format!("ghs_{count}").into(), Utc::now() + valid_for)))
    }

    #[tokio::test]
    async fn a_token_is_fetched_again_ten_minutes_before_it_expires() {
        let cache = GitHubAppTokenCache::default();
        let fetches = std::sync::atomic::AtomicUsize::new(0);
        for (repository, valid_for, expected) in [
            ("infra", 11, ("ghs_1", false)),
            ("infra", 11, ("ghs_1", true)),
            ("other", 9, ("ghs_2", false)),
            ("other", 9, ("ghs_3", false)),
        ] {
            let (token, was_cached) = cache
                .get_or_fetch_token(&(1, 7, Some(repository.to_owned())), || {
                    fetch_token(&fetches, chrono::TimeDelta::minutes(valid_for))
                })
                .await
                .expect("token");
            assert_eq!((token.expose(), was_cached), expected);
        }
    }

    #[tokio::test]
    async fn calls_share_a_token_and_a_refused_cached_token_is_replaced_once() {
        use wiremock::matchers::{header, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(header("authorization", "Bearer ghs_1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(header("authorization", "Bearer ghs_2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .with_priority(9)
            .mount(&server)
            .await;
        let cache = GitHubAppTokenCache::default();
        let fetches = std::sync::atomic::AtomicUsize::new(0);
        let request = || {
            cache.call_with_token_refresh(
                &(1, 7, None),
                || fetch_token(&fetches, chrono::TimeDelta::hours(1)),
                |token| {
                    let api = HostClient::github(
                        crate::client::http_client_allow_loopback(),
                        server.uri().parse().expect("mock server url"),
                        token.expose(),
                    );
                    async move { Ok(api.get_json::<serde_json::Value>("/rate_limit").await?) }
                },
            )
        };

        for expected_fetches in [1, 1, 2] {
            request().await.expect("answer");
            assert_eq!(
                fetches.load(std::sync::atomic::Ordering::SeqCst),
                expected_fetches
            );
        }
        assert!(request().await.is_err());
        assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(server.received_requests().await.expect("requests").len(), 6);
    }

    #[tokio::test]
    async fn a_read_token_is_requested_for_one_repository_with_read_access_to_contents() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/app/installations/7/access_tokens",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "repositories": ["infra"],
                "permissions": {"contents": "read"},
            })))
            .respond_with(wiremock::ResponseTemplate::new(201).set_body_json(
                serde_json::json!({"token": "ghs_scoped", "expires_at": "2030-01-01T00:00:00Z"}),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let (token, expires_at) =
            request_repository_read_token(&api_of_mock_server(&server), 7, "infra")
                .await
                .expect("read token");

        assert_eq!(token.expose(), "ghs_scoped");
        assert_eq!(expires_at.to_rfc3339(), "2030-01-01T00:00:00+00:00");
    }
}
