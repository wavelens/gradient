/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! An output is probed once its shared build or the shared build above it is needed, never on
//! its batch landing. Probing is HTTP and must stay off every graph path. A network round trip
//! would otherwise hold the single graph writer's transaction.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use gradient_core::upstream::UpstreamQueryLimits;
use gradient_db::{DbContext, WorkerDb};
use gradient_entity::StorePath;
use gradient_graph::Graph;
use gradient_types::*;
use gradient_util::supervision::{Pass, PassError};
use sea_orm::sea_query::Query;
use sea_orm::{
    ColumnTrait, Condition, EntityTrait, FromQueryResult, JoinType, QueryFilter, QueryOrder,
    QuerySelect, QueryTrait, RelationTrait,
};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::{Mutex, Notify};
use tracing::{debug, error, warn};

use crate::eval::{EvaluationUpstreams, ProbeAnswer};

pub(crate) const PROBE_BATCH: usize = 256;
pub(crate) const PROBE_IN_FLIGHT: usize = 4;

const PROBE_SWEEP: Duration = Duration::from_secs(60);
const PROBE_SWEEP_BUSY_MAX: Duration = Duration::from_secs(600);
const PROBE_DESCENT: Duration = Duration::from_secs(60);
pub(crate) const PROBE_RETRY_BASE_DELAY: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
pub(crate) const MAX_SINGLE_BUILD_UPSTREAM_HIT_WRITE_FAILURES: u32 = 5;

type Inbox = Mutex<Option<UnboundedReceiver<Vec<DerivationId>>>>;

pub(crate) struct UpstreamProbe {
    db: WorkerDb,
    user_supplied_url_http_client: gradient_util::http::HttpClientForUserSuppliedUrls,
    store_path_mapping: Arc<dyn StorePathMapping>,
    graph: Arc<Graph>,
    upstream_query: Arc<UpstreamQueryLimits>,
    wake: Arc<Notify>,
    inbox: Inbox,
    swept: Mutex<Instant>,
    unprobed_build_ids: Mutex<HashSet<DerivationId>>,
    unanswered_build_ids: Mutex<BuildRetryQueue>,
    failed_writes: Mutex<HashMap<DerivationId, FailedHitWrite>>,
}

#[derive(Clone, Copy, Debug, Default)]
struct FailedHitWrite {
    max_chunk_builds: usize,
    single_build_failed_writes: u32,
}

impl UpstreamProbe {
    pub(crate) fn new(
        db: &DbContext,
        graph: &Arc<Graph>,
        upstream_query: &Arc<UpstreamQueryLimits>,
    ) -> Self {
        Self {
            db: db.worker_db.clone(),
            user_supplied_url_http_client: db.user_supplied_url_http_client.clone(),
            store_path_mapping: Arc::clone(&db.store_path_mapping),
            graph: Arc::clone(graph),
            upstream_query: Arc::clone(upstream_query),
            wake: db.memory.probe_requests.wake(),
            inbox: Mutex::new(db.memory.probe_requests.take_inbox()),
            swept: Mutex::new(Instant::now()),
            unprobed_build_ids: Mutex::default(),
            unanswered_build_ids: Mutex::default(),
            failed_writes: Mutex::default(),
        }
    }

