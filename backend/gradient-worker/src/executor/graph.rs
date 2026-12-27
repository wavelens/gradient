/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Whole-graph builds on the NSH cluster.
//!
//! The worker runs no builder of its own. Every `Build`-kind build job joins one `nix build
//! --store <nsh>` child process, the graph job of its group. A group is every derivation of one
//! evaluation for one system, or an ad-hoc batch of derivations the worker did not evaluate
//! itself. The graph job builds an aggregate derivation whose inputs are the group's roots; the
//! child's `--log-format internal-json` stderr is the event stream: a derivation starting on a
//! node, its build log, its stop and its failure. On a stop the manager copies the outputs back
//! into the worker's store while the node still holds them; a build job attached to the
//! derivation then reports the outputs and uploads them through the stock path.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::num::NonZeroU32;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use gradient_util::store_path::nix_store_path;
use gradient_util::sync::Mutex;
use gradient_wire::messages::{BuildFailureKind, BuildJob, BuildSpec, DiscoveredDerivation};
use gradient_wire::types::InlineDrvFile;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::Command;
use tokio::sync::{RwLock, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::config::NshArgs;
use crate::executor::failure::classify_build_error;
use crate::nix::store::LocalNixStore;

/// Settings of the NSH graph builds, from the `nsh` config group.
#[derive(Debug, Clone)]
pub struct NshSettings {
    pub store_uri: String,
    pub nix_bin: String,
    pub ssh_user: String,
    pub remote_building: bool,
    pub node_max_jobs: u32,
    pub extra_nix_args: Vec<String>,
    pub batch_window: Duration,
    pub copy_concurrency: NonZeroU32,
    pub delete_after_upload: bool,
}

impl From<&NshArgs> for NshSettings {
    fn from(args: &NshArgs) -> Self {
        Self {
            store_uri: args.store_uri.clone(),
            nix_bin: args.nix_bin.clone(),
            ssh_user: args.ssh_user.clone(),
            remote_building: args.remote_building,
            node_max_jobs: args.node_max_jobs,
            extra_nix_args: args.extra_nix_args.clone(),
            batch_window: Duration::from_secs(args.batch_window_secs),
            copy_concurrency: args.copy_concurrency,
            delete_after_upload: args.delete_after_upload,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The internal-json event parser
// ---------------------------------------------------------------------------------------------

/// Nix `ActivityType::actBuild`.
const ACT_BUILD: u64 = 105;
/// Nix `ResultType::resBuildLogLine`.
const RES_BUILD_LOG_LINE: u64 = 101;
/// Nix `ResultType::resPostBuildLogLine`.
const RES_POST_BUILD_LOG_LINE: u64 = 107;
/// Nix `Verbosity::lvlError`.
const LVL_ERROR: u64 = 0;

/// One event of the graph job's stderr that concerns a derivation or the whole job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GraphEvent {
    /// A derivation started building, on `host` when the activity names one.
    Started {
        drv_path: String,
        host: Option<String>,
    },
    /// One line of a derivation's build log.
    Log { drv_path: String, line: String },
    /// The build activity of a derivation ended; without a failure the outputs exist.
    Stopped { drv_path: String },
    /// A derivation failed; `message` is the whole error text.
    Failed {
        drv_path: String,
        host: Option<String>,
        message: String,
    },
    /// An error of the job that names no derivation: a scheduler, ssh or nix error.
    Error { message: String },
}

/// Maps `@nix {...}` lines to [`GraphEvent`]s, keeping the activity ids of the running builds.
#[derive(Default)]
pub(crate) struct EventParser {
    builds: HashMap<u64, String>,
}

impl EventParser {
    pub(crate) fn parse_line(&mut self, line: &str) -> Option<GraphEvent> {
        let json = line.trim_end().strip_prefix("@nix ")?;
        let value: serde_json::Value = serde_json::from_str(json).ok()?;
        match value.get("action")?.as_str()? {
            "start" => self.start(&value),
            "result" => self.result(&value),
            "stop" => {
                let id = value.get("id")?.as_u64()?;
                self.builds
                    .remove(&id)
                    .map(|drv_path| GraphEvent::Stopped { drv_path })
            }
            "msg" => message(&value),
            _ => None,
        }
    }

    fn start(&mut self, value: &serde_json::Value) -> Option<GraphEvent> {
        let id = value.get("id")?.as_u64()?;
        let text = value.get("text").and_then(serde_json::Value::as_str);
        let (drv_path, host) = match value.get("type").and_then(serde_json::Value::as_u64) {
            Some(ACT_BUILD) => {
                build_activity_fields(value).or_else(|| text.and_then(parse_building_text))?
            }
            _ => text.and_then(parse_building_text)?,
        };
        self.builds.insert(id, drv_path.clone());
        Some(GraphEvent::Started { drv_path, host })
    }

    fn result(&self, value: &serde_json::Value) -> Option<GraphEvent> {
        let id = value.get("id")?.as_u64()?;
        let drv_path = self.builds.get(&id)?.clone();
        if !matches!(
            value.get("type")?.as_u64()?,
            RES_BUILD_LOG_LINE | RES_POST_BUILD_LOG_LINE
        ) {
            return None;
        }
        let line = value.get("fields")?.as_array()?.first()?.as_str()?;
        Some(GraphEvent::Log {
            drv_path,
            line: line.to_owned(),
        })
    }
}

/// The fields of an `actBuild` activity: `[drv_path, machine_name, round, rounds]`.
fn build_activity_fields(value: &serde_json::Value) -> Option<(String, Option<String>)> {
    let fields = value.get("fields")?.as_array()?;
    let drv_path = fields.first()?.as_str()?;
    if !drv_path.ends_with(".drv") {
        return None;
    }
    let host = fields
        .get(1)
        .and_then(serde_json::Value::as_str)
        .filter(|host| !host.is_empty())
        .map(str::to_owned);
    Some((drv_path.to_owned(), host))
}

/// `building '<drv>' on '<host>'` (NSH, remote builds) or `building '<drv>'` (a daemon).
fn parse_building_text(text: &str) -> Option<(String, Option<String>)> {
    let rest = text.strip_prefix("building '")?;
    let (drv_path, rest) = rest.split_once('\'')?;
    if !drv_path.ends_with(".drv") {
        return None;
    }
    Some((drv_path.to_owned(), quoted_host_after(rest)))
}

/// `<rest>` = ` on '<host>'...` -> `<host>`.
fn quoted_host_after(rest: &str) -> Option<String> {
    rest.strip_prefix(" on '")
        .and_then(|rest| rest.split_once('\''))
        .map(|(host, _)| host.to_owned())
        .filter(|host| !host.is_empty())
}

fn message(value: &serde_json::Value) -> Option<GraphEvent> {
    let level = value
        .get("level")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(LVL_ERROR);
    if level != LVL_ERROR {
        return None;
    }
    let text = match value.get("raw_msg").and_then(serde_json::Value::as_str) {
        Some(raw) => raw.to_owned(),
        None => strip_ansi(value.get("msg")?.as_str()?),
    };
    let text = text.trim();
    let text = text
        .strip_prefix("error:")
        .map(str::trim_start)
        .unwrap_or(text);
    if text.is_empty() {
        return None;
    }
    Some(parse_failure(text))
}

/// The failure texts of NSH (`build of '<drv>' on '<host>' failed: ...`) and of a daemon
/// (`builder for '<drv>' failed ...`, `Cannot build '<drv>'.`). Everything else is an error of
/// the whole job.
fn parse_failure(text: &str) -> GraphEvent {
    if let Some(rest) = text.strip_prefix("build of '")
        && let Some((drv_path, rest)) = rest.split_once('\'')
        && drv_path.ends_with(".drv")
    {
        return GraphEvent::Failed {
            drv_path: drv_path.to_owned(),
            host: quoted_host_after(rest),
            message: text.to_owned(),
        };
    }
    for prefix in ["builder for '", "Cannot build '"] {
        if let Some(rest) = text.strip_prefix(prefix)
            && let Some((drv_path, _)) = rest.split_once('\'')
            && drv_path.ends_with(".drv")
        {
            return GraphEvent::Failed {
                drv_path: drv_path.to_owned(),
                host: None,
                message: text.to_owned(),
            };
        }
    }
    GraphEvent::Error {
        message: text.to_owned(),
    }
}

/// Drops CSI escape sequences (`ESC [ ... <final byte>`).
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    break;
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// The manager state
// ---------------------------------------------------------------------------------------------

pub(crate) type GroupId = u64;

/// What a build job attached to a derivation hears.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MemberEvent {
    Started {
        host: Option<String>,
    },
    Log(String),
    /// The outputs are valid in the worker's store.
    Realised {
        substituted: bool,
    },
    Failed {
        kind: BuildFailureKind,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DrvStatus {
    Pending,
    Building,
    Copying,
    Realised {
        substituted: bool,
    },
    Failed {
        kind: BuildFailureKind,
        message: String,
    },
}

/// The last lines of a derivation's log, replayed to a build job attaching late.
const LOG_TAIL_LINES: usize = 200;
const LOG_TAIL_BYTES: usize = 64 * 1024;

#[derive(Default)]
struct LogTail {
    lines: VecDeque<String>,
    bytes: usize,
}

impl LogTail {
    fn push(&mut self, line: &str) {
        self.bytes += line.len();
        self.lines.push_back(line.to_owned());
        while self.lines.len() > LOG_TAIL_LINES || self.bytes > LOG_TAIL_BYTES {
            match self.lines.pop_front() {
                Some(dropped) => self.bytes -= dropped.len(),
                None => break,
            }
        }
    }
}

struct DerivationRecord {
    system: String,
    /// `(name, path)`; the path is empty for an output the worker cannot name.
    outputs: Vec<(String, String)>,
    /// Input derivations, known for derivations of an evaluation the worker ran.
    dependencies: Vec<String>,
    group: Option<GroupId>,
    status: DrvStatus,
    host: Option<String>,
    /// The failure text, kept even while a copy-back runs: NSH and a daemon order the failure
    /// message and the activity stop differently.
    failure: Option<String>,
    log_tail: LogTail,
    subscribers: Vec<mpsc::UnboundedSender<MemberEvent>>,
    /// The paths copied into the worker's store.
    copied: Vec<String>,
}

impl DerivationRecord {
    fn new(system: String) -> Self {
        Self {
            system,
            outputs: Vec::new(),
            dependencies: Vec::new(),
            group: None,
            status: DrvStatus::Pending,
            host: None,
            failure: None,
            log_tail: LogTail::default(),
            subscribers: Vec::new(),
            copied: Vec::new(),
        }
    }

    fn output_paths(&self) -> Vec<String> {
        self.outputs
            .iter()
            .filter(|(_, path)| !path.is_empty())
            .map(|(_, path)| path.clone())
            .collect()
    }

    fn output_names(&self) -> Vec<String> {
        if self.outputs.is_empty() {
            return vec!["out".to_owned()];
        }
        self.outputs.iter().map(|(name, _)| name.clone()).collect()
    }

    fn notify(&mut self, event: MemberEvent) {
        self.subscribers
            .retain(|subscriber| subscriber.send(event.clone()).is_ok());
    }

    fn fail(&mut self, kind: BuildFailureKind, message: String) {
        self.status = DrvStatus::Failed {
            kind,
            message: message.clone(),
        };
        self.notify(MemberEvent::Failed { kind, message });
    }

    /// Everything a late subscriber missed, in order.
    fn replay(&self, subscriber: &mpsc::UnboundedSender<MemberEvent>) {
        if self.status == DrvStatus::Pending {
            return;
        }
        let _ = subscriber.send(MemberEvent::Started {
            host: self.host.clone(),
        });
        for line in &self.log_tail.lines {
            let _ = subscriber.send(MemberEvent::Log(line.clone()));
        }
        match &self.status {
            DrvStatus::Pending | DrvStatus::Building | DrvStatus::Copying => {}
            DrvStatus::Realised { substituted } => {
                let _ = subscriber.send(MemberEvent::Realised {
                    substituted: *substituted,
                });
            }
            DrvStatus::Failed { kind, message } => {
                let _ = subscriber.send(MemberEvent::Failed {
                    kind: *kind,
                    message: message.clone(),
                });
            }
        }
    }

    /// A record whose outputs left the worker's store starts over on its next build job.
    fn reset(&mut self) {
        self.group = None;
        self.status = DrvStatus::Pending;
        self.host = None;
        self.failure = None;
        self.log_tail = LogTail::default();
        self.copied.clear();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GroupExit {
    Success,
    Failure(String),
}

struct GroupRecord {
    members: Vec<String>,
    /// The aggregate derivation of the group; its own events are noise.
    aggregate: Option<String>,
    errors: Vec<String>,
    exited: Option<(GroupExit, Instant)>,
}

/// Build jobs of derivations outside any known evaluation, collected per system over the batch
/// window.
#[derive(Default)]
struct AdhocBatch {
    members: Vec<String>,
    inline_drvs: Vec<InlineDrvFile>,
}

/// A root of a group: the derivation path and the outputs the aggregate derivation asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GroupRoot {
    pub(crate) drv_path: String,
    pub(crate) outputs: Vec<String>,
}

/// What an attach asks the manager to start.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AttachAction {
    /// The derivation's group runs already, or the attach only joined an open batch window.
    None,
    /// The first build job of an evaluation's derivations for a system: start its graph job.
    StartGroup {
        group: GroupId,
        system: String,
        roots: Vec<GroupRoot>,
    },
    /// The first unknown derivation of a system: open the batch window.
    OpenAdhocWindow { system: String },
}

/// Evaluations the manager keeps the derivation sets of.
const MAX_EVALUATIONS: usize = 64;
/// How long an exited group keeps answering late build jobs from its state.
const GROUP_RETENTION: Duration = Duration::from_secs(6 * 60 * 60);
const MAX_GROUP_ERRORS: usize = 16;

#[derive(Default)]
struct State {
    /// drv path -> the evaluation job that discovered it.
    discovered_by: HashMap<String, String>,
    /// Evaluation job id -> its derivations, in report order.
    evaluation_drvs: HashMap<String, Vec<String>>,
    evaluations: VecDeque<String>,
    derivations: HashMap<String, DerivationRecord>,
    groups: HashMap<GroupId, GroupRecord>,
    adhoc: HashMap<String, AdhocBatch>,
    pending_delete: BTreeSet<String>,
    next_group: GroupId,
}

impl State {
    fn record_discovered(&mut self, evaluation: &str, derivations: &[DiscoveredDerivation]) {
        if !self.evaluation_drvs.contains_key(evaluation) {
            self.evaluations.push_back(evaluation.to_owned());
            while self.evaluations.len() > MAX_EVALUATIONS {
                let Some(old) = self.evaluations.pop_front() else {
                    break;
                };
                for drv_path in self.evaluation_drvs.remove(&old).unwrap_or_default() {
                    if self.discovered_by.get(&drv_path) == Some(&old) {
                        self.discovered_by.remove(&drv_path);
                    }
                }
            }
        }
        let drvs = self
            .evaluation_drvs
            .entry(evaluation.to_owned())
            .or_default();
        for discovered in derivations {
            if discovered.drv_path.is_empty() {
                continue;
            }
            let drv_path = store_path(&discovered.drv_path);
            let previous = self
                .discovered_by
                .insert(drv_path.clone(), evaluation.to_owned());
            if previous.as_deref() != Some(evaluation) {
                drvs.push(drv_path.clone());
            }
            let record = self
                .derivations
                .entry(drv_path)
                .or_insert_with(|| DerivationRecord::new(discovered.architecture.clone()));
            record.system.clone_from(&discovered.architecture);
            record.outputs = discovered
                .outputs
                .iter()
                .map(|output| (output.name.clone(), store_path(&output.path)))
                .collect();
            record.dependencies = discovered
                .dependencies
                .iter()
                .map(|dependency| store_path(dependency))
                .collect();
        }
    }

    fn attach(&mut self, job: &BuildJob) -> (mpsc::UnboundedReceiver<MemberEvent>, AttachAction) {
        let spec = &job.build;
        let drv_path = store_path(&spec.drv_path);
        let system = job.requirement.architecture.clone();
        let record = self
            .derivations
            .entry(drv_path.clone())
            .or_insert_with(|| DerivationRecord::new(system.clone()));
        // A derivation whose last graph job failed starts over when the server
        // dispatches it again (the scheduler's retry of a transient failure, or
        // `gradient evaluation retry`). Without this the record replays its stale failure to
        // every later job for the worker's lifetime. A group still running is left alone.
        if matches!(record.status, DrvStatus::Failed { .. })
            && record.group.map_or(true, |group| {
                self.groups
                    .get(&group)
                    .is_some_and(|group| group.exited.is_some())
            })
        {
            record.reset();
        }
        if record.outputs.is_empty() {
            record.outputs = spec
                .outputs
                .iter()
                .map(|output| (output.name.clone(), store_path(&output.path)))
                .collect();
        }
        let (subscriber, events) = mpsc::unbounded_channel();
        record.replay(&subscriber);
        record.subscribers.push(subscriber);
        if record.group.is_some() {
            return (events, AttachAction::None);
        }
        let system = record.system.clone();
        let action = match self.discovered_by.get(&drv_path).cloned() {
            Some(evaluation) => self.start_evaluation_group(&evaluation, &system),
            None => self.queue_adhoc(&drv_path, spec, &system),
        };
        (events, action)
    }

    fn new_group(&mut self, members: Vec<String>) -> GroupId {
        let group = self.next_group;
        self.next_group += 1;
        for member in &members {
            if let Some(record) = self.derivations.get_mut(member) {
                record.group = Some(group);
            }
        }
        self.groups.insert(
            group,
            GroupRecord {
                members,
                aggregate: None,
                errors: Vec::new(),
                exited: None,
            },
        );
        group
    }

    /// Every derivation of the evaluation for the system that no group covers yet becomes one
    /// group; the roots are the members no other member depends on.
    fn start_evaluation_group(&mut self, evaluation: &str, system: &str) -> AttachAction {
        let members: Vec<String> = self
            .evaluation_drvs
            .get(evaluation)
            .map(|drvs| {
                drvs.iter()
                    .filter(|drv_path| {
                        self.derivations
                            .get(*drv_path)
                            .is_some_and(|record| record.group.is_none() && record.system == system)
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if members.is_empty() {
            return AttachAction::None;
        }
        let member_set: HashSet<&String> = members.iter().collect();
        let referenced: HashSet<String> = members
            .iter()
            .filter_map(|member| self.derivations.get(member))
            .flat_map(|record| record.dependencies.iter())
            .filter(|dependency| member_set.contains(dependency))
            .cloned()
            .collect();
        let mut roots: Vec<GroupRoot> = members
            .iter()
            .filter(|member| !referenced.contains(*member))
            .map(|member| self.root(member))
            .collect();
        if roots.is_empty() {
            roots = members.iter().map(|member| self.root(member)).collect();
        }
        let group = self.new_group(members);
        AttachAction::StartGroup {
            group,
            system: system.to_owned(),
            roots,
        }
    }

    fn root(&self, drv_path: &str) -> GroupRoot {
        GroupRoot {
            drv_path: drv_path.to_owned(),
            outputs: self
                .derivations
                .get(drv_path)
                .map(DerivationRecord::output_names)
                .unwrap_or_else(|| vec!["out".to_owned()]),
        }
    }

    fn queue_adhoc(&mut self, drv_path: &str, spec: &BuildSpec, system: &str) -> AttachAction {
        let batch = self.adhoc.entry(system.to_owned()).or_default();
        let opened = batch.members.is_empty();
        if !batch.members.iter().any(|member| member == drv_path) {
            batch.members.push(drv_path.to_owned());
        }
        if let Some(drv_bytes) = &spec.drv_bytes {
            batch.inline_drvs.push(InlineDrvFile {
                path: spec.drv_path.clone(),
                drv_bytes: drv_bytes.clone(),
            });
        }
        batch
            .inline_drvs
            .extend(spec.missing_drv_files.iter().cloned());
        if opened {
            AttachAction::OpenAdhocWindow {
                system: system.to_owned(),
            }
        } else {
            AttachAction::None
        }
    }

    /// Closes the batch window of a system: its members become one group.
    fn take_adhoc_batch(
        &mut self,
        system: &str,
    ) -> Option<(GroupId, Vec<GroupRoot>, Vec<InlineDrvFile>)> {
        let batch = self.adhoc.remove(system)?;
        let members: Vec<String> = batch
            .members
            .into_iter()
            .filter(|member| {
                self.derivations
                    .get(member)
                    .is_some_and(|record| record.group.is_none())
            })
            .collect();
        if members.is_empty() {
            return None;
        }
        let roots = members.iter().map(|member| self.root(member)).collect();
        let group = self.new_group(members);
        Some((group, roots, batch.inline_drvs))
    }

    fn remove_from_group(&mut self, group: GroupId, drv_path: &str) {
        if let Some(record) = self.groups.get_mut(&group) {
            record.members.retain(|member| member != drv_path);
        }
        if let Some(record) = self.derivations.get_mut(drv_path) {
            record.group = None;
        }
    }

    fn fail(&mut self, drv_path: &str, kind: BuildFailureKind, message: String) {
        if let Some(record) = self.derivations.get_mut(drv_path) {
            record.fail(kind, message);
        }
    }

    fn set_aggregate(&mut self, group: GroupId, aggregate: String) {
        if let Some(record) = self.groups.get_mut(&group) {
            record.aggregate = Some(aggregate);
        }
    }

    fn is_aggregate(&self, group: GroupId, drv_path: &str) -> bool {
        self.groups
            .get(&group)
            .is_some_and(|record| record.aggregate.as_deref() == Some(drv_path))
    }

    /// Applies a stderr event; the returned copy-backs are for the caller to run.
    fn apply(&mut self, group: GroupId, event: GraphEvent) -> Vec<CopyBack> {
        let mut copies = Vec::new();
        match &event {
            GraphEvent::Started { drv_path, .. }
            | GraphEvent::Log { drv_path, .. }
            | GraphEvent::Stopped { drv_path }
                if self.is_aggregate(group, drv_path) =>
            {
                return copies;
            }
            GraphEvent::Failed {
                drv_path, message, ..
            } if self.is_aggregate(group, drv_path) => {
                /* The aggregate failing is the group failing: its text is what the members
                 * that never started are reported with. */
                if let Some(record) = self.groups.get_mut(&group) {
                    push_error(&mut record.errors, message.clone());
                }
                return copies;
            }
            _ => {}
        }
        match event {
            GraphEvent::Started { drv_path, host } => {
                let system = self
                    .groups
                    .get(&group)
                    .and_then(|group| group.members.first())
                    .and_then(|member| self.derivations.get(member))
                    .map(|record| record.system.clone())
                    .unwrap_or_default();
                let record = self
                    .derivations
                    .entry(drv_path)
                    .or_insert_with(|| DerivationRecord::new(system));
                if record.group.is_none() {
                    record.group = Some(group);
                }
                if matches!(record.status, DrvStatus::Pending) {
                    record.status = DrvStatus::Building;
                    record.host.clone_from(&host);
                    record.notify(MemberEvent::Started { host });
                }
            }
            GraphEvent::Log { drv_path, line } => {
                if let Some(record) = self.derivations.get_mut(&drv_path) {
                    record.log_tail.push(&line);
                    record.notify(MemberEvent::Log(line));
                }
            }
            GraphEvent::Stopped { drv_path } => {
                if let Some(record) = self.derivations.get_mut(&drv_path)
                    && record.status == DrvStatus::Building
                {
                    match record.failure.clone() {
                        Some(message) => {
                            record.fail(classify_build_error(&message, None), message);
                        }
                        None => {
                            record.status = DrvStatus::Copying;
                            copies.push(CopyBack {
                                drv_path,
                                host: record.host.clone(),
                                substituted: false,
                            });
                        }
                    }
                }
            }
            GraphEvent::Failed {
                drv_path,
                host,
                message,
            } => {
                if let Some(record) = self.derivations.get_mut(&drv_path) {
                    if record.failure.is_none() {
                        record.failure = Some(message.clone());
                    }
                    if record.host.is_none() {
                        record.host = host;
                    }
                    match record.status {
                        DrvStatus::Pending | DrvStatus::Building => {
                            if record.status == DrvStatus::Pending {
                                record.notify(MemberEvent::Started {
                                    host: record.host.clone(),
                                });
                            }
                            record.fail(classify_build_error(&message, None), message);
                        }
                        DrvStatus::Copying
                        | DrvStatus::Realised { .. }
                        | DrvStatus::Failed { .. } => {}
                    }
                } else if let Some(group) = self.groups.get_mut(&group) {
                    push_error(&mut group.errors, message);
                }
            }
            GraphEvent::Error { message } => {
                if let Some(group) = self.groups.get_mut(&group) {
                    push_error(&mut group.errors, message);
                }
            }
        }
        copies
    }

    /// The graph job ended: members it never started are realised elsewhere (success) or lost
    /// (failure); members it left building are lost.
    fn group_exited(&mut self, group: GroupId, exit: GroupExit, now: Instant) -> Vec<CopyBack> {
        let Some(record) = self.groups.get_mut(&group) else {
            return Vec::new();
        };
        record.exited = Some((exit.clone(), now));
        let members = record.members.clone();
        let first_error = record.errors.first().cloned();
        let mut copies = Vec::new();
        for member in members {
            let Some(record) = self.derivations.get_mut(&member) else {
                continue;
            };
            let status = record.status.clone();
            match (status, &exit) {
                (DrvStatus::Pending, GroupExit::Success) => {
                    record.status = DrvStatus::Copying;
                    copies.push(CopyBack {
                        drv_path: member,
                        host: None,
                        substituted: true,
                    });
                }
                (DrvStatus::Pending, GroupExit::Failure(error)) => {
                    let message = format!(
                        "the whole-graph build ended before '{member}' started: {}",
                        first_error.as_deref().unwrap_or(error.as_str())
                    );
                    record.fail(BuildFailureKind::Transient, message);
                }
                (DrvStatus::Building, exit) => {
                    let detail = match exit {
                        GroupExit::Success => "the graph job ended".to_owned(),
                        GroupExit::Failure(error) => {
                            first_error.clone().unwrap_or_else(|| error.clone())
                        }
                    };
                    let message = format!(
                        "the whole-graph build ended while '{member}' was building: {detail}"
                    );
                    record.fail(BuildFailureKind::Transient, message);
                }
                (DrvStatus::Copying | DrvStatus::Realised { .. } | DrvStatus::Failed { .. }, _) => {
                }
            }
        }
        self.prune(now);
        copies
    }

    fn prune(&mut self, now: Instant) {
        let stale: Vec<GroupId> = self
            .groups
            .iter()
            .filter(|(_, group)| {
                group
                    .exited
                    .as_ref()
                    .is_some_and(|(_, at)| now.duration_since(*at) >= GROUP_RETENTION)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            let Some(group) = self.groups.remove(&id) else {
                continue;
            };
            for member in group.members {
                if self
                    .derivations
                    .get(&member)
                    .is_some_and(|record| record.subscribers.is_empty())
                {
                    self.derivations.remove(&member);
                }
            }
        }
    }

    fn copied(&mut self, drv_path: &str, paths: Vec<String>, substituted: bool) {
        if let Some(record) = self.derivations.get_mut(drv_path) {
            record.copied = paths;
            record.status = DrvStatus::Realised { substituted };
            record.notify(MemberEvent::Realised { substituted });
        }
    }

    /// The copied paths of an uploaded derivation can go; the sweep deletes them once nothing
    /// outside the pending set refers to them.
    fn uploaded(&mut self, drv_path: &str) -> bool {
        let Some(record) = self.derivations.get_mut(drv_path) else {
            return false;
        };
        let copied = std::mem::take(&mut record.copied);
        let any = !copied.is_empty();
        self.pending_delete.extend(copied);
        any
    }

    fn deleted(&mut self, paths: &[String]) {
        for path in paths {
            self.pending_delete.remove(path);
        }
        let deleted: HashSet<&String> = paths.iter().collect();
        for record in self.derivations.values_mut() {
            if matches!(record.status, DrvStatus::Realised { .. })
                && record
                    .output_paths()
                    .iter()
                    .any(|path| deleted.contains(path))
            {
                record.reset();
            }
        }
    }
}

fn push_error(errors: &mut Vec<String>, message: String) {
    if errors.len() < MAX_GROUP_ERRORS {
        errors.push(message);
    }
}

struct CopyBack {
    drv_path: String,
    host: Option<String>,
    substituted: bool,
}

// ---------------------------------------------------------------------------------------------
// The manager
// ---------------------------------------------------------------------------------------------

/// A build job's view of its derivation in the graph.
pub(crate) struct Attachment {
    pub(crate) events: mpsc::UnboundedReceiver<MemberEvent>,
}

#[derive(Clone)]
pub struct GraphManager {
    inner: Arc<Inner>,
}

struct Inner {
    settings: NshSettings,
    store: Arc<LocalNixStore>,
    state: Mutex<State>,
    copy_slots: Semaphore,
    /// Copy-backs hold it shared; the deletion sweep holds it exclusively, so no path leaves
    /// the store while `nix copy` registers a referrer of it.
    store_lock: RwLock<()>,
    stop: CancellationToken,
}

/// How long a failed copy-back waits for the failure message of its derivation before it
/// reports the copy error.
const COPY_FAILURE_GRACE: Duration = Duration::from_secs(3);

impl GraphManager {
    pub fn new(settings: NshSettings, store: Arc<LocalNixStore>) -> Self {
        Self {
            inner: Arc::new(Inner {
                copy_slots: Semaphore::new(settings.copy_concurrency.get() as usize),
                settings,
                store,
                state: Mutex::default(),
                store_lock: RwLock::new(()),
                stop: CancellationToken::new(),
            }),
        }
    }

    /// The derivations an evaluation job reported, for grouping its build jobs.
    pub(crate) fn record_discovered(&self, evaluation: &str, derivations: &[DiscoveredDerivation]) {
        self.inner
            .state
            .lock()
            .record_discovered(evaluation, derivations);
    }

    /// Attaches a build job to its derivation and starts whatever graph job it needs.
    pub(crate) fn attach(&self, job: &BuildJob) -> Attachment {
        let (events, action) = self.inner.state.lock().attach(job);
        match action {
            AttachAction::None => {}
            AttachAction::StartGroup {
                group,
                system,
                roots,
            } => {
                let inner = Arc::clone(&self.inner);
                spawn_detached(async move { inner.run_group(group, system, roots).await });
            }
            AttachAction::OpenAdhocWindow { system } => {
                let inner = Arc::clone(&self.inner);
                spawn_detached(async move { inner.run_adhoc_window(system).await });
            }
        }
        Attachment { events }
    }

    /// Whether outputs of the derivation that the worker's store holds came from somewhere other
    /// than a build of this worker's graph jobs. Unknown derivations count as substituted.
    pub(crate) fn substituted(&self, drv_path: &str) -> bool {
        match self
            .inner
            .state
            .lock()
            .derivations
            .get(drv_path)
            .map(|record| &record.status)
        {
            Some(DrvStatus::Realised { substituted }) => *substituted,
            _ => true,
        }
    }

    /// The derivation's outputs are in the cache; its copies can leave the worker's store.
    pub(crate) fn uploaded(&self, drv_path: &str) {
        let any = self.inner.state.lock().uploaded(drv_path);
        if any && self.inner.settings.delete_after_upload {
            let inner = Arc::clone(&self.inner);
            spawn_detached(async move { inner.sweep_deletions().await });
        }
    }

    pub fn shutdown(&self) {
        self.inner.stop.cancel();
    }
}

impl Inner {
    async fn run_adhoc_window(self: Arc<Self>, system: String) {
        tokio::time::sleep(self.settings.batch_window).await;
        let Some((group, roots, inline_drvs)) = self.state.lock().take_adhoc_batch(&system) else {
            return;
        };
        self.write_inline_drvs(inline_drvs).await;
        let mut roots_in_store = Vec::with_capacity(roots.len());
        for root in roots {
            match self.store.has_path(&root.drv_path).await {
                Ok(true) => roots_in_store.push(root),
                Ok(false) => {
                    let message = format!(
                        "the derivation file '{}' is not in the worker's store, and the server sent no usable copy of it",
                        root.drv_path
                    );
                    let mut state = self.state.lock();
                    state.remove_from_group(group, &root.drv_path);
                    state.fail(&root.drv_path, BuildFailureKind::Transient, message);
                }
                Err(error) => {
                    let message = format!(
                        "the worker's store could not be asked for '{}': {error:#}",
                        root.drv_path
                    );
                    let mut state = self.state.lock();
                    state.remove_from_group(group, &root.drv_path);
                    state.fail(&root.drv_path, BuildFailureKind::Transient, message);
                }
            }
        }
        if roots_in_store.is_empty() {
            self.state.lock().groups.remove(&group);
            return;
        }
        self.run_group(group, system, roots_in_store).await;
    }

    /// Writes the derivation files the server sent, dependencies first: the store refuses a
    /// derivation whose references it does not hold.
    async fn write_inline_drvs(&self, mut inline_drvs: Vec<InlineDrvFile>) {
        let mut seen = HashSet::new();
        inline_drvs.retain(|drv| seen.insert(drv.path.clone()));
        loop {
            let mut remaining = Vec::new();
            for drv in inline_drvs {
                match self.store.has_path(&drv.path).await {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => {
                        debug!(path = %drv.path, error = %error, "store lookup of an inline derivation failed");
                        return;
                    }
                }
                match self.store.write_derivation(&drv.path, &drv.drv_bytes).await {
                    Ok(()) => {}
                    Err(error) => {
                        debug!(path = %drv.path, error = %error, "inline derivation not written yet");
                        remaining.push(drv);
                    }
                }
            }
            if remaining.is_empty() || remaining.len() == seen.len() {
                return;
            }
            seen = remaining.iter().map(|drv| drv.path.clone()).collect();
            inline_drvs = remaining;
        }
    }

    async fn run_group(self: Arc<Self>, group: GroupId, system: String, roots: Vec<GroupRoot>) {
        let name = format!("whole-graph-{group}");
        info!(group, %system, roots = roots.len(), "starting the whole-graph build");
        let aggregate = match write_aggregate(&self.settings, &name, &system, &roots).await {
            Ok(aggregate) => aggregate,
            Err(error) => {
                warn!(
                    group,
                    error = format!("{error:#}"),
                    "the aggregate derivation could not be written"
                );
                self.exited(group, GroupExit::Failure(format!("{error:#}")))
                    .await;
                return;
            }
        };
        self.state.lock().set_aggregate(group, aggregate.clone());
        let mut child = match graph_command(&self.settings, &aggregate).spawn() {
            Ok(child) => child,
            Err(error) => {
                warn!(group, error = %error, "the whole-graph nix build could not start");
                self.exited(
                    group,
                    GroupExit::Failure(format!("nix build could not start: {error}")),
                )
                .await;
                return;
            }
        };
        let Some(stderr) = child.stderr.take() else {
            self.exited(
                group,
                GroupExit::Failure("nix build started without a stderr pipe".to_owned()),
            )
            .await;
            return;
        };
        let mut lines = BufReader::new(stderr).lines();
        let mut parser = EventParser::default();
        let mut killed = false;
        loop {
            tokio::select! {
                line = lines.next_line() => match line {
                    Ok(Some(line)) => {
                        if let Some(event) = parser.parse_line(&line) {
                            self.apply(group, event);
                        } else if !line.starts_with("@nix ") {
                            debug!(group, line = %line, "nix build");
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        warn!(group, error = %error, "reading the nix build log failed");
                        break;
                    }
                },
                () = self.stop.cancelled(), if !killed => {
                    killed = true;
                    if let Err(error) = child.start_kill() {
                        debug!(group, error = %error, "kill of the nix build failed");
                    }
                }
            }
        }
        let exit = match child.wait().await {
            Ok(status) if status.success() => GroupExit::Success,
            Ok(status) => GroupExit::Failure(format!("nix build exited with {status}")),
            Err(error) => GroupExit::Failure(format!("nix build could not be waited for: {error}")),
        };
        info!(group, ?exit, "the whole-graph build ended");
        self.exited(group, exit).await;
    }

    fn apply(self: &Arc<Self>, group: GroupId, event: GraphEvent) {
        let copies = self.state.lock().apply(group, event);
        self.start_copies(copies);
    }

    async fn exited(self: &Arc<Self>, group: GroupId, exit: GroupExit) {
        let copies = self.state.lock().group_exited(group, exit, Instant::now());
        self.start_copies(copies);
    }

    fn start_copies(self: &Arc<Self>, copies: Vec<CopyBack>) {
        for copy in copies {
            let inner = Arc::clone(self);
            spawn_detached(async move { inner.copy_back(copy).await });
        }
    }

    async fn copy_back(self: Arc<Self>, copy: CopyBack) {
        let _slot = self.copy_slots.acquire().await;
        let _shared = self.store_lock.read().await;
        let drv_path = copy.drv_path.clone();
        let result = self.copy_outputs(&copy).await;
        match result {
            Ok(paths) => {
                debug!(drv = %drv_path, paths = paths.len(), "outputs copied back");
                self.state.lock().copied(&drv_path, paths, copy.substituted);
            }
            Err(error) => self.resolve_copy_failure(&drv_path, error).await,
        }
    }

    async fn copy_outputs(&self, copy: &CopyBack) -> Result<Vec<String>> {
        let mut paths = self
            .state
            .lock()
            .derivations
            .get(&copy.drv_path)
            .map(DerivationRecord::output_paths)
            .unwrap_or_default();
        if paths.is_empty() {
            paths = output_paths_from_drv_file(&copy.drv_path).await?;
        }
        if paths.is_empty() {
            anyhow::bail!("no output path of '{}' is known", copy.drv_path);
        }
        let valid = self
            .store
            .query_valid_paths(&paths)
            .await
            .unwrap_or_default();
        let missing: Vec<String> = paths
            .iter()
            .filter(|path| !valid.contains(*path))
            .cloned()
            .collect();
        if missing.is_empty() {
            return Ok(paths);
        }
        let source = match &copy.host {
            Some(host) => copy_source(host, &self.settings.ssh_user),
            None => self.settings.store_uri.clone(),
        };
        let output = Command::new(&self.settings.nix_bin)
            .args([
                "--extra-experimental-features",
                "nix-command",
                "copy",
                "--from",
                &source,
                "--no-check-sigs",
            ])
            .args(&missing)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("nix copy from {source}"))?;
        if !output.status.success() {
            anyhow::bail!(
                "nix copy from {source} exited with {}: {}",
                output.status,
                last_lines(&String::from_utf8_lossy(&output.stderr), 8)
            );
        }
        Ok(paths)
    }

    /// A failed copy-back of a derivation that failed is that failure; one of a derivation that
    /// built is a transient error.
    async fn resolve_copy_failure(&self, drv_path: &str, error: anyhow::Error) {
        let recorded = |state: &State| {
            state
                .derivations
                .get(drv_path)
                .and_then(|record| record.failure.clone())
        };
        let mut failure = recorded(&self.state.lock());
        if failure.is_none() {
            tokio::time::sleep(COPY_FAILURE_GRACE).await;
            failure = recorded(&self.state.lock());
        }
        let (kind, message) = match failure {
            Some(message) => (classify_build_error(&message, None), message),
            None => (
                BuildFailureKind::Transient,
                format!("the outputs of '{drv_path}' could not be copied back: {error:#}"),
            ),
        };
        warn!(drv = %drv_path, ?kind, %message, "copy-back failed");
        self.state.lock().fail(drv_path, kind, message);
    }

    /// Deletes the uploaded copies that nothing outside the pending set refers to.
    async fn sweep_deletions(self: Arc<Self>) {
        let _exclusive = self.store_lock.write().await;
        let pending: Vec<String> = self.state.lock().pending_delete.iter().cloned().collect();
        if pending.is_empty() {
            return;
        }
        let valid = match self.store.query_valid_paths(&pending).await {
            Ok(valid) => valid,
            Err(error) => {
                debug!(error = %error, "deletion sweep: the store could not be asked");
                return;
            }
        };
        let gone: Vec<String> = pending
            .iter()
            .filter(|path| !valid.contains(*path))
            .cloned()
            .collect();
        if !gone.is_empty() {
            self.state.lock().deleted(&gone);
        }
        let pending: Vec<String> = pending
            .into_iter()
            .filter(|path| valid.contains(path))
            .collect();
        if pending.is_empty() {
            return;
        }
        let referrers = match referrers_closure(&self.settings.nix_bin, &pending).await {
            Ok(referrers) => referrers,
            Err(error) => {
                debug!(
                    error = format!("{error:#}"),
                    "deletion sweep: referrers unknown"
                );
                return;
            }
        };
        let pending_set: HashSet<&String> = pending.iter().collect();
        if let Some(outside) = referrers.iter().find(|path| !pending_set.contains(path)) {
            debug!(path = %outside, "deletion sweep deferred: a path not uploaded yet refers to a pending one");
            return;
        }
        match delete_paths(&self.settings.nix_bin, &pending).await {
            Ok(()) => {
                info!(
                    paths = pending.len(),
                    "uploaded outputs deleted from the worker's store"
                );
                self.state.lock().deleted(&pending);
            }
            Err(error) => {
                warn!(
                    error = format!("{error:#}"),
                    "deletion of uploaded outputs failed"
                );
            }
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "graph jobs, copy-backs and the batch window outlive the build job that started them; the manager's stop token ends them"
)]
fn spawn_detached<F>(future: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    drop(tokio::spawn(future));
}

// ---------------------------------------------------------------------------------------------
// nix invocations
// ---------------------------------------------------------------------------------------------

/// The server names derivations and outputs by their `hash-name` alone; the manager, the nix
/// log and the aggregate derivation work with full store paths. Empty stays empty (an output
/// without a known path).
fn store_path(hash_name: &str) -> String {
    if hash_name.is_empty() {
        String::new()
    } else {
        nix_store_path(hash_name)
    }
}

/// The Nix expression of the aggregate derivation: an input-addressed derivation whose inputs are
/// the group's roots. `nix eval` writes it into the worker's store and prints its path.
pub(crate) fn aggregate_expression(name: &str, system: &str, roots: &[GroupRoot]) -> String {
    let paths = roots
        .iter()
        .map(|root| root.drv_path.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let context = roots
        .iter()
        .map(|root| {
            format!(
                "{} = {{ outputs = [ {} ]; }};",
                nix_string(&root.drv_path),
                root.outputs
                    .iter()
                    .map(|output| nix_string(output))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "(derivation {{ name = {name}; system = {system}; builder = \"/bin/sh\"; \
         args = [ \"-c\" \": > $out\" ]; preferLocalBuild = false; allowSubstitutes = false; \
         inputs = builtins.appendContext {paths} {{ {context} }}; }}).drvPath",
        name = nix_string(name),
        system = nix_string(system),
        paths = nix_string(&paths),
    )
}

fn nix_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '$' => out.push_str("\\$"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

async fn write_aggregate(
    settings: &NshSettings,
    name: &str,
    system: &str,
    roots: &[GroupRoot],
) -> Result<String> {
    /* `--expr` would put the whole expression on the command line, which exceeds ARG_MAX
     * for a group with thousands of roots; a temporary file carries it instead. */
    let expression = aggregate_expression(name, system, roots);
    let file = tokio::task::spawn_blocking(move || -> Result<tempfile::NamedTempFile> {
        let mut file = tempfile::Builder::new()
            .prefix("whole-graph-aggregate-")
            .suffix(".nix")
            .tempfile()?;
        std::io::Write::write_all(&mut file, expression.as_bytes())?;
        Ok(file)
    })
    .await
    .context("writing the aggregate expression")??;
    let output = Command::new(&settings.nix_bin)
        .args([
            "--extra-experimental-features",
            "nix-command",
            "eval",
            "--raw",
            "--file",
        ])
        .arg(file.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .context("nix eval of the aggregate derivation")?;
    if !output.status.success() {
        anyhow::bail!(
            "nix eval of the aggregate derivation exited with {}: {}",
            output.status,
            last_lines(&String::from_utf8_lossy(&output.stderr), 8)
        );
    }
    let drv_path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !drv_path.starts_with("/nix/store/") || !drv_path.ends_with(".drv") {
        anyhow::bail!("nix eval printed no derivation path: {drv_path:?}");
    }
    Ok(drv_path)
}

pub(crate) fn graph_command(settings: &NshSettings, aggregate: &str) -> Command {
    let mut command = Command::new(&settings.nix_bin);
    command.args(graph_args(settings, aggregate));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

pub(crate) fn graph_args(settings: &NshSettings, aggregate: &str) -> Vec<String> {
    let mut args: Vec<String> = [
        "--extra-experimental-features",
        "nix-command",
        "build",
        "--store",
        &settings.store_uri,
        "--eval-store",
        "auto",
        "--log-format",
        "internal-json",
        "--print-build-logs",
        "--no-link",
        "--keep-going",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    if settings.remote_building {
        args.extend(["--option", "remote-building", "true"].map(str::to_owned));
    }
    if settings.node_max_jobs > 0 {
        args.extend([
            "--option".to_owned(),
            "node-max-jobs".to_owned(),
            settings.node_max_jobs.to_string(),
        ]);
    }
    args.extend(settings.extra_nix_args.iter().cloned());
    args.push(format!("{aggregate}^out"));
    args
}

/// The store to copy a node's outputs from: the node over `ssh-ng://`, unless the activity named
/// a store URI already.
fn copy_source(host: &str, ssh_user: &str) -> String {
    if host.contains("://") {
        return host.to_owned();
    }
    if ssh_user.is_empty() {
        format!("ssh-ng://{host}")
    } else {
        format!("ssh-ng://{ssh_user}@{host}")
    }
}

async fn output_paths_from_drv_file(drv_path: &str) -> Result<Vec<String>> {
    let bytes = tokio::fs::read(nix_store_path(drv_path))
        .await
        .with_context(|| format!("read {drv_path}"))?;
    let drv = gradient_derivation::parse_drv(&bytes)?;
    Ok(drv
        .outputs
        .iter()
        .filter(|output| !output.path.is_empty())
        .map(|output| output.path.clone())
        .collect())
}

fn sibling_binary(nix_bin: &str, name: &str) -> String {
    match Path::new(nix_bin).parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(name).to_string_lossy().into_owned(),
        _ => name.to_owned(),
    }
}

async fn referrers_closure(nix_bin: &str, paths: &[String]) -> Result<HashSet<String>> {
    let output = Command::new(sibling_binary(nix_bin, "nix-store"))
        .args(["--query", "--referrers-closure"])
        .args(paths)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .context("nix-store --query --referrers-closure")?;
    if !output.status.success() {
        anyhow::bail!(
            "nix-store --query --referrers-closure exited with {}: {}",
            output.status,
            last_lines(&String::from_utf8_lossy(&output.stderr), 4)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

async fn delete_paths(nix_bin: &str, paths: &[String]) -> Result<()> {
    let output = Command::new(nix_bin)
        .args([
            "--extra-experimental-features",
            "nix-command",
            "store",
            "delete",
        ])
        .args(paths)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .context("nix store delete")?;
    if !output.status.success() {
        anyhow::bail!(
            "nix store delete exited with {}: {}",
            output.status,
            last_lines(&String::from_utf8_lossy(&output.stderr), 4)
        );
    }
    Ok(())
}

fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_wire::messages::{BuildRequirement, BuildSpecKind, DerivationOutput};

    const A: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a.drv";
    const B: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b.drv";
    const C: &str = "/nix/store/cccccccccccccccccccccccccccccccc-c.drv";
    const A_OUT: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a";
    const B_OUT: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b";
    const C_OUT: &str = "/nix/store/cccccccccccccccccccccccccccccccc-c";

    fn parse_all(lines: &[&str]) -> Vec<GraphEvent> {
        let mut parser = EventParser::default();
        lines
            .iter()
            .filter_map(|line| parser.parse_line(line))
            .collect()
    }

    #[test]
    fn an_nsh_build_activity_its_log_and_its_stop_map_to_one_derivation() {
        let events = parse_all(&[
            r#"@nix {"action":"start","id":7,"level":4,"parent":1,"text":"building 3 derivations on 'node-1', up to 8 at a time (x86_64-linux)","type":0}"#,
            &format!(
                r#"@nix {{"action":"start","id":8,"level":4,"parent":7,"text":"building '{A}' on 'node-1'","type":0}}"#
            ),
            r#"@nix {"action":"result","id":8,"type":101,"fields":["unpacking sources"]}"#,
            r#"@nix {"action":"result","id":8,"type":105,"fields":[1,3,0,0]}"#,
            r#"@nix {"action":"result","id":8,"type":101,"fields":["building"]}"#,
            r#"@nix {"action":"stop","id":8}"#,
            r#"@nix {"action":"stop","id":7}"#,
        ]);

        assert_eq!(
            events,
            vec![
                GraphEvent::Started {
                    drv_path: A.to_owned(),
                    host: Some("node-1".to_owned()),
                },
                GraphEvent::Log {
                    drv_path: A.to_owned(),
                    line: "unpacking sources".to_owned(),
                },
                GraphEvent::Log {
                    drv_path: A.to_owned(),
                    line: "building".to_owned(),
                },
                GraphEvent::Stopped {
                    drv_path: A.to_owned(),
                },
            ]
        );
    }

    #[test]
    fn interleaved_derivations_keep_their_own_logs() {
        let events = parse_all(&[
            &format!(
                r#"@nix {{"action":"start","id":1,"level":4,"parent":0,"text":"building '{A}' on 'n1'","type":0}}"#
            ),
            &format!(
                r#"@nix {{"action":"start","id":2,"level":4,"parent":0,"text":"building '{B}' on 'n2'","type":0}}"#
            ),
            r#"@nix {"action":"result","id":2,"type":101,"fields":["b says hi"]}"#,
            r#"@nix {"action":"result","id":1,"type":101,"fields":["a says hi"]}"#,
            r#"@nix {"action":"stop","id":2}"#,
            r#"@nix {"action":"result","id":1,"type":101,"fields":["a again"]}"#,
            r#"@nix {"action":"stop","id":1}"#,
        ]);

        let of = |drv: &str| -> Vec<&GraphEvent> {
            events
                .iter()
                .filter(|event| match event {
                    GraphEvent::Started { drv_path, .. }
                    | GraphEvent::Log { drv_path, .. }
                    | GraphEvent::Stopped { drv_path }
                    | GraphEvent::Failed { drv_path, .. } => drv_path == drv,
                    GraphEvent::Error { .. } => false,
                })
                .collect()
        };
        assert_eq!(of(A).len(), 4);
        assert_eq!(of(B).len(), 3);
        assert!(matches!(of(B)[1], GraphEvent::Log { line, .. } if line == "b says hi"));
        assert!(matches!(of(A)[2], GraphEvent::Log { line, .. } if line == "a again"));
    }

    #[test]
    fn a_daemon_build_activity_names_the_derivation_in_its_fields() {
        let events = parse_all(&[&format!(
            r#"@nix {{"action":"start","id":3,"level":3,"parent":0,"text":"building '{A}'","type":105,"fields":["{A}","",1,1]}}"#
        )]);

        assert_eq!(
            events,
            vec![GraphEvent::Started {
                drv_path: A.to_owned(),
                host: None,
            }]
        );
    }

    #[test]
    fn a_remote_daemon_build_activity_names_its_machine() {
        let events = parse_all(&[&format!(
            r#"@nix {{"action":"start","id":3,"level":3,"parent":0,"text":"building '{A}' on 'ssh://builder'","type":105,"fields":["{A}","ssh://builder",1,1]}}"#
        )]);

        assert_eq!(
            events,
            vec![GraphEvent::Started {
                drv_path: A.to_owned(),
                host: Some("ssh://builder".to_owned()),
            }]
        );
    }

    #[test]
    fn an_nsh_failure_message_names_the_derivation_and_its_host() {
        let events = parse_all(&[&format!(
            r#"@nix {{"action":"msg","level":0,"msg":"\u001b[31;1merror:\u001b[0m build of '{A}' on 'node-2' failed: builder exited with 1"}}"#
        )]);

        assert_eq!(
            events,
            vec![GraphEvent::Failed {
                drv_path: A.to_owned(),
                host: Some("node-2".to_owned()),
                message: format!("build of '{A}' on 'node-2' failed: builder exited with 1"),
            }]
        );
    }

    #[test]
    fn a_daemon_failure_message_prefers_the_raw_text() {
        let events = parse_all(&[&format!(
            r#"@nix {{"action":"msg","level":0,"msg":"\u001b[31;1merror:\u001b[0m garbage","raw_msg":"builder for '{B}' failed with exit code 2;\nlast 2 log lines:\n> boom\n> bang"}}"#
        )]);

        assert_eq!(
            events,
            vec![GraphEvent::Failed {
                drv_path: B.to_owned(),
                host: None,
                message: format!(
                    "builder for '{B}' failed with exit code 2;\nlast 2 log lines:\n> boom\n> bang"
                ),
            }]
        );
    }

    #[test]
    fn an_error_without_a_derivation_is_a_job_error_and_warnings_are_ignored() {
        let events = parse_all(&[
            r#"@nix {"action":"msg","level":1,"msg":"warning: unknown setting 'remote-building'"}"#,
            r#"@nix {"action":"msg","level":0,"msg":"error: cannot connect to 'node-3': ssh exited with 255"}"#,
            "plain text that is not an event",
        ]);

        assert_eq!(
            events,
            vec![GraphEvent::Error {
                message: "cannot connect to 'node-3': ssh exited with 255".to_owned(),
            }]
        );
    }

    #[test]
    fn a_failure_before_the_stop_wins_over_the_stop() {
        let mut state = State::default();
        let group = state.new_group(vec![A.to_owned()]);
        state.derivations.insert(A.to_owned(), record(A_OUT, group));

        let none = state.apply(
            group,
            GraphEvent::Started {
                drv_path: A.to_owned(),
                host: Some("n".to_owned()),
            },
        );
        assert!(none.is_empty());
        state.apply(
            group,
            GraphEvent::Failed {
                drv_path: A.to_owned(),
                host: None,
                message: "builder exited with 1".to_owned(),
            },
        );
        let copies = state.apply(
            group,
            GraphEvent::Stopped {
                drv_path: A.to_owned(),
            },
        );

        assert!(copies.is_empty());
        assert!(matches!(
            &state.derivations[A].status,
            DrvStatus::Failed { kind: BuildFailureKind::Permanent, message } if message == "builder exited with 1"
        ));
    }

    #[test]
    fn a_stop_without_a_failure_starts_the_copy_back_from_the_host() {
        let mut state = State::default();
        let group = state.new_group(vec![A.to_owned()]);
        state.derivations.insert(A.to_owned(), record(A_OUT, group));
        state.apply(
            group,
            GraphEvent::Started {
                drv_path: A.to_owned(),
                host: Some("node-9".to_owned()),
            },
        );

        let copies = state.apply(
            group,
            GraphEvent::Stopped {
                drv_path: A.to_owned(),
            },
        );

        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].drv_path, A);
        assert_eq!(copies[0].host.as_deref(), Some("node-9"));
        assert!(!copies[0].substituted);
        assert_eq!(state.derivations[A].status, DrvStatus::Copying);
    }

    #[test]
    fn a_member_the_failed_graph_never_started_fails_transiently_with_the_first_error() {
        let mut state = State::default();
        let group = state.new_group(vec![A.to_owned(), B.to_owned()]);
        state.derivations.insert(A.to_owned(), record(A_OUT, group));
        state.derivations.insert(B.to_owned(), record(B_OUT, group));
        state.apply(
            group,
            GraphEvent::Failed {
                drv_path: A.to_owned(),
                host: Some("n".to_owned()),
                message: format!("build of '{A}' on 'n' failed: exit 1"),
            },
        );
        state.apply(
            group,
            GraphEvent::Error {
                message:
                    "1 dependencies of derivation '/nix/store/x-whole-graph-0.drv' failed to build"
                        .to_owned(),
            },
        );

        let copies = state.group_exited(
            group,
            GroupExit::Failure("nix build exited with exit status: 1".to_owned()),
            Instant::now(),
        );

        assert!(copies.is_empty());
        assert!(matches!(
            &state.derivations[A].status,
            DrvStatus::Failed {
                kind: BuildFailureKind::Permanent,
                ..
            }
        ));
        match &state.derivations[B].status {
            DrvStatus::Failed {
                kind: BuildFailureKind::Transient,
                message,
            } => {
                assert!(message.contains(B), "{message}");
                assert!(
                    message.contains("1 dependencies of derivation"),
                    "{message}"
                );
            }
            other => panic!("B: {other:?}"),
        }
    }

    #[test]
    fn a_member_the_successful_graph_never_started_is_copied_as_substituted() {
        let mut state = State::default();
        let group = state.new_group(vec![A.to_owned()]);
        state.derivations.insert(A.to_owned(), record(A_OUT, group));

        let copies = state.group_exited(group, GroupExit::Success, Instant::now());

        assert_eq!(copies.len(), 1);
        assert!(copies[0].substituted);
        assert!(copies[0].host.is_none());
    }

    #[test]
    fn a_late_subscriber_gets_the_start_the_log_tail_and_the_outcome() {
        let mut state = State::default();
        let group = state.new_group(vec![A.to_owned()]);
        state.derivations.insert(A.to_owned(), record(A_OUT, group));
        state.apply(
            group,
            GraphEvent::Started {
                drv_path: A.to_owned(),
                host: Some("n".to_owned()),
            },
        );
        state.apply(
            group,
            GraphEvent::Log {
                drv_path: A.to_owned(),
                line: "hello".to_owned(),
            },
        );
        state.apply(
            group,
            GraphEvent::Stopped {
                drv_path: A.to_owned(),
            },
        );
        state.copied(A, vec![A_OUT.to_owned()], false);

        let (mut events, action) = state.attach(&build_job(A, A_OUT));

        assert_eq!(action, AttachAction::None);
        assert_eq!(
            drain(&mut events),
            vec![
                MemberEvent::Started {
                    host: Some("n".to_owned())
                },
                MemberEvent::Log("hello".to_owned()),
                MemberEvent::Realised { substituted: false },
            ]
        );
    }

    #[test]
    fn the_first_build_job_of_a_known_evaluation_starts_its_group_with_the_roots() {
        let mut state = State::default();
        state.record_discovered(
            "eval-1",
            &[
                discovered(A, A_OUT, &[B]),
                discovered(B, B_OUT, &[]),
                discovered(C, C_OUT, &[]),
            ],
        );

        let (_events, action) = state.attach(&build_job(B, B_OUT));

        let AttachAction::StartGroup {
            group,
            system,
            roots,
        } = action
        else {
            panic!("{action:?}");
        };
        assert_eq!(system, "x86_64-linux");
        let mut root_paths: Vec<&str> = roots.iter().map(|root| root.drv_path.as_str()).collect();
        root_paths.sort_unstable();
        assert_eq!(root_paths, vec![A, C]);
        assert_eq!(roots[0].outputs, vec!["out".to_owned()]);
        for drv in [A, B, C] {
            assert_eq!(state.derivations[drv].group, Some(group));
        }

        let (_events, action) = state.attach(&build_job(A, A_OUT));
        assert_eq!(action, AttachAction::None);
    }

    #[test]
    fn bare_server_names_are_keyed_by_their_full_store_paths() {
        // The server sends `hash-name` strings; every record, root and dependency must carry
        // the full store path the aggregate derivation and the nix log use.
        let bare = |path: &str| path.trim_start_matches("/nix/store/").to_owned();
        let mut state = State::default();
        state.record_discovered(
            "eval-1",
            &[
                discovered(&bare(A), &bare(A_OUT), &[&bare(B)]),
                discovered(&bare(B), &bare(B_OUT), &[]),
            ],
        );
        assert_eq!(state.derivations[A].dependencies, vec![B.to_owned()]);
        assert_eq!(state.derivations[A].outputs, vec![("out".to_owned(), A_OUT.to_owned())]);
        assert!(!state.derivations.contains_key(bare(A).as_str()));

        let (_events, action) = state.attach(&build_job(&bare(B), &bare(B_OUT)));
        let AttachAction::StartGroup { roots, .. } = action else {
            panic!("{action:?}");
        };
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].drv_path, A);
        assert!(aggregate_expression("g", "x86_64-linux", &roots).contains(&format!("\"{A}\"")));

        let (_events, action) = state.attach(&build_job(&bare(C), &bare(C_OUT)));
        let AttachAction::OpenAdhocWindow { .. } = action else {
            panic!("{action:?}");
        };
        assert_eq!(state.adhoc["x86_64-linux"].members, vec![C.to_owned()]);
        assert_eq!(state.derivations[C].outputs, vec![("out".to_owned(), C_OUT.to_owned())]);
    }

    #[test]
    fn derivations_of_another_system_form_their_own_group() {
        let mut state = State::default();
        let mut arm = discovered(C, C_OUT, &[]);
        arm.architecture = "aarch64-linux".to_owned();
        state.record_discovered("eval-1", &[discovered(A, A_OUT, &[]), arm]);

        let (_events, action) = state.attach(&build_job(A, A_OUT));
        let AttachAction::StartGroup { group: x86, .. } = action else {
            panic!("{action:?}");
        };
        assert_eq!(state.derivations[C].group, None);

        let mut job = build_job(C, C_OUT);
        job.requirement.architecture = "aarch64-linux".to_owned();
        let (_events, action) = state.attach(&job);
        let AttachAction::StartGroup {
            group: arm, system, ..
        } = action
        else {
            panic!("{action:?}");
        };
        assert_ne!(x86, arm);
        assert_eq!(system, "aarch64-linux");
    }

    #[test]
    fn unknown_derivations_share_one_batch_window_per_system() {
        let mut state = State::default();

        let (_a, first) = state.attach(&build_job(A, A_OUT));
        let (_b, second) = state.attach(&build_job(B, B_OUT));

        assert_eq!(
            first,
            AttachAction::OpenAdhocWindow {
                system: "x86_64-linux".to_owned()
            }
        );
        assert_eq!(second, AttachAction::None);

        let (group, roots, inline_drvs) = state
            .take_adhoc_batch("x86_64-linux")
            .expect("the window holds two members");
        let mut root_paths: Vec<&str> = roots.iter().map(|root| root.drv_path.as_str()).collect();
        root_paths.sort_unstable();
        assert_eq!(root_paths, vec![A, B]);
        assert_eq!(inline_drvs.len(), 2);
        assert_eq!(state.derivations[A].group, Some(group));
        assert!(state.take_adhoc_batch("x86_64-linux").is_none());

        let (_c, third) = state.attach(&build_job(C, C_OUT));
        assert_eq!(
            third,
            AttachAction::OpenAdhocWindow {
                system: "x86_64-linux".to_owned()
            }
        );
    }

    #[test]
    fn the_aggregate_expression_names_every_root_output() {
        let expression = aggregate_expression(
            "whole-graph-3",
            "x86_64-linux",
            &[
                GroupRoot {
                    drv_path: A.to_owned(),
                    outputs: vec!["out".to_owned(), "dev".to_owned()],
                },
                GroupRoot {
                    drv_path: B.to_owned(),
                    outputs: vec!["out".to_owned()],
                },
            ],
        );

        assert!(
            expression
                .starts_with("(derivation { name = \"whole-graph-3\"; system = \"x86_64-linux\";")
        );
        assert!(expression.contains(&format!("\"{A}\" = {{ outputs = [ \"out\" \"dev\" ]; }};")));
        assert!(expression.contains(&format!("\"{B}\" = {{ outputs = [ \"out\" ]; }};")));
        assert!(expression.contains(&format!("builtins.appendContext \"{A} {B}\"")));
        assert!(expression.ends_with(".drvPath"));
        assert!(expression.contains("args = [ \"-c\" \": > $out\" ]"));
    }

    #[test]
    fn the_graph_build_arguments_follow_the_settings() {
        let settings = NshSettings {
            store_uri: "nsh://".to_owned(),
            nix_bin: "nix".to_owned(),
            ssh_user: String::new(),
            remote_building: true,
            node_max_jobs: 4,
            extra_nix_args: vec![
                "--option".to_owned(),
                "nsh-partition".to_owned(),
                "x".to_owned(),
            ],
            batch_window: Duration::from_secs(5),
            copy_concurrency: NonZeroU32::new(8).unwrap(),
            delete_after_upload: true,
        };

        let args = graph_args(&settings, "/nix/store/x-whole-graph-0.drv");

        assert_eq!(args[2], "build");
        assert_eq!(&args[3..5], ["--store", "nsh://"]);
        assert!(
            args.windows(3)
                .any(|w| w == ["--option", "remote-building", "true"])
        );
        assert!(
            args.windows(3)
                .any(|w| w == ["--option", "node-max-jobs", "4"])
        );
        assert!(
            args.windows(3)
                .any(|w| w == ["--option", "nsh-partition", "x"])
        );
        assert_eq!(args.last().unwrap(), "/nix/store/x-whole-graph-0.drv^out");
        assert!(args.contains(&"--no-link".to_owned()));
    }

    #[test]
    fn an_uploaded_derivation_queues_its_copies_and_a_deletion_resets_it() {
        let mut state = State::default();
        let group = state.new_group(vec![A.to_owned()]);
        state.derivations.insert(A.to_owned(), record(A_OUT, group));
        state.copied(A, vec![A_OUT.to_owned()], false);

        assert!(state.uploaded(A));
        assert_eq!(state.pending_delete.iter().collect::<Vec<_>>(), vec![A_OUT]);

        state.deleted(&[A_OUT.to_owned()]);

        assert!(state.pending_delete.is_empty());
        assert_eq!(state.derivations[A].status, DrvStatus::Pending);
        assert_eq!(state.derivations[A].group, None);
    }

    #[test]
    fn the_log_tail_keeps_the_last_lines() {
        let mut tail = LogTail::default();
        for i in 0..(LOG_TAIL_LINES + 5) {
            tail.push(&format!("line {i}"));
        }
        assert_eq!(tail.lines.len(), LOG_TAIL_LINES);
        assert_eq!(tail.lines.front().unwrap(), "line 5");
    }

    #[test]
    fn the_copy_source_is_the_node_over_ssh_ng_unless_it_is_a_store_uri() {
        assert_eq!(copy_source("node-1", ""), "ssh-ng://node-1");
        assert_eq!(copy_source("node-1", "nix"), "ssh-ng://nix@node-1");
        assert_eq!(copy_source("ssh://builder", "nix"), "ssh://builder");
    }

    #[test]
    fn the_aggregate_derivation_leaves_no_record() {
        let mut state = State::default();
        let group = state.new_group(vec![A.to_owned()]);
        state.derivations.insert(A.to_owned(), record(A_OUT, group));
        state.set_aggregate(group, C.to_owned());

        let copies = state.apply(
            group,
            GraphEvent::Started {
                drv_path: C.to_owned(),
                host: Some("n".to_owned()),
            },
        );
        let more = state.apply(
            group,
            GraphEvent::Stopped {
                drv_path: C.to_owned(),
            },
        );

        assert!(copies.is_empty() && more.is_empty());
        assert!(!state.derivations.contains_key(C));
    }

    #[test]
    fn ansi_sequences_are_dropped() {
        assert_eq!(
            strip_ansi("\u{1b}[31;1merror:\u{1b}[0m plain"),
            "error: plain"
        );
    }

    fn record(out: &str, group: GroupId) -> DerivationRecord {
        let mut record = DerivationRecord::new("x86_64-linux".to_owned());
        record.outputs = vec![("out".to_owned(), out.to_owned())];
        record.group = Some(group);
        record
    }

    fn discovered(drv: &str, out: &str, dependencies: &[&str]) -> DiscoveredDerivation {
        DiscoveredDerivation {
            drv_path: drv.to_owned(),
            outputs: vec![DerivationOutput {
                name: "out".to_owned(),
                path: out.to_owned(),
            }],
            dependencies: dependencies.iter().map(|d| (*d).to_owned()).collect(),
            architecture: "x86_64-linux".to_owned(),
            ..Default::default()
        }
    }

    fn build_job(drv: &str, out: &str) -> BuildJob {
        BuildJob {
            build: BuildSpec {
                build_id: format!("build-{}", &drv[11..15]),
                drv_path: drv.to_owned(),
                kind: BuildSpecKind::Build,
                outputs: vec![DerivationOutput {
                    name: "out".to_owned(),
                    path: out.to_owned(),
                }],
                drv_bytes: Some(b"Derive(...)".to_vec()),
                ..Default::default()
            },
            requirement: BuildRequirement {
                architecture: "x86_64-linux".to_owned(),
                required_features: Vec::new(),
            },
        }
    }

    fn drain(events: &mut mpsc::UnboundedReceiver<MemberEvent>) -> Vec<MemberEvent> {
        let mut out = Vec::new();
        while let Ok(event) = events.try_recv() {
            out.push(event);
        }
        out
    }
}
