/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::address::cpe_without_address_or_login;

pub(crate) const PURL_ECOSYSTEMS: [&str; 7] =
    ["cargo", "composer", "gem", "golang", "npm", "nuget", "pypi"];
const PURL_ADDITIONAL_TYPES: [&str; 26] = [
    "alpm",
    "apk",
    "bazel",
    "bitnami",
    "brew",
    "chrome-extension",
    "cocoapods",
    "conan",
    "conda",
    "cpan",
    "cran",
    "deb",
    "github",
    "githubactions",
    "hackage",
    "hex",
    "julia",
    "luarocks",
    "maven",
    "opam",
    "pub",
    "rpm",
    "spack",
    "swift",
    "vcpkg",
    "vscode-extension",
];
const CPE_2_3_PREFIX: &str = "cpe:2.3:";
const CPE_2_3_VALUES: usize = 11;

pub(crate) fn has_registry_distro_or_github_purl(purl: &str) -> bool {
    let package = purl.strip_prefix("pkg:");
    package
        .and_then(|package| package.split_once('/'))
        .is_some_and(|(kind, name)| {
            let mut known = PURL_ECOSYSTEMS.iter().chain(&PURL_ADDITIONAL_TYPES);
            !name.is_empty() && known.any(|known| known.eq_ignore_ascii_case(kind))
        })
}

pub fn escape_cpe_punctuation(text: &str) -> Option<String> {
    let cpe = cpe_without_address_or_login(text)?;
    let cpe = match cpe.strip_prefix(CPE_2_3_PREFIX) {
        Some(name) => format!("{CPE_2_3_PREFIX}{}", add_punctuation_backslashes(name)),
        None => cpe,
    };
    is_complete_named_cpe(&cpe).then_some(cpe)
}

pub(crate) fn add_punctuation_backslashes(name: &str) -> String {
    let mut escaped = String::with_capacity(name.len());
    let mut is_escaped = false;
    for c in name.chars() {
        if !is_escaped && c.is_ascii_punctuation() && !"\\._-*?:".contains(c) {
            escaped.push('\\');
        }
        is_escaped = c == '\\' && !is_escaped;
        escaped.push(c);
    }
    escaped
}

/// The allowed characters are the ones of the CPE pattern in the CycloneDX 1.6 schema.
fn is_complete_named_cpe(text: &str) -> bool {
    if let Some(name) = text.strip_prefix("cpe:/") {
        let values: Vec<&str> = name.split(':').collect();
        let is_allowed = |c: char| c.is_ascii_alphanumeric() || "._-~%".contains(c);
        return matches!(values[..], ["a" | "h" | "o", _, product, ..] if is_named(product))
            && values.len() <= 7
            && name.split(':').all(|value| value.chars().all(is_allowed));
    }
    let Some(name) = text.strip_prefix(CPE_2_3_PREFIX) else {
        return false;
    };
    let mut is_escaped = false;
    let values: Vec<&str> = name
        .split(|c| {
            let is_end = c == ':' && !is_escaped;
            is_escaped = c == '\\' && !is_escaped;
            is_end
        })
        .collect();
    values.len() == CPE_2_3_VALUES
        && matches!(values[..], ["a" | "h" | "o" | "*" | "-", _, product, ..] if is_named(product))
        && values[1..].iter().all(|value| is_cpe_2_3_value(value))
}

fn is_named(product: &str) -> bool {
    !matches!(product, "" | "*" | "-")
}

