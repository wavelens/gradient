/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_wildcard::matches_pattern_with_only_star_wildcard;
use std::fmt;
use std::str::FromStr;

use crate::input::InputError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wildcard {
    patterns: Vec<String>,
}

impl Wildcard {
    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    pub fn parse_optional_patterns(patterns: &[String]) -> Result<Vec<String>, InputError> {
        if patterns.is_empty() {
            return Ok(Vec::new());
        }
        Ok(patterns.join(",").trim().parse::<Self>()?.patterns)
    }

    pub fn split(&self) -> SplitWildcard {
        let (excluded, included): (Vec<_>, Vec<_>) = self
            .patterns
            .iter()
            .partition(|pattern| pattern.starts_with('!'));
        SplitWildcard {
            included: included
                .into_iter()
                .map(|pattern| pattern_segments(pattern))
                .collect(),
            excluded: excluded
                .into_iter()
                .map(|pattern| unquote_segments(&pattern[1..]))
                .collect(),
        }
    }

    pub fn matches(&self, attr: &str) -> bool {
        self.split().matches(&OutputPathParts::new(attr))
    }

    pub fn missing_targets(&self, found: &[String], failed: &[String]) -> Vec<&str> {
        let is_exact = |pattern: &&str| {
            let segments = pattern_segments(pattern);
            segments.iter().all(|seg| matches!(seg, Seg::Lit(_)))
        };
        let paths = |attrs: &[String]| -> Vec<Vec<String>> {
            attrs.iter().map(|attr| unquote_segments(attr)).collect()
        };
        let (found, failed) = (paths(found), paths(failed));
        self.patterns
            .iter()
            .map(String::as_str)
            .filter(|pattern| !pattern.starts_with('!'))
            .filter(is_exact)
            .filter(|pattern| self.matches(pattern))
            .filter(|pattern| {
                let target = unquote_segments(pattern);
                let mut evaluated = found.iter().chain(&failed);
                !evaluated.any(|path| path.starts_with(&target))
                    && !failed.iter().any(|path| target.starts_with(path))
            })
            .collect()
    }
}

pub struct OutputPathParts(Vec<String>);

impl OutputPathParts {
    pub fn new(attr: &str) -> Self {
        Self(if attr.is_empty() {
            Vec::new()
        } else {
            unquote_segments(attr)
        })
    }
}

pub struct SplitWildcard {
    included: Vec<Vec<Seg>>,
    excluded: Vec<Vec<String>>,
}

impl SplitWildcard {
    pub fn matches(&self, path: &OutputPathParts) -> bool {
        let path = &path.0;
        !path.is_empty()
            && self.included.iter().any(|segs| segments_cover(segs, path))
            && !self.excluded.contains(path)
    }
}

enum Seg {
    Any,
    Deep,
    Glob(String),
    Lit(String),
}

pub fn segment_covers(pattern_segment: &str, name: &str) -> bool {
    covers(&segment(pattern_segment), name)
}

pub fn glob_matches(globs: &[String], name: &str) -> bool {
    let covers = |glob: &str| segment_covers(glob, name);
    if globs.iter().filter_map(|g| g.strip_prefix('!')).any(covers) {
        return false;
    }
    let mut included = globs.iter().filter(|g| !g.starts_with('!')).peekable();
    included.peek().is_none() || included.any(|g| covers(g))
}

fn segment(pattern_segment: &str) -> Seg {
    match pattern_segment {
        "*" => Seg::Any,
        "**" => Seg::Deep,
        seg if seg.contains('*') => Seg::Glob(seg.to_string()),
        seg => Seg::Lit(seg.to_string()),
    }
}

fn covers(seg: &Seg, name: &str) -> bool {
    match seg {
        Seg::Any | Seg::Deep => true,
        Seg::Glob(glob) => matches_pattern_with_only_star_wildcard(glob, name),
        Seg::Lit(lit) => lit == name,
    }
}

fn unquote_segments(path: &str) -> Vec<String> {
    split_segments(path)
        .into_iter()
        .map(|(seg, is_quoted)| {
            if is_quoted {
                seg.trim_matches('"').to_string()
            } else {
                seg
            }
        })
        .collect()
}

fn pattern_segments(body: &str) -> Vec<Seg> {
    let mut out: Vec<Seg> = Vec::new();

    for (seg, is_quoted) in split_segments(body) {
        let next = if is_quoted {
            Seg::Lit(seg.trim_matches('"').to_string())
        } else {
            segment(&seg)
        };

        if matches!(next, Seg::Deep) && matches!(out.last(), Some(Seg::Deep)) {
            continue;
        }

        out.push(next);
    }

    out
}

