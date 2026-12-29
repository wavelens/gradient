/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cmp::Reverse;
use std::collections::BTreeMap;

use aho_corasick::AhoCorasick;
use anyhow::{Context as _, Result};
use gradient_types::input::redact_credentials_in_text;
use gradient_util::http_base_url::{
    strip_url_credentials_query_and_fragment_from_text,
    upstream_cache_url_for_display_without_username_password_query_and_fragment,
};
use sha2::{Digest as _, Sha256};

use crate::schema::ReportOptions;

const STORE_DIR: &str = "/nix/store";
const STORE_HASH_LENGTH: usize = 32;
const SHORT_COMMIT_LENGTH: usize = 7;
const MIN_NAME_LENGTH_FOR_FREE_TEXT: usize = 3;
const PACKAGE: &str = "pkg";
const REPOSITORY: &str = "repo";

const PUBLIC_HOSTS: [&str; 6] = [
    "github.com",
    "gitlab.com",
    "codeberg.org",
    "bitbucket.org",
    "git.sr.ht",
    "cache.nixos.org",
];
const FLAKE_HOST_NAMES: [&str; 3] = ["github", "gitlab", "sourcehut"];
const KEPT_REPOSITORY_QUERY_KEYS: [&str; 7] = [
    "ref",
    "rev",
    "dir",
    "submodules",
    "shallow",
    "allRefs",
    "lfs",
];
const PUBLIC_SYSTEM_FEATURES: [&str; 7] = [
    "apple-virt",
    "benchmark",
    "big-parallel",
    "ca-derivations",
    "kvm",
    "nixos-test",
    "uid-range",
];

#[derive(Clone, Copy)]
struct TokenSalt([u8; 32]);

impl TokenSalt {
    fn token(self, value: &str, kind: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.0);
        hasher.update(kind.as_bytes());
        hasher.update([0x1f]);
        hasher.update(value.as_bytes());
        let digest: [u8; 32] = hasher.finalize().into();
        let hex: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
        format!("{kind}-{hex}")
    }

    fn package_token(self, name: &str) -> String {
        match name.strip_suffix(".drv") {
            Some(package) => format!("{}.drv", self.token(package, PACKAGE)),
            None => self.token(name, PACKAGE),
        }
    }
}

pub struct Redactor {
    opts: ReportOptions,
    salt: TokenSalt,
    tokens: BTreeMap<String, String>,
}

impl Redactor {
    pub fn new(opts: ReportOptions) -> Self {
        Self {
            opts,
            salt: TokenSalt(rand::random()),
            tokens: BTreeMap::new(),
        }
    }

    fn register(&mut self, original: &str, token: &str) {
        if original.len() >= MIN_NAME_LENGTH_FOR_FREE_TEXT {
            self.tokens
                .entry(original.to_ascii_lowercase())
                .or_insert_with(|| token.to_owned());
        }
    }

    fn replace(&mut self, value: &str, kind: &str) -> String {
        let token = self.salt.token(value, kind);
        self.register(value, &token);
        token
    }

    pub fn identity(&mut self, value: &str, kind: &str) -> String {
        if !self.opts.anonymize_identities || value.is_empty() {
            return value.to_owned();
        }
        let token = self.replace(value, kind);
        if kind == "commit"
            && let Some(short) = value.get(..SHORT_COMMIT_LENGTH)
        {
            self.register(short, &token);
        }
        token
    }

    pub fn feature(&mut self, feature: &str) -> String {
        if PUBLIC_SYSTEM_FEATURES.contains(&feature) || feature.starts_with("gccarch-") {
            return feature.to_owned();
        }
        self.identity(feature, "feature")
    }

    pub fn package(&mut self, value: &str) -> String {
        if !self.opts.anonymize_packages || value.is_empty() {
            return value.to_owned();
        }
        let package = value.strip_suffix(".drv").unwrap_or(value);
        let token = self.salt.token(package, PACKAGE);
        self.register(package, &token);
        self.salt.package_token(value)
    }

