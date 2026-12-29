/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use percent_encoding::percent_decode_str;
use serde::Serializer;
use std::borrow::Cow;
use std::ops::Range;

const SECRET_QUERY_KEY_WORDS: [&str; 11] = [
    "auth",
    "credential",
    "key",
    "apikey",
    "pass",
    "passwd",
    "pwd",
    "jwt",
    "sig",
    "signature",
    "authorization",
];
const SECRET_QUERY_KEY_SUFFIXES: [&str; 3] = ["token", "secret", "password"];
const FLAKE_REF_TYPES_WITH_PATH_OR_REPO: [&str; 6] =
    ["github", "gitlab", "sourcehut", "path", "flake", "file"];
const URL_SCHEMES_WITHOUT_DOUBLE_SLASH: [&str; 4] = ["http", "https", "ssh", "git"];
const VISIBLE_QUERY_KEY_WORDS: [&str; 12] = [
    "ref",
    "rev",
    "dir",
    "submodules",
    "shallow",
    "allRefs",
    "lfs",
    "narHash",
    "lastModified",
    "revCount",
    "host",
    "tag",
];

/// A caller can save and compare the returned text. Valid addresses keep every part except the login. Addresses with an invalid port or host lose everything up to the last `@`. The function doesn't recognize a password like `80/x`, because `https://me:80/x@h/r` is a valid address for host `me`.
pub fn redact_credentials(url: &str) -> Cow<'_, str> {
    remove_login_and_filter_query(url, false, remove_secret_query_params)
}

/// This function is for display-only addresses. Passwords in the login can contain unencoded `@` or `/`, so this function can hide everything up to the last `@`. For the query, only parameters known to be harmless stay. Only fragments that can be a flake output name remain.
pub fn remove_login_from_url(url: &str) -> Cow<'_, str> {
    remove_login_and_filter_query(url, true, keep_harmless_query_and_flake_fragment)
}

pub fn redact_credentials_in_text(text: &str) -> Cow<'_, str> {
    let can_have_secret =
        |text: &str| text.contains('@') || text.contains(':') && text.contains(['?', '#']);
    if !can_have_secret(text) {
        return Cow::Borrowed(text);
    }
    let mut shown = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        match can_have_secret(line) {
            true => remove_logins_from_line(line, &mut shown),
            false => shown.push_str(line),
        }
    }
    Cow::Owned(shown)
}

fn remove_logins_from_line(line: &str, shown: &mut String) {
    let is_scheme_char = |c: char| c.is_ascii_alphanumeric() || "+-.".contains(c);
    let next_space = |from: usize| {
        line[from..]
            .find(|c: char| c.is_whitespace() || c == '\u{1b}')
            .map_or(line.len(), |length| from + length)
    };
    let next_scheme = |from: usize, end: usize| {
        let separator = from + line[from..end].find("://")?;
        let before = line[from..separator].trim_end_matches(is_scheme_char);
        Some((from + before.len(), separator + "://".len()))
    };
    let (mut position, mut next_at, mut word_end) = (0, 0, next_space(0));
    let first_quote = line.find('"').unwrap_or(line.len());
    let mut secret_cut_start = None;
    while position < line.len() {
        if position == word_end {
            remove_address_query_from_output(secret_cut_start.take(), shown);
            let word_start = position + leading_separator_len(&line[position..]);
            shown.push_str(&line[position..word_start]);
            position = word_start;
            word_end = next_space(position);
            continue;
        }
        let Some((start, server_start)) = next_scheme(position, word_end) else {
            push_parts_without_login(&line[position..word_end], shown);
            position = word_end;
            continue;
        };
        push_parts_without_login(&line[position..start], shown);

        let mut end = next_scheme(server_start, word_end).map_or(word_end, |(next, _)| next);
        let address = &line[server_start..end];
        let end_of_json_string = find_json_string_end(address).filter(|&quote| {
            first_quote < start && !server_of(&address[..quote]).contains([':', '@'])
        });
        let ends_with_word = end == word_end;
        let after_last_at = address
            .trim_end_matches(|c| is_char_after_address(c) && (ends_with_word || c != ':'))
            .rsplit('@')
            .next()
            .unwrap_or_default();
        let host = server_of(after_last_at);
        let latest_login_end = match host_port_is_valid(host) {
            false => line.len(),
            true if host == after_last_at => word_end,
            true => end,
        };
        if next_at < end {
            next_at = line[end..].find('@').map_or(line.len(), |at| end + at);
        }
        if let Some(quote) = end_of_json_string {
            end = server_start + quote;
        } else if next_at < latest_login_end {
            end = next_space(next_at);
            word_end = end;
        }
        push_address_without_login(&line[start..end], shown);
        if end_of_json_string.is_some() {
            remove_address_query_from_output(secret_cut_start.take(), shown);
        } else if line[start..end].contains(['?', '#']) {
            secret_cut_start
                .get_or_insert_with(|| shown.trim_end_matches(is_char_after_address).len());
        }
        position = end;
    }
    remove_address_query_from_output(secret_cut_start, shown);
}