fn is_cpe_2_3_value(value: &str) -> bool {
    let without_start = match value.strip_prefix('*') {
        Some("") => return true,
        Some(rest) => rest,
        None => value.trim_start_matches('?'),
    };
    let mut chars = without_start.chars();
    let mut end = chars.as_str();
    while let Some(c) = chars.next() {
        let is_allowed = match c {
            '\\' => chars
                .next()
                .is_some_and(|c| c.is_ascii_punctuation() && !"._-".contains(c)),
            _ => c.is_ascii_alphanumeric() || "._-".contains(c),
        };
        if !is_allowed {
            break;
        }
        end = chars.as_str();
    }
    end.len() < without_start.len() && (end == "*" || end.chars().all(|c| c == '?'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_cpe_names_with_a_product_are_accepted() {
        for complete in [
            "cpe:2.3:a:openssl:openssl:3.5.9:*:*:*:*:*:*:*",
            "cpe:2.3:o:example_networks:router_firmware:4.2.0:-:*:*:*:*:x64:*",
            "cpe:2.3:a:*:c\\+\\+:1.0:*:*:en-us:*:*:*:*",
            "cpe:2.3:a:acme\\:x:gate\\\\way:??1.*:*:*:*:*:*:*:*",
            "cpe:2.3:*:acme:*gateway*:1?:*:*:*:*:*:*:*",
            "cpe:/a:openssl:openssl:3.5.9",
            "cpe:/o:acme:c%2b%2b",
            "cpe:/h:acme:gateway:1.0::~~lts~~~:en",
        ] {
            assert!(is_complete_named_cpe(complete), "{complete}");
        }
        for wrong in [
            "",
            "cpe:",
            "cpe:hello",
            "cpe:/",
            "cpe:/a",
            "cpe:/a:openssl",
            "cpe:/a:openssl:",
            "cpe:/a:openssl:-",
            "cpe:/x:openssl:openssl",
            "cpe:/a:acme:gate way",
            "cpe:/a:a:b:c:d:e:f:g",
            "cpe:2.3:a:openssl:openssl:3.5.9",
            "cpe:2.3:a:openssl:openssl:3.5.9:*:*:*:*:*:*",
            "cpe:2.3:a:openssl:openssl:3.5.9:*:*:*:*:*:*:*:*",
            "cpe:2.3:x:openssl:openssl:3.5.9:*:*:*:*:*:*:*",
            "cpe:2.3:a:openssl:*:3.5.9:*:*:*:*:*:*:*",
            "cpe:2.3:a:openssl:openssl::*:*:*:*:*:*:*",
            "cpe:2.3:a:openssl:open*ssl:3.5.9:*:*:*:*:*:*:*",
            "cpe:2.3:a:openssl:openssl:**:*:*:*:*:*:*:*",
            "cpe:2.3:a:openssl:openssl:1+2:*:*:*:*:*:*:*",
            "cpe:2.3:a:openssl:ö:1:*:*:*:*:*:*:*",
            "cpe:2.3:a:openssl:openssl:1:*:*:*:*:*:*:\\",
            "CPE:2.3:a:openssl:openssl:3.5.9:*:*:*:*:*:*:*",
            "cpe:2.4:a:openssl:openssl:3.5.9:*:*:*:*:*:*:*",
        ] {
            assert!(!is_complete_named_cpe(wrong), "{wrong}");
        }
    }

    #[test]
    fn unescaped_punctuation_is_escaped_and_the_rest_is_kept() {
        for (text, escaped) in [
            ("oracle:openjdk:21.0.13.1+2", r"oracle:openjdk:21.0.13.1\+2"),
            (
                r"oracle:openjdk:21.0.13.1\+2",
                r"oracle:openjdk:21.0.13.1\+2",
            ),
            (r"acme\:x:c+\+:1~rc1", r"acme\:x:c\+\+:1\~rc1"),
            (r"acme:gate\\+way:1.0-2_3", r"acme:gate\\\+way:1.0-2_3"),
            ("acme:*gateway?:-", "acme:*gateway?:-"),
        ] {
            let [text, escaped] =
                [text, escaped].map(|values| format!("cpe:2.3:a:{values}:*:*:*:*:*:*:*"));
            assert_eq!(escape_cpe_punctuation(&text), Some(escaped), "{text}");
        }
        let old_syntax = "cpe:/a:acme:c%2b%2b:1.0";
        assert_eq!(
            escape_cpe_punctuation(old_syntax).as_deref(),
            Some(old_syntax)
        );
        for wrong in [
            "cpe:hello",
            "cpe:/a:acme:c++",
            "cpe:2.3:a:oracle:openjdk:21.0.13.1+2",
            "cpe:2.3:a:acme:gate way:1:*:*:*:*:*:*:*",
            "cpe:2.3:a:acme:user@h.example:1:*:*:*:*:*:*:*",
            r"cpe:2.3:a:acme:gateway:1:*:*:*:*:*:*:\",
        ] {
            assert_eq!(escape_cpe_punctuation(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn only_types_of_a_registry_a_distribution_or_github_are_accepted() {
        for known in [
            "pkg:npm/%40acme/a@1",
            "pkg:cargo/ring@0.17.8",
            "pkg:GitHub/openssl/openssl",
            "pkg:deb/debian/curl@8.0",
            "pkg:rpm/fedora/curl",
            "pkg:apk/alpine/curl",
            "pkg:cpan/GDT/URI@5.1",
            "pkg:julia/Dates@1.9?uuid=ade2ca70",
            "pkg:opam/lwt@5.7",
        ] {
            assert!(has_registry_distro_or_github_purl(known), "{known}");
        }
        for unknown in [
            "pkg:generic/openssl@3",
            "pkg:nix/openssl@3",
            "pkg:acme/openssl",
            "pkg:docker/acme/gateway@1",
            "pkg:git/acme.example/gateway@1",
            "pkg:npm",
            "pkg:npm/",
            "npm/a",
        ] {
            assert!(!has_registry_distro_or_github_purl(unknown), "{unknown}");
        }
    }
}
