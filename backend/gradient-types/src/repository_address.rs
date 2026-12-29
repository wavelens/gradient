/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::input::InputError;
use percent_encoding::percent_decode_str;
use std::net::Ipv6Addr;

/// Git, Nix, libgit2 and the `url` crate disagree about the host of some addresses. Both the
/// allowed-host check and the connection use one host, so this file reports an error for any
/// address with two readings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddressParts<'a> {
    pub scheme: Option<&'a str>,
    pub user: Option<&'a str>,
    pub host: &'a str,
    pub port: Option<u16>,
    pub path: &'a str,
}

impl<'a> AddressParts<'a> {
    pub fn parse_address(address: &'a str) -> Result<Self, InputError> {
        match address.split_once("://") {
            Some((scheme, rest)) => Self::split_scheme_address(scheme, rest),
            None => Self::split_user_host_path(address),
        }
    }

    pub fn network_protocol(&self) -> &'a str {
        self.scheme
            .map_or("ssh", |scheme| scheme.rsplit('+').next().unwrap_or(scheme))
    }

    pub fn port_or_default(&self) -> u16 {
        let protocol = self.network_protocol().to_ascii_lowercase();
        self.port.unwrap_or(match protocol.as_str() {
            "https" => 443,
            "http" => 80,
            "ssh" => 22,
            _ => 9418,
        })
    }

    fn split_scheme_address(scheme: &'a str, rest: &'a str) -> Result<Self, InputError> {
        let is_scheme = !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if !is_scheme {
            return Err(InputError::InvalidRepositoryUrl);
        }

        let (server, path_and_query) =
            rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
        let query_before_path = path_and_query.split('/').next().unwrap_or_default();
        if query_before_path.contains(['@', '\\']) {
            return Err(InputError::RepositoryUrlAmbiguous);
        }

        let (user, host_and_port) = match server.split_once('@') {
            Some((user, host_and_port)) => (Some(user), host_and_port),
            None => (None, server),
        };
        let protocol = scheme.rsplit('+').next().unwrap_or(scheme);
        let is_http =
            protocol.eq_ignore_ascii_case("http") || protocol.eq_ignore_ascii_case("https");
        let is_ssh = protocol.eq_ignore_ascii_case("ssh");
        if is_ssh && ssh_address_has_second_host(path_and_query) {
            return Err(InputError::RepositoryUrlAmbiguous);
        }
        let user_text = user.unwrap_or_default();
        match is_ssh {
            true => check_user_text(&user_text.replace("%40", ""), false)?,
            false => check_user_text(user_text, is_http)?,
        }
        let (host, port) = split_host_and_port(host_and_port)?;
        let port = port
            .map(|port| {
                port.parse()
                    .ok()
                    .filter(|_| port.bytes().all(|b| b.is_ascii_digit()))
                    .ok_or_else(|| InputError::RepositoryUrlPortInvalid {
                        scheme: scheme.to_owned(),
                        port: port.to_owned(),
                    })
            })
            .transpose()?;
        Ok(Self {
            scheme: Some(scheme),
            user: user.filter(|user| !user.is_empty()),
            host,
            port,
            path: path_and_query.strip_prefix('/').unwrap_or(path_and_query),
        })
    }

    fn split_user_host_path(address: &'a str) -> Result<Self, InputError> {
        let (user, host_and_path) = address
            .split_once('@')
            .ok_or(InputError::InvalidRepositoryUrl)?;
        if user.is_empty() || user.contains([':', '/']) {
            return Err(InputError::InvalidRepositoryUrl);
        }
        check_user_text(user, false)?;

        let host_end = match host_and_path.starts_with('[') {
            true => host_and_path.find(']').map(|end| end + 1),
            false => host_and_path.find(':'),
        };
        let (host, path) =
            host_and_path.split_at(host_end.ok_or(InputError::InvalidRepositoryUrl)?);
        let (host, _) = split_host_and_port(host)?;
        let path = path
            .strip_prefix(':')
            .filter(|path| !path.is_empty())
            .ok_or(InputError::InvalidRepositoryUrl)?;
        if path_has_second_host(path) {
            return Err(InputError::RepositoryUrlAmbiguous);
        }
        Ok(Self {
            scheme: None,
            user: Some(user),
            host,
            port: None,
            path,
        })
    }
}

fn check_user_text(user: &str, is_http: bool) -> Result<(), InputError> {
    if user.contains('\\') || !is_http && user.contains(['%', '[', ']']) {
        return Err(InputError::RepositoryUrlAmbiguous);
    }
    if user.starts_with('-') || user.contains(|c: char| c.is_control() || c.is_whitespace()) {
        return Err(InputError::InvalidRepositoryUrl);
    }
    Ok(())
}

fn split_host_and_port(host_and_port: &str) -> Result<(&str, Option<&str>), InputError> {
    let Some(bracketed) = host_and_port.strip_prefix('[') else {
        let (host, port) = match host_and_port.split_once(':') {
            Some((host, port)) if !port.contains('@') => (host, Some(port)),
            _ => (host_and_port, None),
        };
        check_host_text(host, false)?;
        return Ok((host, port));
    };
    let (host, after) = bracketed
        .split_once(']')
        .ok_or(InputError::InvalidRepositoryUrl)?;
    check_host_text(host, true)?;
    match (after.is_empty(), after.strip_prefix(':')) {
        (true, _) => Ok((host, None)),
        (false, Some(port)) => Ok((host, Some(port))),
        (false, None) => Err(InputError::RepositoryUrlAmbiguous),
    }
}

