/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod build_log;
pub mod cache_key;
pub mod daemon;
pub mod error;
pub mod evaluator;
pub mod flake_lock;
pub mod git;
pub mod legacy_flake;
pub mod nar_writer;
pub mod package_license;
#[cfg(feature = "sbom-reader")]
pub mod sbom_publish;
pub mod secret;
pub mod server_key_columns;
pub mod ssh_key;
pub mod store;

pub use self::build_log::{
    strip_ansi_escape_sequences, strip_nix_log_pointer_from_build_log, strip_nix_log_tail,
};
pub use self::cache_key::*;
pub use self::daemon::*;
pub use self::error::StoreDaemonError;
pub use self::evaluator::*;
pub use self::git::{
    BranchCheckOutcome, BranchHead, ComparisonBaseCommit, FetchCache,
    FetchedCommitInTemporaryBareRepository, FileAtHead, GitOperationCredentials, HeadCommit,
    HttpsGitCredential, RepositoryCache, RepositoryLimitExceeded,
    SshGitPrivateKeyKnownHostsAndObservations, SubmoduleFetch, TaskUpdateCheck,
    check_caller_waiting, check_task_updates, checkout_commit, checkout_commit_into,
    commit_working_tree, fetch_commit_into_new_bare_temporary_repository, fetch_ssh_host_key,
    get_changed_file_path_pairs_between_commits, get_commit_info, head_commit,
    initialize_libgit2_once, open_or_init_repo, read_remote_file_at_head,
    recheck_task_write_access, remote_branch_head, remote_default_branch, remote_tag_commit,
    resolve_remote_ref, run_cancellable_git_operation, set_default_git_http_client,
};
pub use self::secret::{decrypt_secret, encrypt_secret};
pub use self::ssh_key::{decrypt_ssh_private_key, format_public_key, generate_ssh_key};
pub use self::store::*;

use chrono::{DateTime, Utc};
use gradient_types::input::{InputError, redact_credentials};
use gradient_util::outbound_http_status_error::OutboundHttpNonSuccessStatusError;
use thiserror::Error;

pub fn cache_key_host(serve_url: &str) -> String {
    serve_url
        .replace("https://", "")
        .replace("http://", "")
        .replace(":", "-")
}

pub fn full_signature_token(sig_bytes: &[u8], serve_url: &str, cache_name: &str) -> String {
    use base64::{Engine, engine::general_purpose};
    format!(
        "{}-{}:{}",
        cache_key_host(serve_url),
        cache_name,
        general_purpose::STANDARD.encode(sig_bytes)
    )
}

#[derive(Debug, Clone, Error)]
pub enum SourceError {
    #[error("Failed to read file: {reason}")]
    FileRead { reason: String },
    #[error("Invalid SSH key format")]
    InvalidSshKey,
    #[error("SSH key generation failed")]
    SshKeyGeneration,
    #[error("Git command failed: {0}")]
    GitCommand(String),
    #[error(transparent)]
    InvalidUrl(InputError),
    #[error("Missing required hash in URL")]
    MissingHash,
    #[error("Invalid path format")]
    InvalidPath,
    #[error("Input validation failed: {reason}")]
    InputValidation { reason: String },
    #[error("Failed to parse JSON: {reason}")]
    JsonParsing { reason: String },
    #[error("Signing key operation failed")]
    SigningKeyOperation,
    #[error("Cryptographic operation failed")]
    CryptographicOperation,
    #[error("Failed to decode project '{project}' private key: {reason}")]
    ProjectKeyDecoding { project: String, reason: String },
    #[error("Failed to convert decrypted private key to UTF-8")]
    KeyUtf8Conversion,
    #[error("Failed to decrypt private key for project '{project}'")]
    KeyDecryption { project: String },
    #[error("Failed to decode cache '{cache}' signing key: {reason}")]
    CacheKeyDecoding { cache: String, reason: String },
    #[error("Failed to decrypt private key")]
    PrivateKeyDecryption,
    #[error("Failed to convert decrypted private key to KeyPair")]
    KeyPairConversion,
    #[error("Nix daemon connection failed")]
    NixDaemonConnection,
    #[error("Nix operation failed: {reason}")]
    NixOperation { reason: String },
    #[error("Database operation failed: {reason}")]
    Database { reason: String },
    #[error("Git command failed: {stderr}")]
    GitCommandFailed { stderr: String },
    #[error("Git command execution failed: {error}")]
    GitExecution { error: String },
    #[error("Failed to parse git output as UTF-8")]
    GitOutputParsing,
    #[error("Insufficient commit information returned from git")]
    InsufficientCommitInfo,
    #[error("URL parsing failed")]
    UrlParsing,
    #[error("branch {branch} does not exist on the remote")]
    BranchNotFound { branch: String },
    #[error("Tag {tag} does not exist on the remote.")]
    TagNotFound { tag: String },
    #[error("the remote has no branches")]
    EmptyRemote,
    #[error(
        "Gradient can't find the name of the default branch, because no branch points at the HEAD commit of the remote. Set a branch in the trigger."
    )]
    HeadWithoutBranch,
    #[error("Host key read failed: {reason}")]
    SshHostKeyReadFailed { reason: String },
    #[error("Project not found with ID: {id}")]
    ProjectNotFound { id: gradient_types::ids::ProjectId },
    #[error("{reason}")]
    GitServerAddressRefusedByAdminAllowlist { reason: String },
    #[error(
        "Input `{}` cannot use the project's Git credentials (the project's SSH key and the credentials stored for HTTPS Git). These credentials apply only to the repositories of the project's tasks and the hosts in the project setting `git_credential_hosts`. Add the host of the input to this setting. Explicit lists replace the automatic hosts, which are hosts with stored HTTPS credentials and SSH hosts of project tasks.",
        redact_credentials(.url)
    )]
    RepositoryNotInProjectTasksOrAllowedHosts { url: String },
    #[error("{}", format_rate_limit_refusal(.host, .rate_limit_reset_at))]
    HostRateLimitRefused {
        host: String,
        rate_limit_reset_at: Option<DateTime<Utc>>,
    },
    #[error(
        "`{path}` in the repository is not a regular file. Replace the symbolic link, directory or submodule with a file."
    )]
    NotRegularFile { path: String },
    #[error("`{path}` in the repository is larger than {max_bytes} bytes.")]
    FileTooLarge { path: String, max_bytes: usize },
}

