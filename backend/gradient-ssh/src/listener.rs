/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::server::SshServer;
use gradient_util::net::rate_limit_key_for_client_ip;
use gradient_util::per_key_open_slot_limit::OpenSlotLimitPerKey;
use gradient_util::shutdown::{CancellationToken, Shutdown};
use russh::Disconnect;
use socket2::{Domain, Socket, Type};
use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const BACKLOG: i32 = 1024;
const SSH_LOGIN_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_UNLOGGED_IN_CONNECTIONS: usize = 1024;
const MAX_UNLOGGED_IN_CONNECTIONS_PER_CLIENT_NETWORK: usize = 64;
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

pub(crate) async fn bind(host: &str, port: u16) -> io::Result<TcpListener> {
    let addr = tokio::net::lookup_host((host, port))
        .await?
        .next()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("{host} resolves to no address"),
            )
        })?;
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
    if addr.is_ipv6() {
        socket.set_only_v6(false)?;
    }
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(BACKLOG)?;
    TcpListener::from_std(socket.into())
}

pub(crate) struct ConnectionPermits {
    all: Arc<Semaphore>,
    per_network: OpenSlotLimitPerKey<IpAddr>,
}

pub(crate) struct ConnectionBeforeLoginPermit {
    _all: OwnedSemaphorePermit,
    _network: OwnedSemaphorePermit,
}

impl ConnectionPermits {
    pub(crate) fn new() -> Self {
        Self {
            all: Arc::new(Semaphore::new(MAX_UNLOGGED_IN_CONNECTIONS)),
            per_network: OpenSlotLimitPerKey::new(MAX_UNLOGGED_IN_CONNECTIONS_PER_CLIENT_NETWORK),
        }
    }

    fn try_acquire(&self, client: IpAddr) -> Option<ConnectionBeforeLoginPermit> {
        Some(ConnectionBeforeLoginPermit {
            _network: self
                .per_network
                .try_acquire_open_slot_for_key(rate_limit_key_for_client_ip(client))?,
            _all: Arc::clone(&self.all).try_acquire_owned().ok()?,
        })
    }
}

pub(crate) async fn accept_connections(
    listener: TcpListener,
    config: Arc<russh::server::Config>,
    server: SshServer,
    permits: Arc<ConnectionPermits>,
    shutdown: Shutdown,
) {
    loop {
        let (stream, client) = tokio::select! {
            accepted = accept_next_connection(|| listener.accept()) => accepted,
            () = shutdown.cancelled() => return,
        };
        let Some(permit) = permits.try_acquire(client.ip()) else {
            continue;
        };
        shutdown.spawn(run_connection(
            stream,
            config.clone(),
            server.new_client_connection(),
            permit,
            shutdown.token(),
        ));
    }
}

async fn accept_next_connection<T, F>(mut accept: impl FnMut() -> F) -> T
where
    F: Future<Output = io::Result<T>>,
{
    loop {
        match accept().await {
            Ok(accepted) => return accepted,
            Err(error) => {
                tracing::warn!(%error, "The SSH server failed to accept a connection. Retrying.");
                tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
            }
        }
    }
}

async fn run_connection(
    stream: TcpStream,
    config: Arc<russh::server::Config>,
    connection: crate::server::Connection,
    permit: ConnectionBeforeLoginPermit,
    shutdown: CancellationToken,
) {
    let login_cancel_token = connection.login_cancel_token();
    let login_deadline = tokio::time::Instant::now() + SSH_LOGIN_TIMEOUT;
    let started = russh::server::run_stream(config, stream, connection);
    let Ok(Ok(mut session)) = tokio::time::timeout_at(login_deadline, started).await else {
        return;
    };
    let handle = session.handle();
    let reason = tokio::select! {
        _ = &mut session => return,
        () = shutdown.cancelled() => "server shutting down",
        () = tokio::time::sleep_until(login_deadline) => "login took too long",
        () = login_cancel_token.cancelled() => {
            drop(permit);
            tokio::select! {
                _ = &mut session => return,
                () = shutdown.cancelled() => "server shutting down",
            }
        }
    };
    let _ = handle
        .disconnect(Disconnect::ByApplication, reason.into(), String::new())
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[tokio::test(start_paused = true)]
    async fn a_failed_accept_does_not_end_the_listener() {
        let mut results = vec![Ok(7), Err(io::Error::other("too many open files"))];

        let accepted = accept_next_connection(|| std::future::ready(results.pop().unwrap())).await;

        assert_eq!(accepted, 7);
    }

    #[test]
    fn one_network_cannot_take_every_connection_before_login() {
        let permits = ConnectionPermits::new();
        let client = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let held: Vec<_> = std::iter::from_fn(|| permits.try_acquire(client)).collect();

        assert_eq!(held.len(), MAX_UNLOGGED_IN_CONNECTIONS_PER_CLIENT_NETWORK);
        assert!(
            permits
                .try_acquire(Ipv4Addr::new(192, 0, 2, 1).into())
                .is_some()
        );
        drop(held);
        assert!(permits.try_acquire(client).is_some());
    }

    #[tokio::test]
    async fn unspecified_ipv6_address_accepts_ipv4_clients() {
        let listener = bind("::", 0).await.unwrap();
        let port = listener.local_addr().unwrap().port();

        TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let (_, peer) = listener.accept().await.unwrap();

        assert_eq!(peer.ip().to_canonical(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    }

    #[tokio::test]
    async fn the_unspecified_ipv6_address_accepts_ipv6_clients_when_the_host_has_the_ipv6_loopback_address()
     {
        let listener = bind("::", 0).await.unwrap();
        let port = listener.local_addr().unwrap().port();

        match TcpStream::connect(("::1", port)).await {
            Err(error) if error.kind() == io::ErrorKind::AddrNotAvailable => {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "only this test reads the variable"
                )]
                let skip = std::env::var_os("GRADIENT_SKIP_IPV6_TEST").is_some();
                assert!(
                    skip,
                    "This host has no IPv6 loopback address ::1. Set GRADIENT_SKIP_IPV6_TEST to skip this test."
                );
                return;
            }
            connected => connected.unwrap(),
        };
        listener.accept().await.unwrap();
    }
}
