/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use gradient_eval::nix_eval::EvalMode;
use gradient_eval::pool::{DownloadSink, EvalPoolConfig, EvalWorker};
use gradient_types::fetch_source_allowlist_and_request_validation::{
    ALLOWED_URI_SCHEMES_FOR_ALL_REMOTE_SOURCES, AllowedFetchRequest,
};
use gradient_types::input::{redact_credentials, redact_credentials_in_text};
use gradient_types::{SecretString, repository_url_host_port_path};
use gradient_util::error_cause_chain_formatting::redact_and_truncate;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_util::http_validation::{DestinationUrlRejectedError, UserUrlDestinationAllowlist};
use gradient_util::sync::Mutex;
use gradient_wire::messages::{
    ClientMessage, GitServerSshHostKey, GitSshHostKeyObservation, PROGRESS_INTERVAL,
    WorkerReportAssignment,
};
use gradient_wire::traits::JobReporter;
use gradient_wire::types::{CredentialScope, HttpsGitCredential, InputOutcome};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;
use tracing::{debug, info, warn};

use super::ssh_client_config::ssh_config_text;
use crate::nix::evaluation_store_socket::LimitedEvaluationDaemon;
use crate::proto::job::JobUpdater;
use gradient_worker_client::connection::ProtoWriter;

#[derive(Debug, Clone)]
pub struct InputFetchJob {
    pub fetch_id: String,
    pub project: String,
    pub request: String,
    pub ssh_key: Option<SecretString>,
    pub ssh_key_scope: Option<CredentialScope>,
    pub ssh_host_keys: Vec<GitServerSshHostKey>,
    pub https_git_credentials: Vec<HttpsGitCredential>,
    pub needs_pure_eval_off: bool,
    pub hide_other_evaluations: bool,
}

const CHANNEL_HEAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
pub(super) const MAX_INPUT_DOWNLOAD_TIME: std::time::Duration =
    std::time::Duration::from_secs(60 * 60);
const MAX_INPUT_BYTES: u64 = 64 << 30;
const FLAKE_LOCK_QUERY_PARAM_NAMES: &[&str] = &["narHash", "rev", "revCount", "lastModified"];
const NIX_FETCH_SSH_PRIVATE_KEY_FILE_NAME: &str = "key";
const FETCH_SSH_TEMPORARY_KNOWN_HOSTS_FILE_NAME: &str = "known_hosts";
const NIX_FETCH_SSH_LOG_FILE_NAME: &str = "ssh.log";
const NIX_FETCH_SSH_CONFIG_FILE_NAME: &str = "ssh_config";
const NIX_FETCH_SSH_HOST_REFUSED_FILE_NAME: &str = "ssh_host_refused";
const NIX_FETCH_GIT_CREDENTIAL_STORE_FILE_NAME: &str = "git-credentials";
const NIX_FETCH_MERCURIAL_CONFIG_FILE_NAME: &str = "hgrc";
const ALLOWED_GIT_PROTOCOLS: &str = "https:http:ssh:git";
const PROJECT_GIT_REPOS_DIR: &str = "project-git-repos";

struct FetchTempDirEnv {
    directory: tempfile::TempDir,
    environment: Vec<(String, String)>,
}

#[async_trait]
pub(crate) trait InputDownloader: Send + Sync {
    async fn download(
        &self,
        request: String,
        eval_mode: EvalMode,
        hide_other_evaluations: bool,
        git_subprocess_environment: Vec<(String, String)>,
        project_with_credentials: Option<&str>,
        sink: Arc<dyn DownloadSink>,
    ) -> Result<String>;
}

#[async_trait]
pub(crate) trait FetchReport: Send + Sync {
    async fn progress(&self, bytes_done: u64, bytes_total: Option<u64>);

    async fn push(&self, store_path: String) -> Result<()>;

    async fn report_git_ssh_host_key_observations(
        &self,
        observations: Vec<GitSshHostKeyObservation>,
    ) -> Result<()>;
}

pub(crate) struct SubprocessDownloader(pub EvalPoolConfig);

#[async_trait]
impl InputDownloader for SubprocessDownloader {
    async fn download(
        &self,
        request: String,
        eval_mode: EvalMode,
        hide_other_evaluations: bool,
        git_subprocess_environment: Vec<(String, String)>,
        project_with_credentials: Option<&str>,
        sink: Arc<dyn DownloadSink>,
    ) -> Result<String> {
        let limited = match hide_other_evaluations {
            true => Some(LimitedEvaluationDaemon::start(&self.0.cache_dir).await?),
            false => None,
        };
        let config = match &limited {
            Some(limited) => limited.evaluator_pool_config(&self.0),
            None => EvalPoolConfig {
                cache_dir: input_cache_dir(&self.0.cache_dir, project_with_credentials),
                ..self.0.clone()
            },
        };
        let worker = EvalWorker::spawn_for_fetch(&config, eval_mode).await?;
        let allowed_fetch_uri_prefixes = ALLOWED_URI_SCHEMES_FOR_ALL_REMOTE_SOURCES
            .iter()
            .map(|scheme| (*scheme).to_owned())
            .collect();
        worker
            .fetch_input_once(
                request,
                git_subprocess_environment,
                allowed_fetch_uri_prefixes,
                sink,
            )
            .await
    }
}

fn input_cache_dir(shared: &str, project_with_credentials: Option<&str>) -> String {
    match project_with_credentials {
        Some(project) => format!("{shared}/{PROJECT_GIT_REPOS_DIR}/{project}"),
        None => shared.to_owned(),
    }
}

pub(crate) struct UpdaterFetchReport {
    pub(crate) updater: JobUpdater,
    pub(crate) session: ProtoWriter,
}

#[async_trait]
impl FetchReport for UpdaterFetchReport {
    async fn progress(&self, bytes_done: u64, bytes_total: Option<u64>) {
        let sent = self
            .session
            .send(ClientMessage::InputFetchProgress {
                fetch_id: self.updater.job_id.clone(),
                bytes_done,
                bytes_total,
            })
            .await;
        if let Err(e) = sent {
            warn!(fetch_id = %self.updater.job_id, error = %e, "input fetch progress not sent");
        }
    }

    async fn push(&self, store_path: String) -> Result<()> {
        JobReporter::push_paths(&self.updater, &[(store_path, None)]).await
    }

    async fn report_git_ssh_host_key_observations(
        &self,
        observations: Vec<GitSshHostKeyObservation>,
    ) -> Result<()> {
        if observations.is_empty() {
            return Ok(());
        }
        self.session
            .send(ClientMessage::SshHostKeyObservations {
                assignment: WorkerReportAssignment::Fetch {
                    fetch_id: self.updater.job_id.clone(),
                },
                observations,
            })
            .await
    }
}

pub(crate) async fn fetch_input(
    job: InputFetchJob,
    downloader: &dyn InputDownloader,
    report: &dyn FetchReport,
    binpath_ssh: &str,
    http_client_for_user_urls: &HttpClientForUserSuppliedUrls,
) -> InputOutcome {
    info!(fetch_id = %job.fetch_id, project = %job.project, "fetching an input");
    let request = match AllowedFetchRequest::parse(&job.request) {
        Ok(request) => request,
        Err(refusal) => {
            warn!(fetch_id = %job.fetch_id, error = %refusal, "Fetchable source allowlist denied the input fetch request.");
            return InputOutcome::Failed {
                message: redact_and_truncate(&refusal.to_string()),
            };
        }
    };
    match fetch_and_push(
        &job,
        &request,
        downloader,
        report,
        binpath_ssh,
        http_client_for_user_urls,
    )
    .await
    {
        Ok(response) => InputOutcome::Fetched { response },
        Err(e) => {
            warn!(fetch_id = %job.fetch_id, error = %redact_credentials_in_text(&format!("{e:#}")), "Failed to fetch input");
            InputOutcome::Failed {
                message: classify_input_fetch_failure(&request, &e).to_string(),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum InputFetchFailureReason {
    #[error("The fetched content does not match the locked hash in flake.lock.")]
    HashMismatch,
    #[error(
        "The fetched content does not match the hash that flake.lock pins. The hash of the fetched content is {got}."
    )]
    HashMismatchOfHttpFetch { got: String },
    #[error("Input not found on the remote, or access to the input denied.")]
    NotFoundOrAccessDenied,
    #[error("A network error caused the input fetch to fail.")]
    NetworkFailure,
    #[error("{0}")]
    PrivateAddressNotAllowed(String),
    #[error(
        "The project's SSH key does not allow the SSH address of an input or one of its submodules. Add the host to \"Hosts for Git Credentials\" in the project settings."
    )]
    SshKeyNotAllowed,
    #[error("The input fetch needs OpenSSH version 10.0 or later on the worker.")]
    OpenSshTooOld,
    #[error("The input is larger than {} GiB.", MAX_INPUT_BYTES >> 30)]
    SizeLimitExceeded,
    #[error("The download of the input took longer than {} minutes.", MAX_INPUT_DOWNLOAD_TIME.as_secs() / 60)]
    Timeout,
    #[error("the input fetch failed, see the worker log")]
    Other,
}

