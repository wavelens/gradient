/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use futures::StreamExt as _;
use gradient_wire::traits::InputProgressSink;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::Arc;

use super::lock::{FlakeLock, GITHUB_HOST, LockedRef};
use super::resolver::{ResolvedRev, RevisionResolver};

const MAX_CONCURRENT_INPUTS: usize = 4;
const MAX_INPUTS_PER_UPDATE: usize = 500;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InputName(pub String);

impl From<&str> for InputName {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

impl From<String> for InputName {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl std::fmt::Display for InputName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BumpedInput {
    pub name: String,
    pub old_rev: Option<String>,
    pub new_rev: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEdit {
    pub path: PathBuf,
    pub contents: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Patch {
    pub edits: Vec<FileEdit>,
    pub bumped: Vec<BumpedInput>,
}

pub trait ResolveProgress: Send + Sync {
    fn queued(&self, inputs: &[String]);

    fn started(&self, index: usize) -> Arc<dyn InputProgressSink>;

    fn finished(&self, index: usize, resolved: bool);

    fn input_skipped(&self, input: &str, reason: &anyhow::Error);
}

#[async_trait]
pub trait PatchGenerator: Send + Sync {
    async fn produce(
        &self,
        flake_lock_bytes: &[u8],
        tracked: &[InputName],
        progress: &dyn ResolveProgress,
    ) -> Result<Option<Patch>>;
}

struct Target {
    input: String,
    matched_wildcard: bool,
    node_name: String,
    reference: LockedRef,
    old_rev: Option<String>,
}

#[derive(Debug)]
pub struct FlakeLockGenerator<R: RevisionResolver> {
    resolver: R,
}

impl<R: RevisionResolver> FlakeLockGenerator<R> {
    pub fn new(resolver: R) -> Self {
        Self { resolver }
    }

    async fn resolve_all(
        &self,
        targets: &[Target],
        progress: &dyn ResolveProgress,
    ) -> Vec<Result<ResolvedRev>> {
        let resolutions: Vec<_> = targets
            .iter()
            .enumerate()
            .map(|(index, target)| self.resolve_one(index, target, progress))
            .collect();
        futures::stream::iter(resolutions)
            .buffered(MAX_CONCURRENT_INPUTS)
            .collect()
            .await
    }

    async fn resolve_one(
        &self,
        index: usize,
        target: &Target,
        progress: &dyn ResolveProgress,
    ) -> Result<ResolvedRev> {
        let resolved = self
            .resolver
            .resolve(&target.reference, progress.started(index))
            .await;
        progress.finished(index, resolved.is_ok());
        resolved.with_context(|| format!("resolve newest revision for input `{}`", target.input))
    }
}

#[async_trait]
impl<R: RevisionResolver> PatchGenerator for FlakeLockGenerator<R> {
    async fn produce(
        &self,
        flake_lock_bytes: &[u8],
        tracked: &[InputName],
        progress: &dyn ResolveProgress,
    ) -> Result<Option<Patch>> {
        let mut lock = FlakeLock::parse(flake_lock_bytes)?;

        let targets = targets(&lock, tracked, &mut |input, reason| {
            progress.input_skipped(input, &reason);
        })?;
        let names: Vec<String> = targets.iter().map(|t| t.input.clone()).collect();
        progress.queued(&names);
        let resolutions = self.resolve_all(&targets, progress).await;

        let every_input_failed = resolutions.iter().all(Result::is_err);
        let mut bumped = Vec::new();
        for (target, resolved) in targets.into_iter().zip(resolutions) {
            match resolved {
                Ok(resolved) => bumped.extend(bump(&mut lock, target, resolved)?),
                Err(reason) if target.matched_wildcard && !every_input_failed => {
                    progress.input_skipped(&target.input, &reason);
                }
                Err(reason) => return Err(reason),
            }
        }

        if bumped.is_empty() {
            return Ok(None);
        }

        let contents = lock.to_bytes()?;

        Ok(Some(Patch {
            edits: vec![FileEdit {
                path: PathBuf::from("flake.lock"),
                contents,
            }],
            bumped,
        }))
    }
}

pub fn check_each_tracked_input_is_a_remote_direct_input(
    flake_lock_bytes: &[u8],
    tracked: &[InputName],
) -> Result<()> {
    targets(
        &FlakeLock::parse(flake_lock_bytes)?,
        tracked,
        &mut |_, _| {},
    )
    .map(drop)
}

pub fn select_supported_inputs(
    flake_lock_bytes: &[u8],
    wildcards: &[InputName],
    mut input_skipped: impl FnMut(&str, anyhow::Error),
) -> Result<Vec<String>> {
    let targets = targets(
        &FlakeLock::parse(flake_lock_bytes)?,
        wildcards,
        &mut input_skipped,
    )?;
    Ok(targets.into_iter().map(|target| target.input).collect())
}

fn targets(
    lock: &FlakeLock,
    tracked: &[InputName],
    input_skipped: &mut dyn FnMut(&str, anyhow::Error),
) -> Result<Vec<Target>> {
    let declared = lock.root_input_names();
    let mut seen = std::collections::BTreeSet::new();
    let mut targets = Vec::with_capacity(tracked.len());
    for input in tracked {
        let matched_wildcard = gradient_util::glob::is_pattern(&input.0);
        let names: Vec<String> = if matched_wildcard {
            declared
                .iter()
                .filter(|d| gradient_wildcard::candidate_matches_wildcard_pattern(&input.0, d))
                .cloned()
                .collect()
        } else {
            vec![input.0.clone()]
        };
        for name in names {
            let keep_pinned_commit = matched_wildcard && lock.input_is_pinned(&name);
            if keep_pinned_commit || !seen.insert(name.clone()) {
                continue;
            }
            match target(lock, name.clone(), matched_wildcard) {
                Ok(target) => targets.push(target),
                Err(reason) if matched_wildcard => input_skipped(&name, reason),
                Err(reason) => return Err(reason),
            }
            ensure!(
                targets.len() <= MAX_INPUTS_PER_UPDATE,
                "The wildcards match more than {MAX_INPUTS_PER_UPDATE} flake inputs."
            );
        }
    }
    Ok(targets)
}

fn target(lock: &FlakeLock, input: String, matched_wildcard: bool) -> Result<Target> {
    let node_name = lock
        .input_node_name(&input)
        .with_context(|| format!("tracked input `{input}` is not a direct flake input"))?
        .to_owned();
    let node = lock
        .nodes
        .get(&node_name)
        .with_context(|| format!("lock node `{node_name}` missing for input `{input}`"))?;
    ensure!(
        !lock.input_is_pinned(&input),
        "`flake.nix` pins the input `{input}` to a commit."
    );
    let original = node
        .original
        .as_ref()
        .with_context(|| format!("read `original` of input `{input}`"))?;
    gradient_types::fetch_source_allowlist_and_request_validation::ValidatedFetchTreeInputAttributes::check(original)
        .with_context(|| {
            format!("The `original` reference for input `{input}` doesn't point to a remote source")
        })?;
    let reference = LockedRef::from_map(original)
        .and_then(|reference| {
            check_input_update_supported(&reference, original).map(|()| reference)
        })
        .with_context(|| format!("read `original` of input `{input}`"))?;
    let old_rev = node.locked_rev().map(str::to_owned);
    Ok(Target {
        input,
        matched_wildcard,
        node_name,
        reference,
        old_rev,
    })
}

fn check_input_update_supported(
    reference: &LockedRef,
    original: &Map<String, Value>,
) -> Result<()> {
    match reference {
        LockedRef::Sourcehut { .. } => {
            bail!("The updater doesn't support flake inputs of the type `sourcehut`.")
        }
        LockedRef::Github {
            host: Some(host), ..
        } if host != GITHUB_HOST => {
            bail!("the updater doesn't support GitHub inputs on {host} yet")
        }
        LockedRef::Git { .. } => {
            for option in ["lfs", "exportIgnore", "verifyCommit"] {
                ensure!(
                    original
                        .get(option)
                        .is_none_or(|value| *value == Value::Bool(false)),
                    "The updater doesn't support the option `{option}` of Git inputs."
                );
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn bump(
    lock: &mut FlakeLock,
    target: Target,
    resolved: ResolvedRev,
) -> Result<Option<BumpedInput>> {
    let Target {
        input,
        node_name,
        reference,
        old_rev,
        matched_wildcard: _,
    } = target;
    if old_rev.as_deref() == Some(resolved.rev.as_str()) {
        return Ok(None);
    }

    let node = lock
        .nodes
        .get_mut(&node_name)
        .with_context(|| format!("lock node `{node_name}` missing for input `{input}`"))?;
    let mut locked = node.original.clone().unwrap_or_default();
    locked.insert("rev".into(), Value::from(resolved.rev.clone()));
    locked.insert("narHash".into(), Value::from(resolved.nar_hash));
    locked.insert("lastModified".into(), Value::from(resolved.last_modified));

    match resolved.ref_.filter(|_| reference.locked_keeps_ref()) {
        Some(r) => locked.insert("ref".into(), Value::from(r)),
        None => locked.remove("ref"),
    };
    locked.sort_keys();
    node.locked = Some(locked);

    Ok(Some(BumpedInput {
        name: input,
        old_rev,
        new_rev: resolved.rev,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_util::sync::Mutex;
    use std::collections::HashMap;
    use std::path::Path;

    struct FakeResolver(HashMap<String, ResolvedRev>);

    #[async_trait]
    impl RevisionResolver for FakeResolver {
        async fn resolve(
            &self,
            reference: &LockedRef,
            _: Arc<dyn InputProgressSink>,
        ) -> Result<ResolvedRev> {
            let key = match reference {
                LockedRef::Github { repo, .. } => repo.clone(),
                LockedRef::Git { url, .. } => url.clone(),
                _ => anyhow::bail!("unexpected ref in test"),
            };
            self.0.get(&key).cloned().context("no canned resolution")
        }
    }

    struct NoTransfer;

    impl InputProgressSink for NoTransfer {
        fn transfer(&self, _: u64, _: Option<u64>) {}
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Queued(Vec<String>),
        Skipped(String, String),
        Started(usize),
        Finished(usize, bool),
    }

    #[derive(Default)]
    struct RecordedProgress(Mutex<Vec<Event>>);

    impl ResolveProgress for RecordedProgress {
        fn queued(&self, inputs: &[String]) {
            self.0.lock().push(Event::Queued(inputs.to_vec()));
        }

        fn started(&self, index: usize) -> Arc<dyn InputProgressSink> {
            self.0.lock().push(Event::Started(index));
            Arc::new(NoTransfer)
        }

        fn finished(&self, index: usize, resolved: bool) {
            self.0.lock().push(Event::Finished(index, resolved));
        }

        fn input_skipped(&self, input: &str, reason: &anyhow::Error) {
            self.0
                .lock()
                .push(Event::Skipped(input.to_owned(), format!("{reason:#}")));
        }
    }

    fn github_node(repo: &str) -> String {
        format!(
            r#"{{
      "locked": {{ "lastModified": 1700000000, "narHash": "sha256-OLD0000000000000000000000000000000000000000=", "owner": "o", "repo": "{repo}", "rev": "1111111111111111111111111111111111111111", "type": "github" }},
      "original": {{ "owner": "o", "repo": "{repo}", "type": "github" }}
    }}"#
        )
    }

    fn write_github_inputs(dir: &Path, repos: &[&str]) {
        let nodes: Vec<String> = repos
            .iter()
            .map(|r| format!("\"{r}\": {}", github_node(r)))
            .collect();
        let root: Vec<String> = repos.iter().map(|r| format!("\"{r}\": \"{r}\"")).collect();
        let lock = format!(
            r#"{{ "nodes": {{ {}, "root": {{ "inputs": {{ {} }} }} }}, "root": "root", "version": 7 }}"#,
            nodes.join(", "),
            root.join(", ")
        );
        std::fs::write(dir.join("flake.lock"), lock).unwrap();
    }

    fn resolved_at(rev: &str) -> ResolvedRev {
        ResolvedRev {
            rev: rev.into(),
            ref_: None,
            nar_hash: "sha256-NEW0000000000000000000000000000000000000000=".into(),
            last_modified: 1800000000,
        }
    }

    #[tokio::test]
    async fn every_target_reports_its_start_and_outcome() {
        let dir = tempfile::tempdir().unwrap();
        write_github_inputs(dir.path(), &["nixpkgs", "nixpkgs-lib", "flake-utils"]);
        let lockgen = FlakeLockGenerator::new(FakeResolver(HashMap::from([
            (
                "nixpkgs".into(),
                resolved_at("2222222222222222222222222222222222222222"),
            ),
            (
                "nixpkgs-lib".into(),
                resolved_at("3333333333333333333333333333333333333333"),
            ),
        ])));
        let progress = RecordedProgress::default();

        let err = lockgen
            .produce(
                &std::fs::read(dir.path().join("flake.lock")).unwrap(),
                &["flake-utils".into(), "nixpkgs*".into()],
                &progress,
            )
            .await
            .unwrap_err();

        assert!(format!("{err:#}").contains("input `flake-utils`"));
        let events = progress.0.lock();
        let Event::Queued(order) = &events[0] else {
            panic!("{events:?}");
        };
        let mut sorted = order.clone();
        sorted.sort();
        assert_eq!(sorted, ["flake-utils", "nixpkgs", "nixpkgs-lib"]);
        for (index, name) in order.iter().enumerate() {
            let outcome = Event::Finished(index, name != "flake-utils");
            let started = events.iter().position(|e| *e == Event::Started(index));
            let finished = events.iter().position(|e| *e == outcome);
            assert!(started.unwrap() < finished.unwrap(), "{events:?}");
        }
        assert_eq!(events.len(), 1 + 2 * order.len());
    }

    struct BarrierResolver(tokio::sync::Barrier);

    #[async_trait]
    impl RevisionResolver for BarrierResolver {
        async fn resolve(
            &self,
            _: &LockedRef,
            _: Arc<dyn InputProgressSink>,
        ) -> Result<ResolvedRev> {
            self.0.wait().await;
            Ok(resolved_at("1111111111111111111111111111111111111111"))
        }
    }

    #[tokio::test]
    async fn an_input_pinned_to_a_commit_keeps_it() {
        let lock = serde_json::json!({
            "nodes": {
                "dep": {
                    "locked": { "narHash": "sha256-OLD", "owner": "o", "repo": "dep", "rev": "1".repeat(40), "type": "github" },
                    "original": { "owner": "o", "repo": "dep", "rev": "1".repeat(40), "type": "github" }
                },
                "root": { "inputs": { "dep": "dep" } }
            },
            "root": "root",
            "version": 7
        })
        .to_string();
        let generator = FlakeLockGenerator::new(FakeResolver(HashMap::new()));
        let progress = RecordedProgress::default();

        let unchanged = generator
            .produce(lock.as_bytes(), &["*".into()], &progress)
            .await
            .unwrap();
        assert!(unchanged.is_none());
        let refused = generator
            .produce(lock.as_bytes(), &["dep".into()], &progress)
            .await
            .unwrap_err();
        assert!(format!("{refused:#}").contains("pins the input `dep` to a commit"));
    }

    #[tokio::test]
    async fn resolves_inputs_concurrently() {
        let dir = tempfile::tempdir().unwrap();
        write_github_inputs(dir.path(), &["a", "b"]);
        let lockgen = FlakeLockGenerator::new(BarrierResolver(tokio::sync::Barrier::new(2)));

        let produced = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            lockgen.produce(
                &std::fs::read(dir.path().join("flake.lock")).unwrap(),
                &["*".into()],
                &RecordedProgress::default(),
            ),
        )
        .await;

        assert!(produced.unwrap().unwrap().is_none());
    }

    fn write_fixture(dir: &Path, rev: &str) {
        let lock = format!(
            r#"{{
  "nodes": {{
    "nixpkgs": {{
      "locked": {{
        "lastModified": 1700000000,
        "narHash": "sha256-OLD0000000000000000000000000000000000000000=",
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "{rev}",
        "type": "github"
      }},
      "original": {{
        "owner": "NixOS",
        "ref": "nixos-unstable",
        "repo": "nixpkgs",
        "type": "github"
      }}
    }},
    "root": {{ "inputs": {{ "nixpkgs": "nixpkgs" }} }}
  }},
  "root": "root",
  "version": 7
}}
"#
        );
        std::fs::write(dir.join("flake.lock"), lock).unwrap();
    }

    #[tokio::test]
    async fn bumps_changed_input() {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(dir.path(), "1111111111111111111111111111111111111111");

        let resolved = ResolvedRev {
            rev: "2222222222222222222222222222222222222222".into(),
            ref_: Some("nixos-unstable".into()),
            nar_hash: "sha256-NEW0000000000000000000000000000000000000000=".into(),
            last_modified: 1800000000,
        };
        let lockgen =
            FlakeLockGenerator::new(FakeResolver(HashMap::from([("nixpkgs".into(), resolved)])));

        let patch = lockgen
            .produce(
                &std::fs::read(dir.path().join("flake.lock")).unwrap(),
                &["nixpkgs".into()],
                &RecordedProgress::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(patch.bumped.len(), 1);
        assert_eq!(
            patch.bumped[0].new_rev,
            "2222222222222222222222222222222222222222"
        );

        let out = FlakeLock::parse(&patch.edits[0].contents).unwrap();
        let node = &out.nodes["nixpkgs"];
        assert_eq!(
            node.locked_rev().unwrap(),
            "2222222222222222222222222222222222222222"
        );
        assert_eq!(
            node.locked.as_ref().unwrap()["narHash"].as_str().unwrap(),
            "sha256-NEW0000000000000000000000000000000000000000="
        );
        assert!(
            !node.locked.as_ref().unwrap().contains_key("ref"),
            "github locked blocks must pin by rev alone; a ref makes nix reject the input"
        );
    }

    #[tokio::test]
    async fn glob_target_expands_over_matching_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let node = |repo: &str, rev: &str| {
            format!(
                r#"{{
      "locked": {{ "lastModified": 1700000000, "narHash": "sha256-OLD0000000000000000000000000000000000000000=", "owner": "o", "repo": "{repo}", "rev": "{rev}", "type": "github" }},
      "original": {{ "owner": "o", "repo": "{repo}", "type": "github" }}
    }}"#
            )
        };
        let lock = format!(
            r#"{{
  "nodes": {{
    "nixpkgs": {},
    "nixpkgs-lib": {},
    "flake-utils": {},
    "root": {{ "inputs": {{ "nixpkgs": "nixpkgs", "nixpkgs-lib": "nixpkgs-lib", "flake-utils": "flake-utils" }} }}
  }},
  "root": "root",
  "version": 7
}}
"#,
            node("nixpkgs", "1111111111111111111111111111111111111111"),
            node("nixpkgs-lib", "1111111111111111111111111111111111111111"),
            node("flake-utils", "1111111111111111111111111111111111111111"),
        );
        std::fs::write(dir.path().join("flake.lock"), lock).unwrap();

        let bumped = |rev: &str| ResolvedRev {
            rev: rev.into(),
            ref_: None,
            nar_hash: "sha256-NEW0000000000000000000000000000000000000000=".into(),
            last_modified: 1800000000,
        };
        let lockgen = FlakeLockGenerator::new(FakeResolver(HashMap::from([
            (
                "nixpkgs".into(),
                bumped("2222222222222222222222222222222222222222"),
            ),
            (
                "nixpkgs-lib".into(),
                bumped("3333333333333333333333333333333333333333"),
            ),
        ])));

        let patch = lockgen
            .produce(
                &std::fs::read(dir.path().join("flake.lock")).unwrap(),
                &["nixpkgs*".into()],
                &RecordedProgress::default(),
            )
            .await
            .unwrap()
            .unwrap();
        let names: std::collections::BTreeSet<&str> =
            patch.bumped.iter().map(|b| b.name.as_str()).collect();
        assert!(names.contains("nixpkgs"));
        assert!(names.contains("nixpkgs-lib"));
        assert!(!names.contains("flake-utils"));
    }

