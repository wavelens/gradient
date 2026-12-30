/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use percent_encoding::percent_decode_str;
use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use gradient_util::http_base_url::upstream_cache_url_for_display_without_username_password_query_and_fragment;

use gradient_wire::types::CredentialScope;

use crate::input::{InputError, MAX_SLUG_NAME_CHARACTER_COUNT};
use crate::repository_address::AddressParts;

const ALLOWED_TASK_REPOSITORY_URL_SCHEMES: [&str; 4] = ["https", "http", "ssh", "git"];
const GIT_REPOSITORY_FLAKE_URL_PREFIX: &str = "git+";

/// `builtins.getFlake` is accepting `ssh://`, `http://` and `https://` URLs only with a
/// `git+` prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryUrl {
    url: String,
    git_connection_url: String,
    git_server_host_name: String,
    git_server_port: Option<u16>,
    repository_path: String,
}

impl RepositoryUrl {
    pub fn git_connection_url(&self) -> &str {
        &self.git_connection_url
    }

    pub fn git_server_host_name(&self) -> &str {
        &self.git_server_host_name
    }

    pub fn git_server_port(&self) -> Option<u16> {
        self.git_server_port
    }

    pub fn repository_path(&self) -> &str {
        &self.repository_path
    }

    pub fn repository_name(&self) -> &str {
        let last_segment = self
            .repository_path
            .trim_end_matches('/')
            .rsplit(['/', ':'])
            .next()
            .unwrap_or_default();
        last_segment.strip_suffix(".git").unwrap_or(last_segment)
    }

    pub fn git_connection_url_for_log_without_username_password_and_query(&self) -> String {
        upstream_cache_url_for_display_without_username_password_query_and_fragment(
            &self.git_connection_url,
        )
        .map_or_else(
            || format!("{}:{}", self.git_server_host_name, self.repository_path),
            |shown| shown.url,
        )
    }

    #[cfg(any(test, feature = "test-functions"))]
    pub fn local_test_repository(directory: &std::path::Path) -> Self {
        let url = format!("file://{}", directory.display());
        Self {
            url: url.clone(),
            git_connection_url: url,
            git_server_host_name: String::new(),
            git_server_port: None,
            repository_path: directory.display().to_string(),
        }
    }

    fn normalize(url: &str) -> String {
        if url.starts_with("ssh://")
            || url.starts_with("http://")
            || url.starts_with("https://")
            || url.starts_with("git://")
        {
            format!("git+{}", url)
        } else {
            url.to_string()
        }
    }

    pub fn resolve_submodule_url(&self, submodule_url: &str) -> Result<Self, InputError> {
        if !submodule_url.starts_with("./") && !submodule_url.starts_with("../") {
            return submodule_url.parse();
        }
        if submodule_url
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '#' | '\\' | '?'))
        {
            return Err(InputError::InvalidRepositoryUrl);
        }
        let path = self.repository_path.trim_start_matches('/');
        let server = self
            .git_connection_url
            .strip_suffix(path)
            .ok_or(InputError::InvalidRepositoryUrl)?;
        let mut segments: Vec<&str> = path
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect();
        for segment in submodule_url.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    segments.pop().ok_or_else(|| {
                        InputError::SubmoduleUrlLeavesServerRoot(submodule_url.into())
                    })?;
                }
                name => segments.push(name),
            }
        }
        let resolved_path = segments.join("/");
        let separator = match server.ends_with(['/', ':']) {
            true => "",
            false => "/",
        };
        let git_connection_url = format!("{server}{separator}{resolved_path}");
        Ok(Self {
            url: Self::normalize(&git_connection_url),
            repository_path: match self.repository_path.starts_with('/') {
                true => format!("/{resolved_path}"),
                false => resolved_path,
            },
            git_connection_url,
            git_server_host_name: self.git_server_host_name.clone(),
            git_server_port: self.git_server_port,
        })
    }

    pub fn with_rev(self, commit_hash: &str) -> Result<NixFlakeUrl, InputError> {
        if commit_hash.len() != 40 {
            return Err(InputError::InvalidCommitHashLength);
        }
        Ok(NixFlakeUrl {
            url: self.url,
            rev: commit_hash.to_string(),
        })
    }
}

