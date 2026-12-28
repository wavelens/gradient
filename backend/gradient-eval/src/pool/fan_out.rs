/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use tokio::time::{Instant, timeout};

use crate::ipc::{AttrError, DiscoveryShard, ResolvedItem};
use crate::stats::{AttrCost, StatsDelta};
use crate::wildcard_walk::{parse_pattern, segments_to_pattern};

use super::lock;
use super::memory::cpu_time_of_pid;
use super::transport::{EvalTimeout, Listing};

pub const MAX_CRASH_ATTEMPTS: u32 = 2;

const MAX_BATCH: usize = 64;

pub(super) const INITIAL_EVALUATOR_COUNT: usize = 4;

pub(super) const DOUBLE_EVALUATORS_AFTER: Duration = Duration::from_millis(750);

const EVALUATOR_COUNT_RECOMPUTE_INTERVAL: Duration = Duration::from_millis(50);

const WAIT_DURATION_FACTOR: u128 = 2;

const MIN_LOADED_FLAKE_FINISHED_CALLS_FOR_ESTIMATE: usize = 2;

fn batch_size(items: usize, workers: usize) -> usize {
    items.div_ceil(workers.max(1) * 4).clamp(1, MAX_BATCH)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DiscoveryCall {
    pub(super) wildcards: Vec<String>,
    pub(super) only: Option<Vec<String>>,
}

impl DiscoveryCall {
    pub(super) fn pattern(&self) -> &str {
        self.wildcards.first().map_or("", String::as_str)
    }

    pub(super) fn attribute_count(&self) -> usize {
        self.only.as_ref().map_or(1, Vec::len)
    }
}

pub(super) fn discovery_calls(
    shards: Vec<DiscoveryShard>,
    excludes: &[String],
    workers: usize,
    min_names_per_call: usize,
) -> Vec<DiscoveryCall> {
    let wildcards = |pattern: String| {
        let mut w = Vec::with_capacity(1 + excludes.len());
        w.push(pattern);
        w.extend_from_slice(excludes);
        w
    };

    shards
        .into_iter()
        .flat_map(|shard| match shard.only {
            None => vec![DiscoveryCall {
                wildcards: wildcards(shard.pattern),
                only: None,
            }],
            Some(names) => names
                .chunks(batch_size(names.len(), workers).max(min_names_per_call))
                .map(|chunk| DiscoveryCall {
                    wildcards: wildcards(shard.pattern.clone()),
                    only: Some(chunk.to_vec()),
                })
                .collect(),
        })
        .collect()
}

enum Segment<'a> {
    Any,
    Deep,
    Glob(&'a str),
    Lit(&'a str),
}

fn classify(pattern: &str) -> Segment<'_> {
    match pattern {
        "*" => Segment::Any,
        "**" => Segment::Deep,
        glob if glob.contains('*') => Segment::Glob(glob),
        literal => Segment::Lit(literal),
    }
}

fn segment_matches(pattern: &str, attr: &str) -> bool {
    match classify(pattern) {
        Segment::Any | Segment::Deep => true,
        Segment::Glob(glob) => {
            gradient_wildcard::matches_pattern_with_only_star_wildcard(glob, attr)
        }
        Segment::Lit(literal) => literal == attr,
    }
}

fn matches_pattern_prefix(pattern_segments: &[String], attr_segments: &[String]) -> bool {
    pattern_segments.len() <= attr_segments.len()
        && pattern_segments
            .iter()
            .zip(attr_segments)
            .all(|(pattern, attr)| segment_matches(pattern, attr))
}

pub(super) fn count_pattern_matches(items: &[ResolvedItem], pattern: &str) -> usize {
    let pattern = parse_pattern(pattern).1;
    items
        .iter()
        .filter(|item| matches_pattern_prefix(&pattern, &parse_pattern(&item.attr).1))
        .count()
}

pub(super) fn entry_point_of(attr: &str, patterns: &[String]) -> String {
    let attr_segs = parse_pattern(attr).1;

    patterns
        .iter()
        .map(|p| (p, parse_pattern(p).1))
        .filter(|(_, segs)| matches_pattern_prefix(segs, &attr_segs))
        .max_by_key(|(_, segs)| (segs.len(), segs.iter().filter(|s| !s.contains('*')).count()))
        .map(|(p, _)| p.clone())
        .unwrap_or_else(|| segments_to_pattern(&attr_segs[..attr_segs.len().min(1)]))
}

/// Split crashed batches until single members remain, then retry a lone member or whole attribute
/// once before failing only that attribute.
pub(super) fn crashed_listing(
    call: &DiscoveryCall,
    attempt: u32,
    crash: &anyhow::Error,
) -> Option<Listing> {
    let pattern = call.wildcards.first()?;
    let mut listing = Listing::default();
    let timeout = crash.downcast_ref::<EvalTimeout>();
    let attr = match call.only.as_deref() {
        Some([]) => return None,
        Some(names @ [_, _, ..]) => {
            listing.deferred.push(DiscoveryShard {
                pattern: pattern.clone(),
                only: Some(names.to_vec()),
            });
            return Some(listing);
        }
        _ if attempt < MAX_CRASH_ATTEMPTS && timeout.is_none() => return None,
        Some([name]) => member_attr(pattern, name),
        None => pattern.clone(),
    };
    listing.errors.push(AttrError {
        attr,
        message: timeout.map_or_else(
            || format!("evaluator crashed while listing this attribute: {crash:#}"),
            EvalTimeout::to_string,
        ),
    });
    Some(listing)
}

pub(super) fn member_attr(pattern: &str, name: &str) -> String {
    let mut segs = parse_pattern(pattern).1;
    segs.pop();
    segs.push(name.to_string());
    segments_to_pattern(&segs)
}

/// Only the time that evaluators spend on attributes counts. Loading the flake and waiting for memory
/// don't count.
#[derive(Debug)]
pub(super) struct EvaluationCallDurations {
    evaluator_count: usize,
    flake_load_pending: bool,
    active_list_calls: usize,
    attribute_eval_calls: usize,
    doubling_start: Instant,
    startup_begins: HashMap<u32, Instant>,
    startup_cpu_times: HashMap<u32, Duration>,
    call_durations: Vec<Duration>,
    warm_list_durations_per_attribute: Vec<Duration>,
}

impl EvaluationCallDurations {
    pub(super) fn new(idle_evaluators: usize, flake_load_pending: bool) -> Self {
        Self {
            evaluator_count: idle_evaluators.max(INITIAL_EVALUATOR_COUNT),
            flake_load_pending,
            active_list_calls: 0,
            attribute_eval_calls: 0,
            doubling_start: Instant::now(),
            startup_begins: HashMap::new(),
            startup_cpu_times: HashMap::new(),
            call_durations: Vec::new(),
            warm_list_durations_per_attribute: Vec::new(),
        }
    }

    pub(super) fn choose_evaluator_count(&mut self, waiting_attributes: usize) -> usize {
        if waiting_attributes > 0
            && self.attribute_eval_calls > 0
            && 2 * self.active_list_calls > self.evaluator_count
            && self.doubling_elapsed() >= DOUBLE_EVALUATORS_AFTER
        {
            self.restart_doubling();
            self.evaluator_count *= 2;
        }
        self.evaluator_count = self
            .waiting_evaluator_count(waiting_attributes)
            .max(self.evaluator_count);
        self.evaluator_count
    }

    fn restart_doubling(&mut self) {
        self.doubling_start = Instant::now();
        for (&pid, used) in &mut self.startup_cpu_times {
            *used = cpu_time_of_pid(pid).unwrap_or(*used);
        }
    }

    fn doubling_elapsed(&self) -> Duration {
        if self.attribute_eval_calls > self.startup_cpu_times.len() {
            return self.doubling_start.elapsed();
        }
        self.startup_cpu_times
            .iter()
            .filter_map(|(&pid, used)| Some(cpu_time_of_pid(pid)?.saturating_sub(*used)))
            .max()
            .unwrap_or_default()
    }

    pub(super) fn take_flake_load_pending(&mut self) -> bool {
        std::mem::take(&mut self.flake_load_pending)
    }

    fn waiting_evaluator_count(&self, waiting_attributes: usize) -> usize {
        if self.warm_list_durations_per_attribute.len()
            < MIN_LOADED_FLAKE_FINISHED_CALLS_FOR_ESTIMATE
        {
            return 0;
        }
        let per_attribute =
            middle_duration(&self.warm_list_durations_per_attribute).unwrap_or_default();
        let start = middle_duration(&self.call_durations).unwrap_or_else(|| {
            let running = self.startup_begins.values().map(Instant::elapsed);
            running.fold(DOUBLE_EVALUATORS_AFTER, Duration::max)
        });
        let waiting = per_attribute.as_nanos() * waiting_attributes as u128;
        let count = waiting.div_ceil(WAIT_DURATION_FACTOR * start.as_nanos().max(1));
        usize::try_from(count).unwrap_or(usize::MAX)
    }
}

fn middle_duration(durations: &[Duration]) -> Option<Duration> {
    let mut sorted = durations.to_vec();
    sorted.sort_unstable();
    sorted.get(sorted.len().saturating_sub(1) / 2).copied()
}

pub(super) struct RunningListCall<'a> {
    call_durations: &'a Mutex<EvaluationCallDurations>,
    flake_loaded: bool,
    startup_pid: Option<u32>,
    attributes: usize,
    started: Instant,
}

