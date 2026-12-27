/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::VecDeque;
use std::future::Future;
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use tokio::time::timeout;

use crate::ipc::{AttrError, DiscoveryShard, ResolvedItem};
use crate::stats::{AttrCost, StatsDelta};
use crate::wildcard_walk::{parse_pattern, segments_to_pattern};

use super::transport::{EvalTimeout, Listing};

pub const MAX_CRASH_ATTEMPTS: u32 = 2;

const MAX_BATCH: usize = 64;

const INITIAL_EVALUATOR_COUNT: usize = 4;

const DOUBLE_EVALUATORS_AFTER: Duration = Duration::from_millis(750);

const WAIT_DURATION_FACTOR: u128 = 2;

fn batch_size(items: usize, workers: usize) -> usize {
    items.div_ceil(workers.max(1) * 4).clamp(1, MAX_BATCH)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DiscoveryCall {
    pub(super) wildcards: Vec<String>,
    pub(super) only: Option<Vec<String>>,
}

pub(super) fn discovery_calls(
    shards: Vec<DiscoveryShard>,
    excludes: &[String],
    workers: usize,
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
                .chunks(batch_size(names.len(), workers))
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

pub(super) fn entry_point_of(attr: &str, patterns: &[String]) -> String {
    let attr_segs = parse_pattern(attr).1;
    let matches = |pat_segs: &[String]| {
        pat_segs.len() <= attr_segs.len()
            && pat_segs
                .iter()
                .zip(&attr_segs)
                .all(|(p, a)| segment_matches(p, a))
    };

    patterns
        .iter()
        .map(|p| (p, parse_pattern(p).1))
        .filter(|(_, segs)| matches(segs))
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

fn member_attr(pattern: &str, name: &str) -> String {
    let mut segs = parse_pattern(pattern).1;
    segs.pop();
    segs.push(name.to_string());
    segments_to_pattern(&segs)
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct MedianListCallDurations {
    first: Option<Duration>,
    later: Option<Duration>,
}

impl MedianListCallDurations {
    pub(super) fn of(calls: &[CallStats]) -> Self {
        let median = |first_list_call: bool| {
            let mut durations: Vec<u64> = calls
                .iter()
                .filter(|call| call.first_list_call == first_list_call)
                .map(|call| call.eval_ms)
                .collect();
            durations.sort_unstable();
            let middle = durations.len().saturating_sub(1) / 2;
            durations.get(middle).copied().map(Duration::from_millis)
        };
        Self {
            first: median(true),
            later: median(false),
        }
    }
}

pub(super) fn choose_evaluator_count(
    idle_evaluators: usize,
    waiting: usize,
    durations: MedianListCallDurations,
) -> usize {
    let first = durations.first.unwrap_or(DOUBLE_EVALUATORS_AFTER);
    let waiting_ms = durations.later.unwrap_or_default().as_millis() * waiting as u128;
    let worth_starting = waiting_ms.div_ceil(WAIT_DURATION_FACTOR * first.as_millis().max(1));
    usize::try_from(worth_starting)
        .unwrap_or(usize::MAX)
        .max(idle_evaluators)
        .max(INITIAL_EVALUATOR_COUNT)
}

pub(super) async fn pooled_fan_out<T, Fut>(
    limit: usize,
    items: Vec<T>,
    evaluator_count: impl Fn(usize) -> usize,
    run: impl Fn(T) -> Fut,
) -> anyhow::Result<()>
where
    Fut: Future<Output = anyhow::Result<Vec<T>>>,
{
    let mut queue = VecDeque::from(items);
    let mut running = FuturesUnordered::new();
    let mut count = 1;
    loop {
        count = evaluator_count(queue.len()).max(count).min(limit.max(1));
        while running.len() < count
            && let Some(item) = queue.pop_front()
        {
            running.push(run(item));
        }

        match timeout(DOUBLE_EVALUATORS_AFTER, running.next()).await {
            Ok(Some(done)) => queue.extend(done?),
            Ok(None) => return Ok(()),
            Err(_) => count = count.max(2 * running.len()),
        }
    }
}

pub type FoundItems<'a> = &'a (dyn Fn(Vec<ResolvedItem>) + Send + Sync);

/// A completed `List` call, reported so the caller can account for it.
pub struct CallStats {
    pub entry_point: String,
    pub pattern: String,
    pub first_call: bool,
    pub first_list_call: bool,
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

        let calls = discovery_calls(shards, &excludes, 1);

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

    const UNKNOWN: MedianListCallDurations = MedianListCallDurations {
        first: None,
        later: None,
    };

    fn durations(first_ms: u64, later_ms: u64) -> MedianListCallDurations {
        MedianListCallDurations {
            first: Some(Duration::from_millis(first_ms)),
            later: Some(Duration::from_millis(later_ms)),
        }
    }

    async fn count_running_calls(limit: usize, items: usize, intervals: u32) -> Vec<usize> {
        let running = AtomicUsize::new(0);
        let running = &running;
        let evaluators = pooled_fan_out(
            limit,
            vec![(); items],
            |waiting| choose_evaluator_count(0, waiting, UNKNOWN),
            |()| async move {
                running.fetch_add(1, Ordering::Relaxed);
                std::future::pending().await
            },
        );
        let sampled = async {
            tokio::time::sleep(DOUBLE_EVALUATORS_AFTER / 2).await;
            let mut counts = vec![running.load(Ordering::Relaxed)];
            for _ in 0..intervals {
                tokio::time::sleep(DOUBLE_EVALUATORS_AFTER).await;
                counts.push(running.load(Ordering::Relaxed));
            }
            counts
        };
        tokio::select! {
            _ = evaluators => panic!("the calls never finish"),
            counts = sampled => counts,
        }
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

    #[test]
    fn test_count_grows_only_when_waiting_exceeds_startup() {
        let count = |waiting, durations| choose_evaluator_count(0, waiting, durations);

        assert_eq!(count(55, durations(1_000, 60)), 4, "3.3 s for 4 processes");
        assert_eq!(count(180, durations(2_000, 500)), 23, "90 s of work");
        assert_eq!(count(180, UNKNOWN), 4, "nothing measured yet");
        let only_later = MedianListCallDurations {
            first: None,
            ..durations(0, 500)
        };
        assert!(count(180, only_later) > 16, "warm processes and much work");
    }

    #[test]
    fn reuses_existing_idle_evaluators_before_spawning() {
        assert_eq!(choose_evaluator_count(12, 55, durations(1_000, 60)), 12);
    }

    #[tokio::test(start_paused = true)]
    async fn evaluator_count_stays_without_idle_process() {
        let most = AtomicUsize::new(0);
        let running = AtomicUsize::new(0);
        let (most, running) = (&most, &running);
        pooled_fan_out(
            16,
            (0..40).collect(),
            |waiting| choose_evaluator_count(0, waiting, UNKNOWN),
            |n: u32| async move {
                let now = running.fetch_add(1, Ordering::Relaxed) + 1;
                if n >= 39 {
                    most.store(now, Ordering::Relaxed);
                }
                tokio::time::sleep(DOUBLE_EVALUATORS_AFTER * 5 / 2).await;
                running.fetch_sub(1, Ordering::Relaxed);
                Ok(Vec::new())
            },
        )
        .await
        .expect("no errors");

        assert_eq!(most.load(Ordering::Relaxed), 16);
    }

    #[test]
    fn list_median_first_later_ignores_slow_call() {
        let call = |first_list_call, eval_ms| CallStats {
            entry_point: String::new(),
            pattern: String::new(),
            first_call: false,
            first_list_call,
            stats: None,
            eval_ms,
            attrs: vec![],
            rss: 0,
        };
        let calls = [
            call(true, 1_900),
            call(true, 900),
            call(false, 60),
            call(false, 640),
            call(false, 50),
        ];

        let medians = MedianListCallDurations::of(&calls);

        assert_eq!(medians.first, Some(Duration::from_millis(900)));
        assert_eq!(medians.later, Some(Duration::from_millis(60)));
        assert_eq!(MedianListCallDurations::of(&[]).later, None);
    }
}
