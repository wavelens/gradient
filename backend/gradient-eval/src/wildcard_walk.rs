/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use crate::ipc::AttrError;
use anyhow::Result;
use gradient_wildcard::matches_pattern_with_only_star_wildcard;

const TIME_PER_ATTRIBUTE: Duration = Duration::from_millis(500);

pub trait WalkNode: Sized {
    fn child_names(&self) -> Result<Vec<String>>;
    fn child(&self, name: &str) -> Result<Option<Self>>;
    fn is_derivation(&self) -> Result<bool>;
    fn is_app(&self) -> Result<bool>;
    /// Opaque sets like NixOS options stay out of a `**` traversal.
    fn is_opaque(&self) -> Result<bool>;
}

pub fn is_leaf<N: WalkNode>(node: &N) -> Result<bool> {
    Ok(node.is_derivation()? || node.is_app()?)
}

pub fn collapse_deep(segs: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for seg in segs {
        if seg == "**" && out.last().is_some_and(|prev| prev == "**") {
            continue;
        }

        out.push(seg.clone());
    }

    out
}

pub fn parse_pattern(pat: &str) -> (bool, Vec<String>) {
    let (exclude, body) = match pat.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, pat),
    };

    let mut segs = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for c in body.chars() {
        match c {
            '"' => in_quotes = !in_quotes,
            '.' if !in_quotes => {
                segs.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }

    segs.push(cur);

    (exclude, segs)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shard {
    pub segments: Vec<String>,
    pub only: Option<Vec<String>>,
}

/// Discovery and shard planning are sharing one [`traverse`] through this sink.
/// The split-then-union invariant is holding by construction instead of by test.
enum Sink<'a> {
    Derivations {
        out: &'a mut BTreeSet<String>,
        evaluate: &'a mut dyn FnMut(String),
        deferred: Option<&'a mut Vec<Shard>>,
    },
    Shards(&'a mut Vec<Shard>),
}

impl Sink<'_> {
    fn emit_leaf(&mut self, path: Vec<String>) {
        match self {
            Sink::Derivations { out, evaluate, .. } => {
                let attr = segments_to_pattern(&path);
                if out.insert(attr.clone()) {
                    evaluate(attr);
                }
            }
            Sink::Shards(out) => out.push(Shard {
                segments: path,
                only: None,
            }),
        }
    }

    fn shards_mut(&mut self) -> Option<&mut Vec<Shard>> {
        match self {
            Sink::Derivations { deferred, .. } => deferred.as_deref_mut(),
            Sink::Shards(shards) => Some(shards),
        }
    }
}

#[derive(Clone, Copy)]
struct WalkTimeLimit<'a> {
    ends_at: Instant,
    now: &'a dyn Fn() -> Instant,
}

struct WalkState<'a> {
    sink: Sink<'a>,
    diags: &'a mut Vec<AttrError>,
    excludes: &'a [Vec<String>],
    only: Option<&'a [String]>,
    time_limit: Option<WalkTimeLimit<'a>>,
}

impl WalkState<'_> {
    fn emit_leaf(&mut self, path: Vec<String>) {
        self.sink.emit_leaf(path);
        if let Some(limit) = &mut self.time_limit {
            limit.ends_at += TIME_PER_ATTRIBUTE;
        }
    }

    fn return_shard_if_timed_out(
        &mut self,
        path: &[String],
        wildcard: &str,
        rest: &[String],
        names: &[String],
        below_matched_wildcard: bool,
    ) -> bool {
        (!below_matched_wildcard || segments_keep_pattern_meaning(path))
            && self
                .time_limit
                .is_some_and(|limit| (limit.now)() >= limit.ends_at)
            && self.add_shard_to_output(path, wildcard, rest, names)
    }

    fn move_names_to_shard(
        &mut self,
        path: &[String],
        wildcard: &str,
        rest: &[String],
        names: &[String],
        below_matched_wildcard: bool,
    ) -> bool {
        let self_evaluate_limit = self.only.map_or(0, <[String]>::len);
        let moves = matches!(self.sink, Sink::Shards(_))
            || below_matched_wildcard
                && names.len() > self_evaluate_limit
                && segments_keep_pattern_meaning(path);
        moves && self.add_shard_to_output(path, wildcard, rest, names)
    }

    fn add_shard_to_output(
        &mut self,
        path: &[String],
        wildcard: &str,
        rest: &[String],
        names: &[String],
    ) -> bool {
        let Some(shards) = self.sink.shards_mut() else {
            return false;
        };

        if !names.is_empty() {
            let mut segments = path.to_vec();
            segments.push(wildcard.to_owned());
            segments.extend_from_slice(rest);
            shards.push(Shard {
                segments,
                only: Some(names.to_vec()),
            });
        }

        true
    }

    fn is_path_excluded(&self, parent: &[String], name: &str) -> bool {
        self.excludes.iter().any(|exclude| {
            exclude
                .split_last()
                .is_some_and(|(last, above)| last == name && above == parent)
        })
    }

    fn wildcard_children<N: WalkNode>(
        &mut self,
        node: &N,
        path: &[String],
        rest: &[String],
        glob: Option<&str>,
        below_matched_wildcard: bool,
    ) -> Vec<String> {
        let only = self.only.filter(|_| !below_matched_wildcard);
        let mut names = self.tolerate(node.child_names(), path);
        names.retain(|n| {
            glob.is_none_or(|glob| matches_pattern_with_only_star_wildcard(glob, n))
                && only.is_none_or(|only| only.contains(n))
                && !(rest.is_empty() && self.is_path_excluded(path, n))
        });

        names
    }

    fn tolerate<T: Default>(&mut self, res: Result<T>, path: &[String]) -> T {
        self.attempt(res, path).unwrap_or_default()
    }

    fn attempt<T>(&mut self, res: Result<T>, path: &[String]) -> Option<T> {
        res.map_err(|e| {
            self.diags.push(AttrError {
                attr: segments_to_pattern(path),
                message: format!("{e:#}"),
            })
        })
        .ok()
    }
}

enum Seg<'a> {
    Any,
    Deep,
    Glob(&'a str),
    Literal,
}

fn segment(seg: &str) -> Seg<'_> {
    match seg {
        "*" => Seg::Any,
        "**" => Seg::Deep,
        s if s.contains('*') => Seg::Glob(s),
        _ => Seg::Literal,
    }
}

