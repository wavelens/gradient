/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::dependencies::{EvalDependencySource, Imports};
use super::eval_cache_sharing::{EVAL_CACHE_FLUSH_INTERVAL, EvalCacheSharing, share_eval_cache};
use super::eval_derivation_report_batches::{
    DerivationRecordsWaitingForInputs, EVAL_BATCH_SIZE, discovered_derivation_encoded_size,
};
use super::progress_report::report_thunks_during;
use crate::nix::wildcard_walk;
use crate::worker_pool::WorkerPoolResolver;
use anyhow::{Context, Result};
use futures::future::{BoxFuture, FutureExt as _};
use futures::stream::{FuturesOrdered, FuturesUnordered, StreamExt as _};
use gradient_derivation::parse_drv;
use gradient_eval::pool::{EvalPoolConfig, MemoryGuard};
use gradient_sources::{
    AttrError, DerivationResolver, FlakeDiscovery, FlakeEvalTarget, Resolved, ResolvedDerivation,
    ShardSpec,
};
use gradient_types::fetch_source_allowlist_and_request_validation::{
    ValidatedFlakeLock, check_flake_input_override_is_remote,
};
use gradient_util::error_cause_chain_formatting::redact_and_truncate;
use gradient_wire::PROTO_VERSIONS;
use gradient_wire::codec::Proto as _;
use gradient_wire::messages::{
    DiscoveredDerivation, EvalAttrCost, EvalStatsReport, FlakeJob, FlakeOutputNode, FlakeSource,
    MAX_PROTO_BATCH_BYTES, chunk_by_encoded_size,
};
use gradient_wire::types::{
    DependencyDescriptionQuery, DerivationMetaReport, EvalMessageLevel, ExecSpec, License,
    attr_eval_source, exec_image_attr,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

fn abort_err() -> anyhow::Error {
    crate::executor::failure::JobAborted("evaluation aborted by server".to_owned()).into()
}

async fn unless_aborted<T>(
    abort: &mut super::AbortSignal,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        () = abort.aborted() => Err(abort_err()),
        out = work => out,
    }
}

#[derive(Debug)]
pub struct CorruptEvalCache {
    pub fingerprint: String,
}

impl std::fmt::Display for CorruptEvalCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "corrupt eval-cache blob {}", self.fingerprint)
    }
}
impl std::error::Error for CorruptEvalCache {}

fn is_corrupt_eval_cache_error(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("database disk image is malformed")
        || m.contains("file is not a database")
        || m.contains("no such table")
}

fn eval_cache_fingerprint_from_error(msg: &str) -> Option<String> {
    const MARKER: &str = "eval-cache-v6/";
    let rest = &msg[msg.find(MARKER)? + MARKER.len()..];
    let fp = &rest[..rest.find(".sqlite")?];
    (!fp.is_empty() && fp.bytes().all(|b| b.is_ascii_hexdigit())).then(|| fp.to_string())
}

fn corrupt_eval_cache(msg: &str) -> Option<CorruptEvalCache> {
    if !is_corrupt_eval_cache_error(msg) {
        return None;
    }
    eval_cache_fingerprint_from_error(msg).map(|fingerprint| CorruptEvalCache { fingerprint })
}

async fn find_own_corrupt_cache_error(
    resolver: &dyn DerivationResolver,
    job: &FlakeJob,
    local_flake_path: Option<&str>,
    messages: Vec<&str>,
) -> Option<CorruptEvalCache> {
    let named: Vec<CorruptEvalCache> = messages
        .into_iter()
        .filter_map(corrupt_eval_cache)
        .collect();
    if named.is_empty() {
        return None;
    }

    let own = async {
        let eval_target = build_job_eval_target(job, local_flake_path).await?;
        resolver.fingerprint(&eval_target).await
    }
    .await
    .inspect_err(|e| debug!(error = %e, "no fingerprint to compare a corrupt eval-cache with"))
    .ok()
    .flatten()?;
    named.into_iter().find(|corrupt| corrupt.fingerprint == own)
}

async fn recognise_corrupt_cache(
    resolver: &dyn DerivationResolver,
    job: &FlakeJob,
    local_flake_path: Option<&str>,
    error: anyhow::Error,
) -> anyhow::Error {
    let message = format!("{error:#}");
    match find_own_corrupt_cache_error(resolver, job, local_flake_path, vec![&message]).await {
        Some(corrupt) => anyhow::Error::new(corrupt).context(message),
        None => error,
    }
}

pub(super) fn corrupt_cache_in(error: &anyhow::Error) -> Option<&CorruptEvalCache> {
    error.downcast_ref::<CorruptEvalCache>().or_else(|| {
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<CorruptEvalCache>())
    })
}

pub(super) async fn drop_corrupt_cache(
    resolver: &dyn DerivationResolver,
    cache_dir: &str,
    corrupt: &CorruptEvalCache,
) {
    warn!(fingerprint = %corrupt.fingerprint, "eval-cache corrupt; dropping local blob + recycling eval workers");
    delete_eval_cache_blob(&eval_cache_file(cache_dir, &corrupt.fingerprint)).await;
    resolver.release_all_idle_evaluators().await;
}

async fn delete_eval_cache_blob(sqlite_path: &str) {
    for suffix in ["", "-wal", "-shm"] {
        let p = format!("{sqlite_path}{suffix}");
        match tokio::fs::remove_file(&p).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(path = %p, error = %e, "failed to delete corrupt eval-cache blob"),
        }
    }
}

const MAX_ATTR_NAME_LEN: usize = 1024;
const MAX_ENCODED_ATTRIBUTE_BYTES: usize = 4 << 20;
const MAX_INDIVIDUAL_ATTRIBUTE_ERRORS: usize = 1000;
const MAX_WARNINGS: usize = 200;
const DRV_READ_CONCURRENCY: usize = 256;
const KNOWN_QUERIES_IN_FLIGHT: usize = 8;
const ROOT_QUERIES_IN_FLIGHT: usize = KNOWN_QUERIES_IN_FLIGHT / 2;

use crate::proto::job::JobUpdater;
use crate::traits::{DrvReader, FsDrvReader, JobReporter};

pub struct WorkerEvaluator {
    resolver: Arc<WorkerPoolResolver>,
    eval_cache_share: bool,
}

impl WorkerEvaluator {
    pub(crate) fn resolver(&self) -> &Arc<WorkerPoolResolver> {
        &self.resolver
    }

    pub fn new(
        fork_workers: NonZeroUsize,
        max_eval_rss: u64,
        memory: MemoryGuard,
        eval_cache_dir: String,
        eval_cache_share: bool,
        eval_metrics: bool,
        request_timeout: Option<Duration>,
    ) -> Self {
        let resolver = Arc::new(WorkerPoolResolver::new(
            fork_workers.get(),
            max_eval_rss,
            memory,
            eval_cache_dir,
            gradient_util::trace_file::active_dir().map(|dir| dir.to_string_lossy().into_owned()),
            eval_metrics,
            request_timeout,
        ));

        Self {
            resolver,
            eval_cache_share,
        }
    }

    pub(crate) fn evaluator_for_single_evaluation_job_with_own_statistics(
        &self,
        drv_reader: Arc<FsDrvReader>,
    ) -> Self {
        Self {
            resolver: Arc::new(
                self.resolver
                    .evaluation_resolver_with_own_statistics(drv_reader),
            ),
            eval_cache_share: self.eval_cache_share,
        }
    }

    pub(super) fn new_with_own_pool(config: EvalPoolConfig) -> Self {
        Self {
            resolver: Arc::new(WorkerPoolResolver::from_config(config)),
            eval_cache_share: false,
        }
    }

    pub async fn shutdown(&self) {
        self.resolver.shutdown().await;
    }
}

pub(super) fn make_thunk_count_since_call(evaluator: &WorkerEvaluator) -> impl Fn() -> u64 {
    let thunks = evaluator.resolver.live_thunks();
    let before = thunks.total();
    move || thunks.total().saturating_sub(before)
}

impl Clone for WorkerEvaluator {
    fn clone(&self) -> Self {
        Self {
            resolver: self.resolver.clone(),
            eval_cache_share: self.eval_cache_share,
        }
    }
}

pub fn required_local_source(source: &FlakeSource) -> Option<&str> {
    match source {
        FlakeSource::Cached { store_path, .. } => Some(store_path.as_str()),
        FlakeSource::Repository { .. } => None,
    }
}