fn segments_cover(segs: &[Seg], path: &[String]) -> bool {
    let Some(last) = segs.last() else {
        return false;
    };

    let depth = if matches!(last, Seg::Deep) {
        path.len() == segs.len() || path.len() == segs.len() + 1
    } else {
        path.len() == segs.len()
    };

    depth && segs.iter().zip(path).all(|(seg, name)| covers(seg, name))
}

fn split_segments(pattern: &str) -> Vec<(String, bool)> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut seg_is_quoted = false;

    for ch in pattern.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                if in_quotes {
                    seg_is_quoted = true;
                }
                current.push(ch);
            }
            '.' if !in_quotes => {
                segments.push((std::mem::take(&mut current), seg_is_quoted));
                seg_is_quoted = false;
            }
            _ => current.push(ch),
        }
    }
    segments.push((current, seg_is_quoted));
    segments
}

fn validate_segments(path: &str) -> Result<(), InputError> {
    for (seg, is_quoted) in split_segments(path) {
        if is_quoted {
            let inner = seg.trim_matches('"');
            if matches!(inner, "*" | "**" | "#" | "!") {
                return Err(InputError::EvaluationWildcardBareSpecialChar);
            }
        } else if seg.starts_with('!') {
            return Err(InputError::EvaluationWildcardBareSpecialChar);
        } else if seg.contains('#') {
            return Err(InputError::EvaluationWildcardHashRemoved);
        }
    }
    Ok(())
}

fn validate_pattern(part: &str) -> Result<(), InputError> {
    if part.is_empty() {
        return Err(InputError::EvaluationWildcardEmpty);
    }
    if part.split_whitespace().count() > 1 {
        return Err(InputError::EvaluationWildcardInternalWhitespace);
    }

    let (is_exclusion, body) = match part.strip_prefix('!') {
        Some(b) => (true, b),
        None => (false, part),
    };

    if body.is_empty() {
        return Err(InputError::EvaluationWildcardBareSpecialChar);
    }

    if body.starts_with('.') {
        return Err(InputError::EvaluationWildcardStartsWithPeriod);
    }

    if is_exclusion {
        for (seg, is_quoted) in split_segments(body) {
            if !is_quoted && seg.contains('*') {
                return Err(InputError::EvaluationWildcardExclusionWildcard);
            }
        }
    }

    validate_segments(body)
}

impl FromStr for Wildcard {
    type Err = InputError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.trim() != s {
            return Err(InputError::EvaluationWildcardWhitespace);
        }
        if s.contains(",,") {
            return Err(InputError::EvaluationWildcardConsecutiveCommas);
        }

        let mut patterns = Vec::new();

        for part in s.split(',').map(|p| p.trim()) {
            validate_pattern(part)?;
            patterns.push(part.to_string());
        }

        Ok(Self { patterns })
    }
}

