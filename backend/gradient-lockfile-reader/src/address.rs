/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use percent_encoding::percent_decode_str;
use url::{Host, Url};

const ACCEPTED_SCHEMES: [&str; 15] = [
    "bzr", "ftp", "ftps", "git", "hg", "http", "https", "mirror", "registry", "rsync", "sftp",
    "sparse", "ssh", "svn", "tarball",
];
const KEPT_QUERY_PARAMS: [&str; 18] = [
    "a",
    "branch",
    "commit",
    "dir",
    "full_index",
    "h",
    "hb",
    "id",
    "lastModified",
    "lfs",
    "narHash",
    "ref",
    "rev",
    "revCount",
    "sha",
    "shallow",
    "submodules",
    "tag",
];
const CHECKSUM_KINDS: [&str; 5] = ["md5", "sha1", "sha256", "sha384", "sha512"];
const COMMIT_LENGTHS: std::ops::RangeInclusive<usize> = 4..=64;
const SHORTEST_COMMIT_AFTER_AT_SIGN: usize = 7;
pub fn source_address(repository: &str, commit: &str) -> Option<String> {
    if commit.is_empty() || !commit.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    let mut url = clean_public_address(repository)?;
    url.set_query(None);
    url.set_fragment(None);
    let address = url.as_str().trim_end_matches('/');
    let prefix = if address.starts_with("git") {
        ""
    } else {
        "git+"
    };
    Some(format!("{prefix}{address}@{commit}"))
}

pub fn source_address_with_commit(address: &str) -> Option<String> {
    let (repository, commit) = address.rsplit_once('#')?;
    source_address(repository, commit.strip_prefix("commit=").unwrap_or(commit))
}

pub fn strip_url_secrets(address: &str) -> Option<String> {
    let url = clean_public_address(address)?;
    let is_slash_added = url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        && !address.trim_end().ends_with('/');
    let mut stripped = String::from(url);
    if is_slash_added {
        stripped.pop();
    }
    Some(stripped)
}

pub fn clean_public_address(address: &str) -> Option<Url> {
    let address = address.trim();
    if address.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let mut url = match expand_short_git_address(address) {
        Some(expanded) => Url::parse(&expanded),
        None => Url::parse(address),
    }
    .ok()?;
    let has_accepted_scheme = url
        .scheme()
        .split('+')
        .all(|scheme| ACCEPTED_SCHEMES.contains(&scheme));
    let has_plain_host = match url.host()? {
        Host::Domain(host) => !host.is_empty() && is_plain_text(host) && !host.contains('/'),
        Host::Ipv4(_) | Host::Ipv6(_) => true,
    };
    if !has_accepted_scheme || !has_plain_host {
        return None;
    }

    if !(is_ssh_url(&url) && url.username() == "git") {
        url.set_username("").ok()?;
    }
    url.set_password(None).ok()?;
    let path = strip_path_parameters_unless_login_or_token(url.path())?;
    if path != url.path() {
        url.set_path(&path);
    }
    let query = url.query().and_then(keep_harmless_query_params);
    url.set_query(query.as_deref());
    let fragment = keep_hash_or_package_fragment(&url).map(str::to_owned);
    url.set_fragment(fragment.as_deref());
    Some(url)
}

fn expand_short_git_address(address: &str) -> Option<String> {
    if address.contains("://") {
        return None;
    }
    let authority = address.split('/').next().unwrap_or_default();
    let (login, rest) = match authority.rfind('@') {
        Some(end) => address.split_at(end + 1),
        None => ("", address),
    };
    let (host, path) = rest.split_once(':')?;
    let is_git_host = !login.is_empty() || host.contains('.');
    (is_git_host && !host.is_empty() && !path.is_empty())
        .then(|| format!("ssh://{login}{host}/{}", path.trim_start_matches('/')))
}

fn is_ssh_url(url: &Url) -> bool {
    url.scheme().rsplit('+').next() == Some("ssh")
}

fn strip_path_parameters_unless_login_or_token(path: &str) -> Option<String> {
    let parts: Option<Vec<&str>> = path
        .split('/')
        .map(|part| {
            let part = part.split(';').next().unwrap_or_default();
            let decoded = decode_percent(part);
            (!decoded.contains(['\\', ';', '?', '#', '='])
                && !decoded.contains("//")
                && !decoded.contains(char::is_control)
                && at_signs_only_scope_or_version(&decoded))
            .then_some(part)
        })
        .collect();
    Some(parts?.join("/"))
}

