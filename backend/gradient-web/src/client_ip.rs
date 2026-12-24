/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! `X-Forwarded-For` is honoured only when the peer itself is in `trusted_proxies`. An internet
//! client cannot spoof its apparent origin this way.

use axum::extract::connect_info::MockConnectInfo;
use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{Extensions, HeaderMap};
use ipnet::IpNet;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

pub struct OptionalPeer(pub Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for OptionalPeer {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(OptionalPeer(peer_socket(&parts.extensions)))
    }
}

fn peer_socket(extensions: &Extensions) -> Option<SocketAddr> {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0)
        .or_else(|| extensions.get::<MockConnectInfo<SocketAddr>>().map(|m| m.0))
}

pub fn read_tcp_peer_ip_from_extensions(extensions: &Extensions) -> IpAddr {
    peer_socket(extensions).map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |peer| peer.ip())
}

#[derive(Debug, Clone, Copy)]
pub struct ClientIp(pub IpAddr);

pub fn resolve_client_ip(headers: &HeaderMap, peer: IpAddr, trusted_proxies: &[IpNet]) -> IpAddr {
    let peer = peer.to_canonical();
    if !in_any(peer, trusted_proxies) {
        return peer;
    }

    let entries: Vec<Option<IpAddr>> = headers
        .get_all("x-forwarded-for")
        .iter()
        .flat_map(|line| line.to_str().unwrap_or_default().split(','))
        .map(|entry| {
            entry
                .trim()
                .parse()
                .ok()
                .map(|ip: IpAddr| ip.to_canonical())
        })
        .collect();

    let mut nearest_known = peer;
    for entry in entries.into_iter().rev() {
        let Some(ip) = entry else {
            break;
        };
        nearest_known = ip;
        if !in_any(ip, trusted_proxies) {
            break;
        }
    }
    nearest_known
}

fn in_any(ip: IpAddr, nets: &[IpNet]) -> bool {
    nets.iter().any(|n| n.contains(&ip))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn nets(list: &[&str]) -> Vec<IpNet> {
        list.iter().map(|s| s.parse().unwrap()).collect()
    }

    fn headers_with_xff(xff: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", HeaderValue::from_str(xff).unwrap());
        h
    }

    #[test]
    fn untrusted_peer_no_xff_returns_peer() {
        let trusted = nets(&["127.0.0.1/32"]);
        let h = HeaderMap::new();
        assert_eq!(
            resolve_client_ip(&h, ip("8.8.8.8"), &trusted),
            ip("8.8.8.8")
        );
    }

    #[test]
    fn untrusted_peer_with_xff_ignores_xff() {
        let trusted = nets(&["127.0.0.1/32"]);
        let h = headers_with_xff("10.0.0.5");
        assert_eq!(
            resolve_client_ip(&h, ip("8.8.8.8"), &trusted),
            ip("8.8.8.8")
        );
    }

    #[test]
    fn trusted_peer_no_xff_returns_peer() {
        let trusted = nets(&["127.0.0.1/32"]);
        let h = HeaderMap::new();
        assert_eq!(
            resolve_client_ip(&h, ip("127.0.0.1"), &trusted),
            ip("127.0.0.1")
        );
    }

    #[test]
    fn trusted_peer_single_xff_returns_xff() {
        let trusted = nets(&["127.0.0.1/32"]);
        let h = headers_with_xff("10.0.0.5");
        assert_eq!(
            resolve_client_ip(&h, ip("127.0.0.1"), &trusted),
            ip("10.0.0.5")
        );
    }

    #[test]
    fn trusted_peer_multi_xff_stops_at_first_untrusted_from_right() {
        let trusted = nets(&["127.0.0.1/32"]);
        let h = headers_with_xff("10.0.0.5, 127.0.0.1");
        assert_eq!(
            resolve_client_ip(&h, ip("127.0.0.1"), &trusted),
            ip("10.0.0.5")
        );
    }

    #[test]
    fn trusted_peer_all_xff_trusted_returns_leftmost() {
        let trusted = nets(&["127.0.0.0/8"]);
        let h = headers_with_xff("127.0.0.7, 127.0.0.8");
        assert_eq!(
            resolve_client_ip(&h, ip("127.0.0.1"), &trusted),
            ip("127.0.0.7")
        );
    }

    #[test]
    fn entries_left_of_a_malformed_entry_are_not_used() {
        let trusted = nets(&["127.0.0.1/32", "10.0.0.0/8"]);
        for (header, expected) in [
            ("garbage, 192.0.2.5", "192.0.2.5"),
            ("192.0.2.5, garbage", "127.0.0.1"),
            ("192.0.2.5, garbage, 10.0.0.5", "10.0.0.5"),
        ] {
            assert_eq!(
                resolve_client_ip(&headers_with_xff(header), ip("127.0.0.1"), &trusted),
                ip(expected),
                "{header}"
            );
        }
    }

    #[test]
    fn a_line_that_is_not_text_ends_the_search() {
        let trusted = nets(&["127.0.0.1/32"]);
        let mut h = headers_with_xff("192.0.2.5");
        h.append("x-forwarded-for", HeaderValue::from_bytes(b"\xff").unwrap());
        assert_eq!(
            resolve_client_ip(&h, ip("127.0.0.1"), &trusted),
            ip("127.0.0.1")
        );
    }

    #[test]
    fn ipv6_peer_and_xff() {
        let trusted = nets(&["::1/128"]);
        let h = headers_with_xff("fd00::1");
        assert_eq!(resolve_client_ip(&h, ip("::1"), &trusted), ip("fd00::1"));
    }

    #[test]
    fn empty_xff_string_returns_peer() {
        let trusted = nets(&["127.0.0.1/32"]);
        let h = headers_with_xff("");
        assert_eq!(
            resolve_client_ip(&h, ip("127.0.0.1"), &trusted),
            ip("127.0.0.1")
        );
    }

    #[test]
    fn ipv4_mapped_ipv6_peer_matches_ipv4_trusted_cidr() {
        let trusted = nets(&["127.0.0.1/32"]);
        let h = headers_with_xff("10.0.0.5");
        let peer = ip("::ffff:127.0.0.1");
        assert_eq!(resolve_client_ip(&h, peer, &trusted), ip("10.0.0.5"));
    }

    #[test]
    fn a_client_supplied_line_before_the_proxy_line_is_not_trusted() {
        let trusted = nets(&["127.0.0.1/32"]);
        let mut h = headers_with_xff("192.0.2.10");
        h.append("x-forwarded-for", HeaderValue::from_static("203.0.113.7"));
        assert_eq!(
            resolve_client_ip(&h, ip("127.0.0.1"), &trusted),
            ip("203.0.113.7")
        );
    }

    #[test]
    fn all_malformed_xff_returns_peer() {
        let trusted = nets(&["127.0.0.1/32"]);
        let h = headers_with_xff("garbage, also-garbage");
        assert_eq!(
            resolve_client_ip(&h, ip("127.0.0.1"), &trusted),
            ip("127.0.0.1")
        );
    }
}