#[derive(Debug, thiserror::Error)]
#[error("the input was fetched as {fetched}, expected {expected}")]
struct FetchedStorePathDiffersFromExpectedError {
    fetched: String,
    expected: String,
}

const REMOTE_SOURCE_NOT_FOUND_OR_ACCESS_DENIED_ERROR_SUBSTRINGS: &[&str] = &[
    "not found",
    "does not exist",
    "http error 401",
    "http error 403",
    "http error 404",
    "permission denied",
    "access denied",
    "authentication failed",
    "could not read username",
    "host key verification failed",
];

const NETWORK_FAILURE_ERROR_MESSAGE_SUBSTRINGS: &[&str] = &[
    "could not resolve",
    "couldn't resolve",
    "connection refused",
    "connection reset",
    "connection timed out",
    "timed out",
    "network is unreachable",
    "no route to host",
    "couldn't connect",
    "failed to connect",
];

fn classify_input_fetch_failure(
    request: &AllowedFetchRequest,
    e: &anyhow::Error,
) -> InputFetchFailureReason {
    if let Some(reason) = e.downcast_ref::<InputFetchFailureReason>() {
        return reason.clone();
    }
    let message = format!("{e:#}");
    let lowercase = message.to_ascii_lowercase();
    if e.chain()
        .any(|c| c.is::<FetchedStorePathDiffersFromExpectedError>())
        || lowercase.contains("hash mismatch")
    {
        return match find_actual_hash_after_got_word(&message) {
            Some(got) if fetch_url_uses_http_or_https_scheme(request) => {
                InputFetchFailureReason::HashMismatchOfHttpFetch { got }
            }
            _ => InputFetchFailureReason::HashMismatch,
        };
    }
    let mentions_any = |signatures: &[&str]| signatures.iter().any(|s| lowercase.contains(s));
    if mentions_any(NETWORK_FAILURE_ERROR_MESSAGE_SUBSTRINGS) {
        InputFetchFailureReason::NetworkFailure
    } else if mentions_any(REMOTE_SOURCE_NOT_FOUND_OR_ACCESS_DENIED_ERROR_SUBSTRINGS) {
        InputFetchFailureReason::NotFoundOrAccessDenied
    } else {
        InputFetchFailureReason::Other
    }
}

fn find_actual_hash_after_got_word(message: &str) -> Option<String> {
    let (_, after) = message.rsplit_once("got")?;
    let hash: String = after
        .trim_start_matches(|c: char| c == ':' || c == '\'' || c == '"' || c.is_whitespace())
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '+' | '/' | '=' | ':'))
        .collect();
    let hash = hash.trim_end_matches(':');
    (hash.len() > "sha256-".len() && hash.starts_with("sha")).then(|| hash.to_owned())
}

fn fetch_url_uses_http_or_https_scheme(request: &AllowedFetchRequest) -> bool {
    request.url_to_fetch().is_some_and(|url| {
        let url = url
            .strip_prefix("tarball+")
            .or_else(|| url.strip_prefix("file+"))
            .unwrap_or(url);
        url.starts_with("https://") || url.starts_with("http://")
    })
}

async fn check_input_host_allowed(
    request: &AllowedFetchRequest,
    allowlist: &UserUrlDestinationAllowlist,
) -> Result<(), InputFetchFailureReason> {
    let checked = match request.host_and_port() {
        Some((host, port)) => allowlist
            .allowed_socket_addresses_for_host_and_port(&host, port)
            .await
            .map(drop),
        None => Err(DestinationUrlRejectedError::MissingHost),
    };
    checked
        .map_err(|refusal| InputFetchFailureReason::PrivateAddressNotAllowed(refusal.to_string()))
}

async fn wait_until_too_large(mut totals: watch::Receiver<Totals>) -> InputFetchFailureReason {
    let too_large = totals
        .wait_for(|(done, _)| *done > MAX_INPUT_BYTES)
        .await
        .is_ok();
    if !too_large {
        std::future::pending::<()>().await;
    }
    InputFetchFailureReason::SizeLimitExceeded
}

async fn fetch_and_push(
    job: &InputFetchJob,
    request: &AllowedFetchRequest,
    downloader: &dyn InputDownloader,
    report: &dyn FetchReport,
    binpath_ssh: &str,
    http_client_for_user_urls: &HttpClientForUserSuppliedUrls,
) -> Result<String> {
    let allowlist = http_client_for_user_urls.allowlist();
    check_input_host_allowed(request, allowlist).await?;
    let FetchTempDirEnv {
        directory,
        environment,
    } = fetch_credentials_environment(job, request, binpath_ssh).await?;
    let canonical = request.get_canonical_fetch_request_json();
    let (fetch_request, eval_mode) =
        match job.needs_pure_eval_off && request.is_tarball_fetch_tree_without_nar_hash() {
            true => {
                let immutable = match request.url_to_fetch() {
                    Some(url) => fetch_immutable_url(url, http_client_for_user_urls).await,
                    None => None,
                };
                let fetch_request = immutable
                    .and_then(|url| fetch_request_with_url(&canonical, &url))
                    .unwrap_or_else(|| request.clone());
                check_input_host_allowed(&fetch_request, allowlist).await?;
                (
                    fetch_request.get_canonical_fetch_request_json(),
                    EvalMode::FetchUnlockedTarball,
                )
            }
            false => (canonical, EvalMode::PureEvalOn),
        };
    let (transfers, totals) = Transfers::new();
    let has_credentials = job.ssh_key.is_some() || !job.https_git_credentials.is_empty();
    let download = downloader.download(
        fetch_request,
        eval_mode,
        job.hide_other_evaluations,
        environment,
        has_credentials.then_some(job.project.as_str()),
        transfers,
    );
    let downloaded = tokio::select! {
        downloaded = tokio::time::timeout(MAX_INPUT_DOWNLOAD_TIME, download) => {
            downloaded.unwrap_or_else(|_| Err(InputFetchFailureReason::Timeout.into()))
        }
        too_large = wait_until_too_large(totals.clone()) => Err(too_large.into()),
        never = report_progress(totals, report) => match never {},
    };
    if job.ssh_key.is_some() {
        let observations = read_host_key_observations_from_temp_files_after_nix_input_fetch(
            directory.path(),
            &job.ssh_host_keys,
        )
        .await;
        if let Err(error) = report
            .report_git_ssh_host_key_observations(observations)
            .await
        {
            warn!(fetch_id = %job.fetch_id, %error, "Input fetch did not send host key observations");
        }
    }
    let response = match downloaded {
        Ok(response) => response,
        Err(error) => {
            return Err(
                match read_ssh_download_stop_reason_from_temp_files(directory.path()).await {
                    Some(reason) => error.context(reason),
                    None => error,
                },
            );
        }
    };

    let store_path = checked_store_path(request, &response)?;
    report
        .push(store_path.clone())
        .await
        .with_context(|| format!("push {store_path} to the cache"))?;
    Ok(response)
}

async fn fetch_immutable_url(url: &str, client: &HttpClientForUserSuppliedUrls) -> Option<String> {
    let request = client
        .request_builder_for_checked_url(reqwest::Method::HEAD, url)
        .ok()?
        .timeout(CHANNEL_HEAD_TIMEOUT);
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => {
            warn!(url = %redact_credentials(url), error = %error.without_url(), "The worker failed to retrieve the immutable URL for the tarball of the Nix channel. The worker can fetch the channel URL and lock that URL.");
            return None;
        }
    };
    let Some(target) = response
        .headers()
        .get_all(reqwest::header::LINK)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(find_immutable_link_url)
    else {
        debug!(url = %redact_credentials(url), status = %response.status(), "no Link header with rel=\"immutable\" on the channel tarball, locking the channel URL itself");
        return None;
    };
    let mut immutable = url::Url::parse(url).ok()?.join(&target).ok()?;
    let kept: Vec<(String, String)> = immutable
        .query_pairs()
        .filter(|(name, _)| !FLAKE_LOCK_QUERY_PARAM_NAMES.contains(&name.as_ref()))
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    immutable.set_query(None);
    if !kept.is_empty() {
        immutable.query_pairs_mut().extend_pairs(kept);
    }
    Some(immutable.into())
}