fn keep_harmless_query_params(query: &str) -> Option<String> {
    let separator = match query.contains(';') && !query.contains('&') {
        true => ";",
        false => "&",
    };
    let kept: Vec<&str> = query
        .split(separator)
        .filter(|pair| {
            pair.split_once('=').is_some_and(|(key, value)| {
                let value = percent_decode_str(value).decode_utf8_lossy();
                let is_gitweb_repository = key == "p" && value.ends_with(".git");
                (is_gitweb_repository || KEPT_QUERY_PARAMS.contains(&key))
                    && (is_plain_text(&value) || is_commit_or_checksum(&value))
            })
        })
        .collect();
    (!kept.is_empty()).then(|| kept.join(separator))
}

fn keep_hash_or_package_fragment(url: &Url) -> Option<&str> {
    let fragment = url.fragment()?;
    let repository = url.path().rsplit('/').next().unwrap_or_default();
    let repository = repository.strip_suffix(".git").unwrap_or(repository);
    let is_package = match fragment.rsplit_once('@') {
        Some((name, version)) => is_plain_text(name) && at_is_version_or_commit(version),
        None => fragment.strip_prefix("egg=").unwrap_or(fragment) == repository,
    };
    (is_package || is_commit_or_checksum(fragment)).then_some(fragment)
}

pub fn is_plain_text(text: &str) -> bool {
    !text.is_empty()
        && !text.contains("//")
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+~/-".contains(c))
}

pub fn is_commit_or_checksum(text: &str) -> bool {
    if COMMIT_LENGTHS.contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return true;
    }
    text.split_once(['-', ':', '='])
        .is_some_and(|(kind, hash)| {
            CHECKSUM_KINDS.contains(&kind) && is_plain_text(hash.trim_end_matches('='))
        })
}

fn at_is_version_or_commit(text: &str) -> bool {
    let number = text.strip_prefix(['v', '^', '~']).unwrap_or(text);
    let is_commit = text.len() >= SHORTEST_COMMIT_AFTER_AT_SIGN && is_commit_or_checksum(text);
    is_commit
        || is_plain_text(number) && number.starts_with(|c: char| c == '.' || c.is_ascii_digit())
}

pub fn at_signs_only_scope_or_version(text: &str) -> bool {
    text.match_indices('@').all(|(start, _)| {
        let before = &text[..start];
        let after = text[start + 1..].split('/').next().unwrap_or_default();
        let name = after.split('@').next().unwrap_or_default();
        let is_scope = (before.is_empty() || before.ends_with('/')) && is_plain_text(name);
        !before.contains(':') && (is_scope || at_is_version_or_commit(after))
    })
}