fn check_host_text(host: &str, in_brackets: bool) -> Result<(), InputError> {
    if host.contains(['@', '%', '\\', '[', ']']) {
        return Err(InputError::RepositoryUrlAmbiguous);
    }
    if in_brackets && host.contains(':') {
        return host
            .parse::<Ipv6Addr>()
            .map(drop)
            .map_err(|_| InputError::RepositoryUrlAmbiguous);
    }
    let is_host_name = !host.is_empty()
        && !host.starts_with('-')
        && host
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'));
    match is_host_name {
        true => Ok(()),
        false => Err(InputError::InvalidRepositoryUrl),
    }
}

fn ssh_address_has_second_host(path_and_query: &str) -> bool {
    let decoded: Vec<u8> = percent_decode_str(path_and_query).collect();
    decoded.windows(2).any(|pair| pair == b"@[")
}

fn path_has_second_host(path: &str) -> bool {
    path.split_once('@')
        .is_some_and(|(_, after)| after.contains(':'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_split_into_its_parts() {
        for (address, user, host, port, path) in [
            (
                "git@host.example:o/r.git",
                Some("git"),
                "host.example",
                None,
                "o/r.git",
            ),
            (
                "git@host.example:/srv/r@v1.git",
                Some("git"),
                "host.example",
                None,
                "/srv/r@v1.git",
            ),
            ("git@[::1]:o/r", Some("git"), "::1", None, "o/r"),
            ("ssh://host_1/o/r", None, "host_1", None, "o/r"),
            ("ssh://@host/o/r", None, "host", None, "o/r"),
            (
                "ssh://me%40corp.example@host/o%40%20/[r]",
                Some("me%40corp.example"),
                "host",
                None,
                "o%40%20/[r]",
            ),
            (
                "ssh://git:pw@host:2222/o/r@a:b",
                Some("git:pw"),
                "host",
                Some(2222),
                "o/r@a:b",
            ),
            (
                "git+ssh://git@[2001:db8::1]:22//srv/r",
                Some("git"),
                "2001:db8::1",
                Some(22),
                "/srv/r",
            ),
            (
                "https://u%40x:p%2Fw[1]@host:8443/o/r?dir=a",
                Some("u%40x:p%2Fw[1]"),
                "host",
                Some(8443),
                "o/r?dir=a",
            ),
            (
                "https://münchen.example/r",
                None,
                "münchen.example",
                None,
                "r",
            ),
            ("git://host", None, "host", None, ""),
        ] {
            let parts = AddressParts::parse_address(address).unwrap();
            assert_eq!(
                (parts.user, parts.host, parts.port, parts.path),
                (user, host, port, path),
                "{address}"
            );
        }
    }

    #[test]
    fn an_address_with_two_readings_is_refused_with_its_own_error() {
        for address in [
            "git@a:o@b:r",
            "git@a:o@[b]:r",
            "git@b@a:r",
            "git@[a:22]:r",
            "git@a%2Eb:r",
            "[b]x@a:r",
            "ssh://git@b@a/r",
            "ssh://git:22@b@a/r",
            "ssh://b%2F@a/r",
            "ssh://a%2F@b/r",
            "ssh://a%2Fb/r",
            "ssh://[b]x@a/r",
            "ssh://git@[::1]a/r",
            "ssh://git@[a:23]/r",
            "ssh://a#@b/r",
            "ssh://a?@b/r",
            "ssh://git@a/o%40%5Bb%5D/r",
            "git+ssh://git@a/o%40%5bb%5D/r",
            "ssh://git@a/r?x=%40%5Bb%5D/y",
            "ssh://git@a/o@[b]/r",
            "ssh://git@a/r#@[b]/y",
            "SSH://git@a/o%40[b]/r",
            "ssh://me%5Bb%5D@a/r",
            "ssh://me%2F@a/r",
            "me%40corp@a:r",
            "git://b%2F@a/r",
            "https://u@b@a/r",
            "https://b\\@a/r",
            "https://b\\a/r",
            "https://b%2Fa/r",
        ] {
            assert_eq!(
                AddressParts::parse_address(address),
                Err(InputError::RepositoryUrlAmbiguous),
                "{address}"
            );
        }
    }

    #[test]
    fn a_port_is_written_with_digits_only() {
        for port in ["+22", "-1", "", "22a", "65536", ":1"] {
            assert_eq!(
                AddressParts::parse_address(&format!("ssh://h:{port}/r")),
                Err(InputError::RepositoryUrlPortInvalid {
                    scheme: "ssh".into(),
                    port: port.into(),
                })
            );
        }
    }

    #[test]
    fn the_port_of_the_protocol_is_used_when_the_address_has_none() {
        for (address, port) in [
            ("https://h/r", 443),
            ("tarball+http://h/r", 80),
            ("hg+ssh://h/r", 22),
            ("git@h:r", 22),
            ("git+git://h/r", 9418),
            ("https://h:1/r", 1),
        ] {
            let parts = AddressParts::parse_address(address).unwrap();
            assert_eq!(parts.port_or_default(), port, "{address}");
        }
    }
}