impl FromStr for RepositoryUrl {
    type Err = InputError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.is_empty()
            || s.chars()
                .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '#' | '\\'))
        {
            return Err(InputError::InvalidRepositoryUrl);
        }

        if s.contains("file://") || s.starts_with("file") {
            return Err(InputError::LocalFileUrlNotAllowed);
        }

        let clone_url = RepositoryLocation::check(s)?.clone_url;
        let address = AddressParts::parse_address(clone_url)?;
        let transport_url = match address.scheme {
            Some(scheme) => {
                let transport_scheme = scheme
                    .strip_prefix(GIT_REPOSITORY_FLAKE_URL_PREFIX)
                    .unwrap_or(scheme);
                if !ALLOWED_TASK_REPOSITORY_URL_SCHEMES.contains(&transport_scheme) {
                    return Err(InputError::InvalidRepositoryUrl);
                }
                clone_url
                    .strip_prefix(GIT_REPOSITORY_FLAKE_URL_PREFIX)
                    .unwrap_or(clone_url)
            }
            None => clone_url,
        };

        Ok(Self {
            url: Self::normalize(s),
            git_connection_url: transport_url.to_owned(),
            git_server_host_name: address.host.to_owned(),
            git_server_port: address.port,
            repository_path: address.path.to_owned(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepositoryLocation<'a> {
    pub clone_url: &'a str,
    pub flake_dir: Option<&'a str>,
    pub fetch_submodules: bool,
}

impl<'a> RepositoryLocation<'a> {
    pub fn of(url: &'a str) -> Self {
        let (clone_url, query) = split_query(url);
        let value_of = |name: &str| {
            query_pairs(query)
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value)
        };
        Self {
            clone_url,
            flake_dir: value_of("dir"),
            fetch_submodules: value_of("submodules") == Some("1"),
        }
    }

    pub fn check(url: &'a str) -> Result<Self, InputError> {
        let (_, query) = split_query(url);
        for (key, value) in query_pairs(query) {
            match key {
                "dir" => {}
                "submodules" if matches!(value, "0" | "1") => {}
                "submodules" => return Err(InputError::InvalidSubmodulesValue(value.to_owned())),
                _ => return Err(InputError::UnsupportedRepositoryQuery(key.to_owned())),
            }
        }
        let location = Self::of(url);
        if let Some(dir) = location.flake_dir {
            check_flake_dir(dir)?;
        }
        Ok(location)
    }
}

fn split_query(url: &str) -> (&str, &str) {
    url.split_once('?').unwrap_or((url, ""))
}

fn query_pairs(query: &str) -> impl Iterator<Item = (&str, &str)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
}

pub fn make_slug(text: &str, fallback: &str) -> String {
    let slug = text
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug: String = slug.chars().take(MAX_SLUG_NAME_CHARACTER_COUNT).collect();
    match slug.trim_end_matches('-') {
        "" => fallback.to_owned(),
        slug => slug.to_owned(),
    }
}

pub fn task_name_prefix_from_url(repository: &RepositoryUrl) -> String {
    format!("{}-", make_slug(repository.repository_name(), "project"))
}

pub fn repository_url_key(url: &str) -> Option<String> {
    let (host, port, path) = split_repository_url(url)?;
    let path = repository_path_without_edge_slashes_or_git_suffix(&path);
    Some(format!("{host}{port}/{path}").to_ascii_lowercase())
}

