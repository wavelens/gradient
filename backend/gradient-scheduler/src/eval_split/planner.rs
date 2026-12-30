/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap, HashSet};

use gradient_db::eval_costs::TaskEvalCosts;

pub const SPLIT_MIN_GAIN: f64 = 0.9;
pub const DEFAULT_REPEATED_WORK_SHARE: f64 = 0.4;
pub const MAX_SLOWER_TRY_COST: f64 = 0.05;
pub const MIN_EVALUATIONS_BETWEEN_SLOWER_TRIES: f64 = 5.0;
pub const MAX_EVALUATIONS_BETWEEN_SLOWER_TRIES: f64 = 40.0;
pub const SHARDS_PER_MEMBER: f64 = 4.0;
pub const MIN_SHARD_ROUND_TRIPS: f64 = 20.0;
pub const UNKNOWN_CHILD_MS: f64 = 100.0;

#[derive(Debug, Clone, PartialEq)]
pub struct SplitParams {
    pub max_members: usize,
    pub subprocesses: usize,
    pub round_trip_ms: f64,
    pub margin_ms: f64,
}

impl Default for SplitParams {
    fn default() -> Self {
        Self {
            max_members: 1,
            subprocesses: 1,
            round_trip_ms: 250.0,
            margin_ms: 10_000.0,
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

#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorkerCountChoice {
    pub members: usize,
    pub single_worker_lower_median_ms: Option<f64>,
    pub split_eval_ms: Option<f64>,
    pub tries_slower_way: bool,
}

pub fn choose_worker_count(costs: &TaskEvalCosts, params: &SplitParams) -> WorkerCountChoice {
    let single_worker_lower_median_ms = costs.single_worker_lower_median_ms();
    let worker_count = i16::try_from(params.max_members).unwrap_or(i16::MAX);
    let measured = costs.closest_measured_sample(worker_count);
    let split_eval_ms = match measured {
        _ if params.max_members < 2 => None,
        Some(sample) => sample.lower_median_time(),
        None => predict_divided_ms_from_package_costs(costs, params),
    };
    let mut choice = WorkerCountChoice {
        members: 1,
        single_worker_lower_median_ms,
        split_eval_ms,
        tries_slower_way: false,
    };
    let (Some(single_worker_lower_median_ms), Some(split_eval_ms)) =
        (single_worker_lower_median_ms, split_eval_ms)
    else {
        return choice;
    };

    let split_is_faster = split_eval_ms <= single_worker_lower_median_ms * SPLIT_MIN_GAIN;
    let (slower_count, slower_sample, loss) = if split_is_faster {
        let sample = costs.last_times_by_worker_count.get(&1);
        (
            1,
            sample,
            single_worker_lower_median_ms / split_eval_ms - 1.0,
        )
    } else {
        (
            worker_count,
            measured,
            split_eval_ms / single_worker_lower_median_ms - 1.0,
        )
    };
    let evaluations = costs
        .last_times_by_worker_count
        .get(&slower_count)
        .map_or(0, |sample| sample.evaluations_since_chosen);
    let times = slower_sample.map_or(0, |sample| sample.recent_eval_ms.len());
    choice.tries_slower_way = f64::from(evaluations) >= slow_retry_evaluations(loss, times);
    if split_is_faster != choice.tries_slower_way {
        choice.members = params.max_members;
    }

    choice
}

fn slow_retry_evaluations(loss: f64, measured_times: usize) -> f64 {
    if measured_times < 2 {
        return MIN_EVALUATIONS_BETWEEN_SLOWER_TRIES;
    }

    (loss / MAX_SLOWER_TRY_COST).clamp(
        MIN_EVALUATIONS_BETWEEN_SLOWER_TRIES,
        MAX_EVALUATIONS_BETWEEN_SLOWER_TRIES,
    )
}

fn predict_divided_ms_from_package_costs(
    costs: &TaskEvalCosts,
    params: &SplitParams,
) -> Option<f64> {
    let listed = listed_from_history(costs);
    let index = CostIndex::new(costs);
    let startups = startup_times(costs);
    let shards = |members| plan_shards(&index, &listed, members, params);
    let slowest_entry_ms = slowest_entry_wall_ms(costs, &startups);
    let stored_single_worker_ms =
        one_member_wall_ms(&startups, &shards(1), params).max(slowest_entry_ms);
    let measured_to_stored_ratio = costs
        .single_worker_lower_median_ms()
        .map(|single_worker_ms| single_worker_ms / stored_single_worker_ms)
        .filter(|ratio| ratio.is_finite())?;

    let divided_ms = simulate(
        &startups,
        &shards(params.max_members),
        measured_to_stored_ratio,
        params,
    );

    Some(divided_ms.max(slowest_entry_ms * measured_to_stored_ratio) + params.margin_ms)
}

fn slowest_entry_wall_ms(costs: &TaskEvalCosts, startups: &HashMap<&[String], f64>) -> f64 {
    costs
        .subtrees
        .iter()
        .map(|subtree| {
            unpaid_startup_ms(startups, &mut HashSet::new(), &subtree.path) + subtree.ms_per_attr
        })
        .fold(0.0, f64::max)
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

fn startup_times(costs: &TaskEvalCosts) -> HashMap<&[String], f64> {
    costs
        .sets
        .iter()
        .map(|set| (set.path.as_slice(), set.startup_ms.unwrap_or(0.0)))
        .collect()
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
    measured_to_stored_ratio: f64,
    params: &SplitParams,
) -> f64 {
    let members = params.max_members;
    let subprocesses = params.subprocesses.max(1) as f64;
    let work_repeat_factor = 1.0 + DEFAULT_REPEATED_WORK_SHARE * (members - 1) as f64;
    let mut free_at_ms = vec![0.0; members];
    let mut paid: Vec<HashSet<&[String]>> = vec![HashSet::new(); members];
    for shard in shards {
        let member = first_free(&free_at_ms);
        let stored_ms = unpaid_startup_ms(startups, &mut paid[member], &shard.set)
            + shard.predicted_ms * work_repeat_factor / subprocesses;
        free_at_ms[member] += stored_ms * measured_to_stored_ratio + params.round_trip_ms;
    }

    free_at_ms.iter().copied().fold(0.0, f64::max)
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
    use gradient_db::eval_costs::{SetCost, SubtreeCost, WorkerCountSample};
    use std::collections::BTreeMap;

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

    fn members(costs: &TaskEvalCosts, params: &SplitParams) -> usize {
        choose_worker_count(costs, params).members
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
            last_times_by_worker_count: measured(&[(1, startup_ms + children as f64 * ms / 4.0)]),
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
                last_times_by_worker_count: measured(&[(1, self.single_worker_ms)]),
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

    const RECORDED_IN_CI: RecordedPackageSets = RecordedPackageSets {
        startup_ms: [190.0, 0.0, 0.0],
        perl_work_and_largest_ms: (11_470.0, 1783.0),
        python_work_and_largest_ms: (40_470.0, 1172.0),
        single_worker_ms: 24_920.0,
    };

    fn measured(times: &[(i16, f64)]) -> BTreeMap<i16, WorkerCountSample> {
        times
            .iter()
            .map(|(worker_count, ms)| {
                let sample = WorkerCountSample {
                    recent_eval_ms: vec![*ms; 2],
                    evaluations_since_chosen: 0,
                };
                (*worker_count, sample)
            })
            .collect()
    }

    fn independent_packages() -> TaskEvalCosts {
        TaskEvalCosts {
            last_times_by_worker_count: measured(&[(1, 50_100.0)]),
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
            RECORDED_IN_CI,
        ] {
            let costs = recorded.costs();
            for seats in 2..=4 {
                let choice = choose_worker_count(&costs, &params(seats));
                assert_eq!(choice.members, 1, "{choice:.0?}");
            }
        }
    }

    #[test]
    fn entry_points_stay_on_one_worker_when_split_not_faster_than_largest() {
        for (count, entry_ms) in [(2, 60_000.0), (3, 40_000.0)] {
            let costs = TaskEvalCosts {
                last_times_by_worker_count: measured(&[(1, entry_ms)]),
                ..flat_flake(&["packages"], 0.0, count, entry_ms)
            };
            let choice = choose_worker_count(&costs, &params(count));

            assert_eq!(choice.members, 1, "{choice:.0?}");
            assert!(choice.split_eval_ms.unwrap() > entry_ms, "{choice:.0?}");
        }
    }

    #[test]
    fn forecast_matches_measured_for_packages() {
        let costs = RECORDED_IN_CI.costs();
        for (seats, measured_ms) in [(2, 27_565.0), (3, 28_100.0), (4, 28_224.0)] {
            let split_ms = choose_worker_count(&costs, &params(seats)).split_eval_ms;
            let error = split_ms.unwrap() / measured_ms - 1.0;
            assert!(error.abs() < 0.1, "{seats}: {split_ms:?} {measured_ms}");
        }
    }

    #[test]
    fn split_fixed_time_added_unscaled() {
        let costs = TaskEvalCosts {
            last_times_by_worker_count: measured(&[(1, 2659.0)]),
            ..flat_flake(&["packages"], 0.0, 4, 108.0)
        };
        let split_ms = choose_worker_count(&costs, &params(2)).split_eval_ms;
        let SplitParams {
            margin_ms,
            round_trip_ms,
            ..
        } = SplitParams::default();
        let work_ms = split_ms.unwrap() - margin_ms - round_trip_ms;

        assert!((2659.0..2.0 * 2659.0).contains(&work_ms), "{split_ms:?}");
    }

    #[test]
    fn recorded_independent_packages_split_before_and_after_the_first_split() {
        let unknown = independent_packages();
        assert_eq!(members(&unknown, &params(3)), 3);

        for wall_ms in [22_300.0, 24_500.0, 27_000.0] {
            let learned = TaskEvalCosts {
                last_times_by_worker_count: measured(&[(1, 50_100.0), (3, wall_ms)]),
                ..unknown.clone()
            };
            let choice = choose_worker_count(&learned, &params(3));
            assert_eq!((choice.members, choice.split_eval_ms), (3, Some(wall_ms)));
        }
    }

    #[test]
    fn slow_recorded_split_keeps_even_larger_packages_on_one_worker() {
        let mut costs = BEFORE_SPLIT.costs();
        for subtree in &mut costs.subtrees {
            subtree.ms_per_attr *= 20.0;
        }
        let alone_ms = 20.0 * BEFORE_SPLIT.single_worker_ms;
        costs.last_times_by_worker_count = measured(&[(1, alone_ms)]);
        assert!(members(&costs, &params(3)) > 1);

        costs.last_times_by_worker_count = measured(&[(1, alone_ms), (3, 20.0 * 43_300.0)]);
        for seats in 2..=4 {
            assert_eq!(members(&costs, &params(seats)), 1);
        }
    }

    #[test]
    fn measuring_the_slower_way_again_costs_at_most_five_percent() {
        for (alone_ms, split_ms) in [
            (1_800_000.0, 600_000.0),
            (1_800_000.0, 1_500_000.0),
            (600_000.0, 1_200_000.0),
        ] {
            let mut costs = TaskEvalCosts {
                last_times_by_worker_count: measured(&[(1, alone_ms), (3, split_ms)]),
                ..independent_packages()
            };
            let faster_ms = f64::min(alone_ms, split_ms);
            let (mut spent_ms, mut tries) = (0.0, 0);
            for _ in 0..400 {
                let choice = choose_worker_count(&costs, &params(3));
                tries += u32::from(choice.tries_slower_way);
                for (worker_count, sample) in &mut costs.last_times_by_worker_count {
                    if usize::try_from(*worker_count) == Ok(choice.members) {
                        spent_ms += sample.recent_eval_ms[0];
                        sample.evaluations_since_chosen = 0;
                    } else {
                        sample.evaluations_since_chosen += 1;
                    }
                }
            }

            assert!(tries >= 9, "{alone_ms} {split_ms}: {tries}");
            assert!(spent_ms <= 400.0 * faster_ms * 1.05);
        }
    }

    #[test]
    fn a_much_slower_way_is_measured_again_after_forty_evaluations() {
        for times in [
            [(1, 10_000.0), (3, 500_000.0)],
            [(1, 500_000.0), (3, 10_000.0)],
        ] {
            let tries_after = |evaluations| {
                let mut costs = TaskEvalCosts {
                    last_times_by_worker_count: measured(&times),
                    ..independent_packages()
                };
                for sample in costs.last_times_by_worker_count.values_mut() {
                    sample.evaluations_since_chosen = evaluations;
                }
                choose_worker_count(&costs, &params(3)).tries_slower_way
            };

            assert_eq!([39, 40].map(tries_after), [false, true]);
        }
    }

    #[test]
    fn an_unmeasured_worker_count_uses_the_times_of_the_closest_one() {
        let costs = TaskEvalCosts {
            last_times_by_worker_count: measured(&[(1, 10_000.0), (2, 20_000.0), (4, 5_000.0)]),
            ..independent_packages()
        };

        assert_eq!(
            [2, 4, 6].map(|seats| members(&costs, &params(seats))),
            [1, 4, 6]
        );
    }

    #[test]
    fn no_split_before_the_time_on_one_worker_is_known() {
        let costs = TaskEvalCosts {
            last_times_by_worker_count: BTreeMap::new(),
            ..independent_packages()
        };

        assert_eq!(members(&costs, &params(4)), 1);
    }

    #[test]
    fn no_history_means_one_member() {
        assert_eq!(members(&TaskEvalCosts::default(), &params(4)), 1);
    }

    #[test]
    fn a_small_flake_stays_on_one_worker() {
        let costs = flat_flake(&["hydraJobs"], 2000.0, 3, 100.0);

        assert_eq!(members(&costs, &params(4)), 1);
    }

    #[test]
    fn a_large_flake_uses_every_member() {
        let costs = flat_flake(&["legacyPackages", "x86_64-linux"], 3000.0, 400, 1000.0);

        assert_eq!(members(&costs, &params(4)), 4);
        assert_eq!(members(&costs, &params(2)), 2);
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
            one_member_wall_ms(&startup_times(&costs), &shards, &params(1)),
            3000.0 + 500.0 + 3000.0 / 4.0
        );
    }

    #[test]
    fn a_large_nested_set_is_spread_over_every_member() {
        let mut costs = flat_flake(&["hydraJobs", "python"], 300.0, 400, 1000.0);
        costs.sets.push(set(&["hydraJobs"], 10_000.0));

        let forecast =
            [2, 3, 4].map(|seats| choose_worker_count(&costs, &params(seats)).split_eval_ms);

        assert!(
            forecast.windows(2).all(|pair| pair[1] < pair[0]),
            "{forecast:?}"
        );
        assert_eq!(members(&costs, &params(4)), 4);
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