impl<'a> RunningListCall<'a> {
    pub(super) fn start_list_call(
        call_durations: &'a Mutex<EvaluationCallDurations>,
        flake_loaded: bool,
        startup_pid: Option<u32>,
        call: &DiscoveryCall,
    ) -> Self {
        let mut calls = lock(call_durations);
        calls.active_list_calls += 1;
        if flake_loaded {
            if calls.attribute_eval_calls == 0 {
                calls.restart_doubling();
            }
            calls.attribute_eval_calls += 1;
            if let Some(pid) = startup_pid
                && let Some(used) = cpu_time_of_pid(pid)
            {
                calls.startup_cpu_times.insert(pid, used);
            }
        } else if let Some(pid) = startup_pid {
            calls.startup_begins.entry(pid).or_insert_with(Instant::now);
        }
        Self {
            call_durations,
            flake_loaded,
            startup_pid,
            attributes: call.attribute_count(),
            started: Instant::now(),
        }
    }

    pub(super) fn finish_and_record_duration(self, listing: &Listing) {
        let took = self.started.elapsed();
        let returned: usize = listing
            .deferred
            .iter()
            .map(DiscoveryShard::attribute_count)
            .sum();
        let finished = self.attributes.saturating_sub(returned);
        let mut calls = lock(self.call_durations);
        if let Some(pid) = self.startup_pid {
            if !listing.items.is_empty()
                && let Some(begin) = calls.startup_begins.remove(&pid)
            {
                calls.call_durations.push(begin.elapsed());
            }
        } else if finished > 0 {
            calls
                .warm_list_durations_per_attribute
                .push(took / u32::try_from(finished).unwrap_or(u32::MAX));
        }
    }
}

