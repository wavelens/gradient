/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use gradient_db::scheduling::dependency_graph::DependencyGraph;
use gradient_pool::estimate::estimated_build_seconds;
use gradient_pool::score::ChainRank;
use gradient_types::ids::{DerivationId, EvaluationId, ProjectId};
use sea_orm::{ConnectionTrait, DbErr, Value};
use tracing::warn;

use crate::jobs::PendingComputeJob;

pub fn critical_path_seconds(
    own_secs: &HashMap<DerivationId, f64>,
    edges: &[(DerivationId, DerivationId)],
) -> HashMap<DerivationId, f64> {
    let (derivations, own): (Vec<DerivationId>, Vec<f64>) = own_secs
        .iter()
        .map(|(derivation, seconds)| (*derivation, *seconds))
        .unzip();
    let derivation_positions: HashMap<DerivationId, usize> = derivations
        .iter()
        .enumerate()
        .map(|(position, derivation)| (*derivation, position))
        .collect();
    let dependencies_by_dependent = dependencies_by_dependent(&derivation_positions, edges);
    let mut unvisited_dependents = dependent_counts(&dependencies_by_dependent);
    let mut longest_downstream = vec![0.0_f64; derivations.len()];
    let mut secs: Vec<Option<f64>> = vec![None; derivations.len()];

    let mut ready: Vec<usize> = (0..derivations.len())
        .filter(|position| unvisited_dependents[*position] == 0)
        .collect();
    while let Some(derivation) = ready.pop() {
        let total = own[derivation] + longest_downstream[derivation];
        secs[derivation] = Some(total);
        for &dependency in &dependencies_by_dependent[derivation] {
            longest_downstream[dependency] = longest_downstream[dependency].max(total);
            let count = &mut unvisited_dependents[dependency];
            *count = count.saturating_sub(1);
            if *count == 0 {
                ready.push(dependency);
            }
        }
    }

    derivations
        .into_iter()
        .enumerate()
        .map(|(position, derivation)| {
            let seconds = secs[position].unwrap_or(own[position] + longest_downstream[position]);
            (derivation, seconds)
        })
        .collect()
}

fn dependencies_by_dependent(
    derivation_positions: &HashMap<DerivationId, usize>,
    edges: &[(DerivationId, DerivationId)],
) -> Vec<Vec<usize>> {
    let mut dependencies = vec![Vec::new(); derivation_positions.len()];
    for (dependent, dependency) in edges {
        if let (Some(&dependent), Some(&dependency)) = (
            derivation_positions.get(dependent),
            derivation_positions.get(dependency),
        ) {
            dependencies[dependent].push(dependency);
        }
    }
    dependencies
}

fn dependent_counts(dependencies_by_dependent: &[Vec<usize>]) -> Vec<usize> {
    let mut counts = vec![0; dependencies_by_dependent.len()];
    for &dependency in dependencies_by_dependent.iter().flatten() {
        counts[dependency] += 1;
    }
    counts
}

async fn get_dependency_edges(
    graph: &DependencyGraph,
    nodes: HashSet<DerivationId>,
) -> Result<
    (
        HashSet<DerivationId>,
        Option<Vec<(DerivationId, DerivationId)>>,
    ),
    tokio::task::JoinError,
> {
    let graph = graph.clone();
    tokio::task::spawn_blocking(move || {
        let edges = graph.dependencies_within(&nodes);
        (nodes, edges)
    })
    .await
}

gradient_db::sql_fn! {
    UNFINISHED_BUILD_DERIVATIONS_OF_EVALUATION = unfinished_build_derivations_of_evaluation_sql,
        params = [EvaluationId],
        tier = Bulk;
}

fn unfinished_build_derivations_of_evaluation_sql() -> String {
    format!(
        "SELECT DISTINCT bj.derivation FROM build_job bj \
         JOIN derivation_build db ON db.id = bj.derivation_build \
         WHERE bj.evaluation = $1 AND NOT bj.aborted AND db.status IN ({unfinished})",
        unfinished =
            gradient_db::sql::status::build_in(&gradient_db::graph::predicates::BUILDER_STATUSES),
    )
}