    #[tokio::test]
    async fn drops_stale_ref_from_github_locked() {
        let dir = tempfile::tempdir().unwrap();
        let poisoned = r#"{
  "nodes": {
    "nixpkgs": {
      "locked": {
        "lastModified": 1700000000,
        "narHash": "sha256-OLD0000000000000000000000000000000000000000=",
        "owner": "NixOS",
        "ref": "nixos-unstable",
        "repo": "nixpkgs",
        "rev": "1111111111111111111111111111111111111111",
        "type": "github"
      },
      "original": {
        "owner": "NixOS",
        "ref": "nixos-unstable",
        "repo": "nixpkgs",
        "type": "github"
      }
    },
    "root": { "inputs": { "nixpkgs": "nixpkgs" } }
  },
  "root": "root",
  "version": 7
}
"#;
        std::fs::write(dir.path().join("flake.lock"), poisoned).unwrap();

        let resolved = ResolvedRev {
            rev: "2222222222222222222222222222222222222222".into(),
            ref_: Some("nixos-unstable".into()),
            nar_hash: "sha256-NEW0000000000000000000000000000000000000000=".into(),
            last_modified: 1800000000,
        };
        let lockgen =
            FlakeLockGenerator::new(FakeResolver(HashMap::from([("nixpkgs".into(), resolved)])));

