/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use gradient_pool::estimate::BuildEstimate;
use gradient_pool::score::weights::REFERENCE_CORES;
use gradient_types::ids::{DerivationId, EvaluationId, ProjectId};
use sea_orm::{ConnectionTrait, DbErr, Value};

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

pub(crate) struct EvaluationCriticalPath {
    build_count: usize,
    estimated_build_seconds: HashMap<DerivationId, f64>,
    critical_path_seconds: HashMap<DerivationId, f64>,
}

pub(crate) type EvaluationCriticalPathCache =
    gradient_util::sync::Mutex<HashMap<EvaluationId, EvaluationCriticalPath>>;

pub(crate) async fn refresh_critical_paths<OwnSeconds>(
    db: &impl ConnectionTrait,
    cache: &EvaluationCriticalPathCache,
    evaluations: &HashMap<EvaluationId, ProjectId>,
    own_build_seconds: impl Fn(Vec<DerivationId>, ProjectId) -> OwnSeconds,
) -> anyhow::Result<()>
where
    OwnSeconds: Future<Output = anyhow::Result<HashMap<DerivationId, f64>>>,
{
    let named_builds =
        named_builds_of_evaluations_with_unfinished_builds(db, cache, evaluations).await?;
    cache
        .lock()
        .retain(|evaluation, _| named_builds.contains_key(evaluation));

    for (evaluation, project) in evaluations {
        let Some(named) = named_builds.get(evaluation).copied() else {
            continue;
        };
        let mut known_secs = match cache.lock().get(evaluation) {
            Some(entry) if entry.build_count >= named => continue,
            Some(entry) => entry.estimated_build_seconds.clone(),
            None => HashMap::new(),
        };
        let edges = unfinished_build_edges_of_evaluation(db, *evaluation).await?;
        let nodes = endpoints(&edges);
        let unseen: Vec<DerivationId> = nodes
            .iter()
            .filter(|derivation| !known_secs.contains_key(derivation))
            .copied()
            .collect();
        if !unseen.is_empty() {
            known_secs.extend(own_build_seconds(unseen, *project).await?);
        }
        known_secs.retain(|derivation, _| nodes.contains(derivation));
        let critical_path_seconds = critical_path_seconds(&known_secs, &edges);
        cache.lock().insert(
            *evaluation,
            EvaluationCriticalPath {
                build_count: named,
                estimated_build_seconds: known_secs,
                critical_path_seconds,
            },
        );
    }
    Ok(())
}

async fn named_builds_of_evaluations_with_unfinished_builds(
    db: &impl ConnectionTrait,
    cache: &EvaluationCriticalPathCache,
    evaluations: &HashMap<EvaluationId, ProjectId>,
) -> Result<HashMap<EvaluationId, usize>, DbErr> {
    let tracked: Vec<EvaluationId> = cache
        .lock()
        .keys()
        .chain(evaluations.keys())
        .copied()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let counters = gradient_db::evaluations::counters::in_flight_counters(db, &tracked).await?;
    Ok(counters
        .into_iter()
        .filter(|(_, counter)| counter.active > 0)
        .map(|(evaluation, counter)| (evaluation, usize::try_from(counter.named).unwrap_or(0)))
        .collect())
}

fn endpoints(edges: &[(DerivationId, DerivationId)]) -> HashSet<DerivationId> {
    edges
        .iter()
        .flat_map(|(dependent, dependency)| [*dependent, *dependency])
        .collect()
}

pub(crate) fn longest_over_evaluations(
    cache: &EvaluationCriticalPathCache,
    derivation: DerivationId,
    evaluations: &[EvaluationId],
) -> Option<f64> {
    let cache = cache.lock();
    evaluations
        .iter()
        .filter_map(|evaluation| {
            cache
                .get(evaluation)?
                .critical_path_seconds
                .get(&derivation)
                .copied()
        })
        .reduce(f64::max)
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
