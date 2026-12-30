/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cmp::Ordering;

const NIX_SEPARATORS: &[char] = &['.', '-'];
const RELEASE_SEPARATORS: &[char] = &['.', '-', '_', '~'];
const PRE_RELEASE_NAMES: [&str; 10] = [
    "alpha",
    "beta",
    "canary",
    "dev",
    "milestone",
    "next",
    "nightly",
    "preview",
    "rc",
    "snapshot",
];

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ReleaseVersionComponent<'a> {
    Pre,
    PreRelease(&'static str),
    End,
    Name(&'a str),
    Number(usize, &'a str),
}

/// Compare two versions by the order of Nix's `builtins.compareVersions`
pub fn compare_versions(mut left: &str, mut right: &str) -> Ordering {
    while !left.is_empty() || !right.is_empty() {
        let (left_component, left_rest) = next_component(left, NIX_SEPARATORS);
        let (right_component, right_rest) = next_component(right, NIX_SEPARATORS);
        let order = compare_components(left_component, right_component);
        if order.is_ne() {
            return order;
        }
        (left, right) = (left_rest, right_rest);
    }
    Ordering::Equal
}

/// Compare two releases of a product. A pre-release like `3.0.0-rc.1` or `3.0.0a1` is lower than its final version `3.0.0`, unlike in Nix.
pub fn compare_release_versions(left: &str, right: &str) -> Ordering {
    release_version_components(left).cmp(&release_version_components(right))
}

fn release_version_components(version: &str) -> Vec<ReleaseVersionComponent<'_>> {
    let starts_with_digit = |text: &str| text.starts_with(|c: char| c.is_ascii_digit());
    let mut rest = version
        .strip_prefix('v')
        .filter(|version| starts_with_digit(version))
        .unwrap_or(version);
    let mut components = Vec::new();
    loop {
        let has_separator = rest.starts_with(RELEASE_SEPARATORS);
        let (component, after) = next_component(rest, RELEASE_SEPARATORS);
        if component.is_empty() {
            components.push(ReleaseVersionComponent::End);
            return components;
        }
        let is_number = |component: &_| matches!(component, ReleaseVersionComponent::Number(..));
        let is_before_number = starts_with_digit(after);
        let is_between_numbers =
            !has_separator && components.last().is_some_and(is_number) && is_before_number;
        let after_number = components.iter().any(is_number);
        components.push(match digits(component) {
            Some(digits) => ReleaseVersionComponent::Number(digits.len(), digits),
            None if after_number => {
                name_after_number(component, is_between_numbers, is_before_number)
            }
            None if component == "pre" => ReleaseVersionComponent::Pre,
            None => ReleaseVersionComponent::Name(component),
        });
        rest = after;
    }
}

fn name_after_number(
    name: &str,
    is_between_numbers: bool,
    is_before_number: bool,
) -> ReleaseVersionComponent<'_> {
    let known = |known: &&&str| name.eq_ignore_ascii_case(known);
    match name {
        "a" | "A" if is_between_numbers => ReleaseVersionComponent::PreRelease("alpha"),
        "b" | "B" if is_between_numbers => ReleaseVersionComponent::PreRelease("beta"),
        "c" | "C" if is_between_numbers => ReleaseVersionComponent::PreRelease("rc"),
        "m" | "M" if is_before_number => ReleaseVersionComponent::PreRelease("milestone"),
        _ if name.eq_ignore_ascii_case("pre") => ReleaseVersionComponent::Pre,
        _ => PRE_RELEASE_NAMES
            .iter()
            .find(known)
            .map_or(ReleaseVersionComponent::Name(name), |known| {
                ReleaseVersionComponent::PreRelease(known)
            }),
    }
}

/// Read the version from a name with the package name as an optional prefix. Use Nix's `builtins.parseDrvName` rule when this prefix is absent.
pub fn parse_drv_version(name: &str, pname: Option<&str>) -> Option<String> {
    let after_pname = pname
        .and_then(|pname| name.strip_prefix(pname))
        .and_then(|rest| rest.strip_prefix('-'));
    let version = after_pname.or_else(|| {
        name.match_indices('-')
            .map(|(dash, _)| &name[dash + 1..])
            .find(|rest| rest.starts_with(|c: char| !c.is_ascii_alphabetic()))
    })?;
    (!version.is_empty()).then(|| version.to_owned())
}