impl fmt::Display for Wildcard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.patterns.join(","))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_targets_are_exact_paths_that_were_not_found() {
        type Case<'a> = (&'a str, &'a [&'a str], &'a [&'a str], &'a [&'a str]);
        let cases: [Case<'_>; 9] = [
            (
                "packages.x.app,checks.x.test",
                &["packages.x.app"],
                &[],
                &["checks.x.test"],
            ),
            (
                "packages.x.*,packages.x.**,packages.x86_64-*.app",
                &[],
                &[],
                &[],
            ),
            (
                r#"my."python3.12".app"#,
                &[r#"my."python3.12".app"#],
                &[],
                &[],
            ),
            ("packages.x.app", &["packages.x.app.nested"], &[], &[]),
            (
                "packages.x.app",
                &["packages.x.app2"],
                &[],
                &["packages.x.app"],
            ),
            ("packages.x.app", &["packages.x"], &[], &["packages.x.app"]),
            ("packages.x.app", &[], &["packages.x.app"], &[]),
            ("packages.x.app", &[], &["packages.x"], &[]),
            ("packages.x.app,!packages.x.app", &[], &[], &[]),
        ];
        let owned = |attrs: &[&str]| -> Vec<String> { attrs.iter().map(|&a| a.into()).collect() };
        for (input, found, failed, expected) in cases {
            let wildcard: Wildcard = input.parse().unwrap();
            assert_eq!(
                wildcard.missing_targets(&owned(found), &owned(failed)),
                expected,
                "{input}"
            );
        }
    }

    #[test]
    fn patterns_round_trip_through_to_string() {
        let cases = [
            ("packages.**,checks.**", "packages.**,checks.**"),
            ("packages.**, checks.**", "packages.**,checks.**"),
            (r#"my."wild.card".is.*"#, r#"my."wild.card".is.*"#),
            (
                r#"packages.x86_64-*.*,!packages.x86_64-linux.broken,my."wild.card".**"#,
                r#"packages.x86_64-*.*,!packages.x86_64-linux.broken,my."wild.card".**"#,
            ),
        ];
        for (input, expected) in cases {
            let w: Wildcard = input.parse().unwrap();
            assert_eq!(w.to_string(), expected, "{input}");
        }
        assert_eq!(
            "packages.**, checks.**"
                .parse::<Wildcard>()
                .unwrap()
                .patterns(),
            &["packages.**", "checks.**"]
        );
        assert_eq!(
            r#"packages.**,!packages.x86_64-linux."broken.pkg""#
                .parse::<Wildcard>()
                .unwrap()
                .patterns()
                .len(),
            2
        );
    }

    #[test]
    fn parse_rejects_malformed_patterns() {
        let cases = [
            "my.*,!my.ignored.*",
            "packages.**,!packages.x86_64-linux.*",
            "packages.x86_64-linux.#",
            "packages.x86-*.#",
            "#",
            "!",
            "my.!ignored",
            "my.!*",
            r#"my."*".not.allowed.*"#,
            r##"my."#".something"##,
            r#"my."!".something"#,
            r#"packages.**,!my."*".foo"#,
            "",
        ];
        for input in cases {
            assert!(input.parse::<Wildcard>().is_err(), "{input}");
        }
    }

    #[test]
    fn parse_reports_the_failing_rule() {
        let cases = [
            (
                "packages.**,,checks.**",
                InputError::EvaluationWildcardConsecutiveCommas,
            ),
            (" packages.**", InputError::EvaluationWildcardWhitespace),
            ("packages.** ", InputError::EvaluationWildcardWhitespace),
            (
                "packages .**",
                InputError::EvaluationWildcardInternalWhitespace,
            ),
            (
                ".packages.**",
                InputError::EvaluationWildcardStartsWithPeriod,
            ),
            (
                "packages.**,!",
                InputError::EvaluationWildcardBareSpecialChar,
            ),
            (
                "packages.**,!.packages",
                InputError::EvaluationWildcardStartsWithPeriod,
            ),
            (
                "packages.x86_64-linux.#",
                InputError::EvaluationWildcardHashRemoved,
            ),
            (
                "packages.x86_64-linux.*#",
                InputError::EvaluationWildcardHashRemoved,
            ),
            (
                "packages.**,!packages.aarch64-*",
                InputError::EvaluationWildcardExclusionWildcard,
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(input.parse::<Wildcard>().unwrap_err(), expected, "{input}");
        }
    }
}

#[cfg(test)]
mod matches_tests {
    use super::*;

    fn m(pattern: &str, attr: &str) -> bool {
        pattern.parse::<Wildcard>().unwrap().matches(attr)
    }

    #[test]
    fn single_pattern_matching_follows_the_segment_rules() {
        let cases = [
            (
                "packages.x86_64-linux.hello",
                "packages.x86_64-linux.hello",
                true,
            ),
            (
                "packages.x86_64-linux.hello",
                "packages.x86_64-linux.world",
                false,
            ),
            (
                "packages.x86_64-linux.hello",
                "packages.x86_64-linux",
                false,
            ),
            ("my.*.test", "my.foo.test", true),
            ("my.*.test", "my.test", false),
            ("my.*.test", "my.foo.bar.test", false),
            (
                "packages.x86_64-linux.*",
                "packages.x86_64-linux.hello",
                true,
            ),
            (
                "packages.x86_64-linux.*",
                "packages.x86_64-linux.py.hello",
                false,
            ),
            ("packages.x86_64-linux.*", "packages.x86_64-linux", false),
            ("packages.*", "packages.x86_64-linux", true),
            ("packages.*", "packages", false),
            ("packages.*.*", "packages.x86_64-linux.hello", true),
            ("packages.*.*", "packages.x86_64-linux", false),
            ("packages.**", "packages.x86_64-linux", true),
            ("packages.**", "packages.x86_64-linux.hello", true),
            ("packages.**", "packages.x86_64-linux.py.hello", false),
            ("**.**", "packages.x86_64-linux", true),
            ("**", "hello", true),
            ("**", "packages.hello", true),
            ("**", "packages.x86_64-linux.hello", false),
            ("*", "hello", true),
            ("*", "packages.hello", false),
            ("*", "", false),
            ("packages.*", "", false),
        ];
        for (pattern, attr, expected) in cases {
            assert_eq!(m(pattern, attr), expected, "{pattern} vs {attr}");
        }
    }

    #[test]
    fn a_glob_segment_matches_within_its_own_level() {
        let cases = [
            (
                "packages.x86_64-*.hello",
                "packages.x86_64-linux.hello",
                true,
            ),
            (
                "packages.x86_64-*.hello",
                "packages.aarch64-linux.hello",
                false,
            ),
            (
                "packages.*-linux.hello",
                "packages.aarch64-linux.hello",
                true,
            ),
            ("packages.-*-.hello", "packages.-linux-.hello", true),
            ("packages.-*-.hello", "packages.-linux.hello", false),
            ("packages.x86*-*", "packages.x86_64-linux", true),
            (
                "packages.*.*-linux.*",
                "packages.foo.x86_64-linux.hello",
                true,
            ),
            (
                "packages.*.*-linux.*",
                "packages.foo.x86_64-linux.py.hello",
                false,
            ),
        ];
        for (pattern, attr, expected) in cases {
            assert_eq!(m(pattern, attr), expected, "{pattern} vs {attr}");
        }
        assert!(m("packages.**", "packages.x86_64-linux.hello"));
        assert!(!m("packages.*", "packages.x86_64-linux.hello"));
    }

    #[test]
    fn include_and_exclude_patterns_combine() {
        let any: Wildcard = "packages.**,checks.**".parse().unwrap();
        assert!(any.matches("packages.x86_64-linux.hello"));
        assert!(any.matches("checks.x86_64-linux.fmt"));
        assert!(!any.matches("devShells.x86_64-linux.default"));

        let excluding: Wildcard = "packages.**,!packages.x86_64-linux.broken".parse().unwrap();
        assert!(excluding.matches("packages.x86_64-linux.hello"));
        assert!(!excluding.matches("packages.x86_64-linux.broken"));
        assert!(excluding.matches("packages.aarch64-linux.broken"));
    }

    #[test]
    fn quoted_segments_compare_by_inner_content() {
        let cases = [
            (
                r#"packages.*."python3.12""#,
                r#"packages.x86_64-linux."python3.12""#,
                true,
            ),
            (
                r#"packages.*."python3.12""#,
                "packages.x86_64-linux.python3.12",
                false,
            ),
            (r#"my."wild.card".test"#, r#"my."wild.card".test"#, true),
            (r#"my."wild.card".test"#, "my.wild.card.test", false),
            ("packages.**", r#"packages."x86_64-linux".hello"#, true),
        ];
        for (pattern, attr, expected) in cases {
            assert_eq!(m(pattern, attr), expected, "{pattern} vs {attr}");
        }
    }

    #[test]
    fn glob_patterns_match_lists_and_wildcards() {
        assert!(glob_matches(&[], "main"));
        assert!(glob_matches(&[], "anything"));

        let globs = vec!["main".to_string()];
        assert!(glob_matches(&globs, "main"));
        assert!(!glob_matches(&globs, "develop"));

        let globs = vec!["main".to_string(), "release/*".to_string()];
        assert!(glob_matches(&globs, "main"));
        assert!(glob_matches(&globs, "release/1.0"));
        assert!(!glob_matches(&globs, "develop"));

        let feature = vec!["feature/*".to_string()];
        assert!(glob_matches(&feature, "feature/my-branch"));
        assert!(glob_matches(&feature, "feature/nested/branch"));
        assert!(!glob_matches(&feature, "bugfix/my-branch"));
        assert!(glob_matches(&["*".to_string()], "main"));
        assert!(glob_matches(&["*".to_string()], ""));
        assert!(glob_matches(&["**".to_string()], "a/b"));
        assert!(glob_matches(&["re*se/*.x".to_string()], "release/v1.x"));
        assert!(!glob_matches(&["re*se/*.x".to_string()], "release/v1.y"));
        assert!(glob_matches(&["*-hotfix".to_string()], "-hotfix"));
    }

    #[test]
    fn exclusion_patterns_skip_matching_names() {
        let all_but_main = vec!["!main".to_string()];
        assert!(!glob_matches(&all_but_main, "main"));
        assert!(glob_matches(&all_but_main, "develop"));
        assert!(glob_matches(&all_but_main, "feature/main"));

        let releases_without_rc = vec!["!release/*-rc*".to_string(), "release/*".to_string()];
        assert!(glob_matches(&releases_without_rc, "release/1.0"));
        assert!(!glob_matches(&releases_without_rc, "release/1.0-rc1"));
        assert!(!glob_matches(&releases_without_rc, "develop"));

        assert!(!glob_matches(&["*".to_string(), "!*".to_string()], "main"));
    }

    #[test]
    fn branch_glob_with_many_stars_finishes_quickly_and_does_not_match() {
        let pattern = vec!["*a*a*a*a*a*a*a*a*a*a*a*a*a*a*b".to_string()];
        assert!(!glob_matches(&pattern, &"a".repeat(60)));
    }
}