#[tracing::instrument(level = "debug", skip_all)]
pub async fn evaluate_derivations(
    evaluator: &WorkerEvaluator,
    drv_reader: &FsDrvReader,
    job: &FlakeJob,
    local_flake_path: Option<&str>,
    updater: &mut JobUpdater,
    abort: &mut super::AbortSignal,
) -> Result<()> {
    let start = Instant::now();
    let eval_target = build_job_eval_target(job, local_flake_path).await?;
    let sharing = match eval_cache_fingerprint(evaluator, &eval_target).await {
        Some(fingerprint) => {
            let path = PathBuf::from(eval_cache_path(evaluator, &fingerprint));
            share_eval_cache(path, updater, fingerprint).await
        }
        None => None,
    };

    let thunks = make_thunk_count_since_call(evaluator);
    let sink = updater.eval_progress_sink();
    let evaluation = report_thunks_during(
        &*sink,
        thunks,
        evaluate_derivations_with(
            &*evaluator.resolver,
            drv_reader,
            job,
            local_flake_path,
            updater,
            abort,
            sharing.as_ref(),
        ),
    );
    let evaluated = match sharing.as_ref() {
        Some(sharing) => {
            sharing
                .beside_flusher(EVAL_CACHE_FLUSH_INTERVAL, evaluation)
                .await
        }
        None => evaluation.await,
    };
    let EvalOutcome { flake_nodes } = match evaluated {
        Ok(outcome) => outcome,
        Err(e) => {
            if let Some(corrupt) = corrupt_cache_in(&e) {
                drop(sharing);
                let cache_dir = evaluator.resolver.eval_cache_dir();
                drop_corrupt_cache(&*evaluator.resolver, cache_dir, corrupt).await;
            }
            return Err(e);
        }
    };

    let totals = evaluator.resolver.take_eval_stats();
    if totals.total_thunks > 0 || !totals.per_entry_point.is_empty() {
        let report = build_eval_stats_report(
            totals,
            flake_nodes,
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        if let Err(e) = updater.report_eval_stats(report).await {
            warn!(error = %e, "failed to send eval stats report");
        }
    }

    if let Some(sharing) = sharing.as_ref() {
        sharing.flush().await;
    }

    Ok(())
}

pub(super) async fn release_evaluators_after_evaluation<T>(
    resolver: &dyn DerivationResolver,
    evaluation: impl Future<Output = Result<T>>,
) -> Result<T> {
    let result = evaluation.await;
    resolver.release_evaluators().await;
    result
}

pub async fn evaluate_dependency_descriptions(
    evaluator: &WorkerEvaluator,
    drv_reader: &FsDrvReader,
    job: &FlakeJob,
    query: &DependencyDescriptionQuery,
    local_flake_path: Option<&str>,
    updater: &mut JobUpdater,
    abort: &mut super::AbortSignal,
) -> Result<()> {
    let thunks = make_thunk_count_since_call(evaluator);
    let sink = updater.eval_progress_sink();
    report_thunks_during(
        &*sink,
        thunks,
        evaluate_dependency_descriptions_with(
            &*evaluator.resolver,
            drv_reader,
            job,
            query,
            local_flake_path,
            updater,
            abort,
        ),
    )
    .await
}

async fn evaluate_dependency_descriptions_with(
    resolver: &dyn DerivationResolver,
    drv_reader: &dyn DrvReader,
    job: &FlakeJob,
    query: &DependencyDescriptionQuery,
    local_flake_path: Option<&str>,
    updater: &mut dyn JobReporter,
    abort: &mut super::AbortSignal,
) -> Result<()> {
    if abort.is_aborted() {
        return Err(abort_err());
    }
    updater.report_evaluating_flake().await?;

    let eval_target = build_job_eval_target(job, local_flake_path).await?;
    let imports = Imports::new(&*updater, drv_reader, abort.clone());
    let dependencies = EvalDependencySource::new(imports);
    let describe = resolver.dependency_descriptions(&eval_target, query.clone(), &dependencies);
    let descriptions = unless_aborted(abort, describe).await?;
    resolver.release_evaluators().await;

    let encoded_size = |description: &DerivationMetaReport| {
        description
            .encoded_size(*PROTO_VERSIONS.end())
            .unwrap_or(usize::MAX)
    };
    let trim_package_row = |description: DerivationMetaReport| {
        let bytes = encoded_size(&description);
        if bytes <= MAX_PROTO_BATCH_BYTES {
            return description;
        }
        let drv_path = description.drv_path;
        warn!(%drv_path, bytes, "The package description is too large to send. Only the derivation path can go out.");
        DerivationMetaReport {
            drv_path,
            ..Default::default()
        }
    };
    let sendable = descriptions.into_iter().map(trim_package_row).collect();
    for batch in chunk_by_encoded_size(sendable, MAX_PROTO_BATCH_BYTES, encoded_size) {
        updater.report_package_descriptions(batch).await?;
    }
    Ok(())
}

pub(super) fn eval_cache_path(evaluator: &WorkerEvaluator, fingerprint: &str) -> String {
    eval_cache_file(evaluator.resolver.eval_cache_dir(), fingerprint)
}

fn eval_cache_file(cache_dir: &str, fingerprint: &str) -> String {
    format!("{cache_dir}/eval-cache-v6/{fingerprint}.sqlite")
}

pub(super) async fn eval_cache_fingerprint(
    evaluator: &WorkerEvaluator,
    eval_target: &FlakeEvalTarget,
) -> Option<String> {
    if !evaluator.eval_cache_share {
        return None;
    }

    evaluator
        .resolver
        .fingerprint(eval_target)
        .await
        .unwrap_or_else(|e| {
            warn!(error = %e, "eval-cache fingerprint failed; evaluating local-only");
            None
        })
}

pub(super) async fn build_job_eval_target(
    job: &FlakeJob,
    local_flake_path: Option<&str>,
) -> Result<FlakeEvalTarget> {
    Ok(FlakeEvalTarget {
        repository: build_flake_url(job, local_flake_path),
        input_overrides: eval_input_overrides(
            job,
            local_flake_path.or_else(|| required_local_source(&job.source)),
        )
        .await?,
        nix_evaluation_fetch_url_access: job.nix_evaluation_fetch_url_access.clone(),
    })
}

fn build_flake_url(job: &FlakeJob, local_flake_path: Option<&str>) -> String {
    with_flake_dir(
        source_flake_url(job, local_flake_path),
        job.flake_dir.as_deref(),
    )
}

fn source_flake_url(job: &FlakeJob, local_flake_path: Option<&str>) -> String {
    let store_path = match (local_flake_path, &job.source) {
        (Some(path), _) => path,
        (None, FlakeSource::Cached { store_path, .. }) => store_path,
        (None, FlakeSource::Repository { url, commit, .. }) => {
            return gradient_types::NixFlakeUrl::new(url, commit)
                .map(|u| u.to_string())
                .unwrap_or_else(|_| url.clone());
        }
    };
    match job.source.commit() {
        Some(commit) => format!("path:{store_path}?rev={commit}"),
        None => format!("path:{store_path}"),
    }
}

pub(super) fn with_flake_dir(flake_ref: String, flake_dir: Option<&str>) -> String {
    match flake_dir {
        None => flake_ref,
        Some(dir) if flake_ref.contains('?') => format!("{flake_ref}&dir={dir}"),
        Some(dir) => format!("{flake_ref}?dir={dir}"),
    }
}

async fn eval_input_overrides(
    job: &FlakeJob,
    local_flake_path: Option<&str>,
) -> Result<Vec<(String, String)>> {
    let lock = match local_flake_path {
        Some(path) => super::fetch::read_optional_flake_lock_file_from_local_store_path(
            path,
            job.flake_dir.as_deref(),
        )
        .await?
        .map(|bytes| ValidatedFlakeLock::parse(bytes, job.flake_dir.as_deref()))
        .transpose()?,
        None => None,
    };
    let declared: std::collections::BTreeSet<String> = lock
        .as_ref()
        .and_then(|lock| {
            let lock = lock.parsed_json_value();
            let root = lock.get("root").and_then(|v| v.as_str()).unwrap_or("root");
            lock.get("nodes")
                .and_then(|n| n.get(root))
                .and_then(|r| r.get("inputs"))
                .and_then(|i| i.as_object())
                .map(|o| o.keys().cloned().collect())
        })
        .unwrap_or_default();

    let overrides: Vec<(String, String)> = if declared.is_empty() {
        job.input_overrides
            .iter()
            .filter(|o| !gradient_util::glob::is_pattern(&o.input_name))
            .filter_map(|o| o.url.clone().map(|u| (o.input_name.clone(), u)))
            .collect()
    } else {
        let raw: Vec<(String, Option<String>)> = job
            .input_overrides
            .iter()
            .map(|o| (o.input_name.clone(), o.url.clone()))
            .collect();
        let (resolved, _warnings) = gradient_util::glob::expand_overrides(&raw, &declared);
        resolved
            .into_iter()
            .filter_map(|(n, url)| url.map(|u| (n, u)))
            .collect()
    };
    for (name, flake_ref) in &overrides {
        check_flake_input_override_is_remote(name, flake_ref)?;
    }
    Ok(overrides)
}

#[tracing::instrument(level = "debug", skip_all, fields(size = wave.len()))]
async fn parse_drv_wave(
    drv_reader: &dyn DrvReader,
    wave: &[Queued],
) -> Result<Vec<(gradient_derivation::Derivation, Vec<u8>)>> {
    let mut futs: FuturesUnordered<_> = wave
        .iter()
        .enumerate()
        .map(|(i, queued)| {
            let drv_path = queued.drv_path().to_owned();
            async move {
                let bytes = drv_reader.read_drv(&drv_path).await.with_context(|| {
                    format!(
                        "read .drv {drv_path} during closure walk; aborting eval \
                         to avoid silently dropping dependencies"
                    )
                })?;
                let parsed = parse_drv(&bytes).with_context(|| {
                    format!(
                        "parse .drv {drv_path} during closure walk; aborting eval \
                         to avoid silently dropping dependencies"
                    )
                })?;
                Ok::<_, anyhow::Error>((i, (parsed, bytes)))
            }
        })
        .collect();

    let mut slots: Vec<Option<(gradient_derivation::Derivation, Vec<u8>)>> =
        (0..wave.len()).map(|_| None).collect();
    while let Some(result) = futs.next().await {
        let (i, drv) = result?;
        slots[i] = Some(drv);
    }

    Ok(slots
        .into_iter()
        .map(|s| s.expect("every wave slot was filled"))
        .collect())
}

const PUBLISH_BACKLOG: usize = 64;

#[derive(Default)]
struct Flush {
    paths: Vec<(String, Option<u64>)>,
    concurrent_paths: Vec<(String, Option<u64>)>,
    derivations: Vec<DiscoveredDerivation>,
}

async fn publish(reporter: &dyn JobReporter, mut flushes: mpsc::Receiver<Flush>) -> Result<()> {
    let mut pushed = HashSet::new();
    let mut pushes = FuturesOrdered::new();
    let mut concurrent_source_uploads = FuturesUnordered::new();
    let mut uploaded_flushes = VecDeque::new();
    let mut current_report = FuturesUnordered::new();
    let mut walk_running = true;
    loop {
        if current_report.is_empty()
            && let Some(flush) = uploaded_flushes.pop_front()
        {
            current_report.push(report(reporter, flush));
        }
        tokio::select! {
            biased;
            Some(uploaded) = concurrent_source_uploads.next(), if !concurrent_source_uploads.is_empty() => uploaded?,
            Some(reported) = current_report.next(), if !current_report.is_empty() => reported?,
            Some(uploaded) = pushes.next(), if !pushes.is_empty() => uploaded_flushes.push_back(uploaded?),
            flush = flushes.recv(), if walk_running && uploaded_flushes.is_empty() => match flush {
                Some(mut flush) => {
                    let fresh = fresh_paths(&mut pushed, std::mem::take(&mut flush.paths));
                    let concurrent =
                        fresh_paths(&mut pushed, std::mem::take(&mut flush.concurrent_paths));
                    if !concurrent.is_empty() {
                        concurrent_source_uploads
                            .push(async move { reporter.push_paths(&concurrent).await });
                    }
                    pushes.push_back(async move {
                        reporter.push_paths(&fresh).await?;
                        Ok::<_, anyhow::Error>(flush)
                    });
                }
                None => walk_running = false,
            },
            else => return Ok(()),
        }
    }
}

fn fresh_paths(
    pushed: &mut HashSet<String>,
    paths: Vec<(String, Option<u64>)>,
) -> Vec<(String, Option<u64>)> {
    paths
        .into_iter()
        .filter(|(path, _)| pushed.insert(path.clone()))
        .collect()
}

async fn report(reporter: &dyn JobReporter, flush: Flush) -> Result<()> {
    if flush.derivations.is_empty() {
        return Ok(());
    }
    reporter
        .report_eval_result(flush.derivations, vec![], vec![])
        .await
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Root {
    pub(super) drv_path: String,
    pub(super) attr: String,
    pub(super) ifd: bool,
    pub(super) licenses: Vec<License>,
    pub(super) exec: Option<ExecSpec>,
}

enum Queued {
    Root(Box<Root>),
    Dependency(String),
}

impl Queued {
    fn drv_path(&self) -> &str {
        match self {
            Queued::Root(root) => &root.drv_path,
            Queued::Dependency(drv_path) => drv_path,
        }
    }

    fn discovered(
        self,
        drv: &gradient_derivation::Derivation,
        produced: Vec<String>,
    ) -> DiscoveredDerivation {
        let mut discovered = match self {
            Queued::Root(root) => {
                let Root {
                    drv_path,
                    attr,
                    ifd,
                    licenses,
                    exec,
                } = *root;
                DiscoveredDerivation {
                    ifd,
                    licenses,
                    exec,
                    ..gradient_derivation::discovered_derivation(Some(attr), drv_path, drv)
                }
            }
            Queued::Dependency(drv_path) => {
                gradient_derivation::discovered_derivation(None, drv_path, drv)
            }
        };
        discovered.dependencies.extend(produced);
        discovered
    }
}

pub(super) async fn walk_and_publish(
    imports: &Imports<'_>,
    roots: Vec<Root>,
    abort: &mut super::AbortSignal,
) -> Result<()> {
    let (flushes, published) = mpsc::channel(PUBLISH_BACKLOG);
    let walk = async {
        let mut walker = ClosureWalker::new(imports.clone(), flushes);
        roots.into_iter().for_each(|root| walker.add_root(root));
        while walker.has_work_left() {
            walker.advance_walk(abort).await?;
        }
        walker.completed();
        let derivations = walker
            .finish_walk_upload_remaining_paths_send_all_remaining_report_batches_except_last_and_return_last()
            .await?;
        walker
            .flush(Flush {
                derivations,
                ..Default::default()
            })
            .await
    };
    tokio::try_join!(walk, publish(imports.reporter, published))?;
    Ok(())
}

#[derive(Default)]
struct FoundAttrs {
    attrs: usize,
    roots: Vec<Root>,
    reported_roots: Vec<Root>,
    failed: Vec<AttrError>,
}

fn attribute_size_error(attr: &str, resolved: &Resolved) -> Option<String> {
    if attr.len() > MAX_ATTR_NAME_LEN {
        return Some(format!(
            "The attribute name is longer than {MAX_ATTR_NAME_LEN} bytes."
        ));
    }
    let report = DiscoveredDerivation {
        licenses: resolved.licenses.clone(),
        exec: resolved.exec.clone(),
        ..Default::default()
    };
    (discovered_derivation_encoded_size(&report) > MAX_ENCODED_ATTRIBUTE_BYTES).then(|| {
        format!(
            "The settings, licenses and sops files of the attribute are larger than {} MiB together.",
            MAX_ENCODED_ATTRIBUTE_BYTES >> 20
        )
    })
}

impl FoundAttrs {
    fn take(&mut self, (attr, resolved): ResolvedDerivation) -> Vec<Root> {
        self.attrs += 1;
        let resolved = resolved.and_then(|resolved| match attribute_size_error(&attr, &resolved) {
            Some(error) => Err(anyhow::anyhow!(error)),
            None => Ok(resolved),
        });
        match resolved {
            Ok(Resolved {
                drv_path,
                licenses,
                exec,
            }) => {
                let image = exec
                    .as_ref()
                    .and_then(|spec| spec.image.clone())
                    .map(|image| Root {
                        drv_path: image,
                        attr: exec_image_attr(&attr),
                        ifd: false,
                        licenses: vec![],
                        exec: None,
                    });
                let program = Root {
                    drv_path,
                    attr,
                    ifd: false,
                    licenses,
                    exec,
                };
                self.roots.push(program.clone());
                std::iter::once(program).chain(image).collect()
            }
            Err(e) => {
                self.failed.push(AttrError {
                    attr,
                    message: format!("{e:#}"),
                });
                vec![]
            }
        }
    }
}

type KnownAnswer = (Vec<Queued>, HashSet<String>);

async fn sleep_until_batch_send_time(send_time: Option<tokio::time::Instant>) {
    match send_time {
        Some(send_time) => tokio::time::sleep_until(send_time).await,
        None => std::future::pending().await,
    }
}

struct ClosureWalker<'a> {
    imports: Imports<'a>,
    known_queries: FuturesUnordered<BoxFuture<'a, KnownAnswer>>,
    waiting_root_queries: usize,
    unqueried_roots: VecDeque<Root>,
    reported_roots: Vec<Root>,
    derivation_records_waiting_for_inputs: DerivationRecordsWaitingForInputs,
    visited: HashSet<String>,
    rooted: HashSet<String>,
    pending: VecDeque<Queued>,
    walked: usize,
    start: Instant,
    paths: Vec<(String, Option<u64>)>,
    concurrent_paths: Vec<(String, Option<u64>)>,
    push_drv_files: bool,
    chunk_bytes: usize,
    flushes: mpsc::Sender<Flush>,
}

impl<'a> ClosureWalker<'a> {
    fn new(imports: Imports<'a>, flushes: mpsc::Sender<Flush>) -> Self {
        let chunk_bytes = imports.reporter.eval_result_batch_byte_limit();
        Self {
            push_drv_files: imports.reporter.should_push_drv_files(),
            chunk_bytes,
            concurrent_paths: Vec::new(),
            imports,
            known_queries: FuturesUnordered::new(),
            waiting_root_queries: 0,
            unqueried_roots: VecDeque::new(),
            reported_roots: Vec::new(),
            derivation_records_waiting_for_inputs:
                DerivationRecordsWaitingForInputs::with_eval_result_byte_limit(chunk_bytes),
            visited: HashSet::new(),
            rooted: HashSet::new(),
            pending: VecDeque::new(),
            walked: 0,
            start: Instant::now(),
            paths: Vec::new(),
            flushes,
        }
    }

    fn register_root(&mut self, root: &Root) {
        self.rooted.insert(root.drv_path.clone());
        self.visited.insert(root.drv_path.clone());
    }

    fn add_root(&mut self, root: Root) {
        self.register_root(&root);
        self.pending.push_front(Queued::Root(Box::new(root)));
    }

    fn queue_root_check(&mut self, root: Root) {
        self.register_root(&root);
        self.unqueried_roots.push_back(root);
    }

    async fn wait_for_next_attribute(
        &mut self,
        attrs: &mut mpsc::UnboundedReceiver<ResolvedDerivation>,
    ) -> Result<Option<ResolvedDerivation>> {
        loop {
            if let Ok(attr) = attrs.try_recv() {
                return Ok(Some(attr));
            }
            self.ask_next_wave();
            if !self.pending.is_empty() {
                return Ok(None);
            }
            let send_time = self
                .derivation_records_waiting_for_inputs
                .send_time_of_batch_being_filled();
            tokio::select! {
                attr = attrs.recv() => return Ok(attr),
                Some(answer) = self.known_queries.next(), if !self.known_queries.is_empty() => {
                    self.enqueue_unknown(answer);
                }
                () = sleep_until_batch_send_time(send_time) => {}
            }
            self.send_pending_paths_and_report_batches_to_publisher()
                .await?;
        }
    }

    async fn walk_found(
        mut self,
        attrs: &mut mpsc::UnboundedReceiver<ResolvedDerivation>,
        abort: &super::AbortSignal,
    ) -> Result<(FoundAttrs, Vec<DiscoveredDerivation>)> {
        let mut found = FoundAttrs::default();
        loop {
            match self.wait_for_next_attribute(attrs).await? {
                Some(attr) => {
                    for root in found.take(attr) {
                        self.imports
                            .drv_reader
                            .keep_derivation_file(&root.drv_path)
                            .await;
                        if self.imports.reporter.server_supports_short_entry_points() {
                            self.queue_root_check(root);
                        } else {
                            self.add_root(root);
                        }
                    }
                }
                None if !self.has_work_left() => break,
                None => self.advance_walk(abort).await?,
            }
        }
        self.completed();

        let rest = self
            .finish_walk_upload_remaining_paths_send_all_remaining_report_batches_except_last_and_return_last()
            .await?;
        found.reported_roots = self.reported_roots;
        Ok((found, rest))
    }

    fn has_work_left(&self) -> bool {
        !self.pending.is_empty()
            || !self.known_queries.is_empty()
            || !self.unqueried_roots.is_empty()
    }

    async fn advance_walk(&mut self, abort: &super::AbortSignal) -> Result<()> {
        if abort.is_aborted() {
            return Err(abort_err());
        }
        while let Some(Some(answer)) = self.known_queries.next().now_or_never() {
            self.enqueue_unknown(answer);
        }
        if self.known_queries.len() < KNOWN_QUERIES_IN_FLIGHT {
            let wave = self.next_wave();
            if !wave.is_empty() {
                return self.process_wave(wave).await;
            }
        }
        if let Some(answer) = self.known_queries.next().await {
            self.enqueue_unknown(answer);
        }
        self.send_pending_paths_and_report_batches_to_publisher()
            .await
    }

    fn completed(&self) {
        info!(
            walked = self.walked,
            elapsed_secs = self.start.elapsed().as_secs(),
            "closure walk complete"
        );
    }

    fn take_flush(&mut self, derivations: Vec<DiscoveredDerivation>) -> Flush {
        Flush {
            paths: std::mem::take(&mut self.paths),
            concurrent_paths: std::mem::take(&mut self.concurrent_paths),
            derivations,
        }
    }

    async fn send_derivation_and_source_paths_to_publisher(&mut self) -> Result<()> {
        if self.paths.is_empty() && self.concurrent_paths.is_empty() {
            return Ok(());
        }
        let flush = self.take_flush(Vec::new());
        self.flush(flush).await
    }

    async fn send_pending_paths_and_report_batches_to_publisher(&mut self) -> Result<()> {
        for derivations in self
            .derivation_records_waiting_for_inputs
            .take_report_batches_ready_to_send()
        {
            let flush = self.take_flush(derivations);
            self.flush(flush).await?;
        }
        if self.paths.len() + self.concurrent_paths.len() >= EVAL_BATCH_SIZE {
            self.send_derivation_and_source_paths_to_publisher().await?;
        }
        Ok(())
    }

    async fn finish_walk_upload_remaining_paths_send_all_remaining_report_batches_except_last_and_return_last(
        &mut self,
    ) -> Result<Vec<DiscoveredDerivation>> {
        self.send_derivation_and_source_paths_to_publisher().await?;
        let mut batches = self
            .derivation_records_waiting_for_inputs
            .take_remaining_report_batches();
        let last_report_batch = batches.pop().unwrap_or_default();
        for derivations in batches {
            self.flush(Flush {
                derivations,
                ..Default::default()
            })
            .await?;
        }
        Ok(last_report_batch)
    }

    async fn flush(&mut self, flush: Flush) -> Result<()> {
        debug!(
            paths = flush.paths.len(),
            concurrent_paths = flush.concurrent_paths.len(),
            count = flush.derivations.len(),
            "flushing eval batch"
        );
        self.flushes
            .send(flush)
            .await
            .map_err(|_| anyhow::anyhow!("the eval publisher stopped before the walk"))
    }

    fn next_wave(&mut self) -> Vec<Queued> {
        let mut wave = Vec::with_capacity(self.pending.len().min(DRV_READ_CONCURRENCY));
        while wave.len() < DRV_READ_CONCURRENCY
            && let Some(queued) = self.pending.pop_back()
        {
            match &queued {
                Queued::Dependency(drv_path) if self.rooted.contains(drv_path) => {}
                _ => wave.push(queued),
            }
        }
        wave
    }

    #[tracing::instrument(name = "wave", level = "debug", skip_all, fields(pending = self.pending.len()))]
    async fn process_wave(&mut self, wave: Vec<Queued>) -> Result<()> {
        let parsed_drvs = self.parse_while_asking(&wave).await?;
        let produced = produced_drvs(&self.imports, &parsed_drvs).await?;
        let new_deps = self.unvisited_inputs(&parsed_drvs, &produced);
        self.ask_known(new_deps.into_iter().map(Queued::Dependency).collect());
        self.record_wave(wave, parsed_drvs, produced).await?;
        self.send_pending_paths_and_report_batches_to_publisher()
            .await
    }

    async fn parse_while_asking(
        &mut self,
        wave: &[Queued],
    ) -> Result<Vec<(gradient_derivation::Derivation, Vec<u8>)>> {
        let drv_reader = self.imports.drv_reader;
        let parse = parse_drv_wave(drv_reader, wave);
        tokio::pin!(parse);
        loop {
            tokio::select! {
                parsed = &mut parse => return parsed,
                Some(answer) = self.known_queries.next(), if !self.known_queries.is_empty() => {
                    self.enqueue_unknown(answer);
                }
            }
        }
    }

    fn unvisited_inputs(
        &mut self,
        parsed: &[(gradient_derivation::Derivation, Vec<u8>)],
        produced: &[Vec<String>],
    ) -> Vec<String> {
        let inputs = parsed
            .iter()
            .flat_map(|(drv, _)| drv.input_derivations.iter().map(|input| &input.path))
            .chain(produced.iter().flatten());
        let mut new_deps: Vec<String> = inputs
            .filter(|path| !self.visited.contains(path.as_str()))
            .cloned()
            .collect();
        new_deps.sort_unstable();
        new_deps.dedup();
        self.visited.extend(new_deps.iter().cloned());
        new_deps
    }

    fn ask_next_wave(&mut self) {
        while !self.unqueried_roots.is_empty()
            && self.waiting_root_queries < ROOT_QUERIES_IN_FLIGHT
            && self.known_queries.len() < KNOWN_QUERIES_IN_FLIGHT
        {
            let count = self.unqueried_roots.len().min(DRV_READ_CONCURRENCY);
            let roots = self
                .unqueried_roots
                .drain(..count)
                .map(|root| Queued::Root(Box::new(root)))
                .collect();
            self.waiting_root_queries += 1;
            self.ask_known(roots);
        }
    }

    fn ask_known(&mut self, asked: Vec<Queued>) {
        if asked.is_empty() {
            return;
        }
        let reporter = self.imports.reporter;
        self.known_queries.push(Box::pin(async move {
            let paths = asked.iter().map(|q| q.drv_path().to_owned()).collect();
            let known: HashSet<String> = reporter
                .query_known_derivations(paths)
                .await
                .unwrap_or_else(|e| {
                    warn!(error = %e, "query_known_derivations failed; treating all as unknown");
                    vec![]
                })
                .into_iter()
                .collect();
            (asked, known)
        }));
    }

    fn send_already_stored_record(&mut self, root: Root) {
        self.derivation_records_waiting_for_inputs
            .add_derivation_record_or_hold_until_inputs_reported(DiscoveredDerivation {
                attr: root.attr.clone(),
                drv_path: root.drv_path.clone(),
                licenses: root.licenses.clone(),
                exec: root.exec.clone(),
                already_stored: true,
                ..Default::default()
            });
        self.reported_roots.push(root);
    }

    fn enqueue_unknown(&mut self, (asked, known): KnownAnswer) {
        if matches!(asked.first(), Some(Queued::Root(_))) {
            self.waiting_root_queries -= 1;
        }
        if !known.is_empty() {
            debug!(pruned = known.len(), "closure walk: pruning known subtrees");
        }
        for queued in asked {
            match queued {
                Queued::Root(root) if known.contains(&root.drv_path) => {
                    self.send_already_stored_record(*root);
                }
                Queued::Root(_) => self.pending.push_front(queued),
                Queued::Dependency(ref path) if known.contains(path) => {}
                Queued::Dependency(_) => self.pending.push_back(queued),
            }
        }
        self.derivation_records_waiting_for_inputs
            .mark_derivation_paths_as_stored(known);
    }

    async fn prepare_derivation_upload(
        &mut self,
        discovered: &mut DiscoveredDerivation,
        drv: &gradient_derivation::Derivation,
        drv_bytes: Vec<u8>,
    ) -> Result<()> {
        if self.push_drv_files || drv_bytes.len() > self.chunk_bytes {
            self.imports
                .drv_reader
                .store_drv_and_deps(&discovered.drv_path)
                .await?;
            self.paths.push((
                discovered.drv_path.clone(),
                Some(gradient_util::nar::single_file_nar_len(
                    drv_bytes.len() as u64,
                    false,
                )),
            ));
        } else {
            discovered.drv_bytes = Some(drv_bytes);
        }
        let sources = drv.input_sources.iter().map(|src| (src.clone(), None));
        if self.push_drv_files {
            self.paths.extend(sources);
        } else {
            self.concurrent_paths.extend(sources);
        }
        Ok(())
    }

    async fn record_wave(
        &mut self,
        wave: Vec<Queued>,
        parsed_drvs: Vec<(gradient_derivation::Derivation, Vec<u8>)>,
        produced: Vec<Vec<String>>,
    ) -> Result<()> {
        for ((queued, (drv, drv_bytes)), produced) in
            wave.into_iter().zip(parsed_drvs).zip(produced)
        {
            let mut discovered = queued.discovered(&drv, produced);
            self.prepare_derivation_upload(&mut discovered, &drv, drv_bytes)
                .await?;
            self.derivation_records_waiting_for_inputs
                .add_derivation_record_or_hold_until_inputs_reported(discovered);
            self.walked += 1;

            if self.walked.is_multiple_of(500) {
                info!(
                    walked = self.walked,
                    pending = self.pending.len(),
                    elapsed_secs = self.start.elapsed().as_secs(),
                    "closure walk progress"
                );
            }
        }
        Ok(())
    }
}

async fn produced_drvs(
    imports: &Imports<'_>,
    parsed: &[(gradient_derivation::Derivation, Vec<u8>)],
) -> Result<Vec<Vec<String>>> {
    futures::future::try_join_all(
        parsed
            .iter()
            .map(|(drv, _)| imports.produced_by_inputs(drv)),
    )
    .await
    .map_err(|e| anyhow::anyhow!("resolving a dynamic derivation input failed: {e}"))
}

pub(super) async fn report_failed_attrs(
    updater: &mut dyn JobReporter,
    failed: &[AttrError],
) -> Result<()> {
    for AttrError { attr, message } in failed.iter().take(MAX_INDIVIDUAL_ATTRIBUTE_ERRORS) {
        updater
            .send_eval_message(
                EvalMessageLevel::Error,
                &attr_eval_source(attr),
                &format!("failed to evaluate '{attr}': {message}"),
            )
            .await?;
    }
    let hidden = failed.len().saturating_sub(MAX_INDIVIDUAL_ATTRIBUTE_ERRORS);
    if hidden > 0 {
        let message = format!(
            "{hidden} more attributes failed. The list can stop after {MAX_INDIVIDUAL_ATTRIBUTE_ERRORS} errors."
        );
        updater
            .send_eval_message(EvalMessageLevel::Error, "nix-eval", &message)
            .await?;
    }
    Ok(())
}

#[derive(Debug)]
pub struct EvalOutcome {
    pub flake_nodes: Vec<FlakeOutputNode>,
}

fn flake_kind(attr: &str) -> &'static str {
    match attr.split('.').next().unwrap_or("") {
        "packages" | "legacyPackages" => "package",
        "devShells" | "devShell" => "devShell",
        "checks" => "check",
        "apps" => "app",
        "nixosConfigurations" => "nixosConfiguration",
        _ => "other",
    }
}

