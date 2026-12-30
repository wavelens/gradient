/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub(crate) use gradient_lockfile_reader::address::{
    at_signs_only_scope_or_version, clean_public_address, decode_percent, is_commit_or_checksum,
    is_plain_text, strip_url_secrets,
};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::Value;

const DOWNLOAD_SCHEMES: [&str; 3] = ["ftp", "http", "https"];
const NIXPKGS_MIRRORS: [(&str, &str); 13] = [
    ("cpan", "https://cpan.metacpan.org/"),
    ("debian", "https://httpredir.debian.org/debian/"),
    ("gnome", "https://download.gnome.org/"),
    ("gnu", "https://ftpmirror.gnu.org/"),
    ("gnupg", "https://gnupg.org/ftp/gcrypt/"),
    ("kernel", "https://cdn.kernel.org/pub/"),
    ("openbsd", "https://ftp.openbsd.org/pub/OpenBSD/"),
    ("postgresql", "https://ftp.postgresql.org/pub/"),
    ("pypi", "https://files.pythonhosted.org/packages/source/"),
    ("samba", "https://www.samba.org/ftp/"),
    ("savannah", "https://download.savannah.gnu.org/releases/"),
    ("sourceforge", "https://downloads.sourceforge.net/"),
    ("xorg", "https://xorg.freedesktop.org/releases/"),
];
const ADDRESS_QUALIFIERS: [&str; 3] = ["download_url", "repository_url", "vcs_url"];
const PLAIN_TEXT_QUALIFIERS: [&str; 10] = [
    "arch",
    "classifier",
    "distro",
    "epoch",
    "ext",
    "os",
    "platform",
    "tag",
    "type",
    "variant",
];
const ADDRESS_SURROUNDING_CHARS: &[char] = &[
    '"', '\'', '`', '<', '>', '(', ')', '[', ']', '{', '}', ',', ';',
];
pub(crate) const PURL_ENCODED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b':');

pub(crate) fn download_address_without_secrets(address: &str) -> Option<String> {
    let address = strip_url_secrets(address)?;
    let (scheme, _) = address.split_once(':')?;
    DOWNLOAD_SCHEMES.contains(&scheme).then_some(address)
}

pub fn resolve_mirror_address(address: &str) -> Option<String> {
    let Some(address) = address.strip_prefix("mirror://") else {
        return Some(address.to_owned());
    };
    let (name, path) = address.split_once('/')?;
    let (_, server) = NIXPKGS_MIRRORS.iter().find(|(mirror, _)| *mirror == name)?;
    Some(format!("{server}{}", path.trim_start_matches('/')))
}

pub(crate) fn is_email_address(text: &str) -> bool {
    text.split_once('@').is_some_and(|(user, host)| {
        let is_user_part = |part: &str| {
            let mut chars = part.chars();
            !part.is_empty() && chars.all(|c| c.is_alphanumeric() || "_+'-".contains(c))
        };
        let is_label = |label: &str| {
            let mut chars = label.chars();
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && chars.all(|c| c.is_alphanumeric() || c == '-')
        };
        user.split('.').all(is_user_part) && host.contains('.') && host.split('.').all(is_label)
    })
}

fn is_not_address_with_login(word: &str) -> bool {
    let decoded = decode_percent(word);
    if decoded.contains("//") || decoded.contains('?') && decoded.contains('=') {
        return false;
    }
    let text = decoded.strip_prefix("mailto:").unwrap_or(&decoded);
    is_email_address(text)
        || !text.contains([':', '/'])
        || text
            .split(['(', ')'])
            .all(|part| at_signs_only_scope_or_version(part.strip_prefix("npm:").unwrap_or(part)))
}

pub fn strip_secrets_from_address(text: &str) -> String {
    let words = || text.split_whitespace();
    if words().all(is_not_address_with_login) {
        return text.to_owned();
    }
    words()
        .filter_map(remove_login_from_word)
        .collect::<Vec<_>>()
        .join(" ")
}

fn remove_login_from_word(word: &str) -> Option<String> {
    if is_not_address_with_login(word) {
        return Some(word.to_owned());
    }
    let address = word.trim_matches(ADDRESS_SURROUNDING_CHARS);
    let start = word.len() - word.trim_start_matches(ADDRESS_SURROUNDING_CHARS).len();
    let (before, after) = (&word[..start], &word[start + address.len()..]);
    let cleaned = if is_not_address_with_login(address) {
        address.to_owned()
    } else if address.starts_with("pkg:") {
        strip_qualifier_url_user(address)?
    } else if address.starts_with("cpe:") {
        cpe_without_address_or_login(address)?
    } else {
        strip_url_secrets(address)?
    };
    Some(format!("{before}{cleaned}{after}"))
}