    pub fn attribute(&mut self, value: &str) -> String {
        if !self.opts.anonymize_packages || value.is_empty() {
            return value.to_owned();
        }
        self.replace(value, "attr")
    }

    pub fn anonymize_unknown(&mut self, value: &str) -> String {
        let anonymize = self.opts.anonymize_identities || self.opts.anonymize_packages;
        if !anonymize || value.is_empty() {
            return redact_credentials_in_text(value).into_owned();
        }
        self.replace(value, "value")
    }

    pub fn store_path(&mut self, path: &str) -> String {
        let base = path.strip_prefix("/nix/store/").unwrap_or(path);
        let Some(parts) = store_paths_in(base).next().filter(|parts| parts.hash == 0) else {
            return self.package(path);
        };
        let start = path.len() - base.len();
        let (hash, name) = path.split_at(start + parts.name);
        match name.split_once('/') {
            Some((name, file)) => {
                format!("{hash}{}/{}", self.package(name), self.package(file))
            }
            None => format!("{hash}{}", self.package(name)),
        }
    }

    pub fn url(&mut self, value: &str) -> String {
        let shown =
            upstream_cache_url_for_display_without_username_password_query_and_fragment(value)
                .map_or_else(
                    || {
                        let text = redact_credentials_in_text(value);
                        text.split(['?', '#']).next().unwrap_or_default().to_owned()
                    },
                    |shown| shown.url,
                );
        let token = self.identity(&shown, "url");
        if self.opts.anonymize_identities {
            let location = without_scheme(&shown).trim_end_matches('/');
            self.register(location, &token);
            let host = location.split('/').next().unwrap_or_default();
            self.replace_host(host);
        }
        token
    }

    fn replace_host(&mut self, host_and_port: &str) {
        let host = host_and_port.split(':').next().unwrap_or_default();
        if !host.is_empty() && !PUBLIC_HOSTS.contains(&host) && !FLAKE_HOST_NAMES.contains(&host) {
            self.replace(host, "host");
        }
    }

    pub fn repository(&mut self, value: &str) -> String {
        let shown = without_unknown_query_keys(&redact_credentials_in_text(value));
        let token = self.identity(&shown, REPOSITORY);
        if self.opts.anonymize_identities
            && let Some((host, path)) = repo_identity_parts(&shown)
        {
            self.replace_host(host);
            for location in [
                format!("{host}/{path}"),
                format!("{host}:{path}"),
                path.to_owned(),
            ] {
                self.register(&location, &token);
            }
            if let Some((owner, name)) = path.rsplit_once('/') {
                self.replace(owner, "owner");
                self.replace(name, REPOSITORY);
            }
        }
        token
    }

    pub fn register_tokens_from_text(&mut self, text: &str) {
        if self.opts.anonymize_packages {
            for path in store_paths_in(text) {
                self.package(&text[path.name..path.end]);
            }
        }
        if self.opts.anonymize_identities {
            for address in email_addresses_in(text) {
                self.replace(address, "mail");
            }
        }
    }

    pub fn into_text_rewriter(self) -> Result<TokenReplacer> {
        let (names, tokens): (Vec<String>, Vec<String>) = self.tokens.into_iter().unzip();
        let names = AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .build(&names)
            .context("build the matcher for known names")?;
        Ok(TokenReplacer {
            anonymize_packages: self.opts.anonymize_packages,
            anonymize_identities: self.opts.anonymize_identities,
            salt: self.salt,
            names,
            tokens,
        })
    }
}

pub struct TokenReplacer {
    anonymize_packages: bool,
    anonymize_identities: bool,
    salt: TokenSalt,
    names: AhoCorasick,
    tokens: Vec<String>,
}

struct TextSpan {
    start: usize,
    end: usize,
    replacement: SpanReplacement,
}

enum SpanReplacement {
    Keep,
    KnownName(usize),
    Package,
}