impl SourceError {
    pub fn short_reason_for_user(&self) -> String {
        match self {
            Self::GitCommand(message)
            | Self::GitCommandFailed { stderr: message }
            | Self::GitExecution { error: message } => {
                readable_reason_for_git_transport_error(message).to_owned()
            }
            Self::BranchNotFound { .. }
            | Self::TagNotFound { .. }
            | Self::EmptyRemote
            | Self::HeadWithoutBranch
            | Self::InvalidUrl(_)
            | Self::UrlParsing
            | Self::GitServerAddressRefusedByAdminAllowlist { .. }
            | Self::RepositoryNotInProjectTasksOrAllowedHosts { .. }
            | Self::HostRateLimitRefused { .. }
            | Self::NotRegularFile { .. }
            | Self::FileTooLarge { .. } => self.to_string(),
            _ => "Gradient failed to check the repository. Details live in the server log."
                .to_owned(),
        }
    }
}

fn format_rate_limit_refusal(host: &str, rate_limit_reset_at: &Option<DateTime<Utc>>) -> String {
    let reset = match rate_limit_reset_at {
        Some(reset) => format!("Limits reset at {}.", reset.format("%Y-%m-%d %H:%M:%S UTC")),
        None => "The response gave no reset time.".to_owned(),
    };
    format!(
        "{host} rejected the request due to rate limiting. {reset} Use an access token for a higher limit. Save HTTPS credentials for {host} in the project, connect the task to a GitHub App, or ask an admin to set a server-wide GitHub token."
    )
}

pub(crate) fn rate_limit_error_from_response(
    host: &str,
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> Option<SourceError> {
    let rejection =
        OutboundHttpNonSuccessStatusError::create_error_from_response_status_and_headers(
            status,
            headers,
            String::new(),
        );
    rejection
        .is_rate_limited()
        .then(|| SourceError::HostRateLimitRefused {
            host: host.to_owned(),
            rate_limit_reset_at: rejection
                .retry_after_duration
                .and_then(|wait| chrono::TimeDelta::from_std(wait).ok())
                .map(|wait| Utc::now() + wait),
        })
}

const RETRYABLE_GIT_ERROR_PARTS: &[&str] = &[
    "status code: 5",
    "timed out",
    "made no progress",
    "connection refused",
    "connection reset",
    "connection closed",
    "broken pipe",
    "network is unreachable",
    "no route to host",
    "dns error",
    "failed to lookup address",
    "error sending request",
    "error reading a body",
    "failed to fill whole buffer",
    "unexpected end of file",
    "unexpected eof",
    "early eof",
];

pub fn is_retryable_fetch_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<SourceError>(),
            Some(SourceError::HostRateLimitRefused { .. })
        ) || cause.downcast_ref::<git2::Error>().is_some_and(|git| {
            let message = git.message().to_lowercase();
            RETRYABLE_GIT_ERROR_PARTS
                .iter()
                .any(|part| message.contains(part))
        })
    })
}