        let patch = lockgen
            .produce(
                &std::fs::read(dir.path().join("flake.lock")).unwrap(),
                &["nixpkgs".into()],
                &RecordedProgress::default(),
            )
            .await
            .unwrap()
            .unwrap();
        let out = FlakeLock::parse(&patch.edits[0].contents).unwrap();
        assert!(
            !out.nodes["nixpkgs"]
                .locked
                .as_ref()
                .unwrap()
                .contains_key("ref"),
            "a previously poisoned github locked block must heal on the next bump"
        );
    }

    #[tokio::test]
    async fn keeps_ref_for_git_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let lock = r#"{
  "nodes": {
    "dep": {
      "locked": {
        "lastModified": 1700000000,
        "narHash": "sha256-OLD0000000000000000000000000000000000000000=",
        "ref": "refs/heads/main",
        "rev": "1111111111111111111111111111111111111111",
        "revCount": 10,
        "type": "git",
        "url": "https://example.com/dep.git"
      },
      "original": {
        "ref": "refs/heads/main",
        "type": "git",
        "url": "https://example.com/dep.git"
      }
    },
    "root": { "inputs": { "dep": "dep" } }
  },
  "root": "root",
  "version": 7
}
"#;
        std::fs::write(dir.path().join("flake.lock"), lock).unwrap();

