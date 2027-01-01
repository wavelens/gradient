/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cell::RefCell;
use std::sync::{Arc, PoisonError};

use anyhow::{Context as _, Result, anyhow};
use nix_bindings::eval_cache::{AttrCursor, EvalCache};
use nix_bindings::flake::{
    FetchersSettings, FlakeReference, FlakeReferenceParseFlags, FlakeSettings, LockFlags, LockMode,
    LockedFlake,
};
use nix_bindings::{Context, EvalState};

use crate::FailedDerivationSummary;
use crate::exec_app::{self, AppKind};
use crate::ipc::{
    AttrError, DependencyDescriptionQuery, DerivationMetaReport, DiscoveryShard, ExecApp, License,
};
use crate::license::licenses_of;
use crate::nix_eval::{CurrentAttrPath, FlakeLockCheckFn};
use crate::run_app::{RunProgram, read_plain_app, read_run_app};
use crate::strip_nix_store_prefix;
use crate::wildcard_walk::{self, WalkNode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub drv_path: String,
    pub licenses: Vec<License>,
    pub exec: Option<ExecApp>,
}

// Mirror the fetch of each lock node in `call-flake.nix` as a URL in the form of the Nix
// `allowed-uris` check. Path inputs don't apply (relative paths belong to the flake source,
// absolute paths don't pass). Git inputs take `shallow` from `fetchTree`.
pub(crate) const LOCKED_INPUT_FETCH_URLS_NIX_EXPRESSION: &str = r#"exported:
  let
    nodes = builtins.attrValues (builtins.fromJSON exported).lockFile.nodes;
    isFetched = node: node ? locked && node.locked.type != "path";
    fetchAttrs = node:
      let attrs = node.info or { } // removeAttrs node.locked [ "dir" ];
      in if attrs.type == "git" then { shallow = true; } // attrs else attrs;
  in
  builtins.concatStringsSep " "
    (map (node: builtins.flakeRefToString (fetchAttrs node)) (builtins.filter isFetched nodes))"#;

pub(crate) const LOCKED_INPUT_REVISION_URLS_NIX_EXPRESSION: &str = r#"exported: inputNames:
  let
    lock = (builtins.fromJSON exported).lockFile;
    rootInputs = lock.nodes.${lock.root}.inputs;
    revisionUrl = name:
      let locked = lock.nodes.${rootInputs.${name}}.locked;
      in builtins.flakeRefToString (removeAttrs locked
        ([ "lastModified" "revCount" ] ++ (if locked.type == "git" then [ ] else [ "ref" ])));
  in
  builtins.toJSON (map (name: [ name (revisionUrl name) ]) (builtins.fromJSON inputNames))"#;

pub struct FlakeWalker<'a> {
    last_path_parents: RefCell<OpenedSetPath<CursorNode<'a>>>,
    cache: EvalCache,
    locked: LockedFlake,
    settings: &'a FlakeSettings,
    pub(crate) state: &'a EvalState,
    current_attr_path: &'a CurrentAttrPath,
}

impl<'a> FlakeWalker<'a> {
    #[tracing::instrument(level = "debug", skip_all)]
    pub(crate) fn open(
        ctx: &Arc<Context>,
        settings: &'a FlakeSettings,
        state: &'a EvalState,
        locked: LockedFlake,
        current_attr_path: &'a CurrentAttrPath,
    ) -> Result<Self> {
        let cache = EvalCache::open(ctx, state, &locked)?;
        let root = CursorNode {
            cursor: cache.root()?,
            state,
            path: Vec::new(),
            current_attr_path,
        };

        Ok(FlakeWalker {
            last_path_parents: RefCell::new(OpenedSetPath::new(root)),
            cache,
            locked,
            settings,
            state,
            current_attr_path,
        })
    }