pub fn repository_url_host_port_path(url: &str) -> Option<String> {
    let (host, port, raw_path) = split_repository_url(url)?;
    let decoded_path = match url.contains("://") {
        true if raw_path.to_ascii_lowercase().contains("%2f") => return None,
        true => percent_decode_str(&raw_path).decode_utf8().ok()?,
        false => Cow::from(raw_path.strip_prefix('/').unwrap_or(&raw_path)),
    };
    if decoded_path.split('/').any(|segment| segment == "..") {
        return None;
    }
    let path = repository_path_without_edge_slashes_or_git_suffix(&decoded_path);
    let path = match decoded_path.starts_with('/') && path.starts_with('~') {
        true => format!("/{path}"),
        false => path.to_owned(),
    };
    Some(match host.contains(':') {
        true => format!("[{host}]{port}/{path}"),
        false => format!("{host}{port}/{path}"),
    })
}

fn split_repository_url(url: &str) -> Option<(String, String, String)> {
    let address = AddressParts::parse_address(url).ok()?;
    let without_fragment = url.split('#').next().unwrap_or(url);
    let parsed: RepositoryUrl = split_query(without_fragment).0.parse().ok()?;
    let default_port = AddressParts {
        port: None,
        ..address
    }
    .port_or_default();
    let port = address
        .port
        .filter(|port| *port != default_port)
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    Some((parsed.git_server_host_name, port, parsed.repository_path))
}

fn repository_path_without_edge_slashes_or_git_suffix(path: &str) -> &str {
    let path = path.trim_matches('/');
    strip_git_suffix(path).unwrap_or(path)
}

pub fn strip_git_suffix(path: &str) -> Option<&str> {
    path.rsplit_once('.')
        .filter(|(name, suffix)| {
            suffix.eq_ignore_ascii_case("git") && !name.is_empty() && !name.ends_with('/')
        })
        .map(|(name, _)| name)
}

pub fn repository_url_is_allowed(scope: &CredentialScope, url: &str) -> bool {
    let Some(key) = repository_url_key(url) else {
        return false;
    };
    scope.repositories.contains(&key)
        || key
            .split_once('/')
            .is_some_and(|(host, _)| scope.hosts.iter().any(|allowed| allowed == host))
}

pub fn repository_path(url: &str) -> Option<&str> {
    let clone_url = RepositoryLocation::of(url).clone_url;
    match clone_url.contains("://") || clone_url.contains('@') {
        true => AddressParts::parse_address(url)
            .and_then(|_| AddressParts::parse_address(clone_url))
            .ok()
            .map(|address| address.path),
        false => clone_url.split_once(':').map(|(_, path)| path),
    }
}

pub fn parse_owner_repo(repository_url: &str) -> Option<(String, String)> {
    let path = repository_path(repository_url)?
        .trim_end_matches('/')
        .trim_end_matches(".git");
    if !path.split('/').all(is_plain_name_segment) {
        return None;
    }
    let (owner, repo) = path.split_once('/')?;
    Some((owner.to_string(), repo.to_string()))
}

pub fn repo_identity(url: &str) -> Option<String> {
    parse_owner_repo(url).map(|(owner, repo)| format!("{owner}/{repo}").to_ascii_lowercase())
}

pub fn event_repo_matches_task(event_repo_urls: &[String], task_repository: &str) -> bool {
    repo_identity(task_repository).is_some_and(|target| {
        event_repo_urls
            .iter()
            .filter_map(|url| repo_identity(url))
            .any(|identity| identity == target)
    })
}

pub fn check_flake_dir(dir: &str) -> Result<(), InputError> {
    if dir.split('/').all(is_plain_name_segment) {
        Ok(())
    } else {
        Err(InputError::InvalidFlakeDir(dir.to_owned()))
    }
}

pub fn is_plain_name_segment(segment: &str) -> bool {
    !matches!(segment, "" | "." | "..")
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

impl fmt::Display for RepositoryUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.url)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NixFlakeUrl {
    url: String,
    rev: String,
}