fn flake_nodes_from_roots(roots: &[Root]) -> Vec<FlakeOutputNode> {
    roots
        .iter()
        .map(|Root { attr, drv_path, .. }| {
            let mut segs = wildcard_walk::parse_pattern(attr).1;
            let name = segs.pop().unwrap_or_default();
            let parent = (!segs.is_empty()).then(|| wildcard_walk::segments_to_pattern(&segs));

            FlakeOutputNode {
                path: attr.clone(),
                parent,
                name,
                kind: flake_kind(attr).to_string(),
                is_derivation: true,
                drv_path: Some(drv_path.clone()),
            }
        })
        .collect()
}

pub(super) fn build_eval_stats_report(
    totals: crate::worker_pool::eval_stats::EvalStatsTotals,
    flake_nodes: Vec<FlakeOutputNode>,
    total_eval_ms: u64,
) -> EvalStatsReport {
    const MB: u64 = 1024 * 1024;
    EvalStatsReport {
        total_thunks: totals.total_thunks,
        fn_calls: totals.fn_calls,
        primop_calls: totals.primop_calls,
        lookups: totals.lookups,
        alloc_bytes: totals.alloc_bytes,
        peak_heap_mb: totals.peak_heap_bytes / MB,
        peak_rss_mb: totals.peak_rss_bytes / MB,
        total_eval_ms,
        per_entry_point: totals
            .per_entry_point
            .into_iter()
            .map(|c| EvalAttrCost {
                attr: c.attr,
                thunks: c.cost.thunks,
                fn_calls: c.cost.fn_calls,
                eval_ms: c.cost.eval_ms,
                alloc_bytes: c.cost.alloc_bytes,
            })
            .collect(),
        flake_nodes,
        sets: totals.sets,
        subtrees: totals.subtrees,
        ..Default::default()
    }
}

async fn evaluate_derivations_with(
    resolver: &dyn DerivationResolver,
    drv_reader: &dyn DrvReader,
    job: &FlakeJob,
    local_flake_path: Option<&str>,
    updater: &mut dyn JobReporter,
    abort: &mut super::AbortSignal,
    eval_cache: Option<&EvalCacheSharing>,
) -> Result<EvalOutcome> {
    if abort.is_aborted() {
        return Err(abort_err());
    }
    updater.report_evaluating_derivations().await?;
    report_cached_ifd_builds(&*updater, eval_cache, &job.wildcards).await?;

    let imports =
        Imports::new(&*updater, drv_reader, abort.clone()).with_eval_cache_file(eval_cache);
    let streamed = discover_and_walk(
        resolver,
        imports,
        job,
        local_flake_path,
        abort,
        Listing::Wildcards,
    )
    .await?;
    let listed = match streamed.listed {
        Ok(listed) => listed,
        Err(e) if e.is::<crate::executor::failure::JobAborted>() => return Err(e),
        Err(e) => {
            let e = recognise_corrupt_cache(resolver, job, local_flake_path, e).await;
            return match corrupt_cache_in(&e) {
                Some(_) => Err(e),
                None => Err(e).context("run list_flake_derivations"),
            };
        }
    };

    let failed = listed.errors.iter().chain(&streamed.found.failed);
    check_own_corrupt_cache_error(resolver, job, local_flake_path, failed).await?;
    let mut found = streamed.found;
    let reported_roots = std::mem::take(&mut found.reported_roots);
    let outcome = finish_evaluation(updater, listed, found, streamed.rest).await?;
    report_missing_short_entries(&*updater, drv_reader, reported_roots, abort).await?;
    Ok(outcome)
}

async fn report_cached_ifd_builds(
    reporter: &dyn JobReporter,
    eval_cache: Option<&EvalCacheSharing>,
    wildcards: &[String],
) -> Result<()> {
    let Some(eval_cache) = eval_cache.filter(|_| reporter.server_supports_short_entry_points())
    else {
        return Ok(());
    };
    let is_read = wildcard_walk::build_wildcard_read_predicate(wildcards);
    let drv_paths: BTreeSet<String> = eval_cache
        .import_from_derivation_builds()
        .await
        .into_iter()
        .filter(|build| is_read(&build.attribute_path))
        .map(|build| build.drv_path)
        .collect();
    let entry_points = drv_paths
        .into_iter()
        .map(|drv_path| DiscoveredDerivation {
            drv_path,
            ifd: true,
            already_stored: true,
            ..Default::default()
        })
        .collect();
    for batch in chunk_by_encoded_size(
        entry_points,
        MAX_PROTO_BATCH_BYTES,
        discovered_derivation_encoded_size,
    ) {
        reporter
            .report_eval_result(batch, Vec::new(), Vec::new())
            .await?;
    }
    Ok(())
}

async fn report_missing_short_entries(
    reporter: &dyn JobReporter,
    drv_reader: &dyn DrvReader,
    reported_roots: Vec<Root>,
    abort: &super::AbortSignal,
) -> Result<()> {
    if reported_roots.is_empty() {
        return Ok(());
    }
    let mut abort = abort.clone();
    let asked = reported_roots
        .iter()
        .map(|root| (root.attr.clone(), root.drv_path.clone()))
        .collect();
    let saved: HashSet<String> = unless_aborted(&mut abort, async {
        Ok(reporter.wait_and_query_known_derivations(asked).await)
    })
    .await?
    .unwrap_or_else(|error| {
        warn!(error = %error, "The server did not say which short entry points it saved. The worker reports all of them in full.");
        Vec::new()
    })
    .into_iter()
    .collect();
    let missing: Vec<Root> = reported_roots
        .into_iter()
        .filter(|root| !saved.contains(&root.drv_path))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    info!(
        count = missing.len(),
        "The server did not save some entry points from their short report. The worker reports them in full."
    );
    let imports = Imports::new(reporter, drv_reader, abort.clone());
    walk_and_publish(&imports, missing, &mut abort).await
}

async fn check_own_corrupt_cache_error(
    resolver: &dyn DerivationResolver,
    job: &FlakeJob,
    local_flake_path: Option<&str>,
    failed: impl IntoIterator<Item = &AttrError>,
) -> Result<()> {
    let messages = failed.into_iter().map(|e| e.message.as_str()).collect();
    match find_own_corrupt_cache_error(resolver, job, local_flake_path, messages).await {
        Some(corrupt) => {
            warn!(fingerprint = %corrupt.fingerprint, "eval-cache corrupt; failing for self-heal");
            Err(anyhow::Error::new(corrupt))
        }
        None => Ok(()),
    }
}

pub(super) enum Listing {
    Wildcards,
    Given(Vec<ShardSpec>),
}

pub(super) struct EvaluationPlan {
    pub(super) shards: Vec<ShardSpec>,
    pub(super) errors: Vec<AttrError>,
}

pub(super) struct ShardOutcome {
    pub(super) deferred: Vec<ShardSpec>,
    pub(super) flake_nodes: Vec<FlakeOutputNode>,
}

pub(super) async fn plan_shards_with(
    resolver: &dyn DerivationResolver,
    drv_reader: &dyn DrvReader,
    job: &FlakeJob,
    local_flake_path: Option<&str>,
    reporter: &dyn JobReporter,
    abort: &super::AbortSignal,
    eval_cache: Option<&EvalCacheSharing>,
) -> Result<EvaluationPlan> {
    report_cached_ifd_builds(reporter, eval_cache, &job.wildcards).await?;
    let imports =
        Imports::new(reporter, drv_reader, abort.clone()).with_eval_cache_file(eval_cache);
    let dependencies = EvalDependencySource::new(imports);
    let eval_target = build_job_eval_target(job, local_flake_path).await?;
    let planned = resolver.plan_shards(&eval_target, job.wildcards.clone(), &dependencies);

    let (shards, errors) = match unless_aborted(&mut abort.clone(), planned).await {
        Ok(planned) => planned,
        Err(e) => return Err(recognise_corrupt_cache(resolver, job, local_flake_path, e).await),
    };
    check_own_corrupt_cache_error(resolver, job, local_flake_path, &errors).await?;

    Ok(EvaluationPlan { shards, errors })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Too many arguments. Issue #503 tracks the refactoring."
)]
pub(super) async fn evaluate_shard_with(
    resolver: &dyn DerivationResolver,
    drv_reader: &dyn DrvReader,
    job: &FlakeJob,
    local_flake_path: Option<&str>,
    updater: &mut dyn JobReporter,
    abort: &super::AbortSignal,
    shards: Vec<ShardSpec>,
    eval_cache: Option<&EvalCacheSharing>,
) -> Result<ShardOutcome> {
    let listing = Listing::Given(shards);
    let imports =
        Imports::new(&*updater, drv_reader, abort.clone()).with_eval_cache_file(eval_cache);
    let streamed =
        discover_and_walk(resolver, imports, job, local_flake_path, abort, listing).await?;
    let FlakeDiscovery {
        warnings,
        errors,
        deferred,
    } = match streamed.listed {
        Ok(listed) => listed,
        Err(e) => return Err(recognise_corrupt_cache(resolver, job, local_flake_path, e).await),
    };
    let mut failed = errors;
    failed.extend(streamed.found.failed);
    check_own_corrupt_cache_error(resolver, job, local_flake_path, &failed).await?;
    report_rest(updater, failed, warnings, streamed.rest).await?;
    let reported_roots = streamed.found.reported_roots;
    report_missing_short_entries(&*updater, drv_reader, reported_roots, abort).await?;

    Ok(ShardOutcome {
        deferred,
        flake_nodes: flake_nodes_from_roots(&streamed.found.roots),
    })
}