fn traverse<N: WalkNode>(
    node: &N,
    path: &[String],
    segs: &[String],
    below_matched_wildcard: bool,
    state: &mut WalkState<'_>,
) {
    let Some((seg, rest)) = segs.split_first() else {
        if matches!(state.sink, Sink::Shards(_)) || state.tolerate(is_leaf(node), path) {
            state.emit_leaf(path.to_vec());
        }
        return;
    };

    match segment(seg) {
        Seg::Literal => {
            if rest.is_empty() && state.is_path_excluded(path, seg) {
                return;
            }

            let mut p = path.to_vec();
            p.push(seg.clone());
            if let Some(child) = state.tolerate(node.child(seg), &p) {
                traverse(&child, &p, rest, below_matched_wildcard, state);
            }
        }
        Seg::Any => level(
            node,
            path,
            rest,
            Pattern { seg, glob: None },
            below_matched_wildcard,
            state,
        ),
        Seg::Glob(glob) => level(
            node,
            path,
            rest,
            Pattern {
                seg,
                glob: Some(glob),
            },
            below_matched_wildcard,
            state,
        ),
        Seg::Deep => nested(node, path, seg, rest, below_matched_wildcard, state),
    }
}

struct Pattern<'a> {
    seg: &'a str,
    glob: Option<&'a str>,
}

fn level<N: WalkNode>(
    node: &N,
    path: &[String],
    rest: &[String],
    pattern: Pattern<'_>,
    below_matched_wildcard: bool,
    state: &mut WalkState<'_>,
) {
    let Pattern { seg, glob } = pattern;
    let names = state.wildcard_children(node, path, rest, glob, below_matched_wildcard);
    if state.move_names_to_shard(path, seg, rest, &names, below_matched_wildcard) {
        return;
    }

    for (at, name) in names.iter().enumerate() {
        if at > 0
            && state.return_shard_if_timed_out(
                path,
                seg,
                rest,
                &names[at..],
                below_matched_wildcard,
            )
        {
            return;
        }
        let mut p = path.to_vec();
        p.push(name.clone());
        let Some(child) = state.tolerate(node.child(name), &p) else {
            continue;
        };

        if rest.is_empty() {
            if state.tolerate(is_leaf(&child), &p) {
                state.emit_leaf(p);
            }
        } else {
            traverse(&child, &p, rest, true, state);
        }
    }
}

/// `**`: a name at this level and a nested set below it at the end of a pattern.
fn nested<N: WalkNode>(
    node: &N,
    path: &[String],
    seg: &str,
    rest: &[String],
    below_matched_wildcard: bool,
    state: &mut WalkState<'_>,
) {
    let names = state.wildcard_children(node, path, rest, None, below_matched_wildcard);
    if state.move_names_to_shard(path, seg, rest, &names, below_matched_wildcard) {
        return;
    }

    for (at, name) in names.iter().enumerate() {
        if at > 0
            && state.return_shard_if_timed_out(
                path,
                seg,
                rest,
                &names[at..],
                below_matched_wildcard,
            )
        {
            return;
        }
        let mut p = path.to_vec();
        p.push(name.clone());
        let Some(child) = state.tolerate(node.child(name), &p) else {
            continue;
        };

        if rest.is_empty() {
            let Some(leaf) = state.attempt(is_leaf(&child), &p) else {
                continue;
            };
            if leaf {
                state.emit_leaf(p);
            } else if state.tolerate(child.is_opaque(), &p) {
                continue;
            } else {
                let members = Pattern {
                    seg: "*",
                    glob: None,
                };
                level(&child, &p, rest, members, true, state);
            }
        } else if is_opaque_set(&child, &p, state) {
            continue;
        } else {
            traverse(&child, &p, rest, true, state);
        }
    }
}

fn is_opaque_set<N: WalkNode>(child: &N, path: &[String], state: &mut WalkState<'_>) -> bool {
    state
        .attempt(child.is_opaque(), path)
        .is_none_or(|opaque| opaque)
}

pub fn discover<N: WalkNode>(
    root: &N,
    includes: &[Vec<String>],
    excludes: &[Vec<String>],
) -> (Vec<String>, Vec<AttrError>) {
    discover_within(root, includes, excludes, None)
}

pub fn discover_within<N: WalkNode>(
    root: &N,
    includes: &[Vec<String>],
    excludes: &[Vec<String>],
    only: Option<&[String]>,
) -> (Vec<String>, Vec<AttrError>) {
    collect_derivations(root, includes, excludes, only, None, None, &mut |_| {})
}

pub fn discover_split<N: WalkNode>(
    root: &N,
    includes: &[Vec<String>],
    excludes: &[Vec<String>],
    only: Option<&[String]>,
    evaluate: &mut dyn FnMut(String),
) -> (Vec<String>, Vec<Shard>, Vec<AttrError>) {
    let mut deferred = Vec::new();
    let time_limit = only.map(|_| WalkTimeLimit {
        ends_at: Instant::now() + TIME_PER_ATTRIBUTE,
        now: &Instant::now,
    });
    let (out, diags) = collect_derivations(
        root,
        includes,
        excludes,
        only,
        Some(&mut deferred),
        time_limit,
        evaluate,
    );

    (out, deferred, diags)
}

fn collect_derivations<N: WalkNode>(
    root: &N,
    includes: &[Vec<String>],
    excludes: &[Vec<String>],
    only: Option<&[String]>,
    mut deferred: Option<&mut Vec<Shard>>,
    time_limit: Option<WalkTimeLimit<'_>>,
    evaluate: &mut dyn FnMut(String),
) -> (Vec<String>, Vec<AttrError>) {
    let mut out = BTreeSet::new();
    let mut diags = Vec::new();
    for inc in includes {
        let segs = collapse_deep(inc);
        traverse(
            root,
            &[],
            &segs,
            false,
            &mut WalkState {
                sink: Sink::Derivations {
                    out: &mut out,
                    evaluate,
                    deferred: deferred.as_deref_mut(),
                },
                diags: &mut diags,
                excludes,
                only,
                time_limit,
            },
        );
    }

    diags.sort();
    diags.dedup();

    (out.into_iter().collect(), diags)
}

pub fn parse_patterns(wildcards: &[String]) -> (Vec<Vec<String>>, Vec<Vec<String>>) {
    let mut includes = Vec::new();
    let mut excludes = Vec::new();
    for w in wildcards {
        let (exclude, segs) = parse_pattern(w);
        if exclude {
            excludes.push(segs)
        } else {
            includes.push(segs)
        }
    }

    (includes, excludes)
}

pub fn build_wildcard_read_predicate(wildcards: &[String]) -> impl Fn(&[String]) -> bool + use<> {
    let (mut includes, excludes) = parse_patterns(wildcards);
    for include in &mut includes {
        *include = collapse_deep(include);
    }
    move |attribute_path| {
        includes
            .iter()
            .any(|include| segments_read_path(include, attribute_path, 0, &excludes))
    }
}