impl Drop for RunningListCall<'_> {
    fn drop(&mut self) {
        let mut calls = lock(self.call_durations);
        if let Some(pid) = self.startup_pid {
            calls.startup_cpu_times.remove(&pid);
        }
        calls.restart_doubling();
        calls.active_list_calls -= 1;
        calls.attribute_eval_calls -= usize::from(self.flake_loaded);
    }
}

pub(super) async fn pooled_fan_out<T, Fut>(
    limit: usize,
    items: Vec<T>,
    evaluator_count: impl Fn(&VecDeque<T>) -> usize,
    pick_next_call: impl Fn(&VecDeque<T>) -> usize,
    run: impl Fn(T) -> Fut,
) -> anyhow::Result<()>
where
    Fut: Future<Output = anyhow::Result<Vec<T>>>,
{
    let mut queue = VecDeque::from(items);
    let mut running = FuturesUnordered::new();
    loop {
        let count = evaluator_count(&queue).min(limit.max(1));
        while running.len() < count
            && let Some(item) = queue.remove(pick_next_call(&queue))
        {
            running.push(run(item));
        }

        match timeout(EVALUATOR_COUNT_RECOMPUTE_INTERVAL, running.next()).await {
            Ok(Some(done)) => queue.extend(done?),
            Ok(None) => return Ok(()),
            Err(_) => {}
        }
    }
}