async fn unfinished_build_derivations_of_evaluation(
    db: &impl ConnectionTrait,
    evaluation: EvaluationId,
) -> Result<HashSet<DerivationId>, DbErr> {
    let rows = db
        .query_all_raw(
            UNFINISHED_BUILD_DERIVATIONS_OF_EVALUATION
                .bind([Value::Uuid(Some(evaluation.into_inner()))]),
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(DerivationId::new(
                row.try_get::<uuid::Uuid>("", "derivation")?,
            ))
        })
        .collect()
}

const BUILD_GROWTH_RECOMPUTE_FRACTION: f64 = 0.05;

struct OrderedSeconds(f64);

impl PartialEq for OrderedSeconds {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for OrderedSeconds {}

impl PartialOrd for OrderedSeconds {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedSeconds {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

#[derive(Default)]
struct SecondsMultiset(BTreeMap<OrderedSeconds, usize>);

impl SecondsMultiset {
    fn insert(&mut self, seconds: f64) {
        *self.0.entry(OrderedSeconds(seconds)).or_insert(0) += 1;
    }

    fn remove(&mut self, seconds: f64) {
        let key = OrderedSeconds(seconds);
        if let Some(count) = self.0.get_mut(&key) {
            *count -= 1;
            if *count == 0 {
                self.0.remove(&key);
            }
        }
    }

    fn max(&self) -> f64 {
        self.0
            .last_key_value()
            .map_or(0.0, |(seconds, _)| seconds.0.max(0.0))
    }
}

pub(crate) struct EvaluationCriticalPath {
    project_id: ProjectId,
    build_count: usize,
    estimated_build_seconds: HashMap<DerivationId, f64>,
    critical_path_seconds: HashMap<DerivationId, f64>,
    unfinished_build_chain_seconds: SecondsMultiset,
    longest_chain_seen: f64,
    ranks_stale: bool,
}

impl EvaluationCriticalPath {
    pub(crate) fn new(
        previous: Option<&EvaluationCriticalPath>,
        project_id: ProjectId,
        build_count: usize,
        estimated_build_seconds: HashMap<DerivationId, f64>,
        critical_path_seconds: HashMap<DerivationId, f64>,
    ) -> Self {
        let mut unfinished_build_chain_seconds = SecondsMultiset::default();
        critical_path_seconds
            .values()
            .for_each(|seconds| unfinished_build_chain_seconds.insert(*seconds));
        let longest_chain_seen = previous
            .map_or(0.0, |previous| previous.longest_chain_seen)
            .max(unfinished_build_chain_seconds.max());
        Self {
            project_id,
            build_count,
            estimated_build_seconds,
            critical_path_seconds,
            unfinished_build_chain_seconds,
            longest_chain_seen,
            ranks_stale: false,
        }
    }

    fn longest_remaining_chain(&self) -> f64 {
        self.unfinished_build_chain_seconds.max()
    }

