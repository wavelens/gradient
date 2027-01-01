/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::time::{Instant, sleep, timeout};

use crate::ipc::{AttrError, DiscoveryShard, ResolvedItem};
use crate::stats::{AttrCost, StatsDelta};
use crate::wildcard_walk::{parse_pattern, segments_to_pattern};

use super::dependencies::EvalDependencies;
use super::derivation_folder::PendingDerivationFolder;
use super::lock;
use super::memory::{MemoryGuard, cpu_time_of_pid};
use super::transport::{EvalTimeout, Listing};

pub const MAX_CRASH_ATTEMPTS: u32 = 2;

const MAX_UNPAUSED_MEMORY_GUARD_RETRIES: u32 = 5;

const MEMORY_GUARD_RETRY_PAUSES: [Duration; 5] = [
    Duration::from_secs(10),
    Duration::from_secs(20),
    Duration::from_secs(40),
    Duration::from_secs(80),
    Duration::from_secs(150),
];

const MAX_BATCH: usize = 64;

pub const INITIAL_EVALUATOR_COUNT: usize = 4;

const LONG_ATTRIBUTE_EVALUATION: Duration = Duration::from_millis(1500);

const SHORTEST_EVALUATOR_START: Duration = Duration::from_millis(750);

const ASSUMED_ATTRIBUTE_EVALUATION_DURATION: Duration = Duration::from_millis(5);

const EVALUATOR_COUNT_RECOMPUTE_INTERVAL: Duration = Duration::from_millis(50);

const WAIT_DURATION_FACTOR: u128 = 2;

const MIN_LOADED_FLAKE_FINISHED_CALLS_FOR_ESTIMATE: usize = 2;

fn batch_size(items: usize, workers: usize) -> usize {
    items.div_ceil(workers.max(1) * 4).clamp(1, MAX_BATCH)
}

#[derive(Debug, Default)]
pub(super) struct PausedDuration {
    total_paused_time: Duration,
    latest_pause_end: Option<Instant>,
}