    pub(crate) async fn probe_pass(&self) -> Result<()> {
        let started = Instant::now();
        let mut requested: Vec<DerivationId> =
            drain_requests(&self.inbox).await.into_iter().collect();
        {
            let mut unprobed = self.unprobed_build_ids.lock().await;
            unprobed.extend(requested);
            unprobed.extend(
                self.unanswered_build_ids
                    .lock()
                    .await
                    .take_retry_ready(Instant::now()),
            );
            requested = unprobed.iter().copied().collect();
        }
        let sweep_interval = if requested.is_empty() {
            PROBE_SWEEP
        } else {
            PROBE_SWEEP_BUSY_MAX
        };
        if sweep_due(&self.swept, sweep_interval).await {
            requested.extend(all_unanswered_need_ids(&self.db).await?);
        }
        requested.sort_unstable();
        requested.dedup();

        let mut queue = BuildQueue {
            failed_writes: self.failed_writes.lock().await.clone(),
            ..Default::default()
        };
        let roots = wanted_uncached(&self.db, &requested).await?;
        *self.unprobed_build_ids.lock().await = roots.iter().copied().collect();
        queue.push_roots(roots);

        let mut in_flight = FuturesUnordered::new();
        let mut unprobed_after_errors = Vec::new();
        let mut first_error = None;
        loop {
            while first_error.is_none()
                && in_flight.len() < PROBE_IN_FLIGHT
                && started.elapsed() < PROBE_DESCENT
            {
                let chunk = queue.next_chunk(PROBE_BATCH);
                if chunk.is_empty() {
                    break;
                }
                match load_unprobed_dependency_pairs(&self.db, &chunk).await {
                    Ok(pairs) => {
                        self.unprobed_build_ids
                            .lock()
                            .await
                            .extend(pairs.iter().map(|(_, dependency)| *dependency));
                        queue.push_dependencies(pairs);
                    }
                    Err(e) => {
                        unprobed_after_errors.extend(chunk);
                        first_error = Some(e);
                        break;
                    }
                }
                in_flight.push(async move {
                    let result = self.probe_chunk(&chunk).await;
                    (chunk, result)
                });
            }

            let Some((chunk, result)) = in_flight.next().await else {
                break;
            };
            match result {
                Ok(result) => {
                    queue.record_hits(result.all_hit);
                    self.unanswered_build_ids
                        .lock()
                        .await
                        .schedule_retry(result.unanswered, Instant::now());
                    match result.unwritten_builds {
                        Some((builds, error)) => {
                            if let Err(e) = self
                                .on_write_failed(builds, &error, &mut unprobed_after_errors)
                                .await
                            {
                                first_error.get_or_insert(e);
                            }
                        }
                        None => {
                            let mut failed_writes = self.failed_writes.lock().await;
                            chunk.iter().for_each(|build| {
                                failed_writes.remove(build);
                            });
                        }
                    }
                    let mut unprobed = self.unprobed_build_ids.lock().await;
                    for build in &chunk {
                        unprobed.remove(build);
                    }
                }
                Err(e) => {
                    unprobed_after_errors.extend(chunk);
                    first_error.get_or_insert(e);
                }
            }
        }

        unprobed_after_errors.extend(queue.take_unasked_builds());
        *self.unprobed_build_ids.lock().await = unprobed_after_errors.into_iter().collect();
        first_error.map_or(Ok(()), Err)
    }

    async fn probe_chunk(&self, shared_builds: &[DerivationId]) -> Result<ChunkProbeResult> {
        let mut plan = plan_probes(&self.db, shared_builds).await?;
        plan.upstream_cache_queries
            .sort_unstable_by_key(|(a, _)| std::cmp::Reverse(a.id));
        let mut progress = ProbeProgress::new(&plan);
        let mut hits = HashMap::new();
        for (evaluation, targets) in &plan.upstream_cache_queries {
            let outputs_missing_from_upstream_cache: Vec<StorePath> = targets
                .iter()
                .filter(|path| !progress.found_outputs.contains(path.hash()))
                .cloned()
                .collect();
            let asked = outputs_missing_from_upstream_cache.len();
            let answer = match EvaluationUpstreams::load(&self.db, evaluation).await {
                Some(mut upstreams) => {
                    upstreams
                        .probe(
                            &self.db,
                            &self.store_path_mapping,
                            &self.user_supplied_url_http_client,
                            &self.upstream_query,
                            outputs_missing_from_upstream_cache,
                        )
                        .await
                }
                None => ProbeAnswer::unanswered_for(&outputs_missing_from_upstream_cache),
            };
            debug!(
                hits = answer.hits.len(),
                unanswered = answer.unanswered.len(),
                asked,
                "upstream probe chunk"
            );
            progress.record(&answer);
            hits.extend(answer.hits);
        }

        let mut builds_with_hits: Vec<DerivationId> = hits
            .keys()
            .filter_map(|hash| plan.owners.get(hash))
            .flatten()
            .copied()
            .collect();
        builds_with_hits.sort_unstable();
        builds_with_hits.dedup();
        let mut unwritten_builds = None;
        if !hits.is_empty()
            && let Err(e) = self.graph.upstream_hits(hits).await
        {
            unwritten_builds = Some((
                builds_with_hits,
                e.context("apply what the upstream probe found"),
            ));
        }
        let is_written = |build: &DerivationId| {
            unwritten_builds
                .as_ref()
                .is_none_or(|(unwritten, _)| unwritten.binary_search(build).is_err())
        };
        let mut all_hit = progress.builds_with_all_hits();
        all_hit.retain(is_written);
        let mut answered = progress.take_answered_builds();
        answered.retain(is_written);
        if !answered.is_empty() {
            self.graph
                .upstream_probed(answered)
                .await
                .context("record the shared builds the upstream caches answered for")?;
        }

        let mut unanswered = progress.take_unanswered_builds();
        unanswered.retain(|(build, _)| is_written(build));
        Ok(ChunkProbeResult {
            all_hit,
            unanswered,
            unwritten_builds,
        })
    }

