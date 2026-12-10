/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gradient_pool::estimate::BuildEstimate;
use gradient_pool::score::ChainRank;
use gradient_pool::score::weights::REFERENCE_CORES;
use gradient_types::ids::{DerivationId, EvaluationId, ProjectId};
use sea_orm::{ConnectionTrait, DbErr, Value};
use tracing::warn;

use crate::jobs::PendingBuildJob;

const MILLISECONDS_PER_SECOND: f64 = 1000.0;

pub fn critical_path_seconds(
    own_secs: &HashMap<DerivationId, f64>,
    edges: &[(DerivationId, DerivationId)],
) -> HashMap<DerivationId, f64> {
    let known_edges: Vec<(DerivationId, DerivationId)> = edges
        .iter()
        .copied()
        .filter(|(dependent, dependency)| {
            own_secs.contains_key(dependent) && own_secs.contains_key(dependency)
        })
        .collect();
    let dependencies_by_dependent = dependencies_by_dependent(&known_edges);
    let mut unvisited_dependents = dependent_counts(own_secs, &known_edges);
    let mut longest_downstream: HashMap<DerivationId, f64> = HashMap::new();
    let mut secs = HashMap::with_capacity(own_secs.len());

    let mut ready: Vec<DerivationId> = unvisited_dependents
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(derivation, _)| *derivation)
        .collect();
    while let Some(derivation) = ready.pop() {
        let total = own_secs[&derivation] + longest_downstream.get(&derivation).unwrap_or(&0.0);
        secs.insert(derivation, total);
        for dependency in dependencies_by_dependent
            .get(&derivation)
            .into_iter()
            .flatten()
        {
            let longest = longest_downstream.entry(*dependency).or_insert(0.0);
            *longest = longest.max(total);
            let count = unvisited_dependents.entry(*dependency).or_insert(0);
            *count = count.saturating_sub(1);
            if *count == 0 {
                ready.push(*dependency);
            }
        }
    }

    for (derivation, own) in own_secs {
        secs.entry(*derivation)
            .or_insert_with(|| own + longest_downstream.get(derivation).unwrap_or(&0.0));
    }
    secs
}

fn dependencies_by_dependent(
    edges: &[(DerivationId, DerivationId)],
) -> HashMap<DerivationId, Vec<DerivationId>> {
    let mut dependencies: HashMap<DerivationId, Vec<DerivationId>> = HashMap::new();
    for (dependent, dependency) in edges {
        dependencies
            .entry(*dependent)
            .or_default()
            .push(*dependency);
    }
    dependencies
}

fn dependent_counts(
    own_secs: &HashMap<DerivationId, f64>,
    edges: &[(DerivationId, DerivationId)],
) -> HashMap<DerivationId, usize> {
    let mut counts: HashMap<DerivationId, usize> = own_secs.keys().map(|d| (*d, 0)).collect();
    for (_, dependency) in edges {
        *counts.entry(*dependency).or_insert(0) += 1;
    }
    counts
}

pub(crate) fn estimated_build_seconds(estimate: &BuildEstimate) -> f64 {
    estimate
        .build_ms(REFERENCE_CORES)
        .map_or(1.0, |ms| ms / MILLISECONDS_PER_SECOND)
}

gradient_db::sql_fn! {
    UNFINISHED_BUILD_EDGES_OF_EVALUATION = unfinished_build_edges_of_evaluation_sql,
        params = [EvaluationId],
        tier = Bulk;
}

fn unfinished_build_edges_of_evaluation_sql() -> String {
    format!(
        "WITH unfinished AS (SELECT DISTINCT bj.derivation FROM build_job bj \
           JOIN derivation_build db ON db.id = bj.derivation_build \
           WHERE bj.evaluation = $1 AND NOT bj.aborted AND db.status IN ({unfinished})) \
         SELECT dd.derivation AS dependent, dd.dependency FROM derivation_dependency dd \
         JOIN unfinished dependent ON dependent.derivation = dd.derivation \
         JOIN unfinished dependency ON dependency.derivation = dd.dependency \
         WHERE dd.kind <> {runtime}",
        unfinished =
            gradient_db::sql::status::build_in(&gradient_db::graph::predicates::BUILDER_STATUSES),
        runtime = gradient_entity::derivation_dependency::EdgeKind::Runtime as i16,
    )
}