fn next_component<'a>(version: &'a str, separators: &[char]) -> (&'a str, &'a str) {
    let version = version.trim_start_matches(separators);
    let starts_with_digit = version.starts_with(|c: char| c.is_ascii_digit());
    let end = version
        .find(|c: char| separators.contains(&c) || c.is_ascii_digit() != starts_with_digit)
        .unwrap_or(version.len());
    version.split_at(end)
}

fn compare_components(left: &str, right: &str) -> Ordering {
    match (digits(left), digits(right)) {
        (Some(left), Some(right)) => left.len().cmp(&right.len()).then(left.cmp(right)),
        _ if left == right => Ordering::Equal,
        _ if left == "pre" => Ordering::Less,
        _ if right == "pre" => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        _ => left.cmp(right),
    }
}

fn digits(component: &str) -> Option<&str> {
    component
        .starts_with(|c: char| c.is_ascii_digit())
        .then(|| component.trim_start_matches('0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_follows_the_package_name() {
        for (name, pname, version) in [
            ("gateway-2.4.0", None, Some("2.4.0")),
            ("gateway-2.4.0", Some("gateway"), Some("2.4.0")),
            ("gateway-cli-2.4.0-rc1", None, Some("2.4.0-rc1")),
            (
                "nixos-system-unstable",
                Some("nixos-system"),
                Some("unstable"),
            ),
            ("font-7x14-1.0", Some("font-7x14"), Some("1.0")),
            ("gateway-2.4.0", Some("other"), Some("2.4.0")),
            ("gateway", None, None),
            ("gateway", Some("gateway"), None),
            ("gateway-", None, None),
            ("gateway-cli", None, None),
        ] {
            assert_eq!(
                parse_drv_version(name, pname).as_deref(),
                version,
                "{name} {pname:?}"
            );
        }
    }

    #[test]
    fn a_pre_release_is_lower_than_its_final_release() {
        let ascending = [
            "2.3.1",
            "2.10.0",
            "3.0.0-pre.1",
            "3.0.0-alpha",
            "3.0.0-alpha.2",
            "3.0.0-beta.1",
            "3.0.0-canary.1",
            "3.0.0-dev.4",
            "3.0.0-M1",
            "3.0.0-milestone.2",
            "3.0.0-next.1",
            "3.0.0-rc.1",
            "3.0.0-RC.2",
            "3.0.0c3",
            "3.0.0rc10",
            "3.0.0",
            "3.0.0-hotfix",
            "3.0.0-1",
            "3.0.1-rc.1",
            "3.0.1",
        ];
        for (at, lower) in ascending.iter().enumerate() {
            for higher in &ascending[at + 1..] {
                let order = compare_release_versions(lower, higher);
                assert_eq!(order, Ordering::Less, "{lower} {higher}");
                let order = compare_release_versions(higher, lower);
                assert_eq!(order, Ordering::Greater, "{higher} {lower}");
            }
        }
    }

    #[test]
    fn every_name_of_a_pre_release_is_lower_than_the_final_release() {
        for pre_release in [
            "3.0.0~rc1",
            "3.0.0_rc1",
            "3.0.0-preview.2",
            "3.0.0-Preview2",
            "3.0.0-SNAPSHOT",
            "3.0.0-nightly.20261229",
            "3.0.0a1",
            "3.0.0b1",
            "3.0.0B2",
            "3.0.0c1",
            "3.0.0m1",
            "3.0.0-m1",
            "3.0.0.M1",
            "3.0.0-Milestone3",
            "3.0.0-canary.1",
            "3.0.0-next.1",
            "3.0.0.dev4",
            "v3.0.0-rc.1",
        ] {
            for (lower, higher) in [
                ("2.3.1", pre_release),
                (pre_release, "3.0.0"),
                (pre_release, "v3.0.0"),
                (pre_release, "3.0.0_1"),
            ] {
                let order = compare_release_versions(lower, higher);
                assert_eq!(order, Ordering::Less, "{lower} {higher}");
            }
        }
        for later in [
            "3.0.0a",
            "3.0.0-a1",
            "3.0.0-b.1",
            "3.0.0c",
            "3.0.0-c1",
            "3.0.0m",
            "3.0.0-m",
            "3.0.0-m.1",
            "3.0.0_hotfix",
        ] {
            let order = compare_release_versions("3.0.0", later);
            assert_eq!(order, Ordering::Less, "{later}");
        }
    }

    #[test]
    fn different_spellings_of_a_release_are_equal() {
        for (left, right) in [
            ("v3.0.0", "3.0.0"),
            ("3.0.0~rc1", "3.0.0-rc.1"),
            ("3.0.0_rc1", "3.0.0RC1"),
            ("3.0.0a1", "3.0.0-alpha.1"),
            ("3.0.0b1", "3.0.0-beta.1"),
            ("3.0.0c1", "3.0.0-rc.1"),
            ("3.0.0-M1", "3.0.0-milestone.1"),
            ("3.0.0m1", "3.0.0-M1"),
            ("3_0_0", "3.0.0"),
        ] {
            let order = compare_release_versions(left, right);
            assert_eq!(order, Ordering::Equal, "{left} {right}");
        }
        for (lower, higher) in [("2.3.1", "v3.0.0"), ("v2.3.1", "3.0.0"), ("v", "2.3.1")] {
            let order = compare_release_versions(lower, higher);
            assert_eq!(order, Ordering::Less, "{lower} {higher}");
        }
    }

    #[test]
    fn the_release_order_is_total_and_transitive() {
        let versions = [
            "",
            "-",
            "v",
            "v3",
            "3",
            "3.0",
            "3.0.0",
            "v3.0.0",
            "3.0.0.",
            "3.0.0-rc.1",
            "3.0.0~rc1",
            "3.0.0_rc1",
            "3.0.0-RC.2",
            "3.0.0rc10",
            "3.0.0a",
            "3.0.0a1",
            "3.0.0a1b2",
            "3.0.0b1",
            "3.0.0-b1",
            "3.0.0c",
            "3.0.0c1",
            "3.0.0-c1",
            "3.0.0m",
            "3.0.0m1",
            "3.0.0-M1",
            "3.0.0-m.1",
            "3.0.0-milestone.1",
            "3.0.0-canary.1",
            "3.0.0-next.1",
            "3.0.0-alpha",
            "3.0.0-beta.1",
            "3.0.0-pre",
            "3.0.0-pre.1",
            "3.0.0-preview.1",
            "3.0.0-snapshot",
            "3.0.0-nightly.7",
            "3.0.0-dev",
            "3.0.0-hotfix",
            "3.0.0-1",
            "3.0.0+5",
            "3.0.1",
            "2.10.0",
            "2.3.1",
            "2.03.1",
            "2026.12.29",
            "2026-12-29-nightly",
            "pre",
            "pre3",
            "rc",
            "rc3",
            "beta",
            "stable",
            "unstable",
            "nightly-2026-12-29",
        ];
        for a in versions {
            assert_eq!(compare_release_versions(a, a), Ordering::Equal, "{a}");
            for b in versions {
                let order = compare_release_versions(a, b);
                assert_eq!(order, compare_release_versions(b, a).reverse(), "{a} {b}");
                for c in versions {
                    if order.is_le() && compare_release_versions(b, c).is_le() {
                        let expected = order.then(compare_release_versions(b, c));
                        assert_eq!(compare_release_versions(a, c), expected, "{a} {b} {c}");
                    }
                }
            }
        }
    }

    #[test]
    fn dates_and_names_have_the_same_order_as_packages() {
        let versions = [
            "",
            "2026.9.30",
            "2026.12.1",
            "2026.12",
            "2.3a",
            "2-3",
            "2.03",
            "beta",
            "gamma",
            "rc",
            "stable",
            "unstable",
            "version2.3",
        ];
        for left in versions {
            for right in versions {
                assert_eq!(
                    compare_release_versions(left, right),
                    compare_versions(left, right),
                    "{left} {right}"
                );
            }
        }
    }

    #[test]
    fn versions_are_ordered_like_in_nix() {
        for (lower, higher) in [
            ("2.9.0", "2.10.0"),
            ("1.0", "2.3"),
            ("2.1", "2.3"),
            ("2.3", "2.3.1"),
            ("2.3a", "2.3.1"),
            ("2.3pre1", "2.3"),
            ("2.3pre3", "2.3pre12"),
            ("2.3a", "2.3c"),
            ("2.3pre1", "2.3c"),
            ("2.3pre1", "2.3q"),
            ("2.3.1", "3.1"),
            ("1.0-rc1", "1.0-1"),
            ("3.0.0", "3.0.0-rc.1"),
            ("99999999999999999999998", "99999999999999999999999"),
        ] {
            assert_eq!(
                compare_versions(lower, higher),
                Ordering::Less,
                "{lower} {higher}"
            );
            assert_eq!(
                compare_versions(higher, lower),
                Ordering::Greater,
                "{higher} {lower}"
            );
        }
        for (left, right) in [("2.3", "2.3"), ("2.3", "2-3"), ("2.03", "2.3"), ("", "")] {
            assert_eq!(
                compare_versions(left, right),
                Ordering::Equal,
                "{left} {right}"
            );
        }
    }
}