fn find_immutable_link_url(header: &str) -> Option<String> {
    header.split(',').find_map(|link| {
        let (target, params) = link.trim().strip_prefix('<')?.split_once('>')?;
        params
            .split(';')
            .filter_map(|param| param.trim().strip_prefix("rel="))
            .any(|rel| {
                rel.trim_matches('"')
                    .split_whitespace()
                    .any(|r| r == "immutable")
            })
            .then(|| target.to_owned())
    })
}

fn fetch_request_with_url(canonical: &str, url: &str) -> Option<AllowedFetchRequest> {
    let mut request: serde_json::Value = serde_json::from_str(canonical).ok()?;
    request["args"]["url"] = url.into();
    let rewritten = AllowedFetchRequest::parse(&request.to_string()).ok()?;
    rewritten
        .is_tarball_fetch_tree_without_nar_hash()
        .then_some(rewritten)
}

fn checked_store_path(request: &AllowedFetchRequest, response: &str) -> Result<String> {
    let response: serde_json::Value =
        serde_json::from_str(response).context("parse the fetch answer")?;
    let fetched = response["storePath"]
        .as_str()
        .context("a fetch answer without a store path")?;
    if let Some(expected) = request.store_path()
        && expected != fetched
    {
        return Err(FetchedStorePathDiffersFromExpectedError {
            fetched: fetched.to_owned(),
            expected: expected.to_owned(),
        }
        .into());
    }
    Ok(fetched.to_owned())
}

async fn fetch_credentials_environment(
    job: &InputFetchJob,
    request: &AllowedFetchRequest,
    binpath_ssh: &str,
) -> Result<FetchTempDirEnv> {
    let directory = tempfile::tempdir()
        .context("Create a temporary directory for SSH keys, host keys and git credentials")?;
    let ssh_options = write_ssh_files_and_get_options(directory.path(), job, request).await?;
    let ssh_command = format!("{binpath_ssh} {ssh_options}");
    let mercurial_config = directory.path().join(NIX_FETCH_MERCURIAL_CONFIG_FILE_NAME);
    tokio::fs::write(&mercurial_config, format!("[ui]\nssh = {ssh_command}\n"))
        .await
        .context("Write the Mercurial config file")?;
    let mut environment = isolated_fetch_env(
        directory.path(),
        &mercurial_config,
        ssh_command,
        ssh_options,
    );
    if !job.https_git_credentials.is_empty() {
        let store = write_git_credential_store_file_to_private_dir(
            directory.path(),
            &job.https_git_credentials,
        )
        .await?;
        environment.extend(git_credential_store_environment_variables(&store));
    }
    Ok(FetchTempDirEnv {
        directory,
        environment,
    })
}

fn isolated_fetch_env(
    home: &Path,
    mercurial_config: &Path,
    ssh_command: String,
    ssh_options: String,
) -> Vec<(String, String)> {
    [
        ("HOME", home.to_string_lossy().into_owned()),
        ("GIT_CONFIG_NOSYSTEM", "1".to_owned()),
        ("GIT_CONFIG_GLOBAL", "/dev/null".to_owned()),
        ("GIT_TERMINAL_PROMPT", "0".to_owned()),
        ("GIT_ALLOW_PROTOCOL", ALLOWED_GIT_PROTOCOLS.to_owned()),
        ("GIT_SSH_COMMAND", ssh_command),
        ("NIX_SSHOPTS", ssh_options),
        ("SHELL", "/bin/sh".to_owned()),
        ("HGRCPATH", mercurial_config.to_string_lossy().into_owned()),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect()
}

async fn create_new_owner_only_file_with_secret(path: &Path, secret: &str) -> std::io::Result<()> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .await?;
    file.write_all(secret.as_bytes()).await?;
    file.flush().await
}

async fn write_git_credential_store_file_to_private_dir(
    dir: &Path,
    credentials: &[HttpsGitCredential],
) -> Result<PathBuf> {
    let lines = credentials
        .iter()
        .map(format_https_git_credential_store_lines)
        .collect::<Result<String>>()?;
    let path = dir.join(NIX_FETCH_GIT_CREDENTIAL_STORE_FILE_NAME);
    create_new_owner_only_file_with_secret(&path, &lines)
        .await
        .context("Write the git-credential-store file")?;
    Ok(path)
}

fn format_https_git_credential_store_lines(credential: &HttpsGitCredential) -> Result<String> {
    let host = &credential.host;
    let invalid =
        || anyhow::anyhow!("Host {host} in the git credentials for HTTPS is not a valid URL host.");
    let url = url::Url::parse(&format!("https://{host}")).map_err(|_| invalid())?;
    let host_name = url.host_str().ok_or_else(invalid)?;
    let credential_store_host_spellings = match url.port() {
        Some(port) => vec![format!("{host_name}:{port}")],
        None => vec![host_name.to_owned(), format!("{host_name}:443")],
    };
    let encoded_user_and_password = format!(
        "{}:{}",
        utf8_percent_encode(&credential.username, NON_ALPHANUMERIC),
        utf8_percent_encode(credential.password.expose(), NON_ALPHANUMERIC)
    );
    Ok(credential_store_host_spellings
        .iter()
        .map(|spelling| format!("https://{encoded_user_and_password}@{spelling}\n"))
        .collect())
}

fn git_credential_store_environment_variables(store: &Path) -> Vec<(String, String)> {
    [
        ("GIT_CONFIG_COUNT", "3".to_owned()),
        ("GIT_CONFIG_KEY_0", "credential.helper".to_owned()),
        ("GIT_CONFIG_VALUE_0", String::new()),
        ("GIT_CONFIG_KEY_1", "credential.helper".to_owned()),
        (
            "GIT_CONFIG_VALUE_1",
            format!(
                "store --file={}",
                quote_for_posix_shell(&store.to_string_lossy())
            ),
        ),
        ("GIT_CONFIG_KEY_2", "credential.useHttpPath".to_owned()),
        ("GIT_CONFIG_VALUE_2", "false".to_owned()),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect()
}

pub(super) fn quote_for_posix_shell(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

async fn write_ssh_files_and_get_options(
    dir: &Path,
    job: &InputFetchJob,
    request: &AllowedFetchRequest,
) -> Result<String> {
    let known_hosts = dir.join(FETCH_SSH_TEMPORARY_KNOWN_HOSTS_FILE_NAME);
    let log = dir.join(NIX_FETCH_SSH_LOG_FILE_NAME);

    let config = match &job.ssh_key {
        Some(key) => {
            let private_key = dir.join(NIX_FETCH_SSH_PRIVATE_KEY_FILE_NAME);
            create_new_owner_only_file_with_secret(&private_key, key.expose())
                .await
                .context("Write SSH key file")?;
            let mut scope = job.ssh_key_scope.clone().unwrap_or_default();
            scope.repositories.extend(
                request
                    .url_to_fetch()
                    .and_then(repository_url_host_port_path),
            );
            let refused_file = dir.join(NIX_FETCH_SSH_HOST_REFUSED_FILE_NAME);
            let config = dir.join(NIX_FETCH_SSH_CONFIG_FILE_NAME);
            tokio::fs::write(
                &config,
                ssh_config_text(&scope, &private_key, &refused_file),
            )
            .await
            .context("Write the SSH config file")?;
            format!("-F {}", config.display())
        }
        None => "-F /dev/null -o IdentityFile=none".to_owned(),
    };
    let lines: String = job
        .ssh_host_keys
        .iter()
        .map(|key| format_known_hosts_line_for_saved_git_server_host_key(key) + "\n")
        .collect();
    tokio::fs::write(&known_hosts, lines)
        .await
        .context("Write the known_hosts file")?;

    Ok(format!(
        "{config} -o IdentitiesOnly=yes -o IdentityAgent=none -o BatchMode=yes -o UserKnownHostsFile={} -o GlobalKnownHostsFile=/dev/null -o StrictHostKeyChecking=accept-new -o HashKnownHosts=no -o FingerprintHash=sha256 -E {}",
        known_hosts.display(),
        log.display()
    ))
}

fn format_known_hosts_line_for_saved_git_server_host_key(key: &GitServerSshHostKey) -> String {
    match key.port {
        22 => format!("{} {}", key.host, key.public_key),
        port => format!("[{}]:{port} {}", key.host, key.public_key),
    }
}

fn parse_ssh_host_spec_to_lowercase_host_and_port(spec: &str) -> Option<(String, u16)> {
    let first = spec.split(',').next()?;
    let (host, port) = match first.strip_prefix('[') {
        Some(bracketed) => {
            let (host, port) = bracketed.split_once("]:")?;
            (host, port.parse().ok()?)
        }
        None => (first, 22),
    };
    (!host.is_empty()).then(|| (host.to_lowercase(), port))
}

async fn read_ssh_download_stop_reason_from_temp_files(
    dir: &Path,
) -> Option<InputFetchFailureReason> {
    if dir.join(NIX_FETCH_SSH_HOST_REFUSED_FILE_NAME).exists() {
        return Some(InputFetchFailureReason::SshKeyNotAllowed);
    }
    let log = tokio::fs::read_to_string(dir.join(NIX_FETCH_SSH_LOG_FILE_NAME)).await;
    log.is_ok_and(|log| log.contains("Unsupported Match attribute"))
        .then_some(InputFetchFailureReason::OpenSshTooOld)
}

async fn read_host_key_observations_from_temp_files_after_nix_input_fetch(
    dir: &Path,
    written: &[GitServerSshHostKey],
) -> Vec<GitSshHostKeyObservation> {
    let read = |name| async move {
        tokio::fs::read_to_string(dir.join(name))
            .await
            .unwrap_or_default()
    };
    let mut observations = find_host_keys_added_by_ssh(
        &read(FETCH_SSH_TEMPORARY_KNOWN_HOSTS_FILE_NAME).await,
        written,
    );
    observations.extend(find_refused_changed_host_keys_in_ssh_log(
        &read(NIX_FETCH_SSH_LOG_FILE_NAME).await,
    ));
    observations
}

fn find_host_keys_added_by_ssh(
    known_hosts: &str,
    written: &[GitServerSshHostKey],
) -> Vec<GitSshHostKeyObservation> {
    let written: HashSet<String> = written
        .iter()
        .map(format_known_hosts_line_for_saved_git_server_host_key)
        .collect();
    known_hosts
        .lines()
        .filter(|line| !written.contains(*line))
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (host, port) = parse_ssh_host_spec_to_lowercase_host_and_port(fields.next()?)?;
            let public_key = format!("{} {}", fields.next()?, fields.next()?);
            Some(GitSshHostKeyObservation::UnknownHostKeyAcceptedForSaving {
                key: GitServerSshHostKey {
                    host,
                    port,
                    public_key,
                },
            })
        })
        .collect()
}