pub(crate) fn strip_login_from_path(path: &str) -> String {
    let decoded = decode_percent(path);
    let has_login_syntax = decoded.contains("//")
        || decoded.contains('?') && decoded.contains('=')
        || decoded.contains('@') && decoded.contains(':');
    match has_login_syntax {
        true => strip_secrets_from_address(path),
        false => path.to_owned(),
    }
}

pub(crate) fn remove_secrets_from_addresses(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(strip_secrets_from_address(text)),
        Value::Array(values) => values.iter().map(remove_secrets_from_addresses).collect(),
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| (name.clone(), remove_secrets_from_addresses(value)))
            .collect(),
        other => other.clone(),
    }
}

pub(crate) fn cpe_without_address_or_login(cpe: &str) -> Option<String> {
    let text = decode_percent(&cpe.replace('\\', ""));
    let has_login = text
        .match_indices('@')
        .any(|(start, _)| !text[..start].ends_with(':'));
    let is_public = text.starts_with("cpe:")
        && !text.contains("//")
        && !text.contains(['=', ';'])
        && !text.contains(char::is_whitespace)
        && !has_login;
    is_public.then(|| cpe.to_owned())
}

pub(crate) fn strip_qualifier_url_user(purl: &str) -> Option<String> {
    let address = purl.split('#').next()?;
    let (package, qualifiers) = address.split_once('?').unwrap_or((address, ""));
    let path = package.strip_prefix("pkg:")?;
    let (name, version) = match path.rsplit_once('@') {
        Some((name, version)) if !name.is_empty() && !version.contains('/') => (name, version),
        _ => (path, ""),
    };
    let has_plain_name = decode_percent(name).split('/').all(|part| {
        let part = part.strip_prefix('@').unwrap_or(part);
        is_plain_text(&part.replace(' ', "-"))
    });
    let has_plain_version =
        version.is_empty() || decode_percent(version).split(':').all(is_plain_text);
    if !has_plain_name || !has_plain_version {
        return None;
    }
    let qualifiers: Vec<String> = qualifiers.split('&').filter_map(clean_qualifier).collect();
    let separator = if qualifiers.is_empty() { "" } else { "?" };
    Some(format!("{package}{separator}{}", qualifiers.join("&")))
}