    fn remove_derivation_recompute_chain(&mut self, derivation: DerivationId) {
        self.estimated_build_seconds.remove(&derivation);
        let Some(seconds) = self.critical_path_seconds.remove(&derivation) else {
            return;
        };
        let longest_chain_seconds = self.longest_remaining_chain();
        self.unfinished_build_chain_seconds.remove(seconds);
        self.ranks_stale |= self.longest_remaining_chain() != longest_chain_seconds;
    }
}

pub(crate) type EvaluationCriticalPathCache =
    gradient_util::sync::Mutex<HashMap<EvaluationId, EvaluationCriticalPath>>;

pub(crate) fn remove_finished_derivation_from_cache(
    cache: &EvaluationCriticalPathCache,
    derivation: DerivationId,
) {
    for entry in cache.lock().values_mut() {
        entry.remove_derivation_recompute_chain(derivation);
    }
}

pub(crate) fn remove_evaluation_and_return_sharing_evaluations(
    cache: &EvaluationCriticalPathCache,
    evaluation: EvaluationId,
) -> HashSet<EvaluationId> {
    let mut cache = cache.lock();
    let Some(removed) = cache.remove(&evaluation) else {
        return HashSet::new();
    };
    cache
        .iter()
        .filter(|(_, entry)| {
            removed
                .critical_path_seconds
                .keys()
                .any(|derivation| entry.critical_path_seconds.contains_key(derivation))
        })
        .map(|(sharing, _)| *sharing)
        .collect()
}

pub(crate) fn take_changed_evaluations(
    cache: &EvaluationCriticalPathCache,
) -> HashSet<EvaluationId> {
    cache
        .lock()
        .iter_mut()
        .filter_map(|(evaluation, entry)| {
            std::mem::take(&mut entry.ranks_stale).then_some(*evaluation)
        })
        .collect()
}

#[derive(Clone, Copy)]
pub(crate) enum CriticalPathRecomputeRule {
    NewOrIncreasedBuildCount,
    RecomputeAll,
}

fn critical_path_needs_recompute(
    entry: Option<&EvaluationCriticalPath>,
    named: usize,
    rule: CriticalPathRecomputeRule,
) -> bool {
    let (Some(entry), CriticalPathRecomputeRule::NewOrIncreasedBuildCount) = (entry, rule) else {
        return true;
    };
    let grown_fraction =
        named.saturating_sub(entry.build_count) as f64 / entry.build_count.max(1) as f64;
    grown_fraction > BUILD_GROWTH_RECOMPUTE_FRACTION
}

pub(crate) async fn refresh_critical_paths<OwnSeconds>(
    db: &impl ConnectionTrait,
    graph: &DependencyGraph,
    cache: &EvaluationCriticalPathCache,
    evaluations: &HashMap<EvaluationId, ProjectId>,
    rule: CriticalPathRecomputeRule,
    own_build_seconds: impl Fn(Vec<DerivationId>, ProjectId) -> OwnSeconds,
) -> anyhow::Result<HashMap<EvaluationId, ProjectId>>
where
    OwnSeconds: Future<Output = anyhow::Result<HashMap<DerivationId, f64>>>,
{
    let mut evaluations_to_retry = HashMap::new();
    if evaluations.is_empty() {
        return Ok(evaluations_to_retry);
    }
    let named_builds = named_builds_of_evaluations_with_unfinished_builds(db, evaluations).await?;
    cache.lock().retain(|evaluation, _| {
        !evaluations.contains_key(evaluation) || named_builds.contains_key(evaluation)
    });

    for (evaluation, project) in evaluations {
        let Some(named) = named_builds.get(evaluation).copied() else {
            continue;
        };
        if !critical_path_needs_recompute(cache.lock().get(evaluation), named, rule) {
            continue;
        }
        match refresh_critical_path(
            db,
            graph,
            cache,
            *evaluation,
            *project,
            named,
            &own_build_seconds,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => {
                evaluations_to_retry.insert(*evaluation, *project);
            }
            Err(e) => {
                warn!(%evaluation, error = %e, "failed to compute critical path seconds for the evaluation. Ready builds of that evaluation keep the critical path seconds from the last successful refresh.");
            }
        }
    }
    Ok(evaluations_to_retry)
}

async fn refresh_critical_path<OwnSeconds>(
    db: &impl ConnectionTrait,
    graph: &DependencyGraph,
    cache: &EvaluationCriticalPathCache,
    evaluation: EvaluationId,
    project: ProjectId,
    named: usize,
    own_build_seconds: &impl Fn(Vec<DerivationId>, ProjectId) -> OwnSeconds,
) -> anyhow::Result<bool>
where
    OwnSeconds: Future<Output = anyhow::Result<HashMap<DerivationId, f64>>>,
{
    let mut known_secs = cache
        .lock()
        .get(&evaluation)
        .map(|entry| entry.estimated_build_seconds.clone())
        .unwrap_or_default();
    let nodes = unfinished_build_derivations_of_evaluation(db, evaluation).await?;
    let (nodes, edges) = get_dependency_edges(graph, nodes).await?;
    let Some(edges) = edges else {
        return Ok(false);
    };
    let unseen: Vec<DerivationId> = nodes
        .iter()
        .filter(|derivation| !known_secs.contains_key(derivation))
        .copied()
        .collect();
    if !unseen.is_empty() {
        known_secs.extend(own_build_seconds(unseen, project).await?);
    }
    known_secs.retain(|derivation, _| nodes.contains(derivation));
    let (known_secs, critical_path_seconds) = tokio::task::spawn_blocking(move || {
        let seconds = critical_path_seconds(&known_secs, &edges);
        (known_secs, seconds)
    })
    .await?;
    let mut cache = cache.lock();
    let mut refreshed = EvaluationCriticalPath::new(
        cache.get(&evaluation),
        project,
        named,
        known_secs,
        critical_path_seconds,
    );
    refreshed.ranks_stale = true;
    cache.insert(evaluation, refreshed);
    Ok(true)
}

async fn named_builds_of_evaluations_with_unfinished_builds(
    db: &impl ConnectionTrait,
    evaluations: &HashMap<EvaluationId, ProjectId>,
) -> Result<HashMap<EvaluationId, usize>, DbErr> {
    let tracked: Vec<EvaluationId> = evaluations.keys().copied().collect();
    let counters = gradient_db::evaluations::counters::in_flight_counters(db, &tracked).await?;
    Ok(counters
        .into_iter()
        .filter(|(_, counter)| counter.active > 0)
        .map(|(evaluation, counter)| (evaluation, usize::try_from(counter.named).unwrap_or(0)))
        .collect())
}

pub(crate) type DerivationChainRanks = HashMap<DerivationId, (f64, ChainRank)>;

pub(crate) fn all_cached_evaluations(
    cache: &EvaluationCriticalPathCache,
) -> HashMap<EvaluationId, ProjectId> {
    cache
        .lock()
        .iter()
        .map(|(evaluation, entry)| (*evaluation, entry.project_id))
        .collect()
}

fn derivation_seconds_and_chain_rank(
    entry: &EvaluationCriticalPath,
    seconds: f64,
) -> (f64, ChainRank) {
    let rank = ChainRank::of(
        seconds,
        entry.longest_remaining_chain(),
        entry.longest_chain_seen,
    );
    (seconds, rank)
}

fn merge_ranks(
    (seconds, rank): (f64, ChainRank),
    (other_seconds, other_rank): (f64, ChainRank),
) -> (f64, ChainRank) {
    (
        seconds.max(other_seconds),
        ChainRank {
            priority: rank.priority.max(other_rank.priority),
            is_chain_step: rank.is_chain_step || other_rank.is_chain_step,
        },
    )
}

fn final_build_rank(cached: Option<(f64, ChainRank)>, own_seconds: f64) -> (f64, ChainRank) {
    cached.map_or((own_seconds, ChainRank::default()), |(seconds, rank)| {
        (seconds.max(own_seconds), rank)
    })
}

pub(crate) fn critical_path_and_rank(
    cache: &EvaluationCriticalPathCache,
    derivation: DerivationId,
    own_seconds: f64,
) -> (f64, ChainRank) {
    let cached = cache
        .lock()
        .values()
        .filter_map(|entry| {
            let seconds = *entry.critical_path_seconds.get(&derivation)?;
            Some(derivation_seconds_and_chain_rank(entry, seconds))
        })
        .reduce(merge_ranks);
    final_build_rank(cached, own_seconds)
}

pub(crate) fn derivation_rank_map(
    cache: &EvaluationCriticalPathCache,
    evaluations: &HashSet<EvaluationId>,
) -> DerivationChainRanks {
    let cache = cache.lock();
    let derivations: HashSet<DerivationId> = evaluations
        .iter()
        .filter_map(|evaluation| cache.get(evaluation))
        .flat_map(|entry| entry.critical_path_seconds.keys().copied())
        .collect();
    let mut ranks = DerivationChainRanks::new();
    for entry in cache.values() {
        for (derivation, seconds) in &entry.critical_path_seconds {
            if !derivations.contains(derivation) {
                continue;
            }
            let rank = derivation_seconds_and_chain_rank(entry, *seconds);
            ranks
                .entry(*derivation)
                .and_modify(|best| *best = merge_ranks(*best, rank))
                .or_insert(rank);
        }
    }
    ranks
}

pub(crate) fn update_pending_build_rank(
    build: &mut PendingComputeJob,
    ranks: &DerivationChainRanks,
) {
    if let Some(cached) = ranks.get(&build.derivation) {
        let own_seconds = estimated_build_seconds(&build.estimate);
        (build.critical_path_seconds, build.chain) = final_build_rank(Some(*cached), own_seconds);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_db::scheduling::dependency_graph::EvaluationDerivation;

    fn ids<const N: usize>() -> [DerivationId; N] {
        std::array::from_fn(|_| DerivationId::now_v7())
    }

    fn own(pairs: &[(DerivationId, f64)]) -> HashMap<DerivationId, f64> {
        pairs.iter().copied().collect()
    }

    fn cache_of(
        entries: impl IntoIterator<Item = (EvaluationId, EvaluationCriticalPath)>,
    ) -> EvaluationCriticalPathCache {
        gradient_util::sync::Mutex::new(entries.into_iter().collect())
    }

    #[test]
    fn cache_recomputes_on_new_growth_or_always() {
        use CriticalPathRecomputeRule::{NewOrIncreasedBuildCount, RecomputeAll};
        let entry = EvaluationCriticalPath::new(
            None,
            ProjectId::now_v7(),
            1000,
            HashMap::new(),
            HashMap::new(),
        );

        assert!(critical_path_needs_recompute(
            None,
            1,
            NewOrIncreasedBuildCount
        ));
        assert!(!critical_path_needs_recompute(
            Some(&entry),
            1000,
            NewOrIncreasedBuildCount
        ));
        assert!(!critical_path_needs_recompute(
            Some(&entry),
            1050,
            NewOrIncreasedBuildCount
        ));
        assert!(critical_path_needs_recompute(
            Some(&entry),
            1051,
            NewOrIncreasedBuildCount
        ));
        assert!(critical_path_needs_recompute(
            Some(&entry),
            1000,
            RecomputeAll
        ));
    }

    #[test]
    fn finish_head_lowers_longest_chain_without_query() {
        let evaluation = EvaluationId::now_v7();
        let build = crate::test_jobs::build_job(
            evaluation,
            ProjectId::now_v7(),
            gradient_types::ids::DerivationBuildId::now_v7(),
        );
        let step = build.derivation;
        let head = DerivationId::now_v7();
        let mut tracker = crate::jobs::JobTracker::new();
        tracker.add_pending("build:step".into(), crate::jobs::PendingJob::Compute(build));
        let cache = cache_of([(
            evaluation,
            critical_path_entry(None, own(&[(head, 200.0), (step, 20.0)])),
        )]);
        let is_chain_step =
            |tracker: &crate::jobs::JobTracker| match tracker.pending_job("build:step") {
                Some(crate::jobs::PendingJob::Compute(build)) => build.chain.is_chain_step,
                _ => panic!("the step stays queued"),
            };
        let rerank = |tracker: &mut crate::jobs::JobTracker| {
            let ranks = derivation_rank_map(&cache, &take_changed_evaluations(&cache));
            tracker.rerank_pending_builds(|build| update_pending_build_rank(build, &ranks));
        };
        let all = HashSet::from([evaluation]);
        let ranks = derivation_rank_map(&cache, &all);
        tracker.rerank_pending_builds(|build| update_pending_build_rank(build, &ranks));
        assert!(!is_chain_step(&tracker));

        remove_finished_derivation_from_cache(&cache, head);

        assert_eq!(cache.lock()[&evaluation].longest_remaining_chain(), 20.0);
        assert_eq!(cache.lock()[&evaluation].longest_chain_seen, 200.0);
        rerank(&mut tracker);
        assert!(is_chain_step(&tracker));
        assert!(take_changed_evaluations(&cache).is_empty());
    }

    #[test]
    fn shared_derivation_removal_reports_changed_chains() {
        let [shared, rest, longer] = ids();
        let [a, b] = std::array::from_fn(|_| EvaluationId::now_v7());
        let cache = cache_of([
            (
                a,
                critical_path_entry(None, own(&[(shared, 300.0), (rest, 30.0)])),
            ),
            (
                b,
                critical_path_entry(None, own(&[(shared, 50.0), (longer, 500.0)])),
            ),
        ]);

        remove_finished_derivation_from_cache(&cache, shared);

        let cache_entries = cache.lock();
        assert!(
            cache_entries
                .values()
                .all(|entry| !entry.critical_path_seconds.contains_key(&shared))
        );
        assert_eq!(cache_entries[&a].longest_remaining_chain(), 30.0);
        assert_eq!(cache_entries[&b].longest_remaining_chain(), 500.0);
        drop(cache_entries);
        assert_eq!(take_changed_evaluations(&cache), HashSet::from([a]));
    }

    #[test]
    fn the_longest_chain_seen_keeps_the_maximum_over_refreshes() {
        let [a, b, c] = ids();
        let first = EvaluationCriticalPath::new(
            None,
            ProjectId::now_v7(),
            2,
            HashMap::new(),
            own(&[(a, 645.0), (b, 642.0)]),
        );
        assert_eq!(first.longest_remaining_chain(), 645.0);
        assert_eq!(first.longest_chain_seen, 645.0);

        let second = EvaluationCriticalPath::new(
            Some(&first),
            ProjectId::now_v7(),
            2,
            HashMap::new(),
            own(&[(c, 30.0)]),
        );
        assert_eq!(second.longest_remaining_chain(), 30.0);
        assert_eq!(second.longest_chain_seen, 645.0);

        let third = EvaluationCriticalPath::new(
            Some(&second),
            ProjectId::now_v7(),
            2,
            HashMap::new(),
            HashMap::new(),
        );
        assert_eq!(third.longest_remaining_chain(), 0.0);
        assert_eq!(third.longest_chain_seen, 645.0);
    }

    fn critical_path_entry(
        previous: Option<&EvaluationCriticalPath>,
        critical_path_seconds: HashMap<DerivationId, f64>,
    ) -> EvaluationCriticalPath {
        EvaluationCriticalPath::new(
            previous,
            ProjectId::now_v7(),
            critical_path_seconds.len(),
            HashMap::new(),
            critical_path_seconds,
        )
    }

    #[test]
    fn shared_derivation_uses_highest_chain_rank() {
        let [d, other, elsewhere] = ids();
        let [a, b] = std::array::from_fn(|_| EvaluationId::now_v7());
        let cache = cache_of([
            (a, critical_path_entry(None, own(&[(d, 600.0)]))),
            (
                b,
                critical_path_entry(None, own(&[(d, 10.0), (other, 1000.0)])),
            ),
        ]);

        assert_eq!(
            critical_path_and_rank(&cache, d, 1.0),
            (
                600.0,
                ChainRank {
                    priority: 1.0,
                    is_chain_step: true
                }
            )
        );
        assert_eq!(
            derivation_rank_map(&cache, &HashSet::from([a, b]))
                .get(&d)
                .copied(),
            Some(critical_path_and_rank(&cache, d, 1.0))
        );

        cache.lock().remove(&a);
        let (seconds, rank) = critical_path_and_rank(&cache, d, 1.0);
        assert_eq!(seconds, 10.0);
        assert!((rank.priority - 0.01).abs() < 1e-9);
        assert!(!rank.is_chain_step);
        assert_eq!(
            derivation_rank_map(&cache, &HashSet::from([b]))
                .get(&d)
                .copied(),
            Some((seconds, rank))
        );
        assert_eq!(
            derivation_rank_map(&cache, &HashSet::from([b])).get(&elsewhere),
            None
        );

        assert_eq!(
            critical_path_and_rank(&cache, elsewhere, 5.0),
            (5.0, ChainRank::default())
        );
    }

    #[test]
    fn shared_derivation_takes_live_rank() {
        let [live, aborted] = std::array::from_fn(|_| EvaluationId::now_v7());
        let build = crate::test_jobs::build_job(
            live,
            ProjectId::now_v7(),
            gradient_types::ids::DerivationBuildId::now_v7(),
        );
        let shared = build.derivation;
        let longer = DerivationId::now_v7();
        let mut tracker = crate::jobs::JobTracker::new();
        tracker.add_pending(
            "build:shared".into(),
            crate::jobs::PendingJob::Compute(build),
        );
        let cache = cache_of([
            (aborted, critical_path_entry(None, own(&[(shared, 600.0)]))),
            (
                live,
                critical_path_entry(None, own(&[(shared, 10.0), (longer, 1000.0)])),
            ),
        ]);
        let rerank = |tracker: &mut crate::jobs::JobTracker, evaluations| {
            let ranks = derivation_rank_map(&cache, &evaluations);
            tracker.rerank_pending_builds(|build| update_pending_build_rank(build, &ranks));
            match tracker.pending_job("build:shared") {
                Some(crate::jobs::PendingJob::Compute(build)) => build.chain,
                _ => panic!("the shared build stays queued"),
            }
        };
        assert!(rerank(&mut tracker, HashSet::from([live, aborted])).is_chain_step);

        let sharing = remove_evaluation_and_return_sharing_evaluations(&cache, aborted);

        assert_eq!(sharing, HashSet::from([live]));
        let rank = rerank(&mut tracker, sharing);
        assert!(!rank.is_chain_step);
        assert!((rank.priority - 0.01).abs() < 1e-9);
    }

    #[test]
    fn stale_cache_rerank_changes_chain_step() {
        let evaluation = EvaluationId::now_v7();
        let build = crate::test_jobs::build_job(
            evaluation,
            ProjectId::now_v7(),
            gradient_types::ids::DerivationBuildId::now_v7(),
        );
        let step = build.derivation;
        let finished_predecessor = DerivationId::now_v7();
        let stale = critical_path_entry(None, own(&[(step, 20.0), (finished_predecessor, 200.0)]));
        let mut tracker = crate::jobs::JobTracker::new();
        tracker.add_pending("build:step".into(), crate::jobs::PendingJob::Compute(build));
        let cache = cache_of([]);
        let is_chain_step =
            |tracker: &crate::jobs::JobTracker| match tracker.pending_job("build:step") {
                Some(crate::jobs::PendingJob::Compute(build)) => build.chain.is_chain_step,
                _ => panic!("the step stays queued"),
            };

        let recomputed = critical_path_entry(Some(&stale), own(&[(step, 20.0)]));
        cache.lock().insert(evaluation, stale);
        let ranks = derivation_rank_map(&cache, &HashSet::from([evaluation]));
        tracker.rerank_pending_builds(|build| update_pending_build_rank(build, &ranks));
        assert!(!is_chain_step(&tracker));

        cache.lock().insert(evaluation, recomputed);
        let ranks = derivation_rank_map(&cache, &HashSet::from([evaluation]));
        tracker.rerank_pending_builds(|build| update_pending_build_rank(build, &ranks));
        assert!(is_chain_step(&tracker));
    }

    #[test]
    fn chain_of_three_sums_downstream_time() {
        let [a, b, c] = ids();
        let secs =
            critical_path_seconds(&own(&[(a, 10.0), (b, 20.0), (c, 30.0)]), &[(b, a), (c, b)]);

        assert_eq!(secs, own(&[(a, 60.0), (b, 50.0), (c, 30.0)]));
    }

    #[test]
    fn diamond_takes_the_longer_branch() {
        let [base, short, long, top] = ids();
        let secs = critical_path_seconds(
            &own(&[(base, 1.0), (short, 5.0), (long, 50.0), (top, 2.0)]),
            &[(short, base), (long, base), (top, short), (top, long)],
        );

        assert_eq!(secs[&base], 53.0);
        assert_eq!(secs[&short], 7.0);
        assert_eq!(secs[&long], 52.0);
        assert_eq!(secs[&top], 2.0);
    }

    fn graph_of(derivations: &[(DerivationId, &[DerivationId])]) -> DependencyGraph {
        let graph = DependencyGraph::default();
        let reported: Vec<EvaluationDerivation> = derivations
            .iter()
            .map(|(id, dependencies)| EvaluationDerivation {
                id: *id,
                hash: id.to_string(),
                name: "step".into(),
                drv_file_reported: true,
                build_dependency_ids: dependencies.to_vec(),
            })
            .collect();
        graph.add_derivations(None, &reported);
        graph
    }

    fn seconds_from_graph(
        graph: &DependencyGraph,
        own_secs: &HashMap<DerivationId, f64>,
    ) -> Option<HashMap<DerivationId, f64>> {
        let edges = graph.dependencies_within(&own_secs.keys().copied().collect())?;
        Some(critical_path_seconds(own_secs, &edges))
    }

    #[test]
    fn edges_from_the_graph_give_the_same_seconds_as_the_statement_gave() {
        let [a, b, c, finished] = ids();
        let chain = own(&[(a, 10.0), (b, 20.0), (c, 30.0)]);
        let graph = graph_of(&[(finished, &[]), (a, &[finished]), (b, &[a]), (c, &[b])]);
        assert_eq!(
            seconds_from_graph(&graph, &chain),
            Some(critical_path_seconds(&chain, &[(b, a), (c, b)]))
        );
        assert_eq!(
            seconds_from_graph(&graph, &chain),
            Some(own(&[(a, 60.0), (b, 50.0), (c, 30.0)]))
        );

        let [base, short, long, top] = ids();
        let diamond = own(&[(base, 1.0), (short, 5.0), (long, 50.0), (top, 2.0)]);
        let graph = graph_of(&[
            (base, &[]),
            (short, &[base]),
            (long, &[base]),
            (top, &[short, long]),
        ]);
        assert_eq!(
            seconds_from_graph(&graph, &diamond),
            Some(own(&[(base, 53.0), (short, 7.0), (long, 52.0), (top, 2.0)]))
        );

        let unknown = DerivationId::now_v7();
        assert_eq!(
            seconds_from_graph(&graph, &own(&[(base, 1.0), (unknown, 1.0)])),
            None
        );
    }

    #[test]
    fn finishing_the_head_of_the_longest_chain_updates_the_maximum_without_a_scan() {
        let fastest_removal = |count: usize| {
            (0..3)
                .map(|_| {
                    let evaluation = EvaluationId::now_v7();
                    let derivations: Vec<DerivationId> =
                        (0..count).map(|_| DerivationId::now_v7()).collect();
                    let seconds = derivations
                        .iter()
                        .enumerate()
                        .map(|(index, derivation)| (*derivation, index as f64))
                        .collect();
                    let cache = cache_of([(evaluation, critical_path_entry(None, seconds))]);

                    let started = std::time::Instant::now();
                    for derivation in derivations.iter().rev().take(1_000) {
                        remove_finished_derivation_from_cache(&cache, *derivation);
                    }
                    let elapsed = started.elapsed();

                    assert_eq!(
                        cache.lock()[&evaluation].longest_remaining_chain(),
                        (count - 1_001) as f64
                    );
                    assert_eq!(
                        take_changed_evaluations(&cache),
                        HashSet::from([evaluation])
                    );
                    elapsed
                })
                .min()
                .expect("three removal runs")
        };

        let small = fastest_removal(10_000);
        let large = fastest_removal(100_000);

        assert!(
            large.as_secs_f64() <= small.as_secs_f64() * 5.0,
            "{small:?} vs {large:?}"
        );
    }

    #[test]
    fn a_refresh_of_one_hundred_thousand_builds_is_linear() {
        let time_refresh = |count: usize| {
            let derivations: Vec<DerivationId> =
                (0..count).map(|_| DerivationId::now_v7()).collect();
            let with_dependencies: Vec<(DerivationId, Vec<DerivationId>)> = derivations
                .iter()
                .enumerate()
                .map(|(index, derivation)| {
                    let earlier = &derivations[index.saturating_sub(10)..index];
                    (*derivation, earlier.to_vec())
                })
                .collect();
            let borrowed: Vec<(DerivationId, &[DerivationId])> = with_dependencies
                .iter()
                .map(|(derivation, dependencies)| (*derivation, dependencies.as_slice()))
                .collect();
            let graph = graph_of(&borrowed);
            let own_secs = derivations.iter().map(|d| (*d, 1.0)).collect();

            let started = std::time::Instant::now();
            let seconds =
                seconds_from_graph(&graph, &own_secs).expect("every derivation is in the graph");
            let elapsed = started.elapsed();
            assert_eq!(seconds[&derivations[0]], count as f64);
            elapsed
        };

        let small = time_refresh(10_000);
        let large = time_refresh(100_000);

        assert!(
            large.as_secs_f64() <= small.as_secs_f64() * 20.0,
            "{small:?} vs {large:?}"
        );
    }

    #[test]
    fn cycle_does_not_hang_or_panic() {
        let [a, b, c, outside] = ids();
        let secs = critical_path_seconds(
            &own(&[(a, 1.0), (b, 2.0), (c, 4.0)]),
            &[(a, b), (b, a), (c, a), (a, outside), (outside, c)],
        );

        assert_eq!(secs.len(), 3);
        assert!(
            secs.values().all(|s| s.is_finite() && *s >= 1.0),
            "{secs:?}"
        );
        assert_eq!(secs[&c], 4.0);
    }

    #[test]
    fn longest_chain_time_is_linear() {
        let fastest_run = |count: usize| {
            let chain: Vec<DerivationId> = (0..count).map(|_| DerivationId::now_v7()).collect();
            let own_secs = chain.iter().map(|d| (*d, 1.0)).collect();
            let edges: Vec<_> = chain.windows(2).map(|w| (w[1], w[0])).collect();
            (0..3)
                .map(|_| {
                    let started = std::time::Instant::now();
                    let secs = critical_path_seconds(&own_secs, &edges);
                    let elapsed = started.elapsed();
                    assert_eq!(secs[&chain[0]], count as f64);
                    assert_eq!(secs[&chain[count - 1]], 1.0);
                    elapsed
                })
                .min()
                .expect("3 chain runs")
        };

        let small = fastest_run(10_000);
        let large = fastest_run(100_000);

        assert!(
            large.as_secs_f64() <= small.as_secs_f64() * 20.0,
            "{small:?} vs {large:?}"
        );
    }
}
