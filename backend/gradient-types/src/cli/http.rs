/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::num::{NonZeroU32, NonZeroUsize};

use clap::Args;
use gradient_derive::config_group;
use ipnet::IpNet;

#[config_group("http")]
#[derive(Args, Debug, Clone)]
pub struct HttpArgs {
    /// Maximum HTTP request body size in bytes for most endpoints, to keep an unbounded body
    /// from exhausting server memory. Build request blob uploads use a fixed 20 MiB cap.
    #[arg(default_value = "2097152")]
    pub max_request_size: NonZeroUsize,

    /// Maximum size in bytes of a source upload to `POST /build-requests/source` (as sent by
    /// `gradient build`) and of a chunked manifest in total. The built-in reverse proxies raise
    /// their body size limit to fit it.
    #[arg(default_value = "536870912")]
    pub max_source_upload_size: NonZeroUsize,

    /// CIDR ranges of peers allowed to set `X-Forwarded-For`. The defaults trust a reverse
    /// proxy on the same host. Add the addresses of a load balancer in front of the built-in
    /// nginx or Caddy as well. Both ignore loopback ranges from this list for their own clients.
    #[arg(value_delimiter = ',', default_value = "127.0.0.1/8,::1/128")]
    #[show_in_admin_config_view]
    pub trusted_proxies: Vec<String>,

    /// Clients in these CIDR ranges receive a cache's `local_priority`, if set and non-zero.
    #[arg(
        value_delimiter = ',',
        default_value = "192.168.0.0/16,172.16.0.0/12,100.64.0.0/10,10.0.0.0/8,fc00::/7"
    )]
    #[show_in_admin_config_view]
    pub local_ips: Vec<String>,

    /// Sustained requests per second each client IP can make to the binary cache (`narinfo`,
    /// NAR and cache proto endpoints). Nix asks for one narinfo per path of a closure.
    #[arg(default_value = "1000")]
    pub cache_requests_per_second: NonZeroU32,

    /// Requests each client IP can make to the binary cache in a burst before
    /// {option}`services.gradient.http.cacheRequestsPerSecond` applies.
    #[arg(default_value = "20000")]
    pub cache_request_burst: NonZeroU32,

    /// The maximum number of simultaneously open connections from one client IP for a visitor
    /// without an account or API key. WebSocket connections and streams of build logs both count
    /// toward this limit. IPv6 addresses use the /64 network for this limit. The connection limit
    /// can put a ceiling on the number of database queries one address can cause. WebSocket
    /// connections repeat an access check once per minute. Browser tabs open at most two WebSocket connections and one stream of
    /// build logs. Extra connections get a 429 response. That response lasts until open
    /// connections from the address drop below the limit. Add the proxy entry to
    /// {option}`services.gradient.http.trustedProxies` for a reverse proxy setup. All visitors
    /// share the proxy address without that entry.
    #[arg(default_value = "256")]
    pub anonymous_websocket_max_connections_per_ip: NonZeroUsize,

    /// Maximum number of live connections that all visitors without an account can open at the
    /// same time on one server instance. Connections of signed-in users stay alive even when
    /// visitors reach this limit.
    #[arg(default_value = "4096")]
    pub anonymous_total_connection_limit: NonZeroUsize,

    /// The maximum number of live connections one account can open at the same time. WebSocket
    /// connections and build log streams count toward this total. All sessions and API keys of one
    /// user share one total. Project API keys, cache API keys and exec jobs each have an
    /// individual count. Connections over the limit receive a 429 response.
    #[arg(default_value = "1024")]
    pub max_open_connections_per_account: NonZeroUsize,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid CIDR `{entry}`: {source}")]
pub struct CidrParseError {
    pub entry: String,
    #[source]
    pub source: ipnet::AddrParseError,
}

pub fn parse_cidr_list(entries: &[String]) -> Result<Vec<IpNet>, CidrParseError> {
    entries
        .iter()
        .map(|raw| raw.trim())
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            entry.parse().map_err(|source| CidrParseError {
                entry: entry.to_string(),
                source,
            })
        })
        .collect()
}

pub fn in_any(ip: std::net::IpAddr, nets: &[IpNet]) -> bool {
    nets.iter().any(|n| n.contains(&ip))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    fn cidrs(list: &str) -> Vec<String> {
        list.split(',').map(str::to_owned).collect()
    }

    #[test]
    fn parse_cidr_list_reads_entries_and_skips_blanks() {
        for blank in ["", "   ", " , , "] {
            assert!(
                parse_cidr_list(&cidrs(blank)).unwrap().is_empty(),
                "{blank:?}"
            );
        }
        let v = parse_cidr_list(&cidrs("10.0.0.0/8")).unwrap();
        assert_eq!(v.len(), 1);
        assert!(v[0].contains(&IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3))));
        let v = parse_cidr_list(&cidrs("fd00::/8")).unwrap();
        assert_eq!(v.len(), 1);
        assert!(v[0].contains(&IpAddr::V6("fd00::1".parse::<Ipv6Addr>().unwrap())));
        assert_eq!(
            parse_cidr_list(&cidrs("  10.0.0.0/8 , ::1/128 ,192.168.0.0/16"))
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn parse_cidr_list_names_the_malformed_entry() {
        for (list, bad) in [
            ("not-a-cidr", "not-a-cidr"),
            ("10.0.0.0/8, banana, 192.168.0.0/16", "banana"),
        ] {
            let err = parse_cidr_list(&cidrs(list)).unwrap_err().to_string();
            assert!(err.contains(bad), "{list}: {err}");
        }
    }

    #[test]
    fn in_any_matches_members_of_ipv4_and_ipv6_networks() {
        let nets = parse_cidr_list(&cidrs("10.0.0.0/8, 192.168.0.0/16")).unwrap();
        assert!(in_any(IpAddr::V4(Ipv4Addr::new(10, 4, 5, 6)), &nets));
        assert!(in_any(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)), &nets));
        assert!(!in_any(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), &nets));

        let nets = parse_cidr_list(&cidrs("fd00::/8")).unwrap();
        assert!(in_any(IpAddr::V6("fd00::abcd".parse().unwrap()), &nets));
        assert!(!in_any(IpAddr::V6("2001:db8::1".parse().unwrap()), &nets));
    }
}
