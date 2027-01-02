/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::net::{IpAddr, Ipv6Addr};
use std::time::Duration;

use tokio::net::TcpStream;
use tracing::warn;

/// One connection is interleaving small control frames with bulk transfers. Nagle and the peer's
/// delayed ACK are adding tens of milliseconds to exactly the frames an RPC is waiting on. A socket
/// refusing the option is still working, only slower.
pub fn disable_nagle(stream: &TcpStream) {
    if let Err(e) = stream.set_nodelay(true) {
        warn!(error = %e, "failed to set TCP_NODELAY");
    }
}

pub fn enable_keepalive(stream: &TcpStream) {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(15))
        .with_retries(4);
    if let Err(e) = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive) {
        warn!(error = %e, "failed to enable TCP keepalive");
    }
}

/// A lost network closes nothing. The kernel then keeps the connection for about fifteen minutes,
/// and the worker keeps waiting on it. The server drops a silent worker after the same two minutes.
/// A worker with queued job reports for a busy server ends the session only when no queued message
/// leaves the connection for this time, counted once for each started 512 KiB of the last message.
pub const UNACKNOWLEDGED_DATA_LIMIT: Duration = Duration::from_secs(120);

pub fn limit_unacknowledged_data(stream: &TcpStream) {
    #[cfg(target_os = "linux")]
    if let Err(e) =
        socket2::SockRef::from(stream).set_tcp_user_timeout(Some(UNACKNOWLEDGED_DATA_LIMIT))
    {
        warn!(error = %e, "failed to set TCP_USER_TIMEOUT");
    }
    #[cfg(not(target_os = "linux"))]
    let _ = stream;
}

pub fn rate_limit_key_for_client_ip(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & !u128::from(u64::MAX))),
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn rate_limit_key_for_client_ip_uses_ipv4_address_ipv6_64_prefix_and_ipv4_mapped_ipv4_address()
    {
        assert_eq!(
            rate_limit_key_for_client_ip(ip("203.0.113.9")),
            ip("203.0.113.9")
        );
        assert_eq!(
            rate_limit_key_for_client_ip(ip("2001:db8:1:2:ffff:ffff:ffff:ffff")),
            ip("2001:db8:1:2::")
        );
        assert_eq!(
            rate_limit_key_for_client_ip(ip("2001:db8:1:2::1")),
            ip("2001:db8:1:2::")
        );
        assert_eq!(
            rate_limit_key_for_client_ip(ip("2001:db8:1:3::")),
            ip("2001:db8:1:3::")
        );
        assert_eq!(
            rate_limit_key_for_client_ip(ip("::ffff:203.0.113.9")),
            ip("203.0.113.9")
        );
    }
}