    async fn on_write_failed(
        &self,
        builds: Vec<DerivationId>,
        error: &anyhow::Error,
        unprobed_after_errors: &mut Vec<DerivationId>,
    ) -> Result<()> {
        let [build] = builds[..] else {
            warn!(
                builds = builds.len(),
                error = format!("{error:#}"),
                "Failed to save the outputs found in upstream caches. The next attempts save fewer builds at once."
            );
            let mut failed_writes = self.failed_writes.lock().await;
            for build in &builds {
                failed_writes.entry(*build).or_default().max_chunk_builds = builds.len() / 2;
            }
            unprobed_after_errors.extend(builds);
            return Ok(());
        };

        let failures = {
            let mut failed_writes = self.failed_writes.lock().await;
            let failed = failed_writes.entry(build).or_default();
            failed.max_chunk_builds = 1;
            failed.single_build_failed_writes += 1;
            failed.single_build_failed_writes
        };
        if failures < MAX_SINGLE_BUILD_UPSTREAM_HIT_WRITE_FAILURES {
            warn!(
                derivation = %build,
                failures,
                error = format!("{error:#}"),
                "Failed to save the outputs of a build found in an upstream cache."
            );
            self.unanswered_build_ids
                .lock()
                .await
                .schedule_retry(vec![(build, None)], Instant::now());
            return Ok(());
        }

        error!(
            derivation = %build,
            failures,
            error = format!("{error:#}"),
            "Failed to save the outputs of a build found in an upstream cache too many times. A worker builds them instead."
        );
        if let Err(e) = self.graph.upstream_probed(vec![build]).await {
            unprobed_after_errors.push(build);
            return Err(e.context("mark a build as not found in the upstream caches"));
        }
        self.failed_writes.lock().await.remove(&build);
        Ok(())
    }
}

struct ChunkProbeResult {
    all_hit: Vec<DerivationId>,
    unanswered: Vec<(DerivationId, Option<Instant>)>,
    unwritten_builds: Option<(Vec<DerivationId>, anyhow::Error)>,
}

#[derive(Debug, Default)]
struct BuildRetryQueue {
    retries_by_due_time: BTreeMap<Instant, Vec<(DerivationId, u32)>>,
    consecutive_failures: HashMap<DerivationId, u32>,
}

impl BuildRetryQueue {
    fn schedule_retry(&mut self, builds: Vec<(DerivationId, Option<Instant>)>, now: Instant) {
        for (build, cache_reopen_time) in builds {
            let failures = self.consecutive_failures.remove(&build).unwrap_or(0);
            let (due, failures) = match cache_reopen_time {
                Some(reopen) => (reopen, failures),
                None => (now + retry_delay(failures), failures.saturating_add(1)),
            };
            self.retries_by_due_time
                .entry(due)
                .or_default()
                .push((build, failures));
        }
    }

    fn take_retry_ready(&mut self, now: Instant) -> Vec<DerivationId> {
        self.consecutive_failures.clear();
        while let Some(entry) = self.retries_by_due_time.first_entry()
            && *entry.key() <= now
        {
            self.consecutive_failures.extend(entry.remove());
        }
        self.consecutive_failures.keys().copied().collect()
    }
}

fn retry_delay(consecutive_failures: u32) -> Duration {
    PROBE_RETRY_BASE_DELAY
        .checked_mul(2u32.saturating_pow(consecutive_failures))
        .map_or(MAX_RETRY_DELAY, |delay| delay.min(MAX_RETRY_DELAY))
}

#[derive(Debug, Default)]
struct BuildQueue {
    waiting: VecDeque<DerivationId>,
    parents: HashMap<DerivationId, Vec<DerivationId>>,
    seen: HashSet<DerivationId>,
    hits: HashSet<DerivationId>,
    roots: HashSet<DerivationId>,
    failed_writes: HashMap<DerivationId, FailedHitWrite>,
}

impl BuildQueue {
    fn push_roots(&mut self, roots: Vec<DerivationId>) {
        for root in roots {
            self.roots.insert(root);
            if self.seen.insert(root) {
                self.waiting.push_back(root);
            }
        }
    }

    fn push_dependencies(&mut self, pairs: Vec<(DerivationId, DerivationId)>) {
        for (parent, dependency) in pairs {
            self.parents.entry(dependency).or_default().push(parent);
            if self.seen.insert(dependency) {
                self.waiting.push_back(dependency);
            }
        }
    }

