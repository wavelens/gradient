/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::git_network_limits::{
    GIT_OPERATION_CANCELLED, STALLED_SERVER_TIMEOUT,
    current_thread_blocking_libgit2_fetch_time_and_byte_limits_or_ordinary_fetch_limits,
};
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_util::http_validation::DestinationUrlRejectedError;
use std::future::Future;
use std::io;
use std::sync::{LazyLock, PoisonError, RwLock};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::runtime::Runtime;

static GIT_NETWORK_IO_TWO_WORKER_TOKIO_RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("gradient-git-network")
        .enable_all()
        .build()
        .expect("Build a tokio runtime for network connections to Git.")
});

static GIT_HTTP_CLIENT_RWLOCK: RwLock<Option<HttpClientForUserSuppliedUrls>> = RwLock::new(None);

#[derive(Debug, thiserror::Error)]
pub(crate) enum ConnectError {
    #[error(transparent)]
    DestinationRejectedByAdminAllowlist(#[from] DestinationUrlRejectedError),
    #[error(transparent)]
    NoAllowedAddressAcceptedTcpConnection(io::Error),
}

pub(crate) fn wait_for_git_server<F: Future>(
    longest_wait: Duration,
    future: F,
) -> io::Result<F::Output> {
    let limits =
        current_thread_blocking_libgit2_fetch_time_and_byte_limits_or_ordinary_fetch_limits();
    let wait = longest_wait.min(limits.deadline.saturating_duration_since(Instant::now()));
    GIT_NETWORK_IO_TWO_WORKER_TOKIO_RUNTIME.block_on(async {
        tokio::select! {
            biased;
            () = limits.cancellation_token.cancelled() => {
                Err(io::Error::other(GIT_OPERATION_CANCELLED))
            }
            output = tokio::time::timeout(wait, future) => output.map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "The Git server made no progress for {} seconds.",
                        wait.as_secs()
                    ),
                )
            }),
        }
    })
}

pub(crate) async fn connect_to_allowed_git_server_addresses_with_timeout(
    host: &str,
    port: u16,
    client: &HttpClientForUserSuppliedUrls,
) -> Result<TcpStream, ConnectError> {
    let addresses = client
        .allowlist()
        .allowed_socket_addresses_for_host_and_port(host, port)
        .await?;
    let mut last_error = None;
    for address in addresses {
        match tokio::time::timeout(STALLED_SERVER_TIMEOUT, TcpStream::connect(address)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(error)) => last_error = Some(error),
            Err(_) => {
                last_error = Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "Connection to {address} timed out after {} seconds",
                        STALLED_SERVER_TIMEOUT.as_secs()
                    ),
                ))
            }
        }
    }
    Err(ConnectError::NoAllowedAddressAcceptedTcpConnection(
        last_error.unwrap_or_else(|| io::ErrorKind::AddrNotAvailable.into()),
    ))
}

pub fn set_default_git_http_client(client: HttpClientForUserSuppliedUrls) {
    *GIT_HTTP_CLIENT_RWLOCK
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(client);
}

pub(super) fn clone_git_http_client_or_public_client() -> HttpClientForUserSuppliedUrls {
    GIT_HTTP_CLIENT_RWLOCK
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .unwrap_or_else(|| HttpClientForUserSuppliedUrls::shared_public_only().clone())
}

#[cfg(test)]
pub(crate) fn set_guarded_git_client_to_allow_loopback_for_tests() {
    let allowlist = gradient_util::http_validation::UserUrlDestinationAllowlist::parse(&[
        "127.0.0.0/8".to_owned(),
        "::1/128".to_owned(),
    ])
    .expect("Build a guarded HTTP client for tests with loopback addresses allowed.");
    set_default_git_http_client(
        HttpClientForUserSuppliedUrls::new(allowlist)
            .expect("Build a guarded HTTP client for tests with loopback addresses allowed."),
    );
}
