/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::git_network_limits::{
    BlockingGitFetchOperationLimits, CURRENT_THREAD_BLOCKING_LIBGIT2_FETCH_LIMITS,
};
use super::git_transport_registration::initialize_libgit2_once;
use super::guarded_git_network_connections::clone_git_http_client_or_public_client;
use super::ssh::SshGitPrivateKeyKnownHostsAndObservations;
use crate::SourceError;
use gradient_types::repository_url_is_allowed;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_wire::types::CredentialScope;
pub use gradient_wire::types::HttpsGitCredential;
use std::cell::RefCell;
use std::thread::LocalKey;

thread_local! {
    pub(super) static CURRENT_THREAD_GIT_CREDENTIALS: RefCell<GitOperationCredentials> =
        RefCell::new(GitOperationCredentials::default());
    pub(super) static CURRENT_THREAD_GIT_TRANSPORT_ERROR: RefCell<Option<SourceError>> =
        const { RefCell::new(None) };
}

pub(super) fn is_host_rate_limit_refused() -> bool {
    CURRENT_THREAD_GIT_TRANSPORT_ERROR
        .with_borrow(|stored| matches!(stored, Some(SourceError::HostRateLimitRefused { .. })))
}

#[derive(Clone, Debug)]
pub struct GitOperationCredentials {
    pub ssh_git_private_key_and_known_hosts: Option<SshGitPrivateKeyKnownHostsAndObservations>,
    pub https_git_credentials: Vec<HttpsGitCredential>,
    allowed_hosts_and_repositories: Option<CredentialScope>,
    allowlisted_http_client: HttpClientForUserSuppliedUrls,
}

impl Default for GitOperationCredentials {
    fn default() -> Self {
        Self::from_ssh_key_known_hosts_and_https_credentials(None, Vec::new())
    }
}

impl From<Option<SshGitPrivateKeyKnownHostsAndObservations>> for GitOperationCredentials {
    fn from(ssh: Option<SshGitPrivateKeyKnownHostsAndObservations>) -> Self {
        Self::from_ssh_key_known_hosts_and_https_credentials(ssh, Vec::new())
    }
}

impl GitOperationCredentials {
    pub fn from_ssh_key_known_hosts_and_https_credentials(
        ssh_git_private_key_and_known_hosts: Option<SshGitPrivateKeyKnownHostsAndObservations>,
        https_git_credentials: Vec<HttpsGitCredential>,
    ) -> Self {
        Self {
            ssh_git_private_key_and_known_hosts,
            https_git_credentials,
            allowed_hosts_and_repositories: None,
            allowlisted_http_client: clone_git_http_client_or_public_client(),
        }
    }

    pub fn with_guarded_http_client(mut self, client: HttpClientForUserSuppliedUrls) -> Self {
        self.allowlisted_http_client = client;
        self
    }

    pub fn restrict_to_allowed_urls(mut self, scope: Option<CredentialScope>) -> Self {
        self.allowed_hosts_and_repositories = scope;
        self
    }

    pub fn allows_url(&self, url: &str) -> bool {
        self.allowed_hosts_and_repositories
            .as_ref()
            .is_none_or(|scope| repository_url_is_allowed(scope, url))
    }

    pub fn http_client(&self) -> &HttpClientForUserSuppliedUrls {
        &self.allowlisted_http_client
    }
}

pub(crate) fn run_blocking_libgit2_operation_with_git_credentials<T, E: From<SourceError>>(
    credentials: &GitOperationCredentials,
    limits: BlockingGitFetchOperationLimits,
    operation: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    initialize_libgit2_once();
    let previous = CURRENT_THREAD_BLOCKING_LIBGIT2_FETCH_LIMITS.replace(Some(limits));
    let _restore = Restore(&CURRENT_THREAD_BLOCKING_LIBGIT2_FETCH_LIMITS, previous);
    let previous_error = CURRENT_THREAD_GIT_TRANSPORT_ERROR.take();
    let _restore_error = Restore(&CURRENT_THREAD_GIT_TRANSPORT_ERROR, previous_error);
    let result = run_with_replaced_thread_local_git_credentials(credentials.clone(), operation);
    match (result, CURRENT_THREAD_GIT_TRANSPORT_ERROR.take()) {
        (Err(_), Some(error)) => Err(error.into()),
        (result, _) => result,
    }
}

pub(super) fn run_with_replaced_thread_local_git_credentials<T>(
    credentials: GitOperationCredentials,
    operation: impl FnOnce() -> T,
) -> T {
    let previous = CURRENT_THREAD_GIT_CREDENTIALS.replace(credentials);
    let _restore = Restore(&CURRENT_THREAD_GIT_CREDENTIALS, previous);
    operation()
}

pub(super) struct Restore<T: Default + 'static>(
    pub(super) &'static LocalKey<RefCell<T>>,
    pub(super) T,
);

impl<T: Default + 'static> Drop for Restore<T> {
    fn drop(&mut self) {
        self.0.set(std::mem::take(&mut self.1));
    }
}