        let resolved = ResolvedRev {
            rev: "2222222222222222222222222222222222222222".into(),
            ref_: Some("refs/heads/main".into()),
            nar_hash: "sha256-NEW0000000000000000000000000000000000000000=".into(),
            last_modified: 1800000000,
        };
        let lockgen = FlakeLockGenerator::new(FakeResolver(HashMap::from([(
            "https://example.com/dep.git".into(),
            resolved,
        )])));

        let patch = lockgen
            .produce(
                &std::fs::read(dir.path().join("flake.lock")).unwrap(),
                &["dep".into()],
                &RecordedProgress::default(),
            )
            .await
            .unwrap()
            .unwrap();
        let out = FlakeLock::parse(&patch.edits[0].contents).unwrap();
        let locked = out.nodes["dep"].locked.as_ref().unwrap();
        assert_eq!(
            locked["rev"].as_str().unwrap(),
            "2222222222222222222222222222222222222222"
        );
        assert_eq!(
            locked["ref"].as_str().unwrap(),
            "refs/heads/main",
            "git locked blocks keep their ref alongside rev"
        );
        assert!(
            !locked.contains_key("revCount"),
            "the count of the old commit must not stay"
        );
    }

    #[tokio::test]
    async fn a_wildcard_updates_supported_inputs_and_reports_the_others() {
        let github = |repo: &str| {
            serde_json::json!({
                "locked": { "owner": "o", "repo": repo, "rev": "1111111111111111111111111111111111111111", "type": "github" },
                "original": { "owner": "o", "repo": repo, "type": "github" }
            })
        };
        let with_original =
            |original: serde_json::Value| serde_json::json!({ "original": original });
        let lock = serde_json::json!({
            "nodes": {
                "nixpkgs": github("nixpkgs"),
                "unreachable": github("unreachable"),
                "archive": with_original(serde_json::json!({ "type": "tarball", "url": "https://example.com/a.tar.gz" })),
                "large": with_original(serde_json::json!({ "type": "git", "url": "https://example.com/large.git", "lfs": true })),
                "root": { "inputs": {
                    "archive": "archive", "follower": ["nixpkgs"], "large": "large",
                    "nixpkgs": "nixpkgs", "unreachable": "unreachable"
                } }
            },
            "root": "root",
            "version": 7
        })
        .to_string();
        let lockgen = FlakeLockGenerator::new(FakeResolver(HashMap::from([(
            "nixpkgs".into(),
            resolved_at("2222222222222222222222222222222222222222"),
        )])));
        let progress = RecordedProgress::default();

        let patch = lockgen
            .produce(lock.as_bytes(), &["*".into()], &progress)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(patch.bumped.len(), 1);
        assert_eq!(patch.bumped[0].name, "nixpkgs");
        let mut skipped: Vec<String> = progress
            .0
            .lock()
            .iter()
            .filter_map(|event| match event {
                Event::Skipped(input, _) => Some(input.clone()),
                _ => None,
            })
            .collect();
        skipped.sort();
        assert_eq!(skipped, ["archive", "follower", "large", "unreachable"]);

        let mut skipped = 0;
        let supported =
            select_supported_inputs(lock.as_bytes(), &["*".into()], |_, _| skipped += 1).unwrap();
        assert_eq!((supported.len(), skipped), (2, 3));

        let named = lockgen
            .produce(lock.as_bytes(), &["archive".into()], &progress)
            .await
            .unwrap_err();
        assert!(format!("{named:#}").contains("tarball"), "{named:#}");
    }

    #[test]
    fn a_wildcard_that_matches_too_many_inputs_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..=MAX_INPUTS_PER_UPDATE)
            .map(|n| format!("i{n}"))
            .collect();
        write_github_inputs(
            dir.path(),
            &names.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let lock = std::fs::read(dir.path().join("flake.lock")).unwrap();
        let refused = select_supported_inputs(&lock, &["*".into()], |_, _| {}).unwrap_err();
        assert!(refused.to_string().contains("more than"), "{refused:#}");
    }

    #[tokio::test]
    async fn short_circuits_when_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(dir.path(), "1111111111111111111111111111111111111111");

        let resolved = ResolvedRev {
            rev: "1111111111111111111111111111111111111111".into(),
            ref_: Some("nixos-unstable".into()),
            nar_hash: "sha256-OLD0000000000000000000000000000000000000000=".into(),
            last_modified: 1700000000,
        };
        let lockgen =
            FlakeLockGenerator::new(FakeResolver(HashMap::from([("nixpkgs".into(), resolved)])));

        let patch = lockgen
            .produce(
                &std::fs::read(dir.path().join("flake.lock")).unwrap(),
                &["nixpkgs".into()],
                &RecordedProgress::default(),
            )
            .await
            .unwrap();
        assert!(
            patch.is_none(),
            "no rev change must short-circuit to no patch"
        );
    }

    #[tokio::test]
    async fn unknown_input_errors() {
        let dir = tempfile::tempdir().unwrap();
        write_fixture(dir.path(), "1111111111111111111111111111111111111111");

        let lockgen = FlakeLockGenerator::new(FakeResolver(HashMap::new()));
        let err = lockgen
            .produce(
                &std::fs::read(dir.path().join("flake.lock")).unwrap(),
                &["does-not-exist".into()],
                &RecordedProgress::default(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not a direct flake input"));
    }

    #[tokio::test]
    async fn input_with_file_url_original_is_refused() {
        let local = "file:///var/lib/gradient-worker/repo";
        let lock = serde_json::json!({
            "nodes": {
                "dep": {
                    "locked": {
                        "narHash": "sha256-OLD0000000000000000000000000000000000000000=",
                        "rev": "1111111111111111111111111111111111111111",
                        "type": "git",
                        "url": "https://example.com/dep.git"
                    },
                    "original": { "type": "git", "url": local }
                },
                "root": { "inputs": { "dep": "dep" } }
            },
            "root": "root",
            "version": 7
        });
        let lockgen = FlakeLockGenerator::new(FakeResolver(HashMap::from([(
            local.into(),
            resolved_at("2222222222222222222222222222222222222222"),
        )])));
        let progress = RecordedProgress::default();

        let err = lockgen
            .produce(lock.to_string().as_bytes(), &["dep".into()], &progress)
            .await
            .unwrap_err();

        assert!(
            err.to_string().contains("doesn't point to a remote source"),
            "{err:#}"
        );
        assert!(progress.0.lock().is_empty());
    }
}