pub type FoundItems<'a> = &'a (dyn Fn(Vec<ResolvedItem>) + Send + Sync);

/// A completed `List` call, reported so the caller can account for it.
pub struct CallStats {
    pub entry_point: String,
    pub pattern: String,
    pub first_call: bool,
    pub stats: Option<StatsDelta>,
    pub eval_ms: u64,
    pub attrs: Vec<(String, AttrCost)>,
    pub rss: u64,
}

pub struct Discovery {
    pub warnings: Vec<String>,
    pub errors: Vec<AttrError>,
    pub calls: Vec<CallStats>,
    pub deferred: Vec<DiscoveryShard>,
}

impl Discovery {
    pub(super) fn new(
        warnings: Vec<String>,
        errors: Vec<AttrError>,
        calls: Vec<CallStats>,
        deferred: Vec<DiscoveryShard>,
    ) -> Self {
        Self {
            warnings,
            errors,
            calls,
            deferred,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::lock;

    #[test]
    fn a_restricted_shard_is_listed_in_batches_carrying_the_exclusions() {
        let names: Vec<String> = (0..10).map(|i| format!("host{i}")).collect();
        let shards = vec![
            DiscoveryShard {
                pattern: "hydraJobs.*".into(),
                only: Some(names.clone()),
            },
            DiscoveryShard {
                pattern: "packages.x86_64-linux.hello".into(),
                only: None,
            },
        ];
        let excludes = vec!["!hydraJobs.host3".to_string()];

        let calls = discovery_calls(shards, &excludes, 1, 1);

        let batched: Vec<&DiscoveryCall> = calls.iter().filter(|c| c.only.is_some()).collect();
        assert_eq!(batched.len(), 4, "10 names over 1 worker: batches of 3");
        let listed: Vec<String> = batched
            .iter()
            .flat_map(|c| c.only.clone().unwrap_or_default())
            .collect();
        assert_eq!(listed, names);
        assert!(calls.iter().all(|c| c.wildcards.ends_with(&excludes)));
        assert!(calls.contains(&DiscoveryCall {
            wildcards: vec![
                "packages.x86_64-linux.hello".into(),
                "!hydraJobs.host3".into()
            ],
            only: None,
        }));
    }

    #[test]
    fn calls_after_a_timeout_hold_at_least_the_names_evaluated_before_it() {
        let items = ["checks.perl.a", "checks.perl.b", "checks.python.a"].map(empty_item_at_path);
        let evaluated = count_pattern_matches(&items, "checks.perl.*");
        assert_eq!(evaluated, 2);
        assert_eq!(count_pattern_matches(&items, "checks.ruby.*"), 0);

        let rest = DiscoveryShard {
            pattern: "checks.perl.*".into(),
            only: Some((0..5).map(|i| format!("p{i}")).collect()),
        };
        let names: Vec<usize> = discovery_calls(vec![rest], &[], 16, evaluated)
            .iter()
            .map(DiscoveryCall::attribute_count)
            .collect();
        assert_eq!(names, [2, 2, 1]);
    }

    #[test]
    fn a_crashed_batch_is_split_and_a_lone_member_or_whole_attribute_fails_after_a_retry() {
        let crash = anyhow::anyhow!("eval worker closed pipe: signal: 9 (SIGKILL)");
        let batch = DiscoveryCall {
            wildcards: vec!["hydraJobs.*".into(), "!hydraJobs.ap1".into()],
            only: Some(vec!["ap10".into(), "ap11".into()]),
        };
        let lone = DiscoveryCall {
            wildcards: vec!["hydraJobs.*".into()],
            only: Some(vec!["ap10".into()]),
        };
        let whole = DiscoveryCall {
            wildcards: vec![
                "nixosConfigurations.host.config.system.build.toplevel".into(),
                "!hydraJobs.ap1".into(),
            ],
            only: None,
        };

        let split = crashed_listing(&batch, 1, &crash).expect("a batch splits at once");
        assert_eq!(
            split.deferred,
            vec![DiscoveryShard {
                pattern: "hydraJobs.*".into(),
                only: Some(vec!["ap10".into(), "ap11".into()]),
            }]
        );
        assert!(split.errors.is_empty());

        assert!(crashed_listing(&lone, 1, &crash).is_none(), "retried once");
        let failed = crashed_listing(&lone, MAX_CRASH_ATTEMPTS, &crash).expect("then fails");
        assert_eq!(failed.errors.len(), 1);
        assert_eq!(failed.errors[0].attr, "hydraJobs.ap10");
        assert!(failed.errors[0].message.contains("SIGKILL"), "{failed:?}");

        assert!(crashed_listing(&whole, 1, &crash).is_none(), "retried once");
        let failed = crashed_listing(&whole, MAX_CRASH_ATTEMPTS, &crash).expect("then fails");
        assert_eq!(failed.errors.len(), 1);
        assert_eq!(
            failed.errors[0].attr,
            "nixosConfigurations.host.config.system.build.toplevel"
        );
        assert!(failed.deferred.is_empty());
    }

    #[test]
    fn entry_point_longest_prefix_match() {
        let pats = vec!["packages.**".into(), "packages.*.foo".into()];
        assert_eq!(
            entry_point_of("packages.x86_64-linux.hello", &["packages.**".into()]),
            "packages.**"
        );
        assert_eq!(
            entry_point_of("packages.x86_64-linux.foo", &pats),
            "packages.*.foo"
        );
        assert_eq!(entry_point_of("checks.x86_64-linux.t", &pats), "checks");
        assert_eq!(
            entry_point_of(
                "devShells.aarch64-linux.default",
                &["devShells.*-linux.default".into()]
            ),
            "devShells.*-linux.default"
        );
    }

    #[tokio::test]
    async fn pooled_fan_out_drains_all_items_and_propagates_errors() {
        let seen = Mutex::new(Vec::new());
        let seen_ref = &seen;
        pooled_fan_out(
            3,
            (0..10).collect(),
            |_| 3,
            |_| 0,
            |n| async move {
                lock(seen_ref).push(n);
                Ok(Vec::new())
            },
        )
        .await
        .expect("no errors");
        let mut got = seen.into_inner().unwrap_or_default();
        got.sort_unstable();
        assert_eq!(got, (0..10).collect::<Vec<_>>());

        let err = pooled_fan_out(
            2,
            vec![1, 2, 3],
            |_| 2,
            |_| 0,
            |n| async move {
                anyhow::ensure!(n != 2, "boom on {n}");
                Ok(Vec::new())
            },
        )
        .await
        .expect_err("error must propagate");
        assert!(err.to_string().contains("boom on 2"));
    }

    #[tokio::test]
    async fn pooled_fan_out_runs_follow_ups_while_the_slow_item_is_in_flight() {
        let seen = Mutex::new(Vec::new());
        let seen_ref = &seen;
        pooled_fan_out(
            2,
            vec![0, 1],
            |_| 2,
            |_| 0,
            |n| async move {
                if n == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }

                lock(seen_ref).push(n);
                Ok(if n == 1 { vec![10, 11] } else { Vec::new() })
            },
        )
        .await
        .expect("no errors");

        assert_eq!(seen.into_inner().unwrap_or_default(), vec![1, 10, 11, 0]);
    }

    async fn count_running_calls(limit: usize, items: usize, intervals: u32) -> Vec<usize> {
        let calls = &Mutex::new(EvaluationCallDurations::new(0, false));
        let evaluators = pooled_fan_out(
            limit,
            vec![single_call(); items],
            |waiting| lock(calls).choose_evaluator_count(waiting.len()),
            |_| 0,
            |call| async move {
                let _running = RunningListCall::start_list_call(calls, true, None, &call);
                std::future::pending().await
            },
        );
        let sampled = async {
            tokio::time::sleep(DOUBLE_EVALUATORS_AFTER / 2).await;
            let mut counts = vec![lock(calls).active_list_calls];
            for _ in 0..intervals {
                tokio::time::sleep(DOUBLE_EVALUATORS_AFTER).await;
                counts.push(lock(calls).active_list_calls);
            }
            counts
        };
        tokio::select! {
            _ = evaluators => panic!("the calls never finish"),
            counts = sampled => counts,
        }
    }

    fn single_call() -> DiscoveryCall {
        DiscoveryCall {
            wildcards: vec!["hydraJobs.a".into()],
            only: None,
        }
    }

    fn measured(call_ms: &[u64], warm_ms: &[u64]) -> EvaluationCallDurations {
        let durations = |ms: &[u64]| ms.iter().copied().map(Duration::from_millis).collect();
        EvaluationCallDurations {
            call_durations: durations(call_ms),
            warm_list_durations_per_attribute: durations(warm_ms),
            ..EvaluationCallDurations::new(0, false)
        }
    }

    fn empty_item_at_path(attr: &str) -> ResolvedItem {
        ResolvedItem {
            attr: attr.into(),
            drv_path: None,
            licenses: vec![],
            error: None,
            cost: None,
            exec: None,
        }
    }

    fn shard_of(pattern: &str, names: usize) -> DiscoveryShard {
        DiscoveryShard {
            pattern: pattern.into(),
            only: Some((0..names).map(|i| format!("n{i}")).collect()),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn durations_count_only_the_names_a_call_finished() {
        let calls = Mutex::new(EvaluationCallDurations::new(0, false));
        for (names, deferred) in [
            (1, vec![shard_of("checks.a.*", 500)]),
            (64, vec![shard_of("checks.a.*", 60)]),
        ] {
            let call = &discovery_calls(vec![shard_of("checks.*.*", names)], &[], 1, names)[0];
            let running = RunningListCall::start_list_call(&calls, true, None, call);
            tokio::time::sleep(Duration::from_millis(400)).await;
            let listing = Listing {
                deferred,
                ..Listing::default()
            };
            running.finish_and_record_duration(&listing);
        }

        assert_eq!(
            lock(&calls).warm_list_durations_per_attribute,
            [Duration::from_millis(100)]
        );
    }

    #[test]
    fn calls_before_the_first_evaluated_attribute_record_no_duration() {
        let calls = Mutex::new(EvaluationCallDurations::new(0, false));
        for deferred in [vec![], vec![shard_of("checks.a.*", 5)]] {
            let listing = Listing {
                deferred,
                ..Listing::default()
            };
            RunningListCall::start_list_call(&calls, true, Some(0), &single_call())
                .finish_and_record_duration(&listing);
        }

        let calls = lock(&calls);
        assert!(calls.call_durations.is_empty());
        assert!(calls.warm_list_durations_per_attribute.is_empty());
    }

    #[test]
    fn a_first_attribute_after_the_flake_load_records_no_duration() {
        let calls = Mutex::new(EvaluationCallDurations::new(0, false));
        let listing = Listing {
            items: vec![empty_item_at_path("packages.a")],
            ..Listing::default()
        };
        for flake_loaded in [true, false] {
            RunningListCall::start_list_call(&calls, flake_loaded, Some(0), &single_call())
                .finish_and_record_duration(&listing);
        }

        let calls = lock(&calls);
        assert_eq!(calls.call_durations.len(), 1);
        assert!(calls.warm_list_durations_per_attribute.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn startup_lasts_from_the_flake_load_to_the_first_evaluated_attribute() {
        let calls = Mutex::new(EvaluationCallDurations::new(0, false));
        let only_names = Listing::default();
        let first_attribute = Listing {
            items: vec![empty_item_at_path("packages.a")],
            ..Listing::default()
        };
        for (flake_loaded, listing) in [(false, only_names), (true, first_attribute)] {
            let running =
                RunningListCall::start_list_call(&calls, flake_loaded, Some(0), &single_call());
            tokio::time::sleep(Duration::from_secs(2)).await;
            running.finish_and_record_duration(&listing);
        }

        assert_eq!(lock(&calls).call_durations, [Duration::from_secs(4)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_running_startup_lowers_the_estimate() {
        let calls = measured(&[], &[60; 3]);
        assert_eq!(calls.waiting_evaluator_count(300), 12);
        let calls = Mutex::new(calls);
        let _starting = RunningListCall::start_list_call(&calls, false, Some(0), &single_call());
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(lock(&calls).waiting_evaluator_count(300), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_flake_load_starts_no_evaluator_for_short_calls() {
        let calls = Mutex::new(EvaluationCallDurations::new(0, false));
        let cold = RunningListCall::start_list_call(&calls, false, Some(0), &single_call());
        for _ in 0..220 {
            tokio::time::sleep(EVALUATOR_COUNT_RECOMPUTE_INTERVAL).await;
            assert_eq!(lock(&calls).choose_evaluator_count(100), 4);
        }
        let first_attribute = Listing {
            items: vec![empty_item_at_path("checks.a")],
            ..Listing::default()
        };
        cold.finish_and_record_duration(&first_attribute);

        for waiting in (0..100).rev() {
            let warm = RunningListCall::start_list_call(&calls, true, None, &single_call());
            tokio::time::sleep(Duration::from_millis(30)).await;
            warm.finish_and_record_duration(&Listing::default());
            assert_eq!(lock(&calls).choose_evaluator_count(waiting), 4);
        }
    }

    #[cfg(target_os = "linux")]
    fn starting_calls<'a>(
        calls: &'a Mutex<EvaluationCallDurations>,
        process: &tokio::process::Child,
    ) -> [RunningListCall<'a>; 3] {
        [true, false, false].map(|flake_loaded| {
            let pid = process.id();
            RunningListCall::start_list_call(calls, flake_loaded, pid, &single_call())
        })
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn waiting_during_startup_starts_no_evaluator() {
        let idle = tokio::process::Command::new("sleep")
            .arg("600")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let calls = Mutex::new(EvaluationCallDurations::new(0, false));
        let _starting = starting_calls(&calls, &idle);
        tokio::time::sleep(DOUBLE_EVALUATORS_AFTER * 10).await;
        assert_eq!(lock(&calls).choose_evaluator_count(40), 4);

        let _started = RunningListCall::start_list_call(&calls, true, None, &single_call());
        assert_eq!(lock(&calls).choose_evaluator_count(40), 8);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn long_evaluation_during_startup_starts_evaluators() {
        let busy = tokio::process::Command::new("sh")
            .args(["-c", "while :; do :; done"])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let calls = Mutex::new(EvaluationCallDurations::new(0, false));
        let _starting = starting_calls(&calls, &busy);
        assert_eq!(lock(&calls).choose_evaluator_count(40), 4);

        let used = || busy.id().and_then(cpu_time_of_pid).unwrap();
        let start = used();
        while used() < start + DOUBLE_EVALUATORS_AFTER {
            std::thread::sleep(EVALUATOR_COUNT_RECOMPUTE_INTERVAL);
        }
        assert_eq!(lock(&calls).choose_evaluator_count(40), 8);
    }

    #[tokio::test(start_paused = true)]
    async fn initial_evaluator_count_depends_on_work_and_limit() {
        assert_eq!(count_running_calls(16, 60, 0).await, [4]);
        assert_eq!(count_running_calls(16, 3, 0).await, [3]);
        assert_eq!(count_running_calls(2, 60, 0).await, [2]);
        assert_eq!(count_running_calls(0, 60, 0).await, [1]);
    }

    #[tokio::test(start_paused = true)]
    async fn evaluator_count_doubles_per_interval_up_to_limit() {
        assert_eq!(count_running_calls(12, 60, 3).await, [4, 8, 12, 12]);
        assert_eq!(count_running_calls(16, 6, 2).await, [4, 6, 6]);
    }

    #[tokio::test(start_paused = true)]
    async fn evaluator_count_waits_for_memory_before_second_doubling() {
        let calls = Mutex::new(EvaluationCallDurations::new(0, false));
        let start = || RunningListCall::start_list_call(&calls, true, None, &single_call());
        let _running = [start(), start(), start(), start()];
        tokio::time::sleep(DOUBLE_EVALUATORS_AFTER).await;
        assert_eq!(lock(&calls).choose_evaluator_count(40), 8);

        tokio::time::sleep(DOUBLE_EVALUATORS_AFTER * 2).await;
        assert_eq!(lock(&calls).choose_evaluator_count(40), 8);

        let _got_memory = start();
        assert_eq!(lock(&calls).choose_evaluator_count(40), 16);
    }

    #[test]
    fn test_count_grows_only_when_waiting_exceeds_startup() {
        let count =
            |mut calls: EvaluationCallDurations, waiting| calls.choose_evaluator_count(waiting);

        assert_eq!(count(measured(&[1_000], &[60; 3]), 55), 4, "3.3 s of work");
        assert_eq!(
            count(measured(&[2_000], &[500; 3]), 180),
            23,
            "90 s of work"
        );
        assert_eq!(count(measured(&[], &[]), 180), 4, "nothing measured yet");
        assert!(count(measured(&[], &[500; 3]), 180) > 16, "much work");
    }

    #[test]
    fn test_slow_batch_count() {
        let mut one_slow = measured(&[1_000], &[9_000]);
        assert_eq!(one_slow.choose_evaluator_count(180), 4);

        let mut slow_and_fast = measured(&[1_000], &[9_000, 40]);
        assert_eq!(slow_and_fast.choose_evaluator_count(180), 4);
    }

    #[test]
    fn killed_memory_split_keeps_pool_size() {
        let batch = DiscoveryCall {
            wildcards: vec!["hydraJobs.*".into()],
            only: Some((0..64).map(|i| format!("ap{i}")).collect()),
        };
        let killed = crashed_listing(&batch, 1, &anyhow::anyhow!("killed")).expect("a split");
        let split = discovery_calls(killed.deferred, &[], 16, 1);
        assert_eq!(split.len(), 64);

        let mut calls = measured(&[1_000], &[200; 3]);
        let attributes = split.iter().map(DiscoveryCall::attribute_count).sum();
        assert_eq!(attributes, batch.attribute_count());
        assert_eq!(
            calls.choose_evaluator_count(attributes),
            7,
            "12.8 s of work"
        );
    }

    #[test]
    fn reuses_existing_idle_evaluators_before_spawning() {
        assert_eq!(
            EvaluationCallDurations::new(12, false).choose_evaluator_count(55),
            12
        );
    }

    #[tokio::test(start_paused = true)]
    async fn evaluator_count_stays_without_idle_process() {
        let most = AtomicUsize::new(0);
        let calls = Mutex::new(EvaluationCallDurations::new(0, false));
        let (most, calls) = (&most, &calls);
        pooled_fan_out(
            16,
            (0..40).collect(),
            |waiting| lock(calls).choose_evaluator_count(waiting.len()),
            |_| 0,
            |n: u32| async move {
                let running = RunningListCall::start_list_call(calls, true, None, &single_call());
                if n >= 39 {
                    most.store(lock(calls).active_list_calls, Ordering::Relaxed);
                }
                tokio::time::sleep(DOUBLE_EVALUATORS_AFTER * 5 / 2).await;
                running.finish_and_record_duration(&Listing::default());
                Ok(Vec::new())
            },
        )
        .await
        .expect("no errors");

        assert_eq!(most.load(Ordering::Relaxed), 16);
    }
}