fn find_refused_changed_host_keys_in_ssh_log(log: &str) -> Vec<GitSshHostKeyObservation> {
    let mut lines = log.lines();
    let mut server_key_fingerprint = String::new();
    let mut observations = Vec::new();
    while let Some(line) = lines.next() {
        if line.contains("key sent by the remote host is") {
            server_key_fingerprint = lines
                .next()
                .map(|fingerprint| fingerprint.trim().trim_end_matches('.').to_owned())
                .unwrap_or_default();
            continue;
        }
        let refused = line
            .split_once("Host key for ")
            .and_then(|(_, rest)| rest.split_once(" has changed"))
            .and_then(|(spec, _)| parse_ssh_host_spec_to_lowercase_host_and_port(spec));
        if let Some((host, port)) = refused {
            observations.push(GitSshHostKeyObservation::HostKeyMismatchConnectionRefused {
                host,
                port,
                server_key_fingerprint: std::mem::take(&mut server_key_fingerprint),
            });
        }
    }
    observations
}

type Totals = (u64, Option<u64>);

struct Transfers {
    sizes: Mutex<HashMap<u64, (u64, u64)>>,
    totals: watch::Sender<Totals>,
}

impl Transfers {
    fn new() -> (Arc<Self>, watch::Receiver<Totals>) {
        let (totals, rx) = watch::channel((0, None));
        let transfers = Arc::new(Self {
            sizes: Mutex::default(),
            totals,
        });
        (transfers, rx)
    }
}

impl DownloadSink for Transfers {
    fn transfer(&self, id: u64, done: u64, expected: u64) {
        let mut sizes = self.sizes.lock();
        sizes.insert(id, (done, expected));
        let done = sizes.values().map(|(done, _)| done).sum();
        let total = sizes
            .values()
            .all(|(_, expected)| *expected > 0)
            .then(|| sizes.values().map(|(_, expected)| expected).sum());
        self.totals.send_replace((done, total));
    }
}