    fn next_chunk(&mut self, size: usize) -> Vec<DerivationId> {
        let mut unneeded_by_build = HashMap::new();
        let mut chunk = Vec::new();
        let mut max_builds = size;
        while chunk.len() < max_builds
            && let Some(build) = self.waiting.pop_front()
        {
            if self.all_parents_cached(build, &mut unneeded_by_build) {
                continue;
            }
            if let Some(failed) = self.failed_writes.get(&build) {
                max_builds = max_builds.min(failed.max_chunk_builds.max(1));
                if chunk.len() >= max_builds {
                    self.waiting.push_front(build);
                    break;
                }
            }
            chunk.push(build);
        }

        chunk
    }

    fn record_hits(&mut self, hits: Vec<DerivationId>) {
        self.hits.extend(hits);
    }

    fn take_unasked_builds(self) -> Vec<DerivationId> {
        self.waiting.into()
    }

    // A parent that a lookup queried before that hit can still miss. The dependencies of that
    // parent are also not needed, so the check can trace back to a hit instead of stopping at the
    // direct parent.
    fn all_parents_cached(
        &self,
        build: DerivationId,
        unneeded_by_build: &mut HashMap<DerivationId, bool>,
    ) -> bool {
        let mut stack = vec![build];
        while let Some(&top) = stack.last() {
            if unneeded_by_build.contains_key(&top) {
                stack.pop();
                continue;
            }
            if self.roots.contains(&top) {
                unneeded_by_build.insert(top, false);
                stack.pop();
                continue;
            }
            let parents = self.parents.get(&top).map_or(&[][..], Vec::as_slice);
            let unresolved: Vec<DerivationId> = parents
                .iter()
                .filter(|p| !self.hits.contains(p) && !unneeded_by_build.contains_key(p))
                .copied()
                .collect();
            if unresolved.is_empty() {
                let unneeded = !parents.is_empty()
                    && parents
                        .iter()
                        .all(|p| self.hits.contains(p) || unneeded_by_build[p]);
                unneeded_by_build.insert(top, unneeded);
                stack.pop();
            } else {
                stack.extend(unresolved);
            }
        }

        unneeded_by_build[&build]
    }
}

impl Pass for UpstreamProbe {
    const NAME: &'static str = "upstream-probe";
    const BUDGET: Duration = Duration::from_secs(120);

