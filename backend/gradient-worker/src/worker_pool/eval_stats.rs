/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use gradient_eval::pool::CallStats;
pub use gradient_eval::stats::StatsDelta;
use gradient_eval::wildcard_walk::parse_pattern;
use gradient_wire::messages::{EvalSetCost, EvalSubtreeCost};

const MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Cost {
    pub thunks: u64,
    pub fn_calls: u64,
    pub eval_ms: u64,
    pub alloc_bytes: u64,
}

impl Cost {
    fn of(delta: &StatsDelta, eval_ms: u64) -> Self {
        Self {
            thunks: delta.nr_thunks,
            fn_calls: delta.nr_function_calls,
            eval_ms,
            alloc_bytes: delta.alloc_bytes,
        }
    }

    fn add(&mut self, other: Cost) {
        self.thunks += other.thunks;
        self.fn_calls += other.fn_calls;
        self.eval_ms += other.eval_ms;
        self.alloc_bytes += other.alloc_bytes;
    }

    fn without(self, other: Cost) -> Self {
        Self {
            thunks: self.thunks.saturating_sub(other.thunks),
            fn_calls: self.fn_calls.saturating_sub(other.fn_calls),
            eval_ms: self.eval_ms.saturating_sub(other.eval_ms),
            alloc_bytes: self.alloc_bytes.saturating_sub(other.alloc_bytes),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct EntryPointCost {
    pub attr: String,
    pub cost: Cost,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct EvalStatsTotals {
    pub total_thunks: u64,
    pub fn_calls: u64,
    pub primop_calls: u64,
    pub lookups: u64,
    pub alloc_bytes: u64,
    pub peak_heap_bytes: u64,
    pub peak_rss_bytes: u64,
    pub per_entry_point: Vec<EntryPointCost>,
    pub sets: Vec<EvalSetCost>,
    pub subtrees: Vec<EvalSubtreeCost>,
}

#[derive(Debug, Default)]
struct SetWalks {
    fresh_ms: Vec<u64>,
    later_ms: Vec<u64>,
    peak_rss_bytes: u64,
}

impl SetWalks {
    fn add(&mut self, first_call: bool, walk_ms: u64, rss_bytes: u64) {
        if first_call {
            self.fresh_ms.push(walk_ms);
        } else {
            self.later_ms.push(walk_ms);
        }

        self.peak_rss_bytes = self.peak_rss_bytes.max(rss_bytes);
    }

    fn startup_ms(&self) -> Option<u64> {
        if self.fresh_ms.is_empty() && self.later_ms.is_empty() {
            return Some(0);
        }

        let fresh = median(&self.fresh_ms)?;
        Some(fresh.saturating_sub(median(&self.later_ms).unwrap_or(0)))
    }
}

fn median(values: &[u64]) -> Option<u64> {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted.get(sorted.len().checked_sub(1)? / 2).copied()
}

fn split_set(pattern: &str) -> Vec<String> {
    let mut segs = parse_pattern(pattern).1;
    match segs.iter().position(|seg| seg.contains('*')) {
        Some(wildcard) => segs.truncate(wildcard),
        None => {
            segs.pop();
        }
    }

    segs
}

#[derive(Debug, Default)]
pub(crate) struct EvalStatsAccumulator {
    totals: EvalStatsTotals,
    buckets: HashMap<String, Cost>,
    sets: HashMap<Vec<String>, SetWalks>,
    subtrees: HashMap<Vec<String>, EvalSubtreeCost>,
}

impl EvalStatsAccumulator {
    pub fn observe(&mut self, calls: Vec<CallStats>) {
        let sets: HashSet<Vec<String>> =
            calls.iter().map(|call| split_set(&call.pattern)).collect();
        for call in calls {
            self.add_call_stats(call, &sets);
        }
    }

    fn add_call_stats(&mut self, call: CallStats, sets: &HashSet<Vec<String>>) {
        let Some(delta) = call.stats else {
            return;
        };
        self.add_totals(&delta, call.rss);

        let set = split_set(&call.pattern);
        let mut walk = Cost::of(&delta, call.eval_ms);
        for (attr, attr_cost) in call.attrs {
            let cost = Cost::of(&attr_cost.stats, attr_cost.eval_ms);
            walk = walk.without(cost);
            self.add_attribute(&attr, cost.eval_ms, call.rss);
            self.charge(attr, cost);
        }

        let nested = (0..set.len()).any(|len| sets.contains(&set[..len]));
        if !nested {
            self.sets
                .entry(set)
                .or_default()
                .add(call.first_call, walk.eval_ms, call.rss);
        }
        if walk != Cost::default() {
            self.charge(call.entry_point, walk);
        }
    }

    pub fn finish(mut self) -> EvalStatsTotals {
        self.totals.per_entry_point = self
            .buckets
            .into_iter()
            .map(|(attr, cost)| EntryPointCost { attr, cost })
            .collect();
        self.totals.sets = set_costs(self.sets);
        self.totals.subtrees = self.subtrees.into_values().collect();
        self.totals.subtrees.sort_by(|a, b| a.path.cmp(&b.path));
        self.totals
    }

    fn add_attribute(&mut self, attr: &str, eval_ms: u64, rss_bytes: u64) {
        let path = parse_pattern(attr).1;
        let Some((_, set)) = path.split_last() else {
            return;
        };

        let walks = self.sets.entry(set.to_vec()).or_default();
        walks.peak_rss_bytes = walks.peak_rss_bytes.max(rss_bytes);
        let subtree = self
            .subtrees
            .entry(path.clone())
            .or_insert_with(|| EvalSubtreeCost {
                path,
                ..Default::default()
            });
        subtree.attrs += 1;
        subtree.eval_ms += eval_ms;
    }

    fn add_totals(&mut self, delta: &StatsDelta, rss_bytes: u64) {
        self.totals.total_thunks += delta.nr_thunks;
        self.totals.fn_calls += delta.nr_function_calls;
        self.totals.primop_calls += delta.nr_primop_calls;
        self.totals.lookups += delta.nr_lookups;
        self.totals.alloc_bytes += delta.alloc_bytes;
        self.totals.peak_heap_bytes = self.totals.peak_heap_bytes.max(delta.gc_heap_size);
        self.totals.peak_rss_bytes = self.totals.peak_rss_bytes.max(rss_bytes);
    }

    fn charge(&mut self, attr: String, cost: Cost) {
        self.buckets.entry(attr).or_default().add(cost);
    }
}

fn set_costs(sets: HashMap<Vec<String>, SetWalks>) -> Vec<EvalSetCost> {
    let mut costs: Vec<EvalSetCost> = sets
        .into_iter()
        .map(|(path, walks)| EvalSetCost {
            path,
            startup_ms: walks.startup_ms(),
            peak_rss_mb: walks.peak_rss_bytes / MIB,
        })
        .collect();
    costs.sort_by(|a, b| a.path.cmp(&b.path));
    costs
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_eval::stats::AttrCost;

    fn d(thunks: u64, fn_calls: u64, alloc: u64) -> StatsDelta {
        StatsDelta {
            nr_thunks: thunks,
            nr_function_calls: fn_calls,
            nr_primop_calls: 0,
            alloc_bytes: alloc,
            gc_heap_size: alloc,
            ..Default::default()
        }
    }

    fn call(entry_point: &str, delta: StatsDelta, rss: u64) -> CallStats {
        CallStats {
            entry_point: entry_point.into(),
            pattern: entry_point.into(),
            first_call: false,
            stats: Some(delta),
            eval_ms: 0,
            attrs: vec![],
            rss,
        }
    }

    fn attr(name: &str, eval_ms: u64) -> (String, AttrCost) {
        (
            name.to_string(),
            AttrCost {
                stats: d(0, 0, 0),
                eval_ms,
            },
        )
    }

    fn walk(ms: u64) -> CallStats {
        CallStats {
            eval_ms: ms,
            ..call("legacyPackages.x86_64-linux.**", d(0, 0, 0), 0)
        }
    }

    fn segs(path: &[&str]) -> Vec<String> {
        path.iter().map(|seg| seg.to_string()).collect()
    }

    #[test]
    fn startup_is_the_first_call_walk_minus_the_typical_later_walk() {
        let mut acc = EvalStatsAccumulator::default();
        acc.observe(vec![CallStats {
            first_call: true,
            attrs: vec![
                attr("legacyPackages.x86_64-linux.a", 100),
                attr("legacyPackages.x86_64-linux.b", 100),
            ],
            rss: 3 * MIB,
            ..walk(5000)
        }]);
        acc.observe(vec![walk(300)]);
        acc.observe(vec![CallStats {
            rss: 2 * MIB,
            ..walk(600)
        }]);
        acc.observe(vec![walk(300)]);

        assert_eq!(
            acc.finish().sets,
            vec![EvalSetCost {
                path: segs(&["legacyPackages", "x86_64-linux"]),
                startup_ms: Some(4500),
                peak_rss_mb: 3,
            }]
        );
    }

    #[test]
    fn every_attribute_has_its_time_under_its_own_path() {
        let mut acc = EvalStatsAccumulator::default();
        acc.observe(vec![CallStats {
            eval_ms: 40,
            attrs: vec![
                attr("packages.x86_64-linux.a", 10),
                attr("packages.x86_64-linux.b", 20),
                attr("packages.aarch64-linux.c", 5),
            ],
            ..call("packages.*.*", d(0, 0, 0), 0)
        }]);

        assert_eq!(
            acc.finish().subtrees,
            vec![
                subtree(&["packages", "aarch64-linux", "c"], 5),
                subtree(&["packages", "x86_64-linux", "a"], 10),
                subtree(&["packages", "x86_64-linux", "b"], 20),
            ]
        );
    }

    fn subtree(path: &[&str], eval_ms: u64) -> EvalSubtreeCost {
        EvalSubtreeCost {
            path: segs(path),
            attrs: 1,
            eval_ms,
        }
    }

    #[test]
    fn nested_set_has_the_same_costs_in_place_and_returned() {
        let list_call = |pattern: &str, first_call, eval_ms, attrs| CallStats {
            first_call,
            eval_ms,
            attrs,
            ..call(pattern, d(0, 0, 0), 2 * MIB)
        };
        let hello = || attr("hydraJobs.hello", 100);
        let moose = || attr("hydraJobs.perl.moose", 200);
        let plack = || attr("hydraJobs.perl.plack", 300);
        let in_place = vec![list_call(
            "hydraJobs.**",
            true,
            1000,
            vec![hello(), moose(), plack()],
        )];
        let returned = vec![
            list_call("hydraJobs.**", true, 500, vec![hello()]),
            list_call("hydraJobs.perl.**", false, 250, vec![moose()]),
            list_call("hydraJobs.perl.**", true, 900, vec![plack()]),
        ];

        for calls in [in_place, returned] {
            let mut acc = EvalStatsAccumulator::default();
            acc.observe(calls);
            let totals = acc.finish();

            assert_eq!(
                totals.subtrees,
                vec![
                    subtree(&["hydraJobs", "hello"], 100),
                    subtree(&["hydraJobs", "perl", "moose"], 200),
                    subtree(&["hydraJobs", "perl", "plack"], 300),
                ]
            );
            let set = |path: &[&str], startup_ms| EvalSetCost {
                path: segs(path),
                startup_ms: Some(startup_ms),
                peak_rss_mb: 2,
            };
            assert_eq!(
                totals.sets,
                vec![set(&["hydraJobs"], 400), set(&["hydraJobs", "perl"], 0)]
            );
        }
    }

    #[test]
    fn a_set_without_a_fresh_call_reports_no_startup() {
        let mut acc = EvalStatsAccumulator::default();
        acc.observe(vec![walk(300)]);
        acc.observe(vec![walk(400)]);

        let sets = acc.finish().sets;
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[0].startup_ms, None);
    }

    fn costs(totals: EvalStatsTotals) -> Vec<(String, Cost)> {
        let mut costs: Vec<(String, Cost)> = totals
            .per_entry_point
            .into_iter()
            .map(|c| (c.attr, c.cost))
            .collect();
        costs.sort_by(|x, y| x.0.cmp(&y.0));
        costs
    }

    #[test]
    fn sums_totals_across_requests() {
        let mut acc = EvalStatsAccumulator::default();
        acc.observe(vec![call("packages.x86_64-linux.a", d(10, 2, 100), 500)]);
        acc.observe(vec![call("packages.x86_64-linux.a", d(5, 1, 50), 700)]);
        let r = acc.finish();
        assert_eq!(r.total_thunks, 15);
        assert_eq!(r.fn_calls, 3);
        assert_eq!(r.alloc_bytes, 150);
        assert_eq!(r.peak_rss_bytes, 700, "peak RSS is the max observed");
    }

    #[test]
    fn each_attribute_of_a_call_gets_its_own_row_and_the_walk_stays_with_the_pattern() {
        let attr = |name: &str, thunks, eval_ms| {
            (
                name.to_string(),
                AttrCost {
                    stats: d(thunks, 0, 0),
                    eval_ms,
                },
            )
        };
        let mut acc = EvalStatsAccumulator::default();
        acc.observe(vec![CallStats {
            eval_ms: 50,
            attrs: vec![attr("hydraJobs.a", 60, 30), attr("hydraJobs.b", 30, 15)],
            ..call("hydraJobs.*", d(100, 0, 0), 0)
        }]);
        acc.observe(vec![CallStats {
            eval_ms: 20,
            attrs: vec![attr("hydraJobs.c", 40, 20)],
            ..call("hydraJobs.*", d(40, 0, 0), 0)
        }]);

        let row = |attr: &str, thunks, eval_ms| {
            (
                attr.to_string(),
                Cost {
                    thunks,
                    eval_ms,
                    ..Default::default()
                },
            )
        };
        assert_eq!(
            costs(acc.finish()),
            vec![
                row("hydraJobs.*", 10, 5),
                row("hydraJobs.a", 60, 30),
                row("hydraJobs.b", 30, 15),
                row("hydraJobs.c", 40, 20),
            ]
        );
    }

    #[test]
    fn heap_peak_is_max_gauge_not_sum() {
        let mut acc = EvalStatsAccumulator::default();
        acc.observe(vec![call(
            "a",
            StatsDelta {
                gc_heap_size: 900,
                ..d(0, 0, 0)
            },
            0,
        )]);
        acc.observe(vec![call(
            "a",
            StatsDelta {
                gc_heap_size: 300,
                ..d(0, 0, 0)
            },
            0,
        )]);
        assert_eq!(acc.finish().peak_heap_bytes, 900);
    }
}