impl PausedDuration {
    fn add_pause(&mut self, pause: Duration) {
        let now = Instant::now();
        let counted_until = self.latest_pause_end.map_or(now, |end| end.max(now));
        let end = counted_until.max(now + pause);
        self.total_paused_time += end - counted_until;
        self.latest_pause_end = Some(end);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct CallRetryState {
    pub(super) crash_count: u32,
    no_pause_retry_count: u32,
    pauses_used: usize,
    pub(super) retry_not_before: Option<Instant>,
}

impl CallRetryState {
    pub(super) fn pause_after_memory_kill(
        &mut self,
        guard: MemoryGuard,
        other_evaluators_running: bool,
        paused_duration: &mut PausedDuration,
    ) -> Option<Duration> {
        if other_evaluators_running && self.no_pause_retry_count < MAX_UNPAUSED_MEMORY_GUARD_RETRIES
        {
            self.no_pause_retry_count += 1;
            return Some(Duration::ZERO);
        }
        if !matches!(guard, MemoryGuard::MinFreeRam(_)) {
            return None;
        }
        let pause = *MEMORY_GUARD_RETRY_PAUSES.get(self.pauses_used)?;
        if paused_duration.total_paused_time >= MEMORY_GUARD_RETRY_PAUSES.iter().sum::<Duration>() {
            return None;
        }
        paused_duration.add_pause(pause);
        self.pauses_used += 1;
        Some(pause)
    }

    pub(super) fn is_paused(&self) -> bool {
        self.retry_not_before.is_some_and(|at| at > Instant::now())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DiscoveryCall {
    pub(super) wildcards: Vec<String>,
    pub(super) only: Option<Vec<String>>,
    pub(super) names_reused: bool,
    pub(super) retry_state: CallRetryState,
}

impl DiscoveryCall {
    pub(super) fn pattern(&self) -> &str {
        self.wildcards.first().map_or("", String::as_str)
    }

    pub(super) fn attribute_count(&self) -> usize {
        self.only.as_ref().map_or(1, Vec::len)
    }

    pub(super) fn attribute_path_or_pattern(&self) -> String {
        match self.only.as_deref() {
            Some([name]) => member_attr(self.pattern(), name),
            _ => self.pattern().to_owned(),
        }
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
                names_reused: false,
                retry_state: CallRetryState::default(),
            }],
            Some(names) => names
                .chunks(batch_size(names.len(), workers).max(min_names_per_call))
                .map(|chunk| DiscoveryCall {
                    wildcards: wildcards(shard.pattern.clone()),
                    only: Some(chunk.to_vec()),
                    names_reused: false,
                    retry_state: CallRetryState::default(),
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

fn first_wildcard_segment_index(pattern_segments: &[String]) -> Option<usize> {
    pattern_segments.iter().position(|seg| seg.contains('*'))
}

pub(super) fn count_attributes_at_first_wildcard(items: &[ResolvedItem], pattern: &str) -> usize {
    let pattern = parse_pattern(pattern).1;
    let Some(at) = first_wildcard_segment_index(&pattern) else {
        return 0;
    };
    items
        .iter()
        .map(|item| parse_pattern(&item.attr).1)
        .filter(|attr| matches_pattern_prefix(&pattern, attr))
        .map(|mut attr| attr.swap_remove(at))
        .collect::<HashSet<_>>()
        .len()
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
    match call.only.as_deref() {
        Some([]) => return None,
        Some(names @ [_, _, ..]) => {
            listing.deferred.push(DiscoveryShard {
                pattern: pattern.clone(),
                only: Some(names.to_vec()),
            });
            return Some(listing);
        }
        _ if attempt < MAX_CRASH_ATTEMPTS && timeout.is_none() => return None,
        _ => {}
    }
    listing.errors.push(AttrError {
        attr: call.attribute_path_or_pattern(),
        message: timeout.map_or_else(
            || format!("evaluator crashed while listing this attribute: {crash:#}"),
            EvalTimeout::to_string,
        ),
    });
    Some(listing)
}

fn member_attr(pattern: &str, name: &str) -> String {
    let mut segs = parse_pattern(pattern).1;
    if let Some(at) = first_wildcard_segment_index(&segs) {
        segs[at] = name.to_string();
    }
    segments_to_pattern(&segs)
}

/// Only the time that evaluators spend on attributes counts. Loading the flake and waiting for memory
/// don't count.
#[derive(Debug)]
pub(super) struct EvaluationCallDurations {
    evaluator_count: usize,
    pub(super) required_evaluator_count: usize,
    flake_load_pending: bool,
    evaluating: HashMap<u32, CallCpuTime>,
    last_call_end: Instant,
    import_build_wait_starts: HashMap<u32, Instant>,
    startup_begins: HashMap<u32, Instant>,
    startup_durations: Vec<Duration>,
    warm_list_durations_per_attribute: Vec<Duration>,
}

impl EvaluationCallDurations {
    pub(super) fn new(idle_evaluators: usize, flake_load_pending: bool) -> Self {
        Self {
            evaluator_count: idle_evaluators.max(INITIAL_EVALUATOR_COUNT),
            required_evaluator_count: 1,
            flake_load_pending,
            evaluating: HashMap::new(),
            last_call_end: Instant::now(),
            import_build_wait_starts: HashMap::new(),
            startup_begins: HashMap::new(),
            startup_durations: Vec::new(),
            warm_list_durations_per_attribute: Vec::new(),
        }
    }

    pub(super) fn choose_evaluator_count(&mut self, waiting_attributes: usize) -> usize {
        let long_evaluation = self
            .evaluating
            .values()
            .any(|call| call.elapsed() >= LONG_ATTRIBUTE_EVALUATION);
        let estimate = self.waiting_evaluator_count(waiting_attributes).max(1);
        let required = if long_evaluation {
            usize::MAX
        } else {
            estimate
        };
        let no_call_ends = self.last_call_end.elapsed() >= LONG_ATTRIBUTE_EVALUATION;
        self.evaluator_count =
            self.evaluator_count
                .max(if no_call_ends { required } else { estimate });
        let importing = self.count_import_waiting_processes();
        self.required_evaluator_count = required.saturating_add(importing);
        self.evaluator_count.saturating_add(importing)
    }

    fn count_import_waiting_processes(&self) -> usize {
        self.import_build_wait_starts
            .values()
            .filter(|start| start.elapsed() >= SHORTEST_EVALUATOR_START)
            .count()
    }

    pub(super) fn take_flake_load_pending(&mut self) -> bool {
        std::mem::take(&mut self.flake_load_pending)
    }

    fn waiting_evaluator_count(&self, waiting_attributes: usize) -> usize {
        let measured = &self.warm_list_durations_per_attribute;
        let per_attribute = middle_duration(measured)
            .filter(|_| measured.len() >= MIN_LOADED_FLAKE_FINISHED_CALLS_FOR_ESTIMATE)
            .unwrap_or(ASSUMED_ATTRIBUTE_EVALUATION_DURATION);
        let start = middle_duration(&self.startup_durations).unwrap_or_else(|| {
            let running = self.startup_begins.values().map(Instant::elapsed);
            running.fold(SHORTEST_EVALUATOR_START, Duration::max)
        });
        let waiting = per_attribute.as_nanos() * waiting_attributes as u128;
        let count = waiting.div_ceil(WAIT_DURATION_FACTOR * start.as_nanos().max(1));
        usize::try_from(count).unwrap_or(usize::MAX)
    }
}

fn middle_duration(sorted: &[Duration]) -> Option<Duration> {
    sorted.get(sorted.len().saturating_sub(1) / 2).copied()
}

fn insert_sorted_duration(sorted: &mut Vec<Duration>, duration: Duration) {
    let at = sorted.partition_point(|other| *other <= duration);
    sorted.insert(at, duration);
}

#[derive(Debug)]
struct CallCpuTime {
    pid: u32,
    started: Instant,
    used_before: Option<Duration>,
}

impl CallCpuTime {
    fn start(pid: u32) -> Self {
        Self {
            pid,
            started: Instant::now(),
            used_before: cpu_time_of_pid(pid),
        }
    }

    fn elapsed(&self) -> Duration {
        self.used_before
            .and_then(|before| Some(cpu_time_of_pid(self.pid)?.saturating_sub(before)))
            .unwrap_or_else(|| self.started.elapsed())
    }
}

pub(super) struct RunningListCall<'a> {
    call_durations: &'a Mutex<EvaluationCallDurations>,
    pid: u32,
    starting: bool,
    attributes: usize,
    started: Instant,
    finished: bool,
}

impl<'a> RunningListCall<'a> {
    pub(super) fn start_list_call(
        call_durations: &'a Mutex<EvaluationCallDurations>,
        pid: u32,
        flake_loaded: bool,
        starting: bool,
        call: &DiscoveryCall,
    ) -> Self {
        let mut calls = lock(call_durations);
        if flake_loaded {
            calls.evaluating.insert(pid, CallCpuTime::start(pid));
        } else if starting {
            calls.startup_begins.entry(pid).or_insert_with(Instant::now);
        }
        Self {
            call_durations,
            pid,
            starting,
            attributes: call.attribute_count(),
            started: Instant::now(),
            finished: false,
        }
    }

    pub(super) fn finish_and_record_duration(mut self, listing: &Listing) {
        self.finished = true;
        let took = self.started.elapsed();
        let returned: usize = listing
            .deferred
            .iter()
            .map(DiscoveryShard::attribute_count)
            .sum();
        let finished = self.attributes.saturating_sub(returned);
        let mut calls = lock(self.call_durations);
        if self.starting {
            if !listing.items.is_empty()
                && let Some(begin) = calls.startup_begins.remove(&self.pid)
            {
                insert_sorted_duration(&mut calls.startup_durations, begin.elapsed());
            }
        } else if finished > 0 {
            insert_sorted_duration(
                &mut calls.warm_list_durations_per_attribute,
                took / u32::try_from(finished).unwrap_or(u32::MAX),
            );
        }
    }
}

impl Drop for RunningListCall<'_> {
    fn drop(&mut self) {
        let mut calls = lock(self.call_durations);
        calls.evaluating.remove(&self.pid);
        calls.import_build_wait_starts.remove(&self.pid);
        calls.last_call_end = Instant::now();
        if !self.finished {
            calls.startup_begins.remove(&self.pid);
        }
    }
}

pub(super) struct EvalDependencyWaits<'a> {
    pub(super) dependencies: &'a dyn EvalDependencies,
    pub(super) call_durations: &'a Mutex<EvaluationCallDurations>,
    pub(super) pid: u32,
}

#[async_trait]
impl EvalDependencies for EvalDependencyWaits<'_> {
    async fn build_imports(
        &self,
        derived_paths: Vec<String>,
        attribute_path: Vec<String>,
    ) -> Result<(), String> {
        lock(self.call_durations)
            .import_build_wait_starts
            .insert(self.pid, Instant::now());
        let built = self
            .dependencies
            .build_imports(derived_paths, attribute_path)
            .await;
        lock(self.call_durations)
            .import_build_wait_starts
            .remove(&self.pid);
        built
    }

    async fn fetch_input(&self, request: String) -> Result<String, String> {
        self.dependencies.fetch_input(request).await
    }

    fn share_folder(&self, folder: &Arc<PendingDerivationFolder>) {
        self.dependencies.share_folder(folder);
    }
}

pub(super) fn choose_next_call(
    waiting: &VecDeque<DiscoveryCall>,
    loaded_patterns: &HashSet<String>,
    more_evaluators_required: bool,
) -> Option<usize> {
    waiting
        .iter()
        .position(|call| {
            call.only.is_some()
                && loaded_patterns.contains(call.pattern())
                && !call.retry_state.is_paused()
        })
        .or_else(|| {
            waiting.iter().position(|call| {
                (more_evaluators_required || !call.names_reused) && !call.retry_state.is_paused()
            })
        })
}

pub(super) async fn pooled_fan_out<T, Fut>(
    limit: usize,
    items: Vec<T>,
    evaluator_count: impl Fn(&VecDeque<T>) -> usize,
    pick_next: impl Fn(&VecDeque<T>, usize) -> Option<usize>,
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
            && let Some(at) = pick_next(&queue, running.len())
            && let Some(item) = queue.remove(at)
        {
            running.push(run(item));
            if let Poll::Ready(Some(done)) = futures::poll!(running.next()) {
                queue.extend(done?);
            }
        }

        match timeout(EVALUATOR_COUNT_RECOMPUTE_INTERVAL, running.next()).await {
            Ok(Some(done)) => queue.extend(done?),
            Ok(None) if queue.is_empty() => return Ok(()),
            Ok(None) => sleep(EVALUATOR_COUNT_RECOMPUTE_INTERVAL).await,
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
    use std::cell::Cell;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    use super::super::lock;

    const NO_PROCESS: u32 = u32::MAX;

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
            names_reused: false,
            retry_state: CallRetryState::default(),
        }));
    }

    #[test]
    fn calls_after_a_timeout_hold_at_least_the_names_evaluated_before_it() {
        let items = ["checks.perl.a", "checks.perl.b", "checks.python.a"].map(empty_item_at_path);
        let evaluated = count_attributes_at_first_wildcard(&items, "checks.perl.*");
        assert_eq!(evaluated, 2);
        assert_eq!(
            count_attributes_at_first_wildcard(&items, "checks.ruby.*"),
            0
        );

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
    fn attributes_below_one_name_count_once() {
        let items = ["checks.x86.a", "checks.x86.b", "checks.arm.a"].map(empty_item_at_path);
        assert_eq!(count_attributes_at_first_wildcard(&items, "checks.*.*"), 2);
    }

    #[test]
    fn a_crashed_batch_is_split_and_a_lone_member_or_whole_attribute_fails_after_a_retry() {
        let crash = anyhow::anyhow!("eval worker closed pipe: signal: 9 (SIGKILL)");
        let batch = DiscoveryCall {
            wildcards: vec!["hydraJobs.*".into(), "!hydraJobs.ap1".into()],
            only: Some(vec!["ap10".into(), "ap11".into()]),
            names_reused: false,
            retry_state: CallRetryState::default(),
        };
        let lone = DiscoveryCall {
            wildcards: vec!["hydraJobs.*".into()],
            only: Some(vec!["ap10".into()]),
            names_reused: false,
            retry_state: CallRetryState::default(),
        };
        let whole = DiscoveryCall {
            wildcards: vec![
                "nixosConfigurations.host.config.system.build.toplevel".into(),
                "!hydraJobs.ap1".into(),
            ],
            only: None,
            names_reused: false,
            retry_state: CallRetryState::default(),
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

        let nested = DiscoveryCall {
            wildcards: vec!["checks.*.*".into()],
            only: Some(vec!["x86_64-linux".into()]),
            names_reused: false,
            retry_state: CallRetryState::default(),
        };
        let failed = crashed_listing(&nested, MAX_CRASH_ATTEMPTS, &crash).expect("then fails");
        assert_eq!(failed.errors[0].attr, "checks.x86_64-linux.*");

        assert!(crashed_listing(&whole, 1, &crash).is_none(), "retried once");
        let failed = crashed_listing(&whole, MAX_CRASH_ATTEMPTS, &crash).expect("then fails");
        assert_eq!(failed.errors.len(), 1);
        assert_eq!(
            failed.errors[0].attr,
            "nixosConfigurations.host.config.system.build.toplevel"
        );
        assert!(failed.deferred.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn pauses_after_kills_by_the_memory_guard() {
        let free = MemoryGuard::MinFreeRam(1);
        let total = MemoryGuard::MaxTotal(1);
        for (guard, others, expected) in [
            (free, false, vec![10, 20, 40, 80, 150]),
            (free, true, vec![0, 0, 0, 0, 0, 10, 20, 40, 80, 150]),
            (total, false, vec![]),
            (total, true, vec![0; 5]),
        ] {
            let mut retry_state = CallRetryState::default();
            let mut paused_duration = PausedDuration::default();
            let pauses: Vec<u64> = std::iter::from_fn(|| {
                let paused = &mut paused_duration;
                retry_state.pause_after_memory_kill(guard, others, paused)
            })
            .map(|pause| pause.as_secs())
            .collect();
            assert_eq!(pauses, expected, "{guard:?}, others {others}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_time_with_a_paused_call_counts_and_counts_once() {
        let first_pause = |paused: &mut PausedDuration| {
            let guard = MemoryGuard::MinFreeRam(1);
            CallRetryState::default().pause_after_memory_kill(guard, false, paused)
        };
        let mut paused = PausedDuration::default();
        for (seconds_later, total) in [(0, 10), (0, 10), (4, 14), (400, 24)] {
            tokio::time::advance(Duration::from_secs(seconds_later)).await;
            assert!(first_pause(&mut paused).is_some());
            assert_eq!(paused.total_paused_time, Duration::from_secs(total));
        }
        for _ in 0..28 {
            tokio::time::advance(Duration::from_secs(10)).await;
            assert!(first_pause(&mut paused).is_some());
        }
        assert_eq!(paused.total_paused_time, Duration::from_secs(304));
        assert!(first_pause(&mut paused).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn too_large_attributes_share_the_time_for_pauses() {
        let paused_duration = &Mutex::new(PausedDuration::default());
        let failed = &AtomicUsize::new(0);
        let started = Instant::now();
        pooled_fan_out(
            1,
            vec![single_call(); 20],
            |_| 1,
            |waiting, _| choose_next_call(waiting, &HashSet::new(), true),
            |mut call| async move {
                sleep(Duration::from_secs(5)).await;
                let pause = call.retry_state.pause_after_memory_kill(
                    MemoryGuard::MinFreeRam(1),
                    false,
                    &mut lock(paused_duration),
                );
                call.retry_state.retry_not_before = pause.map(|pause| Instant::now() + pause);
                call.retry_state.crash_count += u32::from(pause.is_none());
                if call.retry_state.crash_count < MAX_CRASH_ATTEMPTS {
                    return Ok(vec![call]);
                }
                failed.fetch_add(1, Ordering::Relaxed);
                Ok(Vec::new())
            },
        )
        .await
        .expect("no errors");
        assert_eq!(failed.load(Ordering::Relaxed), 20);
        assert!(started.elapsed() < Duration::from_secs(600));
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
            |_, _| Some(0),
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
            |_, _| Some(0),
            |n| async move {
                anyhow::ensure!(n != 2, "boom on {n}");
                Ok(Vec::new())
            },
        )
        .await
        .expect_err("error must propagate");
        assert!(err.to_string().contains("boom on 2"));
    }

    #[tokio::test(start_paused = true)]
    async fn pooled_fan_out_runs_follow_ups_while_the_slow_item_is_in_flight() {
        let seen = Mutex::new(Vec::new());
        let seen_ref = &seen;
        pooled_fan_out(
            2,
            vec![0, 1],
            |_| 2,
            |_, _| Some(0),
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

    #[tokio::test]
    async fn an_evaluator_is_taken_by_only_one_of_the_calls_started_together() {
        let idle = Cell::new(true);
        let started = Cell::new(0);
        let (idle, started) = (&idle, &started);
        let calls = pooled_fan_out(
            2,
            vec![0, 1],
            |_| 2,
            |_, _| idle.get().then_some(0),
            |_| async move {
                idle.set(false);
                started.set(started.get() + 1);
                std::future::pending().await
            },
        );
        assert!(futures::poll!(std::pin::pin!(calls)).is_pending());
        assert_eq!(started.get(), 1);
    }

    async fn count_evaluators_of_unfinished_calls(limit: usize, items: usize) -> [usize; 2] {
        let calls = &Mutex::new(EvaluationCallDurations::new(0, false));
        let pids = &AtomicU32::new(NO_PROCESS);
        let evaluators = pooled_fan_out(
            limit,
            vec![single_call(); items],
            |waiting| lock(calls).choose_evaluator_count(waiting.len()),
            |_, _| Some(0),
            |call| async move {
                let pid = pids.fetch_sub(1, Ordering::Relaxed);
                let _running = RunningListCall::start_list_call(calls, pid, true, false, &call);
                std::future::pending().await
            },
        );
        let sampled = async {
            tokio::time::sleep(LONG_ATTRIBUTE_EVALUATION / 2).await;
            let short = lock(calls).evaluating.len();
            tokio::time::sleep(LONG_ATTRIBUTE_EVALUATION).await;
            [short, lock(calls).evaluating.len()]
        };
        tokio::select! {
            _ = evaluators => panic!("the calls never finish"),
            counts = sampled => counts,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_attributes_raise_process_count() {
        assert_eq!(count_evaluators_of_unfinished_calls(16, 60).await, [4, 16]);
        assert_eq!(count_evaluators_of_unfinished_calls(16, 6).await, [4, 6]);
        assert_eq!(count_evaluators_of_unfinished_calls(16, 3).await, [3, 3]);
        assert_eq!(count_evaluators_of_unfinished_calls(2, 60).await, [2, 2]);
        assert_eq!(count_evaluators_of_unfinished_calls(0, 60).await, [1, 1]);
    }

    #[tokio::test(start_paused = true)]
    async fn simultaneous_finish_counts_once() {
        let calls = &Mutex::new(EvaluationCallDurations::new(0, false));
        let (pids, most) = (&AtomicU32::new(NO_PROCESS), &AtomicUsize::new(0));
        pooled_fan_out(
            16,
            vec![single_call(); 40],
            |waiting| lock(calls).choose_evaluator_count(waiting.len()),
            |_, _| Some(0),
            |call| async move {
                let pid = pids.fetch_sub(1, Ordering::Relaxed);
                let running = RunningListCall::start_list_call(calls, pid, true, false, &call);
                most.fetch_max(lock(calls).evaluating.len(), Ordering::Relaxed);
                tokio::time::sleep(LONG_ATTRIBUTE_EVALUATION).await;
                drop(running);
                Ok(Vec::new())
            },
        )
        .await
        .expect("no errors");
        assert_eq!(most.load(Ordering::Relaxed), 4);
    }

    struct SlowImports(Duration);

    #[async_trait]
    impl EvalDependencies for SlowImports {
        async fn build_imports(&self, _: Vec<String>, _: Vec<String>) -> Result<(), String> {
            tokio::time::sleep(self.0).await;
            Ok(())
        }

        async fn fetch_input(&self, _request: String) -> Result<String, String> {
            Err("no inputs".into())
        }

        fn share_folder(&self, _folder: &Arc<PendingDerivationFolder>) {}
    }

    async fn seconds_and_most_evaluators_for_imports(
        attributes: usize,
        import: Duration,
    ) -> [u64; 2] {
        let evaluators: Vec<_> = (0..16)
            .map(|_| {
                tokio::process::Command::new("cat")
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap()
            })
            .collect();
        let idle = &Mutex::new(
            evaluators
                .iter()
                .map(|e| e.id().unwrap())
                .collect::<Vec<_>>(),
        );
        let calls = &Mutex::new(EvaluationCallDurations::new(0, false));
        let most = &AtomicUsize::new(0);
        let begin = Instant::now();
        pooled_fan_out(
            16,
            vec![single_call(); attributes],
            |waiting| lock(calls).choose_evaluator_count(waiting.len()),
            |_, _| Some(0),
            |call| async move {
                let pid = lock(idle).pop().unwrap();
                most.fetch_max(16 - lock(idle).len(), Ordering::Relaxed);
                let _running = RunningListCall::start_list_call(calls, pid, true, false, &call);
                let dependencies = EvalDependencyWaits {
                    dependencies: &SlowImports(import),
                    call_durations: calls,
                    pid,
                };
                dependencies
                    .build_imports(Vec::new(), Vec::new())
                    .await
                    .unwrap();
                lock(idle).push(pid);
                Ok(Vec::new())
            },
        )
        .await
        .expect("no errors");
        let most = u64::try_from(most.load(Ordering::Relaxed)).unwrap();
        [begin.elapsed().as_secs(), most]
    }

    #[tokio::test(start_paused = true)]
    async fn evaluators_waiting_for_imports_hold_back_no_others() {
        let minute = Duration::from_secs(60);
        assert_eq!(
            seconds_and_most_evaluators_for_imports(16, minute).await,
            [62, 16]
        );
        assert_eq!(
            seconds_and_most_evaluators_for_imports(32, minute).await,
            [122, 16]
        );
        let short = SHORTEST_EVALUATOR_START / 2;
        assert_eq!(
            seconds_and_most_evaluators_for_imports(16, short).await,
            [1, 4]
        );
    }

    #[test]
    fn unmeasured_attributes_count_with_an_assumed_duration() {
        let count = |mut calls: EvaluationCallDurations, waiting| {
            calls.choose_evaluator_count(waiting);
            calls.required_evaluator_count
        };
        assert_eq!(count(measured(&[], &[]), 1_200), 4, "6 s of assumed work");
        assert_eq!(count(measured(&[], &[]), 6_000), 20, "30 s of assumed work");
        assert_eq!(count(measured(&[3_000], &[]), 6_000), 5, "a slow start");
        assert_eq!(count(measured(&[], &[1; 2]), 6_000), 4, "6 s were measured");
    }

    #[tokio::test(start_paused = true)]
    async fn flake_loads_and_waits_for_memory_start_no_evaluator() {
        let calls = Mutex::new(EvaluationCallDurations::new(0, false));
        let _loading =
            RunningListCall::start_list_call(&calls, NO_PROCESS, false, true, &single_call());
        tokio::time::sleep(LONG_ATTRIBUTE_EVALUATION * 10).await;
        assert_eq!(lock(&calls).choose_evaluator_count(40), 4);
        assert_eq!(lock(&calls).required_evaluator_count, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_call_beside_finishing_calls_shares_the_returned_names() {
        let calls = Mutex::new(EvaluationCallDurations::new(0, false));
        let start =
            |pid| RunningListCall::start_list_call(&calls, pid, true, false, &single_call());
        let _long = start(NO_PROCESS);
        let mut required = Vec::new();
        for _ in 0..2 {
            tokio::time::sleep(LONG_ATTRIBUTE_EVALUATION / 2).await;
            drop(start(NO_PROCESS - 1));
            assert_eq!(lock(&calls).choose_evaluator_count(40), 4);
            required.push(lock(&calls).required_evaluator_count);
        }
        assert_eq!(required, [1, usize::MAX]);
    }

    #[test]
    fn returned_names_stay_with_the_evaluator_of_their_set_until_more_are_required() {
        let call = |set: &str, names_reused| DiscoveryCall {
            wildcards: vec![format!("checks.{set}.*")],
            only: Some(vec!["a".into()]),
            names_reused,
            retry_state: CallRetryState::default(),
        };
        let returned = VecDeque::from([call("perl", true), call("python", true)]);
        let loaded = |set: &str| HashSet::from([format!("checks.{set}.*")]);

        assert_eq!(choose_next_call(&returned, &HashSet::new(), false), None);
        assert_eq!(choose_next_call(&returned, &HashSet::new(), true), Some(0));
        assert_eq!(
            choose_next_call(&returned, &loaded("python"), false),
            Some(1)
        );

        let with_new = VecDeque::from([call("perl", true), call("ruby", false)]);
        assert_eq!(choose_next_call(&with_new, &HashSet::new(), false), Some(1));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn only_the_cpu_time_of_the_evaluator_counts() {
        let process = |script| {
            tokio::process::Command::new("sh")
                .args(["-c", script])
                .stdin(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap()
        };
        let busy = process("while :; do :; done");
        let busy_time = CallCpuTime::start(busy.id().unwrap());
        while busy_time.elapsed().is_zero() {
            std::thread::yield_now();
        }

        let waiting = process("read -r _");
        let waiting_time = CallCpuTime::start(waiting.id().unwrap());
        tokio::time::advance(LONG_ATTRIBUTE_EVALUATION * 10).await;
        assert!(waiting_time.elapsed() < LONG_ATTRIBUTE_EVALUATION);
    }

    #[test]
    fn a_failed_call_ends_the_startup() {
        let calls = Mutex::new(EvaluationCallDurations::new(0, false));
        drop(RunningListCall::start_list_call(
            &calls,
            NO_PROCESS,
            false,
            true,
            &single_call(),
        ));
        assert!(lock(&calls).startup_begins.is_empty());
    }

    fn single_call() -> DiscoveryCall {
        DiscoveryCall {
            wildcards: vec!["hydraJobs.a".into()],
            only: None,
            names_reused: false,
            retry_state: CallRetryState::default(),
        }
    }

    fn measured(call_ms: &[u64], warm_ms: &[u64]) -> EvaluationCallDurations {
        let durations = |ms: &[u64]| {
            let mut sorted = Vec::new();
            for ms in ms {
                insert_sorted_duration(&mut sorted, Duration::from_millis(*ms));
            }
            sorted
        };
        EvaluationCallDurations {
            startup_durations: durations(call_ms),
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
            let running = RunningListCall::start_list_call(&calls, NO_PROCESS, true, false, call);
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
            RunningListCall::start_list_call(&calls, NO_PROCESS, true, true, &single_call())
                .finish_and_record_duration(&listing);
        }

        let calls = lock(&calls);
        assert!(calls.startup_durations.is_empty());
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
            RunningListCall::start_list_call(
                &calls,
                NO_PROCESS,
                flake_loaded,
                true,
                &single_call(),
            )
            .finish_and_record_duration(&listing);
        }

        let calls = lock(&calls);
        assert_eq!(calls.startup_durations.len(), 1);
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
            let running = RunningListCall::start_list_call(
                &calls,
                NO_PROCESS,
                flake_loaded,
                true,
                &single_call(),
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
            running.finish_and_record_duration(&listing);
        }

        assert_eq!(lock(&calls).startup_durations, [Duration::from_secs(4)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_running_startup_lowers_the_estimate() {
        let calls = measured(&[], &[60; 3]);
        assert_eq!(calls.waiting_evaluator_count(300), 12);
        let calls = Mutex::new(calls);
        let _starting =
            RunningListCall::start_list_call(&calls, NO_PROCESS, false, true, &single_call());
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(lock(&calls).waiting_evaluator_count(300), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_flake_load_starts_no_evaluator_for_short_calls() {
        let calls = Mutex::new(EvaluationCallDurations::new(0, false));
        let cold =
            RunningListCall::start_list_call(&calls, NO_PROCESS, false, true, &single_call());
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
            let warm =
                RunningListCall::start_list_call(&calls, NO_PROCESS, true, false, &single_call());
            tokio::time::sleep(Duration::from_millis(30)).await;
            warm.finish_and_record_duration(&Listing::default());
            assert_eq!(lock(&calls).choose_evaluator_count(waiting), 4);
        }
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
            names_reused: false,
            retry_state: CallRetryState::default(),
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
}