struct Streamed {
    listed: Result<FlakeDiscovery>,
    found: FoundAttrs,
    rest: Vec<DiscoveredDerivation>,
}

async fn discover_and_walk(
    resolver: &dyn DerivationResolver,
    imports: Imports<'_>,
    job: &FlakeJob,
    local_flake_path: Option<&str>,
    abort: &super::AbortSignal,
    listing: Listing,
) -> Result<Streamed> {
    let (found_tx, mut found_rx) = mpsc::unbounded_channel();
    let (flushes, published) = mpsc::channel(PUBLISH_BACKLOG);
    let reporter = imports.reporter;
    let discovery = async {
        Ok(discover(
            resolver,
            &imports,
            job,
            local_flake_path,
            abort.clone(),
            found_tx,
            listing,
        )
        .await)
    };
    let walk = ClosureWalker::new(imports.clone(), flushes).walk_found(&mut found_rx, abort);
    let ((listed, (found, rest)), ()) = tokio::try_join!(
        async { tokio::try_join!(discovery, walk) },
        publish(reporter, published),
    )?;

    Ok(Streamed {
        listed,
        found,
        rest,
    })
}

async fn discover(
    resolver: &dyn DerivationResolver,
    imports: &Imports<'_>,
    job: &FlakeJob,
    local_flake_path: Option<&str>,
    mut abort: super::AbortSignal,
    found: mpsc::UnboundedSender<ResolvedDerivation>,
    listing: Listing,
) -> Result<FlakeDiscovery> {
    let eval_target = build_job_eval_target(job, local_flake_path).await?;
    debug!(repo = %eval_target.repository, "listing flake derivations");

    let imports = EvalDependencySource::new(imports.clone());
    let send = move |resolved: Vec<ResolvedDerivation>| {
        for derivation in resolved {
            let _ = found.send(derivation);
        }
    };
    let releases = matches!(listing, Listing::Wildcards);
    let list = async {
        match listing {
            Listing::Wildcards => {
                resolver
                    .list_flake_derivations(
                        &eval_target,
                        job.wildcards.clone(),
                        job.run_overrides.as_deref(),
                        &imports,
                        &send,
                    )
                    .await
            }
            Listing::Given(shards) => {
                resolver
                    .list_given_shards(
                        &eval_target,
                        shards,
                        &job.wildcards,
                        job.run_overrides.as_deref(),
                        &imports,
                        &send,
                    )
                    .await
            }
        }
    };
    let listed = unless_aborted(&mut abort, list).await;
    drop(send);

    if releases && listed.is_ok() {
        resolver.release_evaluators().await;
    }
    listed
}

async fn finish_evaluation(
    updater: &mut dyn JobReporter,
    listed: FlakeDiscovery,
    found: FoundAttrs,
    rest: Vec<DiscoveredDerivation>,
) -> Result<EvalOutcome> {
    let FlakeDiscovery {
        warnings,
        errors: mut failed,
        ..
    } = listed;
    failed.extend(found.failed);
    if found.attrs == 0 {
        warn!("no derivations found for evaluation");
    } else if found.roots.is_empty() {
        warn!("all attr resolutions failed");
    }
    report_rest(updater, failed, warnings, rest).await?;

    Ok(EvalOutcome {
        flake_nodes: flake_nodes_from_roots(&found.roots),
    })
}

async fn report_rest(
    updater: &mut dyn JobReporter,
    failed: Vec<AttrError>,
    mut warnings: Vec<String>,
    rest: Vec<DiscoveredDerivation>,
) -> Result<()> {
    report_failed_attrs(updater, &failed).await?;
    warnings.sort_unstable();
    warnings.dedup();
    let hidden = warnings.len().saturating_sub(MAX_WARNINGS);
    warnings.truncate(MAX_WARNINGS);
    for warning in &mut warnings {
        *warning = redact_and_truncate(warning);
    }
    if hidden > 0 {
        warnings.push(format!(
            "{hidden} more warnings. The list can stop after {MAX_WARNINGS} warnings."
        ));
    }

    updater.report_eval_result(rest, warnings, Vec::new()).await
}

#[cfg(test)]
mod tests {
    mod cached_eval_keeps_import_builds;
    mod short_entries;

    use super::*;
    use crate::executor::eval_derivation_report_batches::{
        DEFAULT_MAX_BATCH_BYTES, EVAL_RESULT_BATCH_MAX_AGE, discovered_derivation_encoded_size,
    };
    use crate::executor::failure::wire_failure;
    use crate::nix::worker_gc_roots::tests::{make_locked_derivation_folder, write_drv_file};
    use crate::proto::prefetch::multi_nar_tests::start_fake_daemon_and_updater;
    use crate::traits::tests::reader_without_nix_daemon;
    use gradient_eval::pool::PendingDerivationFolder;
    use gradient_test_support::fakes::derivation_resolver::FakeDerivationResolver;
    use gradient_test_support::prelude::*;
    use gradient_util::store_path::strip_store_prefix;
    use gradient_wire::messages::{ClientMessage, JobUpdateKind};
    use gradient_wire::types::{BuildFailureKind, ImportOutcome, Realisation};
    use std::path::PathBuf;