impl TokenReplacer {
    pub fn text(&self, text: &str) -> String {
        let text = strip_url_credentials_query_and_fragment_from_text(text);
        if !self.anonymize_packages && !self.anonymize_identities {
            return text;
        }

        let mut out = String::with_capacity(text.len());
        let mut position = 0;
        for span in self.spans(&text) {
            if span.start < position {
                continue;
            }
            out.push_str(&text[position..span.start]);
            let original = &text[span.start..span.end];
            match span.replacement {
                SpanReplacement::Keep => out.push_str(original),
                SpanReplacement::KnownName(name) => out.push_str(&self.tokens[name]),
                SpanReplacement::Package => {
                    let (hash, name) = original.split_at(STORE_HASH_LENGTH + 1);
                    out.push_str(hash);
                    out.push_str(&self.salt.package_token(name));
                }
            }
            position = span.end;
        }
        out.push_str(&text[position..]);
        out
    }

    fn spans(&self, text: &str) -> Vec<TextSpan> {
        let store_dirs = text.match_indices(STORE_DIR).map(|(start, dir)| TextSpan {
            start,
            end: start + dir.len(),
            replacement: SpanReplacement::Keep,
        });
        let store_paths = store_paths_in(text).map(|path| match self.anonymize_packages {
            true => TextSpan {
                start: path.hash,
                end: path.end,
                replacement: SpanReplacement::Package,
            },
            false => TextSpan {
                start: path.hash,
                end: path.name,
                replacement: SpanReplacement::Keep,
            },
        });
        let names = self
            .names
            .find_overlapping_iter(text)
            .filter(|found| is_whole_word(text, found.start(), found.end()))
            .map(|found| TextSpan {
                start: found.start(),
                end: found.end(),
                replacement: SpanReplacement::KnownName(found.pattern().as_usize()),
            });
        let mut spans: Vec<TextSpan> = store_dirs.chain(store_paths).chain(names).collect();
        spans.sort_by_key(|span| (span.start, Reverse(span.end)));
        spans
    }

    pub fn log_redactions(&self) -> &'static str {
        match (self.anonymize_identities, self.anonymize_packages) {
            (false, false) => "logins in URLs",
            (_, true) => "logins in URLs, known names, store paths",
            (true, false) => "logins in URLs, known names",
        }
    }
}

fn is_whole_word(text: &str, start: usize, end: usize) -> bool {
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
}

struct StorePathPosition {
    hash: usize,
    name: usize,
    end: usize,
}

fn store_paths_in(text: &str) -> impl Iterator<Item = StorePathPosition> {
    let is_hash_character =
        |b: &u8| matches!(b, b'0'..=b'9' | b'a'..=b'z') && !matches!(b, b'e' | b'o' | b'u' | b't');
    let is_name_character =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '?' | '=');
    text.match_indices('-').filter_map(move |(dash, _)| {
        let hash = dash.checked_sub(STORE_HASH_LENGTH)?;
        let bytes = text.as_bytes();
        if !bytes[hash..dash].iter().all(is_hash_character)
            || hash > 0 && bytes[hash - 1].is_ascii_alphanumeric()
        {
            return None;
        }
        let name = dash + 1;
        let length = text[name..]
            .find(|c| !is_name_character(c))
            .unwrap_or(text.len() - name);
        let end = name + text[name..name + length].trim_end_matches('.').len();
        (end > name).then_some(StorePathPosition { hash, name, end })
    })
}

fn email_addresses_in(text: &str) -> impl Iterator<Item = &str> {
    let is_local = |c: char| c.is_ascii_alphanumeric() || "._%+-".contains(c);
    let is_domain = |c: char| c.is_ascii_alphanumeric() || ".-".contains(c);
    text.match_indices('@').filter_map(move |(at, _)| {
        let start = text[..at].rfind(|c| !is_local(c)).map_or(0, |i| {
            i + text[i..].chars().next().map_or(1, char::len_utf8)
        });
        let rest = &text[at + 1..];
        let length = rest.find(|c| !is_domain(c)).unwrap_or(rest.len());
        let domain = rest[..length].trim_end_matches(['.', '-']);
        let is_scp_address = rest[length..]
            .strip_prefix(':')
            .is_some_and(|path| path.starts_with(is_local));
        let (_, top_level) = domain.rsplit_once('.')?;
        let is_address = start < at
            && !is_scp_address
            && top_level.len() >= 2
            && top_level.bytes().all(|b| b.is_ascii_alphabetic());
        is_address.then(|| &text[start..at + 1 + domain.len()])
    })
}