pub(crate) async fn unfinished_build_edges_of_evaluation(
    db: &impl ConnectionTrait,
    evaluation: EvaluationId,
) -> Result<Vec<(DerivationId, DerivationId)>, DbErr> {
    let rows = db
        .query_all_raw(
            UNFINISHED_BUILD_EDGES_OF_EVALUATION.bind([Value::Uuid(Some(evaluation.into_inner()))]),
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok((
                DerivationId::new(row.try_get::<uuid::Uuid>("", "dependent")?),
                DerivationId::new(row.try_get::<uuid::Uuid>("", "dependency")?),
            ))
        })
        .collect()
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

const MIN_CRITICAL_PATH_RECOMPUTE_INTERVAL: Duration = Duration::from_secs(10);
const BUILD_GROWTH_RECOMPUTE_FRACTION: f64 = 0.05;

pub(crate) struct EvaluationCriticalPath {
    project_id: ProjectId,
    build_count: usize,
    recomputed_at: Instant,
    estimated_build_seconds: HashMap<DerivationId, f64>,
    critical_path_seconds: HashMap<DerivationId, f64>,
    longest_remaining_chain: f64,
    longest_chain_seen: f64,
}

impl EvaluationCriticalPath {
    pub(crate) fn new(
        previous: Option<&EvaluationCriticalPath>,
        project_id: ProjectId,
        build_count: usize,
        estimated_build_seconds: HashMap<DerivationId, f64>,
        critical_path_seconds: HashMap<DerivationId, f64>,
    ) -> Self {
        let longest_remaining_chain = critical_path_seconds.values().copied().fold(0.0, f64::max);
        let longest_chain_seen = previous
            .map_or(0.0, |previous| previous.longest_chain_seen)
            .max(longest_remaining_chain);
        Self {
            project_id,
            build_count,
            recomputed_at: Instant::now(),
            estimated_build_seconds,
            critical_path_seconds,
            longest_remaining_chain,
            longest_chain_seen,
        }
    }
}

pub(crate) type EvaluationCriticalPathCache =
    gradient_util::sync::Mutex<HashMap<EvaluationId, EvaluationCriticalPath>>;

fn critical_path_needs_recompute(
    entry: Option<&EvaluationCriticalPath>,
    named: usize,
    now: Instant,
) -> bool {
    let Some(entry) = entry else {
        return true;
    };
    let grown_fraction =
        named.saturating_sub(entry.build_count) as f64 / entry.build_count.max(1) as f64;
    grown_fraction > BUILD_GROWTH_RECOMPUTE_FRACTION
        || now.duration_since(entry.recomputed_at) >= MIN_CRITICAL_PATH_RECOMPUTE_INTERVAL
}