    fn fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("test-store")
    }

    #[test]
    fn corrupt_eval_cache_detects_and_extracts_fingerprint() {
        let fp = "ad2ae6ba345f9dce45b15a42b43f4dcb706dec975e7ea558779f3861f9f0b586";
        let msg = format!(
            "failed to evaluate 'checks': [nix::SQLiteError] ...: database disk image is malformed \
             (in '\u{1b}[35;1m/var/lib/gradient-worker/eval-cache/eval-cache-v6/{fp}.sqlite\u{1b}[0m')"
        );
        assert!(is_corrupt_eval_cache_error(&msg));
        assert_eq!(eval_cache_fingerprint_from_error(&msg).as_deref(), Some(fp));
        assert_eq!(corrupt_eval_cache(&msg).unwrap().fingerprint, fp);

        assert!(!is_corrupt_eval_cache_error(
            "failed to evaluate 'x': attribute missing"
        ));
        assert!(
            corrupt_eval_cache("database disk image is malformed (in '/tmp/other.sqlite')")
                .is_none()
        );
    }

    #[test]
    fn corrupt_eval_cache_detects_a_blob_with_no_schema() {
        let fp = "fcafabf48d74fdfcd38e0c9d903fe9caa423e4ba9404fe07f5a1a8a5d2ab0253";
        let msg = format!(
            "failed to evaluate 'packages': Evaluation error: [nix::SQLiteError] executing SQLite \
             query 'select rowid, type, value, context from Attributes where parent = 0 and name \
             = '': SQL logic error, no such table: Attributes \
             (in '/var/lib/gradient-worker/eval-cache/eval-cache-v6/{fp}.sqlite')"
        );

        assert!(is_corrupt_eval_cache_error(&msg));
        assert_eq!(corrupt_eval_cache(&msg).unwrap().fingerprint, fp);
    }

    #[test]
    fn a_missing_table_outside_the_eval_cache_is_not_healed() {
        assert!(
            corrupt_eval_cache(
                "[nix::SQLiteError] ...: SQL logic error, no such table: Attributes \
                 (in '/nix/var/nix/db/db.sqlite')"
            )
            .is_none()
        );
    }

    #[tokio::test]
    async fn corrupt_eval_cache_fails_typed_without_reporting() {
        let repo = "https://example.com/repo";
        let fp = "deadbeefcafebabe1234567890abcdef1234567890abcdef1234567890abcdef";
        let corrupt = AttrError {
            attr: "packages".into(),
            message: format!(
                "database disk image is malformed \
                 (in '/var/lib/gradient-worker/eval-cache/eval-cache-v6/{fp}.sqlite')"
            ),
        };
        let resolver = FakeDerivationResolver::new()
            .with_fingerprint(fp)
            .with_flake_errors(repo, vec![corrupt.clone()]);
        let drv_reader = FakeDrvReader::new();
        let job = make_flake_job(repo);
        let mut reporter = RecordingJobReporter::new();
        let foreign = FakeDerivationResolver::new()
            .with_fingerprint("0123")
            .with_flake_errors(repo, vec![corrupt]);
        evaluate_derivations_with(
            &foreign,
            &drv_reader,
            &job,
            None,
            &mut RecordingJobReporter::new(),
            &mut never_abort(),
            None,
        )
        .await
        .expect("an error text that names the cache of another evaluation is an attribute error");

        let err = evaluate_derivations_with(
            &resolver,
            &drv_reader,
            &job,
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .expect_err("a corrupt eval-cache must fail, not complete");

        let corrupt = err
            .downcast_ref::<CorruptEvalCache>()
            .expect("must be a typed CorruptEvalCache for the self-heal");
        assert_eq!(corrupt.fingerprint, fp);
        assert!(
            reporter.last_eval_result().is_none(),
            "SQLite corruption noise must not be reported as the eval result"
        );
    }

    #[tokio::test]
    async fn the_local_cache_file_is_deleted_before_the_job_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path().to_str().expect("utf-8 path");
        let fp = "deadbeef";
        let file = eval_cache_file(cache_dir, fp);
        std::fs::create_dir_all(dir.path().join("eval-cache-v6")).expect("cache dir");
        for suffix in ["", "-wal"] {
            std::fs::write(format!("{file}{suffix}"), b"garbage").expect("cache file");
        }
        let resolver = FakeDerivationResolver::new().with_fingerprint(fp);
        let listed = anyhow::anyhow!(
            "database disk image is malformed (in '/var/cache/eval-cache-v6/{fp}.sqlite')"
        );
        let job = make_flake_job("https://example.com/repo");
        let error = recognise_corrupt_cache(&resolver, &job, None, listed).await;

        let corrupt = corrupt_cache_in(&error).expect("a typed corrupt cache");
        drop_corrupt_cache(&resolver, cache_dir, corrupt).await;

        assert!(!std::path::Path::new(&file).exists());
        assert!(!std::path::Path::new(&format!("{file}-wal")).exists());
        assert_eq!(resolver.release_all_idle_evaluators_call_count(), 1);
    }

    #[tokio::test]
    async fn evaluator_processes_end_after_evaluation_fails() {
        let resolver = FakeDerivationResolver::new();
        let evaluation = async { Err::<(), _>(anyhow::anyhow!("the evaluation failed")) };

        let result = release_evaluators_after_evaluation(&resolver, evaluation).await;

        assert!(result.is_err());
        assert_eq!(resolver.releases(), 1);
    }

    #[test]
    fn an_attribute_too_large_for_the_server_fails_alone() {
        let resolved = |sops_bytes: usize| Resolved {
            drv_path: numbered_drv(1),
            licenses: vec![],
            exec: Some(ExecSpec {
                sops: vec![gradient_wire::types::SopsFile {
                    path: "secrets.yaml".into(),
                    ciphertext: vec![0; sops_bytes],
                }],
                ..Default::default()
            }),
        };
        let mut found = FoundAttrs::default();

        assert_eq!(found.take(("apps.small".into(), Ok(resolved(8)))).len(), 1);
        let large = resolved(MAX_ENCODED_ATTRIBUTE_BYTES);
        assert!(found.take(("apps.large".into(), Ok(large))).is_empty());
        let long_name = "a".repeat(MAX_ATTR_NAME_LEN + 1);
        assert!(found.take((long_name, Ok(resolved(8)))).is_empty());

        let messages: Vec<&str> = found.failed.iter().map(|e| e.message.as_str()).collect();
        assert!(messages[0].contains("4 MiB"), "{messages:?}");
        assert!(messages[1].contains("1024 bytes"), "{messages:?}");
    }

    #[tokio::test]
    async fn very_many_long_warnings_fit_into_one_message() {
        let warnings = (0..MAX_WARNINGS + 3)
            .map(|n| format!("{n}{}", "w".repeat(100_000)))
            .collect();
        let mut reporter = RecordingJobReporter::new();

        report_rest(&mut reporter, vec![], warnings, vec![])
            .await
            .unwrap();

        let Some(ReportedEvent::EvalResult { warnings, .. }) = reporter.last_eval_result() else {
            panic!("no evaluation result was reported");
        };
        assert!(warnings.iter().map(String::len).sum::<usize>() < 2 << 20);
        assert!(warnings.last().unwrap().starts_with("3 more warnings"));
    }

    #[tokio::test]
    async fn the_server_receives_evaluation_errors_and_warnings_without_logins() {
        let server = MockProtoServer::bind().await;
        let (mut connection, client) = tokio::join!(
            server.accept(),
            gradient_worker_client::connection::ProtoConnection::open(server.url()),
        );
        let (mut updater, _reader) =
            crate::proto::job::tests::make_updater("job-a".to_owned(), client.unwrap());
        let nix_text = |login: &str| {
            format!(
                "error:\n  … while fetching the input 'git+https://{login}h/r?ref=main'\n\n  \
                 error: unable to download 'https://{login}h/r/info/refs': HTTP error 403"
            )
        };
        let failed = AttrError {
            attr: "packages.app".into(),
            message: nix_text("me:SEC/RET@"),
        };

        report_rest(
            &mut updater,
            vec![failed],
            vec![nix_text("me:SEC?RET@")],
            vec![],
        )
        .await
        .unwrap();

        let error = connection.recv().await.unwrap();
        let result = connection.recv().await.unwrap();
        let ClientMessage::EvalMessage { message, .. } = error else {
            panic!("expected the attribute error, got {error:?}");
        };
        assert_eq!(
            message,
            format!("failed to evaluate 'packages.app': {}", nix_text(""))
        );
        let ClientMessage::JobUpdate {
            update: JobUpdateKind::EvalResult { warnings, .. },
            ..
        } = result
        else {
            panic!("expected the evaluation result, got {result:?}");
        };
        assert_eq!(warnings, [nix_text("")]);
    }

    #[tokio::test]
    async fn the_errors_of_very_many_attributes_are_summed_up() {
        let failed: Vec<AttrError> = (0..MAX_INDIVIDUAL_ATTRIBUTE_ERRORS + 7)
            .map(|n| AttrError {
                attr: format!("packages.p{n}"),
                message: "broken".into(),
            })
            .collect();
        let mut reporter = RecordingJobReporter::new();

        report_failed_attrs(&mut reporter, &failed).await.unwrap();

        let messages: Vec<String> = reporter
            .events()
            .into_iter()
            .filter_map(|event| match event {
                ReportedEvent::EvalMessage { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(messages.len(), MAX_INDIVIDUAL_ATTRIBUTE_ERRORS + 1);
        assert!(messages.last().unwrap().starts_with("7 more attributes"));
    }

    fn make_flake_job(repo: &str) -> FlakeJob {
        FlakeJob {
            steps: vec![],
            source: FlakeSource::Repository {
                url: repo.into(),
                commit: "abc123".into(),
                fetch_submodules: false,
            },
            wildcards: vec!["*".into()],
            timeout_secs: None,
            input_overrides: vec![],
            input_update: None,
            flake_dir: None,
            run_overrides: None,
            nix_evaluation_fetch_url_access: Default::default(),
            nix_channels: None,
            hide_other_evaluations: false,
            project_id: None,
        }
    }

    #[tokio::test]
    async fn build_job_eval_target_refuses_cached_source_with_absolute_path_in_flake_lock() {
        let source = tempfile::tempdir().unwrap();
        let lock = serde_json::json!({
            "nodes": {
                "root": { "inputs": { "secret": "secret" } },
                "secret": {
                    "locked": { "type": "path", "path": "/run/x" },
                    "original": { "type": "path", "path": "/run/x" },
                },
            },
            "root": "root",
            "version": 7,
        });
        std::fs::write(source.path().join("flake.lock"), lock.to_string()).unwrap();
        let store_path = source.path().to_str().unwrap();
        let job = FlakeJob {
            source: FlakeSource::Cached {
                store_path: store_path.into(),
                commit: None,
            },
            input_overrides: vec![gradient_wire::types::FlakeInputOverride {
                input_name: "secret".into(),
                url: Some("github:o/r".into()),
            }],
            ..make_flake_job("unused")
        };

        assert!(build_job_eval_target(&job, Some(store_path)).await.is_err());
    }

    #[tokio::test]
    async fn cached_follow_up_job_refuses_flake_lock_with_absolute_host_path() {
        let source = tempfile::tempdir().unwrap();
        let lock = serde_json::json!({
            "nodes": {
                "root": { "inputs": { "secret": "secret" } },
                "secret": {
                    "locked": { "type": "path", "path": "/run/x" },
                    "original": { "type": "path", "path": "/run/x" },
                },
            },
            "root": "root",
            "version": 7,
        });
        std::fs::write(source.path().join("flake.lock"), lock.to_string()).unwrap();
        let job = FlakeJob {
            steps: vec![
                gradient_wire::messages::FlakeStep::EvaluateFlake,
                gradient_wire::messages::FlakeStep::EvaluateDerivations,
            ],
            source: FlakeSource::Cached {
                store_path: source.path().to_str().unwrap().into(),
                commit: None,
            },
            ..make_flake_job("unused")
        };

        let Err(err) = build_job_eval_target(&job, None).await else {
            panic!("the follow-up job validates the cached flake.lock")
        };
        assert!(
            err.downcast_ref::<gradient_types::InputError>().is_some(),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn eval_input_overrides_reject_local_paths_and_store_paths() {
        for url in [
            "path:/nix/store/x-source",
            "path:/nix/store/../../etc",
            "path:/nix/store/0123456789abcdfghijklmnpqrsvwxyz-x?dir=../../etc",
            "path:/nix/store/0123456789abcdfghijklmnpqrsvwxyz-x?dir=..",
        ] {
            let job = FlakeJob {
                input_overrides: vec![gradient_wire::types::FlakeInputOverride {
                    input_name: "nixpkgs".into(),
                    url: Some(url.into()),
                }],
                ..make_flake_job("unused")
            };

            let Err(err) = eval_input_overrides(&job, None).await else {
                panic!("the override {url} is refused")
            };
            assert!(
                matches!(
                    err.downcast_ref::<gradient_types::InputError>(),
                    Some(gradient_types::InputError::FlakeRefNotRemote { .. })
                ),
                "{err:#}"
            );
        }
    }

    fn never_abort() -> crate::executor::AbortSignal {
        crate::executor::AbortSignal::never()
    }

    #[test]
    fn a_flake_reference_names_its_directory() {
        assert_eq!(
            with_flake_dir("path:/nix/store/x-source".into(), Some("nix")),
            "path:/nix/store/x-source?dir=nix"
        );
        assert_eq!(
            with_flake_dir("git+https://h/r?rev=abc".into(), Some("nix")),
            "git+https://h/r?rev=abc&dir=nix"
        );
        assert_eq!(
            with_flake_dir("path:/nix/store/x-source".into(), None),
            "path:/nix/store/x-source"
        );
    }

    fn setup_from_fixture(
        fixture: &StoreFixture,
        repo: &str,
        attr: &str,
    ) -> (FakeDerivationResolver, FakeDrvReader) {
        let resolver = FakeDerivationResolver::new()
            .with_flake_attrs(repo, vec![attr.to_string()])
            .with_drv_path(repo, attr, fixture.entry_point.clone());

        let drv_reader = FakeDrvReader::from_raw_drvs(fixture.raw_drvs.clone());

        (resolver, drv_reader)
    }

    #[test]
    fn a_fetched_source_keeps_the_commit_it_was_fetched_at() {
        let mut job = make_flake_job("https://h/o/r");
        assert_eq!(
            build_flake_url(&job, Some("/nix/store/x-source")),
            "path:/nix/store/x-source?rev=abc123"
        );

        job.flake_dir = Some("nix".into());
        job.source = FlakeSource::Cached {
            store_path: "/nix/store/x-source".into(),
            commit: Some("abc123".into()),
        };
        assert_eq!(
            build_flake_url(&job, None),
            "path:/nix/store/x-source?rev=abc123&dir=nix"
        );
    }

    #[test]
    fn an_uploaded_source_has_no_commit() {
        let mut job = make_flake_job("https://h/o/r");
        job.source = FlakeSource::Cached {
            store_path: "/nix/store/x-source".into(),
            commit: None,
        };
        assert_eq!(build_flake_url(&job, None), "path:/nix/store/x-source");
    }

    #[test]
    fn cached_source_requires_store_path_present() {
        let cached = FlakeSource::Cached {
            store_path: "/nix/store/abc-source".into(),
            commit: None,
        };
        assert_eq!(
            required_local_source(&cached),
            Some("/nix/store/abc-source")
        );
        let repo = FlakeSource::Repository {
            url: "u".into(),
            commit: "c".into(),
            fetch_submodules: false,
        };
        assert_eq!(required_local_source(&repo), None);
    }

    #[tokio::test]
    async fn test_eval_closure_walk_empty_store() {
        let fixture = load_store(&fixture_dir());
        let repo = "https://example.com/repo";
        let (resolver, drv_reader) = setup_from_fixture(&fixture, repo, "hello");
        let job = make_flake_job(repo);
        let mut reporter = RecordingJobReporter::new();

        evaluate_derivations_with(
            &resolver,
            &drv_reader,
            &job,
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .unwrap();

        assert!(reporter.len() >= 2);

        let all = reporter.all_eval_derivations();
        assert_eq!(all.len(), fixture.derivations.len());
        let entry = all
            .iter()
            .find(|d| d.drv_path == fixture.entry_point)
            .unwrap();
        assert_eq!(entry.attr, "hello");
        if let ReportedEvent::EvalResult { warnings, .. } = reporter.last_eval_result().unwrap() {
            assert!(warnings.is_empty(), "unexpected warnings: {:?}", warnings);
        }
    }

    #[tokio::test]
    async fn the_evaluators_are_released_once_discovery_ends() {
        let fixture = load_store(&fixture_dir());
        let repo = "https://example.com/repo";
        let (resolver, drv_reader) = setup_from_fixture(&fixture, repo, "hello");
        let job = make_flake_job(repo);
        let mut reporter = RecordingJobReporter::new();

        evaluate_derivations_with(
            &resolver,
            &drv_reader,
            &job,
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(resolver.releases(), 1);
    }

    #[tokio::test]
    async fn a_new_server_gets_drv_contents_inline_and_no_drv_push() {
        let fixture = load_store(&fixture_dir());
        let repo = "https://example.com/repo";
        let (resolver, drv_reader) = setup_from_fixture(&fixture, repo, "hello");
        let job = make_flake_job(repo);
        let mut reporter = RecordingJobReporter::new();

        evaluate_derivations_with(
            &resolver,
            &drv_reader,
            &job,
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .unwrap();

        let pushed = reporter.all_pushed_paths();
        assert!(pushed.iter().all(|p| !p.ends_with(".drv")), "{pushed:?}");
        let reported_derivations = reporter.all_eval_derivations();
        assert_eq!(reported_derivations.len(), fixture.derivations.len());
        for d in &reported_derivations {
            assert_eq!(
                d.drv_bytes.as_ref(),
                Some(&fixture.raw_drvs[&d.drv_path]),
                "{}",
                d.drv_path
            );
            for src in &d.input_sources {
                assert!(
                    pushed.contains(src),
                    "{src} of {} was never pushed",
                    d.drv_path
                );
            }
        }
    }

    #[tokio::test]
    async fn an_old_server_still_gets_every_drv_pushed_before_its_report() {
        let fixture = load_store(&fixture_dir());
        let repo = "https://example.com/repo";
        let (resolver, drv_reader) = setup_from_fixture(&fixture, repo, "hello");
        let job = make_flake_job(repo);
        let mut reporter = RecordingJobReporter::new().with_required_drv_uploads();

        evaluate_derivations_with(
            &resolver,
            &drv_reader,
            &job,
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .unwrap();

        let events = reporter.events();
        let mut pushed: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for event in &events {
            match event {
                ReportedEvent::PathsPushed { paths } => {
                    pushed.extend(paths.iter().map(|(path, _)| path.as_str()));
                }
                ReportedEvent::EvalResult { derivations, .. } => {
                    for d in derivations {
                        assert!(
                            pushed.contains(d.drv_path.as_str()),
                            "reported {} before pushing it",
                            d.drv_path
                        );
                        for src in &d.input_sources {
                            assert!(
                                pushed.contains(src.as_str()),
                                "reported {} before pushing its source {src}",
                                d.drv_path
                            );
                        }
                    }
                }
                _ => {}
            }
        }

        assert!(!pushed.is_empty(), "expected at least one push");
        assert!(
            reporter
                .all_eval_derivations()
                .iter()
                .all(|d| d.drv_bytes.is_none())
        );
    }

    #[tokio::test]
    async fn attributes_on_a_derivation_yield_entry_points() {
        let fixture = load_store(&fixture_dir());
        let repo = "https://example.com/repo";
        let resolver = FakeDerivationResolver::new()
            .with_flake_attrs(repo, vec!["pkg".to_owned(), "legacyPkg".to_owned()])
            .with_drv_path(repo, "pkg", fixture.entry_point.clone())
            .with_drv_path(repo, "legacyPkg", fixture.entry_point.clone());
        let drv_reader = FakeDrvReader::from_raw_drvs(fixture.raw_drvs.clone());
        let job = make_flake_job(repo);
        let mut reporter = RecordingJobReporter::new();

        evaluate_derivations_with(
            &resolver,
            &drv_reader,
            &job,
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .unwrap();

        let reported: Vec<(String, String)> = reporter
            .events()
            .into_iter()
            .filter_map(|event| match event {
                ReportedEvent::EvalResult { derivations, .. } => Some(derivations),
                _ => None,
            })
            .flatten()
            .map(|d| (d.attr, d.drv_path))
            .collect();

        let attrs: std::collections::HashSet<&str> = reported
            .iter()
            .map(|(attr, _)| attr.as_str())
            .filter(|attr| !attr.is_empty())
            .collect();
        assert_eq!(
            attrs,
            std::collections::HashSet::from(["pkg", "legacyPkg"]),
            "{reported:?}"
        );

        let mut seen = std::collections::HashSet::new();
        let repeated: Vec<&str> = reported
            .iter()
            .filter(|(attr, _)| !attr.is_empty())
            .map(|(_, path)| path.as_str())
            .filter(|path| !seen.insert(*path))
            .collect();
        assert_eq!(repeated, vec![fixture.entry_point.as_str()], "{reported:?}");
    }

    #[tokio::test]
    async fn each_batch_is_pushed_before_its_report_and_a_shared_source_once() {
        let reporter = RecordingJobReporter::new();
        let (flushes, published) = mpsc::channel(PUBLISH_BACKLOG);
        for drv in ["a.drv", "b.drv"] {
            flushes
                .send(Flush {
                    paths: vec![(drv.into(), Some(120)), ("builder.sh".into(), None)],
                    derivations: vec![DiscoveredDerivation {
                        drv_path: drv.into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        drop(flushes);

        publish(&reporter, published).await.unwrap();

        let events = reporter.events();
        let [
            ReportedEvent::PathsPushed { paths: p1 },
            ReportedEvent::EvalResult { .. },
            ReportedEvent::PathsPushed { paths: p2 },
            ReportedEvent::EvalResult { .. },
        ] = events.as_slice()
        else {
            panic!("a push before each report: {events:?}");
        };
        assert_eq!(
            p1,
            &[
                ("a.drv".to_owned(), Some(120)),
                ("builder.sh".to_owned(), None)
            ]
        );
        assert_eq!(p2, &[("b.drv".to_owned(), Some(120))]);
    }

    #[tokio::test]
    async fn source_files_upload_while_report_waits_for_server() {
        let held_reports = Arc::new(tokio::sync::Semaphore::new(0));
        let mut reporter = RecordingJobReporter::new();
        reporter.eval_report_semaphore = Some(Arc::clone(&held_reports));
        let (flushes, published) = mpsc::channel(PUBLISH_BACKLOG);
        for (drv, source) in [("a.drv", "a.sh"), ("b.drv", "b.sh")] {
            flushes
                .send(Flush {
                    concurrent_paths: vec![(source.into(), None)],
                    derivations: vec![DiscoveredDerivation {
                        drv_path: drv.into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        drop(flushes);
        let source_is_pushed = |source: &str| {
            reporter.events().iter().any(|event| {
                matches!(event, ReportedEvent::PathsPushed { paths } if paths == &[(source.to_owned(), None)])
            })
        };
        let reported_drvs = || {
            reporter
                .events()
                .into_iter()
                .filter_map(|event| match event {
                    ReportedEvent::EvalResult { derivations, .. } => {
                        Some(derivations[0].drv_path.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        let mut publishing = std::pin::pin!(publish(&reporter, published));
        for _ in 0..100 {
            assert!(futures::poll!(publishing.as_mut()).is_pending());
        }
        assert!(source_is_pushed("a.sh") && source_is_pushed("b.sh"));
        assert!(reported_drvs().is_empty());

        held_reports.add_permits(2);
        publishing.await.unwrap();
        assert_eq!(reported_drvs(), ["a.drv", "b.drv"]);
    }

    #[test]
    fn a_drv_nar_size_is_its_framed_contents() {
        fn framed(len: usize) -> usize {
            8 + len.div_ceil(8) * 8
        }
        for len in [0, 1, 7, 8, 9, 3612] {
            let frame: usize = ["nix-archive-1", "(", "type", "regular", "contents"]
                .iter()
                .map(|s| framed(s.len()))
                .sum::<usize>()
                + framed(len)
                + framed(")".len());
            assert_eq!(
                gradient_util::nar::single_file_nar_len(len as u64, false),
                frame as u64,
                "len {len}"
            );
        }
    }

    #[tokio::test]
    async fn a_known_dependency_is_neither_reported_nor_walked() {
        let fixture = load_store(&fixture_dir());
        let repo = "https://example.com/repo";
        let (resolver, drv_reader) = setup_from_fixture(&fixture, repo, "hello");
        let job = make_flake_job(repo);
        let known: Vec<String> = fixture
            .derivations
            .iter()
            .map(|d| d.drv_path.clone())
            .filter(|p| *p != fixture.entry_point)
            .collect();
        let mut reporter = RecordingJobReporter::new()
            .with_required_drv_uploads()
            .with_known_drv_paths(known);

        evaluate_derivations_with(
            &resolver,
            &drv_reader,
            &job,
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .unwrap();

        let all = reporter.all_eval_derivations();
        assert_eq!(all.len(), 1, "only the entry point is walked: {all:?}");
        assert_eq!(all[0].drv_path, fixture.entry_point);
        assert!(
            !all[0].dependencies.is_empty(),
            "the pruned deps stay named"
        );
        let pushed = reporter.all_pushed_paths();
        let drvs: Vec<&String> = pushed.iter().filter(|p| p.ends_with(".drv")).collect();
        assert_eq!(
            drvs,
            vec![&fixture.entry_point],
            "only the walked drv is pushed"
        );
        for src in &all[0].input_sources {
            assert!(pushed.contains(src), "its source {src} goes with it");
        }
    }

    #[tokio::test]
    async fn test_eval_empty_attrs() {
        let resolver = FakeDerivationResolver::new();
        let drv_reader = FakeDrvReader::new();
        let job = make_flake_job("https://example.com/empty");
        let mut reporter = RecordingJobReporter::new();

        evaluate_derivations_with(
            &resolver,
            &drv_reader,
            &job,
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .unwrap();

        if let ReportedEvent::EvalResult { derivations, .. } = reporter.last_eval_result().unwrap()
        {
            assert!(derivations.is_empty());
        } else {
            panic!("expected EvalResult");
        }
    }

    #[tokio::test]
    async fn test_eval_missing_drv_fails_loudly() {
        let resolver = FakeDerivationResolver::new()
            .with_flake_attrs("repo", vec!["pkg".into()])
            .with_drv_path("repo", "pkg", "/nix/store/nonexistent.drv");
        let drv_reader = FakeDrvReader::new();
        let job = make_flake_job("repo");
        let mut reporter = RecordingJobReporter::new();

        let err = evaluate_derivations_with(
            &resolver,
            &drv_reader,
            &job,
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .expect_err("missing .drv must abort the eval");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("nonexistent.drv"),
            "error should mention the missing path: {msg}"
        );
        assert!(
            msg.contains("aborting eval"),
            "error should explain the abort: {msg}"
        );
    }

    #[tokio::test]
    async fn test_eval_aborts_when_signal_set_before_start() {
        let fixture = load_store(&fixture_dir());
        let repo = "https://example.com/repo";
        let (resolver, drv_reader) = setup_from_fixture(&fixture, repo, "hello");
        let job = make_flake_job(repo);
        let mut reporter = RecordingJobReporter::new();

        let (tx, rx) = crate::executor::AbortSignal::channel();
        let mut abort = rx;
        tx.send(true).unwrap();

        let err = evaluate_derivations_with(
            &resolver,
            &drv_reader,
            &job,
            None,
            &mut reporter,
            &mut abort,
            None,
        )
        .await
        .expect_err("aborted eval must return Err");
        assert!(
            format!("{err:#}").contains("aborted by server"),
            "error should mention abort: {err:#}"
        );
        assert!(reporter.is_empty(), "reporter should not see any events");
    }

    fn description(name: &str, license_bytes: usize) -> DerivationMetaReport {
        DerivationMetaReport {
            drv_path: format!("{:0>32}-{name}.drv", 0),
            license_json: Some(format!("\"{}\"", "x".repeat(license_bytes))),
            ..Default::default()
        }
    }

    async fn sent_after_describing(
        descriptions: Vec<DerivationMetaReport>,
        batch_count: usize,
    ) -> Vec<JobUpdateKind> {
        let mut fixture = start_fake_daemon_and_updater(*PROTO_VERSIONS.end(), vec![]).await;
        evaluate_dependency_descriptions_with(
            &FakeDerivationResolver::new().with_dependency_descriptions(descriptions),
            &FakeDrvReader::new(),
            &make_flake_job("https://example.com/repo"),
            &DependencyDescriptionQuery::default(),
            None,
            &mut fixture.updater,
            &mut never_abort(),
        )
        .await
        .unwrap();
        fixture
            .server
            .wait_for_message_condition(|server| server.sent_job_update_kinds().len() > batch_count)
            .await;
        fixture.server.sent_job_update_kinds()
    }

    fn batches_of_descriptions(updates: &[JobUpdateKind]) -> Vec<Vec<DerivationMetaReport>> {
        updates
            .iter()
            .filter_map(|update| match update {
                JobUpdateKind::SbomEvalReport(batch) => Some(batch.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn five_thousand_rows_arrive_in_messages_below_the_batch_limit() {
        let descriptions: Vec<_> = (0..5000)
            .map(|index| description(&format!("package-{index}"), 2000))
            .collect();

        let updates = sent_after_describing(descriptions.clone(), 3).await;

        assert!(matches!(updates[0], JobUpdateKind::EvaluatingFlake));
        let batches = batches_of_descriptions(&updates);
        assert_eq!(batches.len(), 3);
        for batch in &batches {
            let bytes: usize = batch
                .iter()
                .map(|row| row.encoded_size(*PROTO_VERSIONS.end()).unwrap())
                .sum();
            assert!(bytes <= MAX_PROTO_BATCH_BYTES, "{bytes}");
        }
        assert_eq!(batches.concat(), descriptions);
    }

    #[tokio::test]
    async fn descriptions_larger_than_a_message_keep_only_their_drv_path() {
        let small = description("small", 10);
        let large = description("large", MAX_PROTO_BATCH_BYTES);

        let updates = sent_after_describing(vec![large, small.clone()], 1).await;

        let trimmed = DerivationMetaReport {
            drv_path: description("large", 0).drv_path,
            ..Default::default()
        };
        assert_eq!(batches_of_descriptions(&updates), [vec![trimmed, small]]);
    }

    #[tokio::test]
    async fn aborted_descriptions_report_nothing() {
        let mut reporter = RecordingJobReporter::new();
        let (tx, mut abort) = crate::executor::AbortSignal::channel();
        tx.send(true).unwrap();

        let error = evaluate_dependency_descriptions_with(
            &FakeDerivationResolver::new(),
            &FakeDrvReader::new(),
            &make_flake_job("https://example.com/repo"),
            &DependencyDescriptionQuery::default(),
            None,
            &mut reporter,
            &mut abort,
        )
        .await
        .unwrap_err();

        assert!(error.is::<crate::executor::failure::JobAborted>());
        assert!(reporter.is_empty());
    }

    #[derive(Debug)]
    struct StalledResolver;

    #[async_trait::async_trait]
    impl DerivationResolver for StalledResolver {
        async fn list_flake_derivations(
            &self,
            _: &gradient_sources::FlakeEvalTarget,
            _: Vec<String>,
            _: Option<&str>,
            _: &dyn gradient_sources::EvalDependencies,
            _: gradient_sources::FoundDerivations<'_>,
        ) -> Result<FlakeDiscovery> {
            std::future::pending().await
        }

        async fn release_evaluators(&self) {}

        async fn release_all_idle_evaluators(&self) {}
    }

    #[derive(Debug)]
    struct ListingErrorResolver;

    #[async_trait::async_trait]
    impl DerivationResolver for ListingErrorResolver {
        async fn list_flake_derivations(
            &self,
            _: &gradient_sources::FlakeEvalTarget,
            _: Vec<String>,
            _: Option<&str>,
            _: &dyn gradient_sources::EvalDependencies,
            _: gradient_sources::FoundDerivations<'_>,
        ) -> Result<FlakeDiscovery> {
            anyhow::bail!("the evaluator stopped")
        }

        async fn release_evaluators(&self) {}

        async fn release_all_idle_evaluators(&self) {}
    }

    #[tokio::test]
    async fn a_failed_listing_fails_the_job_without_a_reported_result() {
        let mut reporter = RecordingJobReporter::new();

        let err = evaluate_derivations_with(
            &ListingErrorResolver,
            &FakeDrvReader::new(),
            &make_flake_job("https://example.com/repo"),
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .expect_err("a failed listing must fail the job");

        assert!(
            format!("{err:#}").contains("the evaluator stopped"),
            "{err:#}"
        );
        assert!(
            reporter.last_eval_result().is_none(),
            "a reported result would keep the server from another attempt"
        );
    }

    #[tokio::test]
    async fn abort_interrupts_a_running_nix_evaluation() {
        let fixture = load_store(&fixture_dir());
        let (_, drv_reader) = setup_from_fixture(&fixture, "https://example.com/repo", "hello");
        let job = make_flake_job("https://example.com/repo");
        let mut reporter = RecordingJobReporter::new();
        let (tx, mut abort) = crate::executor::AbortSignal::channel();

        let eval = evaluate_derivations_with(
            &StalledResolver,
            &drv_reader,
            &job,
            None,
            &mut reporter,
            &mut abort,
            None,
        );
        let fire = async {
            tokio::task::yield_now().await;
            tx.send(true).unwrap();
            std::future::pending::<()>().await
        };
        let err = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                out = eval => out,
                _ = fire => unreachable!(),
            }
        })
        .await
        .expect("abort must end an evaluation stuck in nix")
        .expect_err("aborted eval must return Err");

        assert!(format!("{err:#}").contains("aborted by server"), "{err:#}");
    }

    async fn evaluate_with(resolver: &FakeDerivationResolver) -> RecordingJobReporter {
        let repo = "https://example.com/repo";
        let mut reporter = RecordingJobReporter::new();
        evaluate_derivations_with(
            resolver,
            &FakeDrvReader::new(),
            &make_flake_job(repo),
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .unwrap();
        reporter
    }

    fn failed_attr_messages(reporter: &RecordingJobReporter) -> Vec<(String, String)> {
        let events = reporter.events();
        let result_at = events
            .iter()
            .rposition(|e| matches!(e, ReportedEvent::EvalResult { .. }))
            .expect("an EvalResult");
        events
            .into_iter()
            .take(result_at)
            .filter_map(|e| match e {
                ReportedEvent::EvalMessage {
                    level: EvalMessageLevel::Error,
                    source,
                    message,
                } => Some((source, message)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_resolve_failure_is_reported_under_its_attribute_before_the_result() {
        let resolver = FakeDerivationResolver::new()
            .with_flake_attrs("https://example.com/repo", vec!["broken".into()]);

        let messages = failed_attr_messages(&evaluate_with(&resolver).await);

        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_eq!(messages[0].0, "nix-eval:broken");
        assert!(messages[0].1.contains("broken"), "{messages:?}");
    }

    #[tokio::test]
    async fn a_discovery_failure_is_reported_under_its_attribute_before_the_result() {
        let resolver = FakeDerivationResolver::new().with_flake_errors(
            "https://example.com/repo",
            vec![AttrError {
                attr: "nixosConfigurations.host".into(),
                message: "boom".into(),
            }],
        );

        let messages = failed_attr_messages(&evaluate_with(&resolver).await);

        assert_eq!(
            messages,
            vec![(
                "nix-eval:nixosConfigurations.host".to_owned(),
                "failed to evaluate 'nixosConfigurations.host': boom".to_owned()
            )]
        );
    }

    #[tokio::test]
    async fn test_eval_dependencies_match_fixture() {
        let fixture = load_store(&fixture_dir());
        let repo = "https://example.com/repo";
        let (resolver, drv_reader) = setup_from_fixture(&fixture, repo, "hello");
        let job = make_flake_job(repo);
        let mut reporter = RecordingJobReporter::new();

        evaluate_derivations_with(
            &resolver,
            &drv_reader,
            &job,
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .unwrap();

        let all = reporter.all_eval_derivations();
        {
            let eval_deps: std::collections::HashMap<&str, Vec<&str>> = all
                .iter()
                .map(|d| {
                    (
                        d.drv_path.as_str(),
                        d.dependencies.iter().map(|s| s.as_str()).collect(),
                    )
                })
                .collect();

            for drv in &fixture.derivations {
                let eval_dep_list = eval_deps
                    .get(drv.drv_path.as_str())
                    .unwrap_or_else(|| panic!("missing {} in eval result", drv.drv_path));
                let fixture_dep_list = fixture.tree.get(&drv.drv_path).unwrap();

                let mut eval_sorted: Vec<&str> = eval_dep_list.clone();
                eval_sorted.sort();
                let mut fixture_sorted: Vec<&str> =
                    fixture_dep_list.iter().map(|s| s.as_str()).collect();
                fixture_sorted.sort();

                assert_eq!(
                    eval_sorted, fixture_sorted,
                    "dependency mismatch for {}",
                    drv.drv_path
                );
            }
        }
    }

    #[derive(Debug)]
    struct WaitsForTheWalk {
        drv_path: String,
        walked: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl DerivationResolver for WaitsForTheWalk {
        async fn list_flake_derivations(
            &self,
            _: &gradient_sources::FlakeEvalTarget,
            _: Vec<String>,
            _: Option<&str>,
            _: &dyn gradient_sources::EvalDependencies,
            found: gradient_sources::FoundDerivations<'_>,
        ) -> Result<FlakeDiscovery> {
            found(vec![(
                "hello".into(),
                Ok(Resolved {
                    drv_path: self.drv_path.clone(),
                    licenses: vec![gpl()],
                    exec: None,
                }),
            )]);
            self.walked.notified().await;
            Ok(FlakeDiscovery::default())
        }

        async fn release_evaluators(&self) {}

        async fn release_all_idle_evaluators(&self) {}
    }

    struct SignalsReads {
        drvs: FakeDrvReader,
        walked: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl DrvReader for SignalsReads {
        async fn read_drv(&self, store_path: &str) -> Result<Vec<u8>> {
            self.walked.notify_one();
            self.drvs.read_drv(store_path).await
        }
    }

    #[tokio::test]
    async fn a_root_is_walked_while_discovery_still_runs() {
        let fixture = load_store(&fixture_dir());
        let walked = Arc::new(tokio::sync::Notify::new());
        let resolver = WaitsForTheWalk {
            drv_path: fixture.entry_point.clone(),
            walked: Arc::clone(&walked),
        };
        let drv_reader = SignalsReads {
            drvs: FakeDrvReader::from_raw_drvs(fixture.raw_drvs.clone()),
            walked,
        };
        let mut reporter = RecordingJobReporter::new();

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            evaluate_derivations_with(
                &resolver,
                &drv_reader,
                &make_flake_job("https://example.com/repo"),
                None,
                &mut reporter,
                &mut never_abort(),
                None,
            ),
        )
        .await
        .expect("discovery waits for a walk that only a streamed root can start")
        .unwrap();

        assert_eq!(
            reporter.all_eval_derivations().len(),
            fixture.derivations.len()
        );
    }

    fn gpl() -> License {
        License::Spdx {
            id: "GPL-3.0-or-later".into(),
        }
    }

    #[tokio::test]
    async fn only_the_root_carries_its_licenses() {
        let fixture = load_store(&fixture_dir());
        let walked = Arc::new(tokio::sync::Notify::new());
        let resolver = WaitsForTheWalk {
            drv_path: fixture.entry_point.clone(),
            walked: Arc::clone(&walked),
        };
        let drv_reader = SignalsReads {
            drvs: FakeDrvReader::from_raw_drvs(fixture.raw_drvs.clone()),
            walked,
        };
        let mut reporter = RecordingJobReporter::new();

        evaluate_derivations_with(
            &resolver,
            &drv_reader,
            &make_flake_job("https://example.com/repo"),
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .unwrap();

        for d in reporter.all_eval_derivations() {
            let expected = if d.drv_path == fixture.entry_point {
                vec![gpl()]
            } else {
                vec![]
            };
            assert_eq!(d.licenses, expected, "{}", d.drv_path);
        }
    }

    #[derive(Debug)]
    struct ResolvesExec(Resolved);

    #[async_trait::async_trait]
    impl DerivationResolver for ResolvesExec {
        async fn list_flake_derivations(
            &self,
            _: &gradient_sources::FlakeEvalTarget,
            _: Vec<String>,
            _: Option<&str>,
            _: &dyn gradient_sources::EvalDependencies,
            found: gradient_sources::FoundDerivations<'_>,
        ) -> Result<FlakeDiscovery> {
            found(vec![("apps.x86_64-linux.train".into(), Ok(self.0.clone()))]);
            Ok(FlakeDiscovery::default())
        }

        async fn release_evaluators(&self) {}

        async fn release_all_idle_evaluators(&self) {}
    }

    async fn eval_fake_flake(drv_reader: &FsDrvReader, drv_path: &str) -> Result<EvalOutcome> {
        evaluate_derivations_with(
            &ResolvesExec(Resolved {
                drv_path: drv_path.to_owned(),
                licenses: vec![],
                exec: None,
            }),
            drv_reader,
            &make_flake_job("https://example.com/repo"),
            None,
            &mut RecordingJobReporter::new(),
            &mut never_abort(),
            None,
        )
        .await
        .inspect_err(|error| drv_reader.exclude_folders_if_retryable(error))
    }

    #[tokio::test]
    async fn missing_input_drv_closes_folder_fails_retryably_and_retry_with_new_folder_succeeds() {
        let parent = tempfile::tempdir().unwrap();
        let write_drvs = |folder: &PendingDerivationFolder| {
            let input = write_drv_file(folder.path(), "input", &[], &[]);
            let target = write_drv_file(folder.path(), "target", &[&input], &[]);
            (input, target)
        };
        let old = Arc::new(make_locked_derivation_folder(parent.path()));
        let (input, target) = write_drvs(&old);
        std::fs::remove_file(old.path().join(strip_store_prefix(&input))).unwrap();
        let reader = reader_without_nix_daemon("");
        reader.add_search_folder(&old);

        let error = eval_fake_flake(&reader, &target).await.unwrap_err();

        assert_eq!(wire_failure(&error).0, BuildFailureKind::Transient);
        assert!(format!("{error:#}").contains(&input), "{error:#}");
        assert!(old.needs_replacement());

        let new = Arc::new(make_locked_derivation_folder(parent.path()));
        write_drvs(&new);
        let retry = reader_without_nix_daemon("");
        retry.add_search_folder(&new);
        eval_fake_flake(&retry, &target).await.unwrap();
        assert!(!new.needs_replacement());
    }

    #[tokio::test]
    async fn unparseable_drv_file_fails_evaluation_and_keeps_folder_open() {
        let parent = tempfile::tempdir().unwrap();
        let folder = Arc::new(make_locked_derivation_folder(parent.path()));
        let target = write_drv_file(folder.path(), "target", &[], &[]);
        std::fs::write(folder.path().join(strip_store_prefix(&target)), "Derive(").unwrap();
        let reader = reader_without_nix_daemon("");
        reader.add_search_folder(&folder);

        let error = eval_fake_flake(&reader, &target).await.unwrap_err();

        assert_eq!(wire_failure(&error).0, BuildFailureKind::Permanent);
        assert!(!folder.needs_replacement());
    }

    #[tokio::test]
    async fn an_exec_root_carries_its_spec_and_its_image_is_a_second_root() {
        let program = numbered_drv(1);
        let image = numbered_drv(2);
        let resolver = ResolvesExec(Resolved {
            drv_path: program.clone(),
            licenses: vec![],
            exec: Some(gradient_wire::types::ExecSpec {
                program: "/nix/store/aaaa-train/bin/train".into(),
                image: Some(image.clone()),
                ..Default::default()
            }),
        });
        let drv_reader = FakeDrvReader::new()
            .with_drv(program.clone(), drv_needing(&[]))
            .with_drv(image.clone(), drv_needing(&[]));
        let mut reporter = RecordingJobReporter::new();

        let outcome = evaluate_derivations_with(
            &resolver,
            &drv_reader,
            &make_flake_job("https://example.com/repo"),
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .unwrap();

        let nodes: Vec<&str> = outcome
            .flake_nodes
            .iter()
            .map(|node| node.path.as_str())
            .collect();
        assert_eq!(nodes, vec!["apps.x86_64-linux.train"], "flake output nodes");
        let reported = reporter.all_eval_derivations();
        let program_root = reported
            .iter()
            .find(|d| d.drv_path == program)
            .expect("the program root is reported");
        assert_eq!(program_root.attr, "apps.x86_64-linux.train");
        assert!(program_root.exec.is_some());
        let image_root = reported
            .iter()
            .find(|d| d.drv_path == image)
            .expect("the image root is reported");
        assert_eq!(
            image_root.attr,
            "apps.x86_64-linux.train.passthru.gradient.image"
        );
        assert_eq!(image_root.exec, None);
    }

    fn numbered_drv(n: usize) -> String {
        format!("/nix/store/{n:032}-n{n}.drv")
    }

    fn drv_needing(inputs: &[String]) -> Vec<u8> {
        let inputs: Vec<String> = inputs
            .iter()
            .map(|path| format!(r#"("{path}",["out"])"#))
            .collect();
        format!(
            r#"Derive([("out","/nix/store/{:032}-out","","")],[{}],[],"x86_64-linux","/bin/sh",[],[("name","n")])"#,
            0,
            inputs.join(",")
        )
        .into_bytes()
    }

    fn drv_padded_to_len(len: usize) -> Vec<u8> {
        let drv = |pad: &str| {
            format!(
                r#"Derive([("out","/nix/store/{:032}-out","","")],[],[],"x86_64-linux","/bin/sh",[],[("name","n"),("pad","{pad}")])"#,
                0
            )
        };
        let pad = "x".repeat(len - drv("").len());
        drv(&pad).into_bytes()
    }

    #[tokio::test]
    async fn an_inline_batch_stays_within_the_payload_budget() {
        use gradient_wire::JOB_LIMITS_SINCE;
        use gradient_wire::codec::to_bytes;

        let wide: Vec<String> = (1..=20).map(numbered_drv).collect();
        let root = numbered_drv(1_000_000);
        let mut drvs: std::collections::HashMap<String, Vec<u8>> = wide
            .iter()
            .map(|path| (path.clone(), drv_padded_to_len(300 * 1024)))
            .collect();
        drvs.insert(root.clone(), drv_needing(&wide));
        let reporter = RecordingJobReporter::new();

        walk_and_publish_fake_raw_derivations_from_entry_paths_as_attribute_names_to_recording_reporter(
            &reporter,
            drvs,
            &[&root],
        )
        .await;

        let reports = reported_eval_result_derivations_per_batch(&reporter);
        assert_eq!(reports.concat().len(), 21);
        assert!(reports.concat().iter().all(|d| d.drv_bytes.is_some()));
        assert!(reports.len() > 1);
        assert!(reports.iter().all(|batch| {
            to_bytes(batch, JOB_LIMITS_SINCE).unwrap().len() <= DEFAULT_MAX_BATCH_BYTES
        }));
    }

    #[tokio::test]
    async fn a_drv_larger_than_the_payload_budget_is_pushed_before_the_report() {
        let big_drv_path = numbered_drv(1);
        let small_drv_path = numbered_drv(2);
        let drvs = std::collections::HashMap::from([
            (
                big_drv_path.clone(),
                drv_padded_to_len(DEFAULT_MAX_BATCH_BYTES + 1),
            ),
            (small_drv_path.clone(), drv_needing(&[])),
        ]);
        let reporter = RecordingJobReporter::new();

        walk_and_publish_fake_raw_derivations_from_entry_paths_as_attribute_names_to_recording_reporter(
            &reporter,
            drvs,
            &[&big_drv_path, &small_drv_path],
        )
        .await;

        assert_eq!(
            reporter
                .all_pushed_paths()
                .iter()
                .filter(|p| p.ends_with(".drv"))
                .collect::<Vec<_>>(),
            vec![&big_drv_path]
        );
        assert!(reporter.push_finished_before_report(&big_drv_path));
        assert_eq!(reporter.reported(&big_drv_path).drv_bytes, None);
        assert!(reporter.reported(&small_drv_path).drv_bytes.is_some());
    }

    struct StoreBeforeUploadReader<'a> {
        drvs: FakeDrvReader,
        reporter: &'a RecordingJobReporter,
    }

    #[async_trait::async_trait]
    impl DrvReader for StoreBeforeUploadReader<'_> {
        async fn read_drv(&self, store_path: &str) -> Result<Vec<u8>> {
            self.drvs.read_drv(store_path).await
        }

        async fn store_drv_and_deps(&self, store_path: &str) -> Result<()> {
            assert!(
                !self
                    .reporter
                    .all_pushed_paths()
                    .contains(&store_path.to_owned())
            );
            self.drvs.store_drv_and_deps(store_path).await
        }
    }

    #[tokio::test]
    async fn only_a_drv_uploaded_by_store_path_is_written_to_the_store_first() {
        let big = numbered_drv(1);
        let small = numbered_drv(2);
        let drvs = std::collections::HashMap::from([
            (big.clone(), drv_padded_to_len(DEFAULT_MAX_BATCH_BYTES + 1)),
            (small.clone(), drv_needing(&[])),
        ]);
        for (reporter, expected) in [
            (RecordingJobReporter::new(), vec![big.clone()]),
            (
                RecordingJobReporter::new().with_required_drv_uploads(),
                vec![big.clone(), small.clone()],
            ),
        ] {
            let reader = StoreBeforeUploadReader {
                drvs: FakeDrvReader::from_raw_drvs(drvs.clone()),
                reporter: &reporter,
            };

            walk_and_publish(
                &Imports::new(&reporter, &reader, never_abort()),
                [&big, &small]
                    .map(|root| Root {
                        drv_path: root.clone(),
                        attr: root.clone(),
                        ifd: false,
                        licenses: vec![],
                        exec: None,
                    })
                    .into(),
                &mut never_abort(),
            )
            .await
            .unwrap();

            let mut stored = reader.drvs.stored_drv_paths();
            stored.sort_unstable();
            assert_eq!(stored, expected);
        }
    }

    #[tokio::test]
    async fn custom_eval_chunk_bytes_bounds_batches_and_inline_drv_cutoff() {
        use gradient_wire::JOB_LIMITS_SINCE;
        use gradient_wire::codec::to_bytes;

        const CUSTOM_LIMIT: usize = 16 * 1024;
        let big_drv_path = numbered_drv(1);
        let inline_drvs: Vec<String> = (2..=11).map(numbered_drv).collect();
        let mut drvs: std::collections::HashMap<String, Vec<u8>> = inline_drvs
            .iter()
            .map(|path| (path.clone(), drv_padded_to_len(6 * 1024)))
            .collect();
        drvs.insert(big_drv_path.clone(), drv_padded_to_len(CUSTOM_LIMIT + 1));
        let roots: Vec<&str> = std::iter::once(big_drv_path.as_str())
            .chain(inline_drvs.iter().map(String::as_str))
            .collect();
        let reporter = RecordingJobReporter::new().with_eval_result_batch_byte_limit(CUSTOM_LIMIT);

        walk_and_publish_fake_raw_derivations_from_entry_paths_as_attribute_names_to_recording_reporter(
            &reporter,
            drvs,
            &roots,
        )
        .await;

        assert_eq!(
            reporter
                .all_pushed_paths()
                .iter()
                .filter(|p| p.ends_with(".drv"))
                .collect::<Vec<_>>(),
            vec![&big_drv_path]
        );
        assert!(reporter.push_finished_before_report(&big_drv_path));
        assert_eq!(reporter.reported(&big_drv_path).drv_bytes, None);
        for path in &inline_drvs {
            assert!(reporter.reported(path).drv_bytes.is_some());
        }
        let reports = reported_eval_result_derivations_per_batch(&reporter);
        assert!(reports.len() > 2);
        assert!(
            reports
                .iter()
                .all(|batch| { to_bytes(batch, JOB_LIMITS_SINCE).unwrap().len() <= CUSTOM_LIMIT })
        );
    }

    #[tokio::test]
    async fn the_walk_goes_deep_before_finishing_a_wide_level() {
        let repo = "https://example.com/repo";
        let wide: Vec<String> = (1..=2000).map(numbered_drv).collect();
        let chain: Vec<String> = (9001..=9004).map(numbered_drv).collect();
        let root = numbered_drv(1_000_000);
        let mut drvs: std::collections::HashMap<String, Vec<u8>> = wide
            .iter()
            .map(|path| (path.clone(), drv_needing(&[])))
            .collect();
        for link in chain.windows(2) {
            drvs.insert(link[0].clone(), drv_needing(&link[1..]));
        }
        drvs.insert(chain[3].clone(), drv_needing(&[]));
        let mut needed = wide.clone();
        needed.push(chain[0].clone());
        drvs.insert(root.clone(), drv_needing(&needed));
        let resolver = FakeDerivationResolver::new()
            .with_flake_attrs(repo, vec!["root".into()])
            .with_drv_path(repo, "root", root);
        let mut reporter = RecordingJobReporter::new();

        evaluate_derivations_with(
            &resolver,
            &FakeDrvReader::from_raw_drvs(drvs),
            &make_flake_job(repo),
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .unwrap();

        let order: Vec<String> = reporter
            .all_eval_derivations()
            .iter()
            .map(|d| d.drv_path.clone())
            .collect();
        let at = |path: &String| order.iter().position(|o| o == path).unwrap();
        assert_eq!(order.len(), 2005);
        assert!(
            at(&chain[3]) < at(&wide[0]),
            "the end of the chain waits behind the whole wide level"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_next_wave_is_asked_about_before_the_last_answer_arrives() {
        let parents: Vec<String> = (1..=600).map(numbered_drv).collect();
        let children: Vec<String> = (1001..=1600).map(numbered_drv).collect();
        let root = numbered_drv(1_000_000);
        let mut drvs: std::collections::HashMap<String, Vec<u8>> = parents
            .iter()
            .zip(&children)
            .map(|(parent, child)| (parent.clone(), drv_needing(std::slice::from_ref(child))))
            .collect();
        drvs.extend(
            children
                .iter()
                .map(|child| (child.clone(), drv_needing(&[]))),
        );
        drvs.insert(root.clone(), drv_needing(&parents));
        let reporter =
            RecordingJobReporter::new().with_known_query_delay(std::time::Duration::from_secs(1));

        let reader = FakeDrvReader::from_raw_drvs(drvs);
        walk_and_publish(
            &Imports::new(&reporter, &reader, never_abort()),
            vec![Root {
                drv_path: root.clone(),
                attr: "root".into(),
                ifd: false,
                licenses: vec![],
                exec: None,
            }],
            &mut never_abort(),
        )
        .await
        .unwrap();

        let mut walked: Vec<String> = reporter
            .all_eval_derivations()
            .into_iter()
            .map(|d| d.drv_path)
            .collect();
        walked.sort_unstable();
        let mut expected: Vec<String> = [vec![root], parents, children].concat();
        expected.sort_unstable();
        assert_eq!(
            walked, expected,
            "every derivation is reported exactly once"
        );
        let peak = reporter.peak_known_queries_in_flight();
        assert!(
            peak > 2,
            "At most 2 known-derivation queries overlap at a time."
        );
        assert!(peak <= KNOWN_QUERIES_IN_FLIGHT, "{peak} queries in flight");
    }

    fn reported_eval_result_derivations_per_batch(
        reporter: &RecordingJobReporter,
    ) -> Vec<Vec<DiscoveredDerivation>> {
        reporter
            .events()
            .into_iter()
            .filter_map(|event| match event {
                ReportedEvent::EvalResult { derivations, .. } => Some(derivations),
                _ => None,
            })
            .collect()
    }

    async fn walk_and_publish_fake_raw_derivations_from_entry_paths_as_attribute_names_to_recording_reporter(
        reporter: &RecordingJobReporter,
        drvs: std::collections::HashMap<String, Vec<u8>>,
        roots: &[&str],
    ) {
        let reader = FakeDrvReader::from_raw_drvs(drvs);
        walk_and_publish(
            &Imports::new(reporter, &reader, never_abort()),
            roots
                .iter()
                .map(|root| Root {
                    drv_path: (*root).to_owned(),
                    attr: (*root).to_owned(),
                    ifd: false,
                    licenses: vec![],
                    exec: None,
                })
                .collect(),
            &mut never_abort(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn walk_more_than_500_derivations_reports_eval_result_batches_of_at_most_500_derivations()
    {
        let wide: Vec<String> = (1..=1200).map(numbered_drv).collect();
        let root = numbered_drv(1_000_000);
        let mut drvs: std::collections::HashMap<String, Vec<u8>> = wide
            .iter()
            .map(|path| (path.clone(), drv_needing(&[])))
            .collect();
        drvs.insert(root.clone(), drv_needing(&wide));
        let reporter = RecordingJobReporter::new();

        walk_and_publish_fake_raw_derivations_from_entry_paths_as_attribute_names_to_recording_reporter(
            &reporter,
            drvs,
            &[&root],
        )
        .await;

        let derivation_counts_per_reported_eval_result_batch: Vec<usize> =
            reported_eval_result_derivations_per_batch(&reporter)
                .iter()
                .map(Vec::len)
                .collect();
        assert_eq!(
            derivation_counts_per_reported_eval_result_batch
                .iter()
                .sum::<usize>(),
            1201
        );
        assert_eq!(
            derivation_counts_per_reported_eval_result_batch
                .iter()
                .max(),
            Some(&500),
            "Number of derivations per batch: {derivation_counts_per_reported_eval_result_batch:?}"
        );
    }

    #[tokio::test]
    async fn report_batch_reaches_server_before_large_closure_walk_ends() {
        let wide: Vec<String> = (1..=1200).map(numbered_drv).collect();
        let root = numbered_drv(1_000_000);
        let mut drvs: std::collections::HashMap<String, Vec<u8>> = wide
            .iter()
            .map(|path| (path.clone(), drv_needing(&[])))
            .collect();
        drvs.insert(root.clone(), drv_needing(&wide));
        let reporter = RecordingJobReporter::new().with_required_drv_uploads();

        walk_and_publish_fake_raw_derivations_from_entry_paths_as_attribute_names_to_recording_reporter(
            &reporter,
            drvs,
            &[&root],
        )
        .await;

        let events = reporter.events();
        let first_report = events
            .iter()
            .position(|event| matches!(event, ReportedEvent::EvalResult { .. }))
            .unwrap();
        assert!(events[first_report..].iter().any(|event| matches!(
            event,
            ReportedEvent::PathsPushed { paths } if !paths.is_empty()
        )));
    }

    #[tokio::test]
    async fn large_closure_eval_results_are_batched_and_drv_and_input_source_paths_are_pushed_before_each_report()
     {
        let wide: Vec<String> = (1..=1200).map(numbered_drv).collect();
        let root = numbered_drv(1_000_000);
        let mut drvs: std::collections::HashMap<String, Vec<u8>> = wide
            .iter()
            .map(|path| (path.clone(), drv_needing(&[])))
            .collect();
        drvs.insert(root.clone(), drv_needing(&wide));
        let reporter = RecordingJobReporter::new().with_required_drv_uploads();

        walk_and_publish_fake_raw_derivations_from_entry_paths_as_attribute_names_to_recording_reporter(
            &reporter,
            drvs,
            &[&root],
        )
        .await;

        let mut pushed = std::collections::HashSet::new();
        let mut batch = 0;
        for event in reporter.events() {
            match event {
                ReportedEvent::PathsPushed { paths } => {
                    pushed.extend(paths.into_iter().map(|(path, _)| path));
                }
                ReportedEvent::EvalResult { derivations, .. } => {
                    batch += 1;
                    for d in &derivations {
                        for path in std::iter::once(&d.drv_path).chain(&d.input_sources) {
                            assert!(
                                pushed.contains(path),
                                "Batch {batch} reported {path} before the upload."
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        assert!(
            batch >= 3,
            "Reports for a closure of 1201 derivations use multiple batches."
        );
    }

    #[tokio::test]
    async fn derivation_batch_sends_at_byte_limit_before_500_derivations() {
        let known_derivation_paths_used_only_as_unwalked_dependencies: Vec<String> =
            (1..=100).map(numbered_drv).collect();
        let parents: Vec<String> = (1001..=1400).map(numbered_drv).collect();
        let root = numbered_drv(1_000_000);
        let mut drvs: std::collections::HashMap<String, Vec<u8>> = parents
            .iter()
            .map(|parent| {
                (
                    parent.clone(),
                    drv_needing(&known_derivation_paths_used_only_as_unwalked_dependencies),
                )
            })
            .collect();
        drvs.insert(root.clone(), drv_needing(&parents));
        let reporter = RecordingJobReporter::new().with_known_drv_paths(
            known_derivation_paths_used_only_as_unwalked_dependencies.clone(),
        );

        walk_and_publish_fake_raw_derivations_from_entry_paths_as_attribute_names_to_recording_reporter(
            &reporter,
            drvs,
            &[&root],
        )
        .await;

        let reported_eval_result_batches = reported_eval_result_derivations_per_batch(&reporter);
        assert_eq!(reported_eval_result_batches.concat().len(), 401);
        assert!(reported_eval_result_batches.len() > 1);
        for two_consecutive_reported_batches in reported_eval_result_batches.windows(2) {
            let reported_batch_encoded_byte_size_sum: usize = two_consecutive_reported_batches[0]
                .iter()
                .map(discovered_derivation_encoded_size)
                .sum();
            assert!(
                reported_batch_encoded_byte_size_sum <= DEFAULT_MAX_BATCH_BYTES,
                "Batch of {reported_batch_encoded_byte_size_sum} bytes is above the byte limit"
            );
            assert!(
                reported_batch_encoded_byte_size_sum
                    + discovered_derivation_encoded_size(&two_consecutive_reported_batches[1][0])
                    > DEFAULT_MAX_BATCH_BYTES,
                "The code sent a batch of {reported_batch_encoded_byte_size_sum} bytes even though the next record still had room."
            );
        }
    }

    #[tokio::test]
    async fn oversized_record_stays_in_own_batch() {
        let known_derivation_paths_used_only_as_unwalked_dependencies: Vec<String> = (1
            ..=DEFAULT_MAX_BATCH_BYTES / 40)
            .map(numbered_drv)
            .collect();
        let small_entry_derivation_path_before_oversized = numbered_drv(1_000_000);
        let entry_derivation_path_with_oversized_record = numbered_drv(2_000_000);
        let drvs = std::collections::HashMap::from([
            (
                small_entry_derivation_path_before_oversized.clone(),
                drv_needing(&[]),
            ),
            (
                entry_derivation_path_with_oversized_record.clone(),
                drv_needing(&known_derivation_paths_used_only_as_unwalked_dependencies),
            ),
        ]);
        let reporter = RecordingJobReporter::new()
            .with_known_drv_paths(known_derivation_paths_used_only_as_unwalked_dependencies);

        walk_and_publish_fake_raw_derivations_from_entry_paths_as_attribute_names_to_recording_reporter(
            &reporter,
            drvs,
            &[
                &small_entry_derivation_path_before_oversized,
                &entry_derivation_path_with_oversized_record,
            ],
        )
        .await;

        let reported_eval_result_batches = reported_eval_result_derivations_per_batch(&reporter);
        let reported_batch_with_oversized_derivation_record = reported_eval_result_batches
            .iter()
            .find(|batch| {
                batch
                    .iter()
                    .any(|d| d.drv_path == entry_derivation_path_with_oversized_record)
            })
            .unwrap();
        assert_eq!(
            reported_batch_with_oversized_derivation_record.len(),
            1,
            "A record over the size limit is in the same batch as other records."
        );
        assert!(
            discovered_derivation_encoded_size(&reported_batch_with_oversized_derivation_record[0])
                > DEFAULT_MAX_BATCH_BYTES
        );
    }

    fn assert_input_derivations_are_reported_before_dependent_derivations(
        derivation_records_in_report_order: &[DiscoveredDerivation],
    ) {
        let reported_drv_paths_in_report_order: Vec<&str> = derivation_records_in_report_order
            .iter()
            .map(|discovered_derivation| discovered_derivation.drv_path.as_str())
            .collect();
        for (derivation_record_position, discovered_derivation) in
            derivation_records_in_report_order.iter().enumerate()
        {
            for input_derivation_drv_path in &discovered_derivation.dependencies {
                assert!(
                    !reported_drv_paths_in_report_order[derivation_record_position..]
                        .contains(&input_derivation_drv_path.as_str()),
                    "The worker reported the input derivation {input_derivation_drv_path} at the same position as its dependent {dependent} or after it.",
                    dependent = discovered_derivation.drv_path
                );
            }
        }
    }

    #[tokio::test]
    async fn test_derivation_chain_longer_than_report_batch_reports_each_input_before_its_dependent()
     {
        let fake_resolver_flake_repository_url = "https://example.com/repo";
        let chain_derivation_paths: Vec<String> =
            (1..=EVAL_BATCH_SIZE + 100).map(numbered_drv).collect();
        let expected_top_level_derivation_path = numbered_drv(1_000_000);
        let mut drvs: std::collections::HashMap<String, Vec<u8>> = chain_derivation_paths
            .windows(2)
            .map(|link| (link[0].clone(), drv_needing(&link[1..])))
            .collect();
        drvs.insert(
            chain_derivation_paths.last().unwrap().clone(),
            drv_needing(&[]),
        );
        drvs.insert(
            expected_top_level_derivation_path.clone(),
            drv_needing(&chain_derivation_paths[..1]),
        );
        let resolver = FakeDerivationResolver::new()
            .with_flake_attrs(fake_resolver_flake_repository_url, vec!["root".into()])
            .with_drv_path(
                fake_resolver_flake_repository_url,
                "root",
                expected_top_level_derivation_path,
            );
        let mut reporter = RecordingJobReporter::new();

        evaluate_derivations_with(
            &resolver,
            &FakeDrvReader::from_raw_drvs(drvs),
            &make_flake_job(fake_resolver_flake_repository_url),
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .unwrap();

        assert!(
            reported_eval_result_derivations_per_batch(&reporter).len() >= 2,
            "Chains longer than one report batch require multiple batches."
        );
        assert_eq!(
            reporter.all_eval_derivations().len(),
            chain_derivation_paths.len() + 1
        );
        assert_input_derivations_are_reported_before_dependent_derivations(
            &reporter.all_eval_derivations(),
        );
    }

    #[tokio::test]
    async fn test_diamond_shared_input_reported_once_before_both_dependents() {
        let shared_input_derivation_path = numbered_drv(1);
        let over_500_derivation_paths_with_one_shared_input: Vec<String> =
            (2..=EVAL_BATCH_SIZE + 101).map(numbered_drv).collect();
        let top_derivation_store_path = numbered_drv(1_000_000);
        let mut drvs: std::collections::HashMap<String, Vec<u8>> =
            over_500_derivation_paths_with_one_shared_input
                .iter()
                .map(|path| {
                    (
                        path.clone(),
                        drv_needing(std::slice::from_ref(&shared_input_derivation_path)),
                    )
                })
                .collect();
        drvs.insert(shared_input_derivation_path.clone(), drv_needing(&[]));
        drvs.insert(
            top_derivation_store_path.clone(),
            drv_needing(&over_500_derivation_paths_with_one_shared_input),
        );
        let reporter = RecordingJobReporter::new();

        walk_and_publish_fake_raw_derivations_from_entry_paths_as_attribute_names_to_recording_reporter(
            &reporter,
            drvs,
            &[&top_derivation_store_path],
        )
        .await;

        let reported_drv_paths_in_report_order: Vec<String> = reporter
            .all_eval_derivations()
            .into_iter()
            .map(|discovered_derivation| discovered_derivation.drv_path)
            .collect();
        assert_eq!(
            reported_drv_paths_in_report_order
                .iter()
                .filter(|path| **path == shared_input_derivation_path)
                .count(),
            1,
            "Report the shared input exactly once."
        );
        let reported_batches = reported_eval_result_derivations_per_batch(&reporter);
        assert!(
            reported_batches.len() >= 2,
            "Multiple report batches cover a fan that is wider than one report batch."
        );
        let mut already_reported_derivation_paths = std::collections::HashSet::new();
        for (reported_batch_number, batch) in reported_batches.iter().enumerate() {
            for discovered_derivation in batch {
                for input in &discovered_derivation.dependencies {
                    assert!(
                        already_reported_derivation_paths.contains(input),
                        "Batch {reported_batch_number} reported {dependent} before input {input}.",
                        dependent = discovered_derivation.drv_path
                    );
                }
                already_reported_derivation_paths.insert(discovered_derivation.drv_path.clone());
            }
        }
    }

    const DYNAMIC: &str = "/nix/store/ddddddddddddddddddddddddddddddd1-dynamic.drv";
    const MAKER: &str = "/nix/store/ddddddddddddddddddddddddddddddd2-maker.drv";
    const PRODUCED: &str = "/nix/store/ddddddddddddddddddddddddddddddd3-produced.drv";
    const PRODUCED_INPUT: &str = "/nix/store/ddddddddddddddddddddddddddddddd4-input.drv";

    fn leaf_drv(name: &str, inputs: &str) -> Vec<u8> {
        format!(
            r#"Derive([("out","/nix/store/fffffffffffffffffffffffffffffff1-{name}","","")],[{inputs}],[],"x86_64-linux","/bin/sh",[],[("name","{name}")])"#
        )
        .into_bytes()
    }

    fn dynamic_drvs() -> FakeDrvReader {
        FakeDrvReader::new()
            .with_drv(
                DYNAMIC,
                format!(
                    r#"DrvWithVersion("xp-dyn-drv",[("out","","r:sha256","")],[("{MAKER}",([],[("out",["out"])]))],[],"x86_64-linux","/bin/sh",[],[("name","dynamic")])"#
                )
                .into_bytes(),
            )
            .with_drv(
                MAKER,
                br#"Derive([("out","","text:sha256","")],[],[],"x86_64-linux","/bin/sh",[],[("name","maker")])"#.to_vec(),
            )
            .with_drv(PRODUCED, leaf_drv("produced", &format!(r#"("{PRODUCED_INPUT}",["out"])"#)))
            .with_drv(PRODUCED_INPUT, leaf_drv("input", ""))
    }

    #[tokio::test]
    async fn a_dynamic_input_is_built_and_the_derivation_it_produces_is_walked() {
        let realised = Realisation {
            drv_path: MAKER.into(),
            output: "out".into(),
            path: PRODUCED.into(),
        };
        let reporter = RecordingJobReporter::new().with_import_outcome(
            MAKER,
            ImportOutcome::Completed {
                realisations: vec![realised.clone()],
            },
        );
        let reader = dynamic_drvs();

        walk_and_publish(
            &Imports::new(&reporter, &reader, never_abort()),
            vec![Root {
                drv_path: DYNAMIC.into(),
                attr: "dynamic".into(),
                ifd: false,
                licenses: vec![],
                exec: None,
            }],
            &mut never_abort(),
        )
        .await
        .unwrap();

        let walked = reporter.all_eval_derivations();
        let dynamic = walked
            .iter()
            .find(|d| d.drv_path == DYNAMIC)
            .expect("the dynamic derivation is reported");
        assert_eq!(
            dynamic.dependencies,
            vec![MAKER.to_owned(), PRODUCED.to_owned()]
        );
        for path in [PRODUCED, PRODUCED_INPUT] {
            assert!(
                walked.iter().any(|d| d.drv_path == path),
                "{path} is walked: {walked:?}"
            );
        }
        assert!(
            reporter.events().iter().any(|e| matches!(e,
                ReportedEvent::RealisationsRegistered { realisations } if realisations == std::slice::from_ref(&realised))),
            "the realised derivation is registered locally"
        );
    }

    fn resolved_entry_point(attr: &str, drv_path: &str) -> ResolvedDerivation {
        (
            attr.to_owned(),
            Ok(Resolved {
                drv_path: drv_path.to_owned(),
                licenses: vec![],
                exec: None,
            }),
        )
    }

    fn drv_paths_per_batch(batches: &[Vec<DiscoveredDerivation>]) -> Vec<Vec<String>> {
        batches
            .iter()
            .map(|batch| batch.iter().map(|d| d.drv_path.clone()).collect())
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_partly_filled_batch_is_reported_while_discovery_still_runs() {
        let early = numbered_drv(1);
        let late = numbered_drv(2);
        let reader = FakeDrvReader::from_raw_drvs(
            [
                (early.clone(), drv_needing(&[])),
                (late.clone(), drv_needing(&[])),
            ]
            .into(),
        );
        let reporter = RecordingJobReporter::new().with_required_drv_uploads();
        let abort = never_abort();
        let (found_tx, mut found_rx) = mpsc::unbounded_channel();
        let (flushes, published) = mpsc::channel(PUBLISH_BACKLOG);
        let discovery = async {
            found_tx
                .send(resolved_entry_point("early", &early))
                .unwrap();
            tokio::time::sleep(EVAL_RESULT_BATCH_MAX_AGE + std::time::Duration::from_secs(1)).await;
            let reported_during_discovery = reported_eval_result_derivations_per_batch(&reporter);
            found_tx.send(resolved_entry_point("late", &late)).unwrap();
            drop(found_tx);
            reported_during_discovery
        };
        let walk = ClosureWalker::new(Imports::new(&reporter, &reader, never_abort()), flushes)
            .walk_found(&mut found_rx, &abort);

        let (reported_during_discovery, walked, published) =
            tokio::join!(discovery, walk, publish(&reporter, published));
        published.unwrap();
        let (_, last_batch) = walked.unwrap();

        assert_eq!(
            drv_paths_per_batch(&reported_during_discovery),
            [[early.clone()]]
        );
        assert_eq!(drv_paths_per_batch(&[last_batch]), [[late]]);
        assert!(reporter.all_pushed_paths().contains(&early));
    }

    #[derive(Debug)]
    struct PausesDiscoveryAfterOneEntryPoint {
        drv_path: String,
    }

    #[async_trait::async_trait]
    impl DerivationResolver for PausesDiscoveryAfterOneEntryPoint {
        async fn list_flake_derivations(
            &self,
            _: &gradient_sources::FlakeEvalTarget,
            _: Vec<String>,
            _: Option<&str>,
            _: &dyn gradient_sources::EvalDependencies,
            found: gradient_sources::FoundDerivations<'_>,
        ) -> Result<FlakeDiscovery> {
            found(vec![resolved_entry_point("early", &self.drv_path)]);
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            Ok(FlakeDiscovery {
                warnings: vec!["a warning".into(), "a warning".into()],
                errors: vec![AttrError {
                    attr: "broken".into(),
                    message: "boom".into(),
                }],
                deferred: vec![],
            })
        }

        async fn release_evaluators(&self) {}

        async fn release_all_idle_evaluators(&self) {}
    }

    #[tokio::test(start_paused = true)]
    async fn the_last_eval_result_keeps_warnings_and_attribute_errors_after_an_early_batch() {
        let early = numbered_drv(1);
        let resolver = PausesDiscoveryAfterOneEntryPoint {
            drv_path: early.clone(),
        };
        let mut reporter = RecordingJobReporter::new();

        evaluate_derivations_with(
            &resolver,
            &FakeDrvReader::from_raw_drvs([(early.clone(), drv_needing(&[]))].into()),
            &make_flake_job("https://example.com/repo"),
            None,
            &mut reporter,
            &mut never_abort(),
            None,
        )
        .await
        .unwrap();

        let results: Vec<(Vec<String>, Vec<String>, Vec<String>)> = reporter
            .events()
            .into_iter()
            .filter_map(|event| match event {
                ReportedEvent::EvalResult {
                    derivations,
                    warnings,
                    errors,
                } => Some((
                    derivations.into_iter().map(|d| d.drv_path).collect(),
                    warnings,
                    errors,
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            results,
            [
                (vec![early], vec![], vec![]),
                (vec![], vec!["a warning".to_owned()], vec![]),
            ]
        );
        assert_eq!(
            failed_attr_messages(&reporter),
            [(
                "nix-eval:broken".to_owned(),
                "failed to evaluate 'broken': boom".to_owned()
            )]
        );
    }
}