fn without_scheme(url: &str) -> &str {
    url.split_once("://").map_or(url, |(_, rest)| rest)
}

fn without_unknown_query_keys(repository: &str) -> String {
    let Some((location, query)) = repository.split_once('?') else {
        return repository.to_owned();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            let key = pair.split('=').next().unwrap_or_default();
            KEPT_REPOSITORY_QUERY_KEYS.contains(&key)
        })
        .collect();
    match kept.is_empty() {
        true => location.to_owned(),
        false => format!("{location}?{}", kept.join("&")),
    }
}

/// `host` can be the scheme of a flake reference such as `github`. A path in the file system has
/// no parts.
fn repo_identity_parts(repository: &str) -> Option<(&str, &str)> {
    let location = repository.split(['?', '#']).next()?;
    let (host, path) = match location.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?,
        None => location.split_once(':')?,
    };
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let path = match FLAKE_HOST_NAMES.contains(&host) {
        true => path
            .match_indices('/')
            .nth(1)
            .map_or(path, |(end, _)| &path[..end]),
        false => path,
    };
    (!host.is_empty() && !path.is_empty() && host != "path").then_some((host, path))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const REPO: &str = "git@git.supersandro.de:sandro/nixos-config.git";
    const HASH: &str = "2s7ijz3qblblfb903r4spy3pvd7ag35f";

    pub(crate) fn opts(identities: bool, packages: bool) -> ReportOptions {
        ReportOptions {
            anonymize_identities: identities,
            anonymize_packages: packages,
            include_logs: true,
            include_instance: true,
            include_exec: true,
        }
    }

    pub(crate) fn redactor(identities: bool, packages: bool) -> Redactor {
        Redactor::new(opts(identities, packages))
    }

    fn rewritten(mut redactor: Redactor, text: &str) -> String {
        redactor.register_tokens_from_text(text);
        redactor.into_text_rewriter().expect("matcher").text(text)
    }

    #[test]
    fn a_token_is_stable_within_a_report_and_differs_between_reports() {
        let mut r = redactor(true, false);
        let first = r.identity(REPO, "repo");
        assert_eq!(first, r.identity(REPO, "repo"));
        assert!(first.starts_with("repo-") && !first.contains("supersandro"));
        assert_ne!(first, redactor(true, false).identity(REPO, "repo"));
    }

    #[test]
    fn the_two_options_are_independent() {
        let mut r = redactor(true, false);
        assert_eq!(r.package("hello-2.12"), "hello-2.12");
        assert_ne!(r.identity(REPO, "repo"), REPO);

        let mut r = redactor(false, true);
        assert_eq!(r.identity(REPO, "repo"), REPO);
        assert_ne!(r.package("hello-2.12"), "hello-2.12");
    }

    #[test]
    fn store_path_keeps_its_hash_and_shares_the_token_of_its_package() {
        let mut r = redactor(true, true);
        let token = r.package("clap_complete-4.6.9");
        for (path, expected) in [
            (
                format!("/nix/store/{HASH}-clap_complete-4.6.9"),
                format!("/nix/store/{HASH}-{token}"),
            ),
            (
                format!("{HASH}-clap_complete-4.6.9.drv"),
                format!("{HASH}-{token}.drv"),
            ),
        ] {
            assert_eq!(r.store_path(&path), expected);
        }
        let kept = format!("/nix/store/{HASH}-clap_complete-4.6.9");
        assert_eq!(redactor(true, false).store_path(&kept), kept);
    }

    #[test]
    fn the_longest_known_name_is_replaced_once() {
        let mut r = redactor(true, false);
        r.identity("acme", "user");
        let long = r.identity("acme-infra", "user");
        assert_eq!(
            rewritten(r, "built by ACME-infra today"),
            format!("built by {long} today")
        );
    }

    #[test]
    fn a_name_inside_another_word_stays() {
        let mut r = redactor(true, false);
        let token = r.identity("ada", "user");
        assert_eq!(
            rewritten(r, "canada adapter ada: ada's"),
            format!("canada adapter {token}: {token}'s")
        );
    }

    #[test]
    fn short_names_do_not_change_text() {
        let mut r = redactor(true, true);
        r.identity("w1", "worker");
        r.package("R");
        assert_eq!(rewritten(r, "R w1 error"), "R w1 error");
    }

    #[test]
    fn a_package_of_a_store_path_is_replaced_everywhere_in_the_text() {
        let text = format!(
            "building /nix/store/{HASH}-clap_complete-4.6.9.drv. clap_complete-4.6.9 failed, see /nix/store/{HASH}-R."
        );
        let out = rewritten(redactor(true, true), &text);
        assert!(!out.contains("clap_complete"), "{out}");
        assert!(!out.contains("-R."), "{out}");
        assert_eq!(out.matches(HASH).count(), 2, "{out}");
        assert!(out.contains(".drv. pkg-"), "{out}");
    }

    #[test]
    fn a_known_name_never_changes_the_store_directory_or_a_hash() {
        let mut r = redactor(true, false);
        r.identity("store", "project");
        r.identity("nix", "project");
        let text = format!("/nix/store/{HASH}-hello");
        assert_eq!(rewritten(r, &text), text);
    }

    #[test]
    fn mail_addresses_are_replaced_and_package_versions_stay() {
        let out = rewritten(
            redactor(true, false),
            "Signed-off-by: Ada <ada.l@acme.example>. npm left-pad@1.3.0 ada.l@acme.example",
        );
        assert!(!out.contains("acme"), "{out}");
        assert!(out.contains("left-pad@1.3.0"), "{out}");
    }

    #[test]
    fn every_part_of_a_repository_url_is_replaced_in_text() {
        for repository in [
            "git@git.acme.example:widgets/secret-app.git",
            "https://bot:hunter2@git.acme.example/widgets/secret-app.git?ref=main",
            "git+ssh://git@git.acme.example/widgets/secret-app",
        ] {
            let mut r = redactor(true, false);
            let token = r.repository(repository);
            assert!(!token.contains("acme"), "{token}");
            let out = rewritten(
                r,
                "fetch https://git.acme.example/widgets/secret-app.git in secret-app of Widgets from git.acme.example",
            );
            for part in ["acme", "widgets", "Widgets", "secret-app"] {
                assert!(!out.contains(part), "{repository}: {out}");
            }
            assert!(out.contains(&format!("https://{token}.git")), "{out}");
        }
    }

    #[test]
    fn a_public_git_host_stays_readable() {
        let mut r = redactor(true, false);
        r.repository("github:acme/app/main");
        let out = rewritten(r, "https://github.com/acme/app github:acme/app");
        assert!(out.contains("https://github.com/repo-"), "{out}");
        assert!(!out.contains("acme"), "{out}");
    }

    #[test]
    fn logins_and_query_tokens_are_removed_from_urls_without_any_option() {
        let mut r = redactor(false, false);
        assert_eq!(
            r.repository("https://bot:pw@h.example/a/b?access_token=x&ref=main"),
            "https://h.example/a/b?ref=main"
        );
        assert_eq!(
            r.url("https://u:p@cache.example/path?token=x"),
            "https://cache.example/path"
        );
        assert_eq!(r.url("https://u:p w@h/x?token=y"), "https://h/x");
        assert_eq!(
            rewritten(r, "git clone https://bot:pw@h.example/a?x=1"),
            "git clone https://h.example/a"
        );
    }

    #[test]
    fn a_short_commit_id_gets_the_token_of_the_commit() {
        let mut r = redactor(true, false);
        let token = r.identity("9fceb02d0ae598e95dc970b74767f19372d61af8", "commit");
        assert_eq!(rewritten(r, "HEAD is 9fceb02"), format!("HEAD is {token}"));
    }
}