fn remove_address_query_from_output(secret_cut_start: Option<usize>, shown: &mut String) {
    if let Some(start) = secret_cut_start {
        let length = shown[start..].trim_end_matches(is_char_after_address).len();
        shown.replace_range(start..start + length, "");
    }
}

fn leading_separator_len(text: &str) -> usize {
    let after_color_code = text
        .strip_prefix("\u{1b}[")
        .map(|code| code.trim_start_matches(|c: char| c.is_ascii_digit() || c == ';'))
        .and_then(|rest| rest.strip_prefix('m'));
    match after_color_code {
        Some(rest) => text.len() - rest.len(),
        None => text.chars().next().map_or(0, char::len_utf8),
    }
}

fn push_parts_without_login(mut words: &str, shown: &mut String) {
    while let Some(quote) = find_json_string_end(words).filter(|&quote| {
        find_login_range_without_scheme(&format!("{}@", &words[..quote]), false).is_none()
    }) {
        let (json_string, rest) = words.split_at(quote + 2);
        push_address_without_login(json_string, shown);
        words = rest;
    }
    push_address_without_login(words, shown);
}

fn find_json_string_end(text: &str) -> Option<usize> {
    text.match_indices('"')
        .map(|(quote, _)| quote)
        .find(|quote| text[quote + 1..].starts_with([',', '}', ']', ':']))
}

fn push_address_without_login(piece: &str, shown: &mut String) {
    let address = piece.trim_end_matches(is_char_after_address);
    let is_address = split_before(address, '?').0.contains(':');
    shown.push_str(&match is_address {
        true => remove_login_from_url(address),
        false => Cow::Borrowed(address),
    });
    shown.push_str(&piece[address.len()..]);
}

fn is_char_after_address(c: char) -> bool {
    c.is_whitespace() || "'\"`“”)}],;:.".contains(c)
}

fn split_before(text: &str, separator: char) -> (&str, &str) {
    text.split_at(text.find(separator).unwrap_or(text.len()))
}

fn remove_login_and_filter_query(
    url: &str,
    hide_up_to_last_at: bool,
    filter_query: fn(&str) -> Cow<'_, str>,
) -> Cow<'_, str> {
    match login_byte_range(url, hide_up_to_last_at) {
        None => filter_query(url),
        Some(login) => {
            let without_login = format!("{}{}", &url[..login.start], &url[login.end..]);
            Cow::Owned(filter_query(&without_login).into_owned())
        }
    }
}

fn keep_harmless_query_and_flake_fragment(url: &str) -> Cow<'_, str> {
    let is_scheme_char = |c: char| c.is_ascii_alphanumeric() || "+-.".contains(c);
    let before_colon = split_before(url, ':').0;
    let scheme = before_colon
        .rsplit(|c| !is_scheme_char(c))
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is_flake_ref =
        scheme.contains('+') || FLAKE_REF_TYPES_WITH_PATH_OR_REPO.contains(&scheme.as_str());
    let is_address = is_flake_ref
        || url.contains("://")
        || URL_SCHEMES_WITHOUT_DOUBLE_SLASH.contains(&scheme.as_str());
    if !is_address {
        return remove_secret_query_params(url);
    }

    let (address, fragment) = split_before(url, '#');
    let (location, query) = split_before(address, '?');
    let is_value_char = |c: char| c.is_ascii_alphanumeric() || "-._~/%+=@".contains(c);
    let kept: Vec<&str> = query
        .trim_start_matches('?')
        .split(['&', ';'])
        .filter(|pair| VISIBLE_QUERY_KEY_WORDS.contains(&split_before(pair, '=').0))
        .filter_map(|pair| pair.split(|c| !is_value_char(c)).next())
        .collect();
    let separator = match kept.is_empty() && query != "?" {
        true => "",
        false => "?",
    };
    let is_output_name = |c: char| c.is_ascii_alphanumeric() || "#-._^*\"".contains(c);
    let fragment = match is_flake_ref && fragment.chars().all(is_output_name) {
        true => fragment,
        false => "",
    };
    let shown = format!("{location}{separator}{}{fragment}", kept.join("&"));
    match shown == url {
        true => Cow::Borrowed(url),
        false => Cow::Owned(shown),
    }
}