impl NixFlakeUrl {
    pub fn new(repository_url: &str, commit_hash: &str) -> Result<Self, InputError> {
        repository_url
            .parse::<RepositoryUrl>()?
            .with_rev(commit_hash)
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn rev(&self) -> &str {
        &self.rev
    }
}

impl fmt::Display for NixFlakeUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let separator = if self.url.contains('?') { '&' } else { '?' };
        write!(f, "{}{separator}rev={}", self.url, self.rev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REV: &str = "11c2f8505c234697ccabbc96e5b8a76daf0f31d3";
    const ADDRESSES_WITH_TWO_HOSTS: [&str; 16] = [
        "git@allowed.example:o@evil.example:o/r",
        "git@allowed.example:o@[evil.example]:o/r",
        "git@evil.example@allowed.example:o/r",
        "[evil.example]x@allowed.example:o/r",
        "ssh://git@evil.example@allowed.example/o/r",
        "ssh://git:22@evil.example@allowed.example/o/r",
        "ssh://evil.example%2F@allowed.example/o/r",
        "ssh://[evil.example]x@allowed.example/o/r",
        "ssh://git@allowed.example#@evil.example/o/r",
        "ssh://git@allowed.example?@evil.example/o/r",
        "ssh://git@[::1]allowed.example/o/r",
        "ssh://git@[allowed.example:23]/o/r",
        "git://evil.example%2F@allowed.example/o/r",
        "https://u@evil.example@allowed.example/o/r",
        "https://evil.example%2F.allowed.example/o/r",
        "https://evil.example\\@allowed.example/o/r",
    ];

    #[test]
    fn repository_url_key_is_equal_for_each_spelling_of_one_repository() {
        for url in [
            "https://GitHub.com/Acme/app",
            "git+https://github.com:443/acme/app.git?ref=main&rev=0",
            "git@github.com:acme/app.git",
            "ssh://git@github.com:22/acme/app/",
            "git+ssh://git@github.com/acme/app?submodules=1",
        ] {
            assert_eq!(
                repository_url_key(url).as_deref(),
                Some("github.com/acme/app"),
                "{url}"
            );
        }
        assert_eq!(
            repository_url_key("ssh://git@git.example:2222/r").as_deref(),
            Some("git.example:2222/r")
        );
        assert_eq!(repository_url_key("github:acme/app"), None);
    }

    #[test]
    fn repository_url_host_port_path_keeps_upper_case_and_brackets() {
        for (url, expected) in [
            ("git@github.com:Acme/App.git", "github.com/Acme/App"),
            ("https://git.example:443/Acme/App", "git.example/Acme/App"),
            ("ssh://git@[2001:db8::1]:23/srv/R", "[2001:db8::1]:23/srv/R"),
        ] {
            assert_eq!(
                repository_url_host_port_path(url).as_deref(),
                Some(expected),
                "{url}"
            );
        }
    }

    #[test]
    fn repository_url_host_port_path_is_the_path_that_git_sends() {
        for (url, expected) in [
            ("ssh://git@a.example/My%20Project/r", Some("My Project/r")),
            ("ssh://git@a.example/o/r%2B1%2egit", Some("o/r+1")),
            ("ssh://git@a.example/o/100%25", Some("o/100%")),
            ("ssh://git@a.example/o/r/.git", Some("o/r/.git")),
            ("ssh://git@a.example/o/r/.git/", Some("o/r/.git")),
            ("git@a.example:.git", Some(".git")),
            ("git@a.example:o/R.GIT", Some("o/R")),
            ("git@a.example:o/r.GIT.git", Some("o/r.GIT")),
            ("git@a.example:o/rgit", Some("o/rgit")),
            ("ssh://git@a.example//srv/r", Some("srv/r")),
            ("ssh://git@a.example/%7Eu/r", Some("~u/r")),
            ("ssh://git@a.example//%7Eu/r", Some("/~u/r")),
            ("git@a.example:~u/r", Some("~u/r")),
            ("git@a.example:/~u/r", Some("~u/r")),
            ("git@a.example://~u/r", None),
            ("git@a.example:o%20x/r%2Fs", Some("o%20x/r%2Fs")),
            ("ssh://git@a.example/o%2Fr", None),
            ("ssh://git@a.example/%2f~u/r", None),
            ("ssh://git@a.example/o/../r", None),
            ("ssh://git@a.example/o/%2E./r", None),
            ("git@a.example:../r", None),
            ("ssh://git@a.example/o/r%FF", None),
        ] {
            assert_eq!(
                repository_url_host_port_path(url),
                expected.map(|path| format!("a.example/{path}")),
                "{url}"
            );
        }
    }

    #[test]
    fn repository_url_is_allowed_for_a_listed_repository_or_host_only() {
        let scope = CredentialScope {
            hosts: vec!["git.example:2222".into()],
            repositories: vec!["github.com/acme/app".into()],
        };
        for url in [
            "git@github.com:acme/app.git",
            "https://github.com/acme/app",
            "ssh://git@git.example:2222/any/repo",
        ] {
            assert!(repository_url_is_allowed(&scope, url), "{url}");
        }
        for url in [
            "https://github.com/acme/app2",
            "https://github.com/acme/app/../secret",
            "https://github.com/other/app",
            "https://github.com.evil.example/acme/app",
            "ssh://git@git.example/any/repo",
            "not a url",
        ] {
            assert!(!repository_url_is_allowed(&scope, url), "{url}");
        }
    }

    #[test]
    fn an_address_that_names_two_hosts_is_allowed_for_neither_of_them() {
        let scope = CredentialScope {
            hosts: vec!["allowed.example".into()],
            repositories: Vec::new(),
        };
        let accepted: Vec<&str> = ADDRESSES_WITH_TWO_HOSTS
            .into_iter()
            .filter(|url| {
                repository_url_is_allowed(&scope, url)
                    || url.parse::<RepositoryUrl>().is_ok()
                    || crate::git_host::repository_host(url).is_some()
                    || parse_owner_repo(url).is_some()
                    || crate::input::check_repository_url_is_ssh(url)
            })
            .collect();
        assert_eq!(accepted, Vec::<&str>::new());
    }

    #[test]
    fn repo_url_remote_transport_gets_git_prefix() {
        let cases = [
            (
                "https://github.com/foo/bar.git",
                "git+https://github.com/foo/bar.git",
            ),
            (
                "http://example.com/repo.git",
                "git+http://example.com/repo.git",
            ),
            (
                "ssh://git@github.com/foo/bar.git",
                "git+ssh://git@github.com/foo/bar.git",
            ),
            (
                "git://server.example.com/repo.git",
                "git+git://server.example.com/repo.git",
            ),
            ("git@github.com:foo/bar.git", "git@github.com:foo/bar.git"),
        ];
        for (input, expected) in cases {
            let url: RepositoryUrl = input.parse().unwrap();
            assert_eq!(url.to_string(), expected, "{input}");
        }
    }

    #[test]
    fn repo_url_local_or_unparsable_is_rejected() {
        for input in ["", "file:///local/repo", "notaurl"] {
            assert!(input.parse::<RepositoryUrl>().is_err(), "{input}");
        }
        assert_eq!(
            "file:/local/repo".parse::<RepositoryUrl>().unwrap_err(),
            InputError::LocalFileUrlNotAllowed,
        );
    }

    #[test]
    fn refused_repository_url_with_disallowed_scheme_or_character_is_reported_as_invalid() {
        for input in [
            "path:/etc",
            "git+file:/x",
            "github:o/r",
            "ftp://h/o/r",
            "/srv/repo",
            "host:o/r",
            "https://h/o/r\r\nx",
            "ssh://h/o r",
            "git@h:o/r\tx",
            "https://h/o/r\0",
            "https://evil.example#@gitea.example.com/o/r",
            "https://evil.example\\@gitea.example.com/o/r",
            "git@h:o/r#x",
            "ssh://-oProxyCommand=x/r",
            "ssh://-u@h/r",
            "git@-o:r",
            "-u@h:r",
        ] {
            assert_eq!(
                input.parse::<RepositoryUrl>().unwrap_err(),
                InputError::InvalidRepositoryUrl,
                "{input:?}"
            );
        }
    }

    #[test]
    fn git_prefix_urls_and_scp_style_ipv6_urls_are_accepted() {
        for input in [
            "git+https://h/o/r",
            "git+http://h/o/r",
            "git+ssh://git@h/o/r",
            "git+git://h/o/r",
            "git@[::1]:o/r",
        ] {
            assert!(input.parse::<RepositoryUrl>().is_ok(), "{input}");
        }
    }

    #[test]
    fn parsed_repo_url_reports_transport_url_host_port_and_path() {
        let cases = [
            ("https://h/o/r?dir=sub", "https://h/o/r", "h", None, "o/r"),
            (
                "git+ssh://git@[::1]:2222/srv/repo",
                "ssh://git@[::1]:2222/srv/repo",
                "::1",
                Some(2222),
                "srv/repo",
            ),
            (
                "git://h:9419/foo/bar.git",
                "git://h:9419/foo/bar.git",
                "h",
                Some(9419),
                "foo/bar.git",
            ),
            (
                "git@github.com:o/r.git?dir=a/b",
                "git@github.com:o/r.git",
                "github.com",
                None,
                "o/r.git",
            ),
            ("git@[::1]:o/r", "git@[::1]:o/r", "::1", None, "o/r"),
        ];
        for (input, transport_url, host, port, path) in cases {
            let url: RepositoryUrl = input.parse().unwrap();
            assert_eq!(
                (
                    url.git_connection_url(),
                    url.git_server_host_name(),
                    url.git_server_port(),
                    url.repository_path(),
                ),
                (transport_url, host, port, path),
                "{input}"
            );
        }
    }

    #[test]
    fn repo_url_scheme_with_scp_path_names_the_bad_port() {
        assert_eq!(
            "ssh://git@git.example.de:user/repo.git"
                .parse::<RepositoryUrl>()
                .unwrap_err(),
            InputError::RepositoryUrlPortInvalid {
                scheme: "ssh".into(),
                port: "user".into(),
            },
        );
        assert_eq!(
            "https://host:8o8o/repo"
                .parse::<RepositoryUrl>()
                .unwrap_err(),
            InputError::RepositoryUrlPortInvalid {
                scheme: "https".into(),
                port: "8o8o".into(),
            },
        );
    }

    #[test]
    fn repo_url_scheme_with_port_or_ipv6_host_is_accepted() {
        for input in [
            "ssh://git@git.example.de:2222/user/repo.git",
            "git+ssh://git@[::1]:22/srv/repo",
            "ssh://[::1]/srv/repo",
            "https://git.example.de:8443/user/repo",
            "git@git.example.de:user/repo.git",
        ] {
            assert!(input.parse::<RepositoryUrl>().is_ok(), "{input}");
        }
    }

    #[test]
    fn repo_url_scheme_without_host_is_rejected() {
        for input in ["https:///repo", "ssh://git@/repo", "ssh://[::1/repo"] {
            assert_eq!(
                input.parse::<RepositoryUrl>().unwrap_err(),
                InputError::InvalidRepositoryUrl,
                "{input}"
            );
        }
    }

    #[test]
    fn nix_url_normalizes_repository_and_appends_rev() {
        let cases = [
            (
                "git@github.com:Wavelens/Gradient.git",
                "git@github.com:Wavelens/Gradient.git",
            ),
            (
                "https://github.com/Wavelens/Gradient.git",
                "git+https://github.com/Wavelens/Gradient.git",
            ),
        ];
        for (input, expected) in cases {
            let u = NixFlakeUrl::new(input, REV).unwrap();
            assert_eq!(u.url(), expected, "{input}");
            assert_eq!(u.to_string(), format!("{expected}?rev={REV}"), "{input}");
        }
    }

    #[test]
    fn nix_url_invalid_input_is_rejected() {
        assert!(NixFlakeUrl::new("https://github.com/foo/bar.git", "abc123").is_err());
        assert!(NixFlakeUrl::new("file:///local/repo", REV).is_err());
    }

    #[test]
    fn a_dir_query_names_the_flake_directory() {
        let l = RepositoryLocation::check("https://github.com/acme/infra?dir=nix/hosts").unwrap();
        assert!(!l.fetch_submodules);
        assert_eq!(
            (l.clone_url, l.flake_dir),
            ("https://github.com/acme/infra", Some("nix/hosts"))
        );
        let plain = RepositoryLocation::check("git@github.com:acme/infra.git").unwrap();
        assert_eq!(
            (plain.clone_url, plain.flake_dir),
            ("git@github.com:acme/infra.git", None)
        );
    }

    #[test]
    fn a_flake_directory_outside_the_checkout_is_refused() {
        for dir in [
            "",
            "/etc",
            "../up",
            "a/../../b",
            "a/./b",
            "a/",
            "%2e%2e",
            "a b",
        ] {
            assert!(check_flake_dir(dir).is_err(), "{dir:?}");
        }
        assert!(check_flake_dir("nix/hosts-1.x_y").is_ok());
    }

    #[test]
    fn only_the_dir_and_submodules_queries_are_accepted() {
        assert_eq!(
            RepositoryLocation::check("https://h/o/r?ref=main").unwrap_err(),
            InputError::UnsupportedRepositoryQuery("ref".into())
        );
        assert_eq!(
            RepositoryLocation::check("https://h/o/r?submodules=true").unwrap_err(),
            InputError::InvalidSubmodulesValue("true".into())
        );
        assert!("https://h/o/r?dir=../x".parse::<RepositoryUrl>().is_err());
        assert!("https://h/o/r?dir=sub".parse::<RepositoryUrl>().is_ok());
        assert!(
            "https://h/o/r?dir=sub&submodules=0"
                .parse::<RepositoryUrl>()
                .is_ok()
        );
    }

    #[test]
    fn submodules_are_fetched_only_when_the_url_asks_for_them() {
        let fetched = |url| RepositoryLocation::check(url).unwrap().fetch_submodules;
        assert!(!fetched("https://h/o/r"));
        assert!(!fetched("https://h/o/r?submodules=0"));
        assert!(fetched("https://h/o/r?dir=nix&submodules=1"));
        assert_eq!(
            RepositoryLocation::of("https://h/o/r?submodules=1").clone_url,
            "https://h/o/r"
        );
    }

    #[test]
    fn relative_submodule_urls_resolve_against_the_repository_url() {
        let resolve = |repository: &str, submodule: &str| {
            repository
                .parse::<RepositoryUrl>()
                .unwrap()
                .resolve_submodule_url(submodule)
                .map(|url| url.git_connection_url().to_owned())
        };
        assert_eq!(
            resolve("https://h/o/r.git", "../lib.git").unwrap(),
            "https://h/o/lib.git"
        );
        assert_eq!(
            resolve("https://u:t@h:8443/o/r/", "./sub").unwrap(),
            "https://u:t@h:8443/o/r/sub"
        );
        assert_eq!(
            resolve("git@h:o/r.git", "../../x/lib.git").unwrap(),
            "git@h:x/lib.git"
        );
        assert_eq!(
            resolve("https://h/o/r", "git@other:o/lib.git").unwrap(),
            "git@other:o/lib.git"
        );
        assert_eq!(
            resolve("https://h/o/r", "../../../x").unwrap_err(),
            InputError::SubmoduleUrlLeavesServerRoot("../../../x".into())
        );
        assert_eq!(
            resolve("https://h/o/r", "./a/../../../../x").unwrap_err(),
            InputError::SubmoduleUrlLeavesServerRoot("./a/../../../../x".into())
        );
        assert_eq!(
            resolve("https://h/o/r", "./a/./b/../c").unwrap(),
            "https://h/o/r/a/c"
        );
        assert_eq!(resolve("https://h", "./x").unwrap(), "https://h/x");
        assert_eq!(
            resolve("https://h/o/r", "file:///etc").unwrap_err(),
            InputError::LocalFileUrlNotAllowed
        );
        assert_eq!(
            resolve("https://h/o/r", "../x?ref=y").unwrap_err(),
            InputError::InvalidRepositoryUrl
        );
    }

    #[test]
    fn display_text_has_no_user_name_or_password_for_https_and_scp_like_urls() {
        let logged = [
            "https://alice:s3cret@git.example.com/o/r",
            "alice@git.example.com:o/r",
            "https://user:token@git.example.com/o/r",
            "git@git.example.com:o/r",
        ]
        .map(|input| {
            input
                .parse::<RepositoryUrl>()
                .unwrap()
                .git_connection_url_for_log_without_username_password_and_query()
        });

        assert_eq!(
            logged,
            [
                "https://git.example.com/o/r",
                "git.example.com:o/r",
                "https://git.example.com/o/r",
                "git.example.com:o/r",
            ],
            "Repository URL in fetch debug log shows username or password"
        );
    }

    #[test]
    fn with_rev_roundtrip() {
        let r: RepositoryUrl = "https://github.com/foo/bar.git".parse().unwrap();
        let u = r.with_rev(REV).unwrap();
        assert_eq!(
            u.to_string(),
            format!("git+https://github.com/foo/bar.git?rev={REV}")
        );
        let queried: RepositoryUrl = "https://h/o/r?submodules=1".parse().unwrap();
        let pinned = queried.with_rev(REV).unwrap().to_string();
        assert_eq!(pinned, format!("git+https://h/o/r?submodules=1&rev={REV}"));
        assert!(RepositoryLocation::of(&pinned).fetch_submodules);
    }

    #[test]
    fn parse_owner_repo_reads_the_owner_and_repo_from_each_transport() {
        for url in [
            "https://github.com/acme/widgets.git",
            "https://github.com/acme/widgets",
            "http://github.com/acme/widgets.git",
            "git://github.com/acme/widgets.git",
            "git@github.com:acme/widgets.git",
            "git+https://github.com/acme/widgets.git",
            "git+ssh://git@github.com/acme/widgets.git",
        ] {
            assert_eq!(
                parse_owner_repo(url),
                Some(("acme".into(), "widgets".into())),
                "{url}"
            );
        }
        assert_eq!(
            parse_owner_repo("ssh://forgejo@gitea.home.lan:2222/internal/infra-home"),
            Some(("internal".into(), "infra-home".into()))
        );
        assert_eq!(
            parse_owner_repo("git@gitea.example.com:group/sub/repo.git"),
            Some(("group".into(), "sub/repo".into()))
        );
    }

    #[test]
    fn a_flake_directory_does_not_change_the_repository_identity() {
        for url in [
            "https://github.com/acme/infra?dir=nix",
            "git@github.com:acme/infra.git?dir=nix",
        ] {
            assert_eq!(
                parse_owner_repo(url),
                Some(("acme".into(), "infra".into())),
                "{url}"
            );
        }
    }

    #[test]
    fn parse_owner_repo_rejects_urls_without_a_repo_path() {
        for url in [
            "https://github.com",
            "https://github.com/acme",
            "ftp-no-colon-owner-repo",
        ] {
            assert_eq!(parse_owner_repo(url), None, "{url}");
        }
    }

    #[test]
    fn parse_owner_repo_rejects_dot_segments_and_odd_characters() {
        for url in [
            "https://github.com/a/b/../../../orgs/x/y",
            "https://github.com/a/./b",
            "https://github.com/a//b",
            "https://github.com/a/b%2F..",
        ] {
            assert_eq!(parse_owner_repo(url), None, "{url}");
        }
    }
}