/// All network failures share the same reason, so the answer can't reveal which ports are open.
fn readable_reason_for_git_transport_error(message: &str) -> &'static str {
    let message = message.to_lowercase();
    let mentions = |patterns: &[&str]| patterns.iter().any(|p| message.contains(p));
    if mentions(&["redirect to another host blocked"]) {
        "The server redirected to a different host. Gradient blocked the redirect, so the HTTPS credentials stored for the project remain with the original host."
    } else if mentions(&[
        "repository not found",
        "could not be found",
        "does not appear to be a git repository",
        "not exported",
        "status code: 404",
        "returned error: 404",
    ]) {
        "The server has no repository at this URL."
    } else if mentions(&[
        "permission denied",
        "authentication",
        "could not read username",
        "access denied",
        "unauthorized",
        "forbidden",
        "publickey",
        "status code: 401",
        "status code: 403",
        "returned error: 401",
        "returned error: 403",
    ]) {
        "The server denied access. Check that the project's SSH key or access token can read the repository."
    } else {
        "Gradient can't list branches of the Git repository at this URL. Check the URL and port. Make sure Gradient can reach the server."
    }
}

#[cfg(test)]
mod short_reason_tests {
    use super::{SourceError, is_retryable_fetch_error};
    use anyhow::Context as _;

    #[test]
    fn only_an_outage_of_the_git_server_makes_a_fetch_retryable() {
        let retryable = |message: &str| {
            let failed: Result<(), _> = Err(git2::Error::from_str(message));
            is_retryable_fetch_error(&failed.context("fetch commit").unwrap_err())
        };
        assert!(retryable("unexpected http status code: 502"));
        assert!(retryable("Connection refused (os error 111)"));
        assert!(!retryable("unexpected http status code: 404"));
        assert!(!retryable(
            "remote authentication required but no callback set"
        ));

        let limited = SourceError::HostRateLimitRefused {
            host: "git.example.com".into(),
            rate_limit_reset_at: None,
        };
        assert!(is_retryable_fetch_error(&limited.into()));
        assert!(!is_retryable_fetch_error(&anyhow::anyhow!("timed out")));
    }

    fn reason(stderr: &str) -> String {
        SourceError::GitCommandFailed {
            stderr: stderr.into(),
        }
        .short_reason_for_user()
    }

    #[test]
    fn refused_closed_and_timed_out_connections_share_one_reason_without_the_raw_error() {
        let refused = reason("Connection refused (os error 111)");
        for raw in [
            "failed to fill whole buffer",
            "connection timed out (os error 110)",
            "SSH to 10.0.0.5: Kex handshake failed",
            "failed to connect to 10.0.0.5: port 4013: Connection refused",
        ] {
            assert_eq!(reason(raw), refused, "{raw}");
        }
        assert!(!refused.contains("os error"), "{refused}");
    }

    #[test]
    fn refusal_of_a_repository_on_an_unlisted_host_hides_the_login() {
        let refusal = SourceError::RepositoryNotInProjectTasksOrAllowedHosts {
            url: "git+https://user:s3cr3t@git.example/input.git".into(),
        };
        for text in [refusal.to_string(), refusal.short_reason_for_user()] {
            assert!(!text.contains("s3cr3t"), "{text}");
            assert!(text.contains("git.example/input.git"), "{text}");
        }
    }

    #[test]
    fn missing_repositories_and_denied_access_get_their_own_reasons() {
        let missing = reason("remote: Repository not found.");
        let denied = reason("git@example.com: Permission denied (publickey).");
        assert_eq!(missing, "The server has no repository at this URL.");
        assert!(denied.starts_with("The server denied access"), "{denied}");
        assert_eq!(
            SourceError::BranchNotFound {
                branch: "main".into()
            }
            .short_reason_for_user(),
            "branch main does not exist on the remote"
        );
        assert!(
            !SourceError::Database {
                reason: "pool timed out".into()
            }
            .short_reason_for_user()
            .contains("pool")
        );
    }

    #[test]
    fn tls_guard_refused_redirect_to_other_host_short_reason_says_redirect_refused() {
        let refused = reason(
            "Refused connection to evil.example: redirect to another host blocked. The stored HTTPS credentials are for github.com only.; class=Callback (26)",
        );
        assert!(
            refused.starts_with("The server redirected to a different host."),
            "{refused}"
        );
        assert!(!refused.contains("evil.example"), "{refused}");
    }
}