pub(crate) async fn refresh_critical_paths<OwnSeconds>(
    db: &impl ConnectionTrait,
    cache: &EvaluationCriticalPathCache,
    evaluations: &HashMap<EvaluationId, ProjectId>,
    own_build_seconds: impl Fn(Vec<DerivationId>, ProjectId) -> OwnSeconds,
) -> anyhow::Result<HashSet<EvaluationId>>
where
    OwnSeconds: Future<Output = anyhow::Result<HashMap<DerivationId, f64>>>,
{
    if evaluations.is_empty() {
        return Ok(HashSet::new());
    }
    let named_builds = named_builds_of_evaluations_with_unfinished_builds(db, evaluations).await?;
    cache.lock().retain(|evaluation, _| {
        !evaluations.contains_key(evaluation) || named_builds.contains_key(evaluation)
    });

    let now = Instant::now();
    let mut recomputed = HashSet::new();
    for (evaluation, project) in evaluations {
        let Some(named) = named_builds.get(evaluation).copied() else {
            continue;
        };
        if !critical_path_needs_recompute(cache.lock().get(evaluation), named, now) {
            continue;
        }
        match refresh_critical_path(db, cache, *evaluation, *project, named, &own_build_seconds)
            .await
        {
            Ok(()) => {
                recomputed.insert(*evaluation);
            }
            Err(e) => {
                warn!(%evaluation, error = %e, "failed to compute critical path seconds for the evaluation. Ready builds of that evaluation keep the critical path seconds from the last successful refresh.");
            }
        }
    }
    Ok(recomputed)
}

