/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap, HashSet};

use gradient_db::eval_costs::TaskEvalCosts;

pub const SPLIT_MIN_GAIN: f64 = 0.9;
pub const NEAR_BEST: f64 = 1.05;
pub const SHARDS_PER_MEMBER: f64 = 4.0;
pub const MIN_SHARD_ROUND_TRIPS: f64 = 20.0;
pub const UNKNOWN_CHILD_MS: f64 = 100.0;

#[derive(Debug, Clone, PartialEq)]
pub struct SplitParams {
    pub max_members: usize,
    pub subprocesses: usize,
    pub round_trip_ms: f64,
    pub companion_setup_ms: f64,
}

impl Default for SplitParams {
    fn default() -> Self {
        Self {
            max_members: 1,
            subprocesses: 1,
            round_trip_ms: 250.0,
            companion_setup_ms: 10_000.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ListedSet {
    pub path: Vec<String>,
    pub children: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PlannedShard {
    pub set: Vec<String>,
    pub children: Vec<String>,
    pub predicted_ms: f64,
}

pub fn choose_members(costs: &TaskEvalCosts, params: &SplitParams) -> usize {
    let forecast = forecast_wall_ms(costs, params);
    let Some((&alone_ms, split)) = forecast.split_first() else {
        return 1;
    };

    let fastest_ms = split.iter().copied().fold(f64::INFINITY, f64::min);
    let Some(members) = split.iter().position(|ms| *ms <= fastest_ms * NEAR_BEST) else {
        return 1;
    };

    if split[members] <= alone_ms * SPLIT_MIN_GAIN {
        members + 2
    } else {
        1
    }
}

pub fn forecast_wall_ms(costs: &TaskEvalCosts, params: &SplitParams) -> Vec<f64> {
    if costs.subtrees.is_empty() || costs.single_worker_mean_ms.is_none() || params.max_members < 2
    {
        return Vec::new();
    }

    let listed = listed_from_history(costs);
    let index = CostIndex::new(costs);
    (1..=params.max_members)
        .map(|members| {
            let shards = plan_shards(&index, &listed, members, params);
            predict_wall_ms(costs, &shards, members, params)
        })
        .collect()
}

pub fn plan_shards(
    index: &CostIndex,
    listed: &[ListedSet],
    members: usize,
    params: &SplitParams,
) -> Vec<PlannedShard> {
    let mut sets: Vec<(f64, Vec<PlannedShard>)> = listed
        .iter()
        .map(|set| {
            let children = costed_children(index, set);
            let total_ms = children.iter().map(|(_, ms)| ms).sum();
            let target_ms = shard_target_ms(total_ms, members, params);
            (total_ms, pack_set(&set.path, children, target_ms))
        })
        .collect();
    sets.sort_by(|a, b| b.0.total_cmp(&a.0));

    sets.into_iter().flat_map(|(_, shards)| shards).collect()
}

pub fn predict_wall_ms(
    costs: &TaskEvalCosts,
    shards: &[PlannedShard],
    members: usize,
    params: &SplitParams,
) -> f64 {
    let startups: HashMap<&[String], f64> = costs
        .sets
        .iter()
        .map(|set| (set.path.as_slice(), set.startup_ms.unwrap_or(0.0)))
        .collect();

    if members <= 1 {
        one_member_wall_ms(&startups, shards, params)
    } else {
        let repeated_by_others = costs.repeated_work_share() * (members - 1) as f64;
        simulate(&startups, shards, 1.0 + repeated_by_others, members, params)
    }
}

pub fn listed_from_history(costs: &TaskEvalCosts) -> Vec<ListedSet> {
    let paths: BTreeSet<&Vec<String>> = costs.sets.iter().map(|set| &set.path).collect();
    paths
        .iter()
        .map(|path| ListedSet {
            path: path.to_vec(),
            children: children_of(costs, path),
        })
        .filter(|set| !set.children.is_empty())
        .collect()
}

fn is_strictly_below(path: &[String], ancestor: &[String]) -> bool {
    path.len() > ancestor.len() && path.starts_with(ancestor)
}

fn children_of(costs: &TaskEvalCosts, set: &[String]) -> Vec<String> {
    let sets: HashSet<&[String]> = costs.sets.iter().map(|set| set.path.as_slice()).collect();
    let children: BTreeSet<&String> = costs
        .subtrees
        .iter()
        .map(|subtree| &subtree.path)
        .filter(|path| is_strictly_below(path, set))
        .map(|path| &path[set.len()])
        .filter(|child| !sets.contains(child_path(set, child).as_slice()))
        .collect();

    children.into_iter().cloned().collect()
}

#[derive(Debug, Clone, Copy, Default)]
struct Below {
    work_ms: f64,
    startup_ms: f64,
    subtrees: usize,
}

pub struct CostIndex {
    below: HashMap<Vec<String>, Below>,
    median_ms: f64,
}

impl CostIndex {
    pub fn new(costs: &TaskEvalCosts) -> Self {
        let mut below: HashMap<Vec<String>, Below> = HashMap::new();
        for subtree in &costs.subtrees {
            for len in 1..=subtree.path.len() {
                let entry = below.entry(subtree.path[..len].to_vec()).or_default();
                entry.work_ms += subtree.attrs * subtree.ms_per_attr;
                entry.subtrees += 1;
            }
        }

        for set in &costs.sets {
            for len in 1..=set.path.len() {
                let entry = below.entry(set.path[..len].to_vec()).or_default();
                entry.startup_ms += set.startup_ms.unwrap_or(0.0);
            }
        }

        let mut index = Self {
            below,
            median_ms: 0.0,
        };
        index.median_ms = index.median_known_child_ms(costs);
        index
    }

    fn known_ms(&self, path: &[String]) -> Option<f64> {
        self.below
            .get(path)
            .filter(|below| below.subtrees > 0)
            .map(|below| below.work_ms + below.startup_ms)
    }

    fn child_ms(&self, set: &[String], child: &str) -> f64 {
        self.known_ms(&child_path(set, child))
            .unwrap_or(self.median_ms)
    }

    fn median_known_child_ms(&self, costs: &TaskEvalCosts) -> f64 {
        let mut known: Vec<f64> = listed_from_history(costs)
            .iter()
            .flat_map(|set| {
                set.children
                    .iter()
                    .filter_map(|child| self.known_ms(&child_path(&set.path, child)))
            })
            .collect();
        known.sort_by(f64::total_cmp);

        known
            .len()
            .checked_sub(1)
            .map_or(UNKNOWN_CHILD_MS, |last| known[last / 2])
    }
}

fn child_path(set: &[String], child: &str) -> Vec<String> {
    let mut path = set.to_vec();
    path.push(child.to_owned());
    path
}

fn costed_children(index: &CostIndex, set: &ListedSet) -> Vec<(String, f64)> {
    set.children
        .iter()
        .map(|child| (child.clone(), index.child_ms(&set.path, child)))
        .collect()
}

fn shard_target_ms(total_ms: f64, members: usize, params: &SplitParams) -> f64 {
    let per_shard_ms = total_ms / (members.max(1) as f64 * SHARDS_PER_MEMBER);
    per_shard_ms.max(params.round_trip_ms * MIN_SHARD_ROUND_TRIPS)
}

fn pack_set(set: &[String], mut children: Vec<(String, f64)>, target_ms: f64) -> Vec<PlannedShard> {
    children.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut shards = Vec::new();
    let mut current = PlannedShard {
        set: set.to_vec(),
        ..Default::default()
    };
    for (child, ms) in children {
        if !current.children.is_empty() && current.predicted_ms + ms > target_ms {
            let next = PlannedShard {
                set: set.to_vec(),
                ..Default::default()
            };
            shards.push(std::mem::replace(&mut current, next));
        }

        current.children.push(child);
        current.predicted_ms += ms;
    }

    if !current.children.is_empty() {
        shards.push(current);
    }

    shards.sort_by(|a, b| b.predicted_ms.total_cmp(&a.predicted_ms));
    shards
}

fn one_member_wall_ms(
    startups: &HashMap<&[String], f64>,
    shards: &[PlannedShard],
    params: &SplitParams,
) -> f64 {
    let mut paid = HashSet::new();
    let startup_ms: f64 = shards
        .iter()
        .map(|shard| unpaid_startup_ms(startups, &mut paid, &shard.set))
        .sum();
    let work_ms: f64 = shards.iter().map(|shard| shard.predicted_ms).sum();

    startup_ms + work_ms / params.subprocesses.max(1) as f64
}

fn simulate(
    startups: &HashMap<&[String], f64>,
    shards: &[PlannedShard],
    work_repeat_factor: f64,
    members: usize,
    params: &SplitParams,
) -> f64 {
    let subprocesses = params.subprocesses.max(1) as f64;
    let mut free_at_ms = vec![0.0; members];
    let mut paid: Vec<HashSet<&[String]>> = vec![HashSet::new(); members];
    for shard in shards {
        let member = first_free(&free_at_ms);
        free_at_ms[member] += unpaid_startup_ms(startups, &mut paid[member], &shard.set);
        free_at_ms[member] +=
            shard.predicted_ms * work_repeat_factor / subprocesses + params.round_trip_ms;
    }

    let last_ms = free_at_ms.iter().copied().fold(0.0, f64::max);
    last_ms + params.companion_setup_ms
}

fn first_free(free_at_ms: &[f64]) -> usize {
    free_at_ms
        .iter()
        .enumerate()
        .min_by(|a, b| a.1.total_cmp(b.1))
        .map_or(0, |(member, _)| member)
}

fn unpaid_startup_ms<'a>(
    startups: &HashMap<&[String], f64>,
    paid: &mut HashSet<&'a [String]>,
    set: &'a [String],
) -> f64 {
    (1..=set.len())
        .map(|len| &set[..len])
        .filter(|prefix| paid.insert(prefix))
        .filter_map(|prefix| startups.get(prefix))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_db::eval_costs::{SetCost, SplitEvalTotals, SubtreeCost};

    fn segs(path: &[&str]) -> Vec<String> {
        path.iter().map(|seg| seg.to_string()).collect()
    }

    fn params(max_members: usize) -> SplitParams {
        SplitParams {
            max_members,
            subprocesses: 4,
            ..Default::default()
        }
    }

    fn set(path: &[&str], startup_ms: f64) -> SetCost {
        SetCost {
            path: segs(path),
            startup_ms: Some(startup_ms),
            peak_rss_mb: 1024.0,
            max_peak_rss_mb: 1024.0,
        }
    }

    fn subtree(path: &[&str], attrs: f64, ms_per_attr: f64) -> SubtreeCost {
        SubtreeCost {
            path: segs(path),
            attrs,
            ms_per_attr,
        }
    }

    fn flat_flake(set_path: &[&str], startup_ms: f64, children: usize, ms: f64) -> TaskEvalCosts {
        TaskEvalCosts {
            sets: vec![set(set_path, startup_ms)],
            subtrees: (0..children)
                .map(|index| {
                    let mut path = set_path.to_vec();
                    let child = format!("c{index}");
                    path.push(&child);
                    subtree(&path, 1.0, ms)
                })
                .collect(),
            single_worker_mean_ms: Some(startup_ms + children as f64 * ms / 4.0),
            ..Default::default()
        }
    }

    fn skewed_children(
        set_path: &[&str],
        count: usize,
        work_ms: f64,
        largest_ms: f64,
    ) -> Vec<SubtreeCost> {
        let ratio = 1.0 - largest_ms / work_ms;
        (0..count)
            .map(|index| {
                let child = format!("c{index}");
                let path = [set_path, &[child.as_str()]].concat();
                let position = i32::try_from(index).unwrap_or(i32::MAX);
                subtree(&path, 1.0, largest_ms * ratio.powi(position))
            })
            .collect()
    }

    struct RecordedPackageSets {
        startup_ms: [f64; 3],
        perl_work_and_largest_ms: (f64, f64),
        python_work_and_largest_ms: (f64, f64),
        single_worker_ms: f64,
    }

    impl RecordedPackageSets {
        fn costs(&self) -> TaskEvalCosts {
            let (perl, python) = (&["hydraJobs", "perl"], &["hydraJobs", "python"]);
            let (perl_ms, perl_largest_ms) = self.perl_work_and_largest_ms;
            let (python_ms, python_largest_ms) = self.python_work_and_largest_ms;
            TaskEvalCosts {
                sets: vec![
                    set(&["hydraJobs"], self.startup_ms[0]),
                    set(perl, self.startup_ms[1]),
                    set(python, self.startup_ms[2]),
                ],
                subtrees: [
                    skewed_children(perl, 1964, perl_ms, perl_largest_ms),
                    skewed_children(python, 11_706, python_ms, python_largest_ms),
                ]
                .concat(),
                single_worker_mean_ms: Some(self.single_worker_ms),
                last_split_eval: None,
            }
        }
    }

    const BEFORE_SPLIT: RecordedPackageSets = RecordedPackageSets {
        startup_ms: [164.0, 484.0, 0.0],
        perl_work_and_largest_ms: (15_741.0, 2008.0),
        python_work_and_largest_ms: (68_864.0, 2210.0),
        single_worker_ms: 33_690.0,
    };
    const RAISED_BY_EARLIER_SPLIT: RecordedPackageSets = RecordedPackageSets {
        startup_ms: [82.0, 484.0, 718.0],
        perl_work_and_largest_ms: (10_145.0, 1004.0),
        python_work_and_largest_ms: (123_586.0, 1932.0),
        single_worker_ms: 33_690.0,
    };
    const FASTER_WORKER: RecordedPackageSets = RecordedPackageSets {
        startup_ms: [237.0, 354.0, 0.0],
        perl_work_and_largest_ms: (17_871.0, 2263.0),
        python_work_and_largest_ms: (56_218.0, 1318.0),
        single_worker_ms: 26_500.0,
    };
    const FASTER_WORKER_LATER: RecordedPackageSets = RecordedPackageSets {
        startup_ms: [195.0, 322.0, 0.0],
        perl_work_and_largest_ms: (14_135.0, 1951.0),
        python_work_and_largest_ms: (51_640.0, 1630.0),
        single_worker_ms: 27_100.0,
    };

    fn split_eval_totals(worker_count: i16, wall_ms: f64) -> Option<SplitEvalTotals> {
        Some(SplitEvalTotals {
            worker_count,
            total_member_shard_span_ms: f64::from(worker_count) * wall_ms,
        })
    }

    fn independent_packages() -> TaskEvalCosts {
        TaskEvalCosts {
            single_worker_mean_ms: Some(50_100.0),
            ..flat_flake(&["packages", "x86_64-linux"], 300.0, 24, 8300.0)
        }
    }

    #[test]
    fn recorded_perl_and_python_packages_stay_on_one_worker() {
        for recorded in [
            BEFORE_SPLIT,
            RAISED_BY_EARLIER_SPLIT,
            FASTER_WORKER,
            FASTER_WORKER_LATER,
        ] {
            let costs = recorded.costs();
            for seats in 2..=4 {
                let forecast = forecast_wall_ms(&costs, &params(seats));
                assert_eq!(choose_members(&costs, &params(seats)), 1, "{forecast:.0?}");
            }
        }
    }

    #[test]
    fn recorded_independent_packages_split_before_and_after_the_first_split() {
        let unknown = independent_packages();
        assert_eq!(choose_members(&unknown, &params(3)), 3);

        for wall_ms in [22_300.0, 24_500.0, 27_000.0] {
            let learned = TaskEvalCosts {
                last_split_eval: split_eval_totals(3, wall_ms),
                ..unknown.clone()
            };
            let forecast = forecast_wall_ms(&learned, &params(3));
            assert_eq!(choose_members(&learned, &params(3)), 3, "{forecast:.0?}");
            assert!(forecast[2] > wall_ms, "{forecast:.0?} for {wall_ms}");
        }
    }

    #[test]
    fn slow_recorded_split_keeps_even_larger_packages_on_one_worker() {
        let mut costs = BEFORE_SPLIT.costs();
        for subtree in &mut costs.subtrees {
            subtree.ms_per_attr *= 20.0;
        }
        costs.single_worker_mean_ms = Some(20.0 * BEFORE_SPLIT.single_worker_ms);
        assert!(choose_members(&costs, &params(3)) > 1);

        costs.last_split_eval = split_eval_totals(3, 20.0 * 43_300.0);
        for seats in 2..=4 {
            assert_eq!(choose_members(&costs, &params(seats)), 1);
        }
    }

    #[test]
    fn no_split_before_the_time_on_one_worker_is_known() {
        let costs = TaskEvalCosts {
            single_worker_mean_ms: None,
            ..independent_packages()
        };

        assert_eq!(choose_members(&costs, &params(4)), 1);
        assert!(forecast_wall_ms(&costs, &params(4)).is_empty());
    }

    #[test]
    fn no_history_means_one_member() {
        assert_eq!(choose_members(&TaskEvalCosts::default(), &params(4)), 1);
    }

    #[test]
    fn a_small_flake_stays_on_one_worker() {
        let costs = flat_flake(&["hydraJobs"], 2000.0, 3, 100.0);

        assert_eq!(choose_members(&costs, &params(4)), 1);
    }

    #[test]
    fn a_large_flake_uses_every_member() {
        let costs = flat_flake(&["legacyPackages", "x86_64-linux"], 3000.0, 400, 1000.0);

        assert_eq!(choose_members(&costs, &params(4)), 4);
        assert_eq!(choose_members(&costs, &params(2)), 2);
    }

    #[test]
    fn shards_list_the_largest_set_first() {
        let costs = TaskEvalCosts {
            sets: vec![set(&["a"], 0.0), set(&["b"], 0.0)],
            subtrees: vec![
                subtree(&["a", "x"], 5.0, 1000.0),
                subtree(&["b", "y"], 50.0, 1000.0),
            ],
            ..Default::default()
        };
        let listed = listed_from_history(&costs);

        let shards = plan_shards(&CostIndex::new(&costs), &listed, 2, &params(2));

        assert_eq!(shards[0].set, segs(&["b"]));
    }

    #[test]
    fn a_child_without_history_costs_the_median() {
        let costs = TaskEvalCosts {
            sets: vec![set(&["s"], 0.0)],
            subtrees: vec![
                subtree(&["s", "a"], 1.0, 100.0),
                subtree(&["s", "b"], 2.0, 100.0),
                subtree(&["s", "c"], 3.0, 300.0),
            ],
            ..Default::default()
        };
        let listed = [ListedSet {
            path: segs(&["s"]),
            children: segs(&["new"]),
        }];

        let shards = plan_shards(&CostIndex::new(&costs), &listed, 1, &params(1));

        assert_eq!(shards.len(), 1);
        assert_eq!(shards[0].predicted_ms, 200.0);
    }

    #[test]
    fn a_nested_set_is_listed_on_its_own_and_pays_its_ancestors() {
        let costs = TaskEvalCosts {
            sets: vec![
                set(&["lp", "x86"], 3000.0),
                set(&["lp", "x86", "python3Packages"], 500.0),
            ],
            subtrees: vec![
                subtree(&["lp", "x86", "python3Packages", "numpy"], 1.0, 1000.0),
                subtree(&["lp", "x86", "python3Packages", "requests"], 2.0, 1000.0),
            ],
            ..Default::default()
        };

        let listed = listed_from_history(&costs);
        let shards = plan_shards(&CostIndex::new(&costs), &listed, 1, &params(1));

        assert_eq!(
            listed,
            vec![ListedSet {
                path: segs(&["lp", "x86", "python3Packages"]),
                children: segs(&["numpy", "requests"]),
            }]
        );
        assert_eq!(shards.len(), 1);
        assert_eq!(shards[0].predicted_ms, 3000.0);
        assert_eq!(
            predict_wall_ms(&costs, &shards, 1, &params(1)),
            3000.0 + 500.0 + 3000.0 / 4.0
        );
    }

    #[test]
    fn a_large_nested_set_is_spread_over_every_member() {
        let mut costs = flat_flake(&["hydraJobs", "python"], 300.0, 400, 1000.0);
        costs.sets.push(set(&["hydraJobs"], 10_000.0));

        let forecast = forecast_wall_ms(&costs, &params(4));

        assert!(
            forecast.windows(2).all(|pair| pair[1] < pair[0]),
            "{forecast:?}"
        );
        assert_eq!(choose_members(&costs, &params(4)), 4);
    }

    #[test]
    fn children_without_any_history_cost_a_nominal_amount() {
        let listed = [ListedSet {
            path: segs(&["s"]),
            children: segs(&["a", "b", "c"]),
        }];

        let shards = plan_shards(
            &CostIndex::new(&TaskEvalCosts::default()),
            &listed,
            1,
            &params(1),
        );

        assert_eq!(shards[0].predicted_ms, 3.0 * UNKNOWN_CHILD_MS);
    }
}