fn clean_qualifier(qualifier: &str) -> Option<String> {
    let (name, value) = qualifier.split_once('=')?;
    let value = percent_decode_str(value).decode_utf8_lossy();
    if name == "checksum" && value.split(',').all(is_commit_or_checksum)
        || PLAIN_TEXT_QUALIFIERS.contains(&name) && is_plain_text(&value)
    {
        return Some(qualifier.to_owned());
    }
    if !ADDRESS_QUALIFIERS.contains(&name) {
        return None;
    }
    let address = match is_plain_text(&value) {
        true => value.into_owned(),
        false => strip_url_secrets(&value)?,
    };
    Some(format!(
        "{name}={}",
        utf8_percent_encode(&address, PURL_ENCODED)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_email_address_has_a_name_and_a_domain_with_full_labels() {
        for text in [
            "info@acme.example",
            "a.b+c@mail.acme-x.example",
            "ü@müller.example",
        ] {
            assert!(is_email_address(text), "{text}");
        }
        for text in [
            "-@.",
            "a@.example",
            "a@acme.",
            "a@acme..example",
            "a@-acme.example",
            "a..b@acme.example",
            ".a@acme.example",
            "a@acme",
            "@acme.example",
        ] {
            assert!(!is_email_address(text), "{text}");
        }
    }

    #[test]
    fn strip_secrets_from_address_keeps_text_without_a_login() {
        for text in [
            "1.0.0(@types/node@20.1.0)(typescript@5.0.2)",
            "npm:@scope/x@1.0.0",
            "@scope/x",
            "2.0.16+zstd.1.5.7",
            "Anna Author <anna@acme.example>,",
            "MIT  OR\nApache-2.0",
            "line 3: src/a.lock is broken",
            "SEE LICENSE IN https://npm.example/license",
            "lib/systemd/system/getty@.service",
            "getty@tty1.service",
            "checked by anna@work",
            "pkg:npm/%40scope/x@1.0",
            "100% free",
            "",
        ] {
            assert_eq!(strip_secrets_from_address(text), text);
        }
    }

    #[test]
    fn strip_secrets_from_address_removes_logins_in_text() {
        for (text, expected) in [
            (
                "oauth2:tok@gitlab.example:acme/x.git",
                "ssh://gitlab.example/acme/x.git",
            ),
            (
                "clone of (oauth2:tok@gitlab.example:acme/x.git) failed",
                "clone of (ssh://gitlab.example/acme/x.git) failed",
            ),
            (
                "line 3: 'https://user:pw@h.example/a', is no address",
                "line 3: 'https://h.example/a', is no address",
            ),
            ("see //user:pw@h.example/a now", "see now"),
            ("see user:pw@h.example now", "see now"),
            ("see user%3Apw%40h.example now", "see now"),
            ("see h.example/a?access_token=tok now", "see now"),
            ("https://a.example,https://user:pw@h/a", ""),
            ("pkg:generic/a@1?vcs_url=u:pw@h#pw", "pkg:generic/a@1"),
        ] {
            assert_eq!(strip_secrets_from_address(text), expected, "{text}");
        }
    }

    #[test]
    fn strip_login_from_path_changes_only_addresses() {
        for path in [
            "lib/systemd/system/getty@tty1.service",
            "getty@tty1.service",
            "share/@types/node/index.d.ts",
            "share/mod/x@v1.2/user@host/a b.txt",
            "share/icons/a@2x.png",
            "bin/a:b",
            "bin/why?",
            "",
        ] {
            assert_eq!(strip_login_from_path(path), path);
        }
        for (path, expected) in [
            ("https://user:pw@h.example/a", "https://h.example/a"),
            (
                "oauth2:tok@h.example:acme/x.git",
                "ssh://h.example/acme/x.git",
            ),
            ("tok@h.example:acme/x.git", "ssh://h.example/acme/x.git"),
            ("a/user%3Apw%40h.example/b", ""),
            ("//tok@h.example/a", ""),
            ("h.example/a?access_token=tok", ""),
        ] {
            assert_eq!(strip_login_from_path(path), expected, "{path}");
        }
    }

    #[test]
    fn strip_qualifier_url_user_cleans_addresses_in_a_purl() {
        for (purl, expected) in [
            (
                "pkg:github/openssl/openssl@3.5.9",
                Some("pkg:github/openssl/openssl@3.5.9"),
            ),
            (
                "pkg:generic/a@1?checksum=sha256:ab&download_url=https%3A%2F%2Fuser%3Apw%40h.example%2Fa#src",
                Some("pkg:generic/a@1?checksum=sha256:ab&download_url=https:%2F%2Fh.example%2Fa"),
            ),
            (
                "pkg:generic/a@1?vcs_url=oauth2:tok@h.example:a/b&arch=arm64#oauth2:tok@h:a/b",
                Some("pkg:generic/a@1?vcs_url=ssh:%2F%2Fh.example%2Fa%2Fb&arch=arm64"),
            ),
            (
                "pkg:generic/a@1?vcs_url=git%2Bhttps://h.example/a.git%403f9c1aa&arch=user:pw@h",
                Some("pkg:generic/a@1?vcs_url=git%2Bhttps:%2F%2Fh.example%2Fa.git%403f9c1aa"),
            ),
            (
                "pkg:oci/debian@sha256:ab12?repository_url=docker.io/library/debian",
                Some("pkg:oci/debian@sha256:ab12?repository_url=docker.io%2Flibrary%2Fdebian"),
            ),
            ("pkg:npm/%40scope/x@1.0", Some("pkg:npm/%40scope/x@1.0")),
            ("pkg:npm/@scope/x", Some("pkg:npm/@scope/x")),
            ("pkg:deb/debian/x@1:2.3", Some("pkg:deb/debian/x@1:2.3")),
            ("pkg:generic/oauth2:tok@gitlab.example:acme/x.git", None),
            ("pkg:generic/oauth2%3Atok%40gitlab.example@1", None),
            ("pkg:generic/a@oauth2%3Atok%40h.example%3Aa", None),
            ("pkg:generic/a@1?token=tok", Some("pkg:generic/a@1")),
            ("pkg:generic/a@https://user:pw@h.example", None),
            ("https://h.example", None),
        ] {
            assert_eq!(
                strip_qualifier_url_user(purl).as_deref(),
                expected,
                "{purl}"
            );
        }
    }
}