fn segments_read_path(
    segs: &[String],
    path: &[String],
    depth: usize,
    excludes: &[Vec<String>],
) -> bool {
    let Some(name) = path.get(depth) else {
        return true;
    };
    let Some((seg, rest)) = segs.split_first() else {
        return false;
    };
    let matches = match segment(seg) {
        Seg::Any | Seg::Deep => true,
        Seg::Glob(glob) => matches_pattern_with_only_star_wildcard(glob, name),
        Seg::Literal => seg == name,
    };
    if !matches {
        return false;
    }

    let depth = depth + 1;
    let is_excluded = |depth: usize| excludes.iter().any(|exclude| *exclude == path[..depth]);
    if !rest.is_empty() {
        return segments_read_path(rest, path, depth, excludes);
    }
    let last_depth = match segment(seg) {
        Seg::Deep => depth + 1,
        _ => depth,
    };
    path.len() <= last_depth && !(depth..=path.len()).any(is_excluded)
}

pub fn plan_shards<N: WalkNode>(
    root: &N,
    includes: &[Vec<String>],
    excludes: &[Vec<String>],
) -> (Vec<Shard>, Vec<AttrError>) {
    let mut shards = Vec::new();
    let mut diags = Vec::new();
    for inc in includes {
        let segs = collapse_deep(inc);
        traverse(
            root,
            &[],
            &segs,
            false,
            &mut WalkState {
                sink: Sink::Shards(&mut shards),
                diags: &mut diags,
                excludes,
                only: None,
                time_limit: None,
            },
        );
    }
    diags.sort();
    diags.dedup();

    (shards, diags)
}

fn segments_keep_pattern_meaning(path: &[String]) -> bool {
    !path.first().is_some_and(|first| first.starts_with('!'))
        && !path.iter().any(|segment| segment.contains(['*', '"']))
}