pub fn decode_percent(text: &str) -> String {
    let mut text = text.to_owned();
    loop {
        let decoded = percent_decode_str(&text).decode_utf8_lossy().into_owned();
        if decoded == text {
            return text;
        }
        text = decoded;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_url_secrets_keeps_addresses_of_nixpkgs_and_npm() {
        for address in [
            "https://gitlab.com/api/v4/projects/a%2Fb/repository/archive.tar.gz?sha=refs%2Ftags%2Fv1.0%2B1",
            "https://gitlab.example/api/v4/projects/a%2Fb%2Ec%2Fd/repository/archive.tar.gz?sha=3f9c1aa",
            "https://registry.yarnpkg.com/@babel%2fcode-frame/-/code-frame-7.0.0.tgz#a94a8fe5",
            "https://registry.npmjs.org/%40babel%2Fcode-frame/-/code-frame-7.0.0.tgz",
            "https://github.com/acme/gateway.git",
            "https://github.com/acme/gateway/archive/refs/tags/@acme/gateway@1.0.0.tar.gz",
            "https://github.com/acme/gateway/releases/download/%40acme%2Fgateway%401.0.0/gateway.zip",
            "https://github.com/acme/gateway/commit/3f9c1aa.patch?full_index=1",
            "https://api.github.com/repos/acme/gateway/tarball/3f9c1aa",
            "https://git.sr.ht/~acme/gateway/archive/1.0.tar.gz",
            "https://hg.sr.ht/~acme/gateway",
            "https://bitbucket.org/acme/gateway/get/refs/tags/v1.0%2B1.tar.gz",
            "https://codeberg.org/acme/gateway/archive/v1.0.tar.gz",
            "https://cgit.git.savannah.gnu.org/cgit/sed.git/snapshot/sed-4.9.tar.gz",
            "https://repo.or.cz/gateway.git/snapshot/3f9c1aa.tar.gz",
            "https://chromium.googlesource.com/gateway/+archive/3f9c1aa.tar.gz",
            "https://files.pythonhosted.org/packages/py3/g/gateway/gateway-1.0-py3-none-any.whl",
            "mirror://pypi/g/gateway/gateway-1.0.tar.gz",
            "https://static.crates.io/crates/ring/0.17.8/download",
            "https://crates.io/api/v1/crates/ring/0.17.8/download",
            "mirror://sourceforge/gateway/gateway-1.0.tar.gz",
            "mirror://sourceforge/project/gateway/1.0%20final/gateway.zip",
            "https://git.kernel.org/pub/scm/x.git/patch/?h=v6.1&id=3f9c1aa",
            "https://git.example/x.git/plain/a.patch?h=main",
            "https://git.example/x.git/patch/?id=3f9c1aa",
            "https://git.example/?p=lib/x.git;a=patch;h=3f9c1aa",
            "https://git.example/gitweb/?p=x.git;a=blob_plain;hb=refs/heads/main",
            "git://git.example/x.git",
            "svn://svn.example/x/trunk",
        ] {
            assert_eq!(strip_url_secrets(address).as_deref(), Some(address));
        }
    }

    #[test]
    fn strip_url_secrets_finds_a_login_behind_an_encoded_slash() {
        for (address, expected) in [
            ("https://h.example/a%2Fuser%3Apw%40i.example", None),
            ("https://h.example/https:%2F%2Fuser:pw@i.example", None),
            ("https://h.example/https:%2F%2Ftok@i.example%2Fa", None),
            (
                "https://h.example/https%253A%252F%252Fuser%253Apw%2540i",
                None,
            ),
            ("https://h.example/a%2Ftok%40i.example%2Fb", None),
            ("https://h.example/a%2Fb%3Ftoken=tok", None),
            (
                "https://h.example/a%2Fb;token=tok",
                Some("https://h.example/a%2Fb"),
            ),
            (
                "https://h.example/a?sha=user:pw@i&id=//user:pw@i&h=a=tok",
                Some("https://h.example/a"),
            ),
            (
                "https://h.example/?p=password;a=patch",
                Some("https://h.example/?a=patch"),
            ),
            (
                "https://h.example/?p=x.git;pw=tok;a=patch",
                Some("https://h.example/?p=x.git;a=patch"),
            ),
            (
                "https://h.example/?p=user:pw@x.git;a=user:pw",
                Some("https://h.example"),
            ),
        ] {
            assert_eq!(strip_url_secrets(address).as_deref(), expected, "{address}");
        }
    }

    #[test]
    fn strip_url_secrets_removes_logins_and_tokens() {
        for (address, expected) in [
            (
                "https://github.com/openssl/openssl",
                Some("https://github.com/openssl/openssl"),
            ),
            ("https://www.openssl.org", Some("https://www.openssl.org")),
            ("https://user:pw@h.example/a", Some("https://h.example/a")),
            ("https://ghp_abc@h.example/a", Some("https://h.example/a")),
            ("https:user:pw@h.example/a", Some("https://h.example/a")),
            ("https://user:p@w@h.example\\a", Some("https://h.example/a")),
            (
                "git+https://oauth2:tok@gitlab.example/lib.git?ref=main",
                Some("git+https://gitlab.example/lib.git?ref=main"),
            ),
            (
                "https://h.example/a?x=1&access_token=tok&y=2",
                Some("https://h.example/a"),
            ),
            (
                "https://h.example/a?ref=main&x=1&dir=nix&submodules=1",
                Some("https://h.example/a?ref=main&dir=nix&submodules=1"),
            ),
            (
                "https://h.example/a?narHash=sha256-MPd%2BBQ%3D&lastModified=17",
                Some("https://h.example/a?narHash=sha256-MPd%2BBQ%3D&lastModified=17"),
            ),
            (
                "https://h.example/a?u=oauth2:tok@host:a/b",
                Some("https://h.example/a"),
            ),
            (
                "https://h.example/a?url=//user:pw@h/x",
                Some("https://h.example/a"),
            ),
            (
                "https://h.example/a?ref=//user:pw@h/x&rev=user%253Apw%2540h",
                Some("https://h.example/a"),
            ),
            (
                "https://h.example/a;access_token=tok/b",
                Some("https://h.example/a/b"),
            ),
            (
                "https://h.example/a?OSSAccessKeyId=tok&pat=tok",
                Some("https://h.example/a"),
            ),
            ("https://a.example,https://user:pw@h/a", None),
            ("https://a.example/x,https://user:pw@h/a", None),
            ("https://a.example/oauth2:tok@h:a/b", None),
            ("https://a.example/user%3Apw%40h/b", None),
            ("https://a.example/user%253Apw%2540h/b", None),
            ("https://a.example//user@h/b", None),
            ("https://a.example/a%3Ftoken=tok", None),
            ("https://a.example/token=tok/b", None),
            ("https://a.example/a https://user:pw@h.example", None),
            ("jdbc://h.example/a", None),
            ("ssh://user=pw/a", None),
            (
                "https://registry.example/@scope/x/-/x-1.0.tgz#a94a8fe5",
                Some("https://registry.example/@scope/x/-/x-1.0.tgz#a94a8fe5"),
            ),
            (
                "https://pypi.example/x-1.0.tar.gz#sha256=ab12",
                Some("https://pypi.example/x-1.0.tar.gz#sha256=ab12"),
            ),
            (
                "git+https://h.example/ring.git#ring@0.17.8",
                Some("git+https://h.example/ring.git#ring@0.17.8"),
            ),
            (
                "git+https://h.example/ring.git#egg=ring",
                Some("git+https://h.example/ring.git#egg=ring"),
            ),
            (
                "https://h.example/a#user:pw@1.0",
                Some("https://h.example/a"),
            ),
            (
                "https://h.example/x@1.0.0/ring.git@3f9c1aa",
                Some("https://h.example/x@1.0.0/ring.git@3f9c1aa"),
            ),
            (
                "mirror://gnu/hello/hello-2.12.tar.gz",
                Some("mirror://gnu/hello/hello-2.12.tar.gz"),
            ),
            ("https://user:pw@[::1]:8443/a", Some("https://[::1]:8443/a")),
            (
                "https://h.example/a?X-Amz-Signature=s&X-Amz-Credential=c&apiKey=k&sig=s&auth=a",
                Some("https://h.example/a"),
            ),
            (
                "https://h.example/a?private%5Ftoken=tok&f=1;pw=tok",
                Some("https://h.example/a"),
            ),
            (
                "https://h.example/a?x=ghp_abc&next=https%3A%2F%2Fu%3Ap%40i.example",
                Some("https://h.example/a"),
            ),
            (
                "https://h.example/a#access_token=tok",
                Some("https://h.example/a"),
            ),
            (
                "https://h.example/a#/start?access_token=tok",
                Some("https://h.example/a"),
            ),
            (
                "git+https://h.example/a?rev=1f2e#1f2e3d",
                Some("git+https://h.example/a?rev=1f2e#1f2e3d"),
            ),
            (
                "git@github.com:acme/gateway.git",
                Some("ssh://git@github.com/acme/gateway.git"),
            ),
            (
                "oauth2:tok@gitlab.example:acme/gateway.git",
                Some("ssh://gitlab.example/acme/gateway.git"),
            ),
            (
                "gitlab.example:acme/gateway.git",
                Some("ssh://gitlab.example/acme/gateway.git"),
            ),
            (
                "ssh://git:pw@h.example:2222/a.git",
                Some("ssh://git@h.example:2222/a.git"),
            ),
            (
                "git+ssh://deploy@h.example/a.git",
                Some("git+ssh://h.example/a.git"),
            ),
            ("https://web.example/https://user:pw@h.example/a", None),
            ("file:///home/user/a", None),
            ("/home/user/a", None),
            ("./a", None),
            ("path:/home/user/a", None),
            ("C:\\a", None),
            ("registry", None),
            ("mailto:user@h.example", None),
            ("https://", None),
            ("", None),
        ] {
            assert_eq!(strip_url_secrets(address).as_deref(), expected, "{address}");
        }
    }

    #[test]
    fn source_address_names_repository_and_commit() {
        for (repository, commit, expected) in [
            (
                "https://github.com/acme/gateway",
                "3f9c1aa",
                Some("git+https://github.com/acme/gateway@3f9c1aa"),
            ),
            (
                "https://user:token@git.acme.example/gateway.git",
                "3f9c1aa",
                Some("git+https://git.acme.example/gateway.git@3f9c1aa"),
            ),
            (
                "git@github.com:acme/gateway.git",
                "3f9c1aa",
                Some("git+ssh://git@github.com/acme/gateway.git@3f9c1aa"),
            ),
            (
                "git+https://github.com/acme/gateway?dir=nix#a",
                "3f9c1aa",
                Some("git+https://github.com/acme/gateway@3f9c1aa"),
            ),
            ("/home/acme/gateway", "3f9c1aa", None),
            ("file:///home/acme/gateway", "3f9c1aa", None),
            ("https://github.com/acme/gateway", "", None),
            ("https://github.com/acme/gateway", "3f9c?token=a", None),
        ] {
            assert_eq!(
                source_address(repository, commit).as_deref(),
                expected,
                "{repository}"
            );
        }
    }
}