async fn refresh_critical_path<OwnSeconds>(
    db: &impl ConnectionTrait,
    cache: &EvaluationCriticalPathCache,
    evaluation: EvaluationId,
    project: ProjectId,
    named: usize,
    own_build_seconds: &impl Fn(Vec<DerivationId>, ProjectId) -> OwnSeconds,
) -> anyhow::Result<()>
where
    OwnSeconds: Future<Output = anyhow::Result<HashMap<DerivationId, f64>>>,
{
    let mut known_secs = cache
        .lock()
        .get(&evaluation)
        .map(|entry| entry.estimated_build_seconds.clone())
        .unwrap_or_default();
    let edges = unfinished_build_edges_of_evaluation(db, evaluation).await?;
    let nodes = unfinished_build_derivations_of_evaluation(db, evaluation).await?;
    let unseen: Vec<DerivationId> = nodes
        .iter()
        .filter(|derivation| !known_secs.contains_key(derivation))
        .copied()
        .collect();
    if !unseen.is_empty() {
        known_secs.extend(own_build_seconds(unseen, project).await?);
    }
    known_secs.retain(|derivation, _| nodes.contains(derivation));
    let critical_path_seconds = critical_path_seconds(&known_secs, &edges);
    let mut cache = cache.lock();
    let refreshed = EvaluationCriticalPath::new(
        cache.get(&evaluation),
        project,
        named,
        known_secs,
        critical_path_seconds,
    );
    cache.insert(evaluation, refreshed);
    Ok(())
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
        entry.longest_remaining_chain,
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

pub(crate) fn derivation_rank_map(cache: &EvaluationCriticalPathCache) -> DerivationChainRanks {
    let mut ranks = DerivationChainRanks::new();
    for entry in cache.lock().values() {
        for (derivation, seconds) in &entry.critical_path_seconds {
            let rank = derivation_seconds_and_chain_rank(entry, *seconds);
            ranks
                .entry(*derivation)
                .and_modify(|best| *best = merge_ranks(*best, rank))
                .or_insert(rank);
        }
    }
    ranks
}

pub(crate) fn update_pending_build_rank(build: &mut PendingBuildJob, ranks: &DerivationChainRanks) {
    let own_seconds = estimated_build_seconds(&build.estimate);
    (build.critical_path_seconds, build.chain) =
        final_build_rank(ranks.get(&build.derivation).copied(), own_seconds);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids<const N: usize>() -> [DerivationId; N] {
        std::array::from_fn(|_| DerivationId::now_v7())
    }

    fn own(pairs: &[(DerivationId, f64)]) -> HashMap<DerivationId, f64> {
        pairs.iter().copied().collect()
    }

    fn computed_for(build_count: usize, recomputed_at: Instant) -> EvaluationCriticalPath {
        EvaluationCriticalPath {
            recomputed_at,
            ..EvaluationCriticalPath::new(
                None,
                ProjectId::now_v7(),
                build_count,
                HashMap::new(),
                HashMap::new(),
            )
        }
    }

    fn cache_of(
        entries: impl IntoIterator<Item = (EvaluationId, EvaluationCriticalPath)>,
    ) -> EvaluationCriticalPathCache {
        gradient_util::sync::Mutex::new(entries.into_iter().collect())
    }

    #[test]
    fn an_evaluation_without_critical_paths_is_computed_at_once() {
        assert!(critical_path_needs_recompute(None, 1, Instant::now()));
    }

    #[test]
    fn recomputes_every_ten_seconds_or_on_growth() {
        let computed = Instant::now();
        let entry = computed_for(1000, computed);
        let after = |secs| computed + Duration::from_secs(secs);

        assert!(critical_path_needs_recompute(Some(&entry), 1000, after(60)));
        assert!(!critical_path_needs_recompute(Some(&entry), 1000, after(9)));
        assert!(!critical_path_needs_recompute(Some(&entry), 1050, after(9)));
        assert!(critical_path_needs_recompute(Some(&entry), 1050, after(10)));
        assert!(critical_path_needs_recompute(Some(&entry), 1051, after(0)));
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
        assert_eq!(first.longest_remaining_chain, 645.0);
        assert_eq!(first.longest_chain_seen, 645.0);

        let second = EvaluationCriticalPath::new(
            Some(&first),
            ProjectId::now_v7(),
            2,
            HashMap::new(),
            own(&[(c, 30.0)]),
        );
        assert_eq!(second.longest_remaining_chain, 30.0);
        assert_eq!(second.longest_chain_seen, 645.0);

        let third = EvaluationCriticalPath::new(
            Some(&second),
            ProjectId::now_v7(),
            2,
            HashMap::new(),
            HashMap::new(),
        );
        assert_eq!(third.longest_remaining_chain, 0.0);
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
            derivation_rank_map(&cache).get(&d).copied(),
            Some(critical_path_and_rank(&cache, d, 1.0))
        );

        cache.lock().remove(&a);
        let (seconds, rank) = critical_path_and_rank(&cache, d, 1.0);
        assert_eq!(seconds, 10.0);
        assert!((rank.priority - 0.01).abs() < 1e-9);
        assert!(!rank.is_chain_step);
        assert_eq!(
            derivation_rank_map(&cache).get(&d).copied(),
            Some((seconds, rank))
        );
        assert_eq!(derivation_rank_map(&cache).get(&elsewhere), None);

        assert_eq!(
            critical_path_and_rank(&cache, elsewhere, 5.0),
            (5.0, ChainRank::default())
        );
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
        tracker.add_pending("build:step".into(), crate::jobs::PendingJob::Build(build));
        let cache = cache_of([]);
        let is_chain_step =
            |tracker: &crate::jobs::JobTracker| match tracker.pending_job("build:step") {
                Some(crate::jobs::PendingJob::Build(build)) => build.chain.is_chain_step,
                _ => panic!("the step stays queued"),
            };

        let recomputed = critical_path_entry(Some(&stale), own(&[(step, 20.0)]));
        cache.lock().insert(evaluation, stale);
        let ranks = derivation_rank_map(&cache);
        tracker.rerank_pending_builds(|build| update_pending_build_rank(build, &ranks));
        assert!(!is_chain_step(&tracker));

        cache.lock().insert(evaluation, recomputed);
        let ranks = derivation_rank_map(&cache);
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
    fn ten_thousand_step_chain_finishes_under_100_ms() {
        let chain: Vec<DerivationId> = (0..10_000).map(|_| DerivationId::now_v7()).collect();
        let own_secs = chain.iter().map(|d| (*d, 1.0)).collect();
        let edges: Vec<_> = chain.windows(2).map(|w| (w[1], w[0])).collect();

        let started = std::time::Instant::now();
        let secs = critical_path_seconds(&own_secs, &edges);

        assert!(started.elapsed() < std::time::Duration::from_millis(100));
        assert_eq!(secs[&chain[0]], 10_000.0);
        assert_eq!(secs[&chain[9_999]], 1.0);
    }
}
