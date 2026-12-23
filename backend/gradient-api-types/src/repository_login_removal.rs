/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use serde::Serializer;
use std::borrow::Cow;

const SECRET_QUERY_KEY_WORDS: [&str; 7] = [
    "auth",
    "credential",
    "key",
    "passwd",
    "sig",
    "signature",
    "authorization",
];
const SECRET_QUERY_KEY_SUFFIXES: [&str; 3] = ["token", "secret", "password"];

pub fn redact_credentials(url: &str) -> Cow<'_, str> {
    let (address, fragment) = split_before(url, '#');
    let (location, query) = split_before(address, '?');
    let location = remove_login(location);
    let kept_query: Vec<&str> = query
        .strip_prefix('?')
        .unwrap_or_default()
        .split('&')
        .filter(|pair| !names_a_secret(pair.split('=').next().unwrap_or_default()))
        .collect();
    let query = match query.is_empty() || query.matches('&').count() + 1 == kept_query.len() {
        true => Cow::Borrowed(query),
        false if kept_query.is_empty() => Cow::Borrowed(""),
        false => Cow::Owned(format!("?{}", kept_query.join("&"))),
    };
    if location.len() + query.len() + fragment.len() == url.len() {
        return Cow::Borrowed(url);
    }
    Cow::Owned(format!("{location}{query}{fragment}"))
}

fn split_before(text: &str, separator: char) -> (&str, &str) {
    text.split_at(text.find(separator).unwrap_or(text.len()))
}

fn remove_login(location: &str) -> Cow<'_, str> {
    let Some((scheme, rest)) = location.split_once("://") else {
        return Cow::Borrowed(location);
    };
    let authority = rest.split(['/', '\\']).next().unwrap_or_default();
    let Some((login, _)) = authority.rsplit_once('@') else {
        return Cow::Borrowed(location);
    };
    let after_login = &rest[login.len() + 1..];
    let is_ssh = scheme
        .rsplit('+')
        .next()
        .is_some_and(|transport| transport.eq_ignore_ascii_case("ssh"));
    match login
        .split(':')
        .next()
        .filter(|user| is_ssh && !user.is_empty())
    {
        Some(user) => Cow::Owned(format!("{scheme}://{user}@{after_login}")),
        None => Cow::Owned(format!("{scheme}://{after_login}")),
    }
}

fn names_a_secret(query_key: &str) -> bool {
    query_key
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            SECRET_QUERY_KEY_WORDS.contains(&word)
                || SECRET_QUERY_KEY_SUFFIXES
                    .iter()
                    .any(|suffix| word.ends_with(suffix))
        })
}

pub fn serialize_repo_url_without_login<S: Serializer>(
    url: &str,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&redact_credentials(url))
}

pub fn serialize_optional_repo_address<S: Serializer>(
    url: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match url {
        Some(url) => serializer.serialize_some(&redact_credentials(url)),
        None => serializer.serialize_none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logins_and_secret_query_values_are_removed() {
        for (url, expected) in [
            ("https://user:pw@host/a/b.git", "https://host/a/b.git"),
            ("https://token@host/a?dir=x", "https://host/a?dir=x"),
            ("https://us@er:p@w@host:8443/a", "https://host:8443/a"),
            ("git+https://user:pw@host/a", "git+https://host/a"),
            ("HTTPS://user:pw@host/a", "HTTPS://host/a"),
            ("git://user:pw@host/a", "git://host/a"),
            ("ssh://git:pw@host/a", "ssh://git@host/a"),
            ("git+ssh://git:pw@host/a", "git+ssh://git@host/a"),
            ("ssh://:pw@host/a", "ssh://host/a"),
            ("https://host/a?private_token=x", "https://host/a"),
            (
                "https://host/a?ref=main&access_token=x&dir=y#z",
                "https://host/a?ref=main&dir=y#z",
            ),
            ("https://host/a?X-Amz-Signature=x&b=1", "https://host/a?b=1"),
            ("https://user:pw@host", "https://host"),
        ] {
            assert_eq!(redact_credentials(url), expected, "{url}");
        }
    }

    #[test]
    fn addresses_without_a_login_stay_the_same() {
        for url in [
            "https://host/a/b.git",
            "https://host/a@b",
            "https://host/a?dir=x@y&submodules=1",
            "ssh://git@host:22/a",
            "git@host:a/b.git",
            "github:NixOS/nixpkgs/nixos-unstable",
            "/nix/store/00000000000000000000000000000000-source",
            "git+https://host/a?ref=main&publicKeys=x",
            "https://host/a?",
            "",
        ] {
            assert_eq!(redact_credentials(url), url);
            assert!(matches!(redact_credentials(url), Cow::Borrowed(_)));
        }
    }
}