async fn report_progress(
    mut totals: watch::Receiver<Totals>,
    report: &dyn FetchReport,
) -> Infallible {
    let mut ticks = tokio::time::interval(PROGRESS_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        if totals.has_changed().unwrap_or(false) {
            let (done, total) = *totals.borrow_and_update();
            report.progress(done, total).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUEST: &str = r#"{"builtin":"fetchTree","args":{"type":"git","url":"git+ssh://git@example.com/r"},"storePath":"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source"}"#;
    const FETCHED: &str = r#"{"storePath":"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source"}"#;

    fn lookup_any_host(
        _: String,
        port: u16,
    ) -> futures::future::BoxFuture<'static, std::io::Result<Vec<std::net::SocketAddr>>> {
        Box::pin(async move { Ok(vec![([8, 8, 8, 8], port).into()]) })
    }

    fn client_with_loopback_allowed() -> HttpClientForUserSuppliedUrls {
        let allowlist = UserUrlDestinationAllowlist::parse(&["127.0.0.0/8".to_owned()])
            .unwrap()
            .with_dns_lookup_function(lookup_any_host);
        HttpClientForUserSuppliedUrls::new(allowlist).unwrap()
    }

    async fn fetch_input(
        job: InputFetchJob,
        downloader: &dyn InputDownloader,
        report: &dyn FetchReport,
        binpath_ssh: &str,
    ) -> InputOutcome {
        let client = client_with_loopback_allowed();
        super::fetch_input(job, downloader, report, binpath_ssh, &client).await
    }

    #[tokio::test]
    async fn an_input_on_a_private_address_is_refused_without_a_download() {
        for request in [
            r#"{"builtin":"fetchTree","args":{"type":"git","url":"http://169.254.169.254/latest"}}"#,
            r#"{"builtin":"fetchTree","args":{"type":"gitlab","host":"10.0.0.5","owner":"o","repo":"r"}}"#,
            r#"{"builtin":"fetchTarball","args":{"url":"https://192.168.1.1/a.tar.gz"}}"#,
        ] {
            let downloader = FakeDownloader::answering(FETCHED);
            let private = InputFetchJob {
                request: request.into(),
                ..job(None)
            };

            let outcome =
                fetch_input(private, &downloader, &RecordedReport::default(), "ssh").await;

            assert!(
                matches!(&outcome, InputOutcome::Failed { message } if message.contains("private")),
                "{request}: {outcome:?}"
            );
            assert!(downloader.requests.lock().is_empty(), "{request}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_input_above_the_size_limit_is_refused() {
        let downloader = FakeDownloader {
            transfers: vec![(1, MAX_INPUT_BYTES, 0), (2, 1, 0)],
            ..FakeDownloader::answering(FETCHED)
        };
        let report = RecordedReport::default();

        let outcome = fetch_input(job(None), &downloader, &report, "ssh").await;

        assert_eq!(
            outcome,
            InputOutcome::Failed {
                message: "The input is larger than 64 GiB.".into()
            }
        );
        assert!(report.pushed.lock().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_download_without_an_end_stops_at_the_time_limit() {
        struct Endless;

        #[async_trait]
        impl InputDownloader for Endless {
            async fn download(
                &self,
                _: String,
                _: EvalMode,
                _: bool,
                _: Vec<(String, String)>,
                _: Option<&str>,
                _: Arc<dyn DownloadSink>,
            ) -> Result<String> {
                std::future::pending().await
            }
        }

        let outcome = fetch_input(job(None), &Endless, &RecordedReport::default(), "ssh").await;

        assert_eq!(
            outcome,
            InputOutcome::Failed {
                message: "The download of the input took longer than 60 minutes.".into()
            }
        );
    }

    #[derive(Default)]
    struct FakeDownloader {
        answer: String,
        transfers: Vec<(u64, u64, u64)>,
        known_hosts_line_to_append: Option<String>,
        ssh_log_text_before_host_key_failure: Option<String>,
        seen: Mutex<Vec<FakeInputDownloaderDownloadRecord>>,
        download_error_message: Option<String>,
        download_call_count: std::sync::atomic::AtomicUsize,
        requests: Mutex<Vec<(String, EvalMode)>>,
        projects_with_credentials: Mutex<Vec<Option<String>>>,
    }

    #[derive(Debug, Default, PartialEq)]
    struct FakeInputDownloaderDownloadRecord {
        environment: Vec<(String, String)>,
        private_key: Option<String>,
        known_hosts: Option<String>,
        git_credential_store: Option<(String, u32)>,
        mercurial_config: Option<String>,
    }

    fn value_of_variable<'a>(environment: &'a [(String, String)], name: &str) -> &'a str {
        environment
            .iter()
            .find(|(variable, _)| variable == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or_default()
    }

    fn read_owner_only_file_with_mode(path: &str) -> Option<(String, u32)> {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).ok()?.permissions().mode() & 0o777;
        Some((std::fs::read_to_string(path).ok()?, mode))
    }

    fn value_after_option_in_ssh_command<'a>(command: &'a str, option: &str) -> Option<&'a str> {
        let mut words = command.split_whitespace();
        match option.ends_with('=') {
            true => words.find_map(|w| w.strip_prefix(option)),
            false => words.skip_while(|w| *w != option).nth(1),
        }
    }

    impl FakeDownloader {
        fn answering(answer: &str) -> Self {
            Self {
                answer: answer.to_owned(),
                ..Self::default()
            }
        }
    }

    #[async_trait]
    impl InputDownloader for FakeDownloader {
        async fn download(
            &self,
            request: String,
            eval_mode: EvalMode,
            _hide_other_evaluations: bool,
            environment: Vec<(String, String)>,
            project_with_credentials: Option<&str>,
            sink: Arc<dyn DownloadSink>,
        ) -> Result<String> {
            self.projects_with_credentials
                .lock()
                .push(project_with_credentials.map(str::to_owned));
            self.download_call_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.requests.lock().push((request, eval_mode));
            if let Some(message) = &self.download_error_message {
                anyhow::bail!("{message}");
            }
            let variable = |name: &str| {
                environment
                    .iter()
                    .find(|(variable, _)| variable == name)
                    .map(|(_, value)| value.as_str())
            };
            let path = |option| {
                variable("GIT_SSH_COMMAND")
                    .and_then(|command| value_after_option_in_ssh_command(command, option))
            };
            let read = |option| path(option).and_then(|p| std::fs::read_to_string(p).ok());
            let known_hosts = read("UserKnownHostsFile=");
            let private_key = read("-F").and_then(|config| {
                let (_, after) = config.split_once("IdentityFile \"")?;
                std::fs::read_to_string(after.split_once('"')?.0).ok()
            });
            let git_credential_store = variable("GIT_CONFIG_VALUE_1")
                .and_then(|helper| helper.strip_prefix("store --file='"))
                .and_then(|path| path.strip_suffix('\''))
                .and_then(read_owner_only_file_with_mode);
            if let (Some(line), Some(known_hosts)) = (
                &self.known_hosts_line_to_append,
                path("UserKnownHostsFile="),
            ) {
                let mut file = std::fs::OpenOptions::new().append(true).open(known_hosts)?;
                std::io::Write::write_all(&mut file, line.as_bytes())?;
            }
            if let (Some(text), Some(log)) =
                (&self.ssh_log_text_before_host_key_failure, path("-E"))
            {
                std::fs::write(log, text)?;
                anyhow::bail!("Host key verification failed.");
            }
            self.seen.lock().push(FakeInputDownloaderDownloadRecord {
                environment: environment.clone(),
                private_key,
                known_hosts,
                git_credential_store,
                mercurial_config: variable("HGRCPATH")
                    .and_then(|path| std::fs::read_to_string(path).ok()),
            });
            for &(id, done, expected) in &self.transfers {
                sink.transfer(id, done, expected);
            }
            tokio::time::sleep(PROGRESS_INTERVAL * 3).await;
            Ok(self.answer.clone())
        }
    }

    #[derive(Default)]
    struct RecordedReport {
        progress: Mutex<Vec<Totals>>,
        pushed: Mutex<Vec<String>>,
        received_host_key_observations: Mutex<Vec<GitSshHostKeyObservation>>,
    }

    #[async_trait]
    impl FetchReport for RecordedReport {
        async fn progress(&self, bytes_done: u64, bytes_total: Option<u64>) {
            self.progress.lock().push((bytes_done, bytes_total));
        }

        async fn push(&self, store_path: String) -> Result<()> {
            self.pushed.lock().push(store_path);
            Ok(())
        }

        async fn report_git_ssh_host_key_observations(
            &self,
            observations: Vec<GitSshHostKeyObservation>,
        ) -> Result<()> {
            self.received_host_key_observations
                .lock()
                .extend(observations);
            Ok(())
        }
    }

    fn job(ssh_key: Option<&str>) -> InputFetchJob {
        InputFetchJob {
            fetch_id: "f1".into(),
            project: "p1".into(),
            request: REQUEST.into(),
            ssh_key: ssh_key.map(|key| SecretString::new(key.to_owned())),
            ssh_key_scope: None,
            ssh_host_keys: vec![
                GitServerSshHostKey {
                    host: "git.example.org".into(),
                    port: 2222,
                    public_key: "ssh-ed25519 AAAAsaved2222".into(),
                },
                GitServerSshHostKey {
                    host: "git.elektrat.de".into(),
                    port: 22,
                    public_key: "ssh-ed25519 AAAAsaved22".into(),
                },
            ],
            https_git_credentials: Vec::new(),
            needs_pure_eval_off: false,
            hide_other_evaluations: false,
        }
    }

    const CHANNEL_TARBALL_PATH: &str = "/nixos-24.11/nixexprs.tar.xz";

    fn tarball_fetch_tree_request(url: &str) -> String {
        let raw = format!(r#"{{"builtin":"fetchTree","args":{{"type":"tarball","url":"{url}"}}}}"#);
        AllowedFetchRequest::parse(&raw)
            .expect("an allowed tarball request")
            .get_canonical_fetch_request_json()
    }

    async fn start_immutable_link_server() -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("HEAD"))
            .and(path(CHANNEL_TARBALL_PATH))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header(
                        "link",
                        "<https://releases.example.org/nixos/24.11/nixos-24.11.1.abc/nixexprs.tar.xz?rev=abc&lastModified=1>; rel=\"immutable\"",
                    )
                    .insert_header(
                        "location",
                        "https://releases.example.org/nixos/24.11/nixos-24.11.1.abc/nixexprs.tar.xz",
                    ),
            )
            .mount(&server)
            .await;
        server
    }

    #[test]
    fn immutable_link_url_is_found_among_other_links() {
        assert_eq!(
            find_immutable_link_url(
                r#"<https://a.example/x>; rel="preload", <https://b.example/y?rev=1>; rel="immutable""#
            ),
            Some("https://b.example/y?rev=1".to_owned())
        );
        assert_eq!(
            find_immutable_link_url(r#"<https://a.example/x>; rel="preload""#),
            None
        );
    }

    #[tokio::test]
    async fn the_immutable_url_drops_the_query_parameters_nix_keeps_in_flake_lock() {
        let server = start_immutable_link_server().await;

        let client = client_with_loopback_allowed();
        assert_eq!(
            fetch_immutable_url(&format!("{}{CHANNEL_TARBALL_PATH}", server.uri()), &client).await,
            Some(
                "https://releases.example.org/nixos/24.11/nixos-24.11.1.abc/nixexprs.tar.xz".into()
            )
        );
        assert_eq!(
            fetch_immutable_url(&format!("{}/other.tar.gz", server.uri()), &client).await,
            None
        );
    }

    #[tokio::test]
    async fn an_approved_unpinned_tarball_fetches_the_immutable_url_with_pure_eval_off() {
        let server = start_immutable_link_server().await;
        let channel = format!("{}{CHANNEL_TARBALL_PATH}", server.uri());
        let downloader = FakeDownloader::answering(FETCHED);
        let approved = InputFetchJob {
            request: tarball_fetch_tree_request(&channel),
            needs_pure_eval_off: true,
            hide_other_evaluations: false,
            ..job(None)
        };

        let outcome = fetch_input(approved, &downloader, &RecordedReport::default(), "ssh").await;

        assert!(
            matches!(outcome, InputOutcome::Fetched { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            *downloader.requests.lock(),
            vec![(
                tarball_fetch_tree_request(
                    "https://releases.example.org/nixos/24.11/nixos-24.11.1.abc/nixexprs.tar.xz"
                ),
                EvalMode::FetchUnlockedTarball
            )]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_unpinned_tarball_without_server_approval_keeps_pure_eval_on() {
        let request = tarball_fetch_tree_request("https://example.invalid/x.tar.gz");
        let downloader = FakeDownloader::answering(FETCHED);
        let unapproved = InputFetchJob {
            request: request.clone(),
            ..job(None)
        };

        fetch_input(unapproved, &downloader, &RecordedReport::default(), "ssh").await;

        assert_eq!(
            *downloader.requests.lock(),
            vec![(request, EvalMode::PureEvalOn)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_fetched_input_is_pushed_and_answered() {
        let downloader = FakeDownloader::answering(
            r#"{"storePath":"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source"}"#,
        );
        let report = RecordedReport::default();

        let outcome = fetch_input(job(None), &downloader, &report, "ssh").await;

        assert_eq!(
            outcome,
            InputOutcome::Fetched {
                response: r#"{"storePath":"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source"}"#
                    .into()
            }
        );
        assert_eq!(
            *report.pushed.lock(),
            vec!["/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source".to_owned()]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_response_with_another_store_path_fails() {
        let downloader = FakeDownloader::answering(
            r#"{"storePath":"/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-source"}"#,
        );
        let report = RecordedReport::default();

        let outcome = fetch_input(job(None), &downloader, &report, "ssh").await;

        assert_eq!(
            outcome,
            InputOutcome::Failed {
                message: InputFetchFailureReason::HashMismatch.to_string()
            }
        );
        assert!(report.pushed.lock().is_empty(), "nothing pushed");
    }

    fn failing_download(request: &str, error: &str) -> (InputFetchJob, FakeDownloader) {
        let job = InputFetchJob {
            request: request.into(),
            ..job(None)
        };
        let downloader = FakeDownloader {
            download_error_message: Some(error.into()),
            ..FakeDownloader::default()
        };
        (job, downloader)
    }

    #[tokio::test(start_paused = true)]
    async fn server_fetch_request_for_local_path_input_returns_failed_and_does_not_call_downloader()
    {
        let report = RecordedReport::default();
        let downloader = FakeDownloader::answering(FETCHED);
        let job = InputFetchJob {
            request:
                r#"{"builtin":"fetchTree","args":{"type":"path","path":"/run/credentials/x"}}"#
                    .into(),
            ..job(Some("PRIVATE KEY"))
        };

        let outcome = fetch_input(job, &downloader, &report, "ssh").await;

        assert_eq!(
            outcome,
            InputOutcome::Failed {
                message: gradient_types::InputError::InputTypeNotAllowed("path".into()).to_string()
            }
        );
        assert_eq!(
            downloader
                .download_call_count
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(report.pushed.lock().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_message_of_a_refused_fetch_hides_the_login() {
        let job = InputFetchJob {
            request: r#"{"builtin":"fetchTree","args":{"type":"github","owner":"o","repo":"r","host":"me:SEC/RET@h"}}"#.into(),
            ..job(None)
        };

        let outcome = fetch_input(
            job,
            &FakeDownloader::default(),
            &RecordedReport::default(),
            "ssh",
        )
        .await;

        assert_eq!(
            outcome,
            InputOutcome::Failed {
                message: "Host `\"h\"` in the fetch input isn't a hostname".into()
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_log_entry_of_a_failed_fetch_hides_the_login() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Arc::new(log.reopen().unwrap()))
            .with_ansi(false)
            .finish();
        // A second dispatcher can stop parallel tests from turning this log entry off for the whole
        // process.
        let _keep_log_dispatcher_alive =
            tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
        let _guard = tracing::subscriber::set_default(subscriber);
        let (job, downloader) = failing_download(
            REQUEST,
            "error: unable to download 'https://me:PW@example.com/r?token=PW': HTTP error 500",
        );

        fetch_input(job, &downloader, &RecordedReport::default(), "ssh").await;

        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            text.contains("unable to download 'https://example.com/r': HTTP error 500"),
            "{text}"
        );
        assert!(!text.contains("PW"), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn git_ssh_fetch_hash_mismatch_error_reports_no_hash() {
        let (job, downloader) = failing_download(
            REQUEST,
            "error: NAR hash mismatch in input 'git+ssh://git@example.com/r', expected 'sha256-LOCKED' but got 'sha256-REAL'",
        );

        let outcome = fetch_input(job, &downloader, &RecordedReport::default(), "ssh").await;

        assert_eq!(
            outcome,
            InputOutcome::Failed {
                message: InputFetchFailureReason::HashMismatch.to_string()
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn https_tarball_hash_mismatch_error_keeps_real_hash_in_message() {
        let (job, downloader) = failing_download(
            r#"{"builtin":"fetchTarball","args":{"url":"https://example.com/a.tar.gz","sha256":"sha256-LOCKED"}}"#,
            "error: hash mismatch in file downloaded from 'https://example.com/a.tar.gz':\n  specified: sha256-LOCKED\n  got:       sha256-REAL",
        );

        let outcome = fetch_input(job, &downloader, &RecordedReport::default(), "ssh").await;

        assert_eq!(
            outcome,
            InputOutcome::Failed {
                message: InputFetchFailureReason::HashMismatchOfHttpFetch {
                    got: "sha256-REAL".into()
                }
                .to_string()
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn raw_network_error_reports_fixed_network_failure_message() {
        let (job, downloader) = failing_download(
            REQUEST,
            "error: ssh: Could not resolve hostname example.com: Name or service not known",
        );

        let outcome = fetch_input(job, &downloader, &RecordedReport::default(), "ssh").await;

        assert_eq!(
            outcome,
            InputOutcome::Failed {
                message: InputFetchFailureReason::NetworkFailure.to_string()
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_nix_fetch_ssh_command_uses_only_the_saved_host_keys() {
        let downloader = FakeDownloader::answering(FETCHED);
        let report = RecordedReport::default();

        fetch_input(job(Some("PRIVATE KEY")), &downloader, &report, "/bin/ssh").await;
        fetch_input(job(None), &downloader, &report, "/bin/ssh").await;

        let seen = downloader.seen.lock();
        let FakeInputDownloaderDownloadRecord {
            environment,
            private_key,
            known_hosts,
            git_credential_store,
            ..
        } = &seen[0];
        let command = value_of_variable(environment, "GIT_SSH_COMMAND");
        assert!(command.starts_with("/bin/ssh -F /"), "{command}");
        for option in [
            "-o IdentitiesOnly=yes",
            "-o IdentityAgent=none",
            "-o UserKnownHostsFile=",
            "-o GlobalKnownHostsFile=/dev/null",
            "-o StrictHostKeyChecking=accept-new",
        ] {
            assert!(command.contains(option), "{option} in {command}");
        }
        assert_eq!(private_key.as_deref(), Some("PRIVATE KEY"));
        assert_eq!(
            known_hosts.as_deref(),
            Some(
                "[git.example.org]:2222 ssh-ed25519 AAAAsaved2222\ngit.elektrat.de ssh-ed25519 AAAAsaved22\n"
            )
        );
        assert_eq!(*git_credential_store, None);
        assert_eq!(seen[1].private_key, None);
        assert_eq!(seen[1].known_hosts, seen[0].known_hosts);
        assert!(report.received_host_key_observations.lock().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_without_project_credentials_uses_no_login_of_the_worker_host() {
        let downloader = FakeDownloader::answering(FETCHED);

        fetch_input(
            job(None),
            &downloader,
            &RecordedReport::default(),
            "/bin/ssh",
        )
        .await;

        let seen = downloader.seen.lock();
        let environment = &seen[0].environment;
        let value = |name| value_of_variable(environment, name);
        let command = value("GIT_SSH_COMMAND");
        for option in [
            "/bin/ssh -F /dev/null ",
            " -o IdentityFile=none ",
            "-o IdentitiesOnly=yes",
            "-o IdentityAgent=none",
        ] {
            assert!(command.contains(option), "{option} in {command}");
        }
        assert_eq!(command, format!("/bin/ssh {}", value("NIX_SSHOPTS")));
        assert_eq!(
            seen[0].mercurial_config,
            Some(format!("[ui]\nssh = {command}\n"))
        );
        assert_eq!(value("GIT_CONFIG_NOSYSTEM"), "1");
        assert_eq!(value("GIT_CONFIG_GLOBAL"), "/dev/null");
        assert_eq!(value("GIT_TERMINAL_PROMPT"), "0");
        assert_eq!(value("GIT_ALLOW_PROTOCOL"), "https:http:ssh:git");
        assert!(!value("HOME").is_empty());
        assert!(
            !Path::new(value("HOME")).exists(),
            "removed after the fetch"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_without_ssh_key_reports_no_learned_host_keys() {
        let downloader = FakeDownloader {
            known_hosts_line_to_append: Some("new.example.org ssh-ed25519 AAAAlearned\n".into()),
            ..FakeDownloader::answering(FETCHED)
        };
        let report = RecordedReport::default();

        fetch_input(job(None), &downloader, &report, "ssh").await;

        assert!(report.received_host_key_observations.lock().is_empty());
    }

    struct RealGit {
        commands: Vec<Vec<String>>,
        directory: tempfile::TempDir,
    }

    impl RealGit {
        fn new(commands: &[&[&str]]) -> Self {
            Self {
                commands: commands
                    .iter()
                    .map(|words| words.iter().map(|word| (*word).to_owned()).collect())
                    .collect(),
                directory: tempfile::tempdir().unwrap(),
            }
        }

        fn with_submodule(url: &str) -> Self {
            let gitlink = format!("160000,{},s", "1".repeat(40));
            let git = Self::new(&[
                &["init", "-q"],
                &["add", ".gitmodules"],
                &["update-index", "--add", "--cacheinfo", &gitlink],
                &["submodule", "update", "--init"],
            ]);
            let gitmodules = format!("[submodule \"s\"]\n\tpath = s\n\turl = {url}\n");
            std::fs::write(git.directory.path().join(".gitmodules"), gitmodules).unwrap();
            git
        }
    }

    #[async_trait]
    impl InputDownloader for RealGit {
        async fn download(
            &self,
            _: String,
            _: EvalMode,
            _: bool,
            environment: Vec<(String, String)>,
            _: Option<&str>,
            _: Arc<dyn DownloadSink>,
        ) -> Result<String> {
            for command in &self.commands {
                let output = tokio::process::Command::new("git")
                    .args(command)
                    .current_dir(self.directory.path())
                    .envs(environment.iter().cloned())
                    .output()
                    .await?;
                anyhow::ensure!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Ok(FETCHED.to_owned())
        }
    }

    fn job_with_ssh_key_for(url: &str) -> InputFetchJob {
        InputFetchJob {
            request: serde_json::json!({
                "builtin": "fetchTree",
                "args": {"type": "git", "url": url, "submodules": true},
            })
            .to_string(),
            ssh_host_keys: Vec::new(),
            ..job(Some("key"))
        }
    }

    fn write_fake_ssh_script(directory: &Path, commands: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let ssh = directory.join("ssh");
        std::fs::write(&ssh, format!("#!/bin/sh\n{commands}\n")).unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        ssh.display().to_string()
    }

    const ADDRESSES_WITH_A_HOST_IN_THE_PATH: [&str; 4] = [
        "ssh://git@allowed.invalid/o%40%5Bevil.invalid%5D/r",
        "git+ssh://git@allowed.invalid/o%40%5Bevil.invalid%5D/r",
        "ssh://git@allowed.invalid/r?x=%40%5Bevil.invalid%5D/y",
        "ssh://git@allowed.invalid/o@[evil.invalid]/r",
    ];

    #[tokio::test]
    async fn git_gives_ssh_the_host_that_the_address_check_has_seen() {
        let bin = tempfile::tempdir().unwrap();
        let arguments = bin.path().join("arguments");
        let script = format!("printf '%s\\n' \"$@\" > {}\nexit 1", arguments.display());
        let ssh = write_fake_ssh_script(bin.path(), &script);

        let (mut accepted, mut other_hosts) = (Vec::new(), Vec::new());
        for address in [
            "ssh://git@allowed.invalid/o/r",
            "git+ssh://git@ALLOWED.invalid:2222/o/r@v1:x",
            "ssh://git@[2001:4860:4860::8888]:23/o/r",
            "ssh://allowed.invalid/~git/r",
            "ssh://me%40corp.invalid@allowed.invalid:2222/o/r",
            "git@allowed.invalid:o/r.git",
            "git@allowed.invalid:o%40%5Bevil.invalid%5D/r",
        ]
        .into_iter()
        .chain(ADDRESSES_WITH_A_HOST_IN_THE_PATH)
        {
            let job = job_with_ssh_key_for(address);
            let Ok(request) = AllowedFetchRequest::parse(&job.request) else {
                continue;
            };
            accepted.push(address);
            let url = address.strip_prefix("git+").unwrap_or(address);
            let git = RealGit::new(&[&["ls-remote", url]]);

            fetch_input(job, &git, &RecordedReport::default(), &ssh).await;

            let text = std::fs::read_to_string(&arguments).unwrap();
            std::fs::remove_file(&arguments).unwrap();
            let words: Vec<&str> = text.lines().collect();
            let [.., destination, _] = words.as_slice() else {
                panic!("{address}: {words:?}");
            };
            let host = destination.rsplit('@').next().unwrap();
            let port = value_after_option_in_ssh_command(&text, "-p").unwrap_or("22");
            let reached = Some((host.to_owned(), port.parse().unwrap()));
            if reached != request.host_and_port() {
                other_hosts.push((address, reached));
            }
        }
        assert_eq!(other_hosts, []);
        assert_eq!(accepted.len(), 7, "{accepted:?}");
    }

    #[tokio::test]
    async fn ssh_compares_the_path_that_git_sends() {
        let bin = tempfile::tempdir().unwrap();
        let settings = bin.path().join("settings");
        let script = format!("ssh -G \"$@\" > {}\nexit 1", settings.display());
        let ssh = write_fake_ssh_script(bin.path(), &script);
        let mut different = Vec::new();
        for (input, submodule, expected) in [
            ("/My%20Project/r", "/My%20Project/r", true),
            ("/My%20Project/r", "/my%20project/R.git", true),
            ("/My%20Project/r", "/My%20Project/r2", false),
            ("/o/r%2B1", "/o/r%2B1", true),
            ("/o/r%2B1", "/o/r+1", true),
            ("/o/100%25", "/o/100%25", true),
            ("//srv/r", "//srv/r", true),
            ("//srv/r", "/srv/r", true),
            ("//srv/r", "//srv/other", false),
            ("/o/r.git", "/o/r", true),
            ("/o/r.git.git", "/o/r.git.git", true),
            ("/o/r.git.git", "/o/r.git", false),
            ("/o/r.git.git", "/o/r", false),
            ("/%7Eu/r", "/%7Eu/r", true),
            ("/%7Eu/r", "/~u/r", true),
            ("/%7Eu/r", "/~v/r", false),
            ("/%7Eu/r", "//~u/r", false),
            ("//%7Eu/r", "/~u/r", false),
            ("/o/r", "/o/x/%2E%2E/r", false),
            ("/o/r", "/%7E/o/r", false),
            ("/o%2Fr", "/o/r", false),
            ("/o%2Fr", "/o%2Fr", false),
            ("/o/%2E%2E/r", "/r", false),
            ("/o/%2E%2E/r", "/o/%2E%2E/r", false),
            ("/o/%2A", "/o/secret", false),
            ("/o/%3F", "/o/s", false),
            ("/o/r%27", "/o/r%27", false),
            ("/o/r%22%20exec%20%22true", "/o/secret", false),
            ("/o/r%0AMatch%20all", "/o/secret", false),
            ("/o/r%2Cgit-upload-pack%20%2A", "/o/secret", false),
            ("/o/r%5C", "/o/secret", false),
        ] {
            let address = |path: &str| format!("ssh://git@allowed.invalid{path}");
            let git = RealGit::new(&[&["ls-remote", &address(submodule)]]);
            let job = job_with_ssh_key_for(&address(input));

            fetch_input(job, &git, &RecordedReport::default(), &ssh).await;

            let text = std::fs::read_to_string(&settings).unwrap();
            std::fs::remove_file(&settings).unwrap();
            assert!(text.contains("hostname allowed.invalid"), "{text}");
            let is_refused = text.contains("\nproxycommand 2> ");
            let offers_key = text.lines().any(|line| line.starts_with("identityfile /"));
            assert_ne!(is_refused, offers_key, "{text}");
            if offers_key != expected {
                different.push((input, submodule));
            }
        }
        assert_eq!(different, []);
    }

    #[tokio::test]
    async fn an_openssh_without_the_command_check_fails_with_the_needed_version() {
        let bin = tempfile::tempdir().unwrap();
        let script = r#"while [ "$1" != -E ]; do shift; done
echo 'Unsupported Match attribute command' >> "$2"
exit 255"#;
        let ssh = write_fake_ssh_script(bin.path(), script);
        let input = "ssh://git@allowed.invalid/o/r";
        let git = RealGit::new(&[&["ls-remote", input]]);
        let job = job_with_ssh_key_for(input);

        let outcome = fetch_input(job, &git, &RecordedReport::default(), &ssh).await;

        let message = "The input fetch needs OpenSSH version 10.0 or later on the worker.".into();
        assert_eq!(outcome, InputOutcome::Failed { message });
    }

    async fn count_connections() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = count.clone();
        #[expect(clippy::disallowed_methods, reason = "ends with the test runtime")]
        tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        (port, count)
    }

    #[tokio::test]
    async fn a_submodule_of_an_input_reaches_only_a_repository_that_the_project_allows() {
        let (allowed, allowed_count) = count_connections().await;
        let (other, other_count) = count_connections().await;
        let count = |count: &std::sync::atomic::AtomicUsize| {
            count.swap(0, std::sync::atomic::Ordering::SeqCst)
        };
        let input = format!("ssh://git@127.0.0.1:{allowed}/o/r");

        for submodule in [
            format!("ssh://git@localhost:{other}/o/r"),
            format!("ssh://git@127.0.0.1:{other}/o/r"),
            format!("ssh://git@127.0.0.1:{allowed}/o/secret"),
        ] {
            let git = RealGit::with_submodule(&submodule);
            let job = job_with_ssh_key_for(&input);
            let outcome = fetch_input(job, &git, &RecordedReport::default(), "ssh").await;
            assert_eq!(
                (count(&allowed_count), count(&other_count)),
                (0, 0),
                "{submodule}"
            );
            assert_eq!(
                outcome,
                InputOutcome::Failed {
                    message: InputFetchFailureReason::SshKeyNotAllowed.to_string()
                }
            );
        }

        let git = RealGit::with_submodule(&input);
        let job = job_with_ssh_key_for(&input);
        fetch_input(job, &git, &RecordedReport::default(), "ssh").await;
        assert!(count(&allowed_count) > 0);
    }

    #[test]
    fn ssh_accepts_the_options_and_offers_no_key_of_the_host() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let job = job(None);
        let request = AllowedFetchRequest::parse(&job.request).unwrap();
        let options = runtime
            .block_on(write_ssh_files_and_get_options(
                directory.path(),
                &job,
                &request,
            ))
            .unwrap();
        let output = std::process::Command::new("ssh")
            .args(options.split_whitespace())
            .args(["-G", "git.example.org"])
            .output()
            .expect("start ssh from PATH");
        let settings = String::from_utf8_lossy(&output.stdout);

        assert!(output.status.success(), "{output:?}");
        let identities: Vec<&str> = settings
            .lines()
            .filter(|line| line.starts_with("identit"))
            .collect();
        assert!(identities.contains(&"identityagent none"), "{identities:?}");
        assert!(identities.contains(&"identitiesonly yes"), "{identities:?}");
        assert!(identities.contains(&"identityfile none"), "{identities:?}");
        assert!(
            !identities.iter().any(|line| line.contains("/.ssh/")),
            "{identities:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_fetch_with_project_credentials_uses_a_git_cache_of_that_project() {
        let downloader = FakeDownloader::answering(FETCHED);
        let report = RecordedReport::default();

        fetch_input(job(Some("key")), &downloader, &report, "ssh").await;
        fetch_input(job(None), &downloader, &report, "ssh").await;

        let projects = downloader.projects_with_credentials.lock();
        assert_eq!(*projects, [Some(job(None).project), None]);
        let directories = [Some("p1"), Some("p2"), None].map(|p| input_cache_dir("/cache", p));
        assert_eq!(
            directories,
            [
                "/cache/project-git-repos/p1",
                "/cache/project-git-repos/p2",
                "/cache"
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_with_https_credential_uses_temporary_credential_store_file() {
        let downloader = FakeDownloader::answering(FETCHED);
        let report = RecordedReport::default();
        let with_credential = InputFetchJob {
            https_git_credentials: vec![
                HttpsGitCredential {
                    host: "git.example.org:8443".into(),
                    username: "ci bot".into(),
                    password: SecretString::new("p@ss:w/rd%41".to_owned()),
                },
                HttpsGitCredential {
                    host: "git.elektrat.de".into(),
                    username: "deploy".into(),
                    password: SecretString::new("token".to_owned()),
                },
            ],
            ..job(None)
        };

        fetch_input(with_credential, &downloader, &report, "ssh").await;
        fetch_input(job(None), &downloader, &report, "ssh").await;

        let seen = downloader.seen.lock();
        let environment = &seen[0].environment;
        let helper = value_of_variable(environment, "GIT_CONFIG_VALUE_1");
        let store = helper
            .strip_prefix("store --file='")
            .and_then(|path| path.strip_suffix('\''))
            .unwrap_or_default();
        let expected: Vec<(String, String)> = [
            ("GIT_CONFIG_COUNT", "3"),
            ("GIT_CONFIG_KEY_0", "credential.helper"),
            ("GIT_CONFIG_VALUE_0", ""),
            ("GIT_CONFIG_KEY_1", "credential.helper"),
            ("GIT_CONFIG_VALUE_1", helper),
            ("GIT_CONFIG_KEY_2", "credential.useHttpPath"),
            ("GIT_CONFIG_VALUE_2", "false"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .into();
        assert!(environment.ends_with(&expected), "{environment:?}");
        assert!(
            store.ends_with(NIX_FETCH_GIT_CREDENTIAL_STORE_FILE_NAME),
            "{helper}"
        );
        assert!(
            environment.iter().all(|(_, value)| !value.contains("p@ss")),
            "{environment:?}"
        );
        assert_eq!(
            seen[0].git_credential_store,
            Some((
                "https://ci%20bot:p%40ss%3Aw%2Frd%2541@git.example.org:8443\n\
                 https://deploy:token@git.elektrat.de\n\
                 https://deploy:token@git.elektrat.de:443\n"
                    .to_owned(),
                0o600
            ))
        );
        assert!(!Path::new(store).exists(), "removed after the fetch");
        assert_eq!(seen[1].git_credential_store, None);
        assert_eq!(
            value_of_variable(&seen[1].environment, "GIT_CONFIG_COUNT"),
            ""
        );
    }

    #[test]
    fn credential_helper_quotes_store_file_path_containing_single_quote_and_space() {
        let environment = git_credential_store_environment_variables(Path::new("/tmp/it's dir/x"));

        assert_eq!(
            environment.get(4),
            Some(&(
                "GIT_CONFIG_VALUE_1".to_owned(),
                r"store --file='/tmp/it'\''s dir/x'".to_owned()
            ))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn lines_added_by_ssh_are_reported_as_learned_keys() {
        let downloader = FakeDownloader {
            known_hosts_line_to_append: Some(
                "[New.Example.org]:2222 ssh-ed25519 AAAAlearned\n".into(),
            ),
            ..FakeDownloader::answering(FETCHED)
        };
        let report = RecordedReport::default();

        fetch_input(job(Some("PRIVATE KEY")), &downloader, &report, "ssh").await;

        assert_eq!(
            *report.received_host_key_observations.lock(),
            vec![GitSshHostKeyObservation::UnknownHostKeyAcceptedForSaving {
                key: GitServerSshHostKey {
                    host: "new.example.org".into(),
                    port: 2222,
                    public_key: "ssh-ed25519 AAAAlearned".into(),
                }
            }]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_changed_host_key_in_the_ssh_log_is_reported() {
        let downloader = FakeDownloader {
            ssh_log_text_before_host_key_failure: Some(
                "@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\nThe fingerprint for the ED25519 key sent by the remote host is\nSHA256:i8ura74walQMkFdUOvo9HrRzgZv/EYW7wUMVIuVdJPY.\nPlease contact your system administrator.\nHost key for [git.example.org]:2222 has changed and you have requested strict checking.\nHost key verification failed.\n".into(),
            ),
            ..FakeDownloader::answering(FETCHED)
        };
        let report = RecordedReport::default();

        let outcome = fetch_input(job(Some("PRIVATE KEY")), &downloader, &report, "ssh").await;

        assert!(
            matches!(outcome, InputOutcome::Failed { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            *report.received_host_key_observations.lock(),
            vec![GitSshHostKeyObservation::HostKeyMismatchConnectionRefused {
                host: "git.example.org".into(),
                port: 2222,
                server_key_fingerprint: "SHA256:i8ura74walQMkFdUOvo9HrRzgZv/EYW7wUMVIuVdJPY".into(),
            }]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn download_progress_is_sent_as_input_fetch_progress() {
        let downloader = FakeDownloader {
            transfers: vec![(1, 100, 400), (2, 50, 100)],
            ..FakeDownloader::answering(
                r#"{"storePath":"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source"}"#,
            )
        };
        let report = RecordedReport::default();

        fetch_input(job(None), &downloader, &report, "ssh").await;

        assert_eq!(*report.progress.lock(), vec![(150, Some(500))]);
    }
}