fn remove_secret_query_params(url: &str) -> Cow<'_, str> {
    let (address, fragment) = split_before(url, '#');
    let (location, query) = split_before(address, '?');
    let pairs = || query.strip_prefix('?').unwrap_or_default().split('&');
    let has_secret = |pair: &&str| names_a_secret(split_before(pair, '=').0);
    if !pairs().any(|pair| has_secret(&pair)) {
        return Cow::Borrowed(url);
    }
    let kept: Vec<&str> = pairs().filter(|pair| !has_secret(pair)).collect();
    let separator = if kept.is_empty() { "" } else { "?" };
    Cow::Owned(format!("{location}{separator}{}{fragment}", kept.join("&")))
}

fn login_byte_range(url: &str, hide_up_to_last_at: bool) -> Option<Range<usize>> {
    let is_scheme = |text: &str| {
        text.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    };
    match url
        .split_once("://")
        .filter(|(scheme, _)| is_scheme(scheme))
    {
        Some((scheme, rest)) => {
            let login = login_range_after_scheme(scheme, rest, hide_up_to_last_at)?;
            let offset = url.len() - rest.len();
            Some(login.start + offset..login.end + offset)
        }
        None => find_login_range_without_scheme(url, hide_up_to_last_at),
    }
}

fn login_range_after_scheme(
    scheme: &str,
    rest: &str,
    hide_up_to_last_at: bool,
) -> Option<Range<usize>> {
    let last_at = rest.rfind('@')?;
    let (login, host) = match server_of(rest).rsplit_once('@') {
        Some((login, host)) => (Some(login), host),
        None => (None, server_of(rest)),
    };
    let hides_password = hide_up_to_last_at && login.is_some_and(|login| login.contains(':'));
    let host_is_valid = host_port_is_valid(host)
        && (login.is_none() || !host.is_empty() && host.chars().all(is_url_host_char));
    let login_end = match hides_password || !host_is_valid {
        true => last_at,
        false => login?.len(),
    };
    let user_end = rest.find([':', '@', '/', '?', '#'])?;
    match scheme.to_ascii_lowercase().ends_with("ssh") && user_end > 0 {
        true => Some(user_end..login_end).filter(|login| !login.is_empty()),
        false => Some(0..login_end + 1),
    }
}

fn find_login_range_without_scheme(
    address: &str,
    hide_up_to_last_at: bool,
) -> Option<Range<usize>> {
    let (before, _) = std::iter::successors(address.rsplit_once('@'), |(before, _)| {
        before.rsplit_once('@')
    })
    .find(|(_, after_at)| !is_version_or_digest(after_at))?;
    let is_user_char = |c: char| c.is_ascii_alphanumeric() || "_.%+~$-".contains(c);
    let (colon, _) = before
        .match_indices(':')
        .find(|&(colon, _)| before[..colon].ends_with(is_user_char))?;
    let start = before[..colon].trim_end_matches(is_user_char).len();
    let (user, password) = (&before[start..colon], &before[colon + 1..]);

    let is_path_after_host = before[..start].ends_with('@');
    let is_path_after_type =
        FLAKE_REF_TYPES_WITH_PATH_OR_REPO.contains(&user.rsplit('+').next().unwrap_or_default());
    let has_slash = password.contains('/') || is_path_after_host && !hide_up_to_last_at;
    if (is_path_after_host || is_path_after_type) && has_slash && !password.contains(':') {
        return None;
    }
    Some(start..before.len() + 1)
}