    pub(crate) fn source_store_path(&self) -> Result<String> {
        Ok(self
            .locked
            .output_attrs(self.settings, self.state)?
            .get_attr("sourceInfo")?
            .get_attr("outPath")?
            .as_string()?)
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub fn describe_dependencies(
        &self,
        query: &DependencyDescriptionQuery,
    ) -> Result<(Vec<DerivationMetaReport>, FailedDerivationSummary)> {
        let flake = self.locked.output_attrs(self.settings, self.state)?;
        crate::dependency_descriptions::describe_dependencies(self.state, &flake, query)
    }

    pub fn input_fetch_urls(&self) -> Result<Vec<String>> {
        let exported = self.state.make_string(&self.locked.export_json()?)?;
        let urls = self
            .state
            .eval_from_string(LOCKED_INPUT_FETCH_URLS_NIX_EXPRESSION, "/")?
            .call(&exported)?
            .as_string()?;

        Ok(urls.split_whitespace().map(str::to_owned).collect())
    }

    pub(crate) fn flush_eval_cache(&self) {
        if let Err(e) = self.cache.checkpoint() {
            tracing::warn!(error = %e, "Failed to write the evaluation cache");
        }
    }

    fn root(&self) -> Result<CursorNode<'_>> {
        Ok(CursorNode {
            cursor: self.cache.root()?,
            state: self.state,
            path: Vec::new(),
            current_attr_path: self.current_attr_path,
        })
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub fn discover(
        &self,
        wildcards: &[String],
        only: Option<&[String]>,
    ) -> Result<(Vec<String>, Vec<AttrError>)> {
        let root = self.root()?;
        let (includes, excludes) = wildcard_walk::parse_patterns(wildcards);

        Ok(wildcard_walk::discover_within(
            &root, &includes, &excludes, only,
        ))
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub fn discover_split(
        &self,
        wildcards: &[String],
        only: Option<&[String]>,
        evaluate: &mut dyn FnMut(String),
    ) -> Result<(Vec<String>, Vec<DiscoveryShard>, Vec<AttrError>)> {
        let root = self.root()?;
        let (includes, excludes) = wildcard_walk::parse_patterns(wildcards);
        let (attrs, deferred, errors) =
            wildcard_walk::discover_split(&root, &includes, &excludes, only, evaluate);

        Ok((
            attrs,
            deferred.into_iter().map(DiscoveryShard::from).collect(),
            errors,
        ))
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub fn plan_shards(
        &self,
        wildcards: &[String],
    ) -> Result<(Vec<DiscoveryShard>, Vec<AttrError>)> {
        let root = self.root()?;
        let (includes, excludes) = wildcard_walk::parse_patterns(wildcards);
        let (shards, errors) = wildcard_walk::plan_shards(&root, &includes, &excludes);

        Ok((
            shards.into_iter().map(DiscoveryShard::from).collect(),
            errors,
        ))
    }

    #[tracing::instrument(level = "debug", skip_all, fields(attr = attr_path))]
    pub fn resolve(&self, attr_path: &str, run_overrides: Option<&str>) -> Result<Resolved> {
        let (_, segs) = wildcard_walk::parse_pattern(attr_path);
        let attribute = self
            .last_path_parents
            .borrow_mut()
            .open_attribute_at_path(&segs, attr_path)?;
        let cursor = attribute.start_attr_read();

        let licenses = licenses_of(cursor, self.state);
        let app = exec_app::app_kind(cursor)?;
        if let Some(run_overrides) = run_overrides {
            let program = RunProgram::of(&segs, app);
            let app = read_run_app(self, cursor, program, run_overrides)?;
            return Ok(Resolved {
                drv_path: app.program_drv.clone(),
                licenses,
                exec: Some(app),
            });
        }

        match app {
            Some(AppKind::Exec) => {
                let app = exec_app::read_exec_app(self, cursor)?;
                return Ok(Resolved {
                    drv_path: app.program_drv.clone(),
                    licenses,
                    exec: Some(app),
                });
            }
            Some(AppKind::Plain) => {
                return Ok(Resolved {
                    drv_path: read_plain_app(cursor, self.state)?.program_drv,
                    licenses,
                    exec: None,
                });
            }
            None => {}
        }

        let drv = cursor
            .drv_path(self.state)
            .with_context(|| format!("resolve drvPath of '{attr_path}'"))?;

        Ok(Resolved {
            drv_path: strip_nix_store_prefix(&drv),
            licenses,
            exec: None,
        })
    }
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn lock_flake(
    ctx: &Arc<Context>,
    fetch: &FetchersSettings,
    flake: &Arc<FlakeSettings>,
    state: &EvalState,
    flake_ref: &str,
    overrides: &[(String, String)],
) -> Result<LockedFlake> {
    let parse_flags = FlakeReferenceParseFlags::new(ctx, flake)?;
    let (reference, _frag) = FlakeReference::parse(ctx, fetch, flake, &parse_flags, flake_ref)
        .with_context(|| format!("parse flake reference '{flake_ref}'"))?;

    let mut lock_flags = LockFlags::new(ctx, flake)?.set_mode(if overrides.is_empty() {
        LockMode::Check
    } else {
        LockMode::Virtual
    })?;
    for (name, ref_str) in overrides {
        let (override_ref, _) = FlakeReference::parse(ctx, fetch, flake, &parse_flags, ref_str)
            .with_context(|| format!("parse override flake reference '{ref_str}'"))?;
        lock_flags = lock_flags
            .add_input_override(name, &override_ref)
            .with_context(|| format!("apply override-input '{name}'"))?;
    }

    LockedFlake::lock(ctx, fetch, flake, state, &lock_flags, &reference)
        .with_context(|| format!("lock flake '{flake_ref}'"))
}

pub(crate) fn reject_flake_lock_with_disallowed_input(
    locked: &LockedFlake,
    flake_ref: &str,
    check: FlakeLockCheckFn,
) -> Result<()> {
    let exported: serde_json::Value = serde_json::from_str(&locked.export_json()?)
        .with_context(|| format!("parse the exported lock of flake '{flake_ref}'"))?;
    let flake_dir = exported["root"]["original"]["dir"].as_str();
    check(&exported["lockFile"], flake_dir).map_err(|reason| {
        anyhow!("Nix locked flake '{flake_ref}' with a disallowed input: {reason}")
    })
}

struct OpenedSetPath<N> {
    root: N,
    attributes_below_root: Vec<(String, N)>,
}

impl<N: WalkNode> OpenedSetPath<N> {
    fn new(root: N) -> Self {
        Self {
            root,
            attributes_below_root: Vec::new(),
        }
    }

    fn open_attribute_at_path(&mut self, segments: &[String], attr_path: &str) -> Result<N> {
        let (name, parents) = segments
            .split_last()
            .ok_or_else(|| anyhow!("attribute '' not found in '{attr_path}'"))?;
        let shared = self
            .attributes_below_root
            .iter()
            .zip(parents)
            .take_while(|((opened, _), parent)| opened == *parent)
            .count();
        self.attributes_below_root.truncate(shared);
        for parent in &parents[shared..] {
            let set = self.open_deepest_member(parent, attr_path)?;
            self.attributes_below_root.push((parent.clone(), set));
        }
        self.open_deepest_member(name, attr_path)
    }

    fn open_deepest_member(&self, name: &str, attr_path: &str) -> Result<N> {
        self.attributes_below_root
            .last()
            .map_or(&self.root, |(_, set)| set)
            .child(name)?
            .ok_or_else(|| anyhow!("attribute '{name}' not found in '{attr_path}'"))
    }
}

struct CursorNode<'a> {
    cursor: AttrCursor,
    state: &'a EvalState,
    path: Vec<String>,
    current_attr_path: &'a CurrentAttrPath,
}

impl CursorNode<'_> {
    fn start_attr_read(&self) -> &AttrCursor {
        self.current_attr_path
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from(&self.path);
        &self.cursor
    }

    fn has_attr(&self, name: &str) -> Result<bool> {
        Ok(self.start_attr_read().maybe_get_attr(name)?.is_some())
    }
}

impl WalkNode for CursorNode<'_> {
    fn child_names(&self) -> Result<Vec<String>> {
        self.start_attr_read()
            .attrs(self.state)
            .map_err(|e| anyhow!("listing attributes: {e}"))
    }

    fn child(&self, name: &str) -> Result<Option<Self>> {
        let cursor = self.start_attr_read().maybe_get_attr(name)?;
        Ok(cursor.map(|cursor| CursorNode {
            cursor,
            state: self.state,
            path: self.path.iter().cloned().chain([name.to_owned()]).collect(),
            current_attr_path: self.current_attr_path,
        }))
    }

    fn is_derivation(&self) -> Result<bool> {
        self.start_attr_read()
            .is_derivation()
            .map_err(|e| anyhow!("is_derivation: {e}"))
    }

    fn is_app(&self) -> Result<bool> {
        Ok(exec_app::app_kind(self.start_attr_read())?.is_some())
    }

    fn is_opaque(&self) -> Result<bool> {
        if self.is_derivation()? {
            return Ok(false);
        }

        Ok(self.has_attr("type")? || self.has_attr("_type")?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[derive(Clone)]
    struct RecordingAttrSet<'a> {
        path: String,
        opened: &'a RefCell<Vec<String>>,
    }

    impl WalkNode for RecordingAttrSet<'_> {
        fn child(&self, name: &str) -> Result<Option<Self>> {
            let path = format!("{}/{name}", self.path);
            self.opened.borrow_mut().push(path.clone());
            match name {
                "throws" => Err(anyhow!("evaluation of {path} failed")),
                "missing" => Ok(None),
                _ => Ok(Some(Self {
                    path,
                    opened: self.opened,
                })),
            }
        }

        fn child_names(&self) -> Result<Vec<String>> {
            unreachable!()
        }

        fn is_derivation(&self) -> Result<bool> {
            unreachable!()
        }

        fn is_app(&self) -> Result<bool> {
            unreachable!()
        }

        fn is_opaque(&self) -> Result<bool> {
            unreachable!()
        }
    }

    fn open(
        parents: &mut OpenedSetPath<RecordingAttrSet<'_>>,
        attr_path: &str,
    ) -> std::result::Result<String, String> {
        let (_, segments) = wildcard_walk::parse_pattern(attr_path);
        parents
            .open_attribute_at_path(&segments, attr_path)
            .map(|set| set.path)
            .map_err(|error| format!("{error:#}"))
    }

    #[test]
    fn same_set_opens_parent_once() {
        let opened = RefCell::default();
        let mut parents = OpenedSetPath::new(RecordingAttrSet {
            path: String::new(),
            opened: &opened,
        });

        for attr_path in ["a.b.x", "a.b.y", "a.b.missing", "a.\"b.c\".x", "a.b.throws"] {
            let _ = open(&mut parents, attr_path);
        }

        assert_eq!(
            opened.take(),
            [
                "/a",
                "/a/b",
                "/a/b/x",
                "/a/b/y",
                "/a/b/missing",
                "/a/b.c",
                "/a/b.c/x",
                "/a/b",
                "/a/b/throws"
            ]
        );
    }

    proptest! {
        #[test]
        fn sequential_lookup_matches_fresh_open(
            attr_paths in proptest::collection::vec(
                proptest::collection::vec(
                    prop_oneof![
                        4 => Just("a"),
                        4 => Just("b"),
                        2 => Just("\"a.b\""),
                        1 => Just("throws"),
                        1 => Just("missing"),
                        1 => Just(""),
                    ],
                    1..5,
                ),
                0..12,
            )
        ) {
            let opened = RefCell::default();
            let root = RecordingAttrSet { path: String::new(), opened: &opened };
            let mut parents = OpenedSetPath::new(root.clone());
            for attr_path in attr_paths.iter().map(|segments| segments.join(".")) {
                prop_assert_eq!(
                    open(&mut parents, &attr_path),
                    open(&mut OpenedSetPath::new(root.clone()), &attr_path)
                );
            }
        }
    }
}