pub fn segments_to_pattern(segs: &[String]) -> String {
    segs.iter()
        .map(|s| {
            if s.contains('.') || s.contains('"') {
                format!("\"{s}\"")
            } else {
                s.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use proptest::sample::select;
    use std::collections::BTreeMap;

    #[derive(Clone, Debug, Default)]
    struct StubNode {
        derivation: bool,
        app: bool,
        opaque: bool,
        throws: bool,
        type_set: bool,
        children: BTreeMap<String, StubNode>,
        forced: std::cell::Cell<usize>,
    }

    impl StubNode {
        fn drv() -> Self {
            StubNode {
                derivation: true,
                ..Default::default()
            }
        }

        fn app() -> Self {
            StubNode {
                app: true,
                opaque: true,
                ..Default::default()
            }
        }

        fn set(children: Vec<(&str, StubNode)>) -> Self {
            StubNode {
                children: children
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
                ..Default::default()
            }
        }

        fn opaque(children: Vec<(&str, StubNode)>) -> Self {
            StubNode {
                opaque: true,
                ..StubNode::set(children)
            }
        }

        /// A NixOS-like configuration: `type` is a set, so `is_derivation` cannot read it.
        fn config(children: Vec<(&str, StubNode)>) -> Self {
            StubNode {
                type_set: true,
                opaque: true,
                ..StubNode::set(children)
            }
        }

        fn throwing() -> Self {
            StubNode {
                throws: true,
                ..Default::default()
            }
        }

        fn force(&self) -> Result<()> {
            self.forced.set(self.forced.get() + 1);
            if self.throws {
                anyhow::bail!("boom");
            }
            Ok(())
        }
    }

    impl WalkNode for &StubNode {
        fn child_names(&self) -> Result<Vec<String>> {
            self.force()?;
            Ok(self.children.keys().cloned().collect())
        }

        fn child(&self, name: &str) -> Result<Option<Self>> {
            Ok(self.children.get(name))
        }

        fn is_derivation(&self) -> Result<bool> {
            if self.type_set {
                anyhow::bail!("'x.type' is not a string but a set");
            }
            self.force()?;
            Ok(self.derivation)
        }

        fn is_app(&self) -> Result<bool> {
            self.force()?;
            Ok(self.app)
        }

        fn is_opaque(&self) -> Result<bool> {
            if self.is_derivation()? {
                return Ok(false);
            }
            self.force()?;
            Ok(self.opaque)
        }
    }

    fn tree() -> StubNode {
        StubNode::set(vec![
            (
                "packages",
                StubNode::set(vec![
                    (
                        "x86_64-linux",
                        StubNode::set(vec![
                            ("hello", StubNode::drv()),
                            ("cowsay", StubNode::drv()),
                            ("nested", StubNode::set(vec![("inner", StubNode::drv())])),
                        ]),
                    ),
                    (
                        "aarch64-linux",
                        StubNode::set(vec![("hello", StubNode::drv())]),
                    ),
                ]),
            ),
            (
                "checks",
                StubNode::set(vec![(
                    "x86_64-linux",
                    StubNode::set(vec![("test", StubNode::drv())]),
                )]),
            ),
            (
                "apps",
                StubNode::set(vec![(
                    "x86_64-linux",
                    StubNode::set(vec![
                        ("curl", StubNode::app()),
                        ("option", StubNode::opaque(vec![])),
                    ]),
                )]),
            ),
        ])
    }

    fn segs(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_pattern_exclude() {
        assert_eq!(
            parse_pattern("!packages.x86_64-linux.broken"),
            (true, segs(&["packages", "x86_64-linux", "broken"]))
        );
    }

    #[test]
    fn parse_pattern_include_wildcard() {
        assert_eq!(
            parse_pattern("packages.*"),
            (false, segs(&["packages", "*"]))
        );
    }

    #[test]
    fn parse_pattern_quoted_segment() {
        assert_eq!(
            parse_pattern(r#"packages.x86_64-linux."python3.12".*"#),
            (
                false,
                segs(&["packages", "x86_64-linux", "python3.12", "*"])
            )
        );
        assert_eq!(parse_pattern(r#"!a."b.c""#), (true, segs(&["a", "b.c"])));
    }

    #[test]
    fn collapse_consecutive_deep_segments() {
        assert_eq!(
            collapse_deep(&segs(&["packages", "**", "**"])),
            segs(&["packages", "**"])
        );
    }

    #[test]
    fn discover_deep_star_terminal_adds_a_nested_set() {
        let root = tree();
        let got = discover(&&root, &[segs(&["packages", "**"])], &[]).0;
        assert_eq!(
            got,
            vec![
                "packages.aarch64-linux.hello",
                "packages.x86_64-linux.cowsay",
                "packages.x86_64-linux.hello",
            ]
        );
    }

    #[test]
    fn discover_star_terminal_keeps_the_level() {
        let root = tree();
        let got = discover(&&root, &[segs(&["packages", "x86_64-linux", "*"])], &[]).0;
        assert_eq!(
            got,
            vec![
                "packages.x86_64-linux.cowsay",
                "packages.x86_64-linux.hello"
            ]
        );
    }

    #[test]
    fn discover_quotes_a_dotted_name_for_the_lookup_and_the_exclude() {
        let root = StubNode::set(vec![(
            "packages",
            StubNode::set(vec![
                ("0.0.10.in-addr.arpa", StubNode::drv()),
                ("mgmt.example.org", StubNode::drv()),
                ("template", StubNode::drv()),
            ]),
        )]);
        let excludes = [
            segs(&["packages", "template"]),
            segs(&["packages", "mgmt.example.org"]),
        ];

        let got = discover(&&root, &[segs(&["packages", "**"])], &excludes).0;

        assert_eq!(got, vec![r#"packages."0.0.10.in-addr.arpa""#]);
        assert_eq!(
            parse_pattern(&got[0]),
            (false, segs(&["packages", "0.0.10.in-addr.arpa"]))
        );
    }

    #[test]
    fn discover_literal() {
        let root = tree();
        let got = discover(&&root, &[segs(&["packages", "x86_64-linux", "hello"])], &[]).0;
        assert_eq!(got, vec!["packages.x86_64-linux.hello"]);
    }

    #[test]
    fn discover_with_exclude() {
        let root = tree();
        let got = discover(
            &&root,
            &[segs(&["packages", "**"])],
            &[segs(&["packages", "aarch64-linux", "hello"])],
        )
        .0;
        assert_eq!(
            got,
            vec![
                "packages.x86_64-linux.cowsay",
                "packages.x86_64-linux.hello"
            ]
        );
    }

    #[test]
    fn an_excluded_attribute_is_never_evaluated() {
        let root = StubNode::set(vec![(
            "packages",
            StubNode::set(vec![
                ("hello", StubNode::drv()),
                ("broken", StubNode::throwing()),
                (
                    "nested",
                    StubNode::set(vec![
                        ("inner", StubNode::drv()),
                        ("broken", StubNode::throwing()),
                    ]),
                ),
            ]),
        )]);
        let excludes = [
            segs(&["packages", "broken"]),
            segs(&["packages", "nested", "broken"]),
        ];

        for (pattern, expected) in [
            (vec!["packages", "*"], vec!["packages.hello"]),
            (
                vec!["packages", "**"],
                vec!["packages.hello", "packages.nested.inner"],
            ),
            (vec!["packages", "broken"], vec![]),
        ] {
            let (got, errors) = discover(&&root, &[segs(&pattern)], &excludes);

            assert_eq!(got, expected, "{pattern:?}");
            assert!(errors.is_empty(), "{pattern:?}: {errors:?}");
        }
        assert_eq!(root.children["packages"].children["broken"].forced.get(), 0);
    }

    #[test]
    fn a_plan_leaves_excluded_attributes_out() {
        let root = tree();
        let excludes = [segs(&["packages", "x86_64-linux", "hello"])];

        let (got, _) = plan_shards(
            &&root,
            &[segs(&["packages", "x86_64-linux", "*"])],
            &excludes,
        );

        assert_eq!(
            got,
            vec![restricted(
                &["packages", "x86_64-linux", "*"],
                &["cowsay", "nested"]
            )]
        );
    }

    #[test]
    fn discover_checks_star() {
        let root = tree();
        let got = discover(&&root, &[segs(&["checks", "**"])], &[]).0;
        assert_eq!(got, vec!["checks.x86_64-linux.test"]);
    }

    #[test]
    fn discover_partial_glob_selects_names() {
        let root = tree();
        let got = discover(&&root, &[segs(&["packages", "x86_64-*", "*"])], &[]).0;
        assert_eq!(
            got,
            vec![
                "packages.x86_64-linux.cowsay",
                "packages.x86_64-linux.hello"
            ]
        );

        let got = discover(&&root, &[segs(&["packages", "aarch64-*", "*"])], &[]).0;
        assert_eq!(got, vec!["packages.aarch64-linux.hello"]);
    }

    #[test]
    fn discover_star_non_last_recurses() {
        let root = StubNode::set(vec![(
            "top",
            StubNode::set(vec![
                ("x", StubNode::set(vec![("leaf", StubNode::drv())])),
                ("y", StubNode::set(vec![("leaf", StubNode::drv())])),
            ]),
        )]);
        let got = discover(&&root, &[segs(&["top", "*", "leaf"])], &[]).0;
        assert_eq!(got, vec!["top.x.leaf", "top.y.leaf"]);
    }

    #[test]
    fn discover_star_terminal_stays_at_the_level() {
        let root = StubNode::set(vec![(
            "top",
            StubNode::set(vec![
                ("a", StubNode::drv()),
                ("nested", StubNode::set(vec![("inner", StubNode::drv())])),
            ]),
        )]);
        let got = discover(&&root, &[segs(&["top", "*"])], &[]).0;
        assert_eq!(got, vec!["top.a"]);
    }

    #[test]
    fn discover_star_non_last_descends_into_any_set() {
        let root = StubNode::set(vec![(
            "packages",
            StubNode::set(vec![
                ("sysA", StubNode::opaque(vec![("hello", StubNode::drv())])),
                ("sysB", StubNode::set(vec![("hello", StubNode::drv())])),
            ]),
        )]);
        let got = discover(&&root, &[segs(&["packages", "*", "hello"])], &[]).0;
        assert_eq!(got, vec!["packages.sysA.hello", "packages.sysB.hello"]);
    }

    #[test]
    fn a_star_matching_a_nixos_configuration_descends_into_it() {
        let root = StubNode::set(vec![(
            "nixosConfigurations",
            StubNode::set(vec![(
                "airbert",
                StubNode::config(vec![(
                    "config",
                    StubNode::set(vec![("toplevel", StubNode::drv())]),
                )]),
            )]),
        )]);
        let (got, errors) = discover(
            &&root,
            &[segs(&["nixosConfigurations", "*", "config", "toplevel"])],
            &[],
        );
        assert_eq!(got, vec!["nixosConfigurations.airbert.config.toplevel"]);
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn every_app_is_a_leaf_and_a_typed_set_is_not() {
        let root = StubNode::set(vec![(
            "apps",
            StubNode::set(vec![(
                "x86_64-linux",
                StubNode::set(vec![
                    ("curl", StubNode::app()),
                    ("plain", StubNode::app()),
                    ("option", StubNode::opaque(vec![])),
                ]),
            )]),
        )]);
        let expected = vec![
            "apps.x86_64-linux.curl".to_owned(),
            "apps.x86_64-linux.plain".to_owned(),
        ];
        let (found, errors) = discover(&&root, &[segs(&["apps", "x86_64-linux", "*"])], &[]);
        assert_eq!(found, expected);
        assert!(errors.is_empty());

        let deep = discover(&&root, &[segs(&["apps", "**"])], &[]).0;
        assert_eq!(deep, expected);
    }

    #[test]
    fn discover_trailing_star_stops_at_opaque() {
        let root = StubNode::set(vec![(
            "top",
            StubNode::set(vec![
                ("realset", StubNode::set(vec![("a", StubNode::drv())])),
                ("optset", StubNode::opaque(vec![("b", StubNode::drv())])),
            ]),
        )]);
        let got = discover(&&root, &[segs(&["top", "**"])], &[]).0;
        assert_eq!(got, vec!["top.realset.a"]);
    }

    #[test]
    fn discover_trailing_star_emits_derivation_child() {
        let root = StubNode::set(vec![("top", StubNode::set(vec![("d", StubNode::drv())]))]);
        let got = discover(&&root, &[segs(&["top", "**"])], &[]).0;
        assert_eq!(got, vec!["top.d"]);
    }

    #[test]
    fn a_thrown_attr_leaves_a_sibling_with_its_derivation() {
        let root = StubNode::set(vec![("ok", StubNode::drv()), ("bad", StubNode::throwing())]);
        let (got, errors) = discover(&&root, &[segs(&["*"])], &[]);
        assert_eq!(got, vec!["ok"], "sibling still discovered");
        assert_eq!(errors.len(), 1, "one dedup'd diagnostic: {errors:?}");
        assert_eq!(errors[0].attr, "bad");
        assert!(errors[0].message.contains("boom"), "{errors:?}");
    }

    #[test]
    fn a_failing_member_is_forced_once() {
        for pattern in [vec!["**"], vec!["**", "config"]] {
            let root = StubNode::set(vec![("ok", StubNode::drv()), ("bad", StubNode::throwing())]);

            let (_, errors) = discover(&&root, &[segs(&pattern)], &[]);

            assert_eq!(root.children["bad"].forced.get(), 1, "{pattern:?}");
            assert_eq!(errors.len(), 1, "{pattern:?}: {errors:?}");
        }
    }

    #[test]
    fn a_diagnostic_with_the_full_dotted_path() {
        let root = StubNode::set(vec![(
            "packages",
            StubNode::set(vec![(
                "x86_64-linux",
                StubNode::set(vec![
                    ("hello", StubNode::drv()),
                    ("broken", StubNode::throwing()),
                ]),
            )]),
        )]);
        let (got, errors) = discover(&&root, &[segs(&["packages", "x86_64-linux", "*"])], &[]);
        assert_eq!(got, vec!["packages.x86_64-linux.hello"]);
        assert!(
            errors
                .iter()
                .any(|e| e.attr == "packages.x86_64-linux.broken"),
            "path is the full dotted attr path: {errors:?}"
        );
    }

    fn calls_until_all_attributes_are_evaluated(
        root: &StubNode,
        pattern: &[&str],
        names: &[&str],
        time_per_evaluation: Duration,
    ) -> Vec<Vec<String>> {
        let clock = std::cell::Cell::new(Instant::now());
        let mut queue = vec![restricted(pattern, names)];
        let mut calls = Vec::new();
        while let Some(shard) = queue.pop() {
            let mut evaluated = Vec::new();
            collect_derivations(
                &root,
                std::slice::from_ref(&shard.segments),
                &[],
                shard.only.as_deref(),
                Some(&mut queue),
                Some(WalkTimeLimit {
                    ends_at: clock.get() + TIME_PER_ATTRIBUTE,
                    now: &|| clock.get(),
                }),
                &mut |attr| {
                    clock.set(clock.get() + time_per_evaluation);
                    evaluated.push(attr);
                },
            );
            calls.push(evaluated);
        }
        calls
    }

    #[test]
    fn a_time_limit_makes_no_attribute_evaluated_twice() {
        let root = StubNode::set(vec![("jobs", two_systems(&["a", "b", "c"]))]);
        let calls = calls_until_all_attributes_are_evaluated(
            &root,
            &["jobs", "checks", "*", "*"],
            &["sysA", "sysB"],
            TIME_PER_ATTRIBUTE * 3,
        );

        assert_eq!(calls.iter().flatten().count(), 6);
        assert!(calls.iter().all(|call| call.len() <= 1), "{calls:?}");
        for system in root.children["jobs"].children["checks"].children.values() {
            for attribute in system.children.values() {
                assert_eq!(attribute.forced.get(), 1);
            }
        }
    }

    #[test]
    fn a_call_of_fast_attributes_evaluates_all_of_them() {
        let calls = calls_until_all_attributes_are_evaluated(
            &two_systems(&["a", "b"]),
            &["checks", "*", "*"],
            &["sysA", "sysB"],
            TIME_PER_ATTRIBUTE * 2 / 5,
        );
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].len(), 4);
    }

    #[test]
    fn overlapping_patterns_evaluate_an_attribute_once() {
        let mut evaluated = Vec::new();
        let (attrs, _, _) = discover_split(
            &&two_systems(&["a"]),
            &[segs(&["checks", "*", "a"]), segs(&["checks", "sysA", "a"])],
            &[],
            None,
            &mut |attr| evaluated.push(attr),
        );
        assert_eq!(attrs, ["checks.sysA.a", "checks.sysB.a"]);
        assert_eq!(evaluated, attrs);
    }

    fn shards(root: &StubNode, pattern: &[&str]) -> Vec<Shard> {
        plan_shards(&root, &[segs(pattern)], &[]).0
    }

    fn residual(parts: &[&str]) -> Shard {
        Shard {
            segments: segs(parts),
            only: None,
        }
    }

    fn restricted(parts: &[&str], names: &[&str]) -> Shard {
        Shard {
            segments: segs(parts),
            only: Some(segs(names)),
        }
    }

    fn past_time_limit() -> WalkTimeLimit<'static> {
        WalkTimeLimit {
            ends_at: Instant::now() - Duration::from_secs(3600),
            now: &Instant::now,
        }
    }

    fn assert_split_equivalent(
        root: &StubNode,
        pattern: &[&str],
        excludes: &[Vec<String>],
        names_per_call: usize,
        timed_out: bool,
    ) {
        let original = discover(&root, &[segs(pattern)], excludes);

        let mut union = Vec::new();
        let (mut queue, mut errors) = plan_shards(&root, &[segs(pattern)], excludes);
        while let Some(shard) = queue.pop() {
            assert_eq!(
                parse_pattern(&segments_to_pattern(&shard.segments)),
                (false, shard.segments.clone())
            );
            let names = shard.only.clone().unwrap_or_default();
            let batches: Vec<Option<&[String]>> = match shard.only {
                Some(_) => names.chunks(names_per_call).map(Some).collect(),
                None => vec![None],
            };
            for only in batches {
                let (attrs, diags) = collect_derivations(
                    &root,
                    std::slice::from_ref(&shard.segments),
                    excludes,
                    only,
                    Some(&mut queue),
                    timed_out.then(past_time_limit),
                    &mut |_| {},
                );
                errors.extend(diags);
                union.extend(attrs);
            }
        }
        union.sort();
        union.dedup();
        errors.sort();
        errors.dedup();

        assert_eq!(
            (union, errors),
            original,
            "split of {pattern:?} must match one-pass discover"
        );
    }

    struct NodeWithRecordedReads<'a> {
        node: &'a StubNode,
        path: Vec<String>,
        reads: &'a std::cell::RefCell<BTreeSet<Vec<String>>>,
    }

    impl<'a> NodeWithRecordedReads<'a> {
        fn read(&self) -> &'a StubNode {
            self.reads.borrow_mut().insert(self.path.clone());
            self.node
        }
    }

    impl WalkNode for NodeWithRecordedReads<'_> {
        fn child_names(&self) -> Result<Vec<String>> {
            self.read().child_names()
        }

        fn child(&self, name: &str) -> Result<Option<Self>> {
            let child = self.read().child(name)?;
            Ok(child.map(|node| Self {
                node,
                path: [self.path.clone(), vec![name.to_owned()]].concat(),
                reads: self.reads,
            }))
        }

        fn is_derivation(&self) -> Result<bool> {
            self.read().is_derivation()
        }

        fn is_app(&self) -> Result<bool> {
            self.read().is_app()
        }

        fn is_opaque(&self) -> Result<bool> {
            self.read().is_opaque()
        }
    }

    #[test]
    fn patterns_read_matching_attributes_and_their_parents() {
        for (wildcards, path, expected) in [
            (vec!["packages.*.*"], vec![], true),
            (vec!["packages.*.*"], vec!["packages"], true),
            (
                vec!["packages.*.*"],
                vec!["packages", "x86_64-linux", "a"],
                true,
            ),
            (
                vec!["packages.*.*"],
                vec!["packages", "x86_64-linux", "a", "b"],
                false,
            ),
            (vec!["packages.*.*"], vec!["checks"], false),
            (
                vec!["packages.*-linux.a*"],
                vec!["packages", "x86_64-linux", "ab"],
                true,
            ),
            (
                vec!["packages.*-linux.a*"],
                vec!["packages", "x86_64-linux", "b"],
                false,
            ),
            (
                vec!["packages.**"],
                vec!["packages", "x86_64-linux", "a"],
                true,
            ),
            (
                vec!["packages.**"],
                vec!["packages", "x86_64-linux", "a", "b"],
                false,
            ),
            (
                vec!["packages.*.*", "!packages.x.a"],
                vec!["packages", "x", "a"],
                false,
            ),
            (
                vec!["packages.*.*", "!packages.x.a"],
                vec!["packages", "x", "b"],
                true,
            ),
            (
                vec!["packages.*.*", "!packages.x"],
                vec!["packages", "x", "b"],
                true,
            ),
            (
                vec!["checks.*", "packages.\"a.b\""],
                vec!["packages", "a.b"],
                true,
            ),
            (vec!["!packages.*"], vec![], false),
        ] {
            let text: Vec<String> = wildcards.iter().map(|w| (*w).to_owned()).collect();
            assert_eq!(
                build_wildcard_read_predicate(&text)(&segs(&path)),
                expected,
                "{wildcards:?} {path:?}"
            );
        }
    }

    fn random_attrset_tree_strategy() -> impl Strategy<Value = StubNode> {
        let leaf = prop_oneof![
            Just(StubNode::drv()),
            Just(StubNode::app()),
            Just(StubNode::throwing()),
        ];
        leaf.prop_recursive(4, 60, 7, |child| {
            let name = select(vec![
                "a", "b", "ab", "x.y", "q\"r", "s*t", "!n", "", "c", "d",
            ]);
            let children = proptest::collection::vec((name, child), 0..8);
            (children, 0..12).prop_map(|(children, kind)| match kind {
                0 => StubNode::opaque(children),
                1 => StubNode::config(children),
                _ => StubNode::set(children),
            })
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            failure_persistence: None,
            cases: 2_000,
            ..ProptestConfig::default()
        })]

        #[test]
        fn split_discovery_of_random_sets_matches_one_pass_discovery(
            root in random_attrset_tree_strategy(),
            pattern in proptest::collection::vec(
                select(vec!["*", "*", "*", "**", "a*", "*b", "a", "b", "x.y"]),
                1..5,
            ),
            excludes in proptest::collection::vec(
                proptest::collection::vec(select(vec!["a", "b", "ab", "x.y"]), 1..4),
                0..3,
            ),
            names_per_call in 1..5_usize,
            timed_out in any::<bool>(),
        ) {
            let excludes: Vec<Vec<String>> = excludes.iter().map(|e| segs(e)).collect();
            assert_split_equivalent(
                &root,
                &pattern,
                &excludes,
                names_per_call,
                timed_out,
            );

            let reads = std::cell::RefCell::default();
            let node = NodeWithRecordedReads { node: &root, path: Vec::new(), reads: &reads };
            discover(&node, &[segs(&pattern)], &excludes);
            let wildcards: Vec<String> = std::iter::once(segments_to_pattern(&segs(&pattern)))
                .chain(excludes.iter().map(|e| format!("!{}", segments_to_pattern(e))))
                .collect();
            let is_read = build_wildcard_read_predicate(&wildcards);
            for path in reads.into_inner() {
                prop_assert!(is_read(&path), "{wildcards:?} {path:?}");
            }
        }
    }

    #[test]
    fn plan_trailing_star_restricts_the_pattern_to_each_child_name() {
        let root = tree();
        assert_eq!(
            shards(&root, &["packages", "**"]),
            vec![restricted(
                &["packages", "**"],
                &["aarch64-linux", "x86_64-linux"]
            )]
        );
    }

    #[test]
    fn plan_trailing_wildcard_forces_no_child() {
        let root = StubNode::set(vec![(
            "hydraJobs",
            StubNode::set(vec![
                ("a", StubNode::throwing()),
                ("b", StubNode::throwing()),
            ]),
        )]);
        for wildcard in ["*", "**"] {
            let (got, errors) = plan_shards(&&root, &[segs(&["hydraJobs", wildcard])], &[]);
            assert_eq!(got, vec![restricted(&["hydraJobs", wildcard], &["a", "b"])]);
            assert!(errors.is_empty(), "no child was forced: {errors:?}");
        }
    }

    #[test]
    fn restricted_shards_match_one_pass_discovery() {
        let root = StubNode::set(vec![(
            "jobs",
            StubNode::set(vec![
                ("drv", StubNode::drv()),
                ("set", StubNode::set(vec![("inner", StubNode::drv())])),
                ("opt", StubNode::opaque(vec![("hidden", StubNode::drv())])),
                ("bad", StubNode::throwing()),
            ]),
        )]);
        assert_split_equivalent(&root, &["jobs", "*"], &[], 1, false);
        assert_split_equivalent(&root, &["jobs", "**"], &[], 1, false);
        assert_split_equivalent(&root, &["**"], &[], 1, false);
    }

    #[test]
    fn split_discovery_defers_each_nested_set_under_a_trailing_deep_star() {
        let root = tree();
        let (attrs, deferred, _) = discover_split(
            &&root,
            &[segs(&["packages", "**"])],
            &[],
            Some(&segs(&["x86_64-linux"])),
            &mut |_| {},
        );
        assert!(
            attrs.is_empty(),
            "no grandchild is forced inline: {attrs:?}"
        );
        assert_eq!(
            deferred,
            vec![restricted(
                &["packages", "x86_64-linux", "*"],
                &["cowsay", "hello", "nested"]
            )]
        );

        let (attrs, deferred, _) = discover_split(
            &&root,
            &[segs(&["packages", "x86_64-linux", "**"])],
            &[],
            None,
            &mut |_| {},
        );
        assert_eq!(
            attrs,
            vec![
                "packages.x86_64-linux.cowsay",
                "packages.x86_64-linux.hello"
            ]
        );
        assert_eq!(
            deferred,
            vec![restricted(
                &["packages", "x86_64-linux", "nested", "*"],
                &["inner"]
            )]
        );

        let (attrs, deferred, _) = discover_split(
            &&root,
            &[segs(&["packages", "x86_64-linux", "*"])],
            &[],
            None,
            &mut |_| {},
        );
        assert_eq!(
            attrs,
            vec![
                "packages.x86_64-linux.cowsay",
                "packages.x86_64-linux.hello"
            ]
        );
        assert!(
            deferred.is_empty(),
            "a `*` stays at its level, so no nested set: {deferred:?}"
        );
    }

    fn two_systems(leaves: &[&str]) -> StubNode {
        let system = || StubNode::set(leaves.iter().map(|leaf| (*leaf, StubNode::drv())).collect());
        StubNode::set(vec![(
            "checks",
            StubNode::set(vec![("sysA", system()), ("sysB", system())]),
        )])
    }

    #[test]
    fn split_discovery_returns_a_nested_wildcard_set_larger_than_its_batch() {
        let root = two_systems(&["a", "b", "c"]);
        for (wildcard, inner) in [("*", "*"), ("*", "**"), ("**", "*"), ("sys*", "*")] {
            let (attrs, deferred, _) = discover_split(
                &&root,
                &[segs(&["checks", wildcard, inner])],
                &[],
                Some(&segs(&["sysA"])),
                &mut |_| {},
            );

            assert!(attrs.is_empty(), "{wildcard}.{inner}: {attrs:?}");
            assert_eq!(
                deferred,
                vec![restricted(&["checks", "sysA", inner], &["a", "b", "c"])],
                "{wildcard}.{inner}"
            );
        }
    }

    #[test]
    fn split_discovery_evaluates_nested_sets_up_to_its_batch_size() {
        let root = two_systems(&["a", "b"]);
        for pattern in [["checks", "*", "*"], ["checks", "*", "**"]] {
            let (attrs, deferred, _) = discover_split(
                &&root,
                &[segs(&pattern)],
                &[],
                Some(&segs(&["sysA", "sysB"])),
                &mut |_| {},
            );

            assert_eq!(
                attrs,
                [
                    "checks.sysA.a",
                    "checks.sysA.b",
                    "checks.sysB.a",
                    "checks.sysB.b"
                ]
            );
            assert!(deferred.is_empty(), "{pattern:?}: {deferred:?}");
        }
    }

    #[test]
    fn a_returned_set_keeps_the_rest_of_the_pattern_and_the_exclusions() {
        let host = || StubNode::set(vec![("build", StubNode::drv())]);
        let root = StubNode::set(vec![(
            "sites",
            StubNode::set(vec![(
                "north.example",
                StubNode::set(vec![(
                    "hosts",
                    StubNode::set(vec![("one", host()), ("two", host())]),
                )]),
            )]),
        )]);

        let (_, deferred, _) = discover_split(
            &&root,
            &[segs(&["sites", "*", "hosts", "*", "build"])],
            &[],
            Some(&segs(&["north.example"])),
            &mut |_| {},
        );
        assert_eq!(
            deferred,
            vec![restricted(
                &["sites", "north.example", "hosts", "*", "build"],
                &["one", "two"]
            )]
        );

        let (_, deferred, _) = discover_split(
            &&two_systems(&["a", "b", "c"]),
            &[segs(&["checks", "*", "*"])],
            &[segs(&["checks", "sysA", "b"])],
            Some(&segs(&["sysA"])),
            &mut |_| {},
        );
        assert_eq!(
            deferred,
            vec![restricted(&["checks", "sysA", "*"], &["a", "c"])]
        );
    }

    #[test]
    fn a_walk_returns_the_names_left_at_its_timeout() {
        let walk_until_timeout = |set: &str, wildcard: &str| {
            let members = || StubNode::set(vec![("a", StubNode::drv()), ("b", StubNode::drv())]);
            let sets = StubNode::set(vec![(set, members()), ("sysB", members())]);
            let mut deferred = Vec::new();
            let (attrs, _) = collect_derivations(
                &&StubNode::set(vec![("checks", sets)]),
                &[segs(&["checks", wildcard, "*"])],
                &[],
                Some(&segs(&[set, "sysB"])),
                Some(&mut deferred),
                Some(past_time_limit()),
                &mut |_| {},
            );
            (attrs.len(), deferred)
        };

        for wildcard in ["*", "**"] {
            let names_left = restricted(&["checks", wildcard, "*"], &["sysB"]);
            assert_eq!(
                walk_until_timeout("sysA", wildcard),
                (
                    1,
                    vec![
                        restricted(&["checks", "sysA", "*"], &["b"]),
                        names_left.clone()
                    ]
                )
            );
            assert_eq!(
                walk_until_timeout("no*pattern", wildcard),
                (2, vec![names_left])
            );
        }
    }

    #[test]
    fn a_set_whose_path_is_no_pattern_is_evaluated_in_its_call() {
        for name in ["with*star", "with\"quote"] {
            let root = StubNode::set(vec![(
                "jobs",
                StubNode::set(vec![(
                    name,
                    StubNode::set(vec![("a", StubNode::drv()), ("b", StubNode::drv())]),
                )]),
            )]);
            for inner in ["*", "**"] {
                let (attrs, deferred, _) = discover_split(
                    &&root,
                    &[segs(&["jobs", "*", inner])],
                    &[],
                    Some(&segs(&[name])),
                    &mut |_| {},
                );

                assert_eq!(attrs.len(), 2, "{name} {inner}");
                assert!(deferred.is_empty(), "{name} {inner}: {deferred:?}");
            }
        }
        assert!(!segments_keep_pattern_meaning(&segs(&["!jobs", "a"])));
        assert!(segments_keep_pattern_meaning(&segs(&["jobs", "!a.b"])));
    }

    #[test]
    fn split_discovery_of_several_wildcards_matches_one_pass_discovery() {
        let mut root = tree();
        let checks = root.children.get_mut("checks").expect("checks");
        checks.children.insert(
            "aarch64-linux".into(),
            StubNode::set(vec![
                ("bad", StubNode::throwing()),
                ("good", StubNode::drv()),
                ("other", StubNode::drv()),
            ]),
        );
        checks
            .children
            .insert("broken-system".into(), StubNode::throwing());

        for pattern in [
            &["checks", "*", "*"][..],
            &["packages", "*", "**"],
            &["packages", "**", "*"],
            &["packages", "*-linux", "*"],
            &["packages", "*", "nested", "*"],
            &["*", "*", "*"],
            &["*", "x86_64-linux", "*"],
            &["*", "*", "**"],
        ] {
            assert_split_equivalent(&root, pattern, &[], 1, false);
        }
    }

    #[test]
    fn plan_non_trailing_wildcard_restricts_the_pattern_to_each_child_name() {
        let root = tree();
        for wildcard in ["*", "*-linux", "**"] {
            assert_eq!(
                shards(&root, &["packages", wildcard, "hello"]),
                vec![restricted(
                    &["packages", wildcard, "hello"],
                    &["aarch64-linux", "x86_64-linux"]
                )]
            );
            assert_split_equivalent(&root, &["packages", wildcard, "hello"], &[], 1, false);
        }
    }

    #[test]
    fn plan_star_terminal_restricts_the_pattern_to_each_child_name() {
        let root = tree();
        assert_eq!(
            shards(&root, &["packages", "x86_64-linux", "*"]),
            vec![restricted(
                &["packages", "x86_64-linux", "*"],
                &["cowsay", "hello", "nested"]
            )]
        );
        assert_split_equivalent(&root, &["packages", "x86_64-linux", "*"], &[], 1, false);
    }

    #[test]
    fn plan_literal_pattern_passes_through() {
        let root = tree();
        assert_eq!(
            shards(&root, &["packages", "x86_64-linux", "hello"]),
            vec![residual(&["packages", "x86_64-linux", "hello"])]
        );
    }

    #[test]
    fn plan_missing_prefix_yields_no_shards() {
        let root = tree();
        assert!(shards(&root, &["nope", "*"]).is_empty());
    }

    #[test]
    fn plan_star_keeps_every_set_under_a_wildcard() {
        let root = StubNode::set(vec![(
            "packages",
            StubNode::set(vec![
                ("sysA", StubNode::opaque(vec![("hello", StubNode::drv())])),
                ("sysB", StubNode::set(vec![("hello", StubNode::drv())])),
            ]),
        )]);
        assert_eq!(
            shards(&root, &["packages", "*", "hello"]),
            vec![restricted(&["packages", "*", "hello"], &["sysA", "sysB"])]
        );
        assert_split_equivalent(&root, &["packages", "*", "hello"], &[], 1, false);
        assert_split_equivalent(&root, &["packages", "**"], &[], 1, false);
    }

    #[test]
    fn plan_top_level_wildcard_shards_by_category() {
        let root = tree();
        assert_split_equivalent(&root, &["**"], &[], 1, false);
    }

    #[test]
    fn plan_multiple_includes_concatenate() {
        let root = tree();
        let got = plan_shards(
            &&root,
            &[segs(&["packages", "**"]), segs(&["checks", "**"])],
            &[],
        )
        .0;
        assert_eq!(
            got,
            vec![
                restricted(&["packages", "**"], &["aarch64-linux", "x86_64-linux"]),
                restricted(&["checks", "**"], &["x86_64-linux"]),
            ]
        );
    }

    #[test]
    fn segments_to_pattern_quotes_dotted_segments_only() {
        assert_eq!(
            segments_to_pattern(&segs(&["packages", "x86_64-linux", "*"])),
            "packages.x86_64-linux.*"
        );
        assert_eq!(segments_to_pattern(&segs(&["packages", "*"])), "packages.*");
        assert_eq!(
            segments_to_pattern(&segs(&["packages", "**"])),
            "packages.**"
        );
        assert_eq!(
            segments_to_pattern(&segs(&["packages", "x86_64-*"])),
            "packages.x86_64-*"
        );
        let dotted = segs(&["packages", "x86_64-linux", "python3.12"]);
        let rendered = segments_to_pattern(&dotted);
        assert_eq!(rendered, r#"packages.x86_64-linux."python3.12""#);
        assert_eq!(parse_pattern(&rendered).1, dotted);
    }
}

#[cfg(test)]
mod property_tests {
    use super::*;
    use proptest::prelude::*;

    fn nonempty_attribute_path_segments_strategy_without_double_quote_or_leading_exclamation_mark()
    -> impl Strategy<Value = Vec<String>> {
        (
            "([a-z0-9_.*-][a-z0-9_.*!-]{0,5})?",
            proptest::collection::vec("[a-z0-9_.*!-]{0,6}", 0..5),
        )
            .prop_map(|(first, rest)| std::iter::once(first).chain(rest).collect())
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn collapse_deep_wildcards_is_idempotent_and_leaves_no_adjacent_deep_wildcards(
            segs in proptest::collection::vec(prop_oneof![Just("**"), Just("*"), Just("a")], 0..10)
        ) {
            let segs: Vec<String> = segs.into_iter().map(str::to_owned).collect();
            let collapsed = collapse_deep(&segs);
            prop_assert_eq!(collapse_deep(&collapsed), collapsed.clone());
            prop_assert!(!collapsed.windows(2).any(|pair| pair[0] == "**" && pair[1] == "**"));
        }

        #[test]
        fn segments_to_pattern_and_parse_pattern_round_trip_preserves_segments(
            segs in nonempty_attribute_path_segments_strategy_without_double_quote_or_leading_exclamation_mark()
        ) {
            prop_assert_eq!(parse_pattern(&segments_to_pattern(&segs)), (false, segs));
        }
    }
}