fn is_version_or_digest(text: &str) -> bool {
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    if let Some(digest) = text.strip_prefix("sha256:") {
        return !digest.is_empty() && digest.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some((library, version)) = text.split_once('_') {
        return library.starts_with(|c: char| c.is_ascii_uppercase())
            && library.bytes().all(|b| b.is_ascii_uppercase())
            && version.split('.').all(is_number);
    }
    let numbers: Vec<&str> = text.trim_start_matches(['^', '~']).split('.').collect();
    numbers.len() == 3 && numbers.into_iter().all(is_number)
}

fn server_of(address_after_scheme: &str) -> &str {
    address_after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
}

fn is_url_host_char(c: char) -> bool {
    c.is_alphanumeric() || "-._~%[]:".contains(c)
}

fn host_port_is_valid(host: &str) -> bool {
    let after_ipv6 = host.strip_prefix('[').and_then(|ip| ip.split_once(']'));
    let (_, port) = after_ipv6
        .map_or(host, |(_, after)| after)
        .split_once(':')
        .unzip();
    let is_nix_variable = |port: &str| {
        port.strip_prefix("${")
            .and_then(|port| port.strip_suffix('}'))
            .is_some_and(|name| {
                name.starts_with(|c: char| c.is_ascii_alphabetic())
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
            })
    };
    port.is_none_or(|port| {
        port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
            || is_nix_variable(port)
    })
}

fn names_a_secret(query_key: &str) -> bool {
    percent_decode_str(query_key)
        .decode_utf8_lossy()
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
    fn text_keeps_everything_but_the_logins_in_its_urls() {
        for (text, expected) in [
            (
                "fatal: Authentication failed for 'https://me:PW@h/r'\nnext  line",
                "fatal: Authentication failed for 'https://h/r'\nnext  line",
            ),
            (
                "'https://h/a?token=PW': HTTP error 404\n",
                "'https://h/a': HTTP error 404\n",
            ),
            ("(git+ssh://git:PW@h/r)", "(git+ssh://git@h/r)"),
            ("'ssh://git@h/r', x@y", "'ssh://git@h/r', x@y"),
            (
                r#"{"a":"https://me:PW@h/r","b":"https://me:PW@i/r"}"#,
                r#"{"a":"https://h/r","b":"https://i/r"}"#,
            ),
            (
                r#"{"a":"https://h/r","b":"git@i:o/r","c":"me:PW@j:r"}"#,
                r#"{"a":"https://h/r","b":"git@i:o/r","c":"j:r"}"#,
            ),
            ("https://h/?u=https://me:PW@i/", "https://h/"),
            (
                r#"{"a":"https://h/r?code=PW","b":"https://h/r?k=PW://PW","c":"x@y"}"#,
                r#"{"a":"https://h/r","b":"https://h/r","c":"x@y"}"#,
            ),
            ("get https://h/r?code=PW\",PW", "get https://h/r"),
            ("„https://me:PW@[::1]“", "„https://[::1]“"),
            (
                "https://me:P/W@h/r and https://you:P?W@i:1/r",
                "https://h/r and https://i:1/r",
            ),
            ("me:P/W@h:r, me:P#W@i:r", "h:r, i:r"),
            (
                "get 'https://me:P W@h/r?token=PW': no\nx@y",
                "get 'https://h/r': no\nx@y",
            ),
            ("https://me:a://b@h/r", "https://h/r"),
            (
                "tried https://a/x,https://user:token@b/y",
                "tried https://a/x,https://b/y",
            ),
            ("https://u:p@h:99999/x", "https://h:99999/x"),
            (
                "https://proxy/https://me:P/W@h/r",
                "https://proxy/https://h/r",
            ),
            ("https://me@example.com:P/W@h/r", "https://h/r"),
            ("https://me@example.com://P!W/x@h/r", "https://h/r"),
            ("https://me@example.com:P://P!W/x@h/r", "https://h/r"),
            ("https://me:P/x@y!://P!W/x@h/r", "https://h/r"),
            (
                "see https:// or file:///x x@y",
                "see https:// or file:///x x@y",
            ),
            (
                "https://[::1]:80/a https://u:PW@h",
                "https://[::1]:80/a https://h",
            ),
            (
                "\u{1b}[2m=\u{1b}[0mssh://git:PW@h/r \u{1b}[0mme:PW@h:r",
                "\u{1b}[2m=\u{1b}[0mssh://git@h/r \u{1b}[0mh:r",
            ),
            (
                "'\u{1b}[35;1mhttps://h/r?token=PW\u{1b}[0m' is locked",
                "'\u{1b}[35;1mhttps://h/r\u{1b}[0m' is locked",
            ),
            (
                "'\u{1b}[35;1mhttps://me:P/W@h:1/r?token=PW\u{1b}[0m' x@y",
                "'\u{1b}[35;1mhttps://h:1/r\u{1b}[0m' x@y",
            ),
            (
                "\u{1b}[1mhttps://me:P W@h\u{1b}[0m, \u{1b}[35;1mme:PW@h:r\u{1b}[0m",
                "\u{1b}[1mhttps://h\u{1b}[0m, \u{1b}[35;1mh:r\u{1b}[0m",
            ),
            (
                "me:PW@h/o/image:v1@sha256:0123 me:PW@h:r@1.3.0",
                "h/o/image:v1@sha256:0123 h:r@1.3.0",
            ),
            (
                "me:PW@10.0.0.1 me:PW@1.3.0/r me:PW@sha256:r me:PW@GLIBCXX_3.4:r me:PW@_3",
                "10.0.0.1 1.3.0/r sha256:r GLIBCXX_3.4:r _3",
            ),
            (
                "https://me:$P/W@h/r https://me:${P/W@h/r https://me:${P}W/@h/r https://me:${}/W@h/r",
                "https://h/r https://h/r https://h/r https://h/r",
            ),
        ] {
            assert_eq!(redact_credentials_in_text(text), expected, "{text}");
        }
    }

    #[test]
    fn text_keeps_only_safe_url_parameters_and_flake_output_name() {
        for (address, expected) in [
            ("https://h/r?code=SEC", "https://h/r"),
            ("https://h/r?k=SEC&t=SEC&hmac=SEC&ticket=SEC", "https://h/r"),
            ("https://h/r?hdnea=exp=1~hmac=SEC", "https://h/r"),
            ("https://h/r?SEC", "https://h/r"),
            ("https://h/r?a=1;code=SEC", "https://h/r"),
            ("https://h/r#access_token=SEC", "https://h/r"),
            ("https://h/r#SEC", "https://h/r"),
            ("https://h/r?token=ab#SEC", "https://h/r"),
            ("https://host#SEC@h/r", "https://host"),
            ("https://h/r?code=S'SEC", "https://h/r"),
            ("https://h/r?code=SEC://SEC", "https://h/r"),
            ("https://h/r?next=https://o/x?code=SEC", "https://h/r"),
            (
                "https://a/x?ref=1,https://me:80/SEC@h/r",
                "https://a/x?ref=1",
            ),
            ("https://a/x?ref=1,me:SEC@h:r", "https://a/x?ref=1"),
            ("https:/h/r?code=SEC", "https:/h/r"),
            ("HTTPS:h/r?code=SEC", "HTTPS:h/r"),
            ("git@h:o/r?token=SEC", "git@h:o/r"),
            ("github:o/r?host=h&code=SEC", "github:o/r?host=h"),
            ("github:o/r#code=SEC", "github:o/r"),
            (
                "git+https://h/r?ref=main&code=SEC&rev=ab&submodules=1&dir=x/y",
                "git+https://h/r?ref=main&rev=ab&submodules=1&dir=x/y",
            ),
            (
                "git+https://h/r?narHash=sha256-a%3D#packages.x86_64-linux.hello",
                "git+https://h/r?narHash=sha256-a%3D#packages.x86_64-linux.hello",
            ),
        ] {
            for form in [
                "error: cannot fetch URL",
                "error for url (URL)",
                "PUT URL, retrying",
                "URL: timed out",
                "failed 'URL': 403",
                "failed \"URL\"",
                r#"{"url":"URL"}"#,
                "input '\u{1b}[35;1mURL\u{1b}[0m' is bad",
                "tried https://a/x,URL",
            ] {
                let text = form.replace("URL", address);
                let shown = redact_credentials_in_text(&text);
                assert!(!shown.contains("SEC"), "{text}: {shown}");
                assert_eq!(shown, form.replace("URL", expected), "{text}");
            }
        }
    }

    #[test]
    fn a_text_without_a_login_stays_the_same() {
        for text in [
            "",
            "which?key=x is no url",
            "git@github.com:o/r and git@github.com:o/r@v1",
            "github:o/r, github:o/r@v1 and 'gitlab:g/r?ref=a@b'",
            "error: path:/x/@scope/y does not exist",
            "'https://h/@scope/pkg?ref=a@b': HTTP error 404, ask x@y",
            "https://h:8080/left-pad@1.3.0",
            "https://[::1]:80/a@1.0",
            "https://h/@scope/pkg",
            "ssh://git@h:22/~me@work/r",
            "file:///x/@y and git+file:/x/@y",
            "connect to https://h:8080: refused by x@y",
            r#"{"url":"https://h","ssh":"git@h:r","n":[1,"a@b"]}"#,
            "/nix/store/x-unit-getty@.service:12:3",
            "warning:\tfoo::bar  \r\n\n\nüber = x@y ",
            "'\u{1b}[35;1mhttps://h:8080\u{1b}[0m': refused, ask x@y",
            "a@b?c=\u{1b}\u{1b}x\u{1b}[\u{1b}[1",
            "image ghcr.io/o/image:v1@sha256:0123ab not found",
            "undefined reference to `std::foo@GLIBCXX_3.4'",
            "'npm:left-pad@1.3.0' and \"npm:string-width@^4.2.0\"",
            r#"url = "https://${host}:${port}/x"; email = "a@b.org";"#,
            "uri=/api/v1/tasks?page=2&limit=10",
            r#"{"m":"x: y","uri":"/api/v1/tasks?page=2"}"#,
            "path:./x#default: what? foo::bar#1",
            "github:o/r/v1?narHash=sha256-a%3D#packages.x86_64-linux.hello",
        ] {
            assert_eq!(redact_credentials_in_text(text), text);
        }
        let trace = "at /nix/store/x-source/flake.nix:12:3:\n".repeat(100_000);
        assert!(matches!(
            redact_credentials_in_text(&trace),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn presigned_address_query_credentials_removed_punctuation_kept() {
        let url = "https://h/b/k?X-Amz-Credential=AKIAEXAMPLE%2F20260101&X-Amz-Signature=abc123";
        for text in [
            "error sending request for url (URL)",
            "PUT URL, retrying",
            "URL: timed out",
            "failed \"URL\"",
            "(URL)",
            "url=URL;",
            r#"{"url":"URL"}"#,
            "«URL »",
        ] {
            assert_eq!(
                redact_credentials_in_text(&text.replace("URL", url)),
                text.replace("URL", "https://h/b/k")
            );
        }
    }

    #[test]
    fn a_long_line_with_many_addresses_takes_linear_time() {
        let text = "https://h:port/x\",\"https://h:port/x,".repeat(20_000) + " x@y";
        let start = std::time::Instant::now();
        redact_credentials_in_text(&text);
        redact_credentials_in_text(&"a:b@c,https://me:P/W@h/r ".repeat(20_000));
        redact_credentials_in_text(&("https://h/x,".repeat(20_000) + " x@y"));
        redact_credentials_in_text(&"https://h/?x=1,".repeat(20_000));
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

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
            (
                "https://host/a?apikey=x&pass=x&pwd=x&jwt=x&t%6Fken=x&b=1",
                "https://host/a?b=1",
            ),
            ("github:o/r?token=x", "github:o/r"),
            ("https://user:pw@host", "https://host"),
            ("https://me:p/w@host:1/a", "https://host:1/a"),
            ("https://me:70000/w@host/a", "https://host/a"),
            ("https://me:80\\w@host/a", "https://host/a"),
            ("https://me:p@w\\x@host/a", "https://host/a"),
            ("https://me:p@/w@host/a", "https://host/a"),
            ("ssh://me:p/w@host/a", "ssh://me@host/a"),
        ] {
            assert_eq!(redact_credentials(url), expected, "{url}");
            let shown = expected.replace("?b=1", "").replace("#z", "");
            assert_eq!(remove_login_from_url(url), shown, "{url}");
        }
    }

    #[test]
    fn a_path_with_an_at_sign_after_a_password_is_kept_only_in_stored_addresses() {
        let url = "https://me:pw@host/a@b";
        assert_eq!(redact_credentials(url), "https://host/a@b");
        assert_eq!(remove_login_from_url(url), "https://b");
    }

    #[test]
    fn addresses_without_a_login_stay_the_same() {
        for url in [
            "https://host/a/b.git",
            "https://host/a@b",
            "https://host:8443/a@b?ref=c@d",
            "https://host/a?dir=x@y&submodules=1",
            "ssh://git@host:22/a",
            "ssh://git@host:22/a@b",
            "git@host:a/b.git",
            "git@host:a/b@c",
            "git@[::1]:a/b@c",
            "github:NixOS/nixpkgs/nixos-unstable",
            "github:o/r?ref=a@b",
            "path:/x/@scope/y",
            "/nix/store/00000000000000000000000000000000-source",
            "git+https://host/a?ref=main&shallow=1",
            "https://host/a?",
            "",
        ] {
            for shown in [redact_credentials(url), remove_login_from_url(url)] {
                assert_eq!(shown, url);
                assert!(matches!(shown, Cow::Borrowed(_)));
            }
        }
        let url = "git+https://host/a?publicKeys=x&page=2#a=b";
        assert_eq!(redact_credentials(url), url);
    }

    #[test]
    fn no_password_is_ever_shown() {
        let forms = [
            ("https://me:", "h/r", "https://h/r"),
            (
                "https://me@example.com:",
                "h:1/r?ref=x",
                "https://h:1/r?ref=x",
            ),
            ("git+ssh://me:", "h/r", "git+ssh://me@h/r"),
            ("ftp://me:", "[::1]:1/r", "ftp://[::1]:1/r"),
            ("https:/me:", "h/r", "h/r"),
            ("https:me:", "h/r", "h/r"),
            ("//me:", "h/r", "//h/r"),
            ("me:", "h:r", "h:r"),
        ];
        for password in passwords() {
            for (before, host, expected) in forms {
                let looks_like_scheme = format!(":{password}").contains("://");
                if looks_like_scheme && !before.contains("://") {
                    continue;
                }
                let url = format!("{before}{password}@{host}");
                let assert_hidden = |shown: &str, expected: &str| match looks_like_scheme {
                    true => assert!(
                        !password
                            .split("://")
                            .any(|part| part.len() > 5 && shown.contains(part)),
                        "{url}: {shown}"
                    ),
                    false => assert_eq!(shown, expected, "{url}"),
                };
                assert_hidden(&remove_login_from_url(&url), expected);
                if !password.contains('@') {
                    assert_hidden(&redact_credentials(&url), expected);
                }
                if password.contains(' ') {
                    continue;
                }
                let text = |url: &str| {
                    let line = format!("error: input '{url}' failed: 500, ask x@y\n");
                    format!("{line}{url} {url}\n{line}")
                };
                assert_hidden(&redact_credentials_in_text(&text(&url)), &text(expected));
            }
        }
    }

    fn passwords() -> Vec<String> {
        let printable = || (b' '..=b'~').map(char::from);
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = |limit: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % limit
        };
        let random_passwords = (0..4_000).map(|_| {
            (0..6 + random(20))
                .map(|_| char::from(b' ' + random(95) as u8))
                .collect()
        });
        printable()
            .flat_map(|c| {
                [
                    format!("SEC{c}RET"),
                    format!("{c}SECRET"),
                    format!("SECRET{c}"),
                ]
            })
            .chain(random_passwords)
            .flat_map(|password| {
                [
                    format!("{password}://{password}").replace('@', "a"),
                    password,
                ]
            })
            .filter(|password: &String| !starts_with_a_port(password))
            .collect()
    }

    fn starts_with_a_port(password: &str) -> bool {
        let (port, rest) = password.split_at(
            password
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or_default(),
        );
        port.parse::<u16>().is_ok() && rest.starts_with(['/', '?', '#'])
    }
}