    fn period(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn wake(&self) -> Option<Arc<Notify>> {
        Some(Arc::clone(&self.wake))
    }

    async fn run(&self) -> Result<(), PassError> {
        self.probe_pass()
            .await
            .map_err(|e| PassError::from(e.to_string()))
    }
}

async fn drain_requests(inbox: &Inbox) -> HashSet<DerivationId> {
    let mut requested: HashSet<DerivationId> = HashSet::new();
    if let Some(rx) = inbox.lock().await.as_mut() {
        while let Ok(batch) = rx.try_recv() {
            requested.extend(batch);
        }
    }

    requested
}

async fn sweep_due(swept: &Mutex<Instant>, interval: Duration) -> bool {
    let mut last = swept.lock().await;
    if last.elapsed() < interval {
        return false;
    }
    *last = Instant::now();

    true
}

/// The request channel is in memory. A process stopping between the commit and the send is leaving
/// shared builds nothing will ever ask about. The need is stopping at an unanswered one, and
/// nothing below it would ever build again.
pub(crate) async fn unanswered_need(
    db: &WorkerDb,
    after: Option<DerivationId>,
) -> Result<Vec<DerivationId>> {
    Ok(unanswered_need_query(after)
        .all(db)
        .await
        .context("find needed builds the upstream probe was never asked about")?
        .into_iter()
        .map(|a| a.derivation)
        .collect())
}

fn unanswered_need_query(after: Option<DerivationId>) -> sea_orm::Select<EDerivationBuild> {
    let named = Query::select()
        .column(CBuildJob::DerivationBuild)
        .from(EBuildJob::default())
        .to_owned();
    EDerivationBuild::find()
        .join(
            JoinType::InnerJoin,
            gradient_entity::derivation_build::Relation::Derivation.def(),
        )
        .filter(
            Condition::any()
                .add(CDerivationBuild::Probed.eq(false))
                .add(CDerivationBuild::ProbedAt.is_null()),
        )
        .filter(CDerivationBuild::Wanted.eq(true))
        .filter(CDerivation::InputsRecorded.eq(true))
        .filter(CDerivationBuild::Id.in_subquery(named))
        .apply_if(after, |query, after| {
            query.filter(CDerivationBuild::Derivation.gt(after))
        })
        .order_by_asc(CDerivationBuild::Derivation)
        .limit(PROBE_BATCH as u64)
}

async fn all_unanswered_need_ids(db: &WorkerDb) -> Result<Vec<DerivationId>> {
    let mut need = Vec::new();
    loop {
        let page = unanswered_need(db, need.last().copied()).await?;
        let last_page = page.len() < PROBE_BATCH;
        need.extend(page);
        if last_page {
            return Ok(need);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct ProbePlan {
    pub upstream_cache_queries: Vec<(MEvaluation, Vec<StorePath>)>,
    pub asked: Vec<DerivationId>,
    pub owners: HashMap<String, Vec<DerivationId>>,
}

struct ProbeProgress {
    unanswered_outputs: HashMap<String, Vec<CacheUpstreamId>>,
    found_outputs: HashSet<String>,
    unmarked_outputs_by_build: HashMap<DerivationId, Vec<String>>,
}

impl ProbeProgress {
    fn new(plan: &ProbePlan) -> Self {
        let mut unmarked_outputs_by_build: HashMap<DerivationId, Vec<String>> =
            plan.asked.iter().map(|d| (*d, Vec::new())).collect();
        for (hash, owners) in &plan.owners {
            for owner in owners {
                if let Some(outputs) = unmarked_outputs_by_build.get_mut(owner) {
                    outputs.push(hash.clone());
                }
            }
        }

        Self {
            unanswered_outputs: HashMap::new(),
            found_outputs: HashSet::new(),
            unmarked_outputs_by_build,
        }
    }

    fn record(&mut self, answer: &ProbeAnswer) {
        self.found_outputs.extend(answer.hits.keys().cloned());
        for (hash, upstreams) in &answer.unanswered {
            self.unanswered_outputs
                .entry(hash.clone())
                .or_default()
                .extend(upstreams);
        }
    }

    fn is_answered(&self, hash: &str) -> bool {
        self.found_outputs.contains(hash) || !self.unanswered_outputs.contains_key(hash)
    }

    fn cache_reopen_time(&self, outputs: &[String]) -> Option<Instant> {
        let breakers = gradient_core::upstream::breakers();
        outputs
            .iter()
            .filter(|hash| !self.is_answered(hash))
            .map(|hash| {
                let upstreams = &self.unanswered_outputs[hash];
                (!upstreams.is_empty()).then_some(upstreams)
            })
            .collect::<Option<Vec<_>>>()?
            .into_iter()
            .flatten()
            .map(|upstream| breakers.cooldown_ends_at(*upstream))
            .collect::<Option<Vec<_>>>()?
            .into_iter()
            .min()
    }

    fn builds_with_all_hits(&self) -> Vec<DerivationId> {
        self.unmarked_outputs_by_build
            .iter()
            .filter(|(_, outputs)| outputs.iter().all(|hash| self.found_outputs.contains(hash)))
            .map(|(build, _)| *build)
            .collect()
    }

    fn take_answered_builds(&mut self) -> Vec<DerivationId> {
        let mut answered: Vec<DerivationId> = self
            .unmarked_outputs_by_build
            .iter()
            .filter(|(_, outputs)| outputs.iter().all(|hash| self.is_answered(hash)))
            .map(|(build, _)| *build)
            .collect();
        answered.sort_unstable();
        for build in &answered {
            self.unmarked_outputs_by_build.remove(build);
        }

        answered
    }

    fn take_unanswered_builds(self) -> Vec<(DerivationId, Option<Instant>)> {
        self.unmarked_outputs_by_build
            .iter()
            .map(|(build, outputs)| (*build, self.cache_reopen_time(outputs)))
            .collect()
    }
}

/// A probed miss with a new need can enter the queue without a second lookup. A requeue can clear
/// a probed miss older than one hour and a later evaluation can clear a probed miss older than
/// itself, so the probe can run another lookup at that point.
async fn wanted_uncached(
    db: &WorkerDb,
    shared_builds: &[DerivationId],
) -> Result<Vec<DerivationId>> {
    Ok(
        gradient_db::fetch_in_chunks(shared_builds, |chunk| async move {
            EDerivationBuild::find()
                .filter(CDerivationBuild::Derivation.is_in(chunk))
                .filter(CDerivationBuild::Wanted.eq(true))
                .filter(CDerivationBuild::CacheAvailable.eq(false))
                .filter(
                    Condition::any()
                        .add(CDerivationBuild::Probed.eq(false))
                        .add(CDerivationBuild::ProbedAt.is_null()),
                )
                .all(db)
                .await
        })
        .await
        .context("load which requested shared builds are wanted")?
        .into_iter()
        .map(|a| a.derivation)
        .collect(),
    )
}

gradient_db::sql! {
    UNPROBED_UNCACHED_DEPENDENCY_EDGES_QUERY = r#"
SELECT e.derivation AS parent, e.dependency
FROM derivation_dependency e
JOIN derivation_build dep ON dep.derivation = e.dependency
WHERE e.derivation = ANY($1::uuid[])
  AND NOT dep.probed AND NOT dep.cache_available
"#,
        params = [DerivationIds(64)];
}

#[derive(FromQueryResult)]
struct DependencyEdgeRow {
    parent: DerivationId,
    dependency: DerivationId,
}

async fn load_unprobed_dependency_pairs(
    db: &WorkerDb,
    parents: &[DerivationId],
) -> Result<Vec<(DerivationId, DerivationId)>> {
    Ok(gradient_db::fetch_in_chunks(parents, |chunk| async move {
        let ids: Vec<uuid::Uuid> = chunk.iter().map(|d| d.into_inner()).collect();
        DependencyEdgeRow::find_by_statement(
            UNPROBED_UNCACHED_DEPENDENCY_EDGES_QUERY.bind([ids.into()]),
        )
        .all(db)
        .await
    })
    .await
    .context("load the dependencies of the probed shared builds")?
    .into_iter()
    .map(|edge| (edge.parent, edge.dependency))
    .collect())
}

pub(crate) async fn plan_probes(
    db: &WorkerDb,
    shared_builds: &[DerivationId],
) -> Result<ProbePlan> {
    if shared_builds.is_empty() {
        return Ok(ProbePlan::default());
    }

    let outputs = gradient_db::fetch_in_chunks(shared_builds, |chunk| async move {
        EDerivationOutput::find()
            .filter(CDerivationOutput::Derivation.is_in(chunk))
            .all(db)
            .await
    })
    .await
    .context("load the outputs of the shared builds that became wanted")?;
    let cached = gradient_db::derivation_outputs::output_ids_skipping_build_or_probe_for_external_url_or_cached_variant_trusted_by_shared_build(db, &outputs)
        .await
        .context("find the outputs some cache already holds")?;
    let to_ask: Vec<&MDerivationOutput> =
        outputs.iter().filter(|o| !cached.contains(&o.id)).collect();
    let newest_evaluations_by_derivation_id =
        newest_evaluation_per_naming_project(db, &to_ask).await?;

    let mut plan = ProbePlan::default();
    let mut by_evaluation: HashMap<EvaluationId, (MEvaluation, HashMap<String, StorePath>)> =
        HashMap::new();
    let mut unaskable: HashSet<DerivationId> = HashSet::new();
    for o in to_ask {
        let Some(evaluations) = newest_evaluations_by_derivation_id.get(&o.derivation) else {
            unaskable.insert(o.derivation);
            continue;
        };
        let Some(path) = o.store_path() else {
            continue;
        };
        let hash = path.hash().to_owned();
        for evaluation in evaluations {
            by_evaluation
                .entry(evaluation.id)
                .or_insert_with(|| (evaluation.clone(), HashMap::new()))
                .1
                .insert(hash.clone(), path.clone());
        }
        plan.owners.entry(hash).or_default().push(o.derivation);
    }

    let recorded: HashSet<DerivationId> = outputs.iter().map(|o| o.derivation).collect();
    plan.asked = shared_builds
        .iter()
        .copied()
        .filter(|d| recorded.contains(d) && !unaskable.contains(d))
        .collect();
    plan.upstream_cache_queries = by_evaluation
        .into_values()
        .map(|(evaluation, targets)| (evaluation, targets.into_values().collect()))
        .collect();

    Ok(plan)
}

/// Misses in the upstream caches of one project say nothing about the upstream caches of another
/// project. The probe can query every project that names the shared build, through the newest
/// evaluation of each project.
async fn newest_evaluation_per_naming_project(
    db: &WorkerDb,
    outputs: &[&MDerivationOutput],
) -> Result<HashMap<DerivationId, Vec<MEvaluation>>> {
    let mut derivations: Vec<DerivationId> = outputs.iter().map(|o| o.derivation).collect();
    derivations.sort_unstable();
    derivations.dedup();
    let jobs = gradient_db::fetch_in_chunks(&derivations, |chunk| async move {
        EBuildJob::find()
            .filter(CBuildJob::Derivation.is_in(chunk))
            .all(db)
            .await
    })
    .await
    .context("find the evaluations that name each shared build that became wanted")?;

    let mut ids: Vec<EvaluationId> = jobs.iter().map(|j| j.evaluation).collect();
    ids.sort_unstable();
    ids.dedup();
    let evaluations = gradient_db::fetch_in_chunks(&ids, |chunk| async move {
        EEvaluation::find()
            .filter(CEvaluation::Id.is_in(chunk))
            .all(db)
            .await
    })
    .await
    .context("load the evaluations the probe reads its upstream caches through")?;
    let project_id_by_evaluation_id = load_project_ids_for_evaluations(db, &evaluations).await?;

    let mut newest_evaluation_per_project: HashMap<ProjectId, MEvaluation> = HashMap::new();
    for evaluation in evaluations {
        if let Some(&project) = project_id_by_evaluation_id.get(&evaluation.id)
            && newest_evaluation_per_project
                .get(&project)
                .is_none_or(|kept| kept.id < evaluation.id)
        {
            newest_evaluation_per_project.insert(project, evaluation);
        }
    }

    let mut newest_evaluations_by_derivation: HashMap<DerivationId, Vec<MEvaluation>> =
        HashMap::new();
    let mut already_added_derivation_project_pairs: HashSet<(DerivationId, ProjectId)> =
        HashSet::new();
    for job in jobs {
        if let Some(&project) = project_id_by_evaluation_id.get(&job.evaluation)
            && already_added_derivation_project_pairs.insert((job.derivation, project))
            && let Some(evaluation) = newest_evaluation_per_project.get(&project)
        {
            newest_evaluations_by_derivation
                .entry(job.derivation)
                .or_default()
                .push(evaluation.clone());
        }
    }

    Ok(newest_evaluations_by_derivation)
}

async fn load_project_ids_for_evaluations(
    db: &WorkerDb,
    evaluations: &[MEvaluation],
) -> Result<HashMap<EvaluationId, ProjectId>> {
    let mut task_ids: Vec<TaskId> = evaluations.iter().filter_map(|e| e.task).collect();
    task_ids.sort_unstable();
    task_ids.dedup();
    let project_id_by_task_id: HashMap<TaskId, ProjectId> =
        gradient_db::fetch_in_chunks(&task_ids, |chunk| async move {
            ETask::find().filter(CTask::Id.is_in(chunk)).all(db).await
        })
        .await
        .context("Load the projects of evaluations that name a shared build")?
        .into_iter()
        .map(|t| (t.id, t.project))
        .collect();

    Ok(evaluations
        .iter()
        .filter_map(|e| Some((e.id, *project_id_by_task_id.get(&e.task?)?)))
        .collect())
}

#[cfg(test)]
impl UpstreamProbe {
    pub(crate) fn set_query_limits(&mut self, limits: UpstreamQueryLimits) {
        self.upstream_query = Arc::new(limits);
    }

    pub(crate) async fn is_unprobed(&self, build: DerivationId) -> bool {
        self.unprobed_build_ids.lock().await.contains(&build)
    }

    pub(crate) async fn round(&self, shared_builds: Vec<DerivationId>) -> Result<()> {
        let roots = wanted_uncached(&self.db, &shared_builds).await?;
        self.probe_chunk(&roots).await.map(|_| ())
    }

    pub(crate) async fn sweep(&self) -> Result<()> {
        let need = unanswered_need(&self.db, None).await?;
        self.probe_chunk(&need).await.map(|_| ())
    }
}

#[cfg(test)]
pub(crate) async fn planned_round(
    db: &WorkerDb,
    shared_builds: &[DerivationId],
) -> Result<ProbePlan> {
    let mut targets = wanted_uncached(db, shared_builds).await?;
    let pairs = load_unprobed_dependency_pairs(db, &targets).await?;
    targets.extend(pairs.into_iter().map(|(_, dependency)| dependency));
    targets.sort_unstable();
    targets.dedup();
    plan_probes(db, &targets).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_build_with_an_unanswered_output_is_asked_again() {
        let (silent, missed) = (DerivationId::now_v7(), DerivationId::now_v7());
        let plan = ProbePlan {
            upstream_cache_queries: Vec::new(),
            asked: vec![silent, missed],
            owners: HashMap::from([
                ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(), vec![silent]),
                ("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(), vec![missed]),
            ]),
        };

        let mut progress = ProbeProgress::new(&plan);
        progress.record(&ProbeAnswer {
            hits: HashMap::new(),
            unanswered: HashMap::from([(
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                Vec::new(),
            )]),
        });

        assert_eq!(
            progress.take_answered_builds(),
            vec![missed],
            "only a miss every upstream answered is a reason to build"
        );
    }

    #[test]
    fn unanswered_build_waits_for_upstream_cache_cooldown() {
        use gradient_core::upstream::{SampleKind, breakers};

        let upstream = CacheUpstreamId::now_v7();
        while breakers().allows(upstream) {
            breakers().record(upstream, SampleKind::Error, Instant::now());
        }
        let cooldown_end = breakers()
            .cooldown_ends_at(upstream)
            .expect("the upstream is tripped");
        let build = DerivationId::now_v7();
        let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned();
        let mut progress = ProbeProgress::new(&ProbePlan {
            upstream_cache_queries: Vec::new(),
            asked: vec![build],
            owners: HashMap::from([(hash.clone(), vec![build])]),
        });
        progress.record(&ProbeAnswer {
            hits: HashMap::new(),
            unanswered: HashMap::from([(hash, vec![upstream])]),
        });
        assert!(progress.take_answered_builds().is_empty());

        let now = Instant::now();
        let mut queue = BuildRetryQueue::default();
        queue.schedule_retry(progress.take_unanswered_builds(), now);
        assert!(
            queue
                .take_retry_ready(now + PROBE_RETRY_BASE_DELAY)
                .is_empty(),
            "not asked again while the upstream cache is tripped"
        );
        assert_eq!(queue.take_retry_ready(cooldown_end), vec![build]);
    }

    #[test]
    fn probe_failure_delay_grows_to_limit() {
        let build = DerivationId::now_v7();
        let mut queue = BuildRetryQueue::default();
        let mut now = Instant::now();
        for delay in [5, 10, 20, 40, 60, 60].map(Duration::from_secs) {
            queue.schedule_retry(vec![(build, None)], now);
            assert!(
                queue
                    .take_retry_ready(now + delay - Duration::from_millis(1))
                    .is_empty(),
                "asked again before {delay:?}"
            );
            now += delay;
            assert_eq!(queue.take_retry_ready(now), vec![build]);
        }
    }

    #[test]
    fn a_build_whose_every_parent_hit_is_dropped_and_a_root_never() {
        let [a, b, c, x] = [(); 4].map(|_| DerivationId::now_v7());
        let mut queue = BuildQueue::default();
        queue.push_roots(vec![a]);
        queue.push_dependencies(vec![(a, b), (a, c), (x, c)]);
        queue.record_hits(vec![a]);
        assert_eq!(queue.next_chunk(256), vec![a, c]);
    }

    #[test]
    fn a_build_below_a_miss_that_a_hit_made_unneeded_is_dropped() {
        let [a, b, c, d] = [(); 4].map(|_| DerivationId::now_v7());
        let mut queue = BuildQueue::default();
        queue.push_roots(vec![a]);
        assert_eq!(queue.next_chunk(256), vec![a]);
        queue.push_dependencies(vec![(a, b)]);
        assert_eq!(queue.next_chunk(256), vec![b]);
        queue.push_dependencies(vec![(b, c), (c, d)]);
        queue.record_hits(vec![a]);
        assert_eq!(queue.next_chunk(256), Vec::<DerivationId>::new());
    }

    #[test]
    fn a_root_another_root_depends_on_is_kept_after_that_root_hit() {
        let [p, d] = [(); 2].map(|_| DerivationId::now_v7());
        let mut queue = BuildQueue::default();
        queue.push_roots(vec![p, d]);
        assert_eq!(queue.next_chunk(1), vec![p]);
        queue.push_dependencies(vec![(p, d)]);
        queue.record_hits(vec![p]);
        assert_eq!(queue.next_chunk(1), vec![d]);
    }

    #[test]
    fn a_dependency_named_twice_is_queued_once_and_chunks_keep_their_size() {
        let [a, b, c] = [(); 3].map(|_| DerivationId::now_v7());
        let mut queue = BuildQueue::default();
        queue.push_roots(vec![a, b]);
        queue.push_dependencies(vec![(a, c), (b, c)]);
        assert_eq!(queue.next_chunk(2), vec![a, b]);
        assert_eq!(queue.next_chunk(2), vec![c]);
        assert_eq!(queue.next_chunk(2), Vec::<DerivationId>::new());
    }

    #[tokio::test]
    async fn the_sweep_runs_at_most_once_an_interval() {
        let swept = Mutex::new(Instant::now());
        assert!(
            !sweep_due(&swept, PROBE_SWEEP).await,
            "a fresh mark is not due"
        );
    }
}
